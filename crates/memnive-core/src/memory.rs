//! Saving, reading and exporting Memories.

use crate::cancel::Cancel;
use crate::db::{Core, Reader, Writer, require_scope, scope_exists};
use crate::error::{Error, Invalid, InvalidReason, Result};
use crate::hash::{FieldHasher, sha256};
use crate::ids::{ConversationId, EnvironmentId, InputId, ScopeId};
use crate::model::MemoryAttributes;
use crate::text::{index::index_memory, validate_text};
use crate::time::zone::system_time_zone;
use crate::types::checked_limit;
use rusqlite::{OptionalExtension, Row, params, params_from_iter};
use std::cell::OnceCell;

/// Walks the row IDs from the position and stops at the page's last row, so
/// a whole export reads the table once. Through a `scope_id` index, every
/// page would sort all the Scope's remaining rows. An index on `scope_id`
/// alone would serve this order, but other reads of `memory_input` would
/// then pick it over the time-ordered indexes.
const EXPORT_MEMORIES_SQL: &str = "SELECT input_id, owner, occurred_at, saved_at, saved_time_zone, \
     source_tag, conversation_id, body, environment_id, row_id FROM memory_input NOT INDEXED \
     WHERE scope_id = ? AND row_id > ? ORDER BY row_id LIMIT ?";

/// Maximum number of raw keys accepted by [`Core::dedupe_scopes`] per call.
pub const MAX_DEDUPE_KEYS: usize = 1000;

/// One input to save. Only `scope_id`, `environment_id` and `body` are required.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveInput {
    /// The Scope to save into.
    pub scope_id: ScopeId,
    /// The registered Environment of the input.
    pub environment_id: EnvironmentId,
    /// The IANA time zone, defaulting to the system zone.
    pub time_zone: Option<String>,
    /// The display name of the speaker (1 to 128 scalars).
    pub speaker: Option<String>,
    /// The text as given (1 to 1,048,576 scalars); never split or changed.
    pub body: String,
    /// When it was said, in UTC Unix milliseconds (0 or later).
    pub occurred_at: Option<i64>,
    /// Where the record came from (1 to 500 scalars).
    pub source_tag: Option<String>,
    /// The conversation it belongs to; groups Memories for extraction.
    pub conversation_id: Option<ConversationId>,
    /// A key that makes a resend return the first input ID.
    pub dedupe_key: Option<Vec<u8>>,
}

/// What `save_many` did with one input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveManyOutcome {
    /// Saved under a new input ID.
    Saved(InputId),
    /// The dedupe key and content match an earlier input.
    Duplicate(InputId),
    /// The dedupe key exists with different content.
    Conflict,
    /// A field is out of range; `save` would refuse it.
    Invalid(Invalid),
}

/// A Memory with its whole body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Memory {
    /// The Scope it was read from.
    pub scope_id: ScopeId,
    /// Everything but the body.
    pub attributes: MemoryAttributes,
    /// The body exactly as saved.
    pub body: String,
}

/// A Memory as it is exported, with every attribute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportedMemory {
    /// Everything but the body.
    pub attributes: MemoryAttributes,
    /// The body exactly as saved.
    pub body: String,
}

/// The exclusive row position after which an export continues.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExportPosition(pub(crate) i64);

impl ExportPosition {
    /// The value to carry between calls.
    #[must_use]
    pub const fn to_i64(self) -> i64 {
        self.0
    }

    /// A position carried from an earlier call.
    #[must_use]
    pub const fn from_i64(value: i64) -> Self {
        Self(value)
    }
}

/// One page of an export.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportPage {
    /// The Memories, in the order they were saved.
    pub memories: Vec<ExportedMemory>,
    /// Where the next page starts, if there is one.
    pub next: Option<ExportPosition>,
}

