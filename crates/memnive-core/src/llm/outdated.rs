//! Lists and rebuilds extraction groups with an outdated prompt or generator.

use super::prompt;
use crate::cancel::Cancel;
use crate::db::{Core, Reader, require_scope};
use crate::delete::rebuild_group;
use crate::error::{Error, Invalid, InvalidReason, Result};
use crate::ids::{GeneratorId, GroupId, ScopeId};
use crate::types::{LIMIT_RANGE, Stage};
use rusqlite::{Row, params};
use std::collections::HashSet;

// Scan the small table in row ID order.
pub(super) const ORIGINS_SQL: &str = "SELECT row_id, stage, prompt_fingerprint, generator_id
    FROM llm_origin NOT INDEXED ORDER BY row_id";

pub(super) const GROUPS_SQL: &str = "SELECT group_id
    FROM extraction_origin INDEXED BY extraction_origin_by_origin
    WHERE origin_row_id = ? AND scope_id = ? ORDER BY group_id";

// Start with the group's origins by primary key, then look up each origin by row ID.
pub(super) const GROUP_ORIGINS_SQL: &str =
    "SELECT llm_origin.row_id, llm_origin.stage, llm_origin.prompt_fingerprint, llm_origin.generator_id
    FROM extraction_origin CROSS JOIN llm_origin ON llm_origin.row_id = extraction_origin.origin_row_id
    WHERE extraction_origin.scope_id = ? AND extraction_origin.group_id = ?";

/// The generators the caller accepts for each extraction stage, including fallbacks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AcceptedGenerators<'a> {
    /// Accepted generators for `plan`. `None` compares only the prompt.
    pub plan: Option<&'a [GeneratorId]>,
    /// Accepted generators for `contents`. `None` compares only the prompt.
    pub contents: Option<&'a [GeneratorId]>,
}

pub(super) struct OutdatedOrigins<'a> {
    plan: [u8; 32],
    contents: [u8; 32],
    accepted: AcceptedGenerators<'a>,
}

impl<'a> OutdatedOrigins<'a> {
    pub(super) fn new(accepted: AcceptedGenerators<'a>) -> Result<Self> {
        if [accepted.plan, accepted.contents]
            .into_iter()
            .flatten()
            .any(<[_]>::is_empty)
        {
            return Err(Invalid::new("accepted", InvalidReason::Empty).into());
        }
        Ok(Self {
            plan: prompt::for_stage(Stage::Plan).fingerprint(),
            contents: prompt::for_stage(Stage::Contents).fingerprint(),
            accepted,
        })
    }

    pub(super) fn group_is_outdated(
        &self,
        reader: &Reader<'_>,
        scope: ScopeId,
        group: GroupId,
    ) -> Result<bool> {
        let mut statement = reader.prepare_cached(GROUP_ORIGINS_SQL)?;
        let mut origins = statement.query(params![scope, group])?;
        while let Some(origin) = origins.next()? {
            reader.check()?;
            if self.is_outdated(origin)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn is_outdated(&self, origin: &Row<'_>) -> Result<bool> {
        let stage: String = origin.get(1)?;
        let (current, accepted) = match Stage::from_stored(&stage) {
            Some(Stage::Plan) => (self.plan, self.accepted.plan),
            Some(Stage::Contents) => (self.contents, self.accepted.contents),
            _ => return Err(Error::Corrupt("extraction origin stage")),
        };
        let fingerprint: [u8; 32] = origin.get(2)?;
        let generator: GeneratorId = origin.get(3)?;
        Ok(fingerprint != current || accepted.is_some_and(|ids| !ids.contains(&generator)))
    }
}

impl Core {
    /// Lists up to `limit` conversations extracted with an older prompt or an unaccepted generator.
    ///
    /// Includes extraction in progress. Pass results to [`Self::rebuild_outdated_conversation`].
    /// Groups are returned in the order of their first outdated origin, then by group ID.
    ///
    /// # Errors
    /// - [`Error::Invalid`] if the limit is outside 1–100 or an accepted list is empty.
    /// - [`Error::UnknownScope`] for an unknown Scope.
    pub fn list_outdated_conversations(
        &self,
        scope_id: ScopeId,
        accepted: &AcceptedGenerators<'_>,
        limit: u32,
        cancel: &Cancel,
    ) -> Result<Vec<GroupId>> {
        if !LIMIT_RANGE.contains(&limit) {
            return Err(Invalid::new("limit", InvalidReason::OutOfRange).into());
        }
        let outdated = OutdatedOrigins::new(*accepted)?;
        let limit = limit as usize;
        self.read(cancel, |reader| {
            require_scope(reader, scope_id)?;
            let mut origins = reader.prepare_cached(ORIGINS_SQL)?;
            let mut origins = origins.query([])?;
            let mut groups = reader.prepare_cached(GROUPS_SQL)?;
            let mut seen = HashSet::with_capacity(limit);
            let mut result = Vec::with_capacity(limit);
            while let Some(origin) = origins.next()? {
                reader.check()?;
                if !outdated.is_outdated(origin)? {
                    continue;
                }
                let row_id: i64 = origin.get(0)?;
                let mut rows = groups.query(params![row_id, scope_id])?;
                while let Some(row) = rows.next()? {
                    reader.check()?;
                    let group = row.get(0)?;
                    if seen.insert(group) {
                        result.push(group);
                        if result.len() == limit {
                            return Ok(result);
                        }
                    }
                }
            }
            Ok(result)
        })
    }

    /// Rebuilds a conversation if it still has an outdated extraction origin.
    ///
    /// Pass a group from [`Self::list_outdated_conversations`] with the same `accepted` settings.
    /// The check and rebuild run in one write transaction. Returns the number of published Topics
    /// deleted. Returns `None` without changing anything if the group is no longer outdated,
    /// for example when it was rebuilt since the listing or has never been extracted.
    ///
    /// # Errors
    /// - [`Error::Invalid`] if an accepted list is empty.
    /// - [`Error::UnknownScope`] for an unknown Scope.
    pub fn rebuild_outdated_conversation(
        &self,
        scope_id: ScopeId,
        group_id: GroupId,
        accepted: &AcceptedGenerators<'_>,
        cancel: &Cancel,
    ) -> Result<Option<u64>> {
        let outdated = OutdatedOrigins::new(*accepted)?;
        self.write(cancel, |writer| {
            require_scope(writer, scope_id)?;
            if outdated.group_is_outdated(&writer.reader(), scope_id, group_id)? {
                return rebuild_group(writer, scope_id, group_id).map(Some);
            }
            Ok(None)
        })
    }
}
