//! SQLite leases shared by sequential and batch delivery.
use super::{
    CheckedWork, CompleteLlmOutcome, ContentsWorkKind, FailLlmOutcome, FailureTarget,
    LeaseLlmRequests, LeasedLlmRequest, LeasedLlmRequests, LlmMarkReason, LlmRejection, LlmWork,
    LlmWorkQuery, LlmWorkStatus, PreparedLlmInput, ReadView, SaveLlmOutcome, Ticket, chunks,
    entity, input_hasher, list_work, prompt, rebuild,
};
use crate::db::{Reader, Writer};
use crate::time::system_now_ms;
use crate::types::checked_limit;
use crate::{
    CallId, Cancel, Core, Error, GeneratorId, GroupId, Invalid, InvalidReason, RequestId, Result,
    ScopeId, Stage, TargetKey,
};
use rusqlite::{Params, params};
use std::ops::ControlFlow;

/// Bump when Markdown layout or the interpretation of model responses changes.
pub const INPUT_FORMAT_REVISION: i64 = 1;

fn invalid(field: &'static str) -> Error {
    Invalid::new(field, InvalidReason::OutOfRange).into()
}

pub(super) fn expire(w: &Writer<'_>) -> Result<()> {
    expire_at(w, system_now_ms())
}

fn expire_at(w: &Writer<'_>, now: i64) -> Result<()> {
    invalidate(w, "expires_at <= ?1", [now])?;
    Ok(())
}

/// Remove unattached work and retain only accounting metadata for a submitted item.
pub(crate) fn invalidate(
    w: &Writer<'_>,
    predicate: &str,
    bindings: impl Params + Copy,
) -> Result<usize> {
    let [delete, abandon] = invalidation_sql(predicate);
    let deleted = w.prepare_cached(&delete)?.execute(bindings)?;
    let abandoned = w.prepare_cached(&abandon)?.execute(bindings)?;
    Ok(deleted + abandoned)
}

fn invalidation_sql(predicate: &str) -> [String; 2] {
    [
        format!(
            "DELETE FROM llm_request WHERE status='active' AND submission_id IS NULL AND ({predicate})"
        ),
        format!(
            "UPDATE llm_request SET status='abandoned', chunk_row_id=NULL
                 WHERE status='active' AND submission_id IS NOT NULL AND ({predicate})"
        ),
    ]
}

const EXTRACTION_TARGET: &str = "scope_id=? AND target_key=? AND stage IN ('plan', 'contents')";

pub(crate) fn invalidate_extraction_target(
    w: &Writer<'_>,
    scope: ScopeId,
    key: TargetKey,
) -> Result<()> {
    invalidate(w, EXTRACTION_TARGET, params![scope, key])?;
    w.execute(
        "DELETE FROM llm_retry_count WHERE scope_id=? AND target_key=?",
        params![scope, key],
    )?;
    Ok(())
}
pub(crate) fn invalidate_scope(w: &Writer<'_>, scope: ScopeId) -> Result<()> {
    invalidate(w, "scope_id=?", [scope])?;
    w.execute("DELETE FROM llm_retry_count WHERE scope_id=?", [scope])?;
    Ok(())
}

fn scopes(scope_ids: &[ScopeId]) -> Vec<ScopeId> {
    let mut scopes = scope_ids.to_vec();
    scopes.sort_unstable();
    scopes.dedup();
    scopes
}
fn active_count(reader: &Reader<'_>, scopes: &[ScopeId], stage: Stage, now: i64) -> Result<u64> {
    let mut query = reader.prepare_cached(
        "SELECT count(*) FROM llm_request WHERE scope_id=? AND stage=? AND status='active' AND expires_at > ?",
    )?;
    let mut count = 0;
    for scope in scopes {
        reader.check()?;
        count += query
            .query_row(params![scope, stage.as_str(), now], |r| r.get::<_, i64>(0))?
            .unsigned_abs();
    }
    Ok(count)
}

const PENDING_CHUNKS: &str = "
    FROM extraction_chunk c
    WHERE c.scope_id=?1 AND c.group_id=?2 AND c.stage=?3 AND c.status='pending'
      AND NOT EXISTS (
          SELECT 1 FROM llm_request r WHERE r.stage=c.stage AND r.scope_id=c.scope_id
            AND r.target_key=?4 AND r.chunk_index=c.chunk_index AND r.status='active' AND r.expires_at > ?5
      )";