impl Core {
    /// Saves one input and returns its input ID after the commit.
    ///
    /// With a dedupe key that already exists in the Scope with the same
    /// content, nothing is saved and the first input ID is returned.
    ///
    /// # Errors
    /// - [`crate::Error::UnknownScope`] for an unknown Scope.
    /// - [`crate::Error::Invalid`] for invalid fields, an unknown Environment, or a reserved conversation ID.
    /// - [`crate::Error::Conflict`] if the dedupe key exists with other content.
    pub fn save(&self, input: &SaveInput, cancel: &Cancel) -> Result<InputId> {
        self.save_single(input, Observed::AsGiven, DedupeConversation::Exact, cancel)
    }

    /// Saves one input as [`Self::save`] does, taking the saved time as its
    /// `occurred_at` when the input gives none.
    ///
    /// The content compared for a dedupe key leaves that time out, so a resend
    /// returns the first input ID.
    ///
    /// # Errors
    /// As [`Self::save`].
    pub fn save_observed_now(&self, input: &SaveInput, cancel: &Cancel) -> Result<InputId> {
        self.save_single(
            input,
            Observed::WhenSaved,
            DedupeConversation::Exact,
            cancel,
        )
    }

    /// Saves as [`Self::save_observed_now`] does. If the dedupe key already
    /// exists in the Scope, compares the content hash using the stored
    /// conversation ID (including `NULL`), returns the original [`InputId`],
    /// and leaves the stored conversation unchanged. Other changed fields
    /// (body, speaker, source tag, or explicit/omitted `occurred_at`) still
    /// return [`crate::Error::Conflict`].
    ///
    /// Callers must supply keys unique within the Scope without relying on the
    /// conversation ID to distinguish distinct inputs; a difference in
    /// conversation ID alone is not reported as a conflict. If a follow-up
    /// save needs the adopted conversation ID, read it back with [`Self::get`].
    /// Incoming conversation IDs are still checked against reserved input IDs
    /// before deduplication. Forgetting the input or clearing the Scope
    /// removes the key, so a later retry saves anew.
    ///
    /// # Errors
    /// As [`Self::save_observed_now`].
    pub fn save_observed_now_reusing_conversation(
        &self,
        input: &SaveInput,
        cancel: &Cancel,
    ) -> Result<InputId> {
        self.save_single(
            input,
            Observed::WhenSaved,
            DedupeConversation::ReuseStored,
            cancel,
        )
    }

    fn save_single(
        &self,
        input: &SaveInput,
        observed: Observed,
        dedupe: DedupeConversation,
        cancel: &Cancel,
    ) -> Result<InputId> {
        let zone = OnceCell::new();
        self.write(cancel, |writer| {
            match save_one(writer, input, observed, dedupe, &zone)? {
                SaveManyOutcome::Saved(id) | SaveManyOutcome::Duplicate(id) => Ok(id),
                SaveManyOutcome::Conflict => Err(Error::Conflict),
                SaveManyOutcome::Invalid(invalid) if invalid == UNKNOWN_SCOPE => {
                    Err(Error::UnknownScope)
                }
                SaveManyOutcome::Invalid(invalid) => Err(invalid.into()),
            }
        })
    }

    /// Saves many inputs in one transaction, skipping the ones that are
    /// duplicates, conflicts or invalid.
    ///
    /// An input with an unknown Scope is skipped as invalid, like any other
    /// input `save` would refuse.
    ///
    /// # Errors
    /// Returns an error only when the whole call fails; nothing is saved then.
    pub fn save_many(&self, inputs: &[SaveInput], cancel: &Cancel) -> Result<Vec<SaveManyOutcome>> {
        // One lookup for the batch: every input is saved at the same moment.
        let zone = OnceCell::new();
        self.write(cancel, |writer| {
            let mut outcomes = Vec::with_capacity(inputs.len());
            for input in inputs {
                writer.check()?;
                outcomes.push(save_one(
                    writer,
                    input,
                    Observed::AsGiven,
                    DedupeConversation::Exact,
                    &zone,
                )?);
            }
            Ok(outcomes)
        })
    }

