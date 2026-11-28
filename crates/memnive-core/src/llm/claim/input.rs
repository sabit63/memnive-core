//! The model-facing input of a batch of Claim comparisons.

use super::super::{
    ReadView, markdown,
    validity::{self, ClaimValidity, serialize_position},
};
use crate::error::{Error, Result};
use crate::hash::FieldHasher;
use crate::ids::{ClaimId, ScopeId};
use crate::model::Position;
use rusqlite::params;
use serde::Serialize;
use std::fmt::Write;

/// The structured input for judgments from one source Claim.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(in crate::llm) struct ClaimInput {
    /// The Claim that might correct or withdraw the candidates.
    pub(in crate::llm) source: ComparedClaim,
    /// The candidates in publication, extraction chunk and within-chunk order.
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
    /// The full original Claim text.
    pub(in crate::llm) text: String,
    /// The stated position, if any.
    #[serde(serialize_with = "serialize_position")]
    pub(in crate::llm) position: Option<Position>,
    #[serde(flatten)]
    pub(in crate::llm) validity: ClaimValidity,
}

impl ClaimInput {
    pub(in crate::llm) fn markdown_prefix(&self) -> String {
        let mut out = String::from(markdown::TITLE);
        out.push_str("\n## source\n\n");
        self.source
            .validity
            .write_claim(&mut out, self.source.position, &self.source.text);
        out.push_str("\n## candidates\n");
        out
    }

    #[cfg(test)]
    pub(in crate::llm) fn markdown(&self) -> String {
        let mut out = self.markdown_prefix();
        for candidate in &self.candidates {
            candidate.write_markdown(&mut out);
        }
        out
    }
}

impl ClaimCandidate {
    pub(in crate::llm) fn write_markdown(&self, out: &mut String) {
        writeln!(out, "\n### {}\n", self.pair).expect("writing to a String cannot fail");
        self.claim
            .validity
            .write_claim(out, self.claim.position, &self.claim.text);
    }
}

pub(super) fn comparison(
    db: &ReadView<'_>,
    scope: ScopeId,
    at: i64,
    row: i64,
    record: &mut FieldHasher,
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
            text,
            position,
            validity: validity::load(db, scope, row, record)?,
        },
    ))
}
