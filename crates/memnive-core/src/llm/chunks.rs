//! Extraction round creation, splitting and publication.
use super::{SaveLlmOutcome, Ticket, contents, extraction::publish_group, plan};
use crate::{GroupId, Result, Stage, db::Writer};
use rusqlite::{OptionalExtension, params};

pub(super) fn insert(
    w: &Writer<'_>,
    t: &Ticket,
    group: GroupId,
    index: u32,
    oversized: bool,
) -> Result<i64> {
    Ok(w.query_row(
        "INSERT INTO extraction_chunk(scope_id, group_id, stage, chunk_index, status, oversized)
            VALUES (?,?,?,?,'pending',?)
            RETURNING chunk_row_id",
        params![t.scope_id, group, t.stage.as_str(), index, oversized],
        |r| r.get(0),
    )?)
}

pub(super) fn index(w: &Writer<'_>, chunk: i64) -> Result<u32> {
    Ok(w.query_row(
        "SELECT chunk_index FROM extraction_chunk WHERE chunk_row_id=?",
        [chunk],
        |r| r.get(0),
    )?)
}

#[derive(PartialEq, Eq)]
pub(super) enum Split {
    Ready,
    InUse,
    Discarded,
}

/// Stage-specific limits may differ even for the same model.
pub(super) fn ensure(w: &Writer<'_>, t: &Ticket, group: GroupId) -> Result<Split> {
    let existing = w
        .query_row(
            "SELECT max_input_row_id, input_limit_bytes
            FROM extraction_draft
            WHERE scope_id=? AND group_id=?",
            params![t.scope_id, group],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, u32>(1)?)),
        )
        .optional()?;
    let mut max = None;
    if let Some((end, limit)) = existing {
        let split = w
            .prepare_cached(
                "SELECT 1 FROM extraction_chunk WHERE scope_id=? AND group_id=? AND stage=?",
            )?
            .exists(params![t.scope_id, group, t.stage.as_str()])?;
        if split && limit == t.input_limit_bytes {
            return Ok(Split::Ready);
        }
        if split {
            if w.prepare_cached(
                "SELECT 1 FROM llm_request WHERE scope_id=? AND target_key=? AND status='active'",
            )?
            .exists(params![t.scope_id, t.target_key])?
            {
                return Ok(Split::InUse);
            }
            w.execute(
                "DELETE FROM extraction_origin WHERE scope_id=? AND group_id=? AND draft_only=1",
                params![t.scope_id, group],
            )?;
            crate::delete::discard_extraction(w, t.scope_id, group)?;
            if t.stage == Stage::Contents {
                return Ok(Split::Discarded);
            }
        } else {
            max = Some(end);
            w.execute(
                "UPDATE extraction_draft SET input_limit_bytes=? WHERE scope_id=? AND group_id=?",
                params![t.input_limit_bytes, t.scope_id, group],
            )?;
        }
    }
    match t.stage {
        Stage::Plan => {
            let end = if let Some(end) = max {
                end
            } else {
                let end: i64 =
                    w.query_row("SELECT max(row_id) FROM memory_input", [], |r| r.get(0))?;
                w.execute("INSERT INTO extraction_draft(scope_id, group_id, draft_id, max_input_row_id, phase,
                        input_limit_bytes)
                        VALUES (?,?,?,?,'plan',?)",params![t.scope_id,group,GroupId::random(),end,t.input_limit_bytes])?;
                end
            };
            plan::split_round(w, t, group, end)?;
        }
        Stage::Contents => contents::split_round(w, t, group)?,
        _ => return Err(crate::Error::Corrupt("extraction stage")),
    }
    Ok(Split::Ready)
}

pub(super) fn finish(
    w: &Writer<'_>,
    t: &Ticket,
    group: GroupId,
    chunk: i64,
    max: i64,
) -> Result<SaveLlmOutcome> {
    w.execute(
        "UPDATE extraction_chunk SET status='done' WHERE chunk_row_id=?",
        [chunk],
    )?;
    if w.prepare_cached(
        "SELECT 1
            FROM extraction_chunk
            WHERE scope_id=? AND group_id=? AND stage=? AND status='pending'",
    )?
    .exists(params![t.scope_id, group, t.stage.as_str()])?
    {
        return Ok(SaveLlmOutcome::Saved);
    }
    w.execute(
        "DELETE FROM llm_failure WHERE scope_id=? AND target_key=? AND stage=?",
        params![t.scope_id, t.target_key, t.stage.as_str()],
    )?;
    if t.stage == Stage::Plan
        && w.prepare_cached(
            "SELECT 1 FROM claim WHERE scope_id=? AND group_id=? AND known_from IS NULL",
        )?
        .exists(params![t.scope_id, group])?
    {
        w.execute(
            "UPDATE extraction_draft SET phase='contents' WHERE scope_id=? AND group_id=?",
            params![t.scope_id, group],
        )?;
        Ok(SaveLlmOutcome::Saved)
    } else {
        publish_group(w, t.scope_id, group, max)
    }
}
