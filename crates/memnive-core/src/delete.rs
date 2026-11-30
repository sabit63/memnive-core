//! Forgetting Memories, deleting and clearing Scopes, and rebuilding
//! knowledge. Every deletion removes rows; nothing is left behind as a
//! tombstone.

use crate::cancel::Cancel;
use crate::db::{Core, Writer, require_scope};
use crate::error::Result;
use crate::ids::{GroupId, InputId, ScopeId, TargetKey, TopicId};
use crate::llm::group_memory_rows;
use crate::types::Stage;
use rusqlite::{OptionalExtension, Params, params};
use std::collections::HashSet;

/// Counts from rebuilding a selection of conversations in one Scope.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RebuiltConversations {
    /// Distinct selected groups with at least one Memory.
    pub conversations: u64,
    /// Published Topics deleted across those groups.
    pub topics: u64,
}

mod forget;
pub(crate) use forget::discard_extraction;
mod records;
pub(crate) mod scopes;

#[cfg(test)]
mod tests;

impl Core {
    /// Deletes the given Memories of a Scope together with the knowledge
    /// made from them, in one transaction. Returns the input IDs it deleted;
    /// IDs that are not in the Scope are skipped.
    ///
    /// Once the write commits, drops every cached query Vector.
    ///
    /// # Errors
    /// Returns [`crate::Error::UnknownScope`] for an unknown Scope.
    pub fn forget(
        &self,
        scope_id: ScopeId,
        input_ids: &[InputId],
        cancel: &Cancel,
    ) -> Result<Vec<InputId>> {
        let deleted = self.write(cancel, |w| {
            require_scope(w, scope_id)?;
            forget::forget(w, scope_id, input_ids)
        })?;
        self.clear_query_vectors();
        Ok(deleted)
    }

    /// Rebuilds the conversation a Topic belongs to. Returns the number of
    /// Topics deleted, or `None` when there is no matching published Topic.
    ///
    /// # Errors
    /// Returns [`crate::Error::UnknownScope`] for an unknown Scope.
    pub fn rebuild_topic(
        &self,
        scope_id: ScopeId,
        topic_id: TopicId,
        cancel: &Cancel,
    ) -> Result<Option<u64>> {
        self.write(cancel, |w| {
            require_scope(w, scope_id)?;
            let group_id = w
                .prepare_cached(
                    "SELECT section.group_id FROM topic \
                     JOIN section ON section.row_id = topic.section_row_id \
                     WHERE topic.scope_id = ? AND topic.topic_id = ?
                     AND topic.known_from IS NOT NULL",
                )?
                .query_row(params![scope_id, topic_id], |row| row.get(0))
                .optional()?;
            group_id
                .map(|group_id| rebuild_group(w, scope_id, group_id))
                .transpose()
        })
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
        self.write(cancel, |w| {
            require_scope(w, scope_id)?;
            rebuild_group(w, scope_id, group_id)
        })
    }

    /// Deletes the selected conversations' knowledge in one transaction, keeping their Memories
    /// for the usual extraction. Duplicate IDs and groups without Memories are skipped.
    ///
    /// # Errors
    /// Returns [`crate::Error::UnknownScope`] for an unknown Scope. Cancellation or any other
    /// error before commit rolls back the entire selection.
    pub fn rebuild_conversations(
        &self,
        scope_id: ScopeId,
        group_ids: &[GroupId],
        cancel: &Cancel,
    ) -> Result<RebuiltConversations> {
        self.write(cancel, |writer| {
            require_scope(writer, scope_id)?;
            let mut seen = HashSet::new();
            let mut rebuilt = RebuiltConversations::default();
            let mut memories = writer.prepare_cached(group_memory_rows!())?;
            for &group in group_ids {
                writer.check()?;
                if seen.insert(group) && memories.exists(params![scope_id, group])? {
                    rebuilt.topics += rebuild_group(writer, scope_id, group)?;
                    rebuilt.conversations += 1;
                }
            }
            Ok(rebuilt)
        })
    }
}

