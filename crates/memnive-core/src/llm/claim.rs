//! One complete correction or withdrawal judgment for a directed Claim pair.

mod input;

#[cfg(test)]
mod tests;

pub use input::ClaimInput;

use super::entity::{Graph, has_pending_entity, judge, pending_entities};
use super::{LlmWork, Object, ReadView, Rebuilt, SaveLlmOutcome, Ticket, json_len};
use crate::db::{Reader, Writer, known_at};
use crate::error::Result;
use crate::hash::FieldHasher;
use crate::ids::{PromptFingerprint, ScopeId};
use crate::model::ClaimDecision;
use crate::text::{index::index_terms, validate_text};
use crate::types::{Stage, VectorTarget};
use judge::{Pair, PairKind, Vectors};
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

const NOTES_LIMIT: usize = 8_192;
const PUBLISHED_LINKS: &str = "SELECT ec.claim_row_id, ec.entity_row_id FROM entity_claim AS ec
     JOIN claim AS c ON c.row_id = ec.claim_row_id
     JOIN entity AS e ON e.row_id = ec.entity_row_id
     WHERE c.scope_id = ?1 AND e.scope_id = ?1 AND c.known_from <= ?2 AND e.known_from <= ?2";

pub(super) struct Prepared {
    pub(super) input: ClaimInput,
    pair: Pair,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ClaimResponse {
    pair: String,
    decision: String,
    notes: String,
    support_claims: [String; 2],
}

#[derive(Default)]
struct ClaimEntities {
    pending: BTreeSet<i64>,
    links: BTreeMap<i64, BTreeSet<i64>>,
}

impl ClaimEntities {
    fn load(
        db: &ReadView<'_>,
        scope: ScopeId,
        at: i64,
        target: Option<&VectorTarget>,
    ) -> Result<Self> {
        let mut entities = Self::default();
        let mut statement = db.prepare_cached(PUBLISHED_LINKS)?;
        let mut rows = statement.query(params![scope, at])?;
        while let Some(row) = rows.next()? {
            db.check()?;
            entities
                .links
                .entry(row.get(0)?)
                .or_default()
                .insert(row.get(1)?);
        }
        if !entities.links.is_empty() {
            entities.pending = pending_entities(db, scope, at, target)?;
        }
        Ok(entities)
    }

