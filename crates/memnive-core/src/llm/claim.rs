//! Correction and withdrawal judgments grouped by source Claim.

pub(super) mod input;

#[cfg(test)]
mod tests;

use input::{ClaimCandidate, ClaimInput};

use super::entity::judge;
use super::{LlmWork, Object, ReadView, Rebuilt, SaveLlmOutcome, Ticket, origin};
use crate::db::{Reader, Writer, known_at};
use crate::error::Result;
use crate::hash::FieldHasher;
use crate::ids::{GeneratorId, ScopeId, TargetKey};
use crate::model::ClaimDecision;
use crate::types::Stage;
use rusqlite::{named_params, params};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};

// The largest 32-byte BLOB puts failed pairs beyond the pending index ranges.
const FAILED: [u8; 32] = [0xff; 32];

// Keep this predicate equivalent to the three ranges in pending_claims_sql.
// The join supplies the previous judgment row ID for the ticket fingerprint.
const PENDING_CANDIDATES: &str = "
    FROM claim_candidate AS c
    LEFT JOIN claim_judgment AS j
      ON j.source_claim_row_id = c.source_claim_row_id
     AND j.candidate_claim_row_id = c.candidate_claim_row_id AND j.known_to IS NULL
    WHERE c.scope_id = :scope
      AND (c.judged_mark IS NULL OR (c.judged_mark <> :mark AND c.judged_mark <> :failed))";

const UPDATE_MARK: &str = "UPDATE claim_candidate SET judged_mark = ?
     WHERE source_claim_row_id = ? AND candidate_claim_row_id = ?";

fn pending_claims_sql() -> &'static str {
    "SELECT source_claim_row_id FROM (
         SELECT source_claim_row_id
         FROM claim_candidate INDEXED BY claim_candidate_by_mark
         WHERE scope_id = :scope AND judged_mark IS NULL
         ORDER BY source_claim_row_id
     )
     UNION ALL
     SELECT source_claim_row_id
     FROM claim_candidate INDEXED BY claim_candidate_by_mark
     WHERE scope_id = :scope AND judged_mark < :mark
     UNION ALL
     SELECT source_claim_row_id
     FROM claim_candidate INDEXED BY claim_candidate_by_mark
     WHERE scope_id = :scope AND judged_mark > :mark AND judged_mark < :failed"
}

pub(super) struct Prepared {
    pub(super) input: ClaimInput,
    source: i64,
    candidate_rows: Vec<i64>,
    mark: [u8; 32],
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
}