fn available(
    reader: &Reader<'_>,
    scope: ScopeId,
    key: TargetKey,
    stage: Stage,
    now: i64,
) -> Result<u64> {
    if let Some(group) = key.group() {
        let total = chunk_count(reader, scope, group, stage)?;
        if total == 0 {
            return Ok(1);
        }
        let sql = format!("SELECT count(*) {PENDING_CHUNKS}");
        return Ok(reader
            .prepare_cached(&sql)?
            .query_row(params![scope, group, stage.as_str(), key, now], |r| {
                r.get::<_, i64>(0)
            })?
            .unsigned_abs());
    }
    let active = reader
        .prepare_cached(
            "SELECT 1 FROM llm_request WHERE scope_id=? AND stage=?
           AND target_key=? AND status='active' AND expires_at > ?",
        )?
        .exists(params![scope, stage.as_str(), key, now])?;
    Ok(u64::from(!active))
}

fn chunk_count(reader: &Reader<'_>, scope: ScopeId, group: GroupId, stage: Stage) -> Result<u32> {
    Ok(reader
        .prepare_cached(
            "SELECT coalesce(max(chunk_index)+1, 0) FROM extraction_chunk
         WHERE scope_id=? AND group_id=? AND stage=?",
        )?
        .query_row(params![scope, group, stage.as_str()], |r| r.get(0))?)
}

fn chunk_indices(
    reader: &Reader<'_>,
    t: &Ticket,
    limit: usize,
    now: i64,
) -> Result<Vec<(Option<i64>, u32, u32)>> {
    if let Some(group) = t.target_key.group() {
        let count = chunk_count(reader, t.scope_id, group, t.stage)?;
        let sql = format!(
            "SELECT c.chunk_row_id,c.chunk_index {PENDING_CHUNKS} ORDER BY c.chunk_index LIMIT ?6"
        );
        Ok(reader
            .prepare_cached(&sql)?
            .query_map(
                params![
                    t.scope_id,
                    group,
                    t.stage.as_str(),
                    t.target_key,
                    now,
                    limit as i64
                ],
                |r| Ok((r.get(0)?, r.get(1)?, count)),
            )?
            .collect::<rusqlite::Result<_>>()?)
    } else if available(reader, t.scope_id, t.target_key, t.stage, now)? == 1 {
        Ok(vec![(None, 0, 1)])
    } else {
        Ok(Vec::new())
    }
}

#[derive(Clone, Copy)]
struct LeaseLifetime {
    created_at: i64,
    expires_at: i64,
}

fn lease_listed(
    w: &Writer<'_>,
    spec: &LeaseLlmRequests<'_>,
    lifetime: LeaseLifetime,
    work_list: Vec<LlmWork>,
    leased: &mut LeasedLlmRequests,
) -> Result<bool> {
    let stage = spec.query.stage();
    let reader = w.reader();
    let now = lifetime.created_at;
    let mut discarded = false;
    for work in work_list {
        w.check()?;
        let mut t = Ticket {
            stage,
            scope_id: work.scope_id,
            target_key: work.target_key,
            input_limit_bytes: spec.input_limit_bytes,
            input_fingerprint: [0; 32],
            entity_comparison: None,
            chunk: None,
        };
        if let Some(at) = work.last_pending_saved_at
            && (spec.plan_ready_before.is_some_and(|cutoff| at > cutoff)
                || leased.requests.len() >= spec.limit as usize)
        {
            if available(&reader, t.scope_id, t.target_key, t.stage, now)? > 0 {
                leased.next_ready_at = Some(leased.next_ready_at.map_or(at, |other| other.min(at)));
                break;
            }
            continue;
        }
        if leased.requests.len() >= spec.limit as usize {
            break;
        }
        if let Some(group) = t.target_key.group() {
            match chunks::ensure(w, &t, group)? {
                chunks::Split::Ready => {}
                chunks::Split::InUse => continue,
                chunks::Split::Discarded => {
                    discarded = true;
                    continue;
                }
            }
        }
        for (chunk, index, count) in chunk_indices(
            &reader,
            &t,
            spec.limit as usize - leased.requests.len(),
            now,
        )? {
            t.chunk = chunk;
            let db = ReadView::Writer(w);
            let prepared = if stage == Stage::Entity {
                entity::prepare(&db, t.clone())?
            } else {
                rebuild(&db, &t)?.map(|built| {
                    t.input_fingerprint = built.fingerprint;
                    PreparedLlmInput::new(t.clone(), built.input.map(|r| r.markdown))
                })
            };
            if let Some(p) = prepared {
                leased
                    .requests
                    .push(store(w, p, index, count, spec, lifetime)?);
            }
            if leased.requests.len() == spec.limit as usize {
                if index + 1 < count
                    && work.last_pending_saved_at.is_some()
                    && available(&reader, t.scope_id, t.target_key, t.stage, now)? > 0
                {
                    leased.next_ready_at = work.last_pending_saved_at;
                }
                break;
            }
        }
    }
    Ok(discarded)
}

