//! Searches original text and published knowledge by text, Vectors and relations.

use crate::cancel::Cancel;
use crate::db::{self, Core};
use crate::error::{Error, Invalid, InvalidReason, Result};
use crate::ids::{ClaimId, EntityId, InputId, ScopeId, TopicId};
use crate::knowledge::{ClaimView, ProfileView};
use crate::model::{MemoryAttributes, Position, TopicCategory};
use crate::text::index::{Combine, match_expression};
use crate::text::words::words;
use crate::text::{Excerpt, validate_text};
use crate::types::{DEFAULT_LIMIT, LIMIT_RANGE, Period, RecordKind, VectorTarget};
use crate::vector::math;

mod candidates;
mod conditions;
mod hits;
mod rank;
mod relations;

pub(crate) use candidates::{table as record_table, visible as visible_at};
pub(crate) use relations::{neighbors_sql, require_membership};

#[cfg(test)]
mod tests;

const DEFAULT_SIMILARITY: f64 = 0.78;

/// The Vector of the query, made by the caller.
#[derive(Clone, Debug, PartialEq)]
pub struct QueryVector {
    /// The target the Vector was made for.
    pub target: VectorTarget,
    /// The Vector of the whole query.
    pub vector: Vec<f32>,
    /// The lowest similarity (0 to 1) of a semantic candidate, defaulting to 0.78.
    pub min_similarity: Option<f64>,
}

/// The kinds and states eligible for search results.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchScope {
    /// The kinds to return. Entity and Topic matches can lead to Claims independently.
    pub kinds: Vec<RecordKind>,
    /// Include Memories that are evidence of a visible Claim.
    pub include_represented: bool,
    /// Include Claims with a currently visible correction or withdrawal.
    pub include_changed_claims: bool,
}

impl Default for SearchScope {
    fn default() -> Self {
        Self {
            kinds: vec![RecordKind::Memory, RecordKind::Claim],
            include_represented: false,
            include_changed_claims: true,
        }
    }
}

/// A record from which to follow one step of relations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SearchRef {
    /// A saved input.
    Memory(InputId),
    /// A Claim.
    Claim(ClaimId),
    /// A Topic.
    Topic(TopicId),
    /// An Entity.
    Entity(EntityId),
}

impl SearchRef {
    /// The kind of the record.
    #[must_use]
    pub const fn kind(&self) -> RecordKind {
        match self {
            Self::Memory(_) => RecordKind::Memory,
            Self::Claim(_) => RecordKind::Claim,
            Self::Topic(_) => RecordKind::Topic,
            Self::Entity(_) => RecordKind::Entity,
        }
    }

    /// The column of the record's table that holds its ID.
    pub(crate) const fn id_column(&self) -> &'static str {
        match self {
            Self::Memory(_) => "input_id",
            Self::Claim(_) => "claim_id",
            Self::Topic(_) => "topic_id",
            Self::Entity(_) => "entity_id",
        }
    }

    /// The bytes of the record's ID.
    pub(crate) const fn id_bytes(&self) -> &[u8; 16] {
        match self {
            Self::Memory(id) => id.as_bytes(),
            Self::Claim(id) => id.as_bytes(),
            Self::Topic(id) => id.as_bytes(),
            Self::Entity(id) => id.as_bytes(),
        }
    }
}

/// A bounded period in UTC Unix milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SearchTimeRange {
    /// The inclusive start.
    pub from: i64,
    /// The exclusive end, strictly after the start.
    pub to: i64,
}

/// Which part of the requested period the Claim must cover.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ValidPeriodMode {
    /// The periods overlap.
    #[default]
    Overlap,
    /// The Claim covers the entire requested period.
    Covers,
}

/// Filters by when the content applies, using the Claim's own validity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchValidity {
    /// An instant in UTC Unix milliseconds.
    At(i64),
    /// A period tested for overlap or coverage.
    Period {
        /// The requested period.
        range: SearchTimeRange,
        /// How to compare periods.
        mode: ValidPeriodMode,
    },
}

/// Conditions to evaluate using saved knowledge at the requested record time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchConditions {
    /// The instant or period when the content must apply.
    pub validity: Option<SearchValidity>,
    /// The period that must contain the whole occurrence.
    pub occurred_period: Option<SearchTimeRange>,
    /// The requested Claim position.
    pub position: Option<Position>,
    /// Restrict results to one step from this visible record.
    pub related_to: Option<SearchRef>,
    /// Require that the Claim applies to this Entity or a visible equivalent.
    pub applies_to: Option<EntityId>,
    /// Retain unverified hits after all verified hits.
    pub include_unknown: bool,
}

impl Default for SearchConditions {
    fn default() -> Self {
        Self {
            validity: None,
            occurred_period: None,
            position: None,
            related_to: None,
            applies_to: None,
            include_unknown: true,
        }
    }
}

/// The input of `search`. A nonempty query is required.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SearchInput {
    /// The Scopes to read.
    pub scope_ids: Vec<ScopeId>,
    /// The query.
    pub query: String,
    /// The Vector of the query, for semantic candidates.
    pub query_vector: Option<QueryVector>,
    /// The period for utterance time, falling back to saved time. Claims use
    /// their newest evidence time, and Topics and Entities use publication time.
    pub period: Option<Period>,
    /// The kinds and states eligible for results.
    pub scope: SearchScope,
    /// The knowledge conditions.
    pub conditions: SearchConditions,
    /// The record time, defaulting to the time of the last write.
    pub known_at: Option<i64>,
    /// The most results (1 to 100, defaulting to 20).
    pub limit: Option<u32>,
}

