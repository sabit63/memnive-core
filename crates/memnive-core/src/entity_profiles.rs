//! Temporal membership and names for shared Entity profiles.

use crate::db::Writer;
use crate::error::Result;
use crate::ids::{ScopeId, TargetKey};
use crate::llm::name_key;
use crate::text::index::{KnowledgeText, index_knowledge, unindex_knowledge};
use crate::types::Stage;
use rusqlite::{OptionalExtension, params};
use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Membership {
    pub(crate) row: i64,
    pub(crate) profile: i64,
}

pub(crate) fn create(writer: &Writer<'_>, scope: ScopeId, entity: i64, name: &str) -> Result<i64> {
    let profile = writer
        .prepare_cached("INSERT INTO entity_profile(scope_id) VALUES (?) RETURNING row_id")?
        .query_row([scope], |row| row.get(0))?;
    join(writer, profile, entity)?;
    name_version(writer, profile, entity, name)?;
    Ok(profile)
}

fn join(writer: &Writer<'_>, profile: i64, entity: i64) -> Result<()> {
    writer
        .prepare_cached(
            "INSERT INTO entity_profile_member(profile_row_id, entity_row_id, known_from)
         VALUES (?, ?, ?)",
        )?
        .execute(params![profile, entity, writer.now()])?;
    Ok(())
}

fn name_version(writer: &Writer<'_>, profile: i64, creator: i64, name: &str) -> Result<()> {
    let row = writer.prepare_cached(
        "INSERT INTO entity_profile_name(profile_row_id, creator_entity_row_id, name, name_key, known_from)
         VALUES (?, ?, ?, ?, ?) RETURNING row_id",
    )?.query_row(params![profile, creator, name, name_key(name), writer.now()], |row| row.get(0))?;
    index_knowledge(writer, KnowledgeText::ProfileName, row, name)
}

pub(crate) fn move_to(
    writer: &Writer<'_>,
    source: Membership,
    entity: i64,
    profile: i64,
) -> Result<()> {
    leave(writer, source, entity)?;
    join(writer, profile, entity)
}

pub(crate) fn leave(writer: &Writer<'_>, source: Membership, entity: i64) -> Result<()> {
    writer
        .prepare_cached("UPDATE entity_profile_member SET known_to = ? WHERE row_id = ?")?
        .execute(params![writer.now(), source.row])?;
    // The current name's owner is a current member. If that invariant is broken,
    // scanning an empty profile is still correct; it only costs time.
    let remains = match current_name_version(writer, source.profile, entity)? {
        Some(version) => hand_over_name(writer, source.profile, version, Departure::Move)?,
        None => true,
    };
    if remains {
        clear_reopened_pair_failures(writer, entity, source.profile)?;
    }
    Ok(())
}

const REOPENED_PAIR_SOURCES: &str = "SELECT s.scope_id, s.row_id
     FROM entity AS departing
     CROSS JOIN entity_candidate AS c INDEXED BY sqlite_autoindex_entity_candidate_1
       ON c.left_entity_row_id = departing.row_id
     CROSS JOIN entity AS s ON s.row_id = c.right_entity_row_id AND s.scope_id = departing.scope_id
     CROSS JOIN entity_profile_member AS m ON m.entity_row_id = s.row_id AND m.known_to IS NULL
     WHERE departing.row_id = ? AND c.compared_mark IS NULL
       AND s.known_from IS NOT NULL AND m.profile_row_id = ?";

fn clear_reopened_pair_failures(writer: &Writer<'_>, departing: i64, profile: i64) -> Result<()> {
    let mut select = writer.prepare_cached(REOPENED_PAIR_SOURCES)?;
    let mut rows = select.query(params![departing, profile])?;
    let mut clear = writer.prepare_cached(
        "DELETE FROM llm_failure WHERE stage = ? AND scope_id = ? AND target_key = ?",
    )?;
    while let Some(row) = rows.next()? {
        writer.check()?;
        clear.execute(params![
            Stage::Entity.as_str(),
            row.get::<_, ScopeId>(0)?,
            TargetKey::of_entity_source(row.get(1)?),
        ])?;
    }
    Ok(())
}

/// Returns whether a name version was written and should generate candidates.
pub(crate) fn rename_singleton(
    writer: &Writer<'_>,
    profile: i64,
    creator: i64,
    name: &str,
) -> Result<bool> {
    let version: Option<i64> = writer
        .prepare_cached(
            "SELECT n.row_id FROM entity_profile_name AS n
         WHERE n.profile_row_id = ?1 AND n.known_to IS NULL
           AND n.creator_entity_row_id = ?2 AND n.name <> ?3
           AND NOT EXISTS (
               SELECT 1 FROM entity_profile_member AS m
               WHERE m.profile_row_id = ?1 AND m.known_to IS NULL AND m.entity_row_id <> ?2
           )",
        )?
        .query_row(params![profile, creator, name], |row| row.get(0))
        .optional()?;
    let Some(version) = version else {
        return Ok(false);
    };
    writer
        .prepare_cached("UPDATE entity_profile_name SET known_to = ?1 WHERE row_id = ?2")?
        .execute(params![writer.now(), version])?;
    name_version(writer, profile, creator, name)?;
    Ok(true)
}

