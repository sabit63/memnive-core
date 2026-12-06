//! Persists candidate pairs from name and Vector matches.

use crate::db::Writer;
use crate::error::Result;
use crate::ids::{ScopeId, TargetKey};
use crate::types::Stage;
use rusqlite::params;

const MAX_NAME_CANDIDATES: usize = 5;

// Merge two name indexes in publication order, then stop after five profiles.
// A member name takes precedence over a profile name within the same profile.
const NAME_MATCHES: &str = "
    SELECT m.profile_row_id AS profile, e.row_id AS entity, e.known_from AS published
    FROM entity AS e INDEXED BY entity_by_name
    CROSS JOIN entity_profile_member AS m ON m.entity_row_id = e.row_id AND m.known_to IS NULL
    WHERE e.scope_id = ?1 AND e.name_key = ?2 AND e.known_from <= ?3
      AND (e.known_from < ?3 OR e.row_id < ?4)
      AND m.profile_row_id <> ?5
    UNION ALL
    SELECT p.row_id, e.row_id, e.known_from
    FROM entity_profile_name AS n
    CROSS JOIN entity_profile AS p ON p.row_id = n.profile_row_id
    CROSS JOIN entity AS e ON e.row_id = n.creator_entity_row_id
    WHERE n.name_key = ?2 AND n.known_to IS NULL AND p.scope_id = ?1
      AND e.known_from <= ?3 AND (e.known_from < ?3 OR e.row_id < ?4)
      AND p.row_id <> ?5 AND e.name_key <> ?2
      AND NOT EXISTS (
          SELECT 1 FROM entity_profile_member AS pm
          CROSS JOIN entity AS member ON member.row_id = pm.entity_row_id
          WHERE pm.profile_row_id = p.row_id AND pm.known_to IS NULL
            AND member.scope_id = ?1 AND member.name_key = ?2 AND member.known_from <= ?3
            AND (member.known_from < ?3 OR member.row_id < ?4)
      )
    ORDER BY published DESC, entity DESC";

pub(crate) fn insert_pair(writer: &Writer<'_>, scope: ScopeId, a: i64, b: i64) -> Result<()> {
    let source = a.max(b);
    let inserted = writer
        .prepare_cached(
            "INSERT INTO entity_candidate(scope_id, left_entity_row_id, right_entity_row_id)
             VALUES (?, ?, ?)
             ON CONFLICT(left_entity_row_id, right_entity_row_id) DO NOTHING",
        )?
        .execute(params![scope, a.min(b), source])?;
    if inserted != 0 {
        let key = TargetKey::of_entity_source(source);
        let cleared = writer
            .prepare_cached(
                "DELETE FROM llm_failure WHERE stage = ? AND scope_id = ? AND target_key = ?",
            )?
            .execute(params![Stage::Entity.as_str(), scope, key])?;
        if cleared != 0 {
            writer
                .prepare_cached(
                    "DELETE FROM llm_retry_count WHERE stage = ? AND scope_id = ? AND target_key = ?",
                )?
                .execute(params![Stage::Entity.as_str(), scope, key])?;
        }
    }
    Ok(())
}

/// Writes name pairs for a batch of newly published Entities.
pub(crate) fn write_name_candidates(
    writer: &Writer<'_>,
    scope: ScopeId,
    published: &[(i64, String)],
) -> Result<()> {
    let mut membership = writer.prepare_cached(
        "SELECT profile_row_id FROM entity_profile_member
         WHERE entity_row_id = ? AND known_to IS NULL",
    )?;
    for (entity, key) in published {
        writer.check()?;
        let profile = membership.query_row([entity], |row| row.get(0))?;
        write_matches(writer, scope, *entity, profile, key, *entity)?;
    }
    Ok(())
}

pub(super) fn write_renamed_candidates(
    writer: &Writer<'_>,
    scope: ScopeId,
    entity: i64,
    profile: i64,
    name: &str,
) -> Result<()> {
    write_matches(
        writer,
        scope,
        entity,
        profile,
        &super::name_key(name),
        i64::MAX,
    )
}

fn write_matches(
    writer: &Writer<'_>,
    scope: ScopeId,
    entity: i64,
    profile: i64,
    key: &str,
    publication_cutoff: i64,
) -> Result<()> {
    let mut select = writer.prepare_cached(NAME_MATCHES)?;
    let mut rows = select.query(params![
        scope,
        key,
        writer.now(),
        publication_cutoff,
        profile
    ])?;
    let mut found = Vec::with_capacity(MAX_NAME_CANDIDATES);
    while let Some(row) = rows.next()? {
        writer.check()?;
        let other_profile = row.get::<_, i64>(0)?;
        if found.contains(&other_profile) {
            continue;
        }
        found.push(other_profile);
        insert_pair(writer, scope, entity, row.get(1)?)?;
        if found.len() == MAX_NAME_CANDIDATES {
            break;
        }
    }
    Ok(())
}