/// A published Topic heading and its visible membership.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchTopic {
    /// The Topic ID.
    pub id: TopicId,
    /// The full heading.
    pub title: String,
    /// What the Topic gathers.
    pub category: TopicCategory,
    /// The member Claim IDs visible at the result's record time, in Topic order.
    pub claims: Vec<ClaimId>,
    /// The publication time.
    pub known_from: i64,
}

/// A published Entity's own name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchEntity {
    /// The Entity ID.
    pub id: EntityId,
    /// The Entity's name.
    pub name: String,
}

/// An open change directed at a Claim, with the source Claim in the same Scope.
/// Use the search output's record time to read that Claim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaimChange {
    /// The source Claim corrects this Claim.
    CorrectedBy(ClaimId),
    /// The source Claim withdraws this Claim.
    WithdrawnBy(ClaimId),
}

/// A Memory excerpt or a published knowledge record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SearchRecord {
    /// A saved input.
    Memory {
        /// The attributes of the original input.
        attributes: MemoryAttributes,
        /// A window around the best lexical hit or the best Vector chunk.
        excerpt: Excerpt,
    },
    /// A Claim with its related knowledge.
    Claim {
        /// The full content, time boundaries and evidence.
        claim: ClaimView,
        /// The Topics containing the Claim.
        topics: Vec<SearchTopic>,
        /// The Entities related to the Claim.
        entities: Vec<SearchEntity>,
        /// The current corrections and withdrawals at the result's record time.
        changes: Vec<ClaimChange>,
    },
    /// A Topic heading and its visible membership.
    Topic(SearchTopic),
    /// An Entity with its description and shared profile.
    Entity {
        /// The Entity's own name and identity.
        entity: SearchEntity,
        /// The Entity's own description.
        description: Option<String>,
        /// The publication time.
        known_from: i64,
        /// The shared profile open at the result's record time.
        profile: ProfileView,
    },
}

impl SearchRecord {
    /// The kind of this record.
    #[must_use]
    pub const fn kind(&self) -> RecordKind {
        match self {
            Self::Memory { .. } => RecordKind::Memory,
            Self::Claim { .. } => RecordKind::Claim,
            Self::Topic(_) => RecordKind::Topic,
            Self::Entity { .. } => RecordKind::Entity,
        }
    }
}

/// A result and the evidence used to rank it.
#[derive(Clone, Debug, PartialEq)]
pub struct SearchHit {
    /// The Scope of the record.
    pub scope_id: ScopeId,
    /// The time used to break ranking ties, in UTC Unix milliseconds.
    pub at: i64,
    /// The record's content.
    pub record: SearchRecord,
    /// The share of query terms in the best matching passage, or zero.
    pub lexical: f64,
    /// The measured Vector similarity for a direct match, if available.
    pub similarity: Option<f64>,
    /// One or more requested conditions could not be established.
    pub unverified: bool,
}

/// The results of one search, closest first within each verification state.
#[derive(Clone, Debug, PartialEq)]
pub struct SearchOutput {
    /// The highest-ranked hits, up to the requested limit.
    pub hits: Vec<SearchHit>,
    /// The number of eligible candidates before the limit was applied.
    pub candidates: u64,
    /// The record time that was used, for use when reading references.
    pub known_at: i64,
}

impl Core {
    /// Returns the closest records by combining lexical, semantic and relation ranks.
    ///
    /// # Errors
    /// Returns an error for invalid input, unknown Scopes, conflicting Vector
    /// target parameters, cancellation or a failure reading the database.
    pub fn search(&self, input: &SearchInput, cancel: &Cancel) -> Result<SearchOutput> {
        cancel.check()?;
        validate_text("query", &input.query, usize::MAX)?;
        let limit = input.limit.unwrap_or(DEFAULT_LIMIT);
        if !LIMIT_RANGE.contains(&limit) {
            return Err(Invalid::new("limit", InvalidReason::OutOfRange).into());
        }
        conditions::validate(input)?;
        if let Some(query) = &input.query_vector {
            if query.vector.len() != query.target.dimensions as usize
                || !math::is_comparable(&query.vector)
            {
                return Err(Invalid::new("query_vector.vector", InvalidReason::Malformed).into());
            }
            if !(0.0..=1.0).contains(&query.min_similarity.unwrap_or(DEFAULT_SIMILARITY)) {
                return Err(Invalid::new("min_similarity", InvalidReason::OutOfRange).into());
            }
        }
        let terms = words(&input.query).map_err(Error::Segmentation)?;
        let expression = match_expression(&terms, Combine::Any);
        let mut scope_ids = Vec::with_capacity(input.scope_ids.len());
        for &scope in &input.scope_ids {
            cancel.check()?;
            scope_ids.push(scope.to_string());
        }
        let scopes = serde_json::to_string(&scope_ids)
            .map_err(|_| Error::Corrupt("failed to encode search Scopes"))?;
        self.read(cancel, |reader| {
            for &scope in &input.scope_ids {
                reader.check()?;
                db::require_scope(reader, scope)?;
            }
            let known_at = db::known_at(reader, input.known_at)?;
            let snapshot = candidates::Snapshot {
                reader,
                scopes: &scopes,
                known_at,
                input,
            };
            snapshot.search(&terms, expression.as_deref(), limit as usize)
        })
    }
}