impl Core {
    /// Atomically splits ready conversations and reserves up to the requested number of inputs.
    ///
    /// # Errors
    /// Returns [`Error::Invalid`] for invalid limits, an unrepresentable expiry or an unsupported batch route.
    /// Scope lookup, cancellation and database errors propagate.
    pub fn lease_llm_requests(
        &self,
        spec: &LeaseLlmRequests<'_>,
        cancel: &Cancel,
    ) -> Result<LeasedLlmRequests> {
        checked_limit(spec.limit)?;
        if spec.ttl_ms <= 0 {
            return Err(invalid("ttl_ms"));
        }
        if spec.input_limit_bytes == 0 {
            return Err(invalid("input_limit_bytes"));
        }
        let stage = spec.query.stage();
        if spec.batch
            && (stage == Stage::Entity
                || stage == Stage::Contents
                    && spec.contents_kind == ContentsWorkKind::SectionRebuildOnly)
        {
            return Err(invalid("batch"));
        }
        let scopes = scopes(spec.scope_ids);
        self.write(cancel, |w| {
            let created_at = system_now_ms();
            let lifetime = LeaseLifetime {
                created_at,
                expires_at: created_at
                    .checked_add(spec.ttl_ms)
                    .ok_or_else(|| invalid("ttl_ms"))?,
            };
            expire_at(w, created_at)?;
            let kind = if spec.batch {
                ContentsWorkKind::DraftOnly
            } else {
                spec.contents_kind
            };
            // Include targets blocked by active requests and one more for the next Plan time.
            let active = active_count(&w.reader(), &scopes, stage, created_at)?;
            let listed_limit = spec
                .limit
                .saturating_add(u32::try_from(active).unwrap_or(u32::MAX))
                .saturating_add(1);
            let list = list_work(&w.reader(), spec.query, &scopes, listed_limit, kind)?;
            let mut leased = LeasedLlmRequests {
                requests: Vec::new(),
                waiting_for_vectors: list.waiting_for_vectors,
                next_ready_at: None,
            };
            let mut work_list = list.work;
            loop {
                let discarded = lease_listed(w, spec, lifetime, work_list, &mut leased)?;
                if !discarded || leased.requests.len() == spec.limit as usize {
                    break;
                }
                // A discarded Contents draft has returned to Plan. The next
                // page can now include work beyond the original list limit.
                work_list = list_work(&w.reader(), spec.query, &scopes, listed_limit, kind)?.work;
            }
            Ok(leased)
        })
    }

    /// Stores a response using the leased generator ID and consumes the lease in the same transaction.
    ///
    /// # Errors
    /// Returns [`Error::Invalid`] for a zero invalid-reply limit. Cancellation and storage errors propagate.
    /// A stale lease or invalid reply is reported in the outcome.
    pub fn complete_llm_request(
        &self,
        id: RequestId,
        response: &str,
        max_invalid: Option<u32>,
        cancel: &Cancel,
    ) -> Result<CompleteLlmOutcome> {
        if max_invalid == Some(0) {
            return Err(invalid("max_invalid"));
        }
        self.write(cancel, |w| match save_leased_reply(w, id, response)? {
            LeasedReply::Finished(outcome) => Ok(outcome),
            LeasedReply::Invalid(target, reason) => {
                let outcome = record_failure(w, id, &target, max_invalid)?;
                processed(w, id)?;
                Ok(completed_failure(outcome, reason))
            }
        })
    }

