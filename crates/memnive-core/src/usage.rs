//! The record of LLM calls. The text of a call is never recorded.

use std::collections::{BTreeMap, HashSet};

use crate::cancel::Cancel;
use crate::db::{Core, Reader, require_scope};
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
    /// Whether the caller used batch delivery.
    pub batch: bool,
    /// The caller's ID for the call; a resend is recorded once.
    pub call_id: CallId,
    /// The stage of the work.
    pub stage: Stage,
    /// The Scope of the work.
    pub scope_id: ScopeId,
    /// The key from [`crate::LeasedLlmRequest::target_key`].
    pub target_key: TargetKey,
    /// The Provider (1 to 256 scalars).
    pub provider_id: String,
    /// The model (1 to 256 scalars).
    pub model_id: String,
    /// When the call started, in UTC Unix milliseconds.
    pub started_at: i64,
    /// How long the call took, in milliseconds. Saturates at `i64::MAX`.
    pub duration_ms: u64,
    /// How the call ended.
    pub result: LlmCallResult,
    /// Reported input tokens. Counts above `i64::MAX` are stored as `NULL`.
    pub input_tokens: Option<u64>,
    /// Reported output tokens. Counts above `i64::MAX` are stored as `NULL`.
    pub output_tokens: Option<u64>,
    /// Reported cached input tokens. Counts above `i64::MAX` are stored as `NULL`.
    pub cached_input_tokens: Option<u64>,
    /// Reported reasoning output tokens. Counts above `i64::MAX` are stored as `NULL`.
    pub reasoning_output_tokens: Option<u64>,
}

/// Totals for calls with the same delivery mode, stage, model and result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmUsageSummary {
    /// Whether these calls used batch delivery.
    pub batch: bool,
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

/// The most intervals one call of [`Core::llm_usage_by_interval`] reports.
pub const MAX_USAGE_INTERVALS: usize = 366;

/// The totals of one Scope's calls that started inside one interval.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmUsageInterval {
    /// The Scope of the calls.
    pub scope_id: ScopeId,
    /// The position of the interval: from `bounds[interval]` up to, not
    /// including, `bounds[interval + 1]`.
    pub interval: usize,
    /// Totals for one delivery mode, stage, model and result.
    pub summary: LlmUsageSummary,
}

impl Core {
    /// Records one LLM call. For a known Scope, a resend with the same call
    /// ID records nothing and succeeds.
    ///
    /// [`Self::run_llm_step`] records usage as part of processing one unit.
    ///
    /// # Errors
    /// - [`crate::Error::UnknownScope`] for an unknown Scope.
    /// - [`crate::Error::Invalid`] for a negative start time or invalid
    ///   Provider ID, model ID or failure reason.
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
            let duration = i64::try_from(record.duration_ms).unwrap_or(i64::MAX);

            writer
                .prepare_cached(
                    "INSERT INTO llm_usage(call_id, scope_id, stage, target_key, provider_id, \
                     model_id, started_at, duration_ms, result, failure_reason, input_tokens, \
                     output_tokens, cached_input_tokens, reasoning_output_tokens, batch) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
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
                    sqlite_tokens(record.input_tokens),
                    sqlite_tokens(record.output_tokens),
                    sqlite_tokens(record.cached_input_tokens),
                    sqlite_tokens(record.reasoning_output_tokens),
                    record.batch,
                ])?;
            Ok(())
        })
    }

    /// Adds up the LLM calls of a Scope that started inside a period, by
    /// delivery mode, stage, model and result. Totals saturate at `u64::MAX`.
    ///
    /// # Errors
    /// Returns [`crate::Error::UnknownScope`] for an unknown Scope or
    /// [`crate::Error::Invalid`] if the period starts at or after its end.
    pub fn llm_usage(
        &self,
        scope_id: ScopeId,
        period: Period,
        cancel: &Cancel,
    ) -> Result<Vec<LlmUsageSummary>> {
        period.require_ordered()?;
        self.read(cancel, |reader| {
            Ok(usage_summaries(reader, scope_id, period, &[])?
                .map(|(_, summary)| summary)
                .collect())
        })
    }

    /// Adds up the LLM calls of several Scopes in consecutive intervals, in
    /// one read. The caller gives the bounds in UTC Unix milliseconds, so the
    /// days of any time zone can be the intervals. Interval `i` runs from
    /// `bounds[i]` up to, not including, `bounds[i + 1]`.
    ///
    /// Scopes come back in the order first given, then intervals in
    /// ascending order, then summaries in the order of [`Self::llm_usage`].
    /// An interval with no calls has no entry.
    ///
    /// # Errors
    /// - [`crate::Error::Invalid`] if the bounds do not rise strictly, or
    ///   make fewer than one or more than [`MAX_USAGE_INTERVALS`] intervals.
    /// - [`crate::Error::UnknownScope`] for an unknown Scope.
    pub fn llm_usage_by_interval(
        &self,
        scope_ids: &[ScopeId],
        bounds: &[i64],
        cancel: &Cancel,
    ) -> Result<Vec<LlmUsageInterval>> {
        if !(2..=MAX_USAGE_INTERVALS + 1).contains(&bounds.len())
            || bounds.windows(2).any(|pair| pair[0] >= pair[1])
        {
            return Err(Invalid::new("bounds", InvalidReason::OutOfRange).into());
        }
        let last = bounds.len() - 1;
        let period = Period {
            from: Some(bounds[0]),
            to: Some(bounds[last]),
        };
        self.read(cancel, |reader| {
            let mut result = Vec::new();
            let mut seen = HashSet::new();
            for &scope_id in scope_ids {
                if seen.insert(scope_id) {
                    let groups = usage_summaries(reader, scope_id, period, &bounds[1..last])?;
                    result.extend(groups.map(|(interval, summary)| LlmUsageInterval {
                        scope_id,
                        interval,
                        summary,
                    }));
                }
            }
            Ok(result)
        })
    }
}

fn usage_summaries(
    reader: &Reader<'_>,
    scope_id: ScopeId,
    period: Period,
    interior_bounds: &[i64],
) -> Result<impl Iterator<Item = (usize, LlmUsageSummary)>> {
    require_scope(reader, scope_id)?;
    let mut statement = reader.prepare_cached(
        "SELECT stage, model_id, result = ?, duration_ms, input_tokens, output_tokens, \
         cached_input_tokens, reasoning_output_tokens, batch, started_at FROM llm_usage \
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
        let started_at: i64 = row.get(9)?;
        let interval = interior_bounds.partition_point(|&bound| bound <= started_at);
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
        let batch: bool = row.get(8)?;
        let summary = summaries
            .entry((interval, stage, model_id, completed, batch))
            .or_insert_with_key(|(_, stage, model_id, completed, batch)| LlmUsageSummary {
                batch: *batch,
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
        for (offset, total) in [
            &mut summary.duration_ms,
            &mut summary.input_tokens,
            &mut summary.output_tokens,
            &mut summary.cached_input_tokens,
            &mut summary.reasoning_output_tokens,
        ]
        .into_iter()
        .enumerate()
        {
            let column = 3 + offset;
            let value = row.get::<_, Option<i64>>(column)?.unwrap_or(0);
            let value = u64::try_from(value)
                .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(column, value))?;
            // Saturates, so extreme reported counts never break the report.
            *total = total.saturating_add(value);
        }
    }
    Ok(summaries
        .into_iter()
        .map(|((interval, ..), summary)| (interval, summary)))
}

fn sqlite_tokens(value: Option<u64>) -> Option<i64> {
    value.and_then(|value| i64::try_from(value).ok())
}

#[cfg(test)]
mod tests;