    /// Returns the live Scopes holding each raw dedupe key, hashed as in [`Self::save`].
    /// Results follow the input order, with matching Scope IDs in ascending order.
    ///
    /// # Errors
    /// Returns [`Error::Invalid`] for more than [`MAX_DEDUPE_KEYS`] keys,
    /// [`Error::Cancelled`] if the read is cancelled, or an error for a database
    /// failure.
    pub fn dedupe_scopes<K: AsRef<[u8]>>(
        &self,
        keys: &[K],
        cancel: &Cancel,
    ) -> Result<Vec<Vec<ScopeId>>> {
        if keys.len() > MAX_DEDUPE_KEYS {
            return Err(Invalid::new("keys", InvalidReason::TooLong).into());
        }
        // A deletion can repeat the read. Resolve caller-provided keys once, before leasing a reader.
        let mut hashes = Vec::with_capacity(keys.len());
        for key in keys {
            cancel.check()?;
            hashes.push(sha256(key.as_ref()));
        }
        self.read(cancel, |reader| {
            let mut statement = reader.prepare_cached(
                "SELECT s.scope_id FROM scope AS s CROSS JOIN memory_input AS m
                 ON m.scope_id = s.scope_id AND m.dedupe_key = ?
                 WHERE s.name IS NOT NULL ORDER BY s.scope_id",
            )?;
            let mut matches = Vec::with_capacity(hashes.len());
            for hash in &hashes {
                reader.check()?;
                let mut rows = statement.query([hash])?;
                let mut scopes = Vec::new();
                while let Some(row) = rows.next()? {
                    reader.check()?;
                    scopes.push(row.get(0)?);
                }
                matches.push(scopes);
            }
            Ok(matches)
        })
    }

    /// Reads one Memory with its whole body. A Memory in another Scope and a
    /// Memory that does not exist both give `None`.
    ///
    /// # Errors
    /// Returns [`crate::Error::UnknownScope`] for an unknown Scope.
    pub fn get(
        &self,
        scope_id: ScopeId,
        input_id: InputId,
        cancel: &Cancel,
    ) -> Result<Option<Memory>> {
        self.read(cancel, |reader| {
            require_scope(reader, scope_id)?;
            Ok(reader
                .prepare_cached(&format!(
                    "SELECT {MEMORY_COLUMNS} FROM memory_input WHERE scope_id = ? AND input_id = ?"
                ))?
                .query_row(params![scope_id, input_id], |row| {
                    read_memory(row, scope_id)
                })
                .optional()?)
        })
    }

    /// Reads each requested Memory once in one snapshot, in unspecified order.
    /// Missing IDs and Memories in other Scopes are omitted.
    ///
    /// # Errors
    /// Returns [`Error::UnknownScope`] even for an empty list if the Scope is
    /// unknown, or an error on cancellation or database failure.
    pub fn get_many(
        &self,
        scope_id: ScopeId,
        input_ids: &[InputId],
        cancel: &Cancel,
    ) -> Result<Vec<Memory>> {
        // Leave room for the Scope binding even with SQLite's older 999-variable limit.
        const CHUNK_SIZE: usize = 500;

        self.read(cancel, |reader| {
            require_scope(reader, scope_id)?;
            if input_ids.is_empty() {
                return Ok(Vec::new());
            }
            let mut ids = input_ids.to_vec();
            ids.sort_unstable();
            ids.dedup();
            let mut memories = Vec::new();
            for chunk in ids.chunks(CHUNK_SIZE) {
                reader.check()?;
                let placeholders = "?,".repeat(chunk.len() - 1);
                let mut statement = reader.prepare_cached(&format!(
                    "SELECT {MEMORY_COLUMNS} FROM memory_input
                     WHERE scope_id = ? AND input_id IN ({placeholders}?)"
                ))?;
                let bindings =
                    std::iter::once(scope_id.as_bytes()).chain(chunk.iter().map(InputId::as_bytes));
                let mut rows = statement.query(params_from_iter(bindings))?;
                while let Some(row) = rows.next()? {
                    reader.check()?;
                    memories.push(read_memory(row, scope_id)?);
                }
            }
            Ok(memories)
        })
    }

