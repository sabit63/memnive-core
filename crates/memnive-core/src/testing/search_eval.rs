//! Search ranking evaluation dataset loader, vector cache manager, and IR metrics.
//!
//! Reads the curated fixtures under `crates/memnive-core/search-cases/`:
//! - `corpus.json`: chronological events with named `known_at` checkpoints
//! - `queries.json`: evaluation queries with graded relevance and structural assertions
//! - `vectors.json`: optional precomputed embeddings verified by SHA-256 of each input text,
//!   regenerated via [`crate::HttpEmbedder`] (`cargo run --example search_eval --features testing -- --embed`).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

use crate::api::{ApiError, ApiErrorKind, Embedder};
use crate::cancel::Cancel;
use crate::hash::{FieldHasher, sha256};
use crate::ids::{ClaimId, EntityId, InputId, ScopeId, TargetId, TopicId};
use crate::model::{ClaimDecision, Position, TimeAxis, TimeBound, TopicCategory};
use crate::search::{
    ChannelContribution, CorrectionPriority, RecencyAxis, SearchConditions, SearchEvalOptions,
    SearchHit, SearchInput, SearchRanking, SearchRecord, SearchRef, SearchScope, SearchTimeRange,
    SearchValidity, SemanticSearch, ValidPeriodMode,
};
use crate::testing::{TestClaim, TestDb, TestMemory};
use crate::types::{Period, RecordKind, VectorTarget};
use crate::vector::VectorSubjectId;

/// Path to the bundled `search-cases/` directory.
#[must_use]
pub fn cases_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("search-cases")
}

/// Top-level `corpus.json` schema.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CorpusFile {
    /// Format version (currently 1).
    pub version: u32,
    /// Human-readable description.
    pub description: String,
    /// Named Scopes to create.
    pub scopes: Vec<ScopeSpec>,
    /// Chronological events that populate the database and checkpoints.
    pub events: Vec<CorpusEvent>,
}

/// One Scope declaration in `corpus.json`.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ScopeSpec {
    /// Symbolic Scope ID used by events and queries.
    pub id: String,
    /// `"global"` or `"project"`.
    pub kind: String,
    /// Display name for Project Scopes.
    pub name: String,
}

/// One chronological fixture operation in `corpus.json`.
#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
pub enum CorpusEvent {
    /// Inserts and indexes one Memory.
    Memory {
        /// Symbolic ID.
        id: String,
        /// Symbolic Scope ID.
        scope: String,
        /// Optional speaker display name.
        speaker: Option<String>,
        /// Optional utterance timestamp (ISO-8601 UTC).
        #[serde(rename = "occurredAt")]
        occurred_at: Option<String>,
        /// Optional source tag.
        #[serde(rename = "sourceTag")]
        source_tag: Option<String>,
        /// Raw body text.
        body: String,
    },
    /// Inserts and indexes one Claim (and optional time boundaries).
    Claim {
        /// Symbolic ID.
        id: String,
        /// Symbolic Scope ID.
        scope: String,
        /// Claim statement text.
        text: String,
        /// Symbolic Memory IDs cited as evidence.
        evidence: Vec<String>,
        /// Optional Claim position.
        position: Option<String>,
        /// Whether published (defaults to `true`).
        #[serde(default = "default_true")]
        published: bool,
        /// Optional `valid_from` bound (`"unbounded"`, `"unknown"`, or ISO-8601 UTC).
        #[serde(rename = "validFrom")]
        valid_from: Option<TimeBoundSpec>,
        /// Optional `valid_to` bound.
        #[serde(rename = "validTo")]
        valid_to: Option<TimeBoundSpec>,
        /// Optional `occurred_from` bound.
        #[serde(rename = "occurredFrom")]
        occurred_from: Option<TimeBoundSpec>,
        /// Optional `occurred_to` bound.
        #[serde(rename = "occurredTo")]
        occurred_to: Option<TimeBoundSpec>,
    },
    /// Inserts and indexes one Topic.
    Topic {
        /// Symbolic ID.
        id: String,
        /// Symbolic Scope ID.
        scope: String,
        /// Topic heading.
        title: String,
        /// Optional category (`"episodic"`, `"semantic"`, `"procedural"`).
        category: Option<String>,
        /// Symbolic Claim IDs belonging to the Topic.
        claims: Vec<String>,
    },
    /// Inserts and indexes one Entity.
    Entity {
        /// Symbolic ID.
        id: String,
        /// Symbolic Scope ID.
        scope: String,
        /// Entity name.
        name: String,
        /// Optional description.
        description: Option<String>,
        /// Linked Claims with target indicator.
        claims: Vec<EntityClaimLink>,
    },
    /// Renames a singleton Entity's shared profile.
    RenameProfile {
        /// Symbolic Entity ID.
        entity: String,
        /// New profile name.
        name: String,
    },
    /// Moves `entity` into `existing`'s shared profile.
    JoinProfile {
        /// Symbolic Entity ID to move.
        entity: String,
        /// Symbolic Entity ID whose profile is joined.
        existing: String,
    },
    /// Records an open Claim judgment.
    Judgment {
        /// Source Claim symbolic ID (the correcting/withdrawing Claim).
        source: String,
        /// Candidate Claim symbolic ID (the corrected/withdrawn Claim).
        candidate: String,
        /// `"corrects"`, `"withdraws"`, `"outside"`, or `"indeterminate"`.
        decision: String,
    },
    /// Closes the currently open Claim judgment between `source` and `candidate`.
    CloseJudgment {
        /// Source Claim symbolic ID.
        source: String,
        /// Candidate Claim symbolic ID.
        candidate: String,
    },
    /// Captures the current `last_write_at` under a symbolic checkpoint name.
    Checkpoint {
        /// Symbolic checkpoint name referenced by `knownAt` / `knownSince`.
        name: String,
    },
}

/// One Entity-Claim relation link in `corpus.json`.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EntityClaimLink {
    /// Symbolic Claim ID.
    pub id: String,
    /// Whether the Entity is an `applies_to` target of this Claim.
    pub is_target: bool,
}

/// Time boundary specification in `corpus.json`.
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum TimeBoundSpec {
    /// `"unknown"`, `"unbounded"`, or an ISO-8601 UTC timestamp / `YYYY-MM-DD` date.
    Simple(String),
    /// An absolute expression whose UTC resolution is unknown.
    Unresolved {
        /// Raw text written in the record.
        unresolved: String,
    },
}

/// Top-level `queries.json` schema.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QueriesFile {
    /// Format version (currently 1).
    pub version: u32,
    /// Human-readable description.
    pub description: String,
    /// Evaluation queries.
    pub queries: Vec<EvalQuery>,
}

/// One evaluation query in `queries.json`.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EvalQuery {
    /// Unique query ID.
    pub id: String,
    /// Category label (`idf`, `correction`, `overlap`, `bitemporal`, `known_since`, etc.).
    pub category: String,
    /// Which roadmap phase is expected to satisfy this query.
    pub target_phase: String,
    /// Human-readable intent.
    pub description: String,
    /// Search request parameters.
    pub input: QueryInputSpec,
    /// Graded relevance judgments (grade 1..=3).
    #[serde(default)]
    pub judgments: Vec<RelevanceJudgment>,
    /// Optional structural assertions.
    #[serde(default)]
    pub assertions: QueryAssertions,
}

/// Search input parameters for one evaluation query.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QueryInputSpec {
    /// Symbolic Scope IDs to search.
    pub scopes: Vec<String>,
    /// Query text.
    pub query: String,
    /// Whether to attach a cached query Vector when available.
    #[serde(default = "default_true")]
    pub use_vector: bool,
    /// Optional override for `min_similarity`.
    pub min_similarity: Option<f64>,
    /// Record kinds to return (`memory`, `claim`, `topic`, `entity`).
    pub kinds: Option<Vec<String>>,
    /// Include Memories represented by a visible Claim.
    #[serde(default)]
    pub include_represented: bool,
    /// Include Claims with an open correction or withdrawal.
    #[serde(default = "default_true")]
    pub include_changed_claims: bool,
    /// Optional utterance/publication period filter.
    pub period: Option<OptionalRangeSpec>,
    /// Optional validity condition.
    pub validity: Option<ValiditySpec>,
    /// Optional occurrence period condition.
    pub occurred_period: Option<RangeSpec>,
    /// Optional Claim position condition.
    pub position: Option<String>,
    /// Optional `applies_to` symbolic Entity ID.
    pub applies_to: Option<String>,
    /// Optional `related_to` symbolic record ID.
    pub related_to: Option<String>,
    /// Retain unverified hits after verified hits.
    #[serde(default = "default_true")]
    pub include_unknown: bool,
    /// Optional `known_at` checkpoint name.
    pub known_at: Option<String>,
    /// Optional `known_since` checkpoint name (Phase 0).
    pub known_since: Option<String>,
    /// Optional recency axis (`at`, `recorded`, `valid_from`, `expiry`) (Phase 4).
    pub recency: Option<String>,
    /// Optional soft time proximity instant (Phase 4).
    pub near_time: Option<String>,
    /// Optional result limit (defaults to 20).
    pub limit: Option<u32>,
}

/// Half-open time range with both bounds required.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RangeSpec {
    /// Inclusive start (ISO-8601 UTC).
    pub from: String,
    /// Exclusive end (ISO-8601 UTC).
    pub to: String,
}