    /// Returns None if the caller declined to mark a final invalid response.
    pub(super) fn complete_step_reply(
        &self,
        id: RequestId,
        response: &str,
        max_invalid: u32,
        admit_mark: impl FnOnce() -> bool,
        cancel: &Cancel,
    ) -> Result<Option<CompleteLlmOutcome>> {
        let decision = self.write(cancel, |w| {
            let (target, reason) = match save_leased_reply(w, id, response)? {
                LeasedReply::Finished(outcome) => return Ok(ControlFlow::Break(outcome)),
                LeasedReply::Invalid(target, reason) => (target, reason),
            };
            if max_invalid == 1
                || w.prepare_cached(
                    "SELECT 1 FROM llm_request JOIN llm_retry_count
                 USING(stage, scope_id, target_key, chunk_index, work_hash, generator_id)
                 WHERE request_id=? AND failures>=?",
                )?
                .exists(params![id, max_invalid - 1])?
            {
                // Keep this lease and its previous count while the caller decides.
                return Ok(ControlFlow::Continue(reason));
            }
            let outcome = record_failure(w, id, &target, Some(max_invalid))?;
            processed(w, id)?;
            Ok(ControlFlow::Break(completed_failure(outcome, reason)))
        })?;
        let reason = match decision {
            ControlFlow::Break(outcome) => return Ok(Some(outcome)),
            ControlFlow::Continue(reason) => reason,
        };
        let admitted = admit_mark();
        let outcome = self.fail_llm_request(id, admitted.then_some(max_invalid), cancel)?;
        if !admitted && outcome == FailLlmOutcome::Released {
            return Ok(None);
        }
        Ok(Some(completed_failure(outcome, reason)))
    }

    /// Releases an attempt and optionally counts it toward the consecutive invalid limit.
    /// A mark at that limit records `INVALID_RESPONSE` if the lease had input,
    /// or `INPUT_TOO_LARGE` if no input fit.
    ///
    /// # Errors
    /// Returns [`Error::Invalid`] for a zero failure limit. Cancellation and storage errors propagate.
    pub fn fail_llm_request(
        &self,
        id: RequestId,
        max_invalid: Option<u32>,
        cancel: &Cancel,
    ) -> Result<FailLlmOutcome> {
        if max_invalid == Some(0) {
            return Err(invalid("max_invalid"));
        }
        self.fail_request(id, max_invalid, None, cancel)
    }

    pub(super) fn mark_llm_request_failed(
        &self,
        id: RequestId,
        reason: LlmMarkReason,
        cancel: &Cancel,
    ) -> Result<FailLlmOutcome> {
        self.fail_request(id, Some(1), Some(reason), cancel)
    }

    fn fail_request(
        &self,
        id: RequestId,
        max_invalid: Option<u32>,
        reason: Option<LlmMarkReason>,
        cancel: &Cancel,
    ) -> Result<FailLlmOutcome> {
        self.write(cancel, |w| {
            expire(w)?;
            let outcome = match load(w, id)? {
                Loaded::Processed => return Ok(FailLlmOutcome::AlreadyProcessed),
                Loaded::Stale => FailLlmOutcome::Stale,
                Loaded::Active(t, _) => {
                    let work = CheckedWork::load(w, &t)?;
                    if let Some(mut target) = work.failure_target(w, &t)? {
                        if let Some(reason) = reason {
                            target.reason = reason;
                        }
                        record_failure(w, id, &target, max_invalid)?
                    } else {
                        FailLlmOutcome::Stale
                    }
                }
            };
            processed(w, id)?;
            Ok(outcome)
        })
    }

    /// Releases an active lease. Attached items retain their usage IDs for collection.
    ///
    /// # Errors
    /// Returns a cancellation or database error if the lease cannot be released.
    pub fn cancel_llm_request(&self, id: RequestId, cancel: &Cancel) -> Result<bool> {
        self.write(cancel, |w| {
            expire(w)?;
            Ok(invalidate(w, "request_id=?", [id])? > 0)
        })
    }

    /// Deletes every `llm_request` row with `submission_id IS NULL`, including
    /// leases held by sequential [`Core::run_llm_step`] calls.
    /// Call only at startup or during restore, while no worker is active.
    ///
    /// # Errors
    /// Returns a cancellation or database error if the leases cannot be released.
    pub fn release_unbatched_llm_requests(&self, cancel: &Cancel) -> Result<u64> {
        self.write(cancel, |w| {
            Ok(w.execute("DELETE FROM llm_request WHERE submission_id IS NULL", [])? as u64)
        })
    }

