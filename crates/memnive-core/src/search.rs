//! Searches original text and published knowledge by text, Vectors and relations.

use crate::api::{ApiError, ApiErrorKind, Embedder};
use crate::cancel::Cancel;
use crate::conversations::ScopedConversation;
use crate::db::{self, Core};
use crate::error::{Error, Invalid, InvalidReason, Result};
use crate::ids::{ClaimId, EntityId, EnvironmentId, InputId, ScopeId, TopicId};
use crate::knowledge::{ClaimView, ProfileView};
use crate::model::{MemoryAttributes, Position, TopicCategory};
use crate::text::index::{Combine, match_expression};
use crate::text::words::words;
use crate::text::{Excerpt, validate_text};
use crate::types::{DEFAULT_LIMIT, Period, RecordKind, VectorTarget, checked_limit};
use crate::vector::math;

mod candidates;
mod conditions;
mod hits;
mod query_cache;
mod rank;
mod relations;
mod rerank;

#[cfg(any(test, feature = "testing"))]
pub use rerank::RerankParams;
#[cfg(not(any(test, feature = "testing")))]
use rerank::RerankParams;

pub(crate) use candidates::{table as record_table, visible as visible_at};
pub(crate) use query_cache::QueryVectorCache;
pub(crate) use relations::{neighbors_sql, require_membership};

#[cfg(test)]
mod relevance_tests;
#[cfg(test)]
mod tests;

/// Minimum semantic similarity when [`SearchInput::min_similarity`] is absent.
pub const DEFAULT_SIMILARITY: f64 = 0.78;

/// Corpus-aware lexical relevance filter for Memory searches.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LexicalFilter {
    /// Minimum fraction of observed query terms that must match via selective terms in one passage
    /// (in `0.0..=1.0`).
    pub min_coverage: f64,
    /// Maximum leave-one-out corpus prevalence `(df - 1) / (N - 1)` for a matched term
    /// to count as selective (in `0.0..=1.0`). For at most ten Memories in the
    /// selected Scopes (`N <= 10`), all observed terms count as selective.
    pub max_prevalence: f64,
}

#[derive(Clone, Debug, PartialEq)]
struct QueryVector {
    target: VectorTarget,
    vector: Vec<f32>,
}

impl QueryVector {
    fn is_valid(&self) -> bool {
        self.vector.len() == self.target.dimensions as usize && math::is_comparable(&self.vector)
    }
}

/// The kinds and states eligible for search results.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchScope {
    /// The kinds to return. Entity and Topic matches can lead to Claims independently.
    pub kinds: Vec<RecordKind>,
    /// Include Memories that are evidence of a visible Claim.
    pub include_represented: bool,
}

impl Default for SearchScope {
    fn default() -> Self {
        Self {
            kinds: vec![RecordKind::Memory, RecordKind::Claim],
            include_represented: false,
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

/// Which time axis to prefer more recent records on when ranking results.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RecencyAxis {
    /// Utterance time (or saved time) for Memories, newest evidence time for Claims,
    /// and publication time for Topics and Entities (`SearchHit::at`).
    At,
    /// Record time: saved time for Memories and publication time (`known_from`)
    /// for Claims, Topics and Entities.
    Recorded,
    /// Resolved validity start (`valid_from`) for Claims only; `Unbounded`,
    /// `Unknown`, inverted bounds and non-Claims receive no recency rank.
    ValidFrom,
    /// Elapsed time since a Claim's last valid millisecond, or zero if its end
    /// is in the future or unbounded. A known future start, unresolved end,
    /// inverted interval or non-Claim receives no recency rank.
    Expiry,
}

/// Optional temporal ranking preferences beyond the default lexical, semantic,
/// relation and period-overlap ranks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SearchRanking {
    /// Prefer more recent records on this axis, relative to the record time,
    /// the requested validity instant or the last millisecond of the requested
    /// validity period.
    pub recency: Option<RecencyAxis>,
    /// Softly prefer records close to this instant in UTC Unix milliseconds without filtering.
    pub near_time: Option<i64>,
}

/// The input of `search`. A nonempty query is required.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SearchInput {
    /// The Scopes to read.
    pub scope_ids: Vec<ScopeId>,
    /// The Environments to include, or all Environments when absent.
    pub environment_ids: Option<Vec<EnvironmentId>>,
    /// The query.
    pub query: String,
    /// Whether to reuse and store query Vectors in memory. Defaults to `false`.
    ///
    /// [`Core::delete_vectors`] drops the entries of its target.
    /// [`Core::forget`], [`Core::delete_scope`], [`Core::clear_scope`] and
    /// [`Core::clear_query_vectors`] drop every entry.
    pub query_vector_cache: bool,
    /// The lowest similarity (0 to 1) of a semantic candidate, defaulting to [`DEFAULT_SIMILARITY`].
    pub min_similarity: Option<f64>,
    /// The period for utterance time, falling back to saved time. Claims use
    /// their newest evidence time, and Topics and Entities use publication time.
    pub period: Option<Period>,
    /// The exact source tag of a Memory or of evidence for a knowledge record.
    pub source_tag: Option<String>,
    /// Only return Memories in these (Scope, conversation ID) pairs (1 to 100), when supplied.
    pub conversations: Option<Vec<ScopedConversation>>,
    /// The kinds and states eligible for results.
    pub scope: SearchScope,
    /// The knowledge conditions.
    pub conditions: SearchConditions,
    /// Optional temporal ranking preferences.
    pub ranking: SearchRanking,
    /// The exclusive lower bound for record time: returns only records that
    /// became visible after this time (up to and including `known_at`).
    pub known_since: Option<i64>,
    /// The record time, defaulting to the time of the last write.
    pub known_at: Option<i64>,
    /// The most results (1 to 100, defaulting to 20).
    pub limit: Option<u32>,
}

