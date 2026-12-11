//! Pages of extraction groups in the order of their first Memory.

use super::AcceptedGenerators;
use super::outdated::OutdatedOrigins;
use crate::db::{Core, Reader, require_scope};
use crate::types::checked_limit;
use crate::{Cancel, EnvironmentId, GroupId, InputId, Result, ScopeId, Stage, TargetKey};
use rusqlite::{OptionalExtension, params};

// A conversation ID can equal the input ID of a standalone Memory.
macro_rules! first_memories_sql {
    ($range:literal, $order_and_limit:literal) => {
        concat!(
            "SELECT m.row_id, m.input_id, coalesce(m.conversation_id, m.input_id),
                    coalesce(m.occurred_at, m.saved_at) AS first_at, m.environment_id
             FROM memory_input m INDEXED BY memory_input_by_time
             WHERE m.scope_id = ?1 AND ",
            $range,
            " AND NOT EXISTS (
                 SELECT 1 FROM memory_input c INDEXED BY memory_input_by_conversation
                 WHERE c.scope_id = ?1 AND c.conversation_id = coalesce(m.conversation_id, m.input_id)
                   AND coalesce(c.occurred_at, c.saved_at) < first_at)
              AND NOT EXISTS (
                 SELECT 1 FROM memory_input c INDEXED BY memory_input_by_conversation
                 WHERE c.scope_id = ?1 AND c.conversation_id = coalesce(m.conversation_id, m.input_id)
                   AND coalesce(c.occurred_at, c.saved_at) = first_at AND c.row_id < m.row_id)
              AND NOT EXISTS (
                 SELECT 1 FROM memory_input s INDEXED BY sqlite_autoindex_memory_input_1
                 WHERE s.input_id = coalesce(m.conversation_id, m.input_id)
                   AND s.scope_id = ?1 AND s.conversation_id IS NULL
                   AND (coalesce(s.occurred_at, s.saved_at), s.row_id) < (first_at, m.row_id)) ",
            $order_and_limit
        )
    };
}

pub(super) const FIRST_MEMORIES_AT_SQL: &str = first_memories_sql!(
    "first_at = ?2 AND m.row_id > ?3",
    "ORDER BY m.row_id LIMIT ?4"
);
pub(super) const FIRST_MEMORIES_AFTER_SQL: &str =
    first_memories_sql!("first_at > ?2", "ORDER BY first_at, m.row_id LIMIT ?3");

pub(super) const GROUP_STATS_SQL: &str =
    "SELECT count(*), max(g.at), count(*) > count(d.input_row_id)
     FROM (
         SELECT row_id, coalesce(occurred_at, saved_at) AS at
         FROM memory_input INDEXED BY memory_input_by_conversation
         WHERE scope_id = ?1 AND conversation_id = ?2
         UNION ALL
         SELECT row_id, coalesce(occurred_at, saved_at) AS at
         FROM memory_input INDEXED BY sqlite_autoindex_memory_input_1
         WHERE scope_id = ?1 AND conversation_id IS NULL AND input_id = ?2
     ) g LEFT JOIN extraction_done d ON d.input_row_id = g.row_id";

// The earliest Memory of one group, by the same order as the pages.
const FIRST_MEMORY_OF_GROUP_SQL: &str = "SELECT g.input_id, g.at, g.environment_id
     FROM (
         SELECT row_id, input_id, coalesce(occurred_at, saved_at) AS at, environment_id
         FROM memory_input INDEXED BY memory_input_by_conversation
         WHERE scope_id = ?1 AND conversation_id = ?2
         UNION ALL
         SELECT row_id, input_id, coalesce(occurred_at, saved_at) AS at, environment_id
         FROM memory_input INDEXED BY sqlite_autoindex_memory_input_1
         WHERE scope_id = ?1 AND conversation_id IS NULL AND input_id = ?2
     ) g ORDER BY g.at, g.row_id LIMIT 1";

