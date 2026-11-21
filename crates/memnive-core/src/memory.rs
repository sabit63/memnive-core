//! Saving, reading and exporting Memories.

use crate::cancel::Cancel;
use crate::db::Core;
use crate::error::{Invalid, Result};
use crate::ids::{ConversationId, InputId, ScopeId};
use crate::model::MemoryAttributes;

/// One input to save. Only `scope_id` and `body` are required.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveInput {
    /// The Scope to save into.
    pub scope_id: ScopeId,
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
    /// Everything but the body and the conversation.
    pub attributes: MemoryAttributes,
    /// The body exactly as saved.
    pub body: String,
    /// The conversation it belongs to, if any.
    pub conversation_id: Option<ConversationId>,
}

/// Where the next page of an export starts.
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

#[expect(unused_variables, reason = "implemented by stream A")]
impl Core {
    /// Saves one input and returns its input ID after the commit.
    ///
    /// With a dedupe key that already exists in the Scope with the same
    /// content, nothing is saved and the first input ID is returned.
    ///
    /// # Errors
    /// - [`crate::Error::UnknownScope`] for an unknown Scope.
    /// - [`crate::Error::Invalid`] for a field out of range.
    /// - [`crate::Error::Conflict`] if the dedupe key exists with other content.
    pub fn save(&self, input: &SaveInput, cancel: &Cancel) -> Result<InputId> {
        todo!()
    }

    /// Saves many inputs in one transaction, skipping the ones that are
    /// duplicates, conflicts or invalid.
    ///
    /// # Errors
    /// Returns an error only when the whole call fails.
    pub fn save_many(&self, inputs: &[SaveInput], cancel: &Cancel) -> Result<Vec<SaveManyOutcome>> {
        todo!()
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
        todo!()
    }

    /// Reads the Memories of a Scope page by page, in the order they were
    /// saved, with every attribute and the whole body.
    ///
    /// # Errors
    /// Returns [`crate::Error::UnknownScope`] for an unknown Scope.
    pub fn export_memories(
        &self,
        scope_id: ScopeId,
        limit: u32,
        after: Option<ExportPosition>,
        cancel: &Cancel,
    ) -> Result<ExportPage> {
        todo!()
    }
}
