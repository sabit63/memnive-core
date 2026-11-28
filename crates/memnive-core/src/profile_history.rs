//! Reading the historical graph of a shared profile in a single snapshot.

mod graph;
mod period;

use crate::db::{self, Reader};
use crate::hash::FieldHasher;
use crate::knowledge::{collect, profile_row, visibility::published_at};
use crate::profiles::cursor::{self, Key, Page};
use crate::{
    Cancel, ClaimDecision, ClaimId, ClaimView, Core, EntityClaim, EntityId, Error, Result, ScopeId,
    TopicCategory, TopicId,
};
use rusqlite::{OptionalExtension, named_params};
use std::collections::BTreeMap;

/// The input of `profile_history`.
#[derive(Clone, Debug)]
pub struct ProfileHistoryInput {
    /// The Scope of the Entity. Its profile and their records are in it too.
    pub scope_id: ScopeId,
    /// An Entity of the profile to read.
    pub entity: EntityId,
    /// The record time; the time of the last write when absent. Pass the
    /// same option on continuation, even when it was clamped.
    pub known_at: Option<i64>,
    /// The most Entities (1 to 100; 20 when absent).
    pub limit: Option<u32>,
    /// The cursor of the previous page.
    pub cursor: Option<String>,
}

impl ProfileHistoryInput {
    /// The first page for an Entity, at the latest record time.
    #[must_use]
    pub const fn new(scope_id: ScopeId, entity: EntityId) -> Self {
        Self {
            scope_id,
            entity,
            known_at: None,
            limit: None,
            cursor: None,
        }
    }
}

/// A span of record time. It includes `known_from` and excludes `known_to`.
/// `known_to` is absent while the span is open at the read's `known_at`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordPeriod {
    /// Inclusive start in UTC Unix milliseconds.
    pub known_from: i64,
    /// Exclusive end, absent when the period is still open at the snapshot.
    pub known_to: Option<i64>,
}

/// One page of the graph of one shared profile over record time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileHistory {
    /// The record time that was used.
    pub known_at: i64,
    /// Every name version of the profile, oldest first.
    pub names: Vec<ProfileNameHistory>,
    /// The Entities, the one that joined last first.
    pub entities: Vec<EntityHistory>,
    /// The Claims related to those Entities.
    pub claims: Vec<ClaimHistory>,
    /// The Topics that hold those Claims.
    pub topics: Vec<TopicHistory>,
    /// The corrections and withdrawals that touch those Claims.
    pub judgments: Vec<JudgmentHistory>,
    /// The cursor of the page of Entities that joined earlier, if any.
    pub next_cursor: Option<String>,
}

/// One version of the shared profile name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileNameHistory {
    /// The recorded name.
    pub name: String,
    /// When this version supplied the profile name.
    pub period: RecordPeriod,
}

/// A member of the shared profile, including members that have since left.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntityHistory {
    /// The Entity ID.
    pub id: EntityId,
    /// The recorded name.
    pub name: String,
    /// The published Entity description.
    pub description: Option<String>,
    /// When the Entity was published, in UTC Unix milliseconds.
    pub known_from: i64,
    /// The related Claims. The page returns every one of them.
    pub claims: Vec<EntityClaim>,
    /// When the Entity belonged to this profile.
    pub present: Vec<RecordPeriod>,
}

/// A Claim reached through the members on this page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaimHistory {
    /// The Claim as returned by [`Core::get_knowledge`].
    pub claim: ClaimView,
    /// The related Entities that belong to another profile at the read's
    /// `known_at`.
    pub others: Vec<OtherEntity>,
    /// When this record was in the graph reached through this page.
    pub present: Vec<RecordPeriod>,
}

/// A related Entity outside the profile at the requested record time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OtherEntity {
    /// The Entity ID.
    pub id: EntityId,
    /// The recorded name.
    pub name: String,
    /// The name of its profile at the read's `known_at`, if it still exists.
    pub profile_name: Option<String>,
}

/// A Topic containing one or more Claims on this page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TopicHistory {
    /// The Topic ID.
    pub id: TopicId,
    /// The Topic title.
    pub title: String,
    /// The kind of knowledge the Topic gathers.
    pub category: TopicCategory,
    /// When the Topic was published, in UTC Unix milliseconds.
    pub known_from: i64,
    /// The member Claims that the page returns.
    pub claims: Vec<ClaimId>,
    /// When this record was in the graph reached through this page.
    pub present: Vec<RecordPeriod>,
}

