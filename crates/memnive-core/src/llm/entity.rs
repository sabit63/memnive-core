//! Identity judgments between published Entities.

#[path = "judge.rs"]
pub(super) mod judge;

mod candidates;
mod graph;

#[cfg(test)]
mod tests;

pub(crate) use candidates::write_name_candidates;
pub(super) use graph::Graph;

use super::{LlmWork, Object, ReadView, Rebuilt, SaveLlmOutcome, Ticket, prompt};
use crate::db::{Reader, Writer, known_at};
use crate::error::Result;
use crate::hash::FieldHasher;
use crate::ids::{ClaimId, EntityId, ScopeId};
use crate::model::EntityDecision;
use crate::types::Stage;
use judge::Pair;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

const PUBLISHED_CANDIDATES: &str =
    "SELECT c.left_entity_row_id, c.right_entity_row_id FROM entity_candidate AS c
     JOIN entity AS l ON l.row_id = c.left_entity_row_id
     JOIN entity AS r ON r.row_id = c.right_entity_row_id
     WHERE l.scope_id = ?1 AND r.scope_id = ?1 AND l.known_from <= ?2 AND r.known_from <= ?2";

const JUDGMENT_EXISTS: &str = "SELECT 1 FROM entity_judgment AS j
     WHERE j.left_entity_row_id = c.left_entity_row_id
       AND j.right_entity_row_id = c.right_entity_row_id";

/// An Entity and the published Claim texts that provide its context.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::llm) struct EntityComparison {
    /// The call-local Entity ID.
    pub(in crate::llm) id: &'static str,
    /// The original name.
    pub(in crate::llm) name: String,
    /// The original description.
    pub(in crate::llm) description: Option<String>,
    /// The related Claim texts in row order.
    pub(in crate::llm) context_texts: Vec<String>,
}

/// The structured input for one Entity identity judgment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(in crate::llm) struct EntityInput {
    /// The first Entity in the pair.
    pub(in crate::llm) source: EntityComparison,
    /// The other Entity in the pair.
    pub(in crate::llm) candidates: [EntityComparison; 1],
}

