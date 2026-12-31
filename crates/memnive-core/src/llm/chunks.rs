//! Extraction round creation, splitting and publication.
use super::{SaveLlmOutcome, Ticket, contents, extraction::publish_group, plan};
use crate::{GroupId, Result, Stage, db::Writer};
use rusqlite::{OptionalExtension, params};

pub(super) fn insert(w: &Writer<'_>, t: &Ticket, group: GroupId, index: u32) -> Result<i64> {
    Ok(w.query_row(
        "INSERT INTO extraction_chunk(scope_id, group_id, stage, chunk_index, status)
            VALUES (?,?,?,?,'pending')
            RETURNING chunk_row_id",
        params![t.scope_id, group, t.stage.as_str(), index],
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
}

pub(super) const ACTIVE_GROUP_REQUEST: &str =
    "SELECT 1 FROM llm_request WHERE scope_id=? AND target_key=?
     AND stage IN ('plan', 'contents') AND status='active'";

/// Stage-specific limits may differ even for the same model.
pub(super) fn ensure(w: &Writer<'_>, t: &Ticket, group: GroupId) -> Result<Split> {
    // The column is positive. Even the Markdown header exceeds one byte.
    let capacity = t.markdown_limit().max(1) as u32;
    let existing = w.query_row(
        "SELECT max_input_row_id, input_limit_bytes,
                EXISTS(SELECT 1 FROM extraction_chunk WHERE scope_id=?1 AND group_id=?2 AND stage=?3)
         FROM extraction_draft WHERE scope_id=?1 AND group_id=?2",
        params![t.scope_id, group, t.stage.as_str()],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, u32>(1)?, r.get::<_, bool>(2)?)),
    ).optional()?;
    if let Some((end, limit, split)) = existing {
        if split {
            if limit <= capacity {
                return Ok(Split::Ready);
            }
            // Older drafts stored the total budget. Check the actual pending inputs
            // before changing any boundaries, even when the stored limit is larger.
            if !resize(w, t, group, end)? {
                return Ok(Split::InUse);
            }
        } else {
            split_input(w, t, group, end, 0)?;
        }
        w.execute(
            "UPDATE extraction_draft SET input_limit_bytes=? WHERE scope_id=? AND group_id=?",
            params![capacity, t.scope_id, group],
        )?;
    } else {
        let end = w.query_row("SELECT max(row_id) FROM memory_input", [], |r| r.get(0))?;
        w.execute(
            "INSERT INTO extraction_draft(scope_id, group_id, max_input_row_id, phase, input_limit_bytes)
             VALUES (?,?,?,'plan',?)",
            params![t.scope_id, group, end, capacity],
        )?;
        split_input(w, t, group, end, 0)?;
    }
    Ok(Split::Ready)
}

fn split_input(w: &Writer<'_>, t: &Ticket, group: GroupId, end: i64, index: u32) -> Result<u32> {
    match t.stage {
        Stage::Plan => plan::split_round(w, t, group, end, index),
        Stage::Contents => contents::split_round(w, t, group, index),
        Stage::Entity => Err(crate::Error::Corrupt("extraction stage")),
    }
}

fn resize(w: &Writer<'_>, t: &Ticket, group: GroupId, end: i64) -> Result<bool> {
    let mut ticket = t.clone();
    let mut chunks = Vec::new();
    let mut select = w.prepare_cached(
        "SELECT chunk_row_id, chunk_index, status='pending' FROM extraction_chunk
         WHERE scope_id=? AND group_id=? AND stage=? ORDER BY chunk_index",
    )?;
    let mut rows = select.query(params![t.scope_id, group, t.stage.as_str()])?;
    while let Some(row) = rows.next()? {
        w.check()?;
        let id = row.get(0)?;
        let pending: bool = row.get(2)?;
        ticket.chunk = Some(id);
        let split = pending
            && super::rebuild(&super::ReadView::Writer(w), &ticket)?
                .ok_or(crate::Error::Corrupt("missing extraction chunk"))?
                .input
                .is_none();
        if chunks.is_empty() {
            if !split {
                continue;
            }
            if w.prepare_cached(ACTIVE_GROUP_REQUEST)?
                .exists(params![t.scope_id, t.target_key])?
            {
                return Ok(false);
            }
        }
        chunks.push((id, row.get::<_, u32>(1)?, pending, split));
    }
    let Some(&(_, mut next, ..)) = chunks.first() else {
        return Ok(true);
    };

    // Park the old indices beyond the u32 range until their replacements are
    // assigned in reading order. Completed chunks can occur anywhere in a batch.
    w.execute(
        "UPDATE extraction_chunk SET chunk_index=chunk_index+?
         WHERE scope_id=? AND group_id=? AND stage=? AND chunk_index>=?",
        params![
            i64::from(u32::MAX) + 1,
            t.scope_id,
            group,
            t.stage.as_str(),
            next
        ],
    )?;
    let mut moved = Vec::new();
    for (id, old, pending, split) in chunks {
        w.check()?;
        if split {
            ticket.chunk = Some(id);
            next = split_input(w, &ticket, group, end, next)?;
            w.execute("DELETE FROM extraction_chunk WHERE chunk_row_id=?", [id])?;
        } else {
            w.execute(
                "UPDATE extraction_chunk SET chunk_index=? WHERE chunk_row_id=?",
                params![next, id],
            )?;
            if t.stage == Stage::Plan && !pending && old != next {
                moved.push((old, next));
            }
            next += 1;
        }
    }
    // Splits only move later chunks to the right. Update their Claims right to left.
    for (old, new) in moved.into_iter().rev() {
        w.execute(
            "UPDATE claim SET chunk_index=? WHERE scope_id=? AND group_id=? AND known_from IS NULL AND chunk_index=?",
            params![new, t.scope_id, group, old],
        )?;
    }
    Ok(true)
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
