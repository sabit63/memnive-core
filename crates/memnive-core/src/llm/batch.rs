//! Durable provider submission state, independent of the HTTP transport.
use super::{
    ActiveLlmRequest, BeginLlmBatch, LlmBatchItemView, LlmBatchState, LlmBatchView,
    LlmRequestStatus, request,
};
use crate::{
    Cancel, Core, Error, Invalid, InvalidReason, RequestId, Result, ScopeId, Stage, SubmissionId,
    text::validate_text, time::system_now_ms,
};
use rusqlite::{Row, params};

fn stage(r: &Row<'_>, i: usize) -> Result<Stage> {
    Stage::from_stored(&r.get::<_, String>(i)?).ok_or(Error::Corrupt("LLM stage"))
}
impl Core {
    /// Registers an unknown submission and returns its surviving leases in input order.
    ///
    /// # Errors
    /// Returns [`Error::Invalid`] for invalid identifiers, timestamps or a duplicate submission ID.
    /// Cancellation and storage errors propagate.
    pub fn begin_llm_batch(
        &self,
        spec: &BeginLlmBatch<'_>,
        cancel: &Cancel,
    ) -> Result<Vec<RequestId>> {
        validate_text("provider_id", spec.provider_id, 256)?;
        validate_text("model_id", spec.model_id, 256)?;
        if spec.started_at < 0 {
            return Err(Invalid::new("started_at", InvalidReason::OutOfRange).into());
        }
        if spec.expires_at < spec.started_at {
            return Err(Invalid::new("expires_at", InvalidReason::OutOfRange).into());
        }
        self.write(cancel, |w| {
            request::expire(w)?;
            let inserted = w.execute(
                "INSERT INTO llm_batch(submission_id,provider_id,model_id,state,cancel_requested,
                                       started_at,expires_at) VALUES (?,?,?,'unknown',0,?,?)
                 ON CONFLICT(submission_id) DO NOTHING",
                params![
                    spec.submission_id,
                    spec.provider_id,
                    spec.model_id,
                    spec.started_at,
                    spec.expires_at
                ],
            )?;
            if inserted == 0 {
                return Err(Invalid::new("submission_id", InvalidReason::Reserved).into());
            }
            let mut attached = Vec::new();
            let mut update = w.prepare_cached(
                "UPDATE llm_request SET submission_id=? WHERE request_id=? AND batch=1
                   AND submission_id IS NULL AND status='active'",
            )?;
            for id in spec.request_ids {
                w.check()?;
                if update.execute(params![spec.submission_id, id])? == 1 {
                    attached.push(*id);
                }
            }
            if attached.is_empty() {
                w.execute(
                    "DELETE FROM llm_batch WHERE submission_id=?",
                    [spec.submission_id],
                )?;
            }
            Ok(attached)
        })
    }

    /// Persists the provider receipt after submission or successful recovery.
    ///
    /// # Errors
    /// Returns [`Error::Invalid`] for an empty receipt, or a cancellation or database error.
    pub fn record_llm_batch_submitted(
        &self,
        id: SubmissionId,
        receipt: &[u8],
        cancel: &Cancel,
    ) -> Result<bool> {
        if receipt.is_empty() {
            return Err(Invalid::new("receipt", InvalidReason::Empty).into());
        }
        self.write(cancel, |w| {
            Ok(w.execute(
                "UPDATE llm_batch
                SET state='submitted', receipt=?
                WHERE submission_id=? AND state='unknown'",
                params![receipt, id],
            )? == 1)
        })
    }

    /// Records the end time of an ambiguous submission once for subsequent recovery attempts.
    ///
    /// # Errors
    /// Returns [`Error::Invalid`] for a negative timestamp, or a cancellation or database error.
    pub fn record_llm_batch_unknown_ended(
        &self,
        id: SubmissionId,
        ended_at: i64,
        cancel: &Cancel,
    ) -> Result<bool> {
        if ended_at < 0 {
            return Err(Invalid::new("ended_at", InvalidReason::OutOfRange).into());
        }
        self.write(cancel, |w| {
            Ok(w.execute(
                "UPDATE llm_batch
                SET ended_at=?
                WHERE submission_id=? AND state='unknown' AND ended_at IS NULL",
                params![ended_at, id],
            )? == 1)
        })
    }

    /// Records cancellation intent before the provider call and releases active items.
    ///
    /// # Errors
    /// Returns a cancellation or database error if recording intent or releasing items fails.
    pub fn mark_llm_batch_cancel_requested(
        &self,
        id: SubmissionId,
        cancel: &Cancel,
    ) -> Result<bool> {
        self.write(cancel, |w| {
            let changed = w.execute(
                "UPDATE llm_batch SET cancel_requested=1
                 WHERE submission_id=? AND state <> 'deleting' AND cancel_requested=0",
                [id],
            )?;
            if changed != 0 {
                request::invalidate(w, "submission_id=?", [id])?;
            }
            Ok(changed > 0)
        })
    }

    /// Releases missing items and records that provider deletion is pending.
    ///
    /// # Errors
    /// Returns a cancellation or database error if the transition or release fails.
    pub fn mark_llm_batch_deleting(&self, id: SubmissionId, cancel: &Cancel) -> Result<bool> {
        self.write(cancel, |w| {
            let changed = w.execute(
                "UPDATE llm_batch SET state='deleting' WHERE submission_id=? AND state='submitted'",
                [id],
            )?;
            if changed != 0 {
                request::invalidate(w, "submission_id=?", [id])?;
            }
            Ok(changed > 0)
        })
    }

    /// Removes the batch and its items after deletion or a confirmed unsent submission.
    ///
    /// # Errors
    /// Returns a cancellation or database error if removal fails.
    pub fn finish_llm_batch(&self, id: SubmissionId, cancel: &Cancel) -> Result<bool> {
        self.write(cancel, |w| {
            Ok(w.execute(
                "DELETE FROM llm_batch WHERE submission_id=? AND state IN ('unknown','deleting')",
                [id],
            )? > 0)
        })
    }

    /// Lists active requests in the selected visible scopes, including their delivery routes.
    ///
    /// # Errors
    /// Returns an error for an unknown scope, cancellation, or a failure reading leases.
    pub fn list_active_llm_requests(
        &self,
        scope_ids: &[ScopeId],
        cancel: &Cancel,
    ) -> Result<Vec<ActiveLlmRequest>> {
        let mut scopes = scope_ids.to_vec();
        scopes.sort_unstable();
        scopes.dedup();
        self.read(cancel, |reader| {
            let now = system_now_ms();
            let mut q = reader.prepare_cached(
                "SELECT r.request_id, r.call_id, r.scope_id, r.stage, r.target_key, r.chunk_index,
                    coalesce((SELECT (SELECT max(c.chunk_index)+1 FROM extraction_chunk c
                                      WHERE c.scope_id=k.scope_id AND c.group_id=k.group_id
                                        AND c.stage=k.stage)
                              FROM extraction_chunk k WHERE k.chunk_row_id=r.chunk_row_id),1),
                    r.batch,
                    r.submission_id, r.generator_id, r.created_at, r.expires_at
                    FROM llm_request r
                    WHERE scope_id=? AND status='active' AND expires_at > ?
                    ORDER BY stage, target_key, chunk_index",
            )?;
            let mut items = vec![];
            for &s in &scopes {
                reader.check()?;
                crate::db::require_scope(reader, s)?;
                let mut rows = q.query(params![s, now])?;
                while let Some(r) = rows.next()? {
                    reader.check()?;
                    items.push(ActiveLlmRequest {
                        request_id: r.get(0)?,
                        call_id: r.get(1)?,
                        scope_id: r.get(2)?,
                        stage: stage(r, 3)?,
                        target_key: r.get(4)?,
                        chunk_index: r.get(5)?,
                        chunk_count: r.get(6)?,
                        batch: r.get(7)?,
                        submission_id: r.get(8)?,
                        generator_id: r.get(9)?,
                        created_at: r.get(10)?,
                        expires_at: r.get(11)?,
                    });
                }
            }
            Ok(items)
        })
    }

    /// Returns outstanding submissions, receipts and per-item accounting state.
    ///
    /// # Errors
    /// Returns an error if cancelled, if persisted state cannot be decoded, or if a database operation fails.
    pub fn list_llm_batches(&self, cancel: &Cancel) -> Result<Vec<LlmBatchView>> {
        self.read(cancel, |reader| {
            let now = system_now_ms();
            let mut batches = reader.prepare_cached(
                "SELECT submission_id,provider_id,model_id,state,cancel_requested,receipt,
                        started_at,ended_at,expires_at
                 FROM llm_batch ORDER BY started_at,submission_id",
            )?;
            let mut items = reader.prepare_cached(
                "SELECT request_id,call_id,scope_id,stage,target_key,chunk_index,generator_id,status,expires_at
                 FROM llm_request WHERE submission_id=?
                 ORDER BY scope_id,stage,target_key,chunk_index,request_id",
            )?;
            let mut result = Vec::new();
            let mut rows = batches.query([])?;
            while let Some(r) = rows.next()? {
                reader.check()?;
                let id = r.get::<_, SubmissionId>(0)?;
                let mut members = items.query([id])?;
                let mut view = Vec::new();
                while let Some(m) = members.next()? {
                    reader.check()?;
                    let status = match m.get::<_, String>(7)?.as_str() {
                        "active" if m.get::<_, i64>(8)? <= now => LlmRequestStatus::Abandoned,
                        "active" => LlmRequestStatus::Active,
                        "abandoned" => LlmRequestStatus::Abandoned,
                        "processed" => LlmRequestStatus::Processed,
                        _ => return Err(Error::Corrupt("request status")),
                    };
                    view.push(LlmBatchItemView {
                        request_id: m.get(0)?,
                        call_id: m.get(1)?,
                        scope_id: m.get(2)?,
                        stage: stage(m, 3)?,
                        target_key: m.get(4)?,
                        chunk_index: m.get(5)?,
                        generator_id: m.get(6)?,
                        status,
                    });
                }
                let state = match r.get::<_, String>(3)?.as_str() {
                    "unknown" => LlmBatchState::Unknown,
                    "submitted" => LlmBatchState::Submitted,
                    "deleting" => LlmBatchState::Deleting,
                    _ => return Err(Error::Corrupt("batch state")),
                };
                result.push(LlmBatchView {
                    submission_id: id,
                    provider_id: r.get(1)?,
                    model_id: r.get(2)?,
                    state,
                    cancel_requested: r.get(4)?,
                    receipt: r.get(5)?,
                    started_at: r.get(6)?,
                    ended_at: r.get(7)?,
                    expires_at: r.get(8)?,
                    items: view,
                });
            }
            Ok(result)
        })
    }
}