/// A published Topic heading and its visible membership.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchTopic {
    /// The Environment of this record.
    pub environment_id: EnvironmentId,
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
    /// The Environment of this record.
    pub environment_id: EnvironmentId,
    /// The Entity ID.
    pub id: EntityId,
    /// The Entity's name.
    pub name: String,
}

/// A Memory excerpt or a published knowledge record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SearchRecord {
    /// A saved input.
    Memory {
        /// The attributes of the original input.
        attributes: MemoryAttributes,
        /// A window around the best matching passage.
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
    /// The Environment of the record.
    #[must_use]
    pub const fn environment_id(&self) -> EnvironmentId {
        match self {
            Self::Memory { attributes, .. } => attributes.environment_id,
            Self::Claim { claim, .. } => claim.environment_id,
            Self::Topic(topic) => topic.environment_id,
            Self::Entity { entity, .. } => entity.environment_id,
        }
    }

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
    /// The IDF-weighted share of query terms in the best matching passage, or zero.
    pub lexical: f64,
    /// The measured Vector similarity for a direct match, if available. A Memory
    /// that reranking added only through conversation propagation has none.
    pub similarity: Option<f64>,
    /// One or more requested conditions could not be established.
    pub unverified: bool,
}

/// How the search obtained semantic candidates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SemanticSearch {
    /// No embedder was supplied or the query contained only whitespace.
    NotRequested,
    /// The embedder produced the query Vector, even if no stored Vector matched.
    Used,
    /// A query Vector from an earlier search was reused without calling the embedder.
    Cached,
    /// Embedding failed. The search continued with lexical matches.
    Failed(ApiError),
}

/// The results of one search, closest first within each verification state.
#[derive(Clone, Debug, PartialEq)]
pub struct SearchOutput {
    /// The outcome of embedding the query.
    pub semantic: SemanticSearch,
    /// The highest-ranked hits, up to the requested limit.
    pub hits: Vec<SearchHit>,
    /// The number of eligible candidates before the limit was applied.
    pub candidates: u64,
    /// The record time that was used, for use when reading references.
    pub known_at: i64,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct RankOptions {
    pub(super) rerank: Option<RerankParams>,
    pub(super) idf: bool,
    pub(super) period_overlap: bool,
    pub(super) tied_direct_ranks: bool,
    pub(super) temporal_ranking: bool,
}

impl Default for RankOptions {
    fn default() -> Self {
        Self {
            rerank: Some(RerankParams::DEFAULT),
            idf: true,
            period_overlap: true,
            tied_direct_ranks: true,
            temporal_ranking: true,
        }
    }
}

/// Internal ranking feature switches for baseline comparisons in evaluation and tests.
#[cfg(any(test, feature = "testing"))]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SearchEvalOptions {
    /// Memory reranking parameters, or None to retain direct channel ranks.
    pub rerank: Option<RerankParams>,
    /// Use IDF-weighted lexical coverage instead of unweighted term coverage.
    pub idf: bool,
    /// Rank `validity: Period` candidates by `(coverage, tightness)`.
    pub period_overlap: bool,
    /// Assign competition ranks to tied lexical or semantic scores.
    pub tied_direct_ranks: bool,
    /// Apply opt-in `SearchRanking` preferences (`recency` and `near_time`).
    pub temporal_ranking: bool,
}

