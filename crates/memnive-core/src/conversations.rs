//! Reading visible utterances in conversation order.

mod cursor;

use cursor::{Key, Page};
use rusqlite::{OptionalExtension, params};

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet, hash_map::Entry};

use crate::db::{Reader, known_at, require_scope};
use crate::memory::{MEMORY_COLUMNS, memory_by_row, read_memory};
use crate::text::lexical::{RECENT_EXCERPT_LIMIT, excerpt};
use crate::types::checked_limit;
use crate::{
    Cancel, ConversationId, Core, EnvironmentId, Excerpt, InputId, Invalid, InvalidReason, Memory,
    MemoryAttributes, Result, ScopeId,
};

/// The Scopes and record time for the most recent conversations.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecentConversationsInput {
    /// The Scopes to read.
    pub scope_ids: Vec<ScopeId>,
    /// The Environments to include, or all Environments when absent.
    pub environment_ids: Option<Vec<EnvironmentId>>,
    /// The record time, defaulting to the time of the last write.
    pub known_at: Option<i64>,
    /// The most conversations to return (1 to 100, defaulting to 10).
    pub limit: Option<u32>,
    /// The previous page's [cursor](RecentConversationsOutput::next_cursor), if any.
    pub cursor: Option<String>,
}

/// An utterance shown at either end of a conversation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConversationMemory {
    /// The attributes of the original Memory.
    pub attributes: MemoryAttributes,
    /// A window from the beginning of its body.
    pub excerpt: Excerpt,
}

impl ConversationMemory {
    fn from_memory(memory: Memory) -> Self {
        Self {
            attributes: memory.attributes,
            excerpt: excerpt(&memory.body, None, RECENT_EXCERPT_LIMIT),
        }
    }
}

/// A conversation, identified by its Scope and its conversation ID together.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ScopedConversation {
    /// The Scope that holds the conversation.
    pub scope_id: ScopeId,
    /// The conversation within the Scope.
    pub conversation_id: ConversationId,
}

/// One conversation as visible at the requested record time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecentConversation {
    /// The Scope of the conversation.
    pub scope_id: ScopeId,
    /// The conversation within the Scope.
    pub conversation_id: ConversationId,
    /// The number of visible Memories.
    pub memories: u64,
    /// The earliest visible utterance.
    pub first: ConversationMemory,
    /// The latest visible utterance.
    pub last: ConversationMemory,
}

impl RecentConversation {
    /// The Scope and conversation ID pair, as used by [`crate::SearchInput::conversations`].
    #[must_use]
    pub const fn conversation(&self) -> ScopedConversation {
        ScopedConversation {
            scope_id: self.scope_id,
            conversation_id: self.conversation_id,
        }
    }
}

/// Conversations ordered by their last visible utterance, newest first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecentConversationsOutput {
    /// The conversations in the requested Scopes.
    pub conversations: Vec<RecentConversation>,
    /// The clamped record time used for the read.
    pub known_at: i64,
    /// Pass this as [cursor](RecentConversationsInput::cursor) to read the next page.
    /// Absent on the last page.
    pub next_cursor: Option<String>,
}

/// A Memory to read with its surrounding utterances.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConversationContextInput {
    /// The Scope of the anchor.
    pub scope_id: ScopeId,
    /// The anchor Memory.
    pub input_id: InputId,
    /// The most visible utterances to include before the anchor (0 to 50).
    pub before: u32,
    /// The most visible utterances to include after the anchor (0 to 50).
    pub after: u32,
    /// The record time, defaulting to the time of the last write.
    pub known_at: Option<i64>,
}

/// A window around one visible Memory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConversationContext {
    /// The conversation of the anchor, if given at save time.
    pub conversation_id: Option<ConversationId>,
    /// The full Memories, in conversation order.
    pub memories: Vec<Memory>,
    /// The index of the anchor in `memories`.
    pub anchor: usize,
    /// Whether an earlier visible utterance precedes this window.
    pub more_before: bool,
    /// Whether a later visible utterance follows this window.
    pub more_after: bool,
    /// The clamped record time used for the read.
    pub known_at: i64,
}

// Only probe for existence. Applying visibility filters here could scan the whole Scope.
const HAS_CONVERSATION_SQL: &str = "SELECT 1
    FROM memory_input INDEXED BY memory_input_by_conversation
    WHERE scope_id = ?1 AND conversation_id IS NOT NULL
    LIMIT 1";

