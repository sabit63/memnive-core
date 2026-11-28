//! Records the prompt and generator used for an extraction response.

use super::{Ticket, prompt};
use crate::db::Writer;
use crate::error::Result;
use crate::ids::{GeneratorId, GroupId, ScopeId};
use crate::types::Stage;
use rusqlite::{OptionalExtension, params};

pub(crate) fn origin_row(
    writer: &Writer<'_>,
    stage: Stage,
    fingerprint: [u8; 32],
    generator: GeneratorId,
) -> Result<i64> {
    let fields = params![stage.as_str(), fingerprint, generator];
    let row = writer
        .prepare_cached(
            "SELECT row_id FROM llm_origin
             WHERE stage = ? AND prompt_fingerprint = ? AND generator_id = ?",
        )?
        .query_row(fields, |row| row.get(0))
        .optional()?;
    if let Some(row) = row {
        return Ok(row);
    }
    Ok(writer
        .prepare_cached(
            "INSERT INTO llm_origin(stage, prompt_fingerprint, generator_id)
             VALUES (?, ?, ?) RETURNING row_id",
        )?
        .query_row(fields, |row| row.get(0))?)
}

pub(super) fn record_extraction(
    writer: &Writer<'_>,
    ticket: &Ticket,
    group: GroupId,
    generator: GeneratorId,
) -> Result<()> {
    let origin = origin_row(
        writer,
        ticket.stage,
        prompt::for_stage(ticket.stage).fingerprint(),
        generator,
    )?;
    writer
        .prepare_cached(
            "INSERT INTO extraction_origin(scope_id, group_id, origin_row_id, draft_only) VALUES (?, ?, ?, ?)
             ON CONFLICT(scope_id, group_id, origin_row_id) DO UPDATE SET draft_only = 0
             WHERE extraction_origin.draft_only = 1 AND excluded.draft_only = 0",
        )?
        .execute(params![ticket.scope_id, group, origin, ticket.chunk.is_some()])?;
    Ok(())
}

/// Keeps the group's provisional origins when its round is published or forgotten.
pub(crate) fn retain_draft_origins(
    writer: &Writer<'_>,
    scope: ScopeId,
    group: GroupId,
) -> Result<()> {
    writer.execute(
        "UPDATE extraction_origin SET draft_only=0 WHERE scope_id=? AND group_id=? AND draft_only=1",
        params![scope, group],
    )?;
    Ok(())
}