/// The current extraction state of the Memories in a conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ConversationExtraction {
    /// Every Memory has been processed, including extractions that produced no Claims.
    Done,
    /// An unprocessed Memory, extraction draft or section rebuild remains.
    Pending,
    /// A group or section has a failure mark. The stage is either [`Stage::Plan`] or
    /// [`Stage::Contents`], with Plan taking precedence.
    Failed(Stage),
}

/// One extraction group with at least one Memory in the requested Scope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConversationSummary {
    /// The conversation ID, or the input ID of a standalone Memory.
    pub group_id: GroupId,
    /// The Environment of the first Memory.
    pub environment_id: EnvironmentId,
    /// The earliest Memory, breaking ties by row ID.
    pub first_input_id: InputId,
    /// Earliest occurrence time (falling back to save time), in UTC Unix milliseconds.
    pub first_at: i64,
    /// Latest occurrence time (falling back to save time), in UTC Unix milliseconds.
    pub last_at: i64,
    /// Number of Memories in this group.
    pub memories: u64,
    /// Extraction state at the time of the read.
    pub extraction: ConversationExtraction,
    /// Whether any recorded extraction used an older prompt or an unaccepted generator.
    pub outdated: bool,
}

/// The exclusive position of a conversation's first Memory in time order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConversationPosition {
    first_at: i64,
    row_id: i64,
}

impl ConversationPosition {
    /// The time and row ID to carry between calls.
    #[must_use]
    pub const fn to_parts(self) -> (i64, i64) {
        (self.first_at, self.row_id)
    }

    /// Restores the time and row ID carried from an earlier call.
    #[must_use]
    pub const fn from_parts(first_at: i64, row_id: i64) -> Self {
        Self { first_at, row_id }
    }
}

/// A page of conversations in first-Memory order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConversationPage {
    /// Groups ordered by the time and row ID of their earliest Memory.
    pub conversations: Vec<ConversationSummary>,
    /// Pass this position to read the next page, if one exists.
    pub next: Option<ConversationPosition>,
}

impl Core {
    /// Lists conversations in order of their earliest Memory, using save time when occurrence time
    /// is absent. Includes groups still being extracted and compares their origins with `accepted`.
    ///
    /// # Errors
    /// - [`crate::Error::Invalid`] if the limit is outside 1–100 or an accepted list is empty.
    /// - [`crate::Error::UnknownScope`] for an unknown Scope.
    pub fn list_conversations(
        &self,
        scope_id: ScopeId,
        accepted: &AcceptedGenerators<'_>,
        limit: u32,
        after: Option<ConversationPosition>,
        cancel: &Cancel,
    ) -> Result<ConversationPage> {
        checked_limit(limit)?;
        let outdated = OutdatedOrigins::new(*accepted)?;
        let (at, row_id) = after.map_or((-1, 0), ConversationPosition::to_parts);
        self.read(cancel, |reader| {
            require_scope(reader, scope_id)?;
            let mut conversations = Vec::with_capacity(limit as usize);
            let mut last = None;
            let lookahead_limit = limit + 1;
            for (sql, args) in [
                (
                    FIRST_MEMORIES_AT_SQL,
                    params![scope_id, at, row_id, lookahead_limit],
                ),
                (
                    FIRST_MEMORIES_AFTER_SQL,
                    params![scope_id, at, lookahead_limit],
                ),
            ] {
                reader.check()?;
                let mut first = reader.prepare_cached(sql)?;
                let mut rows = first.query(args)?;
                while let Some(row) = rows.next()? {
                    reader.check()?;
                    if conversations.len() == limit as usize {
                        return Ok(ConversationPage {
                            conversations,
                            next: last,
                        });
                    }
                    let first_at = row.get(3)?;
                    conversations.push(summary(
                        reader,
                        scope_id,
                        &outdated,
                        FirstMemory {
                            group_id: row.get(2)?,
                            input_id: row.get(1)?,
                            at: first_at,
                            environment_id: row.get(4)?,
                        },
                    )?);
                    last = Some(ConversationPosition::from_parts(first_at, row.get(0)?));
                }
            }
            Ok(ConversationPage {
                conversations,
                next: None,
            })
        })
    }

