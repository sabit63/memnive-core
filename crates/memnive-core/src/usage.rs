//! The record of LLM calls. The text of a call is never recorded.

use crate::cancel::Cancel;
use crate::db::Core;
use crate::error::Result;
use crate::ids::{CallId, ScopeId, TargetKey};
use crate::types::{Period, Stage};

/// How an LLM call ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LlmCallResult {
    /// The call returned a response.
    Completed,
    /// The call failed, with a reason code (1 to 64 scalars).
    Failed {
        /// The reason code.
        reason: String,
    },
}

/// One LLM call, reported by the caller whether it succeeded or failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmUsageRecord {
    /// The caller's ID for the call; a resend is recorded once.
    pub call_id: CallId,
    /// The stage of the work.
    pub stage: Stage,
    /// The Scope of the work.
    pub scope_id: ScopeId,
    /// The unit of work, as returned by `list_llm_work`.
    pub target_key: TargetKey,
    /// The Provider (1 to 256 scalars).
    pub provider_id: String,
    /// The model (1 to 256 scalars).
    pub model_id: String,
    /// When the call started, in UTC Unix milliseconds.
    pub started_at: i64,
    /// How long the call took, in milliseconds.
    pub duration_ms: u64,
    /// How the call ended.
    pub result: LlmCallResult,
    /// Input tokens, if the Provider reported them.
    pub input_tokens: Option<u64>,
    /// Output tokens, if the Provider reported them.
    pub output_tokens: Option<u64>,
    /// Cached input tokens, if the Provider reported them.
    pub cached_input_tokens: Option<u64>,
    /// Reasoning output tokens, if the Provider reported them.
    pub reasoning_output_tokens: Option<u64>,
}

/// The calls of one stage, model and result, added up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmUsageSummary {
    /// The stage of the work.
    pub stage: Stage,
    /// The model.
    pub model_id: String,
    /// Whether these calls completed (`true`) or failed (`false`).
    pub completed: bool,
    /// The number of calls.
    pub calls: u64,
    /// The total time, in milliseconds.
    pub duration_ms: u64,
    /// The total input tokens of the calls that reported them.
    pub input_tokens: u64,
    /// The total output tokens of the calls that reported them.
    pub output_tokens: u64,
    /// The total cached input tokens of the calls that reported them.
    pub cached_input_tokens: u64,
    /// The total reasoning output tokens of the calls that reported them.
    pub reasoning_output_tokens: u64,
}

#[expect(unused_variables, reason = "implemented by stream A")]
impl Core {
    /// Records one LLM call. A resend with the same call ID records nothing
    /// and succeeds.
    ///
    /// # Errors
    /// - [`crate::Error::UnknownScope`] for an unknown Scope.
    /// - [`crate::Error::Invalid`] for a field out of range.
    pub fn record_llm_usage(&self, record: &LlmUsageRecord, cancel: &Cancel) -> Result<()> {
        todo!()
    }

    /// Adds up the LLM calls of a Scope that started inside a period, by
    /// stage, model and result.
    ///
    /// # Errors
    /// Returns [`crate::Error::UnknownScope`] for an unknown Scope.
    pub fn llm_usage(
        &self,
        scope_id: ScopeId,
        period: Period,
        cancel: &Cancel,
    ) -> Result<Vec<LlmUsageSummary>> {
        todo!()
    }
}