    /// Counts ready and active requests without splitting or leasing work.
    /// The pending count is capped at `limit`, which must be between 1 and 100.
    ///
    /// # Errors
    /// Returns [`Error::Invalid`] if `limit` is outside 1..=100. Scope or vector lookup,
    /// cancellation, and database errors also propagate.
    pub fn llm_work_status(
        &self,
        query: LlmWorkQuery,
        scope_ids: &[ScopeId],
        limit: u32,
        cancel: &Cancel,
    ) -> Result<LlmWorkStatus> {
        checked_limit(limit)?;
        let scopes = scopes(scope_ids);
        self.read(cancel, |reader| {
            let now = system_now_ms();
            let active = active_count(reader, &scopes, query.stage(), now)?;
            let listed_limit = limit.saturating_add(u32::try_from(active).unwrap_or(u32::MAX));
            // Each active request blocks at most one listed target.
            let list = list_work(reader, query, &scopes, listed_limit, ContentsWorkKind::All)?;
            let mut status = LlmWorkStatus {
                pending_unleased: 0,
                active_requests: active,
                waiting_for_vectors: list.waiting_for_vectors,
                earliest_last_saved_at: None,
            };
            for work in list.work {
                reader.check()?;
                let count = available(reader, work.scope_id, work.target_key, query.stage(), now)?;
                status.pending_unleased = (status.pending_unleased + count).min(u64::from(limit));
                if count > 0
                    && let Some(at) = work.last_pending_saved_at
                {
                    status.earliest_last_saved_at = Some(
                        status
                            .earliest_last_saved_at
                            .map_or(at, |other| other.min(at)),
                    );
                }
                if status.pending_unleased == u64::from(limit) {
                    break;
                }
            }
            Ok(status)
        })
    }
}

fn store(
    w: &Writer<'_>,
    p: PreparedLlmInput,
    index: u32,
    count: u32,
    spec: &LeaseLlmRequests<'_>,
    lifetime: LeaseLifetime,
) -> Result<LeasedLlmRequest> {
    let t = p.ticket;
    let entity = t
        .entity_comparison
        .as_ref()
        .map(serde_json::to_vec)
        .transpose()
        .map_err(|_| Error::Corrupt("Entity comparison"))?;
    let prompt = prompt::for_stage(t.stage).fingerprint();
    let hash = input_hasher(&t, &prompt)
        .bytes(&t.input_fingerprint)
        .optional(entity.as_deref())
        .optional(
            p.request
                .as_ref()
                .filter(|_| t.stage == Stage::Entity)
                .map(|r| r.input.as_bytes()),
        )
        .int(INPUT_FORMAT_REVISION)
        .bytes(spec.generator_id.as_bytes())
        .finish();
    let id = RequestId::random();
    let call_id = CallId::random();
    w.execute(
        "INSERT INTO llm_request(request_id, scope_id, stage, target_key, chunk_index,
            chunk_row_id, batch, call_id, status, prompt_fingerprint, input_format_revision,
            input_limit_bytes, generator_id, work_hash, created_at, expires_at)
            VALUES(?,?,?,?,?,?,?,?,'active',?,?,?,?,?,?,?)",
        params![
            id,
            t.scope_id,
            t.stage.as_str(),
            t.target_key,
            index,
            t.chunk,
            spec.batch,
            call_id,
            prompt,
            INPUT_FORMAT_REVISION,
            t.input_limit_bytes,
            spec.generator_id,
            hash,
            lifetime.created_at,
            lifetime.expires_at
        ],
    )?;
    w.execute(
        "INSERT INTO llm_request_input(request_id, fingerprint, entity_comparison) VALUES(?,?,?)",
        params![id, t.input_fingerprint, entity],
    )?;
    if let (Some(source), Some(data)) = (t.target_key.entity_source(), t.entity_comparison.as_ref())
    {
        references(w, id, "entity", data.entity_rows(w, source)?.into_iter())?;
        references(w, id, "claim", data.claim_rows())?;
    }
    if let Some(section) = t.target_key.section() {
        w.execute(
            "INSERT INTO llm_request_reference SELECT ?1,'claim', row_number() OVER (ORDER BY
                row_id)-1, row_id
                FROM claim
                WHERE section_row_id=?2 AND known_from IS NOT NULL",
            params![id, section],
        )?;
    }
    Ok(LeasedLlmRequest {
        request_id: id,
        call_id,
        scope_id: t.scope_id,
        stage: t.stage,
        target_key: t.target_key,
        chunk_index: index,
        chunk_count: count,
        batch: spec.batch,
        work_hash: hash,
        expires_at: lifetime.expires_at,
        request: p.request,
    })
}

