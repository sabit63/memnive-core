use std::time::Instant;

use rusqlite::params;

use super::{LlmInputRequest, LlmWorkQuery, PreparedLlmInput, SaveLlmOutcome, Ticket};
use crate::api::{ApiError, ApiErrorKind, Generator};
use crate::cancel::Cancel;
use crate::db::Core;
use crate::error::{Error, Invalid, InvalidReason, Result};
use crate::ids::{CallId, ScopeId, TargetKey};
use crate::text::validate_text;
use crate::time::system_now_ms;
use crate::types::Stage;
use crate::usage::{LlmCallResult, LlmUsageRecord};

/// How [`Core::run_llm_step`] gives up and waits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmPolicy {
    /// Consecutive invalid responses before the work is marked failed (1 or more).
    pub max_invalid: u32,
    /// For `Plan`: how long after the first pending Memory was saved to wait (0 or more).
    pub plan_min_age_ms: i64,
}

impl Default for LlmPolicy {
    fn default() -> Self {
        Self {
            max_invalid: 3,
            plan_min_age_ms: 0,
        }
    }
}

/// What [`Core::run_llm_step`] found or did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LlmStep {
    /// No work, or only Scopes waiting for Vectors.
    Idle {
        /// Scopes whose work is waiting for Vectors.
        waiting_for_vectors: Vec<ScopeId>,
    },
    /// `Plan` work exists but its wait has not passed.
    NotYet {
        /// When it is ready, in UTC Unix milliseconds.
        ready_at: i64,
    },
    /// One unit was processed.
    Ran(LlmStepReport),
}

/// The result of processing one unit of LLM work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmStepReport {
    /// The Scope of the work.
    pub scope_id: ScopeId,
    /// The key of the work.
    pub target_key: TargetKey,
    /// Generation calls made. Can be zero if preparation stops the step.
    pub calls: u32,
    /// Whether the last call returned a response, so the Provider answered.
    /// `false` when no call was made or the last one failed, whatever the outcome.
    pub responded: bool,
    /// How processing ended.
    pub outcome: LlmStepOutcome,
}

/// How processing one unit of LLM work ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LlmStepOutcome {
    /// Stored; more calls are needed before the unit is published.
    Saved,
    /// Stored and published.
    Published,
    /// The work changed or vanished; the next step lists it again.
    Stale,
    /// The work was marked failed.
    Marked(LlmMarkReason),
    /// The caller's `admit` refused the next call; nothing more was sent or
    /// written. The work stays pending.
    NotAdmitted,
    /// The last call failed without adding a failure mark.
    ApiFailed(ApiError),
}

/// Why the work was marked failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LlmMarkReason {
    /// The input exceeded the generator's limit.
    InputTooLarge,
    /// The responses reached the policy's invalid limit.
    InvalidResponse,
}

