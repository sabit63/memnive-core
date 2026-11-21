//! Work keys, ticket fingerprints and data shared by the judgment stages.

use super::super::{LlmWork, ReadView, Rebuilt, Rendered, Ticket, input_hasher, markdown};
use crate::error::Result;
use crate::hash::FieldHasher;
use crate::ids::{ScopeId, TargetKey};
use crate::types::Stage;
use rusqlite::params;
use serde::Serialize;
use std::collections::BTreeSet;

const ENTITY_PAIR: u8 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::llm) struct Pair {
    pub(in crate::llm) first: i64,
    pub(in crate::llm) second: i64,
}

impl Pair {
    pub(in crate::llm) fn ordered(a: i64, b: i64) -> Self {
        Self {
            first: a.min(b),
            second: a.max(b),
        }
    }

    pub(in crate::llm) fn key(self) -> TargetKey {
        let mut bytes = [0; 32];
        bytes[0] = ENTITY_PAIR;
        bytes[1..9].copy_from_slice(&self.first.to_le_bytes());
        bytes[9..17].copy_from_slice(&self.second.to_le_bytes());
        TargetKey::from_bytes(bytes)
    }

    pub(in crate::llm) fn from_key(key: TargetKey) -> Option<Self> {
        let [tag, rest @ ..] = *key.as_bytes();
        let (first, rest) = rest.split_first_chunk::<8>()?;
        let (second, padding) = rest.split_first_chunk::<8>()?;
        let first = i64::from_le_bytes(*first);
        let second = i64::from_le_bytes(*second);
        (tag == ENTITY_PAIR && padding.iter().all(|&byte| byte == 0) && first > 0 && first < second)
            .then_some(Self { first, second })
    }
}

pub(in crate::llm) fn profile_key(db: &ReadView<'_>, members: &[i64]) -> Result<TargetKey> {
    let mut hasher = FieldHasher::new("llm-profile-key");
    for &member in members {
        db.check()?;
        hasher.int(member);
    }
    let mut bytes = hasher.finish();
    bytes[0] = 5;
    Ok(TargetKey::from_bytes(bytes))
}

pub(in crate::llm) fn work(scope_id: ScopeId, target_key: TargetKey) -> LlmWork {
    LlmWork {
        scope_id,
        target_key,
        first_pending_saved_at: None,
    }
}

pub(in crate::llm) fn failures(
    db: &ReadView<'_>,
    scope: ScopeId,
    stage: Stage,
) -> Result<BTreeSet<TargetKey>> {
    let mut query =
        db.prepare_cached("SELECT target_key FROM llm_failure WHERE stage = ? AND scope_id = ?")?;
    let mut keys = BTreeSet::new();
    for key in query.query_map(params![stage.as_str(), scope], |row| row.get(0))? {
        db.check()?;
        keys.insert(key?);
    }
    Ok(keys)
}

pub(in crate::llm) fn rebuilt<I: Serialize, T>(
    ticket: &Ticket,
    input: I,
    records: &mut FieldHasher,
    previous: Option<i64>,
    prepare: impl FnOnce(I) -> T,
) -> Result<Option<Rebuilt<T>>> {
    let value = markdown::value(&input)?;
    let markdown = markdown::format(&value);
    let fingerprint = input_hasher(ticket)
        .bytes(&records.finish())
        .optional_int(previous)
        .text(&value.to_string())
        .finish();
    Ok(Some(Rebuilt {
        input: (markdown.len() <= ticket.markdown_limit()).then(|| Rendered {
            input: prepare(input),
            markdown,
        }),
        fingerprint,
        max_input_row_id: None,
    }))
}

#[cfg(test)]
pub(in crate::llm) mod fixtures {
    use super::{LlmWork, ScopeId, Stage};
    use crate::VectorTarget;
    use crate::llm::{
        Built, LlmInputRequest, PreparedLlmInput, SaveLlmOutcome, Ticket, prompt, rebuild,
    };
    use crate::testing::TestDb;
    use crate::{Cancel, ClaimId, EntityId, InputId, TargetId};

    pub(in crate::llm) const PREVIOUS_PROMPT: [u8; 32] = [1; 32];
    pub(in crate::llm) const LIMIT: u32 = 65_536;

    pub(in crate::llm) fn target(seed: u8) -> VectorTarget {
        VectorTarget {
            id: TargetId::from_bytes([seed; 32]),
            dimensions: 2,
            max_chars: 1024,
        }
    }

    pub(in crate::llm) fn entity(
        db: &TestDb,
        scope: ScopeId,
        name: &str,
        description: Option<&str>,
    ) -> (InputId, ClaimId, EntityId) {
        let memory = db.memory(scope, &format!("{name} context"));
        let claim = db.claim(scope, &format!("{name} claim"), &[memory]);
        let entity = db.entity(scope, name, description, &[(claim, true)]);
        (memory, claim, entity)
    }

    pub(in crate::llm) fn row(db: &TestDb, table: &str, column: &str, id: &[u8; 16]) -> i64 {
        db.read(&Cancel::new(), |reader| {
            Ok(reader.query_row(
                &format!("SELECT row_id FROM {table} WHERE {column} = ?"),
                [id.as_slice()],
                |row| row.get(0),
            )?)
        })
        .unwrap()
    }

    pub(in crate::llm) fn list(db: &TestDb, stage: Stage, scope: ScopeId) -> Vec<LlmWork> {
        db.list_llm_work(stage, &[scope], 100, &Cancel::new())
            .unwrap()
    }

    pub(in crate::llm) fn request(stage: Stage, work: &LlmWork) -> LlmInputRequest {
        LlmInputRequest {
            stage,
            scope_id: work.scope_id,
            target_key: work.target_key,
            input_limit_bytes: total_limit(stage, LIMIT),
        }
    }

    pub(in crate::llm) fn prepare(db: &TestDb, request: &LlmInputRequest) -> PreparedLlmInput {
        db.prepare_llm_input(request, &Cancel::new())
            .unwrap()
            .unwrap()
    }

    pub(in crate::llm) fn total_limit(stage: Stage, markdown_bytes: u32) -> u32 {
        markdown_bytes + u32::try_from(prompt::for_stage(stage).byte_len()).unwrap()
    }

    pub(in crate::llm) fn built(db: &TestDb, prepared: &PreparedLlmInput) -> Built {
        let (fingerprint, built) = db
            .read(&Cancel::new(), |reader| {
                let rebuilt = rebuild(&super::ReadView::Reader(reader), &prepared.ticket)?
                    .expect("the work is pending");
                Ok((rebuilt.fingerprint, rebuilt.input.expect("the input fits")))
            })
            .unwrap();
        assert_eq!(fingerprint, prepared.ticket.input_fingerprint);
        assert_eq!(built.markdown, prepared.request.as_ref().unwrap().input);
        built.input
    }

    pub(in crate::llm) fn age_judgments(db: &TestDb, table: &str) {
        db.write(&Cancel::new(), |writer| {
            let changed = writer.execute(
                &format!("UPDATE {table} SET prompt_fingerprint = ? WHERE known_to IS NULL"),
                [PREVIOUS_PROMPT],
            )?;
            assert!(changed > 0);
            Ok(())
        })
        .unwrap();
    }

    pub(in crate::llm) fn save(db: &TestDb, ticket: &Ticket, response: &str) -> SaveLlmOutcome {
        db.save_llm_response(ticket, response, &Cancel::new())
            .unwrap()
    }
}
