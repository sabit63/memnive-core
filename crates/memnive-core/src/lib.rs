//! The Memnive core: the sole owner of the SQLite database.
//!
//! Stores conversation records and the knowledge built from them, and serves
//! lexical search (FTS5), vector search and retrieval over them. The Worker
//! and embedders never touch SQLite; they call the operations of this crate.
//!
//! Open a database with [`Core::open`] and restore a backup with [`Core::restore`].
//! Operations on an open [`Core`] take a [`Cancel`] flag.

mod cancel;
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

#[cfg(any(test, feature = "testing"))]
pub mod testing;

pub use cancel::Cancel;
pub use conversations::*;
pub use db::Core;
pub use delete::RebuiltConversations;
pub use error::{Error, Invalid, InvalidReason, Result, SqliteError};
pub use ids::{
    CallId, ClaimId, ConversationId, EntityId, GeneratorId, GroupId, InputId, InvalidId, RequestId,
    ScopeId, SubmissionId, TargetId, TargetKey, TopicId,
};
// Used by the fixture builders in `testing`.
#[cfg(any(test, feature = "testing"))]
pub use model::TimeAxis;
pub use model::{EvidenceSpan, MemoryAttributes, Position, TimeBound, TopicCategory};
pub use text::Excerpt;
pub use types::{
    DEFAULT_LIMIT, LIMIT_RANGE, Period, RecordKind, Stage, VectorSubject, VectorTarget,
};

pub use api::{
    ApiError, ApiErrorKind, ApiKey, BatchEnd, BatchGenerator, BatchItem, BatchItemEnd,
    BatchItemError, BatchReceipt, BatchRefusal, BatchReply, BatchResult, BatchResults, BatchState,
    Embedder, GenerationModel, Generator, HttpEmbedder, HttpEndpoint, HttpGenerator, Recovery,
    RecoveryQuery, Reply, SubmitError, TokenUsage,
};
pub use find::*;
pub use knowledge::*;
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
pub use memory::*;
pub use profile_history::*;
pub use profiles::*;
pub use related::*;
pub use scope::*;
pub use search::*;
pub use usage::*;
pub use vector::*;
