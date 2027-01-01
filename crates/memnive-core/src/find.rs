//! `find`: every record that contains all the given words, newest first.

use crate::cancel::Cancel;
use crate::db::{self, Core};
use crate::error::{Error, Result};
use crate::ids::{ClaimId, EntityId, EnvironmentId, ScopeId, TopicId};
use crate::model::{MemoryAttributes, Position, TopicCategory};
use crate::text::index::{Combine, match_expression};
use crate::text::words::words;
use crate::text::{Excerpt, validate_text};
use crate::types::{DEFAULT_LIMIT, Period, RecordKind, checked_limit};

mod cursor;
mod query;

pub(crate) use query::source_tag_sql;

#[cfg(test)]
mod tests;

/// Which kinds of records `find` looks through.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FindTargets {
    /// The bodies of Memories, whether or not knowledge represents them.
    pub memory: bool,
    /// The texts of Claims.
    pub claim: bool,
    /// The titles of Topics.
    pub topic: bool,
    /// The names and descriptions of Entities, matched together.
    pub entity: bool,
}

impl Default for FindTargets {
    /// Memories only.
    fn default() -> Self {
        Self {
            memory: true,
            claim: false,
            topic: false,
            entity: false,
        }
    }
}

/// The input of `find`. Omit the filters to list records of the chosen kinds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FindInput {
    /// The Scopes to read.
    pub scope_ids: Vec<ScopeId>,
    /// The Environments to include, or all Environments when absent.
    pub environment_ids: Option<Vec<EnvironmentId>>,
    /// The words; a record must contain all of them.
    pub words: Option<String>,
    /// The period for the time used to order each hit.
    pub period: Option<Period>,
    /// The exact source tag of a Memory or of evidence for a knowledge record.
    pub source_tag: Option<String>,
    /// The kinds of records to look through.
    pub targets: FindTargets,
    /// The record time; the time of the last write when absent.
    /// Pass the same option on continuation, even when it was clamped.
    pub known_at: Option<i64>,
    /// The most results (1 to 100; 20 when absent).
    pub limit: Option<u32>,
    /// The cursor of the previous page.
    pub cursor: Option<String>,
}

/// The record behind one hit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FindRecord {
    /// A Memory.
    Memory(MemoryAttributes),
    /// A Claim.
    Claim {
        /// The Claim ID.
        id: ClaimId,
        /// The Environment of this record.
        environment_id: EnvironmentId,
        /// The position of the Claim, if it has one.
        position: Option<Position>,
    },
    /// A Topic.
    Topic {
        /// The Topic ID.
        id: TopicId,
        /// The Environment of this record.
        environment_id: EnvironmentId,
        /// What the Topic gathers.
        category: TopicCategory,
    },
    /// An Entity.
    Entity {
        /// The Entity ID.
        id: EntityId,
        /// The Environment of this record.
        environment_id: EnvironmentId,
    },
}

impl FindRecord {
    /// The Environment of the record.
    #[must_use]
    pub const fn environment_id(&self) -> EnvironmentId {
        match self {
            Self::Memory(memory) => memory.environment_id,
            Self::Claim { environment_id, .. }
            | Self::Topic { environment_id, .. }
            | Self::Entity { environment_id, .. } => *environment_id,
        }
    }

    /// The kind of the record.
    #[must_use]
    pub const fn kind(&self) -> RecordKind {
        match self {
            Self::Memory(_) => RecordKind::Memory,
            Self::Claim { .. } => RecordKind::Claim,
            Self::Topic { .. } => RecordKind::Topic,
            Self::Entity { .. } => RecordKind::Entity,
        }
    }
}

/// One hit of `find`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FindHit {
    /// The Scope of the record.
    pub scope_id: ScopeId,
    /// The time the hit is ordered by, in UTC Unix milliseconds.
    pub at: i64,
    /// The record.
    pub record: FindRecord,
    /// A window of the text around the first matching word, or from the
    /// beginning when no words were given.
    pub excerpt: Excerpt,
}

/// One page of `find`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FindOutput {
    /// The hits, newest first.
    pub hits: Vec<FindHit>,
    /// The record time that was used; put it into references.
    pub known_at: i64,
    /// The cursor of the next page, if there is one.
    pub next_cursor: Option<String>,
}

