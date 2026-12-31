use std::time::Instant;

use super::{
    CompleteLlmOutcome, FailLlmOutcome, LeasedLlmRequest, LlmRejection, LlmRequest, LlmWorkQuery,
};
use crate::api::{ApiError, ApiErrorKind, Generator, PROBE_TEXT, Reply};
use crate::cancel::Cancel;
use crate::db::Core;
use crate::error::{Error, Invalid, InvalidReason, Result};
use crate::ids::{CallId, GeneratorId, RequestId, ScopeId, TargetKey};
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
    /// Generation calls made, including the short provider check after an input rejection.
    /// Can be zero if preparation stops the step.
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
    /// The Provider failed without adding a failure mark. If the short check also
    /// failed, the error is from the original call.
    ApiFailed(ApiError),
}

/// Why the work was marked failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum LlmMarkReason {
    /// The input exceeded the generator's limit.
    InputTooLarge,
    /// The Provider accepted a short input but rejected this input.
    InputRejected(
        /// The HTTP status returned for the original input.
        u16,
    ),
    /// Rejected responses reached the policy's limit. See [`LlmStepReport::rejections`].
    InvalidResponse,
}

impl LlmMarkReason {
    /// Stable reason code stored in the failure mark and returned by [`Core::llm_failure_summary`].
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::InputTooLarge => "INPUT_TOO_LARGE",
            Self::InvalidResponse => "INVALID_RESPONSE",
            Self::InputRejected(_) => "INPUT_REJECTED",
        }
    }
}

impl Core {
    /// Processes one unit of LLM work with the given generator and policy.
    ///
    /// `admit` receives the Scope of the selected work and runs right before
    /// every generation call (including retries and the short provider check)
    /// and before marking a failure for this generator. When it returns `false`,
    /// nothing more is sent or marked and the step ends with [`LlmStepOutcome::NotAdmitted`].
    /// Callers check there whether they may still send this Scope's data with
    /// this generator.
    ///
    /// After HTTP 400, 413 or 422, the same stage, instructions and schema are
    /// sent once with the fixed input `memnive`. A reply from the leased
    /// generator confirms the input rejection. The check's text is discarded.
    /// Both calls count toward usage.
    ///
    /// This is the sequential path. Batch callers lease work with
    /// [`Core::lease_llm_requests`], register it with [`Core::begin_llm_batch`],
    /// and record usage and outcomes as provider results arrive.
    ///
    /// # Errors
    /// Returns [`Error::Invalid`] for an out-of-range policy and [`Error::Cancelled`]
    /// if cancelled before a call, by the generator, or before marking an oversized
    /// input as failed. Database errors propagate.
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
        let mut step = Step {
            core: self,
            generator,
            provider_id,
            model_id,
            admit,
            cancel,
            finish: Cancel::new(),
            calls: 0,
            responded: false,
            rejections: Vec::new(),
        };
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
            let leased = match (self.lease_llm_requests(&spec, cancel), previous) {
                (Err(Error::UnknownScope), Some((_, scope, key))) => {
                    break (scope, key, LlmStepOutcome::Stale);
                }
                (result, _) => result?,
            };
            let Some(work) = leased.requests.into_iter().next() else {
                if let Some((_, scope, key)) = previous {
                    break (scope, key, LlmStepOutcome::Stale);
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
            if let Some((hash, scope, key)) = previous
                && hash != work.work_hash
            {
                self.cancel_llm_request(work.request_id, &step.finish)?;
                break (scope, key, LlmStepOutcome::Stale);
            }
            previous = Some((work.work_hash, work.scope_id, work.target_key));
            let (scope, key) = (work.scope_id, work.target_key);
            if let Some(outcome) = step.attempt(work, spec.generator_id, policy.max_invalid)? {
                break (scope, key, outcome);
            }
        };
        Ok(LlmStep::Ran(LlmStepReport {
            scope_id,
            target_key,
            calls: step.calls,
            responded: step.responded,
            rejections: step.rejections,
            outcome,
        }))
    }

    fn mark_step_failed(
        &self,
        id: RequestId,
        reason: LlmMarkReason,
        finish: &Cancel,
    ) -> Result<LlmStepOutcome> {
        match self.mark_llm_request_failed(id, reason, finish)? {
            FailLlmOutcome::MarkedFailed => Ok(LlmStepOutcome::Marked(reason)),
            _ => Ok(LlmStepOutcome::Stale),
        }
    }
}

// Settings and accounting shared by all attempts of a single step.
struct Step<'a> {
    core: &'a Core,
    generator: &'a dyn Generator,
    provider_id: String,
    model_id: String,
    admit: &'a dyn Fn(ScopeId) -> bool,
    cancel: &'a Cancel,
    finish: Cancel,
    calls: u32,
    responded: bool,
    rejections: Vec<LlmRejection>,
}

