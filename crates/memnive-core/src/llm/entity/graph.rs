//! Components of current same judgments, excluding internal contradictions.

use super::super::ReadView;
use crate::error::Result;
use crate::ids::ScopeId;
use crate::model::EntityDecision;
use rusqlite::params;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default)]
pub(in crate::llm) struct Graph {
    groups: BTreeMap<i64, Vec<i64>>,
    anchors: BTreeMap<i64, i64>,
}

impl Graph {
    pub(in crate::llm) fn load(db: &ReadView<'_>, scope: ScopeId, at: i64) -> Result<Self> {
        let mut statement = db.prepare_cached(
            "SELECT j.left_entity_row_id, j.right_entity_row_id, j.decision
             FROM entity_judgment AS j
             JOIN entity AS l ON l.row_id = j.left_entity_row_id
             JOIN entity AS r ON r.row_id = j.right_entity_row_id
             WHERE l.scope_id = ?1 AND r.scope_id = ?1
                 AND l.known_from <= ?2 AND r.known_from <= ?2
                 AND j.known_to IS NULL AND j.decision IN (?3, ?4)",
        )?;
        let mut rows = statement.query(params![
            scope,
            at,
            EntityDecision::Same.as_str(),
            EntityDecision::Different.as_str(),
        ])?;
        let mut same = BTreeMap::<i64, Vec<i64>>::new();
        let mut different = Vec::new();
        while let Some(row) = rows.next()? {
            db.check()?;
            let (left, right): (i64, i64) = (row.get(0)?, row.get(1)?);
            if row.get::<_, String>(2)? == EntityDecision::Same.as_str() {
                same.entry(left).or_default().push(right);
                same.entry(right).or_default().push(left);
            } else {
                different.push((left, right));
            }
        }

        let mut graph = Self::default();
        for &anchor in same.keys() {
            db.check()?;
            if graph.anchors.contains_key(&anchor) {
                continue;
            }
            let mut stack = vec![anchor];
            let mut members = Vec::new();
            graph.anchors.insert(anchor, anchor);
            while let Some(row) = stack.pop() {
                db.check()?;
                members.push(row);
                for &neighbor in &same[&row] {
                    db.check()?;
                    if let std::collections::btree_map::Entry::Vacant(entry) =
                        graph.anchors.entry(neighbor)
                    {
                        entry.insert(anchor);
                        stack.push(neighbor);
                    }
                }
            }
            members.sort_unstable();
            graph.groups.insert(anchor, members);
        }

        let mut conflicts = BTreeSet::new();
        for (left, right) in different {
            db.check()?;
            if let Some(&anchor) = graph.anchors.get(&left)
                && graph.anchors.get(&right) == Some(&anchor)
            {
                conflicts.insert(anchor);
            }
        }
        for anchor in conflicts {
            db.check()?;
            if let Some(members) = graph.groups.remove(&anchor) {
                for row in members {
                    db.check()?;
                    graph.anchors.remove(&row);
                }
            }
        }
        Ok(graph)
    }

    pub(in crate::llm) fn groups(&self) -> impl Iterator<Item = &[i64]> {
        self.groups.values().map(Vec::as_slice)
    }

    pub(in crate::llm) fn contains(&self, members: &[i64]) -> bool {
        members
            .first()
            .and_then(|row| self.groups.get(row))
            .is_some_and(|group| group == members)
    }

    pub(in crate::llm) fn identity(&self, row: i64) -> i64 {
        self.anchors.get(&row).copied().unwrap_or(row)
    }
}
