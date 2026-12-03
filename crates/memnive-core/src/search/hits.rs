use std::collections::HashMap;

use rusqlite::named_params;

use super::candidates::{Candidate, Key, Snapshot};
use super::{SearchEntity, SearchHit, SearchRecord, SearchTopic};
use crate::error::{Error, Result};
use crate::ids::ScopeId;
use crate::knowledge::visibility::published_at;
use crate::knowledge::{ClaimView, ProfileView};
use crate::model::{EvidenceSpan, MemoryAttributes, Position, TimeBound, TopicCategory};
use crate::text::lexical::excerpt;
use crate::types::RecordKind::{Claim, Entity, Memory, Topic};

pub(super) struct ClaimTimes {
    pub(super) valid_from: TimeBound,
    pub(super) valid_to: TimeBound,
    pub(super) occurred: Option<(TimeBound, TimeBound)>,
}

impl Snapshot<'_> {
    pub(super) fn hit(
        &self,
        mut candidate: Candidate,
        profiles: &mut HashMap<i64, ProfileView>,
    ) -> Result<SearchHit> {
        let row_id = candidate.key.row;
        let record = match candidate.key.kind {
            Memory => {
                let (attributes, body): (_, String) = self.reader.prepare_cached(
                    "SELECT input_id, owner, occurred_at, saved_at, saved_time_zone, source_tag, body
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
                    .rerank
                    .map(|best| best.anchor)
                    .or_else(|| candidate.lexical.as_ref().map(|hit| (hit.start, hit.end)))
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
            Claim => self.claim_hit(&mut candidate)?,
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
                    profile: self.profile(&candidate, profiles)?,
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

    fn claim_hit(&self, candidate: &mut Candidate) -> Result<SearchRecord> {
        let row_id = candidate.key.row;
        let (id, text, position, known_from): (_, _, Option<String>, _) = self
            .reader
            .prepare_cached(
                "SELECT claim_id, text, position, known_from FROM claim WHERE row_id = ?",
            )?
            .query_row([row_id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?;
        let times = if let Some(times) = candidate.claim_times.take() {
            times
        } else {
            self.claim_times(row_id)?
        };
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
        let (valid_from, valid_to, occurred) = self.reader.claim_times(row_id)?;
        Ok(ClaimTimes {
            valid_from,
            valid_to,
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
                 ORDER BY m.claim_row_id",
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

    fn profile(
        &self,
        candidate: &Candidate,
        profiles: &mut HashMap<i64, ProfileView>,
    ) -> Result<ProfileView> {
        let row = crate::knowledge::profile_row(
            self.reader,
            candidate.scope,
            candidate.key.row,
            self.known_at,
        )?;
        let profile = match profiles.entry(row) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => entry.insert(
                crate::knowledge::profile_view(self.reader, candidate.scope, row, self.known_at)?,
            ),
        };
        Ok(profile.clone())
    }
}

fn read_position(position: Option<&str>) -> Result<Option<Position>> {
    position
        .map(|position| {
            Position::from_stored(position).ok_or(Error::Corrupt("unknown Claim position"))
        })
        .transpose()
}
