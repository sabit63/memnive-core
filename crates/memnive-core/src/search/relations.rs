use std::collections::{HashMap, HashSet, VecDeque};

use rusqlite::{Connection, OptionalExtension, named_params};

use super::candidates::{Candidate, Key, Snapshot, readable, table, visible};
use super::{ClaimChange, SearchRef, SearchValidity};
use crate::error::{Error, Result};
use crate::knowledge::visibility::{open_at, published_at};
use crate::model::ClaimDecision;
use crate::types::RecordKind::{self, Claim, Entity, Memory, Topic};

pub(super) struct CorrectionEntry {
    pub(super) rank: usize,
    pub(super) full_match: bool,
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
    ) -> Result<HashMap<Key, usize>> {
        let mut ranks = HashMap::new();
        let mut visited = HashSet::new();
        for (index, entry) in entries.iter().enumerate() {
            self.reader.check()?;
            let rank = index + 1;
            let members = if entry.key.kind == Entity {
                // The earliest matching entry gives every Claim in its
                // profile the best rank this profile can contribute.
                if visited.contains(&entry.key.row) {
                    continue;
                }
                let members = self.profile_members(entry.key.row)?;
                visited.extend(members.iter().copied());
                members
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

    pub(super) fn corrected_claim_entry_ranks(
        &self,
        entries: &[Candidate],
    ) -> Result<HashMap<Key, CorrectionEntry>> {
        let current_at = !self.input.scope.include_changed_claims
            && matches!(self.input.conditions.validity, Some(SearchValidity::At(_)));
        let mut ranks = HashMap::new();
        let mut ordinary_expansions = HashMap::<i64, u8>::new();
        let mut full_match_expansions = HashMap::<i64, u8>::new();
        for (index, entry) in entries.iter().enumerate() {
            self.reader.check()?;
            let rank = index + 1;
            let full_match = current_at && entry.matches_all_terms();
            let expanded_by = if full_match {
                &mut full_match_expansions
            } else {
                &mut ordinary_expansions
            };
            let mut queue = VecDeque::from([entry.key.row]);
            let mut visited = HashSet::from([entry.key.row]);
            while let Some(current) = queue.pop_front() {
                self.reader.check()?;
                // Each target can exclude only its own entry. Two earlier roots of
                // this class suffice, even in cycles. A later full match must still
                // propagate through rows already reached by partial matches.
                let count = expanded_by.entry(current).or_default();
                if *count == 2 {
                    continue;
                }
                *count += 1;
                for target in self.correction_targets(current)? {
                    self.reader.check()?;
                    if visited.insert(target) {
                        let source =
                            ranks
                                .entry(Key::new(Claim, target))
                                .or_insert(CorrectionEntry {
                                    rank,
                                    full_match: false,
                                });
                        source.full_match |= full_match;
                        queue.push_back(target);
                    }
                }
            }
        }
        Ok(ranks)
    }

    pub(super) fn correction_targets(&self, candidate_row: i64) -> Result<Vec<i64>> {
        let sql = correction_targets_sql();
        self.collect(
            &sql,
            named_params! {
                ":row": candidate_row,
                ":known_at": self.known_at,
                ":corrects": ClaimDecision::Corrects.as_str(),
                ":withdraws": ClaimDecision::Withdraws.as_str(),
            },
            |row| row.get(0),
        )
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

    pub(super) fn changes(&self, candidate: i64) -> Result<Vec<ClaimChange>> {
        let sql = format!(
            "SELECT p.claim_id, j.decision = :corrects FROM claim_judgment AS j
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
        }, |row| Ok((row.get(0)?, row.get::<_, bool>(1)?)))?
            .into_iter()
            .map(|(id, corrects)| {
                self.reader.check()?;
                Ok(if corrects {
                    ClaimChange::CorrectedBy(id)
                } else {
                    ClaimChange::WithdrawnBy(id)
                })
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

/// Selects the rows of `peer` one step from the `root` row `:row`: rows in
/// the Scope of the root and visible at `:known_at`, through judgments and
/// profile memberships open at `:known_at`. `None` when no step leads from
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
        (Claim, Claim) => Some(claim_peers_sql()),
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

/// Selects published Claims in the same Scope that correct or withdraw the
/// candidate Claim `:row` via an open judgment at `:known_at`.
pub(super) fn correction_targets_sql() -> String {
    format!(
        "SELECT p.row_id FROM claim_judgment AS j
         CROSS JOIN claim AS r ON r.row_id = j.candidate_claim_row_id
         CROSS JOIN claim AS p ON p.row_id = j.source_claim_row_id AND p.scope_id = r.scope_id
         WHERE j.candidate_claim_row_id = :row
           AND j.decision IN (:corrects, :withdraws)
           AND {} AND {}
         ORDER BY p.row_id",
        open_at("j"),
        published_at("p")
    )
}

/// Claims joined to the root Claim by an open correction or withdrawal, in
/// either direction.
fn claim_peers_sql() -> String {
    format!(
        "SELECT p.row_id FROM claim_judgment AS j
         JOIN claim AS r ON r.row_id = :row
         JOIN claim AS p ON p.scope_id = r.scope_id AND p.row_id =
            CASE j.source_claim_row_id WHEN :row THEN j.candidate_claim_row_id ELSE j.source_claim_row_id END
         WHERE (j.source_claim_row_id = :row OR j.candidate_claim_row_id = :row)
           AND j.decision IN ('{}', '{}') AND {} AND {}",
        ClaimDecision::Corrects.as_str(),
        ClaimDecision::Withdraws.as_str(),
        open_at("j"),
        published_at("p")
    )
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
