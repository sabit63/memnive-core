//! The record of LLM calls. The text of a call is never recorded.

use std::collections::BTreeMap;

use crate::cancel::Cancel;
use crate::db::{Core, require_scope};
use crate::error::{Invalid, InvalidReason, Result};
use crate::ids::{CallId, ScopeId, TargetKey};
use crate::text::validate_text;
use crate::types::{Period, Stage};
use rusqlite::{params, types::Type};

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

impl LlmCallResult {
    const fn as_str(&self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed { .. } => "failed",
        }
    }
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

impl Core {
    /// Records one LLM call. For a known Scope, a resend with the same call
    /// ID records nothing and succeeds.
    ///
    /// # Errors
    /// - [`crate::Error::UnknownScope`] for an unknown Scope.
    /// - [`crate::Error::Invalid`] for a field out of range.
    pub fn record_llm_usage(&self, record: &LlmUsageRecord, cancel: &Cancel) -> Result<()> {
        self.write(cancel, |writer| {
            require_scope(writer, record.scope_id)?;
            let recorded: bool = writer
                .prepare_cached("SELECT EXISTS (SELECT 1 FROM llm_usage WHERE call_id = ?)")?
                .query_row([record.call_id], |row| row.get(0))?;
            if recorded {
                return Ok(());
            }

            validate_text("provider_id", &record.provider_id, 256)?;
            validate_text("model_id", &record.model_id, 256)?;
            let reason = match &record.result {
                LlmCallResult::Completed => None,
                LlmCallResult::Failed { reason } => {
                    validate_text("reason", reason, 64)?;
                    Some(reason)
                }
            };
            if record.started_at < 0 {
                return Err(Invalid::new("started_at", InvalidReason::OutOfRange).into());
            }
            let duration = sqlite_integer("duration_ms", record.duration_ms)?;
            let input_tokens = sqlite_tokens("input_tokens", record.input_tokens)?;
            let output_tokens = sqlite_tokens("output_tokens", record.output_tokens)?;
            let cached_tokens = sqlite_tokens("cached_input_tokens", record.cached_input_tokens)?;
            let reasoning_tokens =
                sqlite_tokens("reasoning_output_tokens", record.reasoning_output_tokens)?;

            writer
                .prepare_cached(
                    "INSERT INTO llm_usage(call_id, scope_id, stage, target_key, provider_id, \
                     model_id, started_at, duration_ms, result, failure_reason, input_tokens, \
                     output_tokens, cached_input_tokens, reasoning_output_tokens) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                )?
                .execute(params![
                    record.call_id,
                    record.scope_id,
                    record.stage.as_str(),
                    record.target_key,
                    record.provider_id,
                    record.model_id,
                    record.started_at,
                    duration,
                    record.result.as_str(),
                    reason,
                    input_tokens,
                    output_tokens,
                    cached_tokens,
                    reasoning_tokens,
                ])?;
            Ok(())
        })
    }

    /// Adds up the LLM calls of a Scope that started inside a period, by
    /// stage, model and result.
    ///
    /// # Errors
    /// Returns [`crate::Error::UnknownScope`] for an unknown Scope or
    /// [`crate::Error::Invalid`] if the period starts at or after its end or
    /// a total exceeds the range of `u64`.
    pub fn llm_usage(
        &self,
        scope_id: ScopeId,
        period: Period,
        cancel: &Cancel,
    ) -> Result<Vec<LlmUsageSummary>> {
        if period
            .from
            .zip(period.to)
            .is_some_and(|(from, to)| from >= to)
        {
            return Err(Invalid::new("period", InvalidReason::OutOfRange).into());
        }
        self.read(cancel, |reader| {
            require_scope(reader, scope_id)?;
            let mut statement = reader.prepare_cached(
                "SELECT stage, model_id, result = ?, duration_ms, input_tokens, output_tokens, \
                 cached_input_tokens, reasoning_output_tokens FROM llm_usage \
                 WHERE scope_id = ? AND started_at BETWEEN ? AND ?",
            )?;
            // SQLite can use both ends of the time index. At i64::MIN the
            // saturated end is still outside the stored range (0 and above).
            let last = period.to.map_or(i64::MAX, |end| end.saturating_sub(1));
            let mut rows = statement.query(params![
                LlmCallResult::Completed.as_str(),
                scope_id,
                period.from.unwrap_or(0),
                last,
            ])?;
            let mut summaries = BTreeMap::new();
            while let Some(row) = rows.next()? {
                reader.check()?;
                let stored_stage: String = row.get(0)?;
                let stage = Stage::from_stored(&stored_stage).ok_or_else(|| {
                    rusqlite::Error::FromSqlConversionFailure(
                        0,
                        Type::Text,
                        format!("unknown LLM stage: {stored_stage}").into(),
                    )
                })?;
                let model_id: String = row.get(1)?;
                let completed: bool = row.get(2)?;
                let summary = summaries
                    .entry((stage, model_id, completed))
                    .or_insert_with_key(|(stage, model_id, completed)| LlmUsageSummary {
                        stage: *stage,
                        model_id: model_id.clone(),
                        completed: *completed,
                        calls: 0,
                        duration_ms: 0,
                        input_tokens: 0,
                        output_tokens: 0,
                        cached_input_tokens: 0,
                        reasoning_output_tokens: 0,
                    });
                summary.calls += 1;
                for (offset, (field, total)) in [
                    ("duration_ms", &mut summary.duration_ms),
                    ("input_tokens", &mut summary.input_tokens),
                    ("output_tokens", &mut summary.output_tokens),
                    ("cached_input_tokens", &mut summary.cached_input_tokens),
                    (
                        "reasoning_output_tokens",
                        &mut summary.reasoning_output_tokens,
                    ),
                ]
                .into_iter()
                .enumerate()
                {
                    let column = 3 + offset;
                    let value = row.get::<_, Option<i64>>(column)?.unwrap_or(0);
                    let value = u64::try_from(value)
                        .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(column, value))?;
                    *total = total
                        .checked_add(value)
                        .ok_or(Invalid::new(field, InvalidReason::OutOfRange))?;
                }
            }
            Ok(summaries.into_values().collect())
        })
    }
}

fn sqlite_integer(field: &'static str, value: u64) -> Result<i64> {
    i64::try_from(value).map_err(|_| Invalid::new(field, InvalidReason::OutOfRange).into())
}

fn sqlite_tokens(field: &'static str, value: Option<u64>) -> Result<Option<i64>> {
    value.map(|value| sqlite_integer(field, value)).transpose()
}

#[cfg(test)]
mod tests;
