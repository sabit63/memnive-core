//! The model-facing input of a batch of Claim comparisons.

use super::super::ReadView;
use crate::error::{Error, Result};
use crate::ids::{ClaimId, ScopeId};
use crate::model::{Position, TimeAxis, TimeBound};
use chrono::{DateTime, SecondsFormat};
use rusqlite::{OptionalExtension, params};
use serde::{Serialize, Serializer};

/// The structured input for judgments from one source Claim.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(in crate::llm) struct ClaimInput {
    /// The Claim that might correct or withdraw the candidates.
    pub(in crate::llm) source: ComparedClaim,
    /// The candidates included in this request, oldest first.
    pub(in crate::llm) candidates: Vec<ClaimCandidate>,
}

/// One candidate and the ID the response uses for its comparison with the source.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(in crate::llm) struct ClaimCandidate {
    /// The call-local pair ID, starting with `p1`.
    pub(in crate::llm) pair: String,
    /// The Claim that might be corrected or withdrawn.
    pub(in crate::llm) claim: ComparedClaim,
}

/// A Claim and its validity bounds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::llm) struct ComparedClaim {
    /// The call-local Claim ID.
    pub(in crate::llm) id: String,
    /// The full original Claim text.
    pub(in crate::llm) text: String,
    /// The stated position, if any.
    #[serde(serialize_with = "serialize_position")]
    pub(in crate::llm) position: Option<Position>,
    /// The model-facing validity boundaries.
    pub(in crate::llm) valid_time: ClaimValidity,
}

/// Known dates, timestamps or unbounded sides of the Claim's validity period.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(in crate::llm) struct ClaimValidity {
    /// The inclusive start, or `None` if unknown.
    pub(in crate::llm) from: Option<String>,
    /// The exclusive end, or `None` if unknown.
    pub(in crate::llm) to: Option<String>,
}

fn serialize_position<S: Serializer>(
    position: &Option<Position>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    position.map(Position::as_str).serialize(serializer)
}

pub(super) fn comparison(
    db: &ReadView<'_>,
    scope: ScopeId,
    at: i64,
    row: i64,
    id: String,
) -> Result<(ClaimId, ComparedClaim)> {
    db.check()?;
    let (claim_id, text, position) = db
        .prepare_cached(
            "SELECT claim_id, text, position FROM claim
             WHERE row_id = ? AND scope_id = ? AND known_from <= ?",
        )?
        .query_row(params![row, scope, at], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get::<_, Option<String>>(2)?))
        })?;
    let position = position
        .as_deref()
        .map(|stored| Position::from_stored(stored).ok_or(Error::Corrupt("Claim position")))
        .transpose()?;
    Ok((
        claim_id,
        ComparedClaim {
            id,
            text,
            position,
            valid_time: ClaimValidity {
                from: boundary(db, scope, row, TimeAxis::ValidFrom)?,
                to: boundary(db, scope, row, TimeAxis::ValidTo)?,
            },
        },
    ))
}

fn boundary(db: &ReadView<'_>, scope: ScopeId, row: i64, axis: TimeAxis) -> Result<Option<String>> {
    let mut statement = db.prepare_cached(
        "SELECT t.kind, t.value, t.resolved_at, m.saved_time_zone
         FROM claim_time AS t
         LEFT JOIN claim_evidence AS e
           ON e.claim_row_id = t.claim_row_id AND e.position = t.basis_position
         LEFT JOIN memory_input AS m ON m.row_id = e.input_row_id AND m.scope_id = ?1
         WHERE t.claim_row_id = ?2 AND t.axis = ?3",
    )?;
    let bound = statement
        .query_row(params![scope, row, axis.as_str()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })
        .optional()?;
    Ok(bound.and_then(|(kind, value, resolved, zone)| {
        if kind == TimeBound::Unbounded.kind() {
            Some(kind)
        } else if let Some(value) = value {
            Some(match zone.filter(|_| value.len() == 10) {
                Some(zone) => format!("{value} ({zone})"),
                None => value,
            })
        } else {
            resolved
                .and_then(DateTime::from_timestamp_millis)
                .map(|date| date.to_rfc3339_opts(SecondsFormat::Millis, true))
        }
    }))
}
