//! The Memnive core: the sole owner of the SQLite database.
//!
//! Stores conversation records and the knowledge built from them, and serves
//! lexical search (FTS5), vector search and retrieval over them. The Worker
//! and embedders never touch SQLite; they call the operations of this crate.
//!
//! Open a database with [`Core::open`]. Every operation is a method of
//! [`Core`] and takes a [`Cancel`] flag.

#![allow(
    dead_code,
    reason = "shared helpers wait for the operations that use them; remove once every stream has landed"
)]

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
mod delete;
mod find;
mod knowledge;
mod llm;
mod memory;
mod scope;
mod search;
mod usage;
mod vector;

#[cfg(any(test, feature = "testing"))]
pub mod testing;

pub use cancel::Cancel;
pub use db::Core;
pub use error::{Error, Invalid, InvalidReason, Result};
pub use ids::{
    CallId, ClaimId, ConversationId, EntityId, GroupId, InputId, InvalidId, PromptFingerprint,
    ScopeId, TargetId, TargetKey, TopicId,
};
pub use model::{
    ClaimDecision, EntityDecision, EvidenceSpan, MemoryAttributes, Position, TimeAxis, TimeBound,
    TopicCategory,
};
pub use text::{Excerpt, LexicalMatch};
pub use types::{
    DEFAULT_LIMIT, LIMIT_RANGE, Period, RecordKind, Stage, VectorSubject, VectorTarget,
};

#[allow(unused_imports, reason = "the module exports no types of its own yet")]
pub use delete::*;
pub use find::*;
pub use knowledge::*;
pub use llm::*;
pub use memory::*;
pub use scope::*;
pub use search::*;
pub use usage::*;
pub use vector::*;