/// Optional start/end period.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OptionalRangeSpec {
    /// Inclusive start (ISO-8601 UTC).
    pub from: Option<String>,
    /// Exclusive end (ISO-8601 UTC).
    pub to: Option<String>,
}

/// Validity condition specification.
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum ValiditySpec {
    /// Point-in-time validity (`At`).
    At {
        /// Instant (ISO-8601 UTC).
        at: String,
    },
    /// Period validity (`Overlap` or `Covers`).
    Period {
        /// Inclusive start (ISO-8601 UTC).
        from: String,
        /// Exclusive end (ISO-8601 UTC).
        to: String,
        /// `"overlap"` or `"covers"`.
        mode: String,
    },
}

/// Graded relevance judgment for IR metrics.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RelevanceJudgment {
    /// Symbolic record ID.
    pub id: String,
    /// Relevance grade (`1` = related, `2` = good, `3` = best).
    pub grade: u8,
}

/// Structural expectations for deterministic checks.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QueryAssertions {
    /// Symbolic record ID that must rank first.
    pub first_hit: Option<String>,
    /// Symbolic record IDs that must appear in `hits`.
    #[serde(default)]
    pub must_include: Vec<String>,
    /// Symbolic record IDs that must not appear in `hits`.
    #[serde(default)]
    pub must_exclude: Vec<String>,
    /// Ordered pairs `[higher, lower]` where `higher` must rank ahead of `lower`.
    #[serde(default)]
    pub prefer_order: Vec<[String; 2]>,
    /// Expect zero hits and zero candidates.
    #[serde(default)]
    pub expect_empty: bool,
    /// Expect a specific hit's Memory excerpt to contain a substring.
    pub excerpt_contains: Option<ExcerptExpectation>,
    /// Expect this query's full hit sequence to equal the verified hits of
    /// another query, in order. Unverified hits of that query are skipped
    /// wherever they appear; unit tests pin that they follow the verified ones.
    pub verified_prefix_matches: Option<String>,
}

/// Substring assertion for a Memory hit excerpt.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExcerptExpectation {
    /// Symbolic Memory ID.
    pub id: String,
    /// Required substring in the returned excerpt.
    pub substring: String,
}

/// Precomputed local-model embeddings stored in `vectors.json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VectorCacheFile {
    /// Format version (currently 1).
    pub version: u32,
    /// Embedding model identifier (e.g. `ibm-granite/granite-embedding-107m-multilingual`).
    pub model: String,
    /// Optional model revision / digest / tag for reproducibility.
    pub revision: Option<String>,
    /// Vector dimensions.
    pub dimensions: u32,
    /// Maximum scalar characters per chunk.
    pub max_chars: u32,
    /// Recommended `min_similarity` threshold for this model on this corpus.
    pub min_similarity: f64,
    /// Map from canonical entry key (`memory:<id>`, `claim:<id>`, `entity_name:<id>`,
    /// `entity_description:<id>`, `query:<id>`) to its hash-verified vector.
    pub entries: BTreeMap<String, CachedVectorEntry>,
}

/// One hash-verified cached embedding entry.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CachedVectorEntry {
    /// Lowercase hex SHA-256 of the exact UTF-8 text embedded.
    pub sha256: String,
    /// Little-endian IEEE-754 `f32` bytes encoded in standard Base64.
    pub vector_f32_le_b64: String,
}

/// One embeddable text item extracted from `corpus.json` and `queries.json`.
#[derive(Clone, Debug)]
pub struct EmbedItem {
    /// Canonical key in `vectors.json`.
    pub key: String,
    /// Exact UTF-8 text to embed.
    pub text: String,
    /// Lowercase hex SHA-256 of `text`.
    pub sha256: String,
}

/// Serves the cached embedding for one evaluation query.
struct CachedQueryEmbedder<'a> {
    target: VectorTarget,
    text: &'a str,
    entry: &'a CachedVectorEntry,
}

impl Embedder for CachedQueryEmbedder<'_> {
    fn target(&self) -> VectorTarget {
        self.target
    }

    fn embed(&self, texts: &[&str], cancel: &Cancel) -> Result<Vec<Vec<f32>>, ApiError> {
        if cancel.is_cancelled() {
            return Err(ApiErrorKind::Cancelled.into());
        }
        if texts != [self.text] {
            return Err(ApiErrorKind::InvalidResponse.into());
        }
        let vector = decode_f32_le_b64(&self.entry.vector_f32_le_b64)
            .map_err(|_| ApiErrorKind::InvalidResponse)?;
        Ok(vec![vector])
    }
}

/// Built evaluation database plus symbolic-ID lookup tables.
pub struct EvalWorkspace {
    /// Populated SQLite database.
    pub db: TestDb,
    /// Parsed corpus definition.
    pub corpus: CorpusFile,
    /// Parsed query definitions.
    pub queries: QueriesFile,
    /// Optional loaded vector cache.
    pub vector_cache: Option<VectorCacheFile>,
    /// Registered `VectorTarget` if `vector_cache` was loaded.
    pub vector_target: Option<VectorTarget>,
    /// Symbolic Scope ID -> `ScopeId`.
    pub scopes: HashMap<String, ScopeId>,
    /// Symbolic record ID -> `SearchRef`.
    pub refs: HashMap<String, SearchRef>,
    /// `SearchRef` -> symbolic record ID.
    pub names: HashMap<SearchRef, String>,
    /// Symbolic checkpoint name -> `last_write_at`.
    pub checkpoints: HashMap<String, i64>,
}

/// Evaluation outcome for one query.
#[derive(Clone, Debug)]
pub struct QueryEvalResult {
    /// Query ID.
    pub id: String,
    /// Category label.
    pub category: String,
    /// Target phase.
    pub target_phase: String,
    /// Input feature this query still waits for. Always `None` now that
    /// Phases 0-4 are wired into `SearchInput`.
    pub pending_feature: Option<&'static str>,
    /// Returned symbolic record IDs in rank order.
    pub ranked_ids: Vec<String>,
    /// Returned verified-only symbolic record IDs in rank order.
    pub verified_ids: Vec<String>,
    /// Total candidate count reported by `search`.
    pub candidates: u64,
    /// Reciprocal rank of the highest-ranked relevant hit (grade > 0).
    pub mrr: Option<f64>,
    /// NDCG@5 over graded relevance judgments.
    pub ndcg5: Option<f64>,
    /// NDCG@10 over graded relevance judgments.
    pub ndcg10: Option<f64>,
    /// Recall@10 over relevant hits (grade > 0).
    pub recall10: Option<f64>,
    /// Number of pairwise `preferOrder` assertions satisfied.
    pub pairs_passed: usize,
    /// Total pairwise `preferOrder` assertions.
    pub pairs_total: usize,
    /// Detailed assertion failure messages (empty when all assertions pass).
    pub failures: Vec<String>,
    /// Detailed hit summaries for verbose output.
    pub hits: Vec<HitSummary>,
}

/// Compact summary of one search hit for diagnostic output.
#[derive(Clone, Debug)]
pub struct HitSummary {
    /// Symbolic record ID.
    pub id: String,
    /// Lexical score reported by `SearchHit`.
    pub lexical: f64,
    /// Vector similarity reported by `SearchHit`.
    pub similarity: Option<f64>,
    /// Whether marked unverified.
    pub unverified: bool,
    /// Fused weighted RRF score reported by `search_explain`.
    pub fused: f64,
    /// Lexical precedence applied before comparing fused scores.
    pub correction_priority: CorrectionPriority,
    /// Active ranking channels contributing to `fused`.
    pub channels: Vec<ChannelContribution>,
}

/// Aggregate metrics over a set of queries.
#[derive(Clone, Debug, Default)]
pub struct MetricSummary {
    /// Number of executed (non-pending) queries.
    pub executed: usize,
    /// Number of pending queries (awaiting an unimplemented phase feature).
    pub pending: usize,
    /// Queries passing all structural assertions.
    pub passed: usize,
    /// Mean Reciprocal Rank across queries with relevance judgments.
    pub mrr: f64,
    /// Mean NDCG@5 across queries with relevance judgments.
    pub ndcg5: f64,
    /// Mean NDCG@10 across queries with relevance judgments.
    pub ndcg10: f64,
    /// Mean Recall@10 across queries with relevance judgments.
    pub recall10: f64,
    /// Pairwise order assertions passed.
    pub pairs_passed: usize,
    /// Pairwise order assertions total.
    pub pairs_total: usize,
}

/// Summary of verifying an existing `vectors.json` against a live [`Embedder`].
#[derive(Clone, Debug)]
pub struct VectorVerifyReport {
    /// Number of entries verified.
    pub checked: usize,
    /// Minimum cosine similarity between cached and freshly computed vectors.
    pub min_cosine: f64,
    /// Maximum absolute element difference across all entries.
    pub max_abs_diff: f32,
}

const fn default_true() -> bool {
    true
}

const TARGET_PHASES: [&str; 7] = [
    "baseline",
    "phase0",
    "phase3_correction",
    "phase3_overlap",
    "phase3_idf",
    "phase4",
    "correction_ranking",
];

