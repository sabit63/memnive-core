//! `memnive-core`: the sole owner of the SQLite database.
//!
//! Stores conversation records and the knowledge built from them, and serves
//! lexical search (FTS5), vector search and retrieval over them. The Worker
//! and embedders never touch SQLite; they call the operations of this crate.
//!
//! Open a database with [`Core::open`] and restore a backup with [`Core::restore`].
//! Most operations on an open [`Core`] take a [`Cancel`] flag.
//!
//! # Quick Start
//!
//! Save a Memory and find it by word, entirely offline.
//!
//! ```
//! use memnive_core::{Cancel, Core, EnvironmentId, EnvironmentInfo, FindInput, SaveInput};
//! use std::time::{SystemTime, UNIX_EPOCH};
//!
//! # fn main() -> memnive_core::Result<()> {
//! let cancel = Cancel::new();
//! let environment_id = EnvironmentId::from_bytes([1; 16]);
//! let stamp = SystemTime::now()
//!     .duration_since(UNIX_EPOCH)
//!     .map_or(0, |duration| duration.as_nanos());
//! let dir = std::env::temp_dir().join(format!(
//!     "memnive-core-quickstart-{}-{stamp}",
//!     std::process::id()
//! ));
//! std::fs::create_dir(&dir)?;
//! let core = Core::open(dir.join("core.db"))?;
//! core.register_environment(environment_id, &EnvironmentInfo {
//!     name: "Laptop".into(),
//!     os: "Linux".into(),
//!     os_version: "6.8".into(),
//! }, &cancel)?;
//! let scope_id = core.create_scope("Notes", &[], &[], &cancel)?;
//! core.save(&SaveInput {
//!     scope_id,
//!     environment_id,
//!     body: "Meet at the lighthouse.".into(),
//!     time_zone: Some("UTC".into()),
//!     speaker: None,
//!     occurred_at: None,
//!     source_tag: None,
//!     conversation_id: None,
//!     dedupe_key: None,
//! }, &cancel)?;
//!
//! let page = core.find(&FindInput {
//!     scope_ids: vec![scope_id],
//!     words: Some("lighthouse".into()),
//!     ..Default::default()
//! }, &cancel)?;
//! assert_eq!(page.hits.len(), 1);
//!
//! drop(core);
//! std::fs::remove_dir_all(dir)?;
//! # Ok(())
//! # }
//! ```

mod cancel;
mod cursor;
mod db;
mod error;
mod hash;
mod ids;
mod model;
mod schema;
mod text;
mod time;
mod types;

// One module per group of operations. Each owns its input and output types.
mod api;
mod conversations;
mod delete;
mod entity_profiles;
mod environment;
mod find;
mod knowledge;
mod llm;
mod memory;
mod profile_history;
mod profiles;
mod related;
mod scope;
mod search;
mod usage;
mod vector;
mod work_failures;

#[cfg(any(test, feature = "testing"))]
pub mod testing;

pub use cancel::Cancel;
pub use conversations::{
    ConversationContext, ConversationContextInput, ConversationMemory, RecentConversation,
    RecentConversationsInput, RecentConversationsOutput, ScopedConversation,
};
pub use db::Core;
pub use delete::RebuiltConversations;
pub use environment::{Environment, EnvironmentInfo, EnvironmentInfoRecord};
pub use error::{Error, Invalid, InvalidReason, Result, SqliteError};
pub use ids::{
    CallId, ClaimId, ConversationId, EntityAliasId, EntityId, EnvironmentId, GeneratorId, GroupId,
    InputId, InvalidId, RequestId, ScopeId, SubmissionId, TargetId, TargetKey, TopicId,
};
// Used by the fixture builders in `testing`.
#[cfg(any(test, feature = "testing"))]
pub use model::TimeAxis;
pub use model::{EvidenceSpan, MemoryAttributes, Position, TimeBound, TopicCategory};
pub use text::{Excerpt, first_piece};
pub use types::{
    DEFAULT_LIMIT, LIMIT_RANGE, Period, RecordKind, Stage, VectorSubject, VectorTarget,
};

pub use api::{
    ApiError, ApiErrorKind, ApiKey, BatchEnd, BatchGenerator, BatchItem, BatchItemEnd,
    BatchItemError, BatchReceipt, BatchRefusal, BatchReply, BatchResult, BatchResults, BatchState,
    Embedder, GenerationModel, Generator, HttpEmbedder, HttpEndpoint, HttpGenerator, Recovery,
    RecoveryQuery, Reply, SubmitError, TokenUsage,
};
pub use find::{FindHit, FindInput, FindOutput, FindRecord, FindTargets};
pub use knowledge::{
    ClaimView, EntityClaim, EntityView, Knowledge, KnowledgeRef, ProfileView, TopicClaim, TopicView,
};
pub use llm::{
    AcceptedGenerators, ActiveLlmRequest, BeginLlmBatch, CompleteLlmOutcome, ContentsWorkKind,
    ConversationExtraction, ConversationPage, ConversationPosition, ConversationSummary,
    FailLlmOutcome, FailedTargets, INPUT_FORMAT_REVISION, LeaseLlmRequests, LeasedLlmRequest,
    LeasedLlmRequests, LlmBatchItemView, LlmBatchState, LlmBatchView, LlmMarkReason, LlmPolicy,
    LlmRejection, LlmRequest, LlmRequestStatus, LlmStep, LlmStepOutcome, LlmStepReport,
    LlmWorkQuery, LlmWorkStatus,
};
#[cfg(test)]
pub(crate) use llm::{LlmInputRequest, PreparedLlmInput, SaveLlmOutcome};
pub use memory::{
    ExportPage, ExportPosition, ExportedMemory, MAX_DEDUPE_KEYS, Memory, SaveInput, SaveManyOutcome,
};
pub use profile_history::{
    ClaimHistory, EntityHistory, OtherEntity, ProfileHistory, ProfileHistoryInput,
    ProfileNameHistory, RecordPeriod, TopicHistory,
};
pub use profiles::{ProfileHit, ProfilesInput, ProfilesOutput};
pub use related::{RelatedInput, RelatedOutput};
pub use scope::{AliasKind, Scope, ScopeAlias, ScopePath, ScopePathsUpdate, ScopeUpdate};
#[cfg(any(test, feature = "testing"))]
pub use search::{
    ChannelContribution, ExplainChannel, RerankParams, SearchEvalOptions, SearchExplainHit,
    SearchExplainOutput,
};
pub use search::{
    DEFAULT_SIMILARITY, LexicalFilter, RecencyAxis, SearchConditions, SearchEntity, SearchHit,
    SearchInput, SearchOutput, SearchRanking, SearchRecord, SearchRef, SearchScope,
    SearchTimeRange, SearchTopic, SearchValidity, SemanticSearch, ValidPeriodMode,
};
pub use usage::{
    LlmCallResult, LlmUsageInterval, LlmUsageRecord, LlmUsageSummary, MAX_USAGE_INTERVALS,
};
#[cfg(test)]
pub(crate) use vector::{
    ChunkVector, SaveVectorsOptions, SaveVectorsOutcome, SubjectVectors, VectorRejection,
};
pub use vector::{
    CompletedVectorStep, PreparedVectorStep, VectorMark, VectorPolicy, VectorStep,
    VectorStepOutcome, VectorStepReport, VectorSubjectId,
};
pub use work_failures::WorkFailureSummary;
