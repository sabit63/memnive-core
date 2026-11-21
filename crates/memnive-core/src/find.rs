//! `find`: every record that contains all the given words, newest first.

use crate::cancel::Cancel;
use crate::db::Core;
use crate::error::Result;
use crate::ids::{ClaimId, EntityId, ScopeId, TopicId};
use crate::model::{MemoryAttributes, Position, TopicCategory};
use crate::text::Excerpt;
use crate::types::{Period, RecordKind};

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

/// The input of `find`. Words or a period, at least one, must be given.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FindInput {
    /// The Scopes to read.
    pub scope_ids: Vec<ScopeId>,
    /// The words; a record must contain all of them.
    pub words: Option<String>,
    /// The period of the time it was said (or saved, when that is unknown).
    pub period: Option<Period>,
    /// The kinds of records to look through.
    pub targets: FindTargets,
    /// The record time for knowledge; the time of the last write when absent.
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
        /// The position of the Claim, if it has one.
        position: Option<Position>,
    },
    /// A Topic.
    Topic {
        /// The Topic ID.
        id: TopicId,
        /// What the Topic gathers.
        category: TopicCategory,
    },
    /// An Entity.
    Entity {
        /// The Entity ID.
        id: EntityId,
    },
}

impl FindRecord {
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
    /// A window of the text around the first matching word.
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

#[expect(unused_variables, reason = "implemented by stream D")]
impl Core {
    /// Returns every record that contains all the given words, newest
    /// first, page by page and without omissions.
    ///
    /// # Errors
    /// - [`crate::Error::UnknownScope`] for an unknown Scope on a first page.
    /// - [`crate::Error::Invalid`] for an input out of range.
    /// - [`crate::Error::InvalidCursor`], [`crate::Error::CursorExpired`] or
    ///   [`crate::Error::KnownAtMismatch`] for a cursor that cannot continue.
    pub fn find(&self, input: &FindInput, cancel: &Cancel) -> Result<FindOutput> {
        todo!()
    }
}