// Seek by time within one Scope. Check the last visible row against the entire
// conversation so a previous page's older utterances cannot reintroduce it.
// Seek forward from each candidate, checking ties first so only the last
// visible row at a timestamp needs to look through later timestamps.
macro_rules! last_memories_sql {
    ($range:literal, $order:literal) => {
        concat!(
            "SELECT m.conversation_id, coalesce(m.occurred_at, m.saved_at) AS last_at, m.row_id
             FROM memory_input m INDEXED BY memory_input_by_time
             WHERE m.scope_id = ?1 ",
            $range,
            " AND (?3 IS NULL OR m.environment_id IN (SELECT unhex(value, '-') FROM json_each(?3)))
              AND m.conversation_id IS NOT NULL AND m.saved_at <= ?2
              AND NOT EXISTS (
                  SELECT 1 FROM memory_input c INDEXED BY memory_input_by_conversation
                  WHERE c.scope_id = ?1 AND c.conversation_id = m.conversation_id
                    AND coalesce(c.occurred_at, c.saved_at) = last_at AND c.row_id > m.row_id
                    AND c.saved_at <= ?2
                    AND (?3 IS NULL OR c.environment_id IN (SELECT unhex(value, '-') FROM json_each(?3))))
              AND NOT EXISTS (
                  SELECT 1 FROM memory_input c INDEXED BY memory_input_by_conversation
                  WHERE c.scope_id = ?1 AND c.conversation_id = m.conversation_id
                    AND coalesce(c.occurred_at, c.saved_at) > last_at
                    AND c.saved_at <= ?2
                    AND (?3 IS NULL OR c.environment_id IN (SELECT unhex(value, '-') FROM json_each(?3))))
             ORDER BY ",
            $order,
            " LIMIT ?4"
        )
    };
}

const LAST_MEMORIES_SQL: &str = last_memories_sql!("", "last_at DESC, m.row_id DESC");
// Separate ranges let SQLite seek straight to the row ID even for a large timestamp tie.
const LAST_MEMORIES_AT_SQL: &str =
    last_memories_sql!("AND last_at = ?5 AND m.row_id < ?6", "m.row_id DESC");
const LAST_MEMORIES_BEFORE_SQL: &str =
    last_memories_sql!("AND last_at < ?5", "last_at DESC, m.row_id DESC");

const RECENT_STATS_SQL: &str = "WITH visible AS NOT MATERIALIZED (
        SELECT row_id, coalesce(occurred_at, saved_at) AS at
        FROM memory_input INDEXED BY memory_input_by_conversation
        WHERE scope_id = ?1 AND conversation_id = ?2 AND saved_at <= ?3
          AND (?4 IS NULL OR environment_id IN (SELECT unhex(value, '-') FROM json_each(?4)))
    )
    SELECT row_id, (SELECT count(*) FROM visible) FROM visible ORDER BY at, row_id LIMIT 1";

fn recent_candidates(
    reader: &Reader<'_>,
    scope_id: ScopeId,
    known_at: i64,
    environments: Option<&str>,
    after: Option<Key>,
    take: u32,
) -> Result<Vec<(Key, ScopedConversation)>> {
    let read = |sql: &str, args: &[&dyn rusqlite::ToSql]| {
        crate::knowledge::collect(reader, sql, args, |row| {
            Ok((
                Key {
                    at: row.get(1)?,
                    row: row.get(2)?,
                },
                ScopedConversation {
                    scope_id,
                    conversation_id: row.get(0)?,
                },
            ))
        })
    };
    let Some(Key { at, row }) = after else {
        return read(
            LAST_MEMORIES_SQL,
            params![scope_id, known_at, environments, take],
        );
    };
    let mut candidates = read(
        LAST_MEMORIES_AT_SQL,
        params![scope_id, known_at, environments, take, at, row],
    )?;
    let remaining = take - candidates.len() as u32;
    if remaining > 0 {
        candidates.extend(read(
            LAST_MEMORIES_BEFORE_SQL,
            params![scope_id, known_at, environments, remaining, at],
        )?);
    }
    Ok(candidates)
}

#[derive(Clone, Copy)]
enum Side {
    Before,
    After,
}

#[derive(Clone, Copy)]
enum TimeRange {
    Same,
    Other,
}