impl Core {
    /// Processes one unit of LLM work with the given generator and policy.
    ///
    /// `admit` receives the Scope of the selected work and runs right before
    /// every generation call, retries included, and before an oversized input
    /// or the last invalid reply is marked failed for this generator. When it
    /// returns `false` nothing more is
    /// sent or marked and the step ends with [`LlmStepOutcome::NotAdmitted`].
    /// Callers check there whether they may still send this Scope's data with
    /// this generator.
    ///
    /// This is the standard path. The listing, preparation, saving, failure
    /// marking and usage methods are the lower layer for tests, benchmarks and batching.
    ///
    /// # Errors
    /// Returns [`Error::Invalid`] for an out-of-range policy and [`Error::Cancelled`]
    /// if cancelled before a call or by the generator. Database errors propagate.
    pub fn run_llm_step(
        &self,
        query: LlmWorkQuery,
        scope_ids: &[ScopeId],
        generator: &dyn Generator,
        admit: &dyn Fn(ScopeId) -> bool,
        policy: &LlmPolicy,
        cancel: &Cancel,
    ) -> Result<LlmStep> {
        if policy.max_invalid == 0 {
            return Err(Invalid::new("max_invalid", InvalidReason::OutOfRange).into());
        }
        if policy.plan_min_age_ms < 0 {
            return Err(Invalid::new("plan_min_age_ms", InvalidReason::OutOfRange).into());
        }
        // Checked before any paid call, so the usage record cannot fail on them,
        // and recorded as checked even if the generator reports others later.
        let provider_id = generator.provider_id().to_owned();
        let model_id = generator.model_id().to_owned();
        validate_text("provider_id", &provider_id, 256)?;
        validate_text("model_id", &model_id, 256)?;

        let listed = self.list_llm_work(query, scope_ids, 1, cancel)?;
        let Some(work) = listed.work.into_iter().next() else {
            return Ok(LlmStep::Idle {
                waiting_for_vectors: listed.waiting_for_vectors,
            });
        };
        // Zero disables waiting even when the monotonic save timestamp is ahead of wall time.
        if policy.plan_min_age_ms > 0
            && query == LlmWorkQuery::Plan
            && let Some(saved_at) = work.first_pending_saved_at
        {
            let ready_at = saved_at.saturating_add(policy.plan_min_age_ms);
            if ready_at > system_now_ms() {
                return Ok(LlmStep::NotYet { ready_at });
            }
        }

        let stage = query.stage();
        let mut calls = 0;
        let mut first_attempt: Option<(Ticket, String)> = None;
        let mut responded = false;
        let outcome = loop {
            let input = LlmInputRequest {
                query,
                scope_id: work.scope_id,
                target_key: work.target_key,
                input_limit_bytes: generator.input_limit_bytes(stage),
            };
            // A Scope deleted after the listing is work that vanished, not bad input.
            let prepared = match self.prepare_llm_input(&input, cancel) {
                Err(Error::UnknownScope) => None,
                prepared => prepared?,
            };
            let Some(PreparedLlmInput { ticket, request }) = prepared else {
                break LlmStepOutcome::Stale;
            };
            let Some(request) = request else {
                // The earlier attempt's input fit this generator, so a retry
                // that no longer fits is other work.
                if first_attempt.is_some() {
                    break LlmStepOutcome::Stale;
                }
                // The limit is this generator's; a refused generator must not
                // hide the work from the one the caller switches to.
                if !admit(work.scope_id) {
                    break LlmStepOutcome::NotAdmitted;
                }
                break self.mark_llm_step_failed(&ticket, LlmMarkReason::InputTooLarge, cancel)?;
            };
            // Invalid responses count against the input they answered. If another
            // caller changed the work between attempts, the count starts over.
            match &first_attempt {
                Some((first_ticket, first_input))
                    if !same_work(first_ticket, first_input, &ticket, &request.input) =>
                {
                    break LlmStepOutcome::Stale;
                }
                Some(_) => {}
                None => first_attempt = Some((ticket.clone(), request.input.clone())),
            }
            // Preparation does not check failure marks; another caller may have
            // marked this target after the listing. Claim pairs are excluded by
            // preparation itself.
            if stage != Stage::Claim
                && self.llm_target_failed(stage, work.scope_id, work.target_key, cancel)?
            {
                break LlmStepOutcome::Stale;
            }

            cancel.check()?;
            if !admit(work.scope_id) {
                break LlmStepOutcome::NotAdmitted;
            }
            let started_at = system_now_ms();
            let started = Instant::now();
            let reply = generator.generate(&request, cancel);
            let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            calls += 1;
            responded = reply.is_ok();
            let (usage, result) = match &reply {
                Ok(reply) => (reply.usage, LlmCallResult::Completed),
                Err(error) if error.kind == ApiErrorKind::Cancelled => {
                    return Err(Error::Cancelled);
                }
                Err(error) => (
                    error.usage,
                    LlmCallResult::Failed {
                        reason: failure_code(error.kind).into(),
                    },
                ),
            };

            // Keep the usage and result of a returned call even if cancellation was raised.
            // A failed usage record must not discard a paid-for response, so it is
            // reported after the save.
            let finish = Cancel::new();
            let recorded = self.record_llm_usage(
                &LlmUsageRecord {
                    call_id: CallId::random(),
                    stage,
                    scope_id: work.scope_id,
                    target_key: work.target_key,
                    provider_id: provider_id.clone(),
                    model_id: model_id.clone(),
                    started_at,
                    duration_ms,
                    result,
                    input_tokens: usage.input_tokens,
                    output_tokens: usage.output_tokens,
                    cached_input_tokens: usage.cached_input_tokens,
                    reasoning_output_tokens: usage.reasoning_output_tokens,
                },
                &finish,
            );
            // The usage of a Scope deleted during the call goes with the Scope,
            // and its work vanished: the caller lists again instead of waiting.
            let scope_gone = matches!(recorded, Err(Error::UnknownScope));
            let recorded = if scope_gone { Ok(()) } else { recorded };
            let reply = match reply {
                Ok(reply) => reply,
                Err(_) if scope_gone => break LlmStepOutcome::Stale,
                Err(error) => {
                    recorded?;
                    break LlmStepOutcome::ApiFailed(error);
                }
            };
            let saved = self.save_llm_response(&ticket, &reply.text, reply.generator_id, &finish);
            recorded?;
            let saved = match saved {
                Err(Error::UnknownScope) => SaveLlmOutcome::Stale,
                saved => saved?,
            };
            match saved {
                SaveLlmOutcome::Saved => break LlmStepOutcome::Saved,
                SaveLlmOutcome::Published => break LlmStepOutcome::Published,
                SaveLlmOutcome::Stale => break LlmStepOutcome::Stale,
                // Only invalid responses reach another iteration, so calls is also their count.
                SaveLlmOutcome::Invalid if calls < policy.max_invalid => {}
                SaveLlmOutcome::Invalid => {
                    // As with an oversized input: a refused generator must not hide the work.
                    if !admit(work.scope_id) {
                        break LlmStepOutcome::NotAdmitted;
                    }
                    break self.mark_llm_step_failed(
                        &ticket,
                        LlmMarkReason::InvalidResponse,
                        &finish,
                    )?;
                }
            }
        };
        Ok(LlmStep::Ran(LlmStepReport {
            scope_id: work.scope_id,
            target_key: work.target_key,
            calls,
            responded,
            outcome,
        }))
    }

