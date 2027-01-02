use std::collections::{HashMap, HashSet};

use rusqlite::{Connection, OptionalExtension, named_params};

use super::SearchRef;
use super::candidates::{Candidate, Key, Snapshot, readable, table, visible};
use super::rank::Channel;
use crate::error::{Error, Result};
use crate::knowledge::visibility::{open_at, published_at};
use crate::types::RecordKind::{self, Claim, Entity, Memory, Topic};

#[derive(Clone, Copy)]
pub(super) struct RelationEntry {
    pub(super) rank: usize,
    // None if any entry provides strong lexical or semantic evidence.
    pub(super) weak_weight: Option<f64>,
}

impl RelationEntry {
    fn new(entry: &Candidate, rank: usize) -> Self {
        let weak_weight = if entry.weak_lexical && entry.ranks[Channel::Semantic.index()].is_none()
        {
            entry.lexical.as_ref().map(|hit| hit.score)
        } else {
            None
        };
        Self { rank, weak_weight }
    }

    fn merge(&mut self, other: Self) {
        // The best rank and strongest weight can come from different entries.
        self.rank = self.rank.min(other.rank);
        self.weak_weight = self
            .weak_weight
            .zip(other.weak_weight)
            .map(|(a, b)| a.max(b));
    }
}

impl Snapshot<'_> {
    pub(super) fn resolve(&self, record: SearchRef) -> Result<Option<Key>> {
        let kind = record.kind();
        let sql = format!(
            "SELECT r.row_id FROM {} AS r WHERE r.{} = :id AND {} AND {}",
            table(kind),
            record.id_column(),
            visible("r", kind),
            readable("r")
        );
        Ok(self.reader.prepare_cached(&sql)?.query_row(
            named_params! { ":id": record.id_bytes().as_slice(), ":known_at": self.known_at, ":scopes": self.scopes },
            |row| Ok(Key::new(kind, row.get(0)?)),
        ).optional()?)
    }

    pub(super) fn neighbors(&self, root: Key) -> Result<HashSet<Key>> {
        if root.kind == Entity {
            require_membership(self.reader, root.row, self.known_at)?;
        }
        let mut neighbors = HashSet::new();
        for peer in [Memory, Claim, Topic, Entity] {
            self.reader.check()?;
            let Some(sql) = neighbors_sql(root.kind, peer)? else {
                continue;
            };
            let rows = self.collect(
                &sql,
                named_params! { ":row": root.row, ":known_at": self.known_at },
                |row| row.get(0),
            )?;
            neighbors.extend(rows.into_iter().map(|row| Key::new(peer, row)));
        }
        Ok(neighbors)
    }

    pub(super) fn links(&self, root: Key, peer: RecordKind) -> Result<Vec<i64>> {
        let sql = links_sql(root.kind, peer)?;
        self.collect(
            &sql,
            named_params! { ":row": root.row, ":known_at": self.known_at },
            |row| row.get(0),
        )
    }

    pub(super) fn related_claim_entry_ranks(
        &self,
        entries: &[Candidate],
    ) -> Result<HashMap<Key, RelationEntry>> {
        let mut ranks = HashMap::<Key, RelationEntry>::new();
        // A name or alias stands for the whole profile. A description says what one member did,
        // so it leads only to that member's own Claims.
        let spans_profile =
            |entry: &Candidate| entry.key.kind == Entity && entry.profile_wide_entry;
        let mut pending = HashMap::new();
        for (index, entry) in entries.iter().enumerate() {
            self.reader.check()?;
            if spans_profile(entry) {
                pending.insert(entry.key, RelationEntry::new(entry, index + 1));
            }
        }
        for (index, entry) in entries.iter().enumerate() {
            self.reader.check()?;
            let (best, members) = if spans_profile(entry) {
                let Some(mut best) = pending.remove(&entry.key) else {
                    continue;
                };
                // Aggregate every member matched by name before traversing the profile's links once.
                let members = self.profile_members(entry.key.row)?;
                for &member in &members {
                    if let Some(other) = pending.remove(&Key::new(Entity, member)) {
                        best.merge(other);
                    }
                }
                (best, members)
            } else {
                (RelationEntry::new(entry, index + 1), vec![entry.key.row])
            };
            for member in members {
                self.reader.check()?;
                for claim in self.links(Key::new(entry.key.kind, member), Claim)? {
                    self.reader.check()?;
                    ranks
                        .entry(Key::new(Claim, claim))
                        .and_modify(|current| current.merge(best))
                        .or_insert(best);
                }
            }
        }
        Ok(ranks)
    }

    pub(super) fn profile_members(&self, root: i64) -> Result<Vec<i64>> {
        let sql = format!(
            "SELECT peer.entity_row_id FROM entity_profile_member AS root
             CROSS JOIN entity_profile_member AS peer ON peer.profile_row_id = root.profile_row_id
             WHERE root.entity_row_id = :row AND {} AND {}
             ORDER BY peer.entity_row_id",
            open_at("root"),
            open_at("peer"),
        );
        let members = self.collect(
            &sql,
            named_params! { ":row": root, ":known_at": self.known_at },
            |row| row.get(0),
        )?;
        if members.is_empty() {
            return Err(Error::Corrupt("published Entity membership"));
        }
        Ok(members)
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

/// Selects the rows of `peer` one step from the `root` row `:row`: rows in
/// the Scope of the root and visible at `:known_at`, through profile memberships open at `:known_at`. `None` when no step leads from
/// `root` to `peer`. The statement binds only `:row` and `:known_at`, and
/// may return a row more than once.
///
/// `search` (`related_to`) and `related` both take their steps from here.
pub(crate) fn neighbors_sql(root: RecordKind, peer: RecordKind) -> Result<Option<String>> {
    Ok(match (root, peer) {
        (Memory, Claim)
        | (Claim, Memory | Topic | Entity)
        | (Topic, Claim | Entity)
        | (Entity, Claim | Topic) => Some(links_sql(root, peer)?),
        (Claim, Claim) => None,
        (Entity, Entity) => Some(profile_peers_sql()),
        (Memory, Memory | Topic | Entity) | (Topic, Memory | Topic) | (Entity, Memory) => None,
    })
}

/// Refuses a published Entity without a profile membership open at
/// `known_at`: every published Entity belongs to a profile.
pub(crate) fn require_membership(db: &Connection, entity_row: i64, known_at: i64) -> Result<()> {
    let sql = format!(
        "SELECT EXISTS (SELECT 1 FROM entity_profile_member AS m WHERE m.entity_row_id = :row AND {})",
        open_at("m")
    );
    let open: bool = db.prepare_cached(&sql)?.query_row(
        named_params! { ":row": entity_row, ":known_at": known_at },
        |row| row.get(0),
    )?;
    if open {
        Ok(())
    } else {
        Err(Error::Corrupt("published Entity membership"))
    }
}

/// The other members of the profile the root Entity belongs to.
fn profile_peers_sql() -> String {
    format!(
        "SELECT p.row_id FROM entity_profile_member AS root
         CROSS JOIN entity AS r ON r.row_id = root.entity_row_id
         CROSS JOIN entity_profile_member AS peer ON peer.profile_row_id = root.profile_row_id
         CROSS JOIN entity AS p ON p.row_id = peer.entity_row_id AND p.scope_id = r.scope_id
         WHERE root.entity_row_id = :row AND peer.entity_row_id <> :row AND {} AND {} AND {}",
        open_at("root"),
        open_at("peer"),
        published_at("p")
    )
}

pub(super) fn links_sql(root: RecordKind, peer: RecordKind) -> Result<String> {
    // Without a fixed join order, SQLite can start from a peer Scope index
    // and scan every Topic or Entity in that Scope.
    // Topic–Entity edges are derived from a published Claim shared by both.
    let (path, peer_join) = match (root, peer) {
        (Memory, Claim) => (
            "CROSS JOIN claim_evidence AS l ON l.input_row_id = r.row_id",
            "l.claim_row_id",
        ),
        (Claim, Memory) => (
            "CROSS JOIN claim_evidence AS l ON l.claim_row_id = r.row_id",
            "l.input_row_id",
        ),
        (Claim, Topic) => (
            "CROSS JOIN topic_member AS l ON l.claim_row_id = r.row_id",
            "l.topic_row_id",
        ),
        (Claim, Entity) => (
            "CROSS JOIN entity_claim AS l ON l.claim_row_id = r.row_id",
            "l.entity_row_id",
        ),
        (Topic, Claim) => (
            "CROSS JOIN topic_member AS l ON l.topic_row_id = r.row_id",
            "l.claim_row_id",
        ),
        (Entity, Claim) => (
            "CROSS JOIN entity_claim AS l ON l.entity_row_id = r.row_id",
            "l.claim_row_id",
        ),
        (Topic, Entity) => (
            "CROSS JOIN topic_member AS m ON m.topic_row_id = r.row_id
             CROSS JOIN claim AS c ON c.row_id = m.claim_row_id AND c.scope_id = r.scope_id
             CROSS JOIN entity_claim AS l ON l.claim_row_id = c.row_id",
            "l.entity_row_id",
        ),
        (Entity, Topic) => (
            "CROSS JOIN entity_claim AS m ON m.entity_row_id = r.row_id
             CROSS JOIN claim AS c ON c.row_id = m.claim_row_id AND c.scope_id = r.scope_id
             CROSS JOIN topic_member AS l ON l.claim_row_id = c.row_id",
            "l.topic_row_id",
        ),
        _ => return Err(Error::Corrupt("unsupported search relation")),
    };
    let shared_claim = if matches!((root, peer), (Topic, Entity) | (Entity, Topic)) {
        format!("AND {}", published_at("c"))
    } else {
        String::new()
    };
    Ok(format!(
        "SELECT DISTINCT p.row_id FROM {} AS r {path}
         CROSS JOIN {} AS p ON p.row_id = {peer_join} AND p.scope_id = r.scope_id
         WHERE r.row_id = :row AND {} {shared_claim} ORDER BY p.row_id",
        table(root),
        table(peer),
        visible("p", peer)
    ))
}