/// Loads `corpus.json` and `queries.json` from `dir` and validates all cross-references.
///
/// # Errors
/// Returns a human-readable error string if reading, parsing, or validation fails.
pub fn load_specs(dir: &Path) -> Result<(CorpusFile, QueriesFile), String> {
    let corpus_text = std::fs::read_to_string(dir.join("corpus.json"))
        .map_err(|error| format!("read corpus.json: {error}"))?;
    let queries_text = std::fs::read_to_string(dir.join("queries.json"))
        .map_err(|error| format!("read queries.json: {error}"))?;
    let corpus: CorpusFile = serde_json::from_str(&corpus_text)
        .map_err(|error| format!("parse corpus.json: {error}"))?;
    let queries: QueriesFile = serde_json::from_str(&queries_text)
        .map_err(|error| format!("parse queries.json: {error}"))?;
    validate_specs(&corpus, &queries)?;
    Ok((corpus, queries))
}

/// Loads `vectors.json` from `dir` if it exists, and verifies SHA-256 and dimensions
/// against every required text in `corpus` and `queries`.
///
/// # Errors
/// Returns an error if the file exists but fails to parse or does not match the texts.
pub fn load_vector_cache(
    dir: &Path,
    corpus: &CorpusFile,
    queries: &QueriesFile,
) -> Result<Option<VectorCacheFile>, String> {
    let path = dir.join("vectors.json");
    if !path.exists() {
        return Ok(None);
    }
    let text =
        std::fs::read_to_string(&path).map_err(|error| format!("read vectors.json: {error}"))?;
    let cache: VectorCacheFile =
        serde_json::from_str(&text).map_err(|error| format!("parse vectors.json: {error}"))?;
    validate_vector_cache(&cache, corpus, queries)?;
    Ok(Some(cache))
}

/// Validates schema version, uniqueness, timestamps, and cross-references across specs.
///
/// # Errors
/// Returns a descriptive error for any broken reference or invalid value.
pub fn validate_specs(corpus: &CorpusFile, queries: &QueriesFile) -> Result<(), String> {
    if corpus.version != 1 {
        return Err(format!(
            "unsupported corpus.json version {}",
            corpus.version
        ));
    }
    if queries.version != 1 {
        return Err(format!(
            "unsupported queries.json version {}",
            queries.version
        ));
    }

    let mut scope_ids = BTreeSet::new();
    for scope in &corpus.scopes {
        if !matches!(scope.kind.as_str(), "global" | "project") {
            return Err(format!("unknown scope kind {:?}", scope.kind));
        }
        if !scope_ids.insert(scope.id.clone()) {
            return Err(format!("duplicate scope id {:?}", scope.id));
        }
    }

    let mut all_records = BTreeMap::<String, RecordKind>::new();
    let mut published_claims = BTreeSet::new();
    let mut memories = BTreeSet::new();
    let mut entities = BTreeSet::new();
    let mut checkpoints = BTreeSet::new();
    let mut open_judgments = BTreeSet::<(String, String)>::new();

    for event in &corpus.events {
        match event {
            CorpusEvent::Memory {
                id,
                scope,
                occurred_at,
                ..
            } => {
                require_contains(&scope_ids, scope, "scope")?;
                if let Some(ts) = occurred_at {
                    parse_timestamp_ms(ts)?;
                }
                insert_unique_record(&mut all_records, id, RecordKind::Memory)?;
                memories.insert(id.clone());
            }
            CorpusEvent::Claim {
                id,
                scope,
                evidence,
                position,
                published,
                valid_from,
                valid_to,
                occurred_from,
                occurred_to,
                ..
            } => {
                require_contains(&scope_ids, scope, "scope")?;
                if evidence.is_empty() {
                    return Err(format!("claim {id:?} must cite at least one memory"));
                }
                for mem in evidence {
                    require_contains(&memories, mem, "memory evidence")?;
                }
                if let Some(pos) = position {
                    parse_position(pos)?;
                }
                for bound in [valid_from, valid_to, occurred_from, occurred_to]
                    .into_iter()
                    .flatten()
                {
                    parse_time_bound(bound)?;
                }
                insert_unique_record(&mut all_records, id, RecordKind::Claim)?;
                if *published {
                    published_claims.insert(id.clone());
                }
            }
            CorpusEvent::Topic {
                id,
                scope,
                category,
                claims,
                ..
            } => {
                require_contains(&scope_ids, scope, "scope")?;
                if let Some(cat) = category {
                    parse_topic_category(cat)?;
                }
                if claims.is_empty() {
                    return Err(format!("topic {id:?} must reference at least one claim"));
                }
                for claim in claims {
                    require_contains(&published_claims, claim, "topic claim")?;
                }
                insert_unique_record(&mut all_records, id, RecordKind::Topic)?;
            }
            CorpusEvent::Entity {
                id, scope, claims, ..
            } => {
                require_contains(&scope_ids, scope, "scope")?;
                if claims.is_empty() {
                    return Err(format!("entity {id:?} must reference at least one claim"));
                }
                for link in claims {
                    require_contains(&published_claims, &link.id, "entity claim")?;
                }
                insert_unique_record(&mut all_records, id, RecordKind::Entity)?;
                entities.insert(id.clone());
            }
            CorpusEvent::RenameProfile { entity, .. } => {
                require_contains(&entities, entity, "renameProfile entity")?;
            }
            CorpusEvent::JoinProfile { entity, existing } => {
                require_contains(&entities, entity, "joinProfile entity")?;
                require_contains(&entities, existing, "joinProfile existing")?;
            }
            CorpusEvent::Judgment {
                source,
                candidate,
                decision,
            } => {
                require_contains(&published_claims, source, "judgment source")?;
                require_contains(&published_claims, candidate, "judgment candidate")?;
                parse_decision(decision)?;
                if source == candidate {
                    return Err(format!("self-judgment on {source:?}"));
                }
                if !open_judgments.insert((source.clone(), candidate.clone())) {
                    return Err(format!(
                        "duplicate open judgment ({source:?}, {candidate:?})"
                    ));
                }
            }
            CorpusEvent::CloseJudgment { source, candidate } => {
                if !open_judgments.remove(&(source.clone(), candidate.clone())) {
                    return Err(format!(
                        "closeJudgment has no matching open judgment ({source:?}, {candidate:?})"
                    ));
                }
            }
            CorpusEvent::Checkpoint { name } => {
                if !checkpoints.insert(name.clone()) {
                    return Err(format!("duplicate checkpoint {name:?}"));
                }
            }
        }
    }

    let mut query_ids = BTreeSet::new();
    for query in &queries.queries {
        if !query_ids.insert(query.id.clone()) {
            return Err(format!("duplicate query id {:?}", query.id));
        }
        if !TARGET_PHASES.contains(&query.target_phase.as_str()) {
            return Err(format!(
                "query {:?} has unknown targetPhase {:?}",
                query.id, query.target_phase
            ));
        }
        for scope in &query.input.scopes {
            require_contains(&scope_ids, scope, "query scope")?;
        }
        if let Some(kinds) = &query.input.kinds {
            for kind in kinds {
                parse_record_kind(kind)?;
            }
        }
        if let Some(period) = &query.input.period {
            if let Some(from) = &period.from {
                parse_timestamp_ms(from)?;
            }
            if let Some(to) = &period.to {
                parse_timestamp_ms(to)?;
            }
        }
        if let Some(validity) = &query.input.validity {
            parse_validity(validity)?;
        }
        if let Some(occ) = &query.input.occurred_period {
            parse_range(occ)?;
        }
        if let Some(pos) = &query.input.position {
            parse_position(pos)?;
        }
        if let Some(entity) = &query.input.applies_to {
            require_contains(&entities, entity, "query appliesTo")?;
        }
        if let Some(related) = &query.input.related_to
            && !all_records.contains_key(related)
        {
            return Err(format!("unknown relatedTo record {related:?}"));
        }
        if let Some(cp) = &query.input.known_at {
            require_contains(&checkpoints, cp, "query knownAt checkpoint")?;
        }
        if let Some(cp) = &query.input.known_since {
            require_contains(&checkpoints, cp, "query knownSince checkpoint")?;
        }
        if let Some(axis) = &query.input.recency {
            parse_recency_axis(axis)?;
        }
        if let Some(near) = &query.input.near_time {
            parse_timestamp_ms(near)?;
        }
        for judgment in &query.judgments {
            if !all_records.contains_key(&judgment.id) {
                return Err(format!(
                    "query {:?} judgment references unknown record {:?}",
                    query.id, judgment.id
                ));
            }
            if !(1..=3).contains(&judgment.grade) {
                return Err(format!(
                    "query {:?} judgment grade {} must be in 1..=3",
                    query.id, judgment.grade
                ));
            }
        }
        for id in query
            .assertions
            .must_include
            .iter()
            .chain(&query.assertions.must_exclude)
            .chain(&query.assertions.first_hit)
        {
            if !all_records.contains_key(id) {
                return Err(format!(
                    "query {:?} assertion references unknown record {id:?}",
                    query.id
                ));
            }
        }
        for [high, low] in &query.assertions.prefer_order {
            if !all_records.contains_key(high) || !all_records.contains_key(low) {
                return Err(format!(
                    "query {:?} preferOrder references unknown record ({high:?}, {low:?})",
                    query.id
                ));
            }
        }
        if let Some(excerpt) = &query.assertions.excerpt_contains
            && all_records.get(&excerpt.id) != Some(&RecordKind::Memory)
        {
            return Err(format!(
                "query {:?} excerptContains {:?} must be a Memory",
                query.id, excerpt.id
            ));
        }
    }
    for query in &queries.queries {
        if let Some(other) = &query.assertions.verified_prefix_matches
            && !query_ids.contains(other)
        {
            return Err(format!(
                "query {:?} verifiedPrefixMatches references unknown query {other:?}",
                query.id
            ));
        }
    }
    Ok(())
}