fn references(
    w: &Writer<'_>,
    id: RequestId,
    kind: &str,
    rows: impl Iterator<Item = i64>,
) -> Result<()> {
    let mut q = w.prepare_cached("INSERT INTO llm_request_reference VALUES(?,?,?,?)")?;
    for (position, row) in rows.enumerate() {
        w.check()?;
        q.execute(params![id, kind, position as i64, row])?;
    }
    Ok(())
}
pub(crate) fn invalidate_reference(w: &Writer<'_>, kind: &str, row: i64) -> Result<()> {
    invalidate(
        w,
        "request_id IN (SELECT request_id FROM llm_request_reference WHERE kind=? AND record_row_id=?)",
        params![kind, row],
    )?;
    w.execute(
        "DELETE
            FROM llm_retry_count
            WHERE (stage, scope_id, target_key, chunk_index) IN (SELECT stage, scope_id, target_key,
            chunk_index
            FROM llm_retry_reference
            WHERE kind=? AND record_row_id=?)",
        params![kind, row],
    )?;
    Ok(())
}

enum Loaded {
    Processed,
    Stale,
    Active(Box<Ticket>, GeneratorId),
}
fn load(w: &Writer<'_>, id: RequestId) -> Result<Loaded> {
    let mut q = w.prepare_cached(
        "SELECT status, stage, scope_id, target_key, chunk_row_id, input_limit_bytes,
            prompt_fingerprint, input_format_revision, fingerprint, entity_comparison, generator_id
            FROM llm_request LEFT
            JOIN llm_request_input
            USING(request_id)
            WHERE request_id=?",
    )?;
    let mut rows = q.query([id])?;
    let Some(r) = rows.next()? else {
        return Ok(Loaded::Stale);
    };
    match r.get::<_, String>(0)?.as_str() {
        "processed" => return Ok(Loaded::Processed),
        "abandoned" => return Ok(Loaded::Stale),
        _ => {}
    }
    let stage =
        Stage::from_stored(&r.get::<_, String>(1)?).ok_or(Error::Corrupt("request stage"))?;
    if r.get::<_, [u8; 32]>(6)? != prompt::for_stage(stage).fingerprint()
        || r.get::<_, i64>(7)? != INPUT_FORMAT_REVISION
    {
        return Ok(Loaded::Stale);
    }
    let entity_comparison = r
        .get::<_, Option<Vec<u8>>>(9)?
        .map(|b| serde_json::from_slice(&b))
        .transpose()
        .map_err(|_| Error::Corrupt("Entity comparison"))?;
    Ok(Loaded::Active(
        Box::new(Ticket {
            stage,
            scope_id: r.get(2)?,
            target_key: r.get(3)?,
            chunk: r.get(4)?,
            input_limit_bytes: r.get(5)?,
            input_fingerprint: r.get(8)?,
            entity_comparison,
        }),
        r.get(10)?,
    ))
}
enum LeasedReply {
    Finished(CompleteLlmOutcome),
    Invalid(FailureTarget, LlmRejection),
}

fn save_leased_reply(w: &Writer<'_>, id: RequestId, response: &str) -> Result<LeasedReply> {
    expire(w)?;
    let outcome = match load(w, id)? {
        Loaded::Processed => {
            return Ok(LeasedReply::Finished(CompleteLlmOutcome::AlreadyProcessed));
        }
        Loaded::Stale => CompleteLlmOutcome::Stale,
        Loaded::Active(t, generator) => {
            let work = CheckedWork::load(w, &t)?;
            match work.save(w, &t, response, generator)? {
                SaveLlmOutcome::Invalid(reason) => {
                    if let Some(target) = work.failure_target(w, &t)? {
                        return Ok(LeasedReply::Invalid(target, reason));
                    }
                    CompleteLlmOutcome::Stale
                }
                SaveLlmOutcome::Stale => CompleteLlmOutcome::Stale,
                saved @ (SaveLlmOutcome::Saved | SaveLlmOutcome::Published) => {
                    clear_retry(w, id)?;
                    if saved == SaveLlmOutcome::Published {
                        CompleteLlmOutcome::Published
                    } else {
                        CompleteLlmOutcome::Saved
                    }
                }
            }
        }
    };
    processed(w, id)?;
    Ok(LeasedReply::Finished(outcome))
}