    /// Reads the given conversations as [`Self::list_conversations`] reports them, in the order
    /// given. A group with no Memory in the Scope is left out.
    ///
    /// # Errors
    /// - [`crate::Error::Invalid`] if an accepted list is empty.
    /// - [`crate::Error::UnknownScope`] for an unknown Scope.
    pub fn conversation_summaries(
        &self,
        scope_id: ScopeId,
        accepted: &AcceptedGenerators<'_>,
        groups: &[GroupId],
        cancel: &Cancel,
    ) -> Result<Vec<ConversationSummary>> {
        let outdated = OutdatedOrigins::new(*accepted)?;
        self.read(cancel, |reader| {
            require_scope(reader, scope_id)?;
            let mut conversations = Vec::with_capacity(groups.len());
            for &group_id in groups {
                reader.check()?;
                let first = reader
                    .prepare_cached(FIRST_MEMORY_OF_GROUP_SQL)?
                    .query_row(params![scope_id, group_id], |row| {
                        Ok(FirstMemory {
                            group_id,
                            input_id: row.get(0)?,
                            at: row.get(1)?,
                            environment_id: row.get(2)?,
                        })
                    })
                    .optional()?;
                if let Some(first) = first {
                    conversations.push(summary(reader, scope_id, &outdated, first)?);
                }
            }
            Ok(conversations)
        })
    }
}

/// The earliest Memory of a group in the requested Scope.
#[derive(Clone, Copy)]
struct FirstMemory {
    group_id: GroupId,
    input_id: InputId,
    at: i64,
    environment_id: EnvironmentId,
}

fn summary(
    reader: &Reader<'_>,
    scope: ScopeId,
    outdated: &OutdatedOrigins<'_>,
    first: FirstMemory,
) -> Result<ConversationSummary> {
    let group_id = first.group_id;
    let (memories, last_at, pending) =
        reader
            .prepare_cached(GROUP_STATS_SQL)?
            .query_row(params![scope, group_id], |row| {
                Ok((
                    row.get::<_, i64>(0)?.unsigned_abs(),
                    row.get(1)?,
                    row.get(2)?,
                ))
            })?;
    Ok(ConversationSummary {
        group_id,
        environment_id: first.environment_id,
        first_input_id: first.input_id,
        first_at: first.at,
        last_at,
        memories,
        extraction: extraction_state(reader, scope, group_id, pending)?,
        outdated: outdated.group_is_outdated(reader, scope, group_id)?,
    })
}

fn extraction_state(
    reader: &Reader<'_>,
    scope: ScopeId,
    group: GroupId,
    pending_memory: bool,
) -> Result<ConversationExtraction> {
    let mut failed = reader.prepare_cached(
        "SELECT 1 FROM llm_failure WHERE stage = ? AND scope_id = ? AND target_key = ?",
    )?;
    for stage in [Stage::Plan, Stage::Contents] {
        if failed.exists(params![stage.as_str(), scope, TargetKey::of_group(group)])? {
            return Ok(ConversationExtraction::Failed(stage));
        }
    }
    let mut pending = pending_memory
        || reader
            .prepare_cached("SELECT 1 FROM extraction_draft WHERE scope_id = ? AND group_id = ?")?
            .exists(params![scope, group])?;
    let mut sections = reader.prepare_cached(
        "SELECT s.row_id, r.section_row_id IS NOT NULL FROM section s INDEXED BY section_by_group
         LEFT JOIN section_rebuild r ON r.section_row_id = s.row_id
         WHERE s.scope_id = ? AND s.group_id = ?",
    )?;
    let mut sections = sections.query(params![scope, group])?;
    while let Some(row) = sections.next()? {
        reader.check()?;
        let key = TargetKey::of_section(row.get(0)?);
        if failed.exists(params![Stage::Contents.as_str(), scope, key])? {
            return Ok(ConversationExtraction::Failed(Stage::Contents));
        }
        pending |= row.get::<_, bool>(1)?;
    }
    Ok(if pending {
        ConversationExtraction::Pending
    } else {
        ConversationExtraction::Done
    })
}