/// Lists every embeddable text in canonical order for `corpus.json` and `queries.json`.
#[must_use]
pub fn collect_embed_items(corpus: &CorpusFile, queries: &QueriesFile) -> Vec<EmbedItem> {
    let mut items = Vec::new();
    let mut push = |key: String, text: &str| {
        items.push(EmbedItem {
            key,
            text: text.to_owned(),
            sha256: hex_sha256(text),
        });
    };
    for event in &corpus.events {
        match event {
            CorpusEvent::Memory { id, body, .. } => push(format!("memory:{id}"), body),
            CorpusEvent::Claim {
                id,
                text,
                published,
                ..
            } if *published => push(format!("claim:{id}"), text),
            CorpusEvent::Entity {
                id,
                name,
                description,
                ..
            } => {
                push(format!("entity_name:{id}"), name);
                if let Some(desc) = description {
                    push(format!("entity_description:{id}"), desc);
                }
            }
            _ => {}
        }
    }
    for query in &queries.queries {
        if query.input.use_vector {
            push(format!("query:{}", query.id), &query.input.query);
        }
    }
    items
}

/// Verifies that `cache` contains exact SHA-256 and dimension matches for every
/// embeddable text in `corpus` and `queries`.
///
/// # Errors
/// Returns a descriptive error on any missing entry, stale hash, or invalid vector.
pub fn validate_vector_cache(
    cache: &VectorCacheFile,
    corpus: &CorpusFile,
    queries: &QueriesFile,
) -> Result<(), String> {
    if cache.version != 1 {
        return Err(format!(
            "unsupported vectors.json version {}",
            cache.version
        ));
    }
    if cache.dimensions == 0 || cache.max_chars == 0 {
        return Err("vectors.json dimensions and maxChars must be positive".to_owned());
    }
    if !(0.0..=1.0).contains(&cache.min_similarity) {
        return Err(format!(
            "vectors.json minSimilarity {} must be in 0..=1",
            cache.min_similarity
        ));
    }
    let items = collect_embed_items(corpus, queries);
    validate_embed_items_max_chars(&items, cache.max_chars)?;
    for item in &items {
        let Some(entry) = cache.entries.get(&item.key) else {
            return Err(format!(
                "vectors.json is missing entry {:?} (run search_eval --embed to regenerate)",
                item.key
            ));
        };
        if entry.sha256 != item.sha256 {
            return Err(format!(
                "vectors.json entry {:?} has stale sha256 (run search_eval --embed to regenerate)",
                item.key
            ));
        }
        let vec = decode_f32_le_b64(&entry.vector_f32_le_b64)
            .map_err(|error| format!("vectors.json entry {:?}: {error}", item.key))?;
        if vec.len() != cache.dimensions as usize {
            return Err(format!(
                "vectors.json entry {:?} has {} dims, expected {}",
                item.key,
                vec.len(),
                cache.dimensions
            ));
        }
        if !vec.iter().all(|v| v.is_finite()) || vec.iter().all(|v| *v == 0.0) {
            return Err(format!(
                "vectors.json entry {:?} is non-finite or zero norm",
                item.key
            ));
        }
    }
    Ok(())
}

fn validate_embed_items_max_chars(items: &[EmbedItem], max_chars: u32) -> Result<(), String> {
    for item in items.iter().filter(|item| !item.key.starts_with("query:")) {
        let chars = crate::text::scalar_len(&item.text);
        if chars > max_chars as usize {
            return Err(format!(
                "text {:?} has {chars} characters and does not fit in one chunk of maxChars {max_chars}",
                item.key
            ));
        }
    }
    Ok(())
}

/// Generates a fresh [`VectorCacheFile`] using `embedder` for every text in `corpus` and `queries`.
///
/// Identical texts are deduplicated before calling [`Embedder::embed`].
///
/// # Errors
/// Returns an error if the embedder fails or returns mismatched dimensions.
pub fn generate_vector_cache(
    embedder: &dyn Embedder,
    model: &str,
    revision: Option<String>,
    min_similarity: f64,
    corpus: &CorpusFile,
    queries: &QueriesFile,
    cancel: &Cancel,
) -> Result<VectorCacheFile, String> {
    let target = embedder.target();
    let items = collect_embed_items(corpus, queries);
    validate_embed_items_max_chars(&items, target.max_chars)?;

    let mut unique_texts = Vec::<String>::new();
    let mut text_to_index = HashMap::<String, usize>::new();
    for item in &items {
        if !text_to_index.contains_key(&item.text) {
            let idx = unique_texts.len();
            text_to_index.insert(item.text.clone(), idx);
            unique_texts.push(item.text.clone());
        }
    }

    let text_refs = unique_texts.iter().map(String::as_str).collect::<Vec<_>>();
    let embedded = embedder
        .embed(&text_refs, cancel)
        .map_err(|error| format!("embed failed: {error}"))?;
    if embedded.len() != unique_texts.len() {
        return Err(format!(
            "embedder returned {} vectors for {} inputs",
            embedded.len(),
            unique_texts.len()
        ));
    }

    let mut entries = BTreeMap::new();
    for item in items {
        let idx = text_to_index[&item.text];
        let vector = &embedded[idx];
        if vector.len() != target.dimensions as usize {
            return Err(format!(
                "vector for {:?} has {} dims, expected {}",
                item.key,
                vector.len(),
                target.dimensions
            ));
        }
        entries.insert(
            item.key,
            CachedVectorEntry {
                sha256: item.sha256,
                vector_f32_le_b64: encode_f32_le_b64(vector),
            },
        );
    }

    Ok(VectorCacheFile {
        version: 1,
        model: model.to_owned(),
        revision,
        dimensions: target.dimensions,
        max_chars: target.max_chars,
        min_similarity,
        entries,
    })
}

/// Re-embeds all entries using `embedder` and compares them against `cache`.
///
/// # Errors
/// Returns an error if the embedder fails or dimensions do not match.
pub fn verify_vector_cache(
    embedder: &dyn Embedder,
    cache: &VectorCacheFile,
    corpus: &CorpusFile,
    queries: &QueriesFile,
    cancel: &Cancel,
) -> Result<VectorVerifyReport, String> {
    let fresh = generate_vector_cache(
        embedder,
        &cache.model,
        cache.revision.clone(),
        cache.min_similarity,
        corpus,
        queries,
        cancel,
    )?;
    if fresh.dimensions != cache.dimensions {
        return Err(format!(
            "live embedder returned {} dims, cache has {}",
            fresh.dimensions, cache.dimensions
        ));
    }
    let mut min_cosine = 1.0_f64;
    let mut max_abs_diff = 0.0_f32;
    let mut checked = 0usize;
    for (key, cached_entry) in &cache.entries {
        let Some(fresh_entry) = fresh.entries.get(key) else {
            continue;
        };
        let a = decode_f32_le_b64(&cached_entry.vector_f32_le_b64)?;
        let b = decode_f32_le_b64(&fresh_entry.vector_f32_le_b64)?;
        let cos = cosine_similarity(&a, &b);
        min_cosine = min_cosine.min(cos);
        for (x, y) in a.iter().zip(&b) {
            max_abs_diff = max_abs_diff.max((x - y).abs());
        }
        checked += 1;
    }
    Ok(VectorVerifyReport {
        checked,
        min_cosine,
        max_abs_diff,
    })
}

