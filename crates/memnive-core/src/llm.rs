//! The LLM stages: what is left to do, the input for a call, and the saving
//! of a response.
//!
//! The caller calls the LLM. The core decides from its data what is not yet
//! processed, returns a structured input with a preparation ticket, and
//! validates and stores the response the ticket belongs to. There is no job
//! table: nothing is leased, counted or scheduled.

mod target;
mod ticket;

pub use ticket::Ticket;

use crate::cancel::Cancel;
use crate::db::Core;
use crate::error::Result;
use crate::ids::{PromptFingerprint, ScopeId, TargetKey};
use crate::types::{Stage, VectorTarget};

/// One unit of work that is not yet processed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmWork {
    /// The Scope of the work.
    pub scope_id: ScopeId,
    /// The unit of work; pass it to `prepare_llm_input` and
    /// `record_llm_usage` as it is.
    pub target_key: TargetKey,
    /// For `plan`: when the first unprocessed Memory was saved, in UTC Unix
    /// milliseconds. The caller decides how long to wait before it starts.
    pub first_pending_saved_at: Option<i64>,
}

/// What `prepare_llm_input` is asked to build.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmInputRequest {
    /// The stage of the work.
    pub stage: Stage,
    /// The Scope of the work.
    pub scope_id: ScopeId,
    /// The unit of work, as returned by `list_llm_work`.
    pub target_key: TargetKey,
    /// The fingerprint of the prompt the caller will use.
    pub prompt: PromptFingerprint,
    /// The most bytes the input may take.
    pub input_limit_bytes: u32,
    /// The target used to choose candidates, for the stages that choose any.
    pub vector_target: Option<VectorTarget>,
}

/// The structured input of one LLM call. The caller writes the prompt and
/// formats this for its Provider.
///
/// Streams E and F replace the JSON value with one typed input per stage.
#[derive(Clone, Debug, PartialEq)]
pub struct LlmInput(pub serde_json::Value);

/// What `prepare_llm_input` returns.
#[derive(Clone, Debug, PartialEq)]
pub struct PreparedLlmInput {
    /// The ticket to pass back with the response or a failure mark.
    pub ticket: Ticket,
    /// The input, or `None` when it does not fit the given limit.
    pub input: Option<LlmInput>,
}

/// What `save_llm_response` did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveLlmOutcome {
    /// Stored; more calls are needed before the unit is published.
    Saved,
    /// Stored and published.
    Published,
    /// The ticket no longer matches the data; prepare again.
    Stale,
    /// The response breaks the schema or refers to something not in the
    /// input; nothing was stored.
    Invalid,
}

#[expect(unused_variables, reason = "implemented by streams E and F")]
impl Core {
    /// Lists units of work a stage has not processed, without the ones that
    /// carry a failure mark.
    ///
    /// # Errors
    /// Returns [`crate::Error::UnknownScope`] for an unknown Scope.
    pub fn list_llm_work(
        &self,
        stage: Stage,
        scope_ids: &[ScopeId],
        prompt: PromptFingerprint,
        vector_target: Option<&VectorTarget>,
        limit: u32,
        cancel: &Cancel,
    ) -> Result<Vec<LlmWork>> {
        todo!()
    }

    /// Builds the input of one LLM call and its ticket. Only reads.
    ///
    /// # Errors
    /// Returns [`crate::Error::UnknownScope`] for an unknown Scope.
    pub fn prepare_llm_input(
        &self,
        request: &LlmInputRequest,
        cancel: &Cancel,
    ) -> Result<PreparedLlmInput> {
        todo!()
    }

    /// Validates a response against the input its ticket describes and
    /// stores it.
    ///
    /// # Errors
    /// Returns [`crate::Error::InvalidTicket`] for a malformed ticket.
    pub fn save_llm_response(
        &self,
        ticket: &Ticket,
        response: &str,
        cancel: &Cancel,
    ) -> Result<SaveLlmOutcome> {
        todo!()
    }

    /// Marks the unit of work a ticket describes as failed, so it leaves the
    /// list. Returns `false`, marking nothing, when the ticket no longer
    /// matches the data.
    ///
    /// # Errors
    /// - [`crate::Error::InvalidTicket`] for a malformed ticket.
    /// - [`crate::Error::Invalid`] for a reason code out of range.
    pub fn mark_llm_failed(&self, ticket: &Ticket, reason: &str, cancel: &Cancel) -> Result<bool> {
        todo!()
    }

    /// Removes every failure mark of a stage in a Scope. Returns how many it
    /// removed.
    ///
    /// # Errors
    /// Returns [`crate::Error::UnknownScope`] for an unknown Scope.
    pub fn clear_llm_failures(
        &self,
        stage: Stage,
        scope_id: ScopeId,
        cancel: &Cancel,
    ) -> Result<u64> {
        todo!()
    }
}