#[cfg(any(test, feature = "testing"))]
impl Default for SearchEvalOptions {
    fn default() -> Self {
        Self {
            rerank: Some(RerankParams::DEFAULT),
            idf: true,
            period_overlap: true,
            tied_direct_ranks: true,
            temporal_ranking: true,
        }
    }
}

#[cfg(any(test, feature = "testing"))]
impl SearchEvalOptions {
    /// Options matching the pre-Phase-3 baseline ranking behavior.
    #[must_use]
    pub const fn baseline() -> Self {
        Self {
            rerank: None,
            idf: false,
            period_overlap: false,
            tied_direct_ranks: false,
            temporal_ranking: false,
        }
    }
}

#[cfg(any(test, feature = "testing"))]
impl From<SearchEvalOptions> for RankOptions {
    fn from(options: SearchEvalOptions) -> Self {
        Self {
            rerank: options.rerank,
            idf: options.idf,
            period_overlap: options.period_overlap,
            tied_direct_ranks: options.tied_direct_ranks,
            temporal_ranking: options.temporal_ranking,
        }
    }
}

/// One ranking channel in [`SearchExplainHit`].
#[cfg(any(test, feature = "testing"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ExplainChannel {
    /// Chunk scoring and one-step conversation propagation for Memories.
    Rerank,
    /// Direct IDF-weighted lexical match.
    Lexical,
    /// Direct Vector similarity match.
    Semantic,
    /// One-hop relation from a matching Topic or Entity.
    Relation,
    /// Validity period overlap or coverage quality.
    Overlap,
    /// Opt-in recency on the requested time axis.
    Recency,
    /// Opt-in proximity to the requested `near_time` instant.
    Proximity,
}

/// One active channel's rank, weight and raw score for a hit.
#[cfg(any(test, feature = "testing"))]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChannelContribution {
    /// The ranking channel.
    pub channel: ExplainChannel,
    /// The 1-based rank within the verification group (Memory-only for reranked hits).
    pub rank: usize,
    /// The effective RRF weight or effective boost coefficient for `Recency`.
    pub weight: f64,
    /// The RRF term `weight / (60 + rank)`, or for `Recency`, the sum of the
    /// other terms multiplied by `weight * raw_score`.
    pub contribution: f64,
    /// The primary raw score on this channel, if scalar (decay for `Recency`).
    pub raw_score: Option<f64>,
    /// Secondary raw score (tightness for `Overlap` mode).
    pub secondary_score: Option<f64>,
}

/// A search hit with its fused RRF score and active channel breakdown.
#[cfg(any(test, feature = "testing"))]
#[derive(Clone, Debug, PartialEq)]
pub struct SearchExplainHit {
    /// The regular search hit.
    pub hit: SearchHit,
    /// The weighted RRF score used for this hit. Reranked Memories use Memory-only
    /// scores to fill the original Memory positions within their verification group.
    pub fused: f64,
    /// Active channels that contributed to `fused`.
    pub channels: Vec<ChannelContribution>,
}

/// Diagnostic output returned by [`Core::search_explain`].
#[cfg(any(test, feature = "testing"))]
#[derive(Clone, Debug, PartialEq)]
pub struct SearchExplainOutput {
    /// The outcome of embedding the query.
    pub semantic: SemanticSearch,
    /// Hits in the same order as [`Core::search`], with rank breakdowns.
    pub hits: Vec<SearchExplainHit>,
    /// Eligible candidates before `limit`.
    pub candidates: u64,
    /// The clamped record time used for the search.
    pub known_at: i64,
}

struct PreparedSearch {
    query_vector: Option<QueryVector>,
    semantic: SemanticSearch,
    terms: Vec<String>,
    expression: Option<String>,
    scopes: String,
    environments: Option<String>,
    conversations: Option<String>,
    limit: usize,
}

impl PreparedSearch {
    fn snapshot<'a>(
        &'a self,
        reader: &'a db::Reader<'a>,
        input: &'a SearchInput,
        options: RankOptions,
    ) -> Result<candidates::Snapshot<'a>> {
        let known_at = search_known_at(reader, &input.scope_ids, input.known_at)?;
        Ok(candidates::Snapshot {
            reader,
            scopes: &self.scopes,
            environments: self.environments.as_deref(),
            conversations: self.conversations.as_deref(),
            query_vector: self.query_vector.as_ref(),
            lexical_filter: None,
            known_at,
            input,
            options,
        })
    }
}

fn search_known_at(
    reader: &db::Reader<'_>,
    scope_ids: &[ScopeId],
    known_at: Option<i64>,
) -> Result<i64> {
    for &scope in scope_ids {
        reader.check()?;
        db::require_scope(reader, scope)?;
    }
    db::known_at(reader, known_at)
}