/// A correction or withdrawal touching at least one Claim on this page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JudgmentHistory {
    /// The Claim that corrects or withdraws.
    pub source: ClaimId,
    /// The Claim that is corrected or withdrawn.
    pub candidate: ClaimId,
    /// `Corrects` or `Withdraws`.
    pub decision: ClaimDecision,
    /// When this record was in the graph reached through this page.
    pub present: Vec<RecordPeriod>,
}

/// An Entity's Claims travel together, even if the first Entity exceeds this budget.
const CLAIM_LIMIT: usize = 2_000;

impl Core {
    /// Reads one page of the historical graph of the Entity's profile at the record time.
    /// Returns `None` if the anchor Entity is absent at that time in the requested Scope.
    ///
    /// # Errors
    /// Returns input, Scope, cancellation, membership and cursor errors as in [`Core::related`].
    pub fn profile_history(
        &self,
        input: &ProfileHistoryInput,
        cancel: &Cancel,
    ) -> Result<Option<ProfileHistory>> {
        cancel.check()?;
        let limit = cursor::limit(input.limit)?;
        let fingerprint = FieldHasher::new("profile-history-v1")
            .bytes(input.scope_id.as_bytes())
            .bytes(input.entity.as_bytes())
            .optional_int(input.known_at)
            .finish();
        let page = Page::new(
            "profile_history:",
            input.known_at,
            fingerprint,
            input.cursor.as_deref(),
        )?;
        self.read(cancel, |reader| {
            let scope = input.scope_id;
            let (known_at, restore_id) = page.snapshot(reader, &[scope])?;
            if page.after().is_some() && !db::scope_exists(reader, scope)? {
                return Ok(None);
            }
            let entity = reader
                .prepare_cached(&format!(
                    "SELECT e.row_id FROM entity e WHERE scope_id=:scope AND entity_id=:id AND {}",
                    published_at("e")
                ))?
                .query_row(
                    named_params! {":scope":scope,":id":input.entity,":known_at":known_at},
                    |r| r.get(0),
                )
                .optional()?;
            let Some(entity) = entity else {
                return Ok(None);
            };
            let profile = profile_row(reader, scope, entity, known_at)?;
            let history = HistoryRead {
                reader,
                scope,
                profile,
                known_at,
            };
            Ok(Some(history.page(&page, limit, restore_id)?))
        })
    }
}

struct HistoryRead<'a, 'db> {
    reader: &'a Reader<'db>,
    scope: ScopeId,
    profile: i64,
    known_at: i64,
}

struct LinkedClaim {
    row: i64,
    link: EntityClaim,
    published: i64,
}

struct PageClaim {
    id: ClaimId,
    present: Vec<RecordPeriod>,
}

impl HistoryRead<'_, '_> {
    fn page(&self, page: &Page, limit: u32, restore_id: [u8; 16]) -> Result<ProfileHistory> {
        let members = self.members(page.after(), limit + 1)?;
        let mut claims = BTreeMap::<i64, PageClaim>::new();
        let mut selected = Vec::new();
        let mut last = None;
        let mut more = false;
        for (key, mut entity) in members {
            if selected.len() == limit as usize {
                more = true;
                break;
            }
            entity.present = self.membership(key.row)?;
            let links = self.links(key.row)?;
            // A Claim contributes only if its publication overlaps this member's
            // presence. Count distinct returned Claims before accepting the Entity.
            let last_span = entity
                .present
                .last()
                .ok_or(Error::Corrupt("empty member history"))?;
            let visible = links
                .iter()
                .filter(|link| last_span.since(link.published).is_some());
            let added = visible
                .clone()
                .filter(|link| !claims.contains_key(&link.row))
                .count();
            if !selected.is_empty() && claims.len() + added > CLAIM_LIMIT {
                more = true;
                break;
            }
            for link in visible {
                self.reader.check()?;
                claims
                    .entry(link.row)
                    .or_insert_with(|| PageClaim {
                        id: link.link.claim_id,
                        present: Vec::new(),
                    })
                    .present
                    .extend(
                        entity
                            .present
                            .iter()
                            .filter_map(|p| p.since(link.published)),
                    );
            }
            last = Some(key);
            selected.push((entity, links));
        }
        let next_cursor = last
            .filter(|_| more)
            .map(|key| page.next(key, self.known_at, restore_id))
            .transpose()?;
        let mut entities = Vec::with_capacity(selected.len());
        for (mut entity, links) in selected {
            self.reader.check()?;
            entity.claims = links
                .into_iter()
                .filter(|link| claims.contains_key(&link.row))
                .map(|link| link.link)
                .collect();
            entities.push(entity);
        }
        for claim in claims.values_mut() {
            self.reader.check()?;
            period::merge(&mut claim.present);
        }
        let (topics, judgments) = self.relations(&claims)?;
        let mut views = Vec::with_capacity(claims.len());
        for (row, claim) in claims {
            self.reader.check()?;
            let view = crate::knowledge::claim(self.reader, self.scope, claim.id, self.known_at)?
                .ok_or(Error::Corrupt("missing profile history Claim"))?;
            views.push(ClaimHistory {
                claim: view,
                present: claim.present,
                others: self.others(row)?,
            });
        }
        Ok(ProfileHistory {
            known_at: self.known_at,
            names: self.names()?,
            entities,
            claims: views,
            topics,
            judgments,
            next_cursor,
        })
    }

