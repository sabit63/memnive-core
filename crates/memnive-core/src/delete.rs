//! Forgetting Memories, deleting and clearing Scopes, and rebuilding
//! knowledge. Every deletion removes rows; nothing is left behind as a
//! tombstone.

use crate::cancel::Cancel;
use crate::db::Core;
use crate::error::Result;
use crate::ids::{GroupId, InputId, ScopeId, TopicId};

#[expect(unused_variables, reason = "implemented by stream B")]
impl Core {
    /// Deletes the given Memories of a Scope together with the knowledge
    /// made from them, in one transaction. Returns the input IDs it deleted;
    /// IDs that are not in the Scope are skipped.
    ///
    /// # Errors
    /// Returns [`crate::Error::UnknownScope`] for an unknown Scope.
    pub fn forget(
        &self,
        scope_id: ScopeId,
        input_ids: &[InputId],
        cancel: &Cancel,
    ) -> Result<Vec<InputId>> {
        todo!()
    }

    /// Deletes a Scope: its Memories, knowledge, LLM usage, name and
    /// aliases. Returns the number of Memories deleted.
    ///
    /// # Errors
    /// - [`crate::Error::UnknownScope`] for an unknown Scope.
    /// - [`crate::Error::GlobalScopeUndeletable`] for the Global Scope.
    pub fn delete_scope(&self, scope_id: ScopeId, cancel: &Cancel) -> Result<u64> {
        todo!()
    }

    /// Deletes the Memories and knowledge of a Scope and keeps the Scope,
    /// its name, its aliases and its LLM usage. Returns the number of
    /// Memories deleted.
    ///
    /// # Errors
    /// Returns [`crate::Error::UnknownScope`] for an unknown Scope.
    pub fn clear_scope(&self, scope_id: ScopeId, cancel: &Cancel) -> Result<u64> {
        todo!()
    }

    /// Rebuilds the conversation a Topic belongs to. Returns the number of
    /// Topics deleted, or `None` when the Topic does not exist in the Scope.
    ///
    /// # Errors
    /// Returns [`crate::Error::UnknownScope`] for an unknown Scope.
    pub fn rebuild_topic(
        &self,
        scope_id: ScopeId,
        topic_id: TopicId,
        cancel: &Cancel,
    ) -> Result<Option<u64>> {
        todo!()
    }

    /// Deletes the knowledge of one conversation and lets the usual
    /// extraction build it again from the Memories, which are kept. Returns
    /// the number of Topics deleted.
    ///
    /// # Errors
    /// Returns [`crate::Error::UnknownScope`] for an unknown Scope.
    pub fn rebuild_conversation(
        &self,
        scope_id: ScopeId,
        group_id: GroupId,
        cancel: &Cancel,
    ) -> Result<u64> {
        todo!()
    }
}