fn encode_scopes(scope_ids: &[ScopeId], cancel: &Cancel) -> Result<String> {
    let mut scopes = Vec::with_capacity(scope_ids.len());
    for scope in scope_ids {
        cancel.check()?;
        scopes.push(scope.to_string());
    }
    serde_json::to_string(&scopes).map_err(|_| Error::Corrupt("failed to encode search Scopes"))
}

impl Core {
    /// Returns the closest records by combining lexical, semantic, relation,
    /// period-overlap and optional temporal ranking preferences.
    /// When called, the embedder receives the whole query once, outside the search transaction.
    /// Embedding failures other than cancellation are reported in [`SearchOutput::semantic`].
    ///
    /// # Errors
    /// Returns an error for invalid input, unknown Scopes, conflicting Vector
    /// target parameters, cancellation or a failure reading the database.
    pub fn search(
        &self,
        input: &SearchInput,
        embedder: Option<&dyn Embedder>,
        cancel: &Cancel,
    ) -> Result<SearchOutput> {
        self.search_with_filter(input, None, embedder, cancel)
    }

    /// Searches Memories for selective lexical matches or direct semantic matches.
    ///
    /// A Memory qualifies if any passage meets [`LexicalFilter::min_coverage`] or its
    /// direct similarity meets [`SearchInput::min_similarity`] (default [`DEFAULT_SIMILARITY`]).
    /// Prevalence counts all Memories in the selected Scopes at `known_at`, before
    /// candidate restrictions. Filtering preserves [`Core::search`] order and [`SearchHit::lexical`]
    /// and precedes the candidate count and result limit.
    ///
    /// # Errors
    /// Returns [`Error::Invalid`] if `input.scope.kinds` is empty, contains a kind
    /// other than [`RecordKind::Memory`], or either threshold is outside `0.0..=1.0`
    /// or non-finite. Also returns the same errors as [`Core::search`].
    pub fn search_relevant_memories(
        &self,
        input: &SearchInput,
        filter: LexicalFilter,
        embedder: Option<&dyn Embedder>,
        cancel: &Cancel,
    ) -> Result<SearchOutput> {
        cancel.check()?;
        if input.scope.kinds.is_empty() {
            return Err(Invalid::new("kinds", InvalidReason::Empty).into());
        }
        if input
            .scope
            .kinds
            .iter()
            .any(|&kind| kind != RecordKind::Memory)
        {
            return Err(Invalid::new("kinds", InvalidReason::Reserved).into());
        }
        for (field, value) in [
            ("min_coverage", filter.min_coverage),
            ("max_prevalence", filter.max_prevalence),
        ] {
            if !(0.0..=1.0).contains(&value) {
                return Err(Invalid::new(field, InvalidReason::OutOfRange).into());
            }
        }
        self.search_with_filter(input, Some(filter), embedder, cancel)
    }

    fn search_with_filter(
        &self,
        input: &SearchInput,
        filter: Option<LexicalFilter>,
        embedder: Option<&dyn Embedder>,
        cancel: &Cancel,
    ) -> Result<SearchOutput> {
        let prepared = self.prepare_search(input, embedder, cancel)?;
        self.read(cancel, |reader| {
            let mut snapshot = prepared.snapshot(reader, input, RankOptions::default())?;
            snapshot.lexical_filter = filter;
            snapshot.search(
                &prepared.terms,
                prepared.expression.as_deref(),
                prepared.limit,
                prepared.semantic,
            )
        })
    }

    /// Returns whether any requested Scope contains searchable knowledge at `known_at`.
    /// The record must be published by that time. A Claim must also have at least one
    /// evidence Memory saved by then in the same Scope. As in [`Core::search`],
    /// the last write caps the record time. Memory is ignored in `kinds`, and an empty
    /// Scope or kind selection yields `false`.
    ///
    /// # Errors
    /// Returns an error for unknown Scopes, a negative record time, cancellation or a database failure.
    pub fn has_knowledge(
        &self,
        scope_ids: &[ScopeId],
        kinds: &[RecordKind],
        known_at: i64,
        cancel: &Cancel,
    ) -> Result<bool> {
        self.read(cancel, |reader| {
            let known_at = search_known_at(reader, scope_ids, Some(known_at))?;
            let scopes = encode_scopes(scope_ids, cancel)?;
            candidates::has_knowledge(reader, &scopes, kinds, known_at)
        })
    }

