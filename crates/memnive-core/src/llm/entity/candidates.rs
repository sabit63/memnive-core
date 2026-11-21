//! The union of name matches and the nearest Entities for each Vector field.

use super::super::ReadView;
use super::judge::{Pair, Vectors};
use crate::error::Result;
use crate::ids::ScopeId;
use crate::types::VectorTarget;
use rusqlite::params;
use std::collections::{BTreeMap, BTreeSet};

const FIELD_LIMIT: usize = 5;

pub(super) struct Candidates {
    names: BTreeMap<i64, String>,
    by_name: BTreeMap<String, Vec<i64>>,
    vectors: [Vectors; 2],
}

impl Candidates {
    pub(super) fn load(
        db: &ReadView<'_>,
        scope: ScopeId,
        at: i64,
        target: Option<&VectorTarget>,
    ) -> Result<Self> {
        let mut statement = db.prepare_cached(
            "SELECT row_id, name FROM entity WHERE scope_id = ? AND known_from <= ? ORDER BY row_id",
        )?;
        let mut rows = statement.query(params![scope, at])?;
        let mut names = BTreeMap::new();
        let mut by_name = BTreeMap::<String, Vec<i64>>::new();
        while let Some(row) = rows.next()? {
            db.check()?;
            let id = row.get(0)?;
            let name: String = row.get(1)?;
            let name = normalize_name(&name);
            by_name.entry(name.clone()).or_default().push(id);
            names.insert(id, name);
        }

        let mut vectors = [Vectors::default(), Vectors::default()];
        if let Some(target) = target {
            for (vectors, field) in vectors.iter_mut().zip(["name", "description"]) {
                db.check()?;
                *vectors = Vectors::load(
                    db,
                    target.id,
                    "SELECT e.row_id, v.embedding FROM entity_vector AS v
                     JOIN entity AS e ON e.row_id = v.entity_row_id
                     WHERE v.target_id = ? AND e.scope_id = ? AND e.known_from <= ? AND v.field = ?
                     ORDER BY e.row_id, v.chunk_index",
                    scope,
                    at,
                    Some(field),
                )?;
            }
        }
        Ok(Self {
            names,
            by_name,
            vectors,
        })
    }

    pub(super) fn rows(&self) -> impl Iterator<Item = i64> + '_ {
        self.names.keys().copied()
    }

    pub(super) fn same_name(&self, a: i64, b: i64) -> bool {
        self.names
            .get(&a)
            .zip(self.names.get(&b))
            .is_some_and(|(a, b)| a == b)
    }

    pub(super) fn for_entity(&self, db: &ReadView<'_>, source: i64) -> Result<BTreeSet<i64>> {
        let mut candidates = BTreeSet::new();
        if let Some(rows) = self
            .names
            .get(&source)
            .and_then(|name| self.by_name.get(name))
        {
            // Name matches are reciprocal. Enumerate them on the lower side only.
            for &row in &rows[rows.partition_point(|&row| row <= source)..] {
                db.check()?;
                candidates.insert(row);
            }
        }
        candidates.extend(
            self.vector_matches(db, source)?
                .into_iter()
                .filter(|&row| row > source || !self.same_name(source, row)),
        );
        Ok(candidates)
    }

    pub(super) fn contains(&self, db: &ReadView<'_>, pair: Pair) -> Result<bool> {
        if !self.names.contains_key(&pair.first) || !self.names.contains_key(&pair.second) {
            return Ok(false);
        }
        Ok(self.same_name(pair.first, pair.second)
            || self.vector_matches(db, pair.first)?.contains(&pair.second)
            || self.vector_matches(db, pair.second)?.contains(&pair.first))
    }

    /// Upper bound for the incoming and outgoing pairs of one Entity. The
    /// other endpoint must at least match its name or share an embedded field.
    pub(super) fn possible_peers(&self, db: &ReadView<'_>, entity: i64) -> Result<BTreeSet<i64>> {
        let mut peers = BTreeSet::new();
        if let Some(rows) = self
            .names
            .get(&entity)
            .and_then(|name| self.by_name.get(name))
        {
            for &row in rows {
                db.check()?;
                peers.insert(row);
            }
        }
        for vectors in &self.vectors {
            if vectors.has_row(entity) {
                for row in vectors.rows() {
                    db.check()?;
                    peers.insert(row);
                }
            }
        }
        peers.remove(&entity);
        Ok(peers)
    }

    fn vector_matches(&self, db: &ReadView<'_>, source: i64) -> Result<BTreeSet<i64>> {
        let mut candidates = BTreeSet::new();
        for vectors in &self.vectors {
            let query = vectors.query(db, source)?;
            if query.is_empty() {
                continue;
            }
            let mut best = Vec::new();
            for row in vectors.rows().filter(|&row| row != source) {
                db.check()?;
                if let Some(score) = vectors.score(db, &query, row)? {
                    best.push((score, row));
                    best.sort_unstable_by(|(a_score, a_row), (b_score, b_row)| {
                        b_score.total_cmp(a_score).then(a_row.cmp(b_row))
                    });
                    best.truncate(FIELD_LIMIT);
                }
            }
            candidates.extend(best.into_iter().map(|(_, row)| row));
        }
        Ok(candidates)
    }
}

fn normalize_name(name: &str) -> String {
    name.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}
