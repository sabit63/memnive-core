//! Work keys, ticket fingerprints and data shared by the judgment stages.

use super::super::{LlmWork, ReadView, Rebuilt, Rendered, Ticket, input_hasher, prompt};
use crate::error::{Error, Result};
use crate::hash::FieldHasher;
use crate::ids::{ScopeId, TargetKey};
use crate::types::Stage;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use std::collections::BTreeSet;

pub(in crate::llm) fn judgment_mark(
    db: &Connection,
    scope: ScopeId,
    stage: Stage,
) -> Result<[u8; 32]> {
    let round = db
        .prepare_cached("SELECT round FROM llm_judgment_round WHERE scope_id = ? AND stage = ?")?
        .query_row(params![scope, stage.as_str()], |row| row.get(0))
        .optional()?
        .unwrap_or(0);
    Ok(FieldHasher::new("llm-judgment-mark")
        .bytes(&prompt::for_stage(stage).fingerprint())
        .int(round)
        .finish())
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
    mark: &[u8; 32],
    input: I,
    markdown: Option<String>,
    records: &mut FieldHasher,
    prepare: impl FnOnce(I) -> T,
) -> Result<Option<Rebuilt<T>>> {
    let encoded = serde_json::to_vec(&input).map_err(|_| Error::Corrupt("LLM input encoding"))?;
    let fingerprint = input_hasher(ticket, mark)
        .bytes(&records.finish())
        .bytes(&encoded)
        .finish();
    let prepared = prepare(input);
    let (input, oversized_input) = match markdown {
        Some(markdown) => (
            Some(Rendered {
                input: prepared,
                markdown,
            }),
            None,
        ),
        None => (None, Some(prepared)),
    };
    Ok(Some(Rebuilt {
        input,
        oversized_input,
        fingerprint,
        max_input_row_id: None,
    }))
}

#[cfg(test)]
pub(in crate::llm) mod fixtures {
    use super::{LlmWork, ScopeId, Stage};
    use crate::VectorTarget;
    use crate::llm::{
        Built, LlmInputRequest, PreparedLlmInput, SaveLlmOutcome, Ticket, origin_row, prompt,
        rebuild,
    };
    use crate::testing::TestDb;
    use crate::{Cancel, ClaimId, EntityId, GeneratorId, InputId, TargetId};

    pub(in crate::llm) const PREVIOUS_PROMPT: [u8; 32] = [1; 32];
    pub(in crate::llm) const LIMIT: u32 = 65_536;
    pub(in crate::llm) const GENERATOR: GeneratorId = GeneratorId::from_bytes([0; 32]);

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

    pub(in crate::llm) fn age_judgments(db: &TestDb) {
        db.write(&Cancel::new(), |writer| {
            let origin = origin_row(writer, Stage::Claim, PREVIOUS_PROMPT, GENERATOR)?;
            let changed = writer.execute(
                "UPDATE claim_judgment SET origin_row_id = ? WHERE known_to IS NULL",
                [origin],
            )?;
            assert!(changed > 0);
            writer.execute(
                "UPDATE claim_candidate SET judged_mark = ? WHERE judged_mark IS NOT NULL",
                [PREVIOUS_PROMPT],
            )?;
            Ok(())
        })
        .unwrap();
    }

    pub(in crate::llm) fn save(db: &TestDb, ticket: &Ticket, response: &str) -> SaveLlmOutcome {
        db.save_llm_response(ticket, response, GENERATOR, &Cancel::new())
            .unwrap()
    }
}