pub(crate) fn rebuild_group(w: &Writer<'_>, scope_id: ScopeId, group_id: GroupId) -> Result<u64> {
    // Only Topics that were visible count; drafts of an extraction under way do not.
    let topics: u64 = w
        .prepare_cached(
            "SELECT count(*) FROM topic JOIN section ON section.row_id = topic.section_row_id
             WHERE section.scope_id = ? AND section.group_id = ? AND topic.known_from IS NOT NULL",
        )?
        .query_row(params![scope_id, group_id], |row| row.get::<_, i64>(0))?
        .unsigned_abs();
    delete_draft(w, scope_id, group_id)?;
    clear_group_failures(w, scope_id, group_id)?;
    let sections = row_ids(
        w,
        "SELECT row_id FROM section WHERE scope_id = ? AND group_id = ?",
        params![scope_id, group_id],
    )?;
    for &section in &sections {
        records::delete_section_contents(w, section)?;
    }
    for claim in row_ids(
        w,
        "SELECT row_id FROM claim WHERE scope_id = ? AND group_id = ?",
        params![scope_id, group_id],
    )? {
        records::delete_claim(w, claim)?;
    }
    for section in sections {
        delete_section(w, scope_id, section)?;
    }
    delete_rows(
        w,
        params![scope_id, group_id],
        &[
            UNMARK_GROUP_SQL,
            "DELETE FROM extraction_origin WHERE scope_id = ? AND group_id = ?",
        ],
    )?;
    Ok(topics)
}

const UNMARK_GROUP_SQL: &str = concat!(
    "DELETE FROM extraction_done WHERE input_row_id IN (",
    group_memory_rows!(),
    ")"
);

fn delete_draft(w: &Writer<'_>, scope_id: ScopeId, group_id: GroupId) -> Result<()> {
    crate::llm::request::invalidate_extraction_target(w, scope_id, TargetKey::of_group(group_id))?;
    delete_rows(
        w,
        params![scope_id, group_id],
        &["DELETE FROM extraction_draft WHERE scope_id = ? AND group_id = ?"],
    )
}

fn clear_group_failures(w: &Writer<'_>, scope_id: ScopeId, group_id: GroupId) -> Result<()> {
    delete_rows(
        w,
        params![
            scope_id,
            TargetKey::of_group(group_id),
            Stage::Plan.as_str(),
            Stage::Contents.as_str()
        ],
        &["DELETE FROM llm_failure WHERE scope_id = ? AND target_key = ? AND stage IN (?, ?)"],
    )
}

fn clear_section_failure(w: &Writer<'_>, scope_id: ScopeId, section: i64) -> Result<()> {
    crate::llm::request::invalidate_extraction_target(w, scope_id, TargetKey::of_section(section))?;
    delete_rows(
        w,
        params![
            scope_id,
            TargetKey::of_section(section),
            Stage::Contents.as_str()
        ],
        &["DELETE FROM llm_failure WHERE scope_id = ? AND target_key = ? AND stage = ?"],
    )
}

fn delete_section(w: &Writer<'_>, scope_id: ScopeId, section: i64) -> Result<()> {
    clear_section_failure(w, scope_id, section)?;
    delete_rows(
        w,
        [section],
        &[
            "DELETE FROM section_rebuild WHERE section_row_id = ?",
            "DELETE FROM section WHERE row_id = ?",
        ],
    )
}

fn row_ids(w: &Writer<'_>, sql: &str, bindings: impl Params) -> Result<Vec<i64>> {
    let mut statement = w.prepare_cached(sql)?;
    let mut rows = statement.query(bindings)?;
    let mut ids = Vec::new();
    while let Some(row) = rows.next()? {
        w.check()?;
        ids.push(row.get(0)?);
    }
    Ok(ids)
}

fn delete_rows(w: &Writer<'_>, bindings: impl Params + Copy, statements: &[&str]) -> Result<()> {
    for sql in statements {
        w.check()?;
        if w.prepare_cached(sql)?.execute(bindings)? != 0 {
            w.mark_deleted();
        }
    }
    Ok(())
}