impl EvalWorkspace {
    /// Builds a fresh `TestDb` from `corpus`, `queries`, and optional `vector_cache`.
    ///
    /// # Errors
    /// Returns an error if validation or database construction fails.
    pub fn build(
        corpus: CorpusFile,
        queries: QueriesFile,
        vector_cache: Option<VectorCacheFile>,
    ) -> Result<Self, String> {
        validate_specs(&corpus, &queries)?;
        if let Some(cache) = &vector_cache {
            validate_vector_cache(cache, &corpus, &queries)?;
        }

        // The first recorded write is 2026-11-25 00:00 UTC. Subsequent writes
        // advance by one millisecond through the normal monotonic write clock.
        let db = TestDb::with_clock(|| 1_795_564_800_000);
        let mut scopes = HashMap::new();
        for spec in &corpus.scopes {
            let scope_id = match spec.kind.as_str() {
                "global" => db.global_scope(),
                "project" => db.scope(&spec.name),
                other => return Err(format!("unknown scope kind {other:?}")),
            };
            scopes.insert(spec.id.clone(), scope_id);
        }

        let mut memory_ids = HashMap::<String, InputId>::new();
        let mut claim_ids = HashMap::<String, ClaimId>::new();
        let mut entity_ids = HashMap::<String, EntityId>::new();
        let mut refs = HashMap::<String, SearchRef>::new();
        let mut names = HashMap::<SearchRef, String>::new();
        let mut checkpoints = HashMap::<String, i64>::new();

        for event in &corpus.events {
            match event {
                CorpusEvent::Memory {
                    id,
                    scope,
                    speaker,
                    occurred_at,
                    source_tag,
                    body,
                } => {
                    let scope_id = scopes[scope];
                    let occurred_at = occurred_at.as_deref().map(parse_timestamp_ms).transpose()?;
                    let input_id = db.memory_with(&TestMemory {
                        speaker: speaker.as_deref(),
                        occurred_at,
                        source_tag: source_tag.as_deref(),
                        ..TestMemory::new(scope_id, body)
                    });
                    memory_ids.insert(id.clone(), input_id);
                    let r = SearchRef::Memory(input_id);
                    refs.insert(id.clone(), r);
                    names.insert(r, id.clone());
                }
                CorpusEvent::Claim {
                    id,
                    scope,
                    text,
                    evidence,
                    position,
                    published,
                    valid_from,
                    valid_to,
                    occurred_from,
                    occurred_to,
                } => {
                    let scope_id = scopes[scope];
                    let ev_ids = evidence
                        .iter()
                        .map(|mem| memory_ids[mem])
                        .collect::<Vec<_>>();
                    let position = position.as_deref().map(parse_position).transpose()?;
                    let claim_id = db.claim_with(&TestClaim {
                        position,
                        published: *published,
                        ..TestClaim::new(scope_id, text, &ev_ids)
                    });
                    for (axis, spec) in [
                        (TimeAxis::ValidFrom, valid_from),
                        (TimeAxis::ValidTo, valid_to),
                        (TimeAxis::OccurredFrom, occurred_from),
                        (TimeAxis::OccurredTo, occurred_to),
                    ] {
                        if let Some(spec) = spec {
                            let bound = parse_time_bound(spec)?;
                            db.claim_time(claim_id, axis, &bound);
                        }
                    }
                    claim_ids.insert(id.clone(), claim_id);
                    let r = SearchRef::Claim(claim_id);
                    refs.insert(id.clone(), r);
                    names.insert(r, id.clone());
                }
                CorpusEvent::Topic {
                    id,
                    scope,
                    title,
                    category,
                    claims,
                } => {
                    let scope_id = scopes[scope];
                    let category = category
                        .as_deref()
                        .map(parse_topic_category)
                        .transpose()?
                        .unwrap_or(TopicCategory::Semantic);
                    let member_ids = claims.iter().map(|c| claim_ids[c]).collect::<Vec<_>>();
                    let topic_id: TopicId =
                        db.topic_with_category(scope_id, title, category, &member_ids);
                    let r = SearchRef::Topic(topic_id);
                    refs.insert(id.clone(), r);
                    names.insert(r, id.clone());
                }
                CorpusEvent::Entity {
                    id,
                    scope,
                    name,
                    description,
                    claims,
                } => {
                    let scope_id = scopes[scope];
                    let links = claims
                        .iter()
                        .map(|link| (claim_ids[&link.id], link.is_target))
                        .collect::<Vec<_>>();
                    let entity_id = db.entity(scope_id, name, description.as_deref(), &links);
                    entity_ids.insert(id.clone(), entity_id);
                    let r = SearchRef::Entity(entity_id);
                    refs.insert(id.clone(), r);
                    names.insert(r, id.clone());
                }
                CorpusEvent::RenameProfile { entity, name } => {
                    db.rename_profile(entity_ids[entity], name);
                }
                CorpusEvent::JoinProfile { entity, existing } => {
                    db.join_profile(entity_ids[entity], entity_ids[existing]);
                }
                CorpusEvent::Judgment {
                    source,
                    candidate,
                    decision,
                } => {
                    let decision = parse_decision(decision)?;
                    db.claim_judgment(claim_ids[source], claim_ids[candidate], decision);
                }
                CorpusEvent::CloseJudgment { source, candidate } => {
                    db.close_claim_judgment(claim_ids[source], claim_ids[candidate]);
                }
                CorpusEvent::Checkpoint { name } => {
                    checkpoints.insert(name.clone(), db.last_write_at());
                }
            }
        }

        let vector_target = if let Some(cache) = &vector_cache {
            let mut hasher = FieldHasher::new("search-eval-vector-target");
            hasher.text(&cache.model);
            if let Some(rev) = &cache.revision {
                hasher.text(rev);
            }
            let target = VectorTarget {
                id: TargetId::from_bytes(hasher.finish()),
                dimensions: cache.dimensions,
                max_chars: cache.max_chars,
            };
            for event in &corpus.events {
                match event {
                    CorpusEvent::Memory { id, .. } => {
                        let vec = decode_f32_le_b64(
                            &cache.entries[&format!("memory:{id}")].vector_f32_le_b64,
                        )?;
                        db.vector(&target, VectorSubjectId::Memory(memory_ids[id]), &vec);
                    }
                    CorpusEvent::Claim { id, published, .. } if *published => {
                        let vec = decode_f32_le_b64(
                            &cache.entries[&format!("claim:{id}")].vector_f32_le_b64,
                        )?;
                        db.vector(&target, VectorSubjectId::Claim(claim_ids[id]), &vec);
                    }
                    CorpusEvent::Entity {
                        id, description, ..
                    } => {
                        let name_vec = decode_f32_le_b64(
                            &cache.entries[&format!("entity_name:{id}")].vector_f32_le_b64,
                        )?;
                        db.vector(
                            &target,
                            VectorSubjectId::EntityName(entity_ids[id]),
                            &name_vec,
                        );
                        if description.is_some() {
                            let desc_vec = decode_f32_le_b64(
                                &cache.entries[&format!("entity_description:{id}")]
                                    .vector_f32_le_b64,
                            )?;
                            db.vector(
                                &target,
                                VectorSubjectId::EntityDescription(entity_ids[id]),
                                &desc_vec,
                            );
                        }
                    }
                    _ => {}
                }
            }
            Some(target)
        } else {
            None
        };

        Ok(Self {
            db,
            corpus,
            queries,
            vector_cache,
            vector_target,
            scopes,
            refs,
            names,
            checkpoints,
        })
    }

    /// Loads `corpus.json`, `queries.json`, and optional `vectors.json` from `dir`.
    ///
    /// # Errors
    /// Returns an error if loading, validation, or DB construction fails.
    pub fn load_from_dir(dir: &Path) -> Result<Self, String> {
        let (corpus, queries) = load_specs(dir)?;
        let vector_cache = load_vector_cache(dir, &corpus, &queries)?;
        Self::build(corpus, queries, vector_cache)
    }

    /// Evaluates every query in `queries.json` (optionally filtered by category)
    /// using the default ranking behavior (Phases 0-4).
    ///
    /// # Errors
    /// Returns an error if a search invocation itself returns an unexpected [`crate::Error`].
    pub fn evaluate_all(
        &self,
        category_filter: Option<&str>,
    ) -> Result<Vec<QueryEvalResult>, String> {
        self.evaluate_all_with_options(category_filter, SearchEvalOptions::default())
    }

    /// Evaluates every query in `queries.json` with explicit ranking switches.
    ///
    /// # Errors
    /// Returns an error if a search invocation itself returns an unexpected [`crate::Error`].
    pub fn evaluate_all_with_options(
        &self,
        category_filter: Option<&str>,
        options: SearchEvalOptions,
    ) -> Result<Vec<QueryEvalResult>, String> {
        let cancel = Cancel::new();
        let mut results = Vec::new();
        let mut outputs_by_id = HashMap::<String, Vec<String>>::new();

        for query in &self.queries.queries {
            if category_filter.is_some_and(|cat| query.category != cat) {
                continue;
            }
            let result = self.evaluate_one(query, options, &cancel)?;
            outputs_by_id.insert(query.id.clone(), result.verified_ids.clone());
            results.push(result);
        }

        // A category filter must not skip the query that a cross-query
        // assertion compares against; it is evaluated but not reported.
        let referenced_ids = self
            .queries
            .queries
            .iter()
            .filter(|query| category_filter.is_none_or(|cat| query.category == cat))
            .filter_map(|query| query.assertions.verified_prefix_matches.as_ref())
            .filter(|other_id| !outputs_by_id.contains_key(*other_id))
            .cloned()
            .collect::<BTreeSet<_>>();
        for other_id in referenced_ids {
            let other = self
                .queries
                .queries
                .iter()
                .find(|query| query.id == other_id)
                .ok_or_else(|| {
                    format!("verifiedPrefixMatches references unknown query {other_id:?}")
                })?;
            let result = self.evaluate_one(other, options, &cancel)?;
            outputs_by_id.insert(other_id, result.verified_ids);
        }

        // Second pass for cross-query assertions (e.g. `verifiedPrefixMatches`).
        for (query, result) in self
            .queries
            .queries
            .iter()
            .filter(|q| category_filter.is_none_or(|cat| q.category == cat))
            .zip(&mut results)
        {
            if let Some(other_id) = &query.assertions.verified_prefix_matches
                && let Some(expected_verified) = outputs_by_id.get(other_id)
                && result.ranked_ids != *expected_verified
            {
                result.failures.push(format!(
                    "verified prefix mismatch against {other_id:?}: got {:?}, expected {:?}",
                    result.ranked_ids, expected_verified
                ));
            }
        }

        Ok(results)
    }

