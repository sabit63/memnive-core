//! Hiding Scopes, then removing their contents in transaction-sized batches.

use super::{delete_rows, records, row_ids};
use crate::cancel::Cancel;
use crate::db::{Core, Writer, require_scope};
use crate::error::{Error, Result};
use crate::ids::ScopeId;
use crate::scope::ScopeKind;
use rusqlite::{OptionalExtension, params};

pub(super) const BATCH_SIZE: i64 = 100;
const FTS_MERGE_PAGES: i64 = 1;

impl Core {
    /// Hides a project Scope and schedules removal of its records and LLM usage.
    /// Returns the number of Memories in the Scope when it was hidden.
    ///
    /// Once the write commits, drops every cached query Vector.
    ///
    /// # Errors
    /// - [`Error::UnknownScope`] for an unknown Scope.
    /// - [`Error::GlobalScopeUndeletable`] for the Global Scope.
    pub fn delete_scope(&self, scope_id: ScopeId, cancel: &Cancel) -> Result<u64> {
        let count = self.write(cancel, |w| {
            require_scope(w, scope_id)?;
            let is_global: bool = w
                .prepare_cached("SELECT kind = ? FROM scope WHERE scope_id = ?")?
                .query_row(params![ScopeKind::Global.as_str(), scope_id], |r| r.get(0))?;
            if is_global {
                return Err(Error::GlobalScopeUndeletable);
            }
            let count = memory_count(w, scope_id)?;
            crate::llm::request::invalidate_scope(w, scope_id)?;
            w.prepare_cached("UPDATE scope SET name = NULL WHERE scope_id = ?")?
                .execute([scope_id])?;
            w.prepare_cached("DELETE FROM scope_path WHERE scope_id = ?")?
                .execute([scope_id])?;
            w.prepare_cached("DELETE FROM scope_alias WHERE scope_id = ?")?
                .execute([scope_id])?;
            w.mark_deleted();
            Ok(count)
        })?;
        self.clear_query_vectors();
        self.wake_scope_sweeper();
        Ok(count)
    }

    /// Empties a Scope and schedules removal of its former contents.
    /// Its name, aliases, project paths and LLM usage stay available.
    /// Returns the number of Memories the Scope held.
    ///
    /// Once the write commits, drops every cached query Vector.
    ///
    /// # Errors
    /// Returns [`Error::UnknownScope`] for an unknown Scope.
    pub fn clear_scope(&self, scope_id: ScopeId, cancel: &Cancel) -> Result<u64> {
        let count = self.write(cancel, |w| {
            require_scope(w, scope_id)?;
            let count = memory_count(w, scope_id)?;
            crate::llm::request::invalidate_scope(w, scope_id)?;
            let hidden = ScopeId::random();
            w.prepare_cached(
                "INSERT INTO scope(scope_id, kind, name, created_at) VALUES (?, ?, NULL, 0)",
            )?
            .execute(params![hidden, ScopeKind::Project.as_str()])?;

            delete_extraction_state(w, scope_id)?;
            let mut moved = 0;
            for sql in [
                "UPDATE memory_input SET scope_id = ? WHERE scope_id = ?",
                "UPDATE section SET scope_id = ? WHERE scope_id = ?",
                "UPDATE claim SET scope_id = ? WHERE scope_id = ?",
                "UPDATE topic SET scope_id = ? WHERE scope_id = ?",
                "UPDATE entity SET scope_id = ? WHERE scope_id = ?",
                "UPDATE entity_candidate SET scope_id = ? WHERE scope_id = ?",
                "UPDATE entity_profile SET scope_id = ? WHERE scope_id = ?",
            ] {
                w.check()?;
                moved += w.prepare_cached(sql)?.execute(params![hidden, scope_id])?;
            }
            if moved == 0 {
                w.prepare_cached("DELETE FROM scope WHERE scope_id = ?")?
                    .execute([hidden])?;
            } else {
                w.mark_deleted();
            }
            Ok(count)
        })?;
        self.clear_query_vectors();
        self.wake_scope_sweeper();
        Ok(count)
    }

