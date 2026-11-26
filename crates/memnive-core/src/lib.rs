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
mod delete;
mod entity_profiles;
mod find;
mod knowledge;
mod llm;
mod memory;
mod related;
mod scope;
mod search;
mod usage;
mod vector;

#[cfg(any(test, feature = "testing"))]
pub mod testing;

pub use cancel::Cancel;
pub use db::Core;
pub use error::{Error, Invalid, InvalidReason, Result, SqliteError};
pub use ids::{
    CallId, ClaimId, ConversationId, EntityId, GeneratorId, GroupId, InputId, InvalidId, ScopeId,
    TargetId, TargetKey, TopicId,
};
// The fixture builders in `testing` take these; no operation does.
#[cfg(any(test, feature = "testing"))]
pub use model::{ClaimDecision, TimeAxis};
pub use model::{EvidenceSpan, MemoryAttributes, Position, TimeBound, TopicCategory};
pub use text::Excerpt;
pub use types::{
    DEFAULT_LIMIT, LIMIT_RANGE, Period, RecordKind, Stage, VectorSubject, VectorTarget,
};

pub use api::{
    ApiError, ApiErrorKind, ApiKey, Embedder, GenerationModel, Generator, HttpEmbedder,
    HttpEndpoint, HttpGenerator, Reply, TokenUsage,
};
pub use find::*;
pub use knowledge::*;
pub use llm::{
    AcceptedGenerators, LlmInputRequest, LlmMarkReason, LlmPolicy, LlmRequest, LlmStep,
    LlmStepOutcome, LlmStepReport, LlmWork, LlmWorkList, LlmWorkQuery, PreparedLlmInput,
    SaveLlmOutcome, Ticket,
};
pub use memory::*;
pub use related::*;
pub use scope::*;
pub use search::*;
pub use usage::*;
pub use vector::*;