    fn blocked(&self, claim: i64) -> bool {
        self.links
            .get(&claim)
            .is_some_and(|entities| !entities.is_disjoint(&self.pending))
    }
}

struct ClaimRank {
    identities: BTreeSet<i64>,
    terms: BTreeSet<String>,
}

struct RankedCandidate {
    row: i64,
    shared_identity: bool,
    shared_terms: usize,
    similarity: Option<f64>,
}

pub(super) fn list(
    reader: &Reader<'_>,
    scopes: &[ScopeId],
    prompt: PromptFingerprint,
    vector_target: Option<&VectorTarget>,
    limit: u32,
) -> Result<Vec<LlmWork>> {
    let db = ReadView::Reader(reader);
    judge::validate_target(&db, vector_target)?;
    let at = known_at(reader, None)?;
    let mut work = Vec::new();
    let mut processed = db.prepare_cached(
        "SELECT candidate_claim_row_id FROM claim_judgment
         WHERE source_claim_row_id = ? AND known_to IS NULL AND prompt_fingerprint = ?",
    )?;
    for &scope in scopes {
        reader.check()?;
        let links = ClaimEntities::load(&db, scope, at, vector_target)?;
        let claims = claim_ranks(&db, scope, at, &links)?;
        if claims.len() < 2 {
            continue;
        }
        let failed = judge::failures(&db, scope, Stage::Claim)?;
        let vectors = if let Some(target) = vector_target {
            Vectors::load(
                &db,
                target.id,
                "SELECT c.row_id, v.embedding FROM claim_vector AS v
                 JOIN claim AS c ON c.row_id = v.claim_row_id
                 WHERE v.target_id = ? AND c.scope_id = ? AND c.known_from <= ?
                 ORDER BY c.row_id, v.chunk_index",
                scope,
                at,
                None,
            )?
        } else {
            Vectors::default()
        };

        for (&source, rank) in &claims {
            reader.check()?;
            let mut done = BTreeSet::<i64>::new();
            for row in processed.query_map(params![source, prompt], |row| row.get(0))? {
                reader.check()?;
                done.insert(row?);
            }
            let query = vectors.query(&db, source)?;
            let mut candidates = Vec::new();
            for (&row, candidate) in &claims {
                reader.check()?;
                let pair = Pair {
                    first: source,
                    second: row,
                };
                if source == row
                    || done.contains(&row)
                    || failed.contains(&pair.key(PairKind::Claim))
                {
                    continue;
                }
                candidates.push(RankedCandidate {
                    row,
                    shared_identity: !rank.identities.is_disjoint(&candidate.identities),
                    shared_terms: rank.terms.intersection(&candidate.terms).count(),
                    similarity: vectors.score(&db, &query, row)?,
                });
            }
            candidates.sort_unstable_by(|a, b| {
                b.shared_identity
                    .cmp(&a.shared_identity)
                    .then(b.shared_terms.cmp(&a.shared_terms))
                    .then_with(|| match (a.similarity, b.similarity) {
                        (Some(a), Some(b)) => b.total_cmp(&a),
                        (a, b) => b.is_some().cmp(&a.is_some()),
                    })
                    .then(a.row.cmp(&b.row))
            });
            let remaining = limit as usize - work.len();
            for candidate in candidates.into_iter().take(remaining) {
                reader.check()?;
                let key = Pair {
                    first: source,
                    second: candidate.row,
                }
                .key(PairKind::Claim);
                work.push(judge::work(scope, key));
            }
            if work.len() == limit as usize {
                return Ok(work);
            }
        }
    }
    Ok(work)
}

fn claim_ranks(
    db: &ReadView<'_>,
    scope: ScopeId,
    at: i64,
    links: &ClaimEntities,
) -> Result<BTreeMap<i64, ClaimRank>> {
    let graph = Graph::load(db, scope, at)?;
    let mut statement = db.prepare_cached(
        "SELECT row_id, text FROM claim WHERE scope_id = ? AND known_from <= ? ORDER BY row_id",
    )?;
    let mut rows = statement.query(params![scope, at])?;
    let mut claims = BTreeMap::new();
    while let Some(row) = rows.next()? {
        db.check()?;
        let id = row.get(0)?;
        if links.blocked(id) {
            continue;
        }
        let mut identities = BTreeSet::new();
        for &entity in links.links.get(&id).into_iter().flatten() {
            db.check()?;
            identities.insert(graph.identity(entity));
        }
        let text = row.get::<_, String>(1)?;
        let terms = index_terms(&text)?
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        claims.insert(id, ClaimRank { identities, terms });
    }
    Ok(claims)
}

pub(super) fn prepare(db: &ReadView<'_>, ticket: &Ticket) -> Result<Option<Rebuilt<Prepared>>> {
    let Some(pair) = Pair::from_key(ticket.target_key, PairKind::Claim) else {
        return Ok(None);
    };
    if !judge::validate_target(db, ticket.vector_target.as_ref())? {
        return Ok(None);
    }
    let prior: Option<(i64, PromptFingerprint)> = db
        .prepare_cached(
            "SELECT row_id, prompt_fingerprint FROM claim_judgment
             WHERE source_claim_row_id = ? AND candidate_claim_row_id = ? AND known_to IS NULL",
        )?
        .query_row(params![pair.first, pair.second], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?;
    if prior.is_some_and(|(_, prompt)| prompt == ticket.prompt) {
        return Ok(None);
    }

    let at = known_at(db, None)?;
    let Some((input, ids)) = input::load(db, ticket.scope_id, at, pair)? else {
        return Ok(None);
    };
    let mut statement = db.prepare_cached(&format!(
        "{PUBLISHED_LINKS} AND ec.claim_row_id IN (?3, ?4)"
    ))?;
    let mut entities = BTreeSet::new();
    for entity in statement.query_map(
        params![ticket.scope_id, at, pair.first, pair.second],
        |row| row.get::<_, i64>(1),
    )? {
        db.check()?;
        entities.insert(entity?);
    }
    if has_pending_entity(
        db,
        ticket.scope_id,
        at,
        ticket.vector_target.as_ref(),
        &entities,
    )? {
        return Ok(None);
    }
    let mut records = FieldHasher::new("claim-judgment-records");
    for id in ids {
        records.bytes(id.as_bytes());
    }
    judge::rebuilt(
        ticket,
        input,
        &mut records,
        prior.map(|(row, _)| row),
        |input| Prepared { input, pair },
    )
}

fn decision(response: &str, input: &ClaimInput) -> Result<Option<ClaimDecision>> {
    let Ok([Object(judgment)]) = serde_json::from_str::<[Object<ClaimResponse>; 1]>(response)
    else {
        return Ok(None);
    };
    let support = judgment.support_claims.each_ref().map(String::as_str);
    if judgment.pair != input.pair
        || (support != [input.source.id, input.candidate.id]
            && support != [input.candidate.id, input.source.id])
        || (!judgment.notes.is_empty()
            && validate_text("notes", &judgment.notes, NOTES_LIMIT).is_err())
        || json_len(&judgment.notes)? > NOTES_LIMIT
    {
        return Ok(None);
    }
    Ok(ClaimDecision::from_stored(&judgment.decision))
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
    let Some(decision) = decision(response, &input)? else {
        return Ok(SaveLlmOutcome::Invalid);
    };
    let now = writer.now();
    writer.execute(
        "UPDATE claim_judgment SET known_to = ?1
         WHERE source_claim_row_id = ?2 AND candidate_claim_row_id = ?3 AND known_to IS NULL",
        params![now, first, second],
    )?;
    writer.execute(
        "INSERT INTO claim_judgment(source_claim_row_id, candidate_claim_row_id, decision,
            prompt_fingerprint, known_from) VALUES (?, ?, ?, ?, ?)",
        params![first, second, decision.as_str(), ticket.prompt, now],
    )?;
    Ok(SaveLlmOutcome::Published)
}