    /// Runs `search` with explicit internal ranking switches and returns
    /// channel-level rank and score breakdowns.
    ///
    /// # Errors
    /// Returns the same errors as [`Core::search`].
    #[cfg(any(test, feature = "testing"))]
    pub fn search_explain(
        &self,
        input: &SearchInput,
        embedder: Option<&dyn Embedder>,
        options: SearchEvalOptions,
        cancel: &Cancel,
    ) -> Result<SearchExplainOutput> {
        if let Some(params) = options.rerank {
            params.validate()?;
        }
        let prepared = self.prepare_search(input, embedder, cancel)?;
        self.read(cancel, |reader| {
            let snapshot = prepared.snapshot(reader, input, options.into())?;
            snapshot.search_explain(
                &prepared.terms,
                prepared.expression.as_deref(),
                prepared.limit,
                prepared.semantic,
            )
        })
    }

    fn prepare_search(
        &self,
        input: &SearchInput,
        embedder: Option<&dyn Embedder>,
        cancel: &Cancel,
    ) -> Result<PreparedSearch> {
        cancel.check()?;
        validate_text("query", &input.query, usize::MAX)?;
        let limit = checked_limit(input.limit.unwrap_or(DEFAULT_LIMIT))?;
        conditions::validate(input)?;
        let environments =
            crate::environment::encode_filter(input.environment_ids.as_deref(), cancel)?;
        if !(0.0..=1.0).contains(&input.min_similarity.unwrap_or(DEFAULT_SIMILARITY)) {
            return Err(Invalid::new("min_similarity", InvalidReason::OutOfRange).into());
        }
        let terms = words(&input.query)?;
        let expression = match_expression(&terms, Combine::Any);
        let scopes = encode_scopes(&input.scope_ids, cancel)?;
        let conversations = if let Some(conversations) = &input.conversations {
            let mut pairs = Vec::with_capacity(conversations.len());
            for conversation in conversations {
                cancel.check()?;
                pairs.push((
                    conversation.scope_id.to_string(),
                    conversation.conversation_id.to_string(),
                ));
            }
            Some(
                serde_json::to_string(&pairs)
                    .map_err(|_| Error::Corrupt("failed to encode search conversations"))?,
            )
        } else {
            None
        };
        let (query_vector, semantic) = match embedder {
            Some(embedder) if !input.query.trim().is_empty() => {
                self.embed_query(input, embedder, cancel)?
            }
            _ => (None, SemanticSearch::NotRequested),
        };
        Ok(PreparedSearch {
            query_vector,
            semantic,
            terms,
            expression,
            scopes,
            environments,
            conversations,
            limit: limit as usize,
        })
    }

    /// Drops every cached query Vector. The next search for each query
    /// calls the embedder again.
    ///
    /// Touches only memory: it reads and writes no database state.
    pub fn clear_query_vectors(&self) {
        let entries = self.lock_query_vector_cache().clear();
        drop(entries);
    }

    fn embed_query(
        &self,
        input: &SearchInput,
        embedder: &dyn Embedder,
        cancel: &Cancel,
    ) -> Result<(Option<QueryVector>, SemanticSearch)> {
        let target = embedder.target();
        // A deletion after preflight begins must also invalidate an in-flight reply.
        let clears_seen = input
            .query_vector_cache
            .then(|| self.lock_query_vector_cache().clears());
        let registered = self.read(cancel, |reader| {
            search_known_at(reader, &input.scope_ids, input.known_at)?;
            crate::vector::target_registered(reader, &target)
        })?;
        cancel.check()?;
        let clears_seen = clears_seen.filter(|_| registered);
        if clears_seen.is_some()
            && let Some(vector) = self.lock_query_vector_cache().get(target, &input.query)
        {
            return Ok((Some(QueryVector { target, vector }), SemanticSearch::Cached));
        }
        let reply = embedder.embed(&[&input.query], cancel);
        cancel.check()?;
        let query = reply.and_then(|vectors| {
            let [vector] = vectors
                .try_into()
                .map_err(|_| ApiErrorKind::InvalidResponse)?;
            let query = QueryVector { target, vector };
            if query.is_valid() {
                Ok(query)
            } else {
                Err(ApiErrorKind::InvalidResponse.into())
            }
        });
        match query {
            Ok(query) => {
                if let Some(clears_seen) = clears_seen {
                    self.lock_query_vector_cache().insert(
                        clears_seen,
                        target,
                        &input.query,
                        &query.vector,
                    );
                }
                Ok((Some(query), SemanticSearch::Used))
            }
            Err(error) if error.kind == ApiErrorKind::Cancelled => Err(Error::Cancelled),
            Err(error) => Ok((None, SemanticSearch::Failed(error))),
        }
    }
}