    /// Reads the Memories of a Scope page by page, in the order they were
    /// saved, with every attribute and the whole body.
    ///
    /// # Errors
    /// Returns [`crate::Error::UnknownScope`] for an unknown Scope or
    /// [`crate::Error::Invalid`] if the limit is outside 1 through 100.
    pub fn export_memories(
        &self,
        scope_id: ScopeId,
        limit: u32,
        after: Option<ExportPosition>,
        cancel: &Cancel,
    ) -> Result<ExportPage> {
        checked_limit(limit)?;
        self.read(cancel, |reader| {
            require_scope(reader, scope_id)?;
            let mut statement = reader.prepare_cached(EXPORT_MEMORIES_SQL)?;
            let mut last = after.map_or(0, ExportPosition::to_i64);
            let mut rows = statement.query(params![scope_id, last, i64::from(limit) + 1])?;
            let mut memories = Vec::new();
            while let Some(row) = rows.next()? {
                reader.check()?;
                if memories.len() == limit as usize {
                    return Ok(ExportPage {
                        memories,
                        next: Some(ExportPosition(last)),
                    });
                }
                let memory = read_memory(row, scope_id)?;
                memories.push(ExportedMemory {
                    attributes: memory.attributes,
                    body: memory.body,
                });
                last = row.get(9)?;
            }
            Ok(ExportPage {
                memories,
                next: None,
            })
        })
    }
}

/// How `save_many` reports an input whose Scope the database does not know.
const UNKNOWN_SCOPE: Invalid = Invalid::new("scope_id", InvalidReason::Unknown);

pub(crate) const MEMORY_COLUMNS: &str = "input_id, owner, occurred_at, saved_at, saved_time_zone, source_tag, conversation_id, body, environment_id";

pub(crate) fn memory_by_row(reader: &Reader<'_>, row_id: i64) -> Result<Memory> {
    Ok(reader
        .prepare_cached(&format!(
            "SELECT {MEMORY_COLUMNS}, scope_id FROM memory_input WHERE row_id = ?"
        ))?
        .query_row([row_id], |row| read_memory(row, row.get(9)?))?)
}

pub(crate) fn read_memory(row: &Row<'_>, scope_id: ScopeId) -> rusqlite::Result<Memory> {
    let attributes = MemoryAttributes {
        environment_id: row.get(8)?,
        input_id: row.get(0)?,
        speaker: row.get(1)?,
        occurred_at: row.get(2)?,
        saved_at: row.get(3)?,
        saved_time_zone: row.get(4)?,
        source_tag: row.get(5)?,
        conversation_id: row.get(6)?,
    };
    Ok(Memory {
        scope_id,
        attributes,
        body: row.get(7)?,
    })
}

fn validate_input(input: &SaveInput) -> std::result::Result<(), Invalid> {
    validate_text("body", &input.body, 1_048_576)?;
    if let Some(speaker) = &input.speaker {
        validate_text("speaker", speaker, 128)?;
    }
    if let Some(source_tag) = &input.source_tag {
        validate_text("source_tag", source_tag, 500)?;
    }
    if input.occurred_at.is_some_and(|at| at < 0) {
        return Err(Invalid::new("occurred_at", InvalidReason::OutOfRange));
    }
    Ok(())
}

fn content_hash(input: &SaveInput) -> [u8; 32] {
    content_hash_with_conversation(input, input.conversation_id)
}

fn content_hash_with_conversation(
    input: &SaveInput,
    conversation_id: Option<ConversationId>,
) -> [u8; 32] {
    FieldHasher::new("memory-input")
        .optional(input.speaker.as_deref().map(str::as_bytes))
        .text(&input.body)
        .optional_int(input.occurred_at)
        .optional(input.source_tag.as_deref().map(str::as_bytes))
        .optional(conversation_id.as_ref().map(|id| id.as_bytes().as_slice()))
        .finish()
}

/// Where a saved input takes its `occurred_at` from.
#[derive(Clone, Copy)]
enum Observed {
    /// The input's own `occurred_at`, which may be absent.
    AsGiven,
    /// The input's own `occurred_at`, or the moment of saving when it is absent.
    WhenSaved,
}

/// Which conversation ID to include when comparing a retry.
#[derive(Clone, Copy)]
enum DedupeConversation {
    Exact,
    ReuseStored,
}

