//! Forgetting Memories, deleting and clearing Scopes, and rebuilding
//! knowledge. Every deletion removes rows; nothing is left behind as a
//! tombstone.

use crate::cancel::Cancel;
use crate::db::{Core, Writer, require_scope};
use crate::error::{Error, Result};
use crate::ids::{GroupId, InputId, ScopeId, TargetKey, TopicId};
use crate::types::Stage;
use rusqlite::{OptionalExtension, Params, params};

mod forget;
mod records;

#[cfg(test)]
mod tests;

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
        self.write(cancel, |w| {
            require_scope(w, scope_id)?;
            forget::forget(w, scope_id, input_ids)
        })
    }

    /// Deletes a Scope: its Memories, knowledge, LLM usage, name and
    /// aliases. Returns the number of Memories deleted.
    ///
    /// # Errors
    /// - [`crate::Error::UnknownScope`] for an unknown Scope.
    /// - [`crate::Error::GlobalScopeUndeletable`] for the Global Scope.
    pub fn delete_scope(&self, scope_id: ScopeId, cancel: &Cancel) -> Result<u64> {
        self.write(cancel, |w| {
            require_scope(w, scope_id)?;
            let is_global: bool = w.query_row(
                "SELECT kind = 'global' FROM scope WHERE scope_id = ?",
                [scope_id],
                |row| row.get(0),
            )?;
            if is_global {
                return Err(Error::GlobalScopeUndeletable);
            }

            let memories = clear_scope_contents(w, scope_id)?;
            delete_rows(
                w,
                [scope_id],
                &[
                    "DELETE FROM llm_usage WHERE scope_id = ?",
                    "DELETE FROM scope_alias WHERE scope_id = ?",
                    "DELETE FROM scope WHERE scope_id = ?",
                ],
            )?;
            Ok(memories)
        })
    }

    /// Deletes the Memories and knowledge of a Scope and keeps the Scope,
    /// its name, its aliases and its LLM usage. Returns the number of
    /// Memories deleted.
    ///
    /// # Errors
    /// Returns [`crate::Error::UnknownScope`] for an unknown Scope.
    pub fn clear_scope(&self, scope_id: ScopeId, cancel: &Cancel) -> Result<u64> {
        self.write(cancel, |w| {
            require_scope(w, scope_id)?;
            clear_scope_contents(w, scope_id)
        })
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
        self.write(cancel, |w| {
            require_scope(w, scope_id)?;
            let group_id = w
                .query_row(
                    "SELECT section.group_id FROM topic \
                     JOIN section ON section.row_id = topic.section_row_id \
                     WHERE topic.scope_id = ? AND topic.topic_id = ?",
                    params![scope_id, topic_id],
                    |row| row.get(0),
                )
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
}

fn clear_scope_contents(w: &Writer<'_>, scope_id: ScopeId) -> Result<u64> {
    delete_rows(
        w,
        [scope_id],
        &[
            "DELETE FROM extraction_carryover WHERE scope_id = ?",
            "DELETE FROM extraction_draft WHERE scope_id = ?",
            "DELETE FROM llm_failure WHERE scope_id = ?",
        ],
    )?;
    for profile in row_ids(
        w,
        "SELECT row_id FROM entity_profile WHERE scope_id = ?",
        [scope_id],
    )? {
        records::delete_profile(w, profile)?;
    }
    for topic in row_ids(w, "SELECT row_id FROM topic WHERE scope_id = ?", [scope_id])? {
        records::delete_topic(w, topic)?;
    }
    for entity in row_ids(
        w,
        "SELECT row_id FROM entity WHERE scope_id = ?",
        [scope_id],
    )? {
        records::delete_entity(w, entity)?;
    }
    for claim in row_ids(w, "SELECT row_id FROM claim WHERE scope_id = ?", [scope_id])? {
        records::delete_claim(w, claim)?;
    }
    delete_rows(
        w,
        [scope_id],
        &[
            "DELETE FROM section_rebuild WHERE section_row_id IN \
             (SELECT row_id FROM section WHERE scope_id = ?)",
            "DELETE FROM section WHERE scope_id = ?",
        ],
    )?;
    let memories = row_ids(
        w,
        "SELECT row_id FROM memory_input WHERE scope_id = ?",
        [scope_id],
    )?;
    for &memory in &memories {
        records::delete_memory(w, memory)?;
    }
    Ok(memories.len() as u64)
}

fn rebuild_group(w: &Writer<'_>, scope_id: ScopeId, group_id: GroupId) -> Result<u64> {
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
        &["DELETE FROM extraction_done WHERE input_row_id IN (
              SELECT row_id FROM memory_input WHERE scope_id = ?1 AND conversation_id = ?2
              UNION ALL
              SELECT row_id FROM memory_input
              WHERE scope_id = ?1 AND conversation_id IS NULL AND input_id = ?2
          )"],
    )?;
    start_over(w, scope_id, group_id)?;
    Ok(topics)
}

/// Leaves an empty draft with a new random ID for a group whose extraction
/// starts over: after a rebuild, or after a forget discarded its draft.
///
/// A first `plan` ticket carries no draft ID, so a ticket prepared before
/// the rebuild would otherwise match the group again once its knowledge and
/// marks are gone, and its old response would be published. With a draft in
/// place that ticket is stale. The draft also fixes what the next round
/// reads: Memories saved after the rebuild wait for the round after it.
///
/// A group with nothing left to extract gets no draft. The draft would stay
/// with a range that holds no work, and a Memory saved later, outside that
/// range, could never be read. The old ticket matches nothing either way:
/// its own range holds no unextracted Memory any more.
fn start_over(w: &Writer<'_>, scope_id: ScopeId, group_id: GroupId) -> Result<()> {
    let has_work: bool = w
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM memory_input m WHERE m.scope_id = ?1
               AND (m.conversation_id = ?2 OR (m.conversation_id IS NULL AND m.input_id = ?2))
               AND NOT EXISTS (SELECT 1 FROM extraction_done e WHERE e.input_row_id = m.row_id))",
        )?
        .query_row(params![scope_id, group_id], |row| row.get(0))?;
    if !has_work {
        return Ok(());
    }
    w.prepare_cached(
        "INSERT INTO extraction_draft(scope_id, group_id, draft_id, revision,
             max_input_row_id, read_complete)
         SELECT ?, ?, ?, 1, max(row_id), 0 FROM memory_input",
    )?
    .execute(params![scope_id, group_id, GroupId::random()])?;
    Ok(())
}

fn delete_draft(w: &Writer<'_>, scope_id: ScopeId, group_id: GroupId) -> Result<()> {
    delete_rows(
        w,
        params![scope_id, group_id],
        &[
            "DELETE FROM extraction_carryover WHERE scope_id = ? AND group_id = ?",
            "DELETE FROM extraction_draft WHERE scope_id = ? AND group_id = ?",
        ],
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