    /// Counts Scopes whose records still await removal by the deletion thread.
    ///
    /// # Errors
    /// Returns an error if the read fails.
    pub fn pending_scope_deletions(&self, cancel: &Cancel) -> Result<u64> {
        self.read(cancel, |r| {
            let count: i64 = r
                .prepare_cached("SELECT count(*) FROM scope WHERE name IS NULL")?
                .query_row([], |row| row.get(0))?;
            Ok(count.unsigned_abs())
        })
    }
}

fn memory_count(w: &Writer<'_>, scope: ScopeId) -> Result<u64> {
    let count: i64 = w
        .prepare_cached("SELECT count(*) FROM memory_input WHERE scope_id = ?")?
        .query_row([scope], |row| row.get(0))?;
    Ok(count.unsigned_abs())
}

fn delete_extraction_state(w: &Writer<'_>, scope: ScopeId) -> Result<()> {
    delete_rows(
        w,
        [scope],
        &[
            "DELETE FROM extraction_draft WHERE scope_id = ?",
            "DELETE FROM llm_failure WHERE scope_id = ?",
            "DELETE FROM extraction_origin WHERE scope_id = ?",
        ],
    )
}

pub(crate) enum Batch {
    Idle,
    More(ScopeId),
    Finished,
}

type DeleteRecord = fn(&Writer<'_>, i64) -> Result<()>;

const KNOWLEDGE: [(&str, DeleteRecord); 3] = [
    (
        "SELECT row_id FROM topic WHERE scope_id = ? LIMIT ?",
        records::delete_topic,
    ),
    (
        "SELECT row_id FROM entity WHERE scope_id = ? LIMIT ?",
        records::delete_entity_row,
    ),
    (
        "SELECT row_id FROM claim WHERE scope_id = ? LIMIT ?",
        records::delete_claim,
    ),
];

pub(crate) fn next_hidden_scope(w: &Writer<'_>) -> Result<Option<ScopeId>> {
    Ok(
        w.prepare_cached("SELECT scope_id FROM scope WHERE name IS NULL LIMIT 1")?
            .query_row([], |row| row.get(0))
            .optional()?,
    )
}

pub(crate) fn purge_batch(w: &Writer<'_>, scope: ScopeId) -> Result<Batch> {
    // Drafts point at Claims and Memories.
    let mut remaining = delete_bounded_rows(
        w,
        scope,
        BATCH_SIZE,
        &[
            "DELETE FROM llm_request WHERE request_id IN (SELECT request_id FROM llm_request WHERE scope_id=? LIMIT ?)",
            "DELETE FROM extraction_draft WHERE (scope_id, group_id) IN (
                 SELECT scope_id, group_id FROM extraction_draft WHERE scope_id = ? LIMIT ?
             )",
            "DELETE FROM llm_failure WHERE (stage, scope_id, target_key) IN (
                 SELECT stage, scope_id, target_key FROM llm_failure WHERE scope_id = ? LIMIT ?
             )",
            "DELETE FROM extraction_origin WHERE (scope_id, group_id, origin_row_id) IN (
                 SELECT scope_id, group_id, origin_row_id FROM extraction_origin
                 WHERE scope_id = ? LIMIT ?
             )",
        ],
    )?;
    if remaining == 0 {
        return Ok(Batch::More(scope));
    }
    remaining = purge_profiles(w, scope, remaining)?;
    if remaining == 0 {
        return Ok(Batch::More(scope));
    }
    for (sql, delete) in KNOWLEDGE {
        let ids = row_ids(w, sql, params![scope, remaining])?;
        remaining -= ids.len() as i64;
        for id in ids {
            delete(w, id)?;
        }
        if remaining == 0 {
            return Ok(Batch::More(scope));
        }
    }
    let memories = row_ids(
        w,
        "SELECT row_id FROM memory_input WHERE scope_id = ? LIMIT ?",
        params![scope, remaining],
    )?;
    remaining -= memories.len() as i64;
    for memory in memories {
        records::delete_memory(w, memory)?;
    }
    // A section goes with its rebuild mark, so no batch looks at a section twice.
    let sections = row_ids(
        w,
        "SELECT row_id FROM section WHERE scope_id = ? LIMIT ?",
        params![scope, remaining],
    )?;
    remaining -= sections.len() as i64;
    for section in sections {
        delete_rows(
            w,
            [section],
            &[
                "DELETE FROM section_rebuild WHERE section_row_id = ?",
                "DELETE FROM section WHERE row_id = ?",
            ],
        )?;
    }
    remaining = delete_bounded_rows(
        w,
        scope,
        remaining,
        &["DELETE FROM llm_usage WHERE row_id IN (
               SELECT row_id FROM llm_usage WHERE scope_id = ? LIMIT ?
           )"],
    )?;
    // Commit the last deletions before starting the index merges.
    if remaining < BATCH_SIZE {
        return Ok(Batch::More(scope));
    }
    if merge_indexes(w)? {
        // The deleted terms leave the file only when the merges finish, and the
        // batch that removes the Scope truncates the WAL then. On Linux a
        // truncation after every merge adds several `fsync` calls to each one.
        #[cfg(not(target_os = "linux"))]
        w.mark_deleted();
        return Ok(Batch::More(scope));
    }
    delete_rows(
        w,
        [scope],
        &[
            "DELETE FROM llm_judgment_round WHERE scope_id = ?",
            "DELETE FROM scope WHERE scope_id = ?",
        ],
    )?;
    Ok(Batch::Finished)
}

