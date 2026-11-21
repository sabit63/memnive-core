//! Persists identity candidates when an Entity is published or embedded.

use super::super::ReadView;
use super::judge::{Pair, Vectors};
use crate::db::Writer;
use crate::error::Result;
use crate::ids::{ScopeId, TargetId};
use crate::vector::{EntityField, math};
use rusqlite::{OptionalExtension, Statement, params};
use std::collections::HashMap;
use std::collections::hash_map::Entry;

const FIELD_LIMIT: usize = 5;
const INSERT_PAIR: &str =
    "INSERT INTO entity_candidate(left_entity_row_id, right_entity_row_id) VALUES (?, ?)
     ON CONFLICT(left_entity_row_id, right_entity_row_id) DO NOTHING";

fn insert_pair(insert: &mut Statement<'_>, a: i64, b: i64) -> Result<()> {
    let pair = Pair::ordered(a, b);
    insert.execute(params![pair.first, pair.second])?;
    Ok(())
}

/// Writes name matches for Entities published by this transaction.
pub(crate) fn write_name_candidates(writer: &Writer<'_>, scope: ScopeId) -> Result<()> {
    let now = writer.now();
    let mut select = writer
        .prepare_cached("SELECT row_id, name FROM entity WHERE scope_id = ? AND known_from = ?")?;
    let mut rows = select.query(params![scope, now])?;
    let mut published = HashMap::<String, Vec<i64>>::new();
    while let Some(row) = rows.next()? {
        writer.check()?;
        published
            .entry(normalize_name(&row.get::<_, String>(1)?))
            .or_default()
            .push(row.get(0)?);
    }
    if published.is_empty() {
        return Ok(());
    }

    let mut select = writer.prepare_cached(
        "SELECT row_id, name, known_from FROM entity WHERE scope_id = ? AND known_from IS NOT NULL",
    )?;
    let mut rows = select.query([scope])?;
    let mut insert = writer.prepare_cached(INSERT_PAIR)?;
    while let Some(row) = rows.next()? {
        writer.check()?;
        let peer: i64 = row.get(0)?;
        let published_now = row.get::<_, i64>(2)? == now;
        if let Some(matches) = published.get(&normalize_name(&row.get::<_, String>(1)?)) {
            for &entity in matches {
                writer.check()?;
                // When both endpoints were just published, visit the pair once.
                if !published_now || entity < peer {
                    insert_pair(&mut insert, entity, peer)?;
                }
            }
        }
    }
    Ok(())
}

fn normalize_name(name: &str) -> String {
    name.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// The peer Vectors loaded so far by one save call.
#[derive(Default)]
pub(crate) struct VectorCandidates(HashMap<(ScopeId, TargetId, EntityField), Vectors>);

impl VectorCandidates {
    /// Writes the nearest peers for a newly saved Entity field and adds its
    /// chunks to the cache for the remaining saves in this transaction.
    pub(crate) fn record(
        &mut self,
        writer: &Writer<'_>,
        target: TargetId,
        field: EntityField,
        entity: i64,
        query: &[impl AsRef<[f32]>],
    ) -> Result<()> {
        let scope: Option<ScopeId> = writer
            .prepare_cached(
                "SELECT scope_id FROM entity WHERE row_id = ? AND known_from IS NOT NULL",
            )?
            .query_row([entity], |row| row.get(0))
            .optional()?;
        let Some(scope) = scope else {
            return Ok(());
        };
        let db = ReadView::Writer(writer);
        let peers = match self.0.entry((scope, target, field)) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(Vectors::load(
                &db,
                "SELECT e.row_id, v.embedding FROM entity_vector AS v
                 JOIN entity AS e ON e.row_id = v.entity_row_id
                 WHERE v.target_id = ? AND e.scope_id = ? AND v.field = ?
                   AND e.known_from IS NOT NULL AND e.row_id <> ?
                 ORDER BY e.row_id, v.chunk_index",
                params![target, scope, field.as_str(), entity],
            )?),
        };

        let mut nearest: Vec<(f64, i64)> = Vec::with_capacity(FIELD_LIMIT);
        for peer in peers.rows() {
            writer.check()?;
            if let Some(score) = peers.score(&db, query, peer)? {
                let index = nearest.partition_point(|&(prior, row)| {
                    prior.total_cmp(&score).is_gt() || (prior == score && row < peer)
                });
                if index < FIELD_LIMIT {
                    if nearest.len() == FIELD_LIMIT {
                        nearest.pop();
                    }
                    nearest.insert(index, (score, peer));
                }
            }
        }

        let mut insert = writer.prepare_cached(INSERT_PAIR)?;
        for (_, peer) in nearest {
            writer.check()?;
            insert_pair(&mut insert, entity, peer)?;
        }
        let mut chunks = Vec::with_capacity(query.len());
        for vector in query {
            writer.check()?;
            chunks.push(math::encode(vector.as_ref()));
        }
        peers.insert(entity, chunks);
        Ok(())
    }
}
