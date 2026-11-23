//! The validity fields shared by Contents and Claim input.

use super::{ReadView, markdown};
use crate::error::{Error, Result};
use crate::hash::FieldHasher;
use crate::ids::{InputId, ScopeId};
use crate::model::{Position, TimeAxis, TimeBound};
use crate::time::bounds::local_time;
use rusqlite::params;
use serde::Serialize;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ClaimValidity {
    pub(super) valid_from: Option<String>,
    pub(super) valid_to: Option<String>,
}

impl ClaimValidity {
    pub(super) fn write_claim(&self, out: &mut String, position: Option<Position>, text: &str) {
        markdown::fields(
            out,
            &[
                ("position", position.map(Position::as_str)),
                ("validFrom", self.valid_from.as_deref()),
                ("validTo", self.valid_to.as_deref()),
            ],
        );
        out.push('\n');
        markdown::text(out, text);
    }
}

pub(super) fn load(
    db: &ReadView<'_>,
    scope: ScopeId,
    claim: i64,
    hash: &mut FieldHasher,
) -> Result<ClaimValidity> {
    let mut statement = db.prepare_cached(
        "SELECT t.axis, t.kind, t.value, t.basis_position, t.offset_days, t.resolved_at,
                m.input_id, m.saved_time_zone
         FROM claim_time AS t
         LEFT JOIN claim_evidence AS e
           ON e.claim_row_id = t.claim_row_id AND e.position = t.basis_position
         LEFT JOIN memory_input AS m ON m.row_id = e.input_row_id AND m.scope_id = ?1
         WHERE t.claim_row_id = ?2 AND t.axis IN (?3, ?4) ORDER BY t.axis",
    )?;
    let mut rows = statement.query(params![
        scope,
        claim,
        TimeAxis::ValidFrom.as_str(),
        TimeAxis::ValidTo.as_str()
    ])?;
    let mut validity = ClaimValidity::default();
    let mut record = FieldHasher::new("llm-claim-validity");
    while let Some(row) = rows.next()? {
        db.check()?;
        let axis: String = row.get(0)?;
        let kind: String = row.get(1)?;
        let value: Option<String> = row.get(2)?;
        let resolved_at: Option<i64> = row.get(5)?;
        let basis: Option<InputId> = row.get(6)?;
        let zone: Option<String> = row.get(7)?;
        // Different stored boundaries can produce the same date or null in Markdown.
        record
            .text(&axis)
            .text(&kind)
            .optional(value.as_deref().map(str::as_bytes))
            .optional_int(row.get(3)?)
            .optional_int(row.get(4)?)
            .optional_int(resolved_at)
            .optional(basis.as_ref().map(|id| id.as_bytes().as_slice()))
            .optional(zone.as_deref().map(str::as_bytes));

        let boundary = if kind == TimeBound::Unbounded.kind() {
            Some(kind)
        } else if let (Some(resolved_at), None) = (resolved_at, &value) {
            let zone = zone
                .as_deref()
                .ok_or(Error::Corrupt("Claim validity basis"))?;
            let local =
                local_time(resolved_at, zone).map_err(|_| Error::Corrupt("Claim validity date"))?;
            Some(local.date().format("%Y-%m-%d").to_string())
        } else {
            value
        };
        if axis == TimeAxis::ValidFrom.as_str() {
            validity.valid_from = boundary;
        } else {
            validity.valid_to = boundary;
        }
    }
    hash.bytes(&record.finish());
    Ok(validity)
}

pub(super) fn serialize_position<S: serde::Serializer>(
    position: &Option<Position>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    position.map(Position::as_str).serialize(serializer)
}