fn completed_failure(outcome: FailLlmOutcome, reason: LlmRejection) -> CompleteLlmOutcome {
    match outcome {
        FailLlmOutcome::Released => CompleteLlmOutcome::Invalid(reason),
        FailLlmOutcome::Stale => CompleteLlmOutcome::Stale,
        FailLlmOutcome::MarkedFailed => CompleteLlmOutcome::MarkedFailed(reason),
        FailLlmOutcome::AlreadyProcessed => CompleteLlmOutcome::AlreadyProcessed,
    }
}

fn processed(w: &Writer<'_>, id: RequestId) -> Result<()> {
    w.execute(
        "DELETE FROM llm_request WHERE request_id=? AND submission_id IS NULL",
        [id],
    )?;
    w.execute(
        "UPDATE llm_request SET status='processed',chunk_row_id=NULL WHERE request_id=?",
        [id],
    )?;
    Ok(())
}
fn clear_retry(w: &Writer<'_>, id: RequestId) -> Result<()> {
    w.execute(
        "DELETE
            FROM llm_retry_count
            WHERE (stage, scope_id, target_key, chunk_index) IN (SELECT stage, scope_id, target_key,
            chunk_index
            FROM llm_request
            WHERE request_id=?)",
        [id],
    )?;
    Ok(())
}
fn record_failure(
    w: &Writer<'_>,
    id: RequestId,
    target: &FailureTarget,
    max: Option<u32>,
) -> Result<FailLlmOutcome> {
    let Some(max) = max else {
        return Ok(FailLlmOutcome::Released);
    };
    let failures: i64 = w.query_row(
        "INSERT INTO llm_retry_count
         SELECT stage,scope_id,target_key,chunk_index,work_hash,generator_id,1
         FROM llm_request WHERE request_id=?
         ON CONFLICT(stage,scope_id,target_key,chunk_index) DO UPDATE SET
           failures = CASE WHEN excluded.work_hash=work_hash AND excluded.generator_id=generator_id
                           THEN failures+1 ELSE 1 END,
           work_hash=excluded.work_hash, generator_id=excluded.generator_id
         RETURNING failures",
        [id],
        |row| row.get(0),
    )?;
    w.execute(
        "DELETE
            FROM llm_retry_reference
            WHERE (stage, scope_id, target_key, chunk_index) IN (SELECT stage, scope_id, target_key,
            chunk_index
            FROM llm_request
            WHERE request_id=?)",
        [id],
    )?;
    w.execute(
        "INSERT INTO llm_retry_reference SELECT DISTINCT r.stage, r.scope_id, r.target_key,
            r.chunk_index, d.kind, d.record_row_id
            FROM llm_request r
            JOIN llm_request_reference d
            USING(request_id)
            WHERE request_id=?",
        [id],
    )?;
    if failures < i64::from(max) {
        return Ok(FailLlmOutcome::Released);
    }
    target.mark(w)?;
    Ok(FailLlmOutcome::MarkedFailed)
}

#[cfg(test)]
mod tests {
    use super::{EXTRACTION_TARGET, chunks, invalidation_sql};
    use crate::{Cancel, testing::TestDb};

    #[test]
    fn extraction_lease_queries_search_the_active_target() {
        let db = TestDb::new();
        db.read(&Cancel::new(), |reader| {
            let [delete, abandon] = invalidation_sql(EXTRACTION_TARGET);
            for sql in [chunks::ACTIVE_GROUP_REQUEST, &delete, &abandon] {
                let mut stmt = reader.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
                let plan = stmt
                    .raw_query()
                    .mapped(|row| row.get::<_, String>(3))
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                assert!(
                    plan.iter().any(|line| line.contains(
                        "llm_request_active_target (stage=? AND scope_id=? AND target_key=?)"
                    )),
                    "{sql}: {plan:?}"
                );
            }
            Ok(())
        })
        .unwrap();
    }
}
