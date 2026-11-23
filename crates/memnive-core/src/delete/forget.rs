//! Forgetting starts at the evidence and keeps independent published Claims.

use super::{
    clear_group_failures, clear_section_failure, delete_draft, delete_rows, delete_section,
    group_memory_rows, records, row_ids,
};
use crate::db::Writer;
use crate::error::Result;
use crate::ids::{GroupId, InputId, ScopeId};
use rusqlite::{OptionalExtension, params};
use std::collections::{BTreeSet, HashSet};

const DELETE_EMPTY_GROUP_ORIGINS_SQL: &str = concat!(
    "DELETE FROM extraction_origin WHERE scope_id = ?1 AND group_id = ?2
     AND NOT EXISTS (",
    group_memory_rows!(),
    ")"
);

pub(super) fn forget(
    w: &Writer<'_>,
    scope_id: ScopeId,
    input_ids: &[InputId],
) -> Result<Vec<InputId>> {
    let mut seen = HashSet::new();
    let mut memories = Vec::new();
    let mut groups = BTreeSet::new();
    let mut claims = BTreeSet::new();
    let mut sections = BTreeSet::new();
    for &input_id in input_ids {
        w.check()?;
        if !seen.insert(input_id) {
            continue;
        }
        let memory = w
            .prepare_cached(
                "SELECT row_id, coalesce(conversation_id, input_id) FROM memory_input \
                 WHERE scope_id = ? AND input_id = ?",
            )?
            .query_row(params![scope_id, input_id], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, GroupId>(1)?))
            })
            .optional()?;
        let Some((memory, group)) = memory else {
            continue;
        };
        memories.push((input_id, memory));
        groups.insert(group);

        let mut statement = w.prepare_cached(
            "SELECT claim.row_id, claim.section_row_id FROM claim_evidence \
             JOIN claim ON claim.row_id = claim_evidence.claim_row_id \
             WHERE claim_evidence.input_row_id = ? AND claim.scope_id = ?",
        )?;
        let mut rows = statement.query(params![memory, scope_id])?;
        while let Some(row) = rows.next()? {
            w.check()?;
            claims.insert(row.get::<_, i64>(0)?);
            sections.extend(row.get::<_, Option<i64>>(1)?);
        }
    }

    // A draft can point at a Claim that is about to be removed.
    let mut restarted = Vec::new();
    for &group in &groups {
        if discard_extraction(w, scope_id, group)? {
            restarted.push(group);
        }
        // The input of the group changed, with or without a draft: a stage
        // that failed on the old input may be tried again.
        clear_group_failures(w, scope_id, group)?;
    }
    for claim in claims {
        records::delete_claim(w, claim)?;
    }
    for section in sections {
        records::delete_section_contents(w, section)?;
        finish_section(w, scope_id, section)?;
    }
    let mut deleted = Vec::with_capacity(memories.len());
    for (input_id, memory) in memories {
        records::delete_memory(w, memory)?;
        deleted.push(input_id);
    }
    for group in groups {
        delete_rows(
            w,
            params![scope_id, group],
            &[DELETE_EMPTY_GROUP_ORIGINS_SQL],
        )?;
    }
    // A discarded draft took its ID with it. Without a new one, a ticket
    // prepared before the draft existed would match the group again.
    for group in restarted {
        super::start_over(w, scope_id, group)?;
    }
    Ok(deleted)
}

/// Throws away the extraction under way for a group. Returns whether there was one.
fn discard_extraction(w: &Writer<'_>, scope_id: ScopeId, group: GroupId) -> Result<bool> {
    w.check()?;
    let has_draft: bool = w
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM extraction_draft WHERE scope_id = ? AND group_id = ?)",
        )?
        .query_row(params![scope_id, group], |row| row.get(0))?;
    if !has_draft {
        return Ok(false);
    }

    delete_draft(w, scope_id, group)?;
    for claim in row_ids(
        w,
        "SELECT row_id FROM claim WHERE scope_id = ? AND group_id = ? AND known_from IS NULL",
        params![scope_id, group],
    )? {
        records::delete_claim(w, claim)?;
    }
    for topic in row_ids(
        w,
        "SELECT topic.row_id FROM section JOIN topic ON topic.section_row_id = section.row_id
         WHERE section.scope_id = ? AND section.group_id = ? AND topic.known_from IS NULL",
        params![scope_id, group],
    )? {
        records::delete_topic(w, topic)?;
    }
    for entity in row_ids(
        w,
        "SELECT entity.row_id FROM section JOIN entity ON entity.section_row_id = section.row_id
         WHERE section.scope_id = ? AND section.group_id = ? AND entity.known_from IS NULL",
        params![scope_id, group],
    )? {
        records::delete_entity(w, entity)?;
    }
    // Sections have no publication flag. A section that still has knowledge
    // after discarding the draft belongs to the published graph.
    for section in row_ids(
        w,
        "SELECT section.row_id FROM section WHERE scope_id = ? AND group_id = ?
         AND NOT EXISTS (SELECT 1 FROM claim WHERE section_row_id = section.row_id)
         AND NOT EXISTS (SELECT 1 FROM topic WHERE section_row_id = section.row_id)
         AND NOT EXISTS (SELECT 1 FROM entity WHERE section_row_id = section.row_id)",
        params![scope_id, group],
    )? {
        delete_section(w, scope_id, section)?;
    }
    Ok(true)
}

fn finish_section(w: &Writer<'_>, scope_id: ScopeId, section: i64) -> Result<()> {
    w.check()?;
    let has_claims: bool = w
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM claim WHERE section_row_id = ?)")?
        .query_row([section], |row| row.get(0))?;
    if !has_claims {
        return delete_section(w, scope_id, section);
    }

    clear_section_failure(w, scope_id, section)?;
    w.prepare_cached(
        "INSERT INTO section_rebuild(section_row_id) VALUES (?)
         ON CONFLICT(section_row_id) DO NOTHING",
    )?
    .execute([section])?;
    Ok(())
}
