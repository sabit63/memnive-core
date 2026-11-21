//! Generates and versions a shared profile over a consistent same component.

#[cfg(test)]
mod tests;

use super::entity::{Graph, judge};
use super::{LlmWork, Object, ReadView, Rebuilt, SaveLlmOutcome, Ticket, nullable, prompt};
use crate::db::{Reader, Writer, known_at};
use crate::error::Result;
use crate::hash::FieldHasher;
use crate::ids::{EntityId, ScopeId};
use crate::text::index::{KnowledgeText, index_knowledge};
use crate::text::validate_text;
use crate::types::Stage;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const NAME_CHARS: usize = 512;
const DESCRIPTION_BYTES: usize = 16 * 1024;

/// The original wording of an Entity in the profile's component.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(in crate::llm) struct ProfileEntity {
    /// The call-local Entity ID.
    pub(in crate::llm) id: String,
    /// The original name.
    pub(in crate::llm) name: String,
    /// The original description.
    pub(in crate::llm) description: Option<String>,
}

/// The structured input for one shared Entity profile.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(in crate::llm) struct ProfileInput {
    /// All members of the component, in persistent Entity ID order.
    pub(in crate::llm) entities: Vec<ProfileEntity>,
}

pub(super) struct Prepared {
    pub(super) input: ProfileInput,
    members: Vec<i64>,
    fingerprint: [u8; 32],
    previous: Vec<OpenProfile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileResponse {
    name: String,
    #[serde(deserialize_with = "nullable")]
    description: Option<String>,
}

#[derive(Clone, Copy)]
struct OpenProfile {
    row: i64,
    fingerprint: [u8; 32],
}

type OpenProfiles = BTreeMap<Vec<i64>, Vec<OpenProfile>>;

pub(super) fn list(reader: &Reader<'_>, scopes: &[ScopeId], limit: u32) -> Result<Vec<LlmWork>> {
    let prompt = prompt::for_stage(Stage::Profile).fingerprint();
    let db = ReadView::Reader(reader);
    let at = known_at(reader, None)?;
    let mut pending = Vec::new();
    for &scope in scopes {
        reader.check()?;
        let graph = Graph::load(&db, scope, at)?;
        let failed = judge::failures(&db, scope, Stage::Profile)?;
        let open = open_profiles(&db, scope)?;
        for members in graph.groups() {
            reader.check()?;
            let key = judge::profile_key(&db, members)?;
            if failed.contains(&key) {
                continue;
            }
            if let Some(profiles) = open.get(members) {
                let (_, fingerprint) = profile_input(&db, scope, at, members, prompt)?;
                if profiles
                    .iter()
                    .any(|profile| profile.fingerprint == fingerprint)
                {
                    continue;
                }
            }
            pending.push(judge::work(scope, key));
            if pending.len() == limit as usize {
                return Ok(pending);
            }
        }
    }
    Ok(pending)
}

pub(super) fn prepare(db: &ReadView<'_>, ticket: &Ticket) -> Result<Option<Rebuilt<Prepared>>> {
    let at = known_at(db, None)?;
    let prompt = prompt::for_stage(Stage::Profile).fingerprint();
    let graph = Graph::load(db, ticket.scope_id, at)?;
    for members in graph.groups() {
        db.check()?;
        if judge::profile_key(db, members)? != ticket.target_key {
            continue;
        }
        let (input, fingerprint) = profile_input(db, ticket.scope_id, at, members, prompt)?;
        let previous = open_profiles(db, ticket.scope_id)?
            .remove(members)
            .unwrap_or_default();
        if previous
            .iter()
            .any(|profile| profile.fingerprint == fingerprint)
        {
            return Ok(None);
        }
        let mut records = FieldHasher::new("profile-preparation-records");
        records.bytes(&fingerprint);
        for profile in &previous {
            db.check()?;
            records.int(profile.row).bytes(&profile.fingerprint);
        }
        return judge::rebuilt(ticket, input, &mut records, None, |input| Prepared {
            input,
            members: members.to_vec(),
            fingerprint,
            previous,
        });
    }
    Ok(None)
}

fn profile_input(
    db: &ReadView<'_>,
    scope: ScopeId,
    at: i64,
    members: &[i64],
    prompt: [u8; 32],
) -> Result<(ProfileInput, [u8; 32])> {
    let mut statement = db.prepare_cached(
        "SELECT entity_id, name, description FROM entity
         WHERE row_id = ? AND scope_id = ? AND known_from <= ?",
    )?;
    let mut originals = Vec::with_capacity(members.len());
    for &member in members {
        db.check()?;
        let (id, name, description): (EntityId, String, Option<String>) = statement
            .query_row(params![member, scope, at], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?;
        originals.push((id, member, name, description));
    }
    originals.sort_unstable_by_key(|(id, ..)| *id.as_bytes());
    let mut fingerprint = FieldHasher::new("entity-profile-input");
    fingerprint.bytes(&prompt);
    let mut entities = Vec::with_capacity(members.len());
    for (index, (id, member, name, description)) in originals.into_iter().enumerate() {
        db.check()?;
        fingerprint
            .int(member)
            .bytes(id.as_bytes())
            .text(&name)
            .optional(description.as_deref().map(str::as_bytes));
        entities.push(ProfileEntity {
            id: format!("e{}", index + 1),
            name,
            description,
        });
    }
    Ok((ProfileInput { entities }, fingerprint.finish()))
}

fn open_profiles(db: &ReadView<'_>, scope: ScopeId) -> Result<OpenProfiles> {
    let mut statement = db.prepare_cached(
        "SELECT p.row_id, p.input_fingerprint, m.entity_row_id
         FROM entity_profile AS p LEFT JOIN entity_profile_member AS m ON m.profile_row_id = p.row_id
         WHERE p.scope_id = ? AND p.known_to IS NULL ORDER BY p.row_id, m.entity_row_id",
    )?;
    let mut rows = statement.query([scope])?;
    let mut profiles = OpenProfiles::new();
    let mut current: Option<(OpenProfile, Vec<i64>)> = None;
    while let Some(row) = rows.next()? {
        db.check()?;
        let id = row.get(0)?;
        if current
            .as_ref()
            .is_none_or(|(profile, _)| profile.row != id)
        {
            if let Some((profile, members)) = current.take() {
                profiles.entry(members).or_default().push(profile);
            }
            current = Some((
                OpenProfile {
                    row: id,
                    fingerprint: row.get(1)?,
                },
                Vec::new(),
            ));
        }
        if let Some((_, members)) = &mut current {
            members.extend(row.get::<_, Option<i64>>(2)?);
        }
    }
    if let Some((profile, members)) = current {
        profiles.entry(members).or_default().push(profile);
    }
    Ok(profiles)
}

pub(super) fn close_invalid(writer: &Writer<'_>, scope: ScopeId, at: i64, now: i64) -> Result<()> {
    let db = ReadView::Writer(writer);
    let open = open_profiles(&db, scope)?;
    if open.is_empty() {
        return Ok(());
    }
    let graph = Graph::load(&db, scope, at)?;
    for (members, profiles) in open {
        writer.check()?;
        if !graph.contains(&members) {
            close(writer, &profiles, now)?;
        }
    }
    Ok(())
}

fn close(writer: &Writer<'_>, profiles: &[OpenProfile], now: i64) -> Result<()> {
    let mut statement =
        writer.prepare_cached("UPDATE entity_profile SET known_to = ? WHERE row_id = ?")?;
    for profile in profiles {
        writer.check()?;
        statement.execute(params![now, profile.row])?;
    }
    Ok(())
}

pub(super) fn save(
    writer: &Writer<'_>,
    ticket: &Ticket,
    prepared: Prepared,
    response: &str,
) -> Result<SaveLlmOutcome> {
    let Ok(Object(response)) = serde_json::from_str::<Object<ProfileResponse>>(response) else {
        return Ok(SaveLlmOutcome::Invalid);
    };
    let description = response.description.as_deref();
    if validate_text("name", &response.name, NAME_CHARS).is_err()
        || description.is_some_and(|text| {
            text.len() > DESCRIPTION_BYTES
                || validate_text("description", text, DESCRIPTION_BYTES).is_err()
        })
    {
        return Ok(SaveLlmOutcome::Invalid);
    }
    let mut name_matches = false;
    let mut had_description = false;
    for member in &prepared.input.entities {
        writer.check()?;
        name_matches |= member.name == response.name;
        had_description |= member.description.is_some();
    }
    if !name_matches || (description.is_some() && !had_description) {
        return Ok(SaveLlmOutcome::Invalid);
    }

    let now = writer.now();
    close(writer, &prepared.previous, now)?;
    writer.execute(
        "INSERT INTO entity_profile(scope_id, name, description, input_fingerprint, known_from)
         VALUES (?, ?, ?, ?, ?)",
        params![
            ticket.scope_id,
            response.name,
            description,
            prepared.fingerprint,
            now
        ],
    )?;
    let profile = writer.last_insert_rowid();
    let mut insert = writer.prepare_cached(
        "INSERT INTO entity_profile_member(profile_row_id, entity_row_id) VALUES (?, ?)",
    )?;
    for member in prepared.members {
        writer.check()?;
        insert.execute(params![profile, member])?;
    }
    index_knowledge(writer, KnowledgeText::ProfileName, profile, &response.name)?;
    if let Some(text) = description {
        index_knowledge(writer, KnowledgeText::ProfileDescription, profile, text)?;
    }
    Ok(SaveLlmOutcome::Published)
}