impl Step<'_> {
    // Admission runs outside the transaction and can invalidate the lease.
    fn still_active(&self, id: RequestId) -> Result<bool> {
        let active = self.core.read(self.cancel, |reader| {
            Ok(reader.prepare_cached(
                "SELECT 1 FROM llm_request WHERE request_id=? AND status='active' AND expires_at>?",
            )?.exists(rusqlite::params![id, system_now_ms()])?)
        });
        if active.is_err() {
            self.core.cancel_llm_request(id, &self.finish)?;
        }
        active
    }

    // None means the reply was rejected below the limit. Lease the same work again.
    fn attempt(
        &mut self,
        mut work: LeasedLlmRequest,
        generator_id: GeneratorId,
        max_invalid: u32,
    ) -> Result<Option<LlmStepOutcome>> {
        let id = work.request_id;
        if !(self.admit)(work.scope_id) {
            self.core.cancel_llm_request(id, &self.finish)?;
            return Ok(Some(LlmStepOutcome::NotAdmitted));
        }
        let Some(mut request) = work.request.take() else {
            if self.cancel.is_cancelled() {
                self.core.cancel_llm_request(id, &self.finish)?;
                return Err(Error::Cancelled);
            }
            return self
                .core
                .mark_step_failed(id, LlmMarkReason::InputTooLarge, &self.finish)
                .map(Some);
        };
        if !self.still_active(id)? {
            return Ok(Some(LlmStepOutcome::Stale));
        }
        let (mut reply, mut recorded) =
            self.generate(&work, generator_id, &request, work.call_id)?;
        let mut rejected_status = None;
        if recorded.is_ok()
            && let Err(original) = reply
            && let Some(status) = original.kind.input_rejection_status()
        {
            if !(self.admit)(work.scope_id) {
                self.core.cancel_llm_request(id, &self.finish)?;
                return Ok(Some(LlmStepOutcome::NotAdmitted));
            }
            // Change only the input. A stage-wide schema or settings error
            // must also fail the check and leave the work pending.
            request.input = PROBE_TEXT.to_owned();
            if !self.still_active(id)? {
                return Ok(Some(LlmStepOutcome::Stale));
            }
            let (probe, usage) = self.generate(&work, generator_id, &request, CallId::random())?;
            reply = probe.map_err(|_| original);
            recorded = usage;
            rejected_status = Some(status);
        }
        // Usage and work both vanished if the Scope was deleted during the call.
        if matches!(recorded, Err(Error::UnknownScope)) {
            self.core.cancel_llm_request(id, &self.finish)?;
            return Ok(Some(LlmStepOutcome::Stale));
        }
        let outcome = match (reply, rejected_status) {
            (Ok(_), Some(status)) => {
                let outcome = if (self.admit)(work.scope_id) {
                    self.core.mark_step_failed(
                        id,
                        LlmMarkReason::InputRejected(status),
                        &self.finish,
                    )?
                } else {
                    self.core.cancel_llm_request(id, &self.finish)?;
                    LlmStepOutcome::NotAdmitted
                };
                recorded?;
                outcome
            }
            (Ok(reply), None) => {
                let result = self.core.complete_step_reply(
                    id,
                    &reply.text,
                    max_invalid,
                    || (self.admit)(work.scope_id),
                    &self.finish,
                );
                recorded?;
                match result? {
                    Some(CompleteLlmOutcome::Saved) => LlmStepOutcome::Saved,
                    Some(CompleteLlmOutcome::Published) => LlmStepOutcome::Published,
                    Some(CompleteLlmOutcome::Stale | CompleteLlmOutcome::AlreadyProcessed) => {
                        LlmStepOutcome::Stale
                    }
                    Some(CompleteLlmOutcome::Invalid(reason)) => {
                        self.rejections.push(reason);
                        return Ok(None);
                    }
                    Some(CompleteLlmOutcome::MarkedFailed(reason)) => {
                        self.rejections.push(reason);
                        LlmStepOutcome::Marked(LlmMarkReason::InvalidResponse)
                    }
                    None => LlmStepOutcome::NotAdmitted,
                }
            }
            (Err(error), _) => {
                self.core.cancel_llm_request(id, &self.finish)?;
                recorded?;
                LlmStepOutcome::ApiFailed(error)
            }
        };
        Ok(Some(outcome))
    }

    fn generate(
        &mut self,
        work: &LeasedLlmRequest,
        generator_id: GeneratorId,
        request: &LlmRequest,
        call_id: CallId,
    ) -> Result<(std::result::Result<Reply, ApiError>, Result<()>)> {
        if self.cancel.is_cancelled() {
            self.core
                .cancel_llm_request(work.request_id, &self.finish)?;
            return Err(Error::Cancelled);
        }
        let started_at = system_now_ms();
        let started = Instant::now();
        let reply = self.generator.generate(request, self.cancel);
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.calls += 1;
        self.responded = reply.is_ok();
        let (usage, result) = match &reply {
            Ok(reply) => (reply.usage, LlmCallResult::Completed),
            Err(error) if error.kind == ApiErrorKind::Cancelled => {
                self.core
                    .cancel_llm_request(work.request_id, &self.finish)?;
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
        let recorded = self.core.record_llm_usage(
            &LlmUsageRecord {
                batch: false,
                call_id,
                stage: work.stage,
                scope_id: work.scope_id,
                target_key: work.target_key,
                provider_id: self.provider_id.clone(),
                model_id: self.model_id.clone(),
                started_at,
                duration_ms,
                result,
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                cached_input_tokens: usage.cached_input_tokens,
                reasoning_output_tokens: usage.reasoning_output_tokens,
            },
            &self.finish,
        );
        // Usage belongs to the returned call even if its settings do not match the lease.
        let reply = reply.and_then(|reply| {
            if reply.generator_id == generator_id {
                Ok(reply)
            } else {
                Err(ApiError {
                    kind: ApiErrorKind::InvalidResponse,
                    usage: reply.usage,
                })
            }
        });
        Ok((reply, recorded))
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