fn purge_profiles(w: &Writer<'_>, scope: ScopeId, mut remaining: i64) -> Result<i64> {
    // A profile goes with its children, so no batch looks at a profile twice.
    let profiles = row_ids(
        w,
        "SELECT row_id FROM entity_profile WHERE scope_id = ? LIMIT ?",
        params![scope, remaining],
    )?;
    for profile in profiles {
        let names = row_ids(
            w,
            "SELECT row_id FROM entity_profile_name WHERE profile_row_id = ? LIMIT ?",
            params![profile, remaining],
        )?;
        remaining -= names.len() as i64;
        for name in names {
            w.check()?;
            crate::entity_profiles::delete_name(w, name)?;
        }
        if remaining == 0 {
            return Ok(remaining);
        }

        w.check()?;
        let deleted = w
            .prepare_cached(
                "DELETE FROM entity_profile_member WHERE row_id IN (
                     SELECT row_id FROM entity_profile_member WHERE profile_row_id = ? LIMIT ?
                 )",
            )?
            .execute(params![profile, remaining])?;
        if deleted > 0 {
            w.mark_deleted();
            remaining -= deleted as i64;
        }
        if remaining == 0 {
            return Ok(remaining);
        }

        w.check()?;
        let deleted = w
            .prepare_cached("DELETE FROM entity_profile WHERE row_id = ?")?
            .execute([profile])?;
        if deleted > 0 {
            w.mark_deleted();
            remaining -= 1;
        }
        if remaining == 0 {
            return Ok(remaining);
        }
    }
    Ok(remaining)
}

fn merge_indexes(w: &Writer<'_>) -> Result<bool> {
    let mut merged = false;
    for sql in [
        "INSERT INTO memory_fts(memory_fts, rank) VALUES ('merge', ?)",
        "INSERT INTO knowledge_fts(knowledge_fts, rank) VALUES ('merge', ?)",
    ] {
        w.check()?;
        let before = w.total_changes();
        w.prepare_cached(sql)?.execute([-FTS_MERGE_PAGES])?;
        // FTS5 changes fewer than two rows when there is nothing to merge.
        merged |= w.total_changes() - before >= 2;
    }
    Ok(merged)
}

fn delete_bounded_rows(
    w: &Writer<'_>,
    scope: ScopeId,
    mut remaining: i64,
    statements: &[&str],
) -> Result<i64> {
    for sql in statements {
        if remaining == 0 {
            break;
        }
        w.check()?;
        let deleted = w.prepare_cached(sql)?.execute(params![scope, remaining])?;
        if deleted != 0 {
            w.mark_deleted();
            remaining -= deleted as i64;
        }
    }
    Ok(remaining)
}
