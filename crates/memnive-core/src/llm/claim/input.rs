//! The model-facing input of a single full Claim comparison.

use super::super::ReadView;
use super::Pair;
use crate::error::{Error, Result};
use crate::ids::{ClaimId, ScopeId};
use crate::model::{Position, TimeAxis, TimeBound};
use chrono::{DateTime, SecondsFormat};
use rusqlite::{OptionalExtension, params};
use serde::{Serialize, Serializer};

/// The structured input for a directed Claim judgment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ClaimInput {
    /// The single call-local pair ID.
    pub pair: &'static str,
    /// The Claim that might correct or withdraw the other.
    pub source: ComparedClaim,
    /// The Claim that might be corrected or withdrawn.
    pub candidate: ComparedClaim,
    /// The notes field of the model input, empty for a full comparison.
    pub notes: &'static str,
}

/// One of the two Claims and its validity bounds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComparedClaim {
    /// The call-local Claim ID.
    pub id: &'static str,
    /// The full original Claim text.
    pub text: String,
    /// Whether the text is complete. The core always sends the full Claim.
    pub complete: bool,
    /// The stated position, if any.
    #[serde(serialize_with = "serialize_position")]
    pub position: Option<Position>,
    /// The model-facing validity boundaries.
    pub valid_time: ClaimValidity,
}

/// Known dates, timestamps or unbounded sides of the Claim's validity period.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ClaimValidity {
    /// The inclusive start, or `None` if unknown.
    pub from: Option<String>,
    /// The exclusive end, or `None` if unknown.
    pub to: Option<String>,
}

fn serialize_position<S: Serializer>(
    position: &Option<Position>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    position.map(Position::as_str).serialize(serializer)
}

pub(super) fn load(
    db: &ReadView<'_>,
    scope: ScopeId,
    at: i64,
    pair: Pair,
) -> Result<Option<(ClaimInput, [ClaimId; 2])>> {
    let Some((source_id, source)) = comparison(db, scope, at, pair.first, "c1")? else {
        return Ok(None);
    };
    let Some((candidate_id, candidate)) = comparison(db, scope, at, pair.second, "c2")? else {
        return Ok(None);
    };
    Ok(Some((
        ClaimInput {
            pair: "p1",
            source,
            candidate,
            notes: "",
        },
        [source_id, candidate_id],
    )))
}

fn comparison(
    db: &ReadView<'_>,
    scope: ScopeId,
    at: i64,
    row: i64,
    id: &'static str,
) -> Result<Option<(ClaimId, ComparedClaim)>> {
    db.check()?;
    let Some((claim_id, text, position)) = db
        .prepare_cached(
            "SELECT claim_id, text, position FROM claim
             WHERE row_id = ? AND scope_id = ? AND known_from <= ?",
        )?
        .query_row(params![row, scope, at], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get::<_, Option<String>>(2)?))
        })
        .optional()?
    else {
        return Ok(None);
    };
    let position = position
        .as_deref()
        .map(|stored| Position::from_stored(stored).ok_or(Error::Corrupt("Claim position")))
        .transpose()?;
    Ok(Some((
        claim_id,
        ComparedClaim {
            id,
            text,
            complete: true,
            position,
            valid_time: ClaimValidity {
                from: boundary(db, scope, row, TimeAxis::ValidFrom)?,
                to: boundary(db, scope, row, TimeAxis::ValidTo)?,
            },
        },
    )))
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