impl Side {
    fn sql(self, range: TimeRange) -> String {
        let (op, order) = match self {
            Self::Before => ("<", "DESC"),
            Self::After => (">", "ASC"),
        };
        // Ordering only by row_id within a tie avoids a temporary sort.
        let bounds = match range {
            TimeRange::Same => format!("= ?4 AND row_id {op} ?5 ORDER BY row_id {order} LIMIT ?6"),
            TimeRange::Other => format!(
                "{op} ?4 ORDER BY coalesce(occurred_at, saved_at) {order}, row_id {order} LIMIT ?5"
            ),
        };
        format!(
            "SELECT {MEMORY_COLUMNS} FROM memory_input INDEXED BY memory_input_by_conversation
                 WHERE scope_id = ?1 AND conversation_id = ?2 AND saved_at <= ?3
                   AND coalesce(occurred_at, saved_at) {bounds}"
        )
    }
}

fn sorted_unique<T: Ord + Copy>(ids: &[T]) -> Vec<T> {
    let mut ids = ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    ids
}

impl Core {
    /// Lists conversations by their last visible utterance, with excerpts from both ends.
    /// Occurrence time (falling back to save time) and row ID both sort descending.
    /// To continue, pass `next_cursor` as [`RecentConversationsInput::cursor`] with
    /// the same Scopes and Environments. Repeat the original `known_at` (including
    /// omission) or pass the returned record time. The page size may change.
    /// If forgetting a last utterance makes its conversation appear again on a later
    /// page, deduplicate by `(scope_id, conversation_id)`. If a Scope is deleted
    /// during continuation, `UnknownScope` is returned; restart from the first page
    /// with the remaining Scopes and the returned `known_at`.
    ///
    /// # Errors
    /// Returns an error for unknown Scopes, invalid input, cancellation or a database failure.
    /// A continuation may fail with [`crate::Error::InvalidCursor`],
    /// [`crate::Error::KnownAtMismatch`] or [`crate::Error::CursorExpired`].
    pub fn recent_conversations(
        &self,
        input: &RecentConversationsInput,
        cancel: &Cancel,
    ) -> Result<RecentConversationsOutput> {
        cancel.check()?;
        if input.known_at.is_some_and(|at| at < 0) {
            return Err(Invalid::new("known_at", InvalidReason::OutOfRange).into());
        }
        let limit = checked_limit(input.limit.unwrap_or(10))?;
        let scopes = sorted_unique(&input.scope_ids);
        let ids = input.environment_ids.as_deref().map(sorted_unique);
        let environments = crate::environment::encode_filter(ids.as_deref(), cancel)?;
        let page = Page::new(
            &scopes,
            ids.as_deref(),
            input.known_at,
            input.cursor.as_deref(),
            cancel,
        )?;
        self.read(cancel, |reader| {
            let (known_at, restore_id) = page.snapshot(reader)?;
            // A deleted Scope can still have rows until the sweeper runs.
            for &scope in &scopes {
                reader.check()?;
                require_scope(reader, scope)?;
            }
            // No Scope can contribute more than one page and the lookahead row.
            let mut candidates = Vec::new();
            let mut probe = reader.prepare_cached(HAS_CONVERSATION_SQL)?;
            for &scope in &scopes {
                reader.check()?;
                if !probe.exists([scope])? {
                    continue;
                }
                candidates.extend(recent_candidates(
                    reader,
                    scope,
                    known_at,
                    environments.as_deref(),
                    page.after(),
                    limit + 1,
                )?);
            }
            candidates.sort_unstable_by_key(|(position, _)| Reverse(*position));
            let limit = limit as usize;
            let next_cursor = (candidates.len() > limit)
                .then(|| page.next(candidates[limit - 1].0, known_at, restore_id))
                .transpose()?;
            candidates.truncate(limit);

            let mut stats = reader.prepare_cached(RECENT_STATS_SQL)?;
            let mut conversations = Vec::with_capacity(candidates.len());
            for (position, conversation) in candidates {
                reader.check()?;
                let ScopedConversation {
                    scope_id,
                    conversation_id,
                } = conversation;
                let (first_row, memories) = stats.query_row(
                    params![scope_id, conversation_id, known_at, environments],
                    |row| Ok((row.get(0)?, row.get::<_, i64>(1)?.unsigned_abs())),
                )?;
                let first = ConversationMemory::from_memory(memory_by_row(reader, first_row)?);
                let last = if position.row == first_row {
                    first.clone()
                } else {
                    ConversationMemory::from_memory(memory_by_row(reader, position.row)?)
                };
                conversations.push(RecentConversation {
                    scope_id,
                    conversation_id,
                    memories,
                    first,
                    last,
                });
            }
            Ok(RecentConversationsOutput {
                conversations,
                known_at,
                next_cursor,
            })
        })
    }

