//! Temporal membership and names for shared Entity profiles.

use crate::db::Writer;
use crate::error::Result;
use crate::ids::ScopeId;
use crate::llm::name_key;
use crate::text::index::{KnowledgeText, index_knowledge, unindex_knowledge};
use rusqlite::{OptionalExtension, params};
use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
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
    if let Some(version) = current_name_version(writer, source.profile, entity)? {
        hand_over_name(writer, source.profile, version, Departure::Move)?;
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
) -> Result<()> {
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
    }
    Ok(())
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
            hand_over_name(writer, profile, version, Departure::Forget)?;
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
