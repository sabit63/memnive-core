//! Records the prompt and generator used for a saved response.

use super::prompt;
use crate::db::Writer;
use crate::error::Result;
use crate::ids::{GeneratorId, GroupId, ScopeId};
use crate::types::Stage;
use rusqlite::{OptionalExtension, params};

pub(super) fn current(writer: &Writer<'_>, stage: Stage, generator: GeneratorId) -> Result<i64> {
    origin_row(
        writer,
        stage,
        prompt::for_stage(stage).fingerprint(),
        generator,
    )
}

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
    scope: ScopeId,
    group: GroupId,
    stage: Stage,
    generator: GeneratorId,
) -> Result<()> {
    let origin = current(writer, stage, generator)?;
    writer
        .prepare_cached(
            "INSERT INTO extraction_origin(scope_id, group_id, origin_row_id) VALUES (?, ?, ?)
             ON CONFLICT(scope_id, group_id, origin_row_id) DO NOTHING",
        )?
        .execute(params![scope, group, origin])?;
    Ok(())
}