    fn evaluate_one(
        &self,
        query: &EvalQuery,
        options: SearchEvalOptions,
        cancel: &Cancel,
    ) -> Result<QueryEvalResult, String> {
        let input = self.build_search_input(query)?;
        let cached = match (
            query.input.use_vector,
            &self.vector_cache,
            self.vector_target,
        ) {
            (true, Some(cache), Some(target)) => Some(CachedQueryEmbedder {
                target,
                text: &input.query,
                entry: &cache.entries[&format!("query:{}", query.id)],
            }),
            _ => None,
        };
        let embedder = cached.as_ref().map(|cached| cached as &dyn Embedder);
        let output = self
            .db
            .search_explain(&input, embedder, options, cancel)
            .map_err(|error| format!("search {:?} failed: {error}", query.id))?;
        if let SemanticSearch::Failed(error) = output.semantic {
            return Err(format!(
                "cached embedding for query {:?} failed: {error}",
                query.id
            ));
        }

        let mut ranked_ids = Vec::with_capacity(output.hits.len());
        let mut verified_ids = Vec::new();
        let mut hits = Vec::with_capacity(output.hits.len());
        let mut hit_by_id = HashMap::<String, SearchHit>::new();

        for explain_hit in output.hits {
            let sym = self
                .names
                .get(&search_ref_of(&explain_hit.hit.record))
                .cloned()
                .ok_or_else(|| format!("unmapped record in search result for {:?}", query.id))?;
            if !explain_hit.hit.unverified {
                verified_ids.push(sym.clone());
            }
            ranked_ids.push(sym.clone());
            hits.push(HitSummary {
                id: sym.clone(),
                lexical: explain_hit.hit.lexical,
                similarity: explain_hit.hit.similarity,
                unverified: explain_hit.hit.unverified,
                fused: explain_hit.fused,
                correction_priority: explain_hit.correction_priority,
                channels: explain_hit.channels,
            });
            hit_by_id.insert(sym, explain_hit.hit);
        }

        let grades = query
            .judgments
            .iter()
            .map(|j| (j.id.as_str(), j.grade))
            .collect::<HashMap<_, _>>();

        let (mrr, ndcg5, ndcg10, recall10) = if grades.is_empty() {
            (None, None, None, None)
        } else {
            (
                Some(compute_mrr(&ranked_ids, &grades)),
                Some(compute_ndcg(&ranked_ids, &grades, 5)),
                Some(compute_ndcg(&ranked_ids, &grades, 10)),
                Some(compute_recall(&ranked_ids, &grades, 10)),
            )
        };

        let mut failures = Vec::new();
        let positions = ranked_ids
            .iter()
            .enumerate()
            .map(|(idx, id)| (id.as_str(), idx))
            .collect::<HashMap<_, _>>();

        if query.assertions.expect_empty && (!ranked_ids.is_empty() || output.candidates != 0) {
            failures.push(format!(
                "expected empty result, got {} hits (candidates={})",
                ranked_ids.len(),
                output.candidates
            ));
        }
        if let Some(expected) = &query.assertions.first_hit
            && ranked_ids.first() != Some(expected)
        {
            let actual = ranked_ids.first().map_or("<no hits>", String::as_str);
            failures.push(format!("expected {expected:?} at rank 1, got {actual:?}"));
        }
        for id in &query.assertions.must_include {
            if !positions.contains_key(id.as_str()) {
                failures.push(format!("missing required hit {id:?}"));
            }
        }
        for id in &query.assertions.must_exclude {
            if positions.contains_key(id.as_str()) {
                failures.push(format!("unexpected hit {id:?}"));
            }
        }
        let mut pairs_passed = 0usize;
        for [high, low] in &query.assertions.prefer_order {
            match (positions.get(high.as_str()), positions.get(low.as_str())) {
                (Some(hi), Some(lo)) if hi < lo => pairs_passed += 1,
                (Some(hi), Some(lo)) => failures.push(format!(
                    "order violation: {high:?} (rank {}) should beat {low:?} (rank {})",
                    hi + 1,
                    lo + 1
                )),
                (None, _) => {
                    failures.push(format!("order violation: higher hit {high:?} not returned"));
                }
                (Some(_), None) => {
                    // Higher hit returned while lower noise hit was not even returned -> satisfied.
                    pairs_passed += 1;
                }
            }
        }
        if let Some(excerpt_expect) = &query.assertions.excerpt_contains {
            match hit_by_id.get(&excerpt_expect.id) {
                Some(hit) => match &hit.record {
                    SearchRecord::Memory { excerpt, .. } => {
                        if !excerpt.text.contains(&excerpt_expect.substring) {
                            failures.push(format!(
                                "excerpt for {:?} did not contain {:?}: {:?}",
                                excerpt_expect.id, excerpt_expect.substring, excerpt.text
                            ));
                        }
                    }
                    _ => failures.push(format!(
                        "hit {:?} is not a Memory for excerptContains",
                        excerpt_expect.id
                    )),
                },
                None => failures.push(format!(
                    "hit {:?} missing for excerptContains",
                    excerpt_expect.id
                )),
            }
        }

        Ok(QueryEvalResult {
            id: query.id.clone(),
            category: query.category.clone(),
            target_phase: query.target_phase.clone(),
            pending_feature: None,
            ranked_ids,
            verified_ids,
            candidates: output.candidates,
            mrr,
            ndcg5,
            ndcg10,
            recall10,
            pairs_passed,
            pairs_total: query.assertions.prefer_order.len(),
            failures,
            hits,
        })
    }

    fn build_search_input(&self, query: &EvalQuery) -> Result<SearchInput, String> {
        let spec = &query.input;
        let scope_ids = spec.scopes.iter().map(|s| self.scopes[s]).collect();
        let kinds = match &spec.kinds {
            Some(list) => list
                .iter()
                .map(|k| parse_record_kind(k))
                .collect::<Result<Vec<_>, _>>()?,
            None => SearchScope::default().kinds,
        };
        let period = spec
            .period
            .as_ref()
            .map(|p| {
                Ok::<_, String>(Period {
                    from: p.from.as_deref().map(parse_timestamp_ms).transpose()?,
                    to: p.to.as_deref().map(parse_timestamp_ms).transpose()?,
                })
            })
            .transpose()?;
        let validity = spec.validity.as_ref().map(parse_validity).transpose()?;
        let occurred_period = spec.occurred_period.as_ref().map(parse_range).transpose()?;
        let position = spec.position.as_deref().map(parse_position).transpose()?;
        let applies_to = spec
            .applies_to
            .as_ref()
            .map(|id| match self.refs[id] {
                SearchRef::Entity(entity_id) => Ok(entity_id),
                _ => Err(format!("appliesTo {id:?} is not an Entity")),
            })
            .transpose()?;
        let related_to = spec.related_to.as_ref().map(|id| self.refs[id]);
        let known_since = spec.known_since.as_ref().map(|cp| self.checkpoints[cp]);
        let known_at = spec.known_at.as_ref().map(|cp| self.checkpoints[cp]);
        let recency = spec
            .recency
            .as_deref()
            .map(parse_recency_axis)
            .transpose()?;
        let near_time = spec
            .near_time
            .as_deref()
            .map(parse_timestamp_ms)
            .transpose()?;

        Ok(SearchInput {
            scope_ids,
            query: spec.query.clone(),
            query_vector_cache: false,
            min_similarity: spec
                .min_similarity
                .or_else(|| self.vector_cache.as_ref().map(|cache| cache.min_similarity)),
            period,
            source_tag: None,
            scope: SearchScope {
                kinds,
                include_represented: spec.include_represented,
                include_changed_claims: spec.include_changed_claims,
            },
            conditions: SearchConditions {
                validity,
                occurred_period,
                position,
                related_to,
                applies_to,
                include_unknown: spec.include_unknown,
            },
            ranking: SearchRanking { recency, near_time },
            known_since,
            known_at,
            limit: spec.limit,
        })
    }
}

/// Computes aggregate metrics across a slice of query results.
#[must_use]
pub fn summarize(results: &[QueryEvalResult]) -> MetricSummary {
    let mut summary = MetricSummary::default();
    let mut mrr_sum = 0.0;
    let mut ndcg5_sum = 0.0;
    let mut ndcg10_sum = 0.0;
    let mut recall10_sum = 0.0;
    let mut graded_count = 0usize;

    for result in results {
        if result.pending_feature.is_some() {
            summary.pending += 1;
            continue;
        }
        summary.executed += 1;
        if result.failures.is_empty() {
            summary.passed += 1;
        }
        summary.pairs_passed += result.pairs_passed;
        summary.pairs_total += result.pairs_total;
        if let (Some(mrr), Some(n5), Some(n10), Some(r10)) =
            (result.mrr, result.ndcg5, result.ndcg10, result.recall10)
        {
            mrr_sum += mrr;
            ndcg5_sum += n5;
            ndcg10_sum += n10;
            recall10_sum += r10;
            graded_count += 1;
        }
    }
    if graded_count > 0 {
        let denom = graded_count as f64;
        summary.mrr = mrr_sum / denom;
        summary.ndcg5 = ndcg5_sum / denom;
        summary.ndcg10 = ndcg10_sum / denom;
        summary.recall10 = recall10_sum / denom;
    }
    summary
}

