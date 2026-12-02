use std::time::Instant;

use super::{CompleteLlmOutcome, LlmRejection, LlmWorkQuery};
use crate::api::{ApiError, ApiErrorKind, Generator};
use crate::cancel::Cancel;
use crate::db::Core;
use crate::error::{Error, Invalid, InvalidReason, Result};
use crate::ids::{ScopeId, TargetKey};
use crate::text::validate_text;
use crate::time::system_now_ms;
use crate::usage::{LlmCallResult, LlmUsageRecord};

/// How [`Core::run_llm_step`] gives up and waits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmPolicy {
    /// Consecutive invalid responses before the work is marked failed (1 or more).
    pub max_invalid: u32,
    /// Milliseconds to wait after the latest pending Memory save in a plan group's
    /// input range. Zero starts immediately. Negative values are invalid.
    pub plan_quiet_ms: i64,
}

impl Default for LlmPolicy {
    fn default() -> Self {
        Self {
            max_invalid: 3,
            plan_quiet_ms: 0,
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
        /// Earliest last pending save time plus the policy's quiet period, in UTC Unix milliseconds.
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
    /// Reasons for responses counted toward the invalid limit in this step, in call order.
    /// Each entry corresponds to [`CompleteLlmOutcome::Invalid`] or [`CompleteLlmOutcome::MarkedFailed`].
    /// For [`LlmMarkReason::InvalidResponse`], the last entry triggered the mark.
    /// The count carries over between steps, so earlier rejections of the same work
    /// are in earlier reports, except those of a step that returned an error.
    /// A declined final mark or a response that became stale before it could be
    /// counted contributes no entry.
    pub rejections: Vec<LlmRejection>,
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
    /// Rejected responses reached the policy's limit. See [`LlmStepReport::rejections`].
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
    /// This is the sequential path. Batch callers lease work with
    /// [`Core::lease_llm_requests`], register it with [`Core::begin_llm_batch`],
    /// and record usage and outcomes as provider results arrive.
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
        if policy.plan_quiet_ms < 0 {
            return Err(Invalid::new("plan_quiet_ms", InvalidReason::OutOfRange).into());
        }
        // Checked before any paid call, so the usage record cannot fail on them,
        // and recorded as checked even if the generator reports others later.
        let provider_id = generator.provider_id().to_owned();
        let model_id = generator.model_id().to_owned();
        validate_text("provider_id", &provider_id, 256)?;
        validate_text("model_id", &model_id, 256)?;

        let stage = query.stage();
        let cutoff = (policy.plan_quiet_ms > 0)
            .then(|| system_now_ms().saturating_sub(policy.plan_quiet_ms));
        let mut calls = 0;
        let mut rejections = Vec::new();
        let mut responded = false;
        let mut first = None;
        let mut previous = None;
        let (scope_id, target_key, outcome) = loop {
            let spec = super::LeaseLlmRequests {
                query,
                scope_ids,
                batch: false,
                input_limit_bytes: generator.input_limit_bytes(stage),
                generator_id: generator.generator_id(stage),
                limit: 1,
                ttl_ms: 1_800_000,
                plan_ready_before: cutoff,
                contents_kind: super::ContentsWorkKind::All,
            };
            let leased = match self.lease_llm_requests(&spec, cancel) {
                Err(Error::UnknownScope) if previous.is_some() => {
                    break previous.expect("retrying a selected request");
                }
                result => result?,
            };
            let Some(work) = leased.requests.into_iter().next() else {
                if let Some(previous) = previous {
                    break previous;
                }
                if let Some(at) = leased.next_ready_at {
                    return Ok(LlmStep::NotYet {
                        ready_at: at.saturating_add(policy.plan_quiet_ms),
                    });
                }
                return Ok(LlmStep::Idle {
                    waiting_for_vectors: leased.waiting_for_vectors,
                });
            };
            let finish = Cancel::new();
            let id = work.request_id;
            if first.is_some_and(|hash| hash != work.work_hash) {
                self.cancel_llm_request(id, &finish)?;
                break previous.expect("retrying a selected request");
            }
            first = Some(work.work_hash);
            previous = Some((work.scope_id, work.target_key, LlmStepOutcome::Stale));
            if !admit(work.scope_id) {
                self.cancel_llm_request(id, &finish)?;
                break (work.scope_id, work.target_key, LlmStepOutcome::NotAdmitted);
            }
            let Some(request) = work.request else {
                let outcome = if self.fail_llm_request(id, Some(1), &finish)?
                    == super::FailLlmOutcome::MarkedFailed
                {
                    LlmStepOutcome::Marked(LlmMarkReason::InputTooLarge)
                } else {
                    LlmStepOutcome::Stale
                };
                break (work.scope_id, work.target_key, outcome);
            };
            if cancel.is_cancelled() {
                self.cancel_llm_request(id, &finish)?;
                return Err(Error::Cancelled);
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
                    self.cancel_llm_request(id, &finish)?;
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
            let recorded = self.record_llm_usage(
                &LlmUsageRecord {
                    batch: false,
                    call_id: work.call_id,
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
            // Usage belongs to the returned call even if its settings do not match the lease.
            let reply = reply.and_then(|reply| {
                if reply.generator_id == spec.generator_id {
                    Ok(reply)
                } else {
                    Err(ApiError {
                        kind: ApiErrorKind::InvalidResponse,
                        usage: reply.usage,
                    })
                }
            });
            let outcome = match reply {
                Ok(reply) => {
                    let result = self.complete_step_reply(
                        id,
                        &reply.text,
                        policy.max_invalid,
                        || admit(work.scope_id),
                        &finish,
                    );
                    recorded?;
                    match result? {
                        Some(CompleteLlmOutcome::Saved) => LlmStepOutcome::Saved,
                        Some(CompleteLlmOutcome::Published) => LlmStepOutcome::Published,
                        Some(CompleteLlmOutcome::Stale | CompleteLlmOutcome::AlreadyProcessed) => {
                            LlmStepOutcome::Stale
                        }
                        Some(CompleteLlmOutcome::Invalid(reason)) => {
                            rejections.push(reason);
                            continue;
                        }
                        Some(CompleteLlmOutcome::MarkedFailed(reason)) => {
                            rejections.push(reason);
                            LlmStepOutcome::Marked(LlmMarkReason::InvalidResponse)
                        }
                        None => LlmStepOutcome::NotAdmitted,
                    }
                }
                Err(error) => {
                    self.fail_llm_request(id, None, &finish)?;
                    recorded?;
                    if scope_gone {
                        LlmStepOutcome::Stale
                    } else {
                        LlmStepOutcome::ApiFailed(error)
                    }
                }
            };
            break (work.scope_id, work.target_key, outcome);
        };
        Ok(LlmStep::Ran(LlmStepReport {
            scope_id,
            target_key,
            calls,
            responded,
            rejections,
            outcome,
        }))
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