    fn members(&self, after: Option<Key>, take: u32) -> Result<Vec<(Key, EntityHistory)>> {
        let sql = format!(
            "SELECT max(m.known_from) AS joined, e.row_id, e.entity_id, e.name, e.description, e.known_from
             FROM entity_profile_member m CROSS JOIN entity e ON e.row_id = m.entity_row_id
             WHERE m.profile_row_id = :profile AND e.scope_id = :scope AND {} AND {}
               AND (m.known_to IS NULL OR m.known_from < m.known_to)
             GROUP BY m.entity_row_id
             HAVING :at IS NULL OR (joined, e.row_id) < (:at, :row)
             ORDER BY joined DESC, e.row_id DESC LIMIT :take",
            published_at("m"), published_at("e"),
        );
        collect(
            self.reader,
            &sql,
            named_params! {
                ":profile": self.profile, ":scope": self.scope, ":known_at": self.known_at,
                ":at": after.map(|key| key.at), ":row": after.map(|key| key.row), ":take": take,
            },
            |r| {
                let key = Key {
                    at: r.get(0)?,
                    row: r.get(1)?,
                };
                let entity = EntityHistory {
                    id: r.get(2)?,
                    name: r.get(3)?,
                    description: r.get(4)?,
                    known_from: r.get(5)?,
                    claims: Vec::new(),
                    present: Vec::new(),
                };
                Ok((key, entity))
            },
        )
    }

    fn names(&self) -> Result<Vec<ProfileNameHistory>> {
        let versions = collect(
            self.reader,
            &format!(
                "SELECT n.name,n.known_from,n.known_to FROM entity_profile_name n
            JOIN entity e ON e.row_id=n.creator_entity_row_id AND e.scope_id=:scope
            WHERE n.profile_row_id=:profile AND {} ORDER BY n.known_from,n.row_id",
                published_at("n")
            ),
            named_params! {":profile":self.profile, ":scope":self.scope, ":known_at":self.known_at},
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        Ok(versions
            .into_iter()
            .filter_map(|(name, from, to)| {
                Some(ProfileNameHistory {
                    name,
                    period: RecordPeriod::at(from, to, self.known_at)?,
                })
            })
            .collect())
    }

    fn membership(&self, row: i64) -> Result<Vec<RecordPeriod>> {
        let stored = collect(
            self.reader,
            &format!(
                "SELECT m.known_from,m.known_to FROM entity_profile_member m
            WHERE m.profile_row_id=:profile AND m.entity_row_id=:row AND {}",
                published_at("m")
            ),
            named_params! {":profile":self.profile, ":row":row, ":known_at":self.known_at},
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let mut spans = stored
            .into_iter()
            .filter_map(|(from, to)| RecordPeriod::at(from, to, self.known_at))
            .collect();
        period::merge(&mut spans);
        Ok(spans)
    }

    fn links(&self, row: i64) -> Result<Vec<LinkedClaim>> {
        let sql = format!(
            "SELECT c.row_id, c.claim_id, ec.is_target, c.known_from FROM entity_claim ec
             CROSS JOIN claim c ON c.row_id = ec.claim_row_id
             WHERE ec.entity_row_id = :row AND c.scope_id = :scope AND {}
             ORDER BY ec.claim_row_id",
            published_at("c")
        );
        collect(
            self.reader,
            &sql,
            named_params! {":row": row, ":scope": self.scope, ":known_at": self.known_at},
            |r| {
                Ok(LinkedClaim {
                    row: r.get(0)?,
                    link: EntityClaim {
                        claim_id: r.get(1)?,
                        is_target: r.get(2)?,
                    },
                    published: r.get(3)?,
                })
            },
        )
    }
}

#[cfg(test)]
mod tests;
