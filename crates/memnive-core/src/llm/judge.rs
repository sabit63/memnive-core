//! Work keys, ticket fingerprints and data shared by the judgment stages.

use super::super::{LlmWork, ReadView, Rebuilt, Rendered, Ticket, input_hasher, markdown};
use crate::error::{Error, Invalid, InvalidReason, Result};
use crate::hash::FieldHasher;
use crate::ids::{ScopeId, TargetId, TargetKey};
use crate::types::{Stage, VectorTarget};
use crate::vector::math::similarity;

use rusqlite::{OptionalExtension, params};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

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

    pub(in crate::llm) fn key(self, kind: PairKind) -> TargetKey {
        let mut bytes = [0; 32];
        bytes[0] = kind as u8;
        bytes[1..9].copy_from_slice(&self.first.to_le_bytes());
        bytes[9..17].copy_from_slice(&self.second.to_le_bytes());
        TargetKey::from_bytes(bytes)
    }

    pub(in crate::llm) fn from_key(key: TargetKey, kind: PairKind) -> Option<Self> {
        let [tag, rest @ ..] = *key.as_bytes();
        let (first, rest) = rest.split_first_chunk::<8>()?;
        let (second, padding) = rest.split_first_chunk::<8>()?;
        let first = i64::from_le_bytes(*first);
        let second = i64::from_le_bytes(*second);
        (tag == kind as u8
            && padding.iter().all(|&byte| byte == 0)
            && first > 0
            && second > 0
            && first != second
            && (kind == PairKind::Claim || first < second))
            .then_some(Self { first, second })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::llm) enum PairKind {
    Entity = 3,
    Claim = 4,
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
        input: (markdown.len() <= ticket.input_limit_bytes as usize).then(|| Rendered {
            input: prepare(input),
            markdown,
        }),
        fingerprint,
        max_input_row_id: None,
    }))
}

/// A missing registration has no vectors. A changed registration invalidates a ticket
/// that was issued before the target was deleted and registered again.
pub(in crate::llm) fn validate_target(
    db: &ReadView<'_>,
    target: Option<&VectorTarget>,
) -> Result<bool> {
    let Some(target) = target else {
        return Ok(true);
    };
    for (field, value) in [
        ("dimensions", target.dimensions),
        ("max_chars", target.max_chars),
    ] {
        if value == 0 {
            return Err(Invalid::new(field, InvalidReason::OutOfRange).into());
        }
    }
    let stored = db
        .prepare_cached("SELECT dimensions, max_chars FROM vector_target WHERE target_id = ?")?
        .query_row([target.id], |row| {
            Ok((row.get::<_, u32>(0)?, row.get::<_, u32>(1)?))
        })
        .optional()?;
    if stored.is_some_and(|params| params != (target.dimensions, target.max_chars)) {
        return match db {
            ReadView::Reader(_) => Err(Error::VectorTargetMismatch),
            ReadView::Writer(_) => Ok(false),
        };
    }
    Ok(true)
}

type Chunks = Vec<Vec<u8>>;

#[derive(Default)]
pub(in crate::llm) struct Vectors(BTreeMap<i64, Chunks>);

impl Vectors {
    pub(in crate::llm) fn load(
        db: &ReadView<'_>,
        target: TargetId,
        sql: &str,
        scope: ScopeId,
        at: i64,
        field: Option<&str>,
    ) -> Result<Self> {
        let mut statement = db.prepare_cached(sql)?;
        let mut rows = match field {
            Some(field) => statement.query(params![target, scope, at, field])?,
            None => statement.query(params![target, scope, at])?,
        };
        let mut vectors = Self::default();
        while let Some(row) = rows.next()? {
            db.check()?;
            vectors.0.entry(row.get(0)?).or_default().push(row.get(1)?);
        }
        Ok(vectors)
    }

    pub(in crate::llm) fn query(&self, db: &ReadView<'_>, row: i64) -> Result<Vec<Vec<f32>>> {
        let mut query = Vec::new();
        for chunk in self.0.get(&row).into_iter().flatten() {
            db.check()?;
            query.push(
                chunk
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|&value| f32::from_le_bytes(value))
                    .collect(),
            );
        }
        Ok(query)
    }

    pub(in crate::llm) fn has_row(&self, row: i64) -> bool {
        self.0.contains_key(&row)
    }

    pub(in crate::llm) fn rows(&self) -> impl Iterator<Item = i64> + '_ {
        self.0.keys().copied()
    }

    pub(in crate::llm) fn score(
        &self,
        db: &ReadView<'_>,
        query: &[Vec<f32>],
        candidate: i64,
    ) -> Result<Option<f64>> {
        let mut best = None;
        if let Some(chunks) = self.0.get(&candidate) {
            for vector in query {
                for embedding in chunks {
                    db.check()?;
                    if let Some(score) = similarity(vector, embedding) {
                        best = Some(best.map_or(score, |current: f64| current.max(score)));
                    }
                }
            }
        }
        Ok(best)
    }
}

#[cfg(test)]
pub(in crate::llm) mod fixtures {
    use super::{LlmWork, ScopeId, Stage, VectorTarget};
    use crate::llm::{LlmInputRequest, PreparedLlmInput, SaveLlmOutcome, Ticket};
    use crate::testing::TestDb;
    use crate::{Cancel, ClaimId, EntityId, InputId, PromptFingerprint, TargetId};

    pub(in crate::llm) const PROMPT: PromptFingerprint = PromptFingerprint::from_bytes([1; 32]);
    pub(in crate::llm) const NEW_PROMPT: PromptFingerprint = PromptFingerprint::from_bytes([2; 32]);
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

    pub(in crate::llm) fn list(
        db: &TestDb,
        stage: Stage,
        scope: ScopeId,
        prompt: PromptFingerprint,
        target: Option<&VectorTarget>,
    ) -> Vec<LlmWork> {
        db.list_llm_work(stage, &[scope], prompt, target, 100, &Cancel::new())
            .unwrap()
    }

    pub(in crate::llm) fn request(
        stage: Stage,
        work: &LlmWork,
        prompt: PromptFingerprint,
        vector_target: Option<VectorTarget>,
    ) -> LlmInputRequest {
        LlmInputRequest {
            stage,
            scope_id: work.scope_id,
            target_key: work.target_key,
            prompt,
            input_limit_bytes: LIMIT,
            vector_target,
        }
    }

    pub(in crate::llm) fn prepare(db: &TestDb, request: &LlmInputRequest) -> PreparedLlmInput {
        db.prepare_llm_input(request, &Cancel::new())
            .unwrap()
            .unwrap()
    }

    pub(in crate::llm) fn save(db: &TestDb, ticket: &Ticket, response: &str) -> SaveLlmOutcome {
        db.save_llm_response(ticket, response, &Cancel::new())
            .unwrap()
    }
}