impl Core {
    /// Returns every record that contains all the given words, newest
    /// first, page by page and without omissions.
    ///
    /// # Errors
    /// - [`crate::Error::UnknownScope`] for an unknown Scope on a first page.
    /// - [`crate::Error::Invalid`] for an input out of range, including a
    ///   period whose start is at or after its end.
    /// - [`crate::Error::InvalidCursor`], [`crate::Error::CursorExpired`] or
    ///   [`crate::Error::KnownAtMismatch`] for a cursor that cannot continue.
    pub fn find(&self, input: &FindInput, cancel: &Cancel) -> Result<FindOutput> {
        cancel.check()?;
        let limit = checked_limit(input.limit.unwrap_or(DEFAULT_LIMIT))?;
        let environments =
            crate::environment::encode_filter(input.environment_ids.as_deref(), cancel)?;
        let period = input.period.unwrap_or_default();
        period.require_ordered()?;
        if let Some(tag) = &input.source_tag {
            validate_text("source_tag", tag, 500)?;
        }
        if let Some(text) = &input.words {
            validate_text("words", text, usize::MAX)?;
        }
        let cursor = input
            .cursor
            .as_deref()
            .map(cursor::Cursor::decode)
            .transpose()?;
        let fingerprint = cursor::fingerprint(input, cancel)?;
        if let Some(cursor) = &cursor {
            cursor.validate_input(input.known_at, fingerprint)?;
        }

        let terms = if let Some(text) = &input.words {
            words(text)?
        } else {
            Vec::new()
        };
        let expression = match_expression(&terms, Combine::All);
        let scopes = serde_json::to_string(
            &input
                .scope_ids
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
        )
        .map_err(|_| Error::Corrupt("failed to encode find Scopes"))?;
        self.read(cancel, |reader| {
            let state = db::core_state(reader)?;
            let (known_at, memory_max) = if let Some(cursor) = &cursor {
                crate::cursor::validate_snapshot(&state, cursor.restore_id, cursor.known_at)?;
                (
                    cursor.known_at,
                    cursor.memory_max.ok_or(Error::InvalidCursor)?,
                )
            } else {
                for &scope in &input.scope_ids {
                    reader.check()?;
                    db::require_scope(reader, scope)?;
                }
                let known_at = db::known_at(reader, input.known_at)?;
                // Row IDs never repeat and saves get later times, so the last
                // row saved by known_at bounds the visible Memories. The bound
                // keeps the page on the covering time index.
                let memory_max = reader.query_row(
                    "SELECT coalesce((SELECT row_id FROM memory_input WHERE saved_at <= ?
                                      ORDER BY row_id DESC LIMIT 1), 0)",
                    [known_at],
                    |row| row.get(0),
                )?;
                (known_at, memory_max)
            };

            if input.words.is_some() && expression.is_none() {
                return Ok(FindOutput {
                    hits: Vec::new(),
                    known_at,
                    next_cursor: None,
                });
            }
            let query = query::Query {
                scopes: &scopes,
                environments: environments.as_deref(),
                period,
                source_tag: input.source_tag.as_deref(),
                known_at,
                memory_max,
                after: cursor.as_ref().map(|cursor| cursor.last),
                take: limit + 1,
            };
            let mut candidates =
                query.candidates(reader, input.targets, expression.as_deref(), &terms)?;
            let next_cursor = if candidates.len() > limit as usize {
                candidates.truncate(limit as usize);
                let last = candidates[limit as usize - 1];
                Some(
                    cursor::Cursor {
                        requested_at: input.known_at,
                        known_at,
                        memory_max: Some(memory_max),
                        last,
                        restore_id: state.restore_id,
                        fingerprint,
                    }
                    .encode()?,
                )
            } else {
                None
            };
            let hits = candidates
                .into_iter()
                .map(|candidate| candidate.read(reader, &terms))
                .collect::<Result<Vec<_>>>()?;
            Ok(FindOutput {
                hits,
                known_at,
                next_cursor,
            })
        })
    }
}
