use std::collections::{HashMap, HashSet};

use rusqlite::{OptionalExtension, named_params};

use super::candidates::{Candidate, Key, Snapshot, readable, table, visible};
use super::{ClaimChange, SearchRef};
use crate::error::{Error, Result};
use crate::knowledge::visibility::{open_at, published_at};
use crate::model::{ClaimDecision, EntityDecision};
use crate::types::RecordKind::{self, Claim, Entity, Memory, Topic};

impl Snapshot<'_> {
    pub(super) fn resolve(&self, record: SearchRef) -> Result<Option<Key>> {
        let (kind, column, id) = match &record {
            SearchRef::Memory(id) => (Memory, "input_id", id.as_bytes()),
            SearchRef::Claim(id) => (Claim, "claim_id", id.as_bytes()),
            SearchRef::Topic(id) => (Topic, "topic_id", id.as_bytes()),
            SearchRef::Entity(id) => (Entity, "entity_id", id.as_bytes()),
        };
        let sql = format!(
            "SELECT r.row_id FROM {} AS r WHERE r.{column} = :id AND {} AND {}",
            table(kind),
            visible("r", kind),
            readable("r")
        );
        Ok(self.reader.prepare_cached(&sql)?.query_row(
            named_params! { ":id": id.as_slice(), ":known_at": self.known_at, ":scopes": self.scopes },
            |row| Ok(Key::new(kind, row.get(0)?)),
        ).optional()?)
    }

    pub(super) fn neighbors(&self, root: Key) -> Result<HashSet<Key>> {
        let kinds: &[RecordKind] = match root.kind {
            Memory => &[Claim],
            Claim => &[Memory, Topic, Entity],
            Topic => &[Claim, Entity],
            Entity => &[Claim, Topic],
        };
        let mut neighbors = HashSet::new();
        for &kind in kinds {
            for row in self.links(root, kind)? {
                self.reader.check()?;
                neighbors.insert(Key::new(kind, row));
            }
        }
        let judgments = match root.kind {
            Claim => self.claim_peers(root.row)?,
            Entity => self.entity_peers(root.row, false)?,
            Memory | Topic => Vec::new(),
        };
        for row in judgments {
            self.reader.check()?;
            neighbors.insert(Key::new(root.kind, row));
        }
        Ok(neighbors)
    }

    pub(super) fn links(&self, root: Key, peer: RecordKind) -> Result<Vec<i64>> {
        // Topic–Entity edges are derived from a published Claim shared by both.
        let (path, peer_join) = match (root.kind, peer) {
            (Memory, Claim) => (
                "JOIN claim_evidence AS l ON l.input_row_id = r.row_id",
                "l.claim_row_id",
            ),
            (Claim, Memory) => (
                "JOIN claim_evidence AS l ON l.claim_row_id = r.row_id",
                "l.input_row_id",
            ),
            (Claim, Topic) => (
                "JOIN topic_member AS l ON l.claim_row_id = r.row_id",
                "l.topic_row_id",
            ),
            (Claim, Entity) => (
                "JOIN entity_claim AS l ON l.claim_row_id = r.row_id",
                "l.entity_row_id",
            ),
            (Topic, Claim) => (
                "JOIN topic_member AS l ON l.topic_row_id = r.row_id",
                "l.claim_row_id",
            ),
            (Entity, Claim) => (
                "JOIN entity_claim AS l ON l.entity_row_id = r.row_id",
                "l.claim_row_id",
            ),
            (Topic, Entity) => (
                "JOIN topic_member AS m ON m.topic_row_id = r.row_id
                 JOIN claim AS c ON c.row_id = m.claim_row_id AND c.scope_id = r.scope_id
                 JOIN entity_claim AS l ON l.claim_row_id = c.row_id",
                "l.entity_row_id",
            ),
            (Entity, Topic) => (
                "JOIN entity_claim AS m ON m.entity_row_id = r.row_id
                 JOIN claim AS c ON c.row_id = m.claim_row_id AND c.scope_id = r.scope_id
                 JOIN topic_member AS l ON l.claim_row_id = c.row_id",
                "l.topic_row_id",
            ),
            _ => return Err(Error::Corrupt("unsupported search relation")),
        };
        let shared_claim = if matches!((root.kind, peer), (Topic, Entity) | (Entity, Topic)) {
            format!("AND {}", published_at("c"))
        } else {
            String::new()
        };
        let sql = format!(
            "SELECT DISTINCT p.row_id FROM {} AS r {path}
             JOIN {} AS p ON p.row_id = {peer_join} AND p.scope_id = r.scope_id
             WHERE r.row_id = :row AND {} {shared_claim} ORDER BY p.row_id",
            table(root.kind),
            table(peer),
            visible("p", peer)
        );
        self.collect(
            &sql,
            named_params! { ":row": root.row, ":known_at": self.known_at },
            |row| row.get(0),
        )
    }

    pub(super) fn related_claim_entry_ranks(
        &self,
        entries: &[Candidate],
    ) -> Result<HashMap<Key, usize>> {
        let mut ranks = HashMap::new();
        let mut visited = HashSet::new();
        for (index, entry) in entries.iter().enumerate() {
            self.reader.check()?;
            let rank = index + 1;
            let members = if entry.key.kind == Entity {
                // The earliest matching entry gives every Claim in its
                // component the best rank this component can contribute.
                self.same_component(entry.key.row, &mut visited)?
            } else {
                vec![entry.key.row]
            };
            for member in members {
                self.reader.check()?;
                for claim in self.links(Key::new(entry.key.kind, member), Claim)? {
                    self.reader.check()?;
                    ranks.entry(Key::new(Claim, claim)).or_insert(rank);
                }
            }
        }
        Ok(ranks)
    }

    pub(super) fn same_component(&self, root: i64, visited: &mut HashSet<i64>) -> Result<Vec<i64>> {
        if !visited.insert(root) {
            return Ok(Vec::new());
        }
        let mut component = vec![root];
        let mut next = 0;
        while next < component.len() {
            self.reader.check()?;
            for peer in self.entity_peers(component[next], true)? {
                self.reader.check()?;
                if visited.insert(peer) {
                    component.push(peer);
                }
            }
            next += 1;
        }
        Ok(component)
    }

    fn entity_peers(&self, root: i64, same_only: bool) -> Result<Vec<i64>> {
        let sql = format!(
            "SELECT p.row_id FROM entity_judgment AS j
             JOIN entity AS r ON r.row_id = :row
             JOIN entity AS p ON p.scope_id = r.scope_id AND p.row_id =
                CASE j.left_entity_row_id WHEN :row THEN j.right_entity_row_id ELSE j.left_entity_row_id END
             WHERE (j.left_entity_row_id = :row OR j.right_entity_row_id = :row)
               AND (j.decision = :same OR (NOT :same_only AND j.decision = :different))
               AND {} AND {}",
            open_at("j"), published_at("p")
        );
        self.collect(&sql, named_params! {
            ":row": root, ":known_at": self.known_at, ":same_only": same_only,
            ":same": EntityDecision::Same.as_str(), ":different": EntityDecision::Different.as_str(),
        }, |row| row.get(0))
    }

    fn claim_peers(&self, root: i64) -> Result<Vec<i64>> {
        let sql = format!(
            "SELECT p.row_id FROM claim_judgment AS j
             JOIN claim AS r ON r.row_id = :row
             JOIN claim AS p ON p.scope_id = r.scope_id AND p.row_id =
                CASE j.source_claim_row_id WHEN :row THEN j.candidate_claim_row_id ELSE j.source_claim_row_id END
             WHERE (j.source_claim_row_id = :row OR j.candidate_claim_row_id = :row)
               AND j.decision IN (:corrects, :withdraws) AND {} AND {}",
            open_at("j"), published_at("p")
        );
        self.collect(&sql, named_params! {
            ":row": root, ":known_at": self.known_at,
            ":corrects": ClaimDecision::Corrects.as_str(), ":withdraws": ClaimDecision::Withdraws.as_str(),
        }, |row| row.get(0))
    }

    pub(super) fn changes(&self, candidate: i64) -> Result<Vec<ClaimChange>> {
        let sql = format!(
            "SELECT p.claim_id, j.decision FROM claim_judgment AS j
             JOIN claim AS r ON r.row_id = j.candidate_claim_row_id
             JOIN claim AS p ON p.row_id = j.source_claim_row_id AND p.scope_id = r.scope_id
             WHERE j.candidate_claim_row_id = :row AND j.decision IN (:corrects, :withdraws)
               AND {} AND {} ORDER BY j.known_from DESC, j.row_id DESC",
            open_at("j"),
            published_at("p")
        );
        self.collect(&sql, named_params! {
            ":row": candidate, ":known_at": self.known_at,
            ":corrects": ClaimDecision::Corrects.as_str(), ":withdraws": ClaimDecision::Withdraws.as_str(),
        }, |row| Ok((row.get(0)?, row.get::<_, String>(1)?)))?
            .into_iter()
            .map(|(id, decision)| {
                self.reader.check()?;
                match ClaimDecision::from_stored(&decision) {
                    Some(ClaimDecision::Corrects) => Ok(ClaimChange::CorrectedBy(id)),
                    Some(ClaimDecision::Withdraws) => Ok(ClaimChange::WithdrawnBy(id)),
                    _ => Err(Error::Corrupt("unexpected search Claim change")),
                }
            })
            .collect()
    }

    pub(super) fn claim_targets(&self, claim: i64) -> Result<Vec<i64>> {
        let sql = format!(
            "SELECT p.row_id FROM entity_claim AS l
             JOIN claim AS r ON r.row_id = l.claim_row_id
             JOIN entity AS p ON p.row_id = l.entity_row_id AND p.scope_id = r.scope_id
             WHERE r.row_id = :row AND l.is_target = 1 AND {}",
            published_at("p")
        );
        self.collect(
            &sql,
            named_params! {":row": claim, ":known_at": self.known_at},
            |row| row.get(0),
        )
    }
}
