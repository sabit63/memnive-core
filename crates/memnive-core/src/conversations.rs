//! Reading visible utterances in conversation order.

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
    /// The previous page's [next position](RecentConversationsOutput::next), if any.
    pub after: Option<RecentConversationPosition>,
}

/// The exclusive position of a conversation's last visible Memory, newest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecentConversationPosition {
    last_at: i64,
    row_id: i64,
}

impl RecentConversationPosition {
    /// The occurrence time (or save time) and row ID to carry between calls.
    #[must_use]
    pub const fn to_parts(self) -> (i64, i64) {
        (self.last_at, self.row_id)
    }

    /// Restores the time and row ID carried from an earlier call.
    #[must_use]
    pub const fn from_parts(last_at: i64, row_id: i64) -> Self {
        Self { last_at, row_id }
    }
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
    /// Pass this position as [after](RecentConversationsInput::after) to read the next page.
    /// Absent on the last page.
    pub next: Option<RecentConversationPosition>,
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
    after: Option<RecentConversationPosition>,
    take: u32,
) -> Result<Vec<(RecentConversationPosition, ScopedConversation)>> {
    let read = |sql: &str, args: &[&dyn rusqlite::ToSql]| {
        crate::knowledge::collect(reader, sql, args, |row| {
            Ok((
                RecentConversationPosition::from_parts(row.get(1)?, row.get(2)?),
                ScopedConversation {
                    scope_id,
                    conversation_id: row.get(0)?,
                },
            ))
        })
    };
    let Some(after) = after else {
        return read(
            LAST_MEMORIES_SQL,
            params![scope_id, known_at, environments, take],
        );
    };
    let (at, row_id) = after.to_parts();
    let mut candidates = read(
        LAST_MEMORIES_AT_SQL,
        params![scope_id, known_at, environments, take, at, row_id],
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

impl Side {
    fn sql(self) -> String {
        let (op, order) = match self {
            Self::Before => ("<", "DESC"),
            Self::After => (">", "ASC"),
        };
        // The scalar bound lets SQLite seek on the expression index. The
        // tuple bound then resolves equal timestamps on either side of the anchor.
        format!(
            "SELECT {MEMORY_COLUMNS} FROM memory_input INDEXED BY memory_input_by_conversation
                 WHERE scope_id = ?1 AND conversation_id = ?2 AND saved_at <= ?3
                   AND coalesce(occurred_at, saved_at) {op}= ?4
                   AND (coalesce(occurred_at, saved_at), row_id) {op} (?4, ?5)
                 ORDER BY coalesce(occurred_at, saved_at) {order}, row_id {order} LIMIT ?6"
        )
    }
}

impl Core {
    /// Lists conversations by their last visible utterance, with excerpts from both ends.
    /// Occurrence time (falling back to save time) and row ID both sort descending.
    /// To continue, keep the same Scopes and Environments and pass the returned
    /// `known_at` and `next` as [`RecentConversationsInput::known_at`] and [`RecentConversationsInput::after`].
    ///
    /// # Errors
    /// Returns an error for unknown Scopes, invalid input, cancellation or a database failure.
    pub fn recent_conversations(
        &self,
        input: &RecentConversationsInput,
        cancel: &Cancel,
    ) -> Result<RecentConversationsOutput> {
        cancel.check()?;
        let limit = checked_limit(input.limit.unwrap_or(10))?;
        let environments =
            crate::environment::encode_filter(input.environment_ids.as_deref(), cancel)?;
        self.read(cancel, |reader| {
            let mut scopes = HashSet::new();
            for &scope in &input.scope_ids {
                reader.check()?;
                if scopes.insert(scope) {
                    require_scope(reader, scope)?;
                }
            }
            let known_at = known_at(reader, input.known_at)?;
            // No Scope can contribute more than one page and the lookahead row.
            let mut candidates = Vec::new();
            for scope in scopes {
                reader.check()?;
                candidates.extend(recent_candidates(
                    reader,
                    scope,
                    known_at,
                    environments.as_deref(),
                    input.after,
                    limit + 1,
                )?);
            }
            candidates.sort_unstable_by_key(|(position, _)| Reverse(position.to_parts()));
            let limit = limit as usize;
            let next = (candidates.len() > limit).then(|| candidates[limit - 1].0);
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
                let last = if position.row_id == first_row {
                    first.clone()
                } else {
                    ConversationMemory::from_memory(memory_by_row(reader, position.row_id)?)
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
                next,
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
            let mut statement = reader.prepare_cached(&side.sql())?;
            let mut rows =
                statement.query(params![input.scope_id, id, known_at, at, row_id, limit + 1])?;
            while let Some(row) = rows.next()? {
                reader.check()?;
                if memories.len() == limit as usize {
                    return Ok((memories, true));
                }
                memories.push(read_memory(row, input.scope_id)?);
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