pub(super) fn list(reader: &Reader<'_>, scopes: &[ScopeId], limit: u32) -> Result<Vec<LlmWork>> {
    let mut work = Vec::new();
    let mut select = reader.prepare_cached(pending_claims_sql())?;
    for &scope in scopes {
        reader.check()?;
        let mark = judge::judgment_mark(reader, scope, Stage::Claim)?;
        let mut seen = HashSet::new();
        let mut rows = select.query(named_params! {
            ":scope": scope, ":mark": mark, ":failed": FAILED,
        })?;
        while let Some(row) = rows.next()? {
            reader.check()?;
            let source = row.get(0)?;
            if !seen.insert(source) {
                continue;
            }
            work.push(judge::work(scope, TargetKey::of_claim_source(source)));
            if work.len() == limit as usize {
                return Ok(work);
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
         AND c.source_claim_row_id = :source
         ORDER BY c.candidate_claim_row_id"
    ))?;
    let mark = judge::judgment_mark(db, scope, Stage::Claim)?;
    let mut rows = pending.query(named_params! {
        ":scope": scope, ":mark": mark, ":failed": FAILED, ":source": source,
    })?;
    let Some(mut row) = rows.next()? else {
        return Ok(None);
    };
    let mut records = FieldHasher::new("claim-judgment-records");
    let (source_id, compared_source) = input::comparison(db, scope, at, source, &mut records)?;
    let mut input = ClaimInput {
        source: compared_source,
        candidates: Vec::new(),
    };
    records.bytes(source_id.as_bytes());
    let mut candidate_rows = Vec::new();
    let mut markdown = input.markdown_prefix();
    let limit = ticket.markdown_limit();
    let markdown = loop {
        db.check()?;
        let candidate_row = row.get(0)?;
        let previous = row.get(1)?;
        let index = input.candidates.len();
        let mut record = FieldHasher::new("claim-comparison-record");
        let (id, claim) = input::comparison(db, scope, at, candidate_row, &mut record)?;
        let candidate = ClaimCandidate {
            pair: format!("p{}", index + 1),
            claim,
        };
        let mut item = String::new();
        candidate.write_markdown(&mut item);
        let fits = markdown.len() + item.len() <= limit;
        if !fits && index > 0 {
            break Some(markdown);
        }
        // A ticket for an oversized first comparison still describes that comparison.
        records
            .bytes(id.as_bytes())
            .bytes(&record.finish())
            .optional_int(previous);
        input.candidates.push(candidate);
        candidate_rows.push(candidate_row);
        if !fits {
            break None;
        }
        markdown.push_str(&item);
        let Some(next) = rows.next()? else {
            break Some(markdown);
        };
        row = next;
    };
    judge::rebuilt(ticket, &mark, input, markdown, &mut records, |input| {
        Prepared {
            input,
            source,
            candidate_rows,
            mark,
        }
    })
}

pub(super) fn mark_failed(writer: &Writer<'_>, prepared: &Prepared) -> Result<()> {
    let mut update = writer.prepare_cached(UPDATE_MARK)?;
    for &candidate in &prepared.candidate_rows {
        writer.check()?;
        update.execute(params![FAILED, prepared.source, candidate])?;
    }
    Ok(())
}

pub(super) fn clear_failures(writer: &Writer<'_>, scope: ScopeId) -> Result<usize> {
    Ok(writer
        .prepare_cached(
            "UPDATE claim_candidate SET judged_mark = NULL WHERE scope_id = ? AND judged_mark = ?",
        )?
        .execute(params![scope, FAILED])?)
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
        candidates.insert(candidate.pair.as_str(), index);
    }
    let mut decisions = vec![ClaimDecision::Indeterminate; input.candidates.len()];
    for Object(judgment) in judgments {
        writer.check()?;
        let Some(index) = candidates.remove(judgment.pair.as_str()) else {
            return Ok(None);
        };
        let Some(decision) = ClaimDecision::from_stored(&judgment.decision) else {
            return Ok(None);
        };
        decisions[index] = decision;
    }
    Ok(Some(decisions))
}

#[cfg(test)]
pub(in crate::llm) fn accepts_response(
    writer: &Writer<'_>,
    input: &ClaimInput,
    response: &str,
) -> Result<bool> {
    Ok(decisions(writer, response, input)?.is_some())
}

pub(super) fn save(
    writer: &Writer<'_>,
    prepared: Prepared,
    response: &str,
    generator: GeneratorId,
) -> Result<SaveLlmOutcome> {
    let Some(decisions) = decisions(writer, response, &prepared.input)? else {
        return Ok(SaveLlmOutcome::Invalid);
    };
    let origin = origin::current(writer, Stage::Claim, generator)?;
    let now = writer.now();
    let mut close = writer.prepare_cached(
        "UPDATE claim_judgment SET known_to = ?1
         WHERE source_claim_row_id = ?2 AND candidate_claim_row_id = ?3 AND known_to IS NULL",
    )?;
    let mut insert = writer.prepare_cached(
        "INSERT INTO claim_judgment(source_claim_row_id, candidate_claim_row_id, decision,
            origin_row_id, known_from) VALUES (?, ?, ?, ?, ?)",
    )?;
    let mut update = writer.prepare_cached(UPDATE_MARK)?;
    for (candidate, decision) in prepared.candidate_rows.into_iter().zip(decisions) {
        writer.check()?;
        close.execute(params![now, prepared.source, candidate])?;
        insert.execute(params![
            prepared.source,
            candidate,
            decision.as_str(),
            origin,
            now
        ])?;
        update.execute(params![prepared.mark, prepared.source, candidate])?;
    }
    Ok(SaveLlmOutcome::Published)
}
