use rusqlite::{OptionalExtension, named_params};

use super::candidates::{Candidate, Key, Snapshot};
use super::{SearchEntity, SearchHit, SearchRecord, SearchTopic};
use crate::error::{Error, Result};
use crate::ids::ScopeId;
use crate::knowledge::visibility::{open_at, published_at};
use crate::knowledge::{ClaimView, ProfileView};
use crate::model::{EvidenceSpan, MemoryAttributes, Position, TimeAxis, TimeBound, TopicCategory};
use crate::text::lexical::excerpt;
use crate::types::RecordKind::{Claim, Entity, Memory, Topic};

pub(super) struct ClaimTimes {
    pub(super) valid_from: TimeBound,
    pub(super) valid_to: TimeBound,
    pub(super) occurred: Option<(TimeBound, TimeBound)>,
}

impl Snapshot<'_> {
    pub(super) fn hit(&self, candidate: Candidate) -> Result<SearchHit> {
        let row_id = candidate.key.row;
        let record = match candidate.key.kind {
            Memory => {
                let (attributes, body): (_, String) = self.reader.prepare_cached(
                    "SELECT input_id, speaker, occurred_at, saved_at, saved_time_zone, source_tag, body
                     FROM memory_input WHERE row_id = ?",
                )?.query_row([row_id], |row| {
                    Ok((MemoryAttributes {
                        input_id: row.get(0)?,
                        speaker: row.get(1)?,
                        occurred_at: row.get(2)?,
                        saved_at: row.get(3)?,
                        saved_time_zone: row.get(4)?,
                        source_tag: row.get(5)?,
                    }, row.get(6)?))
                })?;
                let anchor = candidate
                    .lexical
                    .as_ref()
                    .map(|hit| (hit.start, hit.end))
                    .or_else(|| {
                        candidate
                            .semantic
                            .map(|hit| (hit.start, hit.start.saturating_add(1)))
                    });
                SearchRecord::Memory {
                    attributes,
                    excerpt: excerpt(&body, anchor),
                }
            }
            Claim => self.claim_hit(&candidate)?,
            Topic => SearchRecord::Topic(self.topic(row_id, candidate.scope)?),
            Entity => {
                let (entity, description, known_from) = self.reader.prepare_cached(
                    "SELECT entity_id, name, description, known_from FROM entity WHERE row_id = ?",
                )?.query_row([row_id], |row| {
                    Ok((SearchEntity { id: row.get(0)?, name: row.get(1)? }, row.get(2)?, row.get(3)?))
                })?;
                SearchRecord::Entity {
                    entity,
                    description,
                    known_from,
                    profile: self.profile(&candidate)?,
                }
            }
        };
        Ok(SearchHit {
            scope_id: candidate.scope,
            at: candidate.at,
            record,
            lexical: candidate.lexical.map_or(0.0, |hit| hit.score),
            similarity: candidate.semantic.map(|hit| hit.score),
            unverified: candidate.unverified,
        })
    }

    fn claim_hit(&self, candidate: &Candidate) -> Result<SearchRecord> {
        let row_id = candidate.key.row;
        let (id, text, position, known_from): (_, _, Option<String>, _) = self
            .reader
            .prepare_cached(
                "SELECT claim_id, text, position, known_from FROM claim WHERE row_id = ?",
            )?
            .query_row([row_id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?;
        let times = self.claim_times(row_id)?;
        let evidence = self.collect(
            "SELECT m.input_id, e.start_char, e.end_char
             FROM claim_evidence AS e CROSS JOIN memory_input AS m ON m.row_id = e.input_row_id
             WHERE e.claim_row_id = :row AND m.scope_id = :scope AND m.saved_at <= :known_at
             ORDER BY e.position",
            named_params! { ":row": row_id, ":scope": candidate.scope, ":known_at": self.known_at },
            |row| {
                Ok(EvidenceSpan {
                    input_id: row.get(0)?,
                    start_char: row.get(1)?,
                    end_char: row.get(2)?,
                })
            },
        )?;
        let claim = ClaimView {
            id,
            text,
            position: read_position(position.as_deref())?,
            known_from,
            evidence,
            valid_from: times.valid_from,
            valid_to: times.valid_to,
            occurred: times.occurred,
        };
        let key = Key::new(Claim, row_id);
        let mut topics = Vec::new();
        for topic_row in self.links(key, Topic)? {
            self.reader.check()?;
            topics.push(self.topic(topic_row, candidate.scope)?);
        }
        let mut entities = Vec::new();
        for entity_row in self.links(key, Entity)? {
            self.reader.check()?;
            entities.push(
                self.reader
                    .prepare_cached("SELECT entity_id, name FROM entity WHERE row_id = ?")?
                    .query_row([entity_row], |row| {
                        Ok(SearchEntity {
                            id: row.get(0)?,
                            name: row.get(1)?,
                        })
                    })?,
            );
        }
        Ok(SearchRecord::Claim {
            claim,
            topics,
            entities,
            changes: self.changes(row_id)?,
        })
    }

    pub(super) fn position(&self, row_id: i64) -> Result<Option<Position>> {
        let position: Option<String> = self
            .reader
            .prepare_cached("SELECT position FROM claim WHERE row_id = ?")?
            .query_row([row_id], |row| row.get(0))?;
        read_position(position.as_deref())
    }

    pub(super) fn claim_times(&self, row_id: i64) -> Result<ClaimTimes> {
        let mut statement = self.reader.prepare_cached(
            "SELECT axis, kind, value, basis_position, offset_days, resolved_at
             FROM claim_time WHERE claim_row_id = ?",
        )?;
        let mut rows = statement.query([row_id])?;
        let (mut valid_from, mut valid_to, mut occurred_from, mut occurred_to) =
            (None, None, None, None);
        while let Some(row) = rows.next()? {
            self.reader.check()?;
            let axis: String = row.get(0)?;
            let target = match TimeAxis::from_stored(&axis) {
                Some(TimeAxis::ValidFrom) => &mut valid_from,
                Some(TimeAxis::ValidTo) => &mut valid_to,
                Some(TimeAxis::OccurredFrom) => &mut occurred_from,
                Some(TimeAxis::OccurredTo) => &mut occurred_to,
                None => return Err(Error::Corrupt("unknown Claim time axis")),
            };
            let kind: String = row.get(1)?;
            *target = Some(match kind.as_str() {
                "unknown" => TimeBound::Unknown,
                "unbounded" => TimeBound::Unbounded,
                "absolute" => TimeBound::Absolute {
                    value: row.get(2)?,
                    basis: row.get(3)?,
                    resolved_at: row.get(5)?,
                },
                "relative" => TimeBound::Relative {
                    basis: row.get(3)?,
                    offset_days: row.get(4)?,
                    resolved_at: row.get(5)?,
                },
                _ => return Err(Error::Corrupt("unknown Claim time boundary kind")),
            });
        }
        let occurred = match (occurred_from, occurred_to) {
            (None, None) => None,
            (Some(from), Some(to)) => Some((from, to)),
            _ => return Err(Error::Corrupt("incomplete Claim occurrence boundaries")),
        };
        Ok(ClaimTimes {
            valid_from: valid_from.ok_or(Error::Corrupt("missing Claim validity start"))?,
            valid_to: valid_to.ok_or(Error::Corrupt("missing Claim validity end"))?,
            occurred,
        })
    }

    fn topic(&self, row: i64, scope: ScopeId) -> Result<SearchTopic> {
        let (id, title, category, known_from): (_, _, String, _) = self
            .reader
            .prepare_cached(
                "SELECT topic_id, title, category, known_from FROM topic WHERE row_id = ?",
            )?
            .query_row([row], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?;
        let category = TopicCategory::from_stored(&category)
            .ok_or(Error::Corrupt("unknown Topic category"))?;
        let claims = self.collect(
            &format!(
                "SELECT c.claim_id FROM topic_member AS m JOIN claim AS c ON c.row_id = m.claim_row_id
                 WHERE m.topic_row_id = :row AND c.scope_id = :scope AND {}
                 ORDER BY m.position",
                published_at("c")
            ),
            named_params! {":row": row, ":scope": scope, ":known_at": self.known_at},
            |row| row.get(0),
        )?;
        Ok(SearchTopic {
            id,
            title,
            category,
            claims,
            known_from,
        })
    }

    fn profile(&self, candidate: &Candidate) -> Result<Option<ProfileView>> {
        let sql = format!(
            "SELECT p.row_id, p.name, p.description FROM entity_profile_member AS m
             JOIN entity_profile AS p ON p.row_id = m.profile_row_id
             WHERE m.entity_row_id = :row AND p.scope_id = :scope AND {}
             ORDER BY p.known_from DESC, p.row_id DESC LIMIT 1",
            open_at("p"),
        );
        let profile = self.reader.prepare_cached(&sql)?.query_row(
            named_params! {":row": candidate.key.row, ":scope": candidate.scope, ":known_at": self.known_at},
            |row| Ok((row.get::<_, i64>(0)?, row.get(1)?, row.get(2)?)),
        ).optional()?;
        let Some((row_id, name, description)) = profile else {
            return Ok(None);
        };
        let members = self.collect(
            &format!(
                "SELECT e.entity_id FROM entity_profile_member AS m
                 JOIN entity AS e ON e.row_id = m.entity_row_id
                 WHERE m.profile_row_id = :row AND e.scope_id = :scope AND {}
                 ORDER BY e.row_id",
                published_at("e"),
            ),
            named_params! {":row": row_id, ":scope": candidate.scope, ":known_at": self.known_at},
            |row| row.get(0),
        )?;
        Ok(Some(ProfileView {
            name,
            description,
            members,
        }))
    }
}

fn read_position(position: Option<&str>) -> Result<Option<Position>> {
    position
        .map(|position| {
            Position::from_stored(position).ok_or(Error::Corrupt("unknown Claim position"))
        })
        .transpose()
}