#[derive(Clone, Copy)]
enum Departure {
    Move,
    Forget,
}

fn current_name_version(writer: &Writer<'_>, profile: i64, creator: i64) -> Result<Option<i64>> {
    Ok(writer
        .prepare_cached(
            "SELECT row_id FROM entity_profile_name
         WHERE profile_row_id = ? AND known_to IS NULL AND creator_entity_row_id = ?",
        )?
        .query_row(params![profile, creator], |row| row.get(0))
        .optional()?)
}

fn hand_over_name(
    writer: &Writer<'_>,
    profile: i64,
    version: i64,
    departure: Departure,
) -> Result<bool> {
    match departure {
        Departure::Move => {
            writer
                .prepare_cached("UPDATE entity_profile_name SET known_to = ? WHERE row_id = ?")?
                .execute(params![writer.now(), version])?;
        }
        Departure::Forget => delete_name(writer, version)?,
    }
    let next: Option<(i64, String)> = writer
        .prepare_cached(
            "SELECT e.row_id, e.name FROM entity_profile_member AS m
         CROSS JOIN entity AS e ON e.row_id = m.entity_row_id
         WHERE m.profile_row_id = ? AND m.known_to IS NULL ORDER BY m.entity_row_id LIMIT 1",
        )?
        .query_row([profile], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    if let Some((entity, name)) = next {
        name_version(writer, profile, entity, &name)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

pub(crate) fn delete_name(writer: &Writer<'_>, version: i64) -> Result<()> {
    unindex_knowledge(writer, KnowledgeText::ProfileName, version)?;
    if writer
        .prepare_cached("DELETE FROM entity_profile_name WHERE row_id = ?")?
        .execute([version])?
        != 0
    {
        writer.mark_deleted();
    }
    Ok(())
}

pub(crate) fn forget(writer: &Writer<'_>, entity: i64) -> Result<()> {
    let mut affected = BTreeSet::new();
    let mut remove_members = writer.prepare_cached(
        "DELETE FROM entity_profile_member WHERE entity_row_id = ? RETURNING profile_row_id",
    )?;
    let mut rows = remove_members.query([entity])?;
    while let Some(row) = rows.next()? {
        writer.check()?;
        affected.insert(row.get::<_, i64>(0)?);
    }
    drop(rows);

    let mut names = writer.prepare_cached(
        "SELECT row_id, profile_row_id, known_to IS NULL FROM entity_profile_name
         WHERE creator_entity_row_id = ?",
    )?;
    let versions = names
        .query_map([entity], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, bool>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (version, profile, current) in versions {
        writer.check()?;
        affected.insert(profile);
        if current {
            let _ = hand_over_name(writer, profile, version, Departure::Forget)?;
        } else {
            delete_name(writer, version)?;
        }
    }

    let mut remove_profile = writer.prepare_cached(
        "DELETE FROM entity_profile WHERE row_id = ?1
         AND NOT EXISTS (SELECT 1 FROM entity_profile_member WHERE profile_row_id = ?1)
         AND NOT EXISTS (SELECT 1 FROM entity_profile_name WHERE profile_row_id = ?1)",
    )?;
    for profile in affected {
        writer.check()?;
        remove_profile.execute([profile])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::REOPENED_PAIR_SOURCES;
    use crate::Cancel;
    use crate::testing::TestDb;

    #[test]
    fn departure_uses_the_left_entity_unique_index_range() {
        let db = TestDb::new();
        let plan = db
            .read(&Cancel::new(), |reader| {
                let mut select =
                    reader.prepare(&format!("EXPLAIN QUERY PLAN {REOPENED_PAIR_SOURCES}"))?;
                Ok(select
                    .query_map([1, 1], |row| row.get::<_, String>(3))?
                    .collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .unwrap();
        assert_eq!(
            plan,
            [
                "SEARCH departing USING INTEGER PRIMARY KEY (rowid=?)",
                "SEARCH c USING INDEX sqlite_autoindex_entity_candidate_1 (left_entity_row_id=?)",
                "SEARCH s USING INTEGER PRIMARY KEY (rowid=?)",
                "SEARCH m USING INDEX entity_profile_member_current (entity_row_id=?)",
            ]
        );
    }
}