pub(super) struct Prepared {
    pub(super) input: EntityInput,
    pair: Pair,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EntityResponse {
    judgments: Vec<Object<EntityJudgment>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EntityJudgment {
    entity_ids: [String; 2],
    decision: String,
}

pub(super) fn list(reader: &Reader<'_>, scopes: &[ScopeId], limit: u32) -> Result<Vec<LlmWork>> {
    let prompt = prompt::for_stage(Stage::Entity).fingerprint();
    let db = ReadView::Reader(reader);
    let at = known_at(reader, None)?;
    let mut pending = Vec::new();
    let mut select = reader.prepare_cached(&format!(
        "{PUBLISHED_CANDIDATES}
         AND NOT EXISTS ({JUDGMENT_EXISTS} AND j.known_to IS NULL AND j.prompt_fingerprint = ?3)
         ORDER BY c.left_entity_row_id, c.right_entity_row_id"
    ))?;
    for &scope in scopes {
        reader.check()?;
        let failed = judge::failures(&db, scope, Stage::Entity)?;
        let mut rows = select.query(params![scope, at, prompt])?;
        while let Some(row) = rows.next()? {
            reader.check()?;
            let pair = Pair {
                first: row.get(0)?,
                second: row.get(1)?,
            };
            let key = pair.key();
            if !failed.contains(&key) {
                pending.push(judge::work(scope, key));
                if pending.len() == limit as usize {
                    return Ok(pending);
                }
            }
        }
    }
    Ok(pending)
}

fn current(db: &ReadView<'_>, pair: Pair) -> Result<Option<(i64, [u8; 32])>> {
    Ok(db
        .prepare_cached(
            "SELECT row_id, prompt_fingerprint FROM entity_judgment
             WHERE left_entity_row_id = ? AND right_entity_row_id = ? AND known_to IS NULL",
        )?
        .query_row(params![pair.first, pair.second], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?)
}

pub(super) fn prepare(db: &ReadView<'_>, ticket: &Ticket) -> Result<Option<Rebuilt<Prepared>>> {
    let Some(pair) = Pair::from_key(ticket.target_key) else {
        return Ok(None);
    };
    let prior = current(db, pair)?;
    if prior.is_some_and(|(_, prompt)| prompt == prompt::for_stage(Stage::Entity).fingerprint()) {
        return Ok(None);
    }
    let at = known_at(db, None)?;
    let pair_exists = db
        .prepare_cached(&format!(
            "{PUBLISHED_CANDIDATES} AND c.left_entity_row_id = ?3 AND c.right_entity_row_id = ?4"
        ))?
        .exists(params![ticket.scope_id, at, pair.first, pair.second])?;
    if !pair_exists {
        return Ok(None);
    }

    let mut records = FieldHasher::new("entity-judgment-records");
    let input = EntityInput {
        source: comparison(db, ticket.scope_id, at, pair.first, "e1", &mut records)?,
        candidates: [comparison(
            db,
            ticket.scope_id,
            at,
            pair.second,
            "e2",
            &mut records,
        )?],
    };
    judge::rebuilt(
        ticket,
        input,
        &mut records,
        prior.map(|(row, _)| row),
        |input| Prepared { input, pair },
    )
}

fn comparison(
    db: &ReadView<'_>,
    scope: ScopeId,
    at: i64,
    row: i64,
    id: &'static str,
    records: &mut FieldHasher,
) -> Result<EntityComparison> {
    let (entity_id, name, description): (EntityId, _, _) = db
        .prepare_cached(
            "SELECT entity_id, name, description FROM entity
             WHERE row_id = ? AND scope_id = ? AND known_from <= ?",
        )?
        .query_row(params![row, scope, at], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
    let mut statement = db.prepare_cached(
        "SELECT c.claim_id, c.text FROM entity_claim AS ec
         JOIN claim AS c ON c.row_id = ec.claim_row_id
         WHERE ec.entity_row_id = ? AND c.scope_id = ? AND c.known_from <= ?
         ORDER BY c.row_id",
    )?;
    let mut rows = statement.query(params![row, scope, at])?;
    let mut context_texts = Vec::new();
    records.text(id).bytes(entity_id.as_bytes());
    while let Some(row) = rows.next()? {
        db.check()?;
        records.bytes(row.get::<_, ClaimId>(0)?.as_bytes());
        context_texts.push(row.get(1)?);
    }
    Ok(EntityComparison {
        id,
        name,
        description,
        context_texts,
    })
}

fn decision(response: &str, input: &EntityInput) -> Option<EntityDecision> {
    let Object(response) = serde_json::from_str::<Object<EntityResponse>>(response).ok()?;
    let [candidate] = &input.candidates;
    match response.judgments.as_slice() {
        [] => Some(EntityDecision::Indeterminate),
        [Object(judgment)] if judgment.entity_ids == [input.source.id, candidate.id] => {
            EntityDecision::from_stored(&judgment.decision)
        }
        _ => None,
    }
}

pub(super) fn save(
    writer: &Writer<'_>,
    ticket: &Ticket,
    prepared: Prepared,
    response: &str,
) -> Result<SaveLlmOutcome> {
    let Prepared {
        input,
        pair: Pair { first, second },
    } = prepared;
    let Some(decision) = decision(response, &input) else {
        return Ok(SaveLlmOutcome::Invalid);
    };
    let now = writer.now();
    writer.execute(
        "UPDATE entity_judgment SET known_to = ?1
         WHERE left_entity_row_id = ?2 AND right_entity_row_id = ?3 AND known_to IS NULL",
        params![now, first, second],
    )?;
    writer.execute(
        "INSERT INTO entity_judgment(left_entity_row_id, right_entity_row_id, decision,
            prompt_fingerprint, known_from) VALUES (?, ?, ?, ?, ?)",
        params![
            first,
            second,
            decision.as_str(),
            prompt::for_stage(Stage::Entity).fingerprint(),
            now
        ],
    )?;
    super::profile::close_invalid(writer, ticket.scope_id, known_at(writer, None)?, now)?;
    Ok(SaveLlmOutcome::Published)
}
