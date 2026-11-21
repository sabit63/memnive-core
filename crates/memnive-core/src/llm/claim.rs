//! Correction and withdrawal judgments grouped by source Claim.

mod input;

#[cfg(test)]
mod tests;

use input::{ClaimCandidate, ClaimInput};

use super::entity::judge;
use super::{
    LlmWork, Object, ReadView, Rebuilt, SaveLlmOutcome, Ticket, json_len, markdown, prompt,
};
use crate::db::{Reader, Writer, known_at};
use crate::error::Result;
use crate::hash::FieldHasher;
use crate::ids::{ScopeId, TargetKey};
use crate::model::ClaimDecision;
use crate::text::validate_text;
use crate::types::Stage;
use rusqlite::params;
use serde::Deserialize;
use std::collections::{HashMap, hash_map::Entry};

const NOTES_LIMIT: usize = 8_192;

// Keep listing and preparation on the same definition of pending work. The
// candidate table's key orders the rows by source and then by candidate.
const PENDING_CANDIDATES: &str = "
    FROM claim_candidate AS c
    CROSS JOIN claim AS source ON source.row_id = c.source_claim_row_id
    JOIN claim AS candidate ON candidate.row_id = c.candidate_claim_row_id
    LEFT JOIN claim_judgment AS j
      ON j.source_claim_row_id = c.source_claim_row_id
     AND j.candidate_claim_row_id = c.candidate_claim_row_id AND j.known_to IS NULL
    WHERE source.scope_id = candidate.scope_id
      AND source.known_from <= ?1 AND candidate.known_from <= ?1
      AND (j.row_id IS NULL OR j.prompt_fingerprint <> ?2)";