    fn llm_target_failed(
        &self,
        stage: Stage,
        scope_id: ScopeId,
        target_key: TargetKey,
        cancel: &Cancel,
    ) -> Result<bool> {
        self.read(cancel, |reader| {
            Ok(reader
                .prepare_cached(
                    "SELECT EXISTS (SELECT 1 FROM llm_failure
                     WHERE stage = ? AND scope_id = ? AND target_key = ?)",
                )?
                .query_row(params![stage.as_str(), scope_id, target_key], |row| {
                    row.get(0)
                })?)
        })
    }

    fn mark_llm_step_failed(
        &self,
        ticket: &Ticket,
        reason: LlmMarkReason,
        cancel: &Cancel,
    ) -> Result<LlmStepOutcome> {
        Ok(match self.mark_llm_failed(ticket, cancel) {
            Ok(true) => LlmStepOutcome::Marked(reason),
            Ok(false) | Err(Error::UnknownScope) => LlmStepOutcome::Stale,
            Err(error) => return Err(error),
        })
    }
}

/// Whether a retry prepared the same work as the first attempt.
///
/// Tickets are compared, except between two first `plan` tickets of a group
/// (no draft yet): those also hash the database-wide largest Memory row, which
/// saves elsewhere move, so their input text is compared instead. Text is not
/// enough elsewhere: a Claim input does not render pair IDs, and later `plan`
/// chunks number their Memories from `m1` again.
pub(super) fn same_work(
    first: &Ticket,
    first_input: &str,
    next: &Ticket,
    next_input: &str,
) -> bool {
    let first_plan =
        |ticket: &Ticket| ticket.stage == Stage::Plan && ticket.max_input_row_id.is_some();
    if first_plan(first) && first_plan(next) {
        first_input == next_input
    } else {
        first == next
    }
}

const fn failure_code(kind: ApiErrorKind) -> &'static str {
    match kind {
        ApiErrorKind::Authentication => "AUTHENTICATION_FAILED",
        ApiErrorKind::Connection => "CONNECTION_FAILED",
        ApiErrorKind::Timeout => "TIMEOUT",
        ApiErrorKind::InvalidResponse => "INVALID_RESPONSE",
        ApiErrorKind::HttpStatus(404) => "MODEL_UNAVAILABLE",
        ApiErrorKind::HttpStatus(_) => "HTTP_ERROR",
        ApiErrorKind::InputLimitMismatch | ApiErrorKind::Cancelled => "UNKNOWN",
    }
}