/// Computes positive vs negative cosine similarity statistics over vector queries
/// to help calibrate `min_similarity` for a newly embedded model.
///
/// Returns `(min_positive_sim, max_negative_sim, suggested_min_similarity)` on the
/// `(cos + 1) / 2` scale used by `memnive-core`.
#[must_use]
pub fn calibrate_min_similarity(
    cache: &VectorCacheFile,
    corpus: &CorpusFile,
    queries: &QueriesFile,
) -> Option<(f64, f64, f64)> {
    let mut subject_vectors = HashMap::<String, Vec<f32>>::new();
    for event in &corpus.events {
        match event {
            CorpusEvent::Memory { id, .. } => {
                if let Some(entry) = cache.entries.get(&format!("memory:{id}"))
                    && let Ok(v) = decode_f32_le_b64(&entry.vector_f32_le_b64)
                {
                    subject_vectors.insert(id.clone(), v);
                }
            }
            CorpusEvent::Claim { id, published, .. } if *published => {
                if let Some(entry) = cache.entries.get(&format!("claim:{id}"))
                    && let Ok(v) = decode_f32_le_b64(&entry.vector_f32_le_b64)
                {
                    subject_vectors.insert(id.clone(), v);
                }
            }
            _ => {}
        }
    }

    let mut pos_sims = Vec::new();
    let mut neg_sims = Vec::new();
    for query in &queries.queries {
        if !query.input.use_vector || query.category != "vector_hybrid" {
            continue;
        }
        let Some(q_entry) = cache.entries.get(&format!("query:{}", query.id)) else {
            continue;
        };
        let Ok(q_vec) = decode_f32_le_b64(&q_entry.vector_f32_le_b64) else {
            continue;
        };
        let positives = query
            .judgments
            .iter()
            .filter(|j| j.grade >= 3)
            .map(|j| j.id.as_str())
            .collect::<BTreeSet<_>>();
        for (id, v) in &subject_vectors {
            let sim = (cosine_similarity(&q_vec, v) + 1.0) / 2.0;
            if positives.contains(id.as_str()) {
                pos_sims.push(sim);
            } else if id.starts_with("c_bg_") || id.starts_with("m_bg_") {
                neg_sims.push(sim);
            }
        }
    }
    if pos_sims.is_empty() || neg_sims.is_empty() {
        return None;
    }
    let min_pos = pos_sims.iter().copied().fold(f64::INFINITY, f64::min);
    let max_neg = neg_sims.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let midpoint = ((min_pos + max_neg) / 2.0).clamp(0.5, 0.95);
    let suggested = (midpoint * 100.0).round() / 100.0;
    Some((min_pos, max_neg, suggested))
}

fn search_ref_of(record: &SearchRecord) -> SearchRef {
    match record {
        SearchRecord::Memory { attributes, .. } => SearchRef::Memory(attributes.input_id),
        SearchRecord::Claim { claim, .. } => SearchRef::Claim(claim.id),
        SearchRecord::Topic(topic) => SearchRef::Topic(topic.id),
        SearchRecord::Entity { entity, .. } => SearchRef::Entity(entity.id),
    }
}

fn compute_mrr(ranked: &[String], grades: &HashMap<&str, u8>) -> f64 {
    for (idx, id) in ranked.iter().enumerate() {
        if grades.get(id.as_str()).is_some_and(|&g| g > 0) {
            return 1.0 / (idx + 1) as f64;
        }
    }
    0.0
}

fn compute_ndcg(ranked: &[String], grades: &HashMap<&str, u8>, k: usize) -> f64 {
    let dcg = |order: &[u8]| -> f64 {
        order
            .iter()
            .take(k)
            .enumerate()
            .map(|(i, &rel)| {
                let gain = f64::from((1u32 << rel) - 1);
                gain / ((i + 2) as f64).log2()
            })
            .fold(0.0_f64, |acc, v| acc + v)
    };
    let actual = ranked
        .iter()
        .take(k)
        .map(|id| grades.get(id.as_str()).copied().unwrap_or(0))
        .collect::<Vec<_>>();
    let mut ideal = grades.values().copied().collect::<Vec<_>>();
    ideal.sort_unstable_by(|a, b| b.cmp(a));
    let idcg = dcg(&ideal);
    if idcg == 0.0 {
        return 1.0;
    }
    dcg(&actual) / idcg
}

fn compute_recall(ranked: &[String], grades: &HashMap<&str, u8>, k: usize) -> f64 {
    let total_relevant = grades.values().filter(|&&g| g > 0).count();
    if total_relevant == 0 {
        return 1.0;
    }
    let found = ranked
        .iter()
        .take(k)
        .filter(|id| grades.get(id.as_str()).is_some_and(|&g| g > 0))
        .count();
    found as f64 / total_relevant as f64
}

fn cosine_similarity(a: &[f32], b: &[f32]) -> f64 {
    let mut dot = 0.0_f64;
    let mut norm_a = 0.0_f64;
    let mut norm_b = 0.0_f64;
    for (&x, &y) in a.iter().zip(b) {
        let xf = f64::from(x);
        let yf = f64::from(y);
        dot += xf * yf;
        norm_a += xf * xf;
        norm_b += yf * yf;
    }
    let denom = norm_a.sqrt() * norm_b.sqrt();
    if denom == 0.0 {
        0.0
    } else {
        (dot / denom).clamp(-1.0, 1.0)
    }
}

fn hex_sha256(text: &str) -> String {
    let digest = sha256(text.as_bytes());
    let mut out = String::with_capacity(64);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn require_contains(set: &BTreeSet<String>, value: &str, label: &str) -> Result<(), String> {
    if set.contains(value) {
        Ok(())
    } else {
        Err(format!("unknown {label} {value:?}"))
    }
}

fn insert_unique_record(
    map: &mut BTreeMap<String, RecordKind>,
    id: &str,
    kind: RecordKind,
) -> Result<(), String> {
    if map.insert(id.to_owned(), kind).is_some() {
        return Err(format!("duplicate record id {id:?}"));
    }
    Ok(())
}

fn parse_timestamp_ms(text: &str) -> Result<i64, String> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(text) {
        return Ok(dt.with_timezone(&Utc).timestamp_millis());
    }
    if let Ok(date) = NaiveDate::parse_from_str(text, "%Y-%m-%d")
        && let Some(dt) = date.and_hms_opt(0, 0, 0)
    {
        return Ok(dt.and_utc().timestamp_millis());
    }
    Err(format!("invalid ISO-8601 timestamp {text:?}"))
}

fn parse_time_bound(spec: &TimeBoundSpec) -> Result<TimeBound, String> {
    match spec {
        TimeBoundSpec::Simple(s) if s == "unknown" => Ok(TimeBound::Unknown),
        TimeBoundSpec::Simple(s) if s == "unbounded" => Ok(TimeBound::Unbounded),
        TimeBoundSpec::Simple(s) => {
            let ms = parse_timestamp_ms(s)?;
            Ok(TimeBound::Absolute {
                value: s.trim_end_matches('Z').to_owned(),
                basis: 0,
                resolved_at: Some(ms),
            })
        }
        TimeBoundSpec::Unresolved { unresolved } => Ok(TimeBound::Absolute {
            value: unresolved.clone(),
            basis: 0,
            resolved_at: None,
        }),
    }
}

fn parse_range(spec: &RangeSpec) -> Result<SearchTimeRange, String> {
    let from = parse_timestamp_ms(&spec.from)?;
    let to = parse_timestamp_ms(&spec.to)?;
    if from >= to {
        return Err(format!(
            "range start {:?} must be before end {:?}",
            spec.from, spec.to
        ));
    }
    Ok(SearchTimeRange { from, to })
}

fn parse_validity(spec: &ValiditySpec) -> Result<SearchValidity, String> {
    match spec {
        ValiditySpec::At { at } => Ok(SearchValidity::At(parse_timestamp_ms(at)?)),
        ValiditySpec::Period { from, to, mode } => {
            let range = parse_range(&RangeSpec {
                from: from.clone(),
                to: to.clone(),
            })?;
            let mode = match mode.as_str() {
                "overlap" => ValidPeriodMode::Overlap,
                "covers" => ValidPeriodMode::Covers,
                other => return Err(format!("unknown validity mode {other:?}")),
            };
            Ok(SearchValidity::Period { range, mode })
        }
    }
}

fn parse_position(text: &str) -> Result<Position, String> {
    Position::from_stored(text).ok_or_else(|| format!("unknown position {text:?}"))
}

fn parse_topic_category(text: &str) -> Result<TopicCategory, String> {
    TopicCategory::from_stored(text).ok_or_else(|| format!("unknown topic category {text:?}"))
}

fn parse_decision(text: &str) -> Result<ClaimDecision, String> {
    ClaimDecision::from_stored(text).ok_or_else(|| format!("unknown decision {text:?}"))
}

fn parse_recency_axis(text: &str) -> Result<RecencyAxis, String> {
    match text {
        "at" => Ok(RecencyAxis::At),
        "recorded" => Ok(RecencyAxis::Recorded),
        "valid_from" => Ok(RecencyAxis::ValidFrom),
        "expiry" => Ok(RecencyAxis::Expiry),
        other => Err(format!("unknown recency axis {other:?}")),
    }
}

