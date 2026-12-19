//! Reading visible utterances in conversation order.

use rusqlite::{OptionalExtension, params};

use std::collections::{HashMap, HashSet, hash_map::Entry};

use crate::db::{Reader, known_at, require_scope};
use crate::memory::{MEMORY_COLUMNS, memory_by_row, read_memory};
use crate::text::lexical::{RECENT_EXCERPT_LIMIT, excerpt};
use crate::types::checked_limit;
use crate::{
    Cancel, ConversationId, Core, EnvironmentId, Error, Excerpt, InputId, Invalid, InvalidReason,
    Memory, MemoryAttributes, Result, ScopeId,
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

// Only row IDs and ordering keys enter the window. Load bodies after LIMIT.
fn recent_sql(environments: bool) -> String {
    let filter = if environments {
        " AND environment_id IN (SELECT unhex(value, '-') FROM json_each(?4))"
    } else {
        ""
    };
    format!(
        "
    WITH utterances AS (
        SELECT scope_id, conversation_id, coalesce(occurred_at, saved_at) AS at, row_id,
               first_value(row_id) OVER conversation AS first_row,
               last_value(row_id) OVER conversation AS last_row,
               count(*) OVER conversation AS memories
        FROM memory_input INDEXED BY memory_input_by_conversation
        WHERE scope_id IN (SELECT unhex(value, '-') FROM json_each(?1)){filter}
          AND conversation_id IS NOT NULL AND saved_at <= ?2
        WINDOW conversation AS (
            PARTITION BY scope_id, conversation_id ORDER BY coalesce(occurred_at, saved_at), row_id
            ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING
        )
    )
    SELECT scope_id, conversation_id, memories, first_row, last_row FROM utterances
    WHERE row_id = last_row ORDER BY at DESC, last_row DESC LIMIT ?3"
    )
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
            let mut scopes = Vec::with_capacity(input.scope_ids.len());
            for &scope in &input.scope_ids {
                reader.check()?;
                require_scope(reader, scope)?;
                scopes.push(scope.to_string());
            }
            let known_at = known_at(reader, input.known_at)?;
            let scopes = serde_json::to_string(&scopes)
                .map_err(|_| Error::Corrupt("failed to encode conversation Scopes"))?;
            let mut statement = reader.prepare_cached(&recent_sql(environments.is_some()))?;
            let mut rows = if let Some(ids) = &environments {
                statement.query(params![scopes, known_at, limit, ids])?
            } else {
                statement.query(params![scopes, known_at, limit])?
            };
            let mut conversations = Vec::new();
            while let Some(row) = rows.next()? {
                reader.check()?;
                let first_row: i64 = row.get(3)?;
                let last_row: i64 = row.get(4)?;
                let first = ConversationMemory::from_memory(memory_by_row(reader, first_row)?);
                let last = if last_row == first_row {
                    first.clone()
                } else {
                    ConversationMemory::from_memory(memory_by_row(reader, last_row)?)
                };
                conversations.push(RecentConversation {
                    scope_id: row.get(0)?,
                    conversation_id: row.get(1)?,
                    memories: row.get::<_, i64>(2)?.unsigned_abs(),
                    first,
                    last,
                });
            }
            Ok(RecentConversationsOutput {
                conversations,
                known_at,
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