fn save_one(
    writer: &Writer<'_>,
    input: &SaveInput,
    observed: Observed,
    dedupe: DedupeConversation,
    system_zone: &OnceCell<String>,
) -> Result<SaveManyOutcome> {
    if !scope_exists(writer, input.scope_id)? {
        return Ok(SaveManyOutcome::Invalid(UNKNOWN_SCOPE));
    }
    if !crate::environment::exists(writer, input.environment_id)? {
        return Ok(SaveManyOutcome::Invalid(crate::environment::UNKNOWN));
    }
    let zone = match input
        .time_zone
        .as_deref()
        .map(str::parse::<chrono_tz::Tz>)
        .transpose()
    {
        Ok(Some(tz)) => tz.name(),
        Ok(None) => system_zone.get_or_init(system_time_zone).as_str(),
        Err(_) => {
            return Ok(SaveManyOutcome::Invalid(Invalid::new(
                "time_zone",
                InvalidReason::Malformed,
            )));
        }
    };
    if let Err(invalid) = validate_input(input) {
        return Ok(SaveManyOutcome::Invalid(invalid));
    }
    if let Some(conversation) = input.conversation_id {
        let exists: bool = writer
            .prepare_cached(
                "SELECT EXISTS (SELECT 1 FROM memory_input WHERE input_id = ? AND scope_id = ?)",
            )?
            .query_row(params![conversation, input.scope_id], |row| row.get(0))?;
        if exists {
            return Ok(SaveManyOutcome::Invalid(Invalid::new(
                "conversation_id",
                InvalidReason::Reserved,
            )));
        }
    }
    let mut dedupe_key = None;
    let mut hash = None;
    if let Some(key) = &input.dedupe_key {
        let key = sha256(key);
        let existing: Option<(InputId, [u8; 32], Option<ConversationId>)> = writer
            .prepare_cached(
                "SELECT input_id, content_hash, conversation_id FROM memory_input \
                 WHERE scope_id = ? AND dedupe_key = ?",
            )?
            .query_row(params![input.scope_id, key], |row| {
                let conversation = match dedupe {
                    DedupeConversation::Exact => input.conversation_id,
                    DedupeConversation::ReuseStored => row.get(2)?,
                };
                Ok((row.get(0)?, row.get(1)?, conversation))
            })
            .optional()?;
        if let Some((id, stored, conversation)) = existing {
            let content = content_hash_with_conversation(input, conversation);
            return Ok(if stored == content {
                SaveManyOutcome::Duplicate(id)
            } else {
                SaveManyOutcome::Conflict
            });
        }
        dedupe_key = Some(key);
        hash = Some(content_hash(input));
    }
    if let Some(conversation) = input.conversation_id {
        let environment: Option<EnvironmentId> = writer
            .prepare_cached(
                "SELECT environment_id FROM memory_input
                 WHERE scope_id = ? AND conversation_id = ? LIMIT 1",
            )?
            .query_row(params![input.scope_id, conversation], |row| row.get(0))
            .optional()?;
        if environment.is_some_and(|id| id != input.environment_id) {
            return Ok(SaveManyOutcome::Invalid(Invalid::new(
                "conversation_id",
                InvalidReason::Reserved,
            )));
        }
    }

    writer.check()?;
    let id = InputId::random();
    let saved_at = writer.now();
    let occurred_at = match observed {
        Observed::AsGiven => input.occurred_at,
        Observed::WhenSaved => input.occurred_at.or(Some(saved_at)),
    };
    writer
        .prepare_cached(
            "INSERT INTO memory_input(input_id, scope_id, owner, body, occurred_at, \
             saved_at, saved_time_zone, source_tag, conversation_id, dedupe_key, content_hash, environment_id) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )?
        .execute(params![
            id,
            input.scope_id,
            input.speaker,
            input.body,
            occurred_at,
            saved_at,
            zone,
            input.source_tag,
            input.conversation_id,
            dedupe_key,
            hash,
            input.environment_id,
        ])?;
    index_memory(writer, writer.last_insert_rowid(), &input.body)?;
    Ok(SaveManyOutcome::Saved(id))
}

#[cfg(test)]
mod tests;