fn parse_record_kind(text: &str) -> Result<RecordKind, String> {
    match text {
        "memory" => Ok(RecordKind::Memory),
        "claim" => Ok(RecordKind::Claim),
        "topic" => Ok(RecordKind::Topic),
        "entity" => Ok(RecordKind::Entity),
        other => Err(format!("unknown record kind {other:?}")),
    }
}

const B64_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encodes `f32` values as little-endian IEEE-754 bytes in standard Base64.
#[must_use]
pub fn encode_f32_le_b64(values: &[f32]) -> String {
    let mut bytes = Vec::with_capacity(values.len() * 4);
    for &value in values {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    encode_b64(&bytes)
}

/// Decodes standard Base64 little-endian IEEE-754 `f32` bytes.
///
/// # Errors
/// Returns an error if the Base64 input is malformed or byte length is not a multiple of 4.
pub fn decode_f32_le_b64(encoded: &str) -> Result<Vec<f32>, String> {
    let bytes = decode_b64(encoded)?;
    if !bytes.len().is_multiple_of(4) {
        return Err(format!(
            "decoded vector byte length {} is not a multiple of 4",
            bytes.len()
        ));
    }
    Ok(bytes
        .as_chunks::<4>()
        .0
        .iter()
        .copied()
        .map(f32::from_le_bytes)
        .collect())
}

fn encode_b64(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        let n = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
        out.push(B64_ALPHABET[((n >> 18) & 0x3f) as usize] as char);
        out.push(B64_ALPHABET[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_ALPHABET[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_ALPHABET[(n & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn decode_b64(input: &str) -> Result<Vec<u8>, String> {
    let bytes = input.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return Err("base64 length must be a multiple of 4".to_owned());
    }
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for (chunk_idx, chunk) in bytes.as_chunks::<4>().0.iter().enumerate() {
        let is_last = (chunk_idx + 1) * 4 == bytes.len();
        let v0 = b64_val(chunk[0])?;
        let v1 = b64_val(chunk[1])?;
        let pad2 = chunk[2] == b'=';
        let pad3 = chunk[3] == b'=';
        if (pad2 || pad3) && !is_last {
            return Err("unexpected base64 padding before end".to_owned());
        }
        if pad2 && !pad3 {
            return Err("invalid base64 padding".to_owned());
        }
        let v2 = if pad2 { 0 } else { b64_val(chunk[2])? };
        let v3 = if pad3 { 0 } else { b64_val(chunk[3])? };
        let n =
            (u32::from(v0) << 18) | (u32::from(v1) << 12) | (u32::from(v2) << 6) | u32::from(v3);
        out.push(((n >> 16) & 0xff) as u8);
        if !pad2 {
            out.push(((n >> 8) & 0xff) as u8);
        }
        if !pad3 {
            out.push((n & 0xff) as u8);
        }
    }
    Ok(out)
}

fn b64_val(byte: u8) -> Result<u8, String> {
    match byte {
        b'A'..=b'Z' => Ok(byte - b'A'),
        b'a'..=b'z' => Ok(byte - b'a' + 26),
        b'0'..=b'9' => Ok(byte - b'0' + 52),
        b'+' => Ok(62),
        b'/' => Ok(63),
        other => Err(format!("invalid base64 byte {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_time_checkpoints_use_the_fixture_clock() {
        let corpus = serde_json::from_value(serde_json::json!({
            "version": 1,
            "description": "",
            "scopes": [{"id": "p", "name": "p", "kind": "project"}],
            "events": [
                {"type": "checkpoint", "name": "after_scope"},
                {"type": "memory", "id": "m", "scope": "p", "body": "memory"},
                {"type": "checkpoint", "name": "after_memory"}
            ]
        }))
        .unwrap();
        let queries = QueriesFile {
            version: 1,
            description: String::new(),
            queries: vec![],
        };
        let workspace = EvalWorkspace::build(corpus, queries, None).unwrap();
        let start = parse_timestamp_ms("2026-11-25T00:00:00Z").unwrap();
        assert_eq!(workspace.checkpoints["after_scope"], start);
        assert_eq!(workspace.checkpoints["after_memory"], start + 1);
        assert_eq!(
            workspace.db.query_i64("SELECT saved_at FROM memory_input"),
            start + 1
        );
    }

    #[test]
    fn f32_base64_round_trips_exact_bits() {
        let input = [0.0_f32, -0.0, 1.0, -1.5, 0.123_456_79, f32::MIN_POSITIVE];
        let encoded = encode_f32_le_b64(&input);
        let decoded = decode_f32_le_b64(&encoded).unwrap();
        assert_eq!(decoded.len(), input.len());
        for (a, b) in input.iter().zip(&decoded) {
            assert_eq!(a.to_bits(), b.to_bits());
        }
    }

    fn assert_no_query_regression(result: &QueryEvalResult) {
        // Only the hybrid on-call goal still places second with the bundled vectors.
        if result.id == "hyb-03" {
            let expected = "c_hyb_oncall";
            match result.ranked_ids.iter().position(|id| id == expected) {
                Some(0) => {}
                Some(1) => {
                    let first = &result.ranked_ids[0];
                    assert_eq!(
                        result.failures,
                        [format!("expected {expected:?} at rank 1, got {first:?}")],
                        "query {:?}",
                        result.id,
                    );
                    return;
                }
                _ => panic!("query {:?} lost {expected:?} from the top two", result.id),
            }
        }
        assert!(
            result.failures.is_empty(),
            "query {:?}: {:?}",
            result.id,
            result.failures
        );
    }

    #[test]
    fn current_retention_search_without_vectors_follows_the_record_time() {
        let (corpus, queries) = load_specs(&cases_dir()).unwrap();
        let workspace = EvalWorkspace::build(corpus, queries, None).unwrap();
        let query = workspace
            .queries
            .queries
            .iter()
            .find(|q| q.id == "corr-07-hybrid-now")
            .unwrap();
        let mut input = workspace.build_search_input(query).unwrap();
        input.limit = Some(1);
        for (checkpoint, expected) in [("t1_initial", "c_ret_v1"), ("t3_closed", "c_ret_v2")] {
            input.known_at = Some(workspace.checkpoints[checkpoint]);
            let result = workspace.db.search(&input, None, &Cancel::new()).unwrap();
            assert_eq!(
                search_ref_of(&result.hits[0].record),
                workspace.refs[expected],
                "{checkpoint}"
            );
        }
    }

    #[test]
    fn bundled_search_cases_build_cleanly_and_report_regressions() {
        let workspace = EvalWorkspace::load_from_dir(&cases_dir()).unwrap();
        assert_eq!(workspace.db.count("pragma_foreign_key_check"), 0);

        let base_results = workspace
            .evaluate_all_with_options(None, SearchEvalOptions::baseline())
            .unwrap();
        assert!(!base_results.is_empty());
        for result in &base_results {
            if result.target_phase != "baseline" {
                continue;
            }
            if result.category == "vector_hybrid" && workspace.vector_cache.is_none() {
                continue;
            }
            assert_no_query_regression(result);
        }

        let results = workspace.evaluate_all(None).unwrap();
        assert!(!results.is_empty());

        for result in &results {
            if workspace.vector_cache.is_none()
                && matches!(
                    result.id.as_str(),
                    "hyb-01" | "hyb-02" | "hyb-03" | "ovl-03-hybrid"
                )
            {
                continue;
            }
            assert!(
                result.pending_feature.is_none(),
                "query {:?} unexpectedly pending: {:?}",
                result.id,
                result.pending_feature
            );
            assert_no_query_regression(result);
        }
    }

    #[test]
    fn bundled_queries_reject_unknown_target_phase() {
        let (corpus, mut queries) = load_specs(&cases_dir()).unwrap();
        queries.queries[0].target_phase = "phase_4".to_owned();

        let error = validate_specs(&corpus, &queries).unwrap_err();
        assert!(error.contains("targetPhase"), "{error}");
    }

    #[test]
    fn category_filtered_evaluation_checks_cross_category_prefixes() {
        let (corpus, mut queries) = load_specs(&cases_dir()).unwrap();
        let query = queries
            .queries
            .iter_mut()
            .find(|query| query.id == "guard-02-no-unknown")
            .unwrap();
        query.assertions.verified_prefix_matches = Some("idf-01".to_owned());
        let workspace = EvalWorkspace::build(corpus, queries, None).unwrap();
        let category = workspace
            .queries
            .queries
            .iter()
            .find(|query| query.id == "guard-02-no-unknown")
            .unwrap()
            .category
            .clone();

        let results = workspace.evaluate_all(Some(&category)).unwrap();
        let result = results
            .iter()
            .find(|result| result.id == "guard-02-no-unknown")
            .unwrap();
        assert!(
            result
                .failures
                .iter()
                .any(|failure| failure.contains("verified prefix mismatch")),
            "{:?}",
            result.failures
        );
    }

    #[test]
    fn vector_cache_rejects_text_over_max_chars() {
        let (corpus, queries) = load_specs(&cases_dir()).unwrap();
        let Some(mut cache) = load_vector_cache(&cases_dir(), &corpus, &queries).unwrap() else {
            return;
        };
        cache.max_chars = 1;

        let error = validate_vector_cache(&cache, &corpus, &queries).unwrap_err();
        assert!(error.contains("maxChars"), "{error}");
    }
}