    /// Reads the anchor and its immediate visible neighbours in the same Scope and conversation.
    /// A missing or invisible anchor gives `None`. An ungrouped anchor is returned alone.
    ///
    /// # Errors
    /// Returns an error for an unknown Scope, invalid input, cancellation or a database failure.
    pub fn conversation_context(
        &self,
        input: &ConversationContextInput,
        cancel: &Cancel,
    ) -> Result<Option<ConversationContext>> {
        cancel.check()?;
        validate_window(input)?;
        self.read(cancel, |reader| {
            require_scope(reader, input.scope_id)?;
            read_context(reader, input, known_at(reader, input.known_at)?)
        })
    }

    /// Reads conversation windows in input order from one snapshot.
    /// Each missing or invisible anchor gives `None` at its input position.
    ///
    /// # Errors
    /// Returns an error for an unknown Scope, invalid input, cancellation or a database failure.
    pub fn conversation_contexts(
        &self,
        inputs: &[ConversationContextInput],
        cancel: &Cancel,
    ) -> Result<Vec<Option<ConversationContext>>> {
        cancel.check()?;
        if inputs.is_empty() {
            return Ok(Vec::new());
        }
        for input in inputs {
            validate_window(input)?;
        }
        self.read(cancel, |reader| {
            let mut scopes = HashSet::new();
            let mut times = HashMap::new();
            let mut contexts = Vec::with_capacity(inputs.len());
            for input in inputs {
                reader.check()?;
                if scopes.insert(input.scope_id) {
                    require_scope(reader, input.scope_id)?;
                }
                let time = match times.entry(input.known_at) {
                    Entry::Occupied(entry) => *entry.get(),
                    Entry::Vacant(entry) => *entry.insert(known_at(reader, input.known_at)?),
                };
                contexts.push(read_context(reader, input, time)?);
            }
            Ok(contexts)
        })
    }
}

fn validate_window(input: &ConversationContextInput) -> Result<()> {
    for (field, count) in [("before", input.before), ("after", input.after)] {
        if count > 50 {
            return Err(Invalid::new(field, InvalidReason::OutOfRange).into());
        }
    }
    Ok(())
}

fn read_context(
    reader: &Reader<'_>,
    input: &ConversationContextInput,
    known_at: i64,
) -> Result<Option<ConversationContext>> {
    let anchor = reader
        .prepare_cached(&format!(
            "SELECT {MEMORY_COLUMNS}, row_id FROM memory_input
         WHERE scope_id = ? AND input_id = ? AND saved_at <= ?"
        ))?
        .query_row(params![input.scope_id, input.input_id, known_at], |row| {
            Ok((read_memory(row, input.scope_id)?, row.get::<_, i64>(9)?))
        })
        .optional()?;
    let Some((memory, row_id)) = anchor else {
        return Ok(None);
    };
    let conversation_id = memory.attributes.conversation_id;
    let at = memory
        .attributes
        .occurred_at
        .unwrap_or(memory.attributes.saved_at);
    let neighbours = |side: Side, limit: u32| -> Result<(Vec<Memory>, bool)> {
        let mut memories = Vec::new();
        if let Some(id) = conversation_id {
            for range in [TimeRange::Same, TimeRange::Other] {
                reader.check()?;
                // Even a full window needs one more probe to determine more_*.
                let take = limit + 1 - memories.len() as u32;
                let mut statement = reader.prepare_cached(&side.sql(range))?;
                let mut rows = match range {
                    TimeRange::Same => {
                        statement.query(params![input.scope_id, id, known_at, at, row_id, take])?
                    }
                    TimeRange::Other => {
                        statement.query(params![input.scope_id, id, known_at, at, take])?
                    }
                };
                while let Some(row) = rows.next()? {
                    reader.check()?;
                    if memories.len() == limit as usize {
                        return Ok((memories, true));
                    }
                    memories.push(read_memory(row, input.scope_id)?);
                }
            }
        }
        Ok((memories, false))
    };
    let (mut memories, more_before) = neighbours(Side::Before, input.before)?;
    memories.reverse();
    let anchor = memories.len();
    memories.push(memory);
    let (after, more_after) = neighbours(Side::After, input.after)?;
    memories.extend(after);
    Ok(Some(ConversationContext {
        conversation_id,
        memories,
        anchor,
        more_before,
        more_after,
        known_at,
    }))
}

#[cfg(test)]
mod tests;