pub(super) struct Prepared {
    pub(super) input: ClaimInput,
    source: i64,
    candidate_rows: Vec<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClaimResponse {
    judgments: Vec<Object<ClaimJudgment>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ClaimJudgment {
    pair: String,
    decision: String,
    notes: String,
    support_claims: [String; 2],
}

pub(super) fn list(reader: &Reader<'_>, scopes: &[ScopeId], limit: u32) -> Result<Vec<LlmWork>> {
    let prompt = prompt::for_stage(Stage::Claim).fingerprint();
    if scopes.is_empty() {
        return Ok(Vec::new());
    }
    let db = ReadView::Reader(reader);
    let at = known_at(reader, None)?;
    let mut scope_ids = Vec::with_capacity(scopes.len());
    for scope in scopes {
        reader.check()?;
        scope_ids.push(scope.to_string());
    }
    let scope_json = serde_json::Value::from(scope_ids).to_string();
    let mut work = Vec::new();
    let mut pending = reader.prepare_cached(&format!(
        "SELECT DISTINCT c.source_claim_row_id, source.scope_id {PENDING_CANDIDATES}
         AND source.scope_id IN (SELECT unhex(value, '-') FROM json_each(?3))
         ORDER BY c.source_claim_row_id"
    ))?;
    let mut rows = pending.query(params![at, prompt, scope_json])?;
    let mut failures = HashMap::new();
    while let Some(row) = rows.next()? {
        reader.check()?;
        let key = TargetKey::of_claim_source(row.get(0)?);
        let scope = row.get(1)?;
        let failed = match failures.entry(scope) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(judge::failures(&db, scope, Stage::Claim)?),
        };
        if !failed.contains(&key) {
            work.push(judge::work(scope, key));
            if work.len() == limit as usize {
                break;
            }
        }
    }
    Ok(work)
}

pub(super) fn prepare(db: &ReadView<'_>, ticket: &Ticket) -> Result<Option<Rebuilt<Prepared>>> {
    let Some(source) = ticket.target_key.claim_source() else {
        return Ok(None);
    };
    let scope = ticket.scope_id;
    let at = known_at(db, None)?;
    let mut pending = db.prepare_cached(&format!(
        "SELECT c.candidate_claim_row_id, j.row_id {PENDING_CANDIDATES}
         AND source.scope_id = ?3 AND c.source_claim_row_id = ?4
         ORDER BY c.candidate_claim_row_id"
    ))?;
    let mut rows = pending.query(params![
        at,
        prompt::for_stage(Stage::Claim).fingerprint(),
        scope,
        source
    ])?;
    let Some(mut row) = rows.next()? else {
        return Ok(None);
    };
    let (source_id, compared_source) = input::comparison(db, scope, at, source, "c1".into())?;
    let mut input = ClaimInput {
        source: compared_source,
        candidates: Vec::new(),
    };
    let mut records = FieldHasher::new("claim-judgment-records");
    records.bytes(source_id.as_bytes());
    let mut candidate_rows = Vec::new();
    let mut bytes = markdown::format(&markdown::value(&input)?).len() - markdown::EMPTY_ARRAY.len();
    let limit = ticket.markdown_limit();
    loop {
        db.check()?;
        let candidate_row = row.get(0)?;
        let previous = row.get(1)?;
        let index = input.candidates.len();
        let (id, claim) =
            input::comparison(db, scope, at, candidate_row, format!("c{}", index + 2))?;
        let candidate = ClaimCandidate {
            pair: format!("p{}", index + 1),
            claim,
        };
        bytes += markdown::array_item_len(&markdown::value(&candidate)?, index, 3);
        let fits = bytes <= limit;
        if !fits && index > 0 {
            break;
        }
        // A ticket for an oversized first comparison still describes that comparison.
        records.bytes(id.as_bytes()).optional_int(previous);
        input.candidates.push(candidate);
        candidate_rows.push(candidate_row);
        if !fits {
            break;
        }
        let Some(next) = rows.next()? else {
            break;
        };
        row = next;
    }
    judge::rebuilt(ticket, input, &mut records, None, |input| Prepared {
        input,
        source,
        candidate_rows,
    })
}

fn decisions(
    writer: &Writer<'_>,
    response: &str,
    input: &ClaimInput,
) -> Result<Option<Vec<ClaimDecision>>> {
    let Ok(Object(ClaimResponse { judgments })) = serde_json::from_str(response) else {
        return Ok(None);
    };
    if judgments.len() != input.candidates.len() {
        return Ok(None);
    }
    let mut candidates = HashMap::with_capacity(input.candidates.len());
    for (index, candidate) in input.candidates.iter().enumerate() {
        writer.check()?;
        candidates.insert(
            candidate.pair.as_str(),
            (index, candidate.claim.id.as_str()),
        );
    }
    let mut decisions = vec![ClaimDecision::Indeterminate; input.candidates.len()];
    for Object(judgment) in judgments {
        writer.check()?;
        let Some((index, candidate)) = candidates.remove(judgment.pair.as_str()) else {
            return Ok(None);
        };
        let Some(decision) = ClaimDecision::from_stored(&judgment.decision) else {
            return Ok(None);
        };
        let source = input.source.id.as_str();
        let support = judgment.support_claims.each_ref().map(String::as_str);
        if (support != [source, candidate] && support != [candidate, source])
            || (!judgment.notes.is_empty()
                && validate_text("notes", &judgment.notes, NOTES_LIMIT).is_err())
            || json_len(&judgment.notes)? > NOTES_LIMIT
        {
            return Ok(None);
        }
        decisions[index] = decision;
    }
    Ok(Some(decisions))
}

pub(super) fn save(
    writer: &Writer<'_>,
    prepared: Prepared,
    response: &str,
) -> Result<SaveLlmOutcome> {
    let Some(decisions) = decisions(writer, response, &prepared.input)? else {
        return Ok(SaveLlmOutcome::Invalid);
    };
    let now = writer.now();
    let mut close = writer.prepare_cached(
        "UPDATE claim_judgment SET known_to = ?1
         WHERE source_claim_row_id = ?2 AND candidate_claim_row_id = ?3 AND known_to IS NULL",
    )?;
    let mut insert = writer.prepare_cached(
        "INSERT INTO claim_judgment(source_claim_row_id, candidate_claim_row_id, decision,
            prompt_fingerprint, known_from) VALUES (?, ?, ?, ?, ?)",
    )?;
    let prompt = prompt::for_stage(Stage::Claim).fingerprint();
    for (candidate, decision) in prepared.candidate_rows.into_iter().zip(decisions) {
        writer.check()?;
        close.execute(params![now, prepared.source, candidate])?;
        insert.execute(params![
            prepared.source,
            candidate,
            decision.as_str(),
            prompt,
            now
        ])?;
    }
    Ok(SaveLlmOutcome::Published)
}
