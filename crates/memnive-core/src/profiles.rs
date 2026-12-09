//! Listing shared profiles by their newest visible membership.

pub(crate) mod cursor;

use crate::find::{entity_terms_json, matching_entities_sql};
use crate::hash::FieldHasher;
use crate::knowledge::{
    collect,
    visibility::{open_at, published_at},
};
use crate::text::{
    index::{Combine, KnowledgeText, match_expression},
    validate_text,
    words::words,
};
use crate::types::{DEFAULT_LIMIT, checked_limit};
use crate::{Cancel, Core, EntityId, EnvironmentId, Error, Result, ScopeId};
use cursor::{Key, Page};
use rusqlite::named_params;

/// The input of `profiles`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProfilesInput {
    /// The Scopes to read.
    pub scope_ids: Vec<ScopeId>,
    /// Words that one member Entity, or the profile's name, must all
    /// contain. Every profile when absent.
    pub words: Option<String>,
    /// The record time; the time of the last write when absent. Pass the
    /// same option on continuation, even when it was clamped.
    pub known_at: Option<i64>,
    /// The most profiles (1 to 100; 20 when absent).
    pub limit: Option<u32>,
    /// The cursor of the previous page.
    pub cursor: Option<String>,
}

/// One shared profile, with an Entity to read its history from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileHit {
    /// The Environment of the representative Entity.
    pub environment_id: EnvironmentId,
    /// The Scope of the profile.
    pub scope_id: ScopeId,
    /// A member Entity. Pass it to `profile_history`.
    pub entity: EntityId,
    /// The name of that Entity.
    pub entity_name: String,
    /// The profile's name at the record time, if it still exists.
    pub name: Option<String>,
    /// How many Entities belonged to the profile at the record time.
    pub entities: u32,
    /// When an Entity last joined the profile, in UTC Unix milliseconds.
    pub at: i64,
}

/// One page of `profiles`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfilesOutput {
    /// The profiles, the one an Entity joined last first.
    pub hits: Vec<ProfileHit>,
    /// The record time that was used.
    pub known_at: i64,
    /// The cursor of the next page, if there is one.
    pub next_cursor: Option<String>,
}

impl Core {
    /// Lists shared profiles by their newest current membership at a record time.
    ///
    /// # Errors
    /// Returns input, Scope, cancellation and continuation errors as in [`Core::find`].
    pub fn profiles(&self, input: &ProfilesInput, cancel: &Cancel) -> Result<ProfilesOutput> {
        cancel.check()?;
        let limit = checked_limit(input.limit.unwrap_or(DEFAULT_LIMIT))?;
        if let Some(text) = &input.words {
            validate_text("words", text, usize::MAX)?;
        }
        let mut scopes = input.scope_ids.clone();
        scopes.sort_unstable();
        scopes.dedup();
        let mut hash = FieldHasher::new("profiles-v1");
        hash.bytes(&(scopes.len() as u64).to_le_bytes());
        for scope in &scopes {
            cancel.check()?;
            hash.bytes(scope.as_bytes());
        }
        let fingerprint = hash
            .optional(input.words.as_deref().map(str::as_bytes))
            .optional_int(input.known_at)
            .finish();
        let page = Page::new(
            "profiles:",
            input.known_at,
            fingerprint,
            input.cursor.as_deref(),
        )?;
        let terms = if let Some(text) = &input.words {
            words(text)?
        } else {
            Vec::new()
        };
        let expression = match_expression(&terms, Combine::All);
        let matching = entity_terms_json(&terms, || cancel.check())?;
        let scope_list =
            serde_json::to_string(&scopes.iter().map(ToString::to_string).collect::<Vec<_>>())
                .map_err(|_| Error::Corrupt("failed to encode profile Scopes"))?;
        self.read(cancel, |reader| {
            let (known_at, restore_id) = page.snapshot(reader, &scopes)?;
            let mut output = ProfilesOutput {
                hits: Vec::new(),
                known_at,
                next_cursor: None,
            };
            if scopes.is_empty() || (input.words.is_some() && expression.is_none()) {
                return Ok(output);
            }
            let after = page.after();
            let mut rows = collect(
                reader,
                &profiles_sql(),
                named_params! {
                    ":known_at": known_at, ":scopes": scope_list, ":matching": matching,
                    ":name_match": expression, ":last_at": after.map(|key| key.at),
                    ":last_row": after.map(|key| key.row), ":take": limit + 1,
                },
                |row| {
                    let key = Key {
                        at: row.get(0)?,
                        row: row.get(1)?,
                    };
                    let hit = ProfileHit {
                        at: key.at,
                        scope_id: row.get(2)?,
                        entity: row.get(3)?,
                        entity_name: row.get(4)?,
                        name: row.get(5)?,
                        entities: row.get(6)?,
                        environment_id: row.get(7)?,
                    };
                    Ok((key, hit))
                },
            )?;
            if rows.len() > limit as usize {
                rows.truncate(limit as usize);
                output.next_cursor =
                    Some(page.next(rows[limit as usize - 1].0, known_at, restore_id)?);
            }
            output.hits = rows.into_iter().map(|(_, hit)| hit).collect();
            Ok(output)
        })
    }
}

fn profiles_sql() -> String {
    // rank supplies the pagination key. preferred picks the representative even
    // when only an older member matches the words.
    format!(
        "WITH members AS (
        SELECT p.row_id AS profile, p.scope_id, e.row_id AS entity, m.known_from AS joined,
               :name_match IS NOT NULL AND e.row_id IN ({matches}) AS matched
        FROM entity_profile p JOIN entity_profile_member m ON m.profile_row_id = p.row_id
        JOIN entity e ON e.row_id = m.entity_row_id AND e.scope_id = p.scope_id
        WHERE p.scope_id IN (SELECT s.scope_id FROM json_each(:scopes)
            JOIN scope s ON s.scope_id = unhex(value, '-') AND s.name IS NOT NULL)
        AND {membership} AND {published}
    ), ranked AS (
        SELECT *, count(*) OVER (PARTITION BY profile) AS total,
               row_number() OVER (PARTITION BY profile ORDER BY joined DESC, entity DESC) AS rank,
               first_value(entity) OVER preferred AS selected,
               first_value(matched) OVER preferred AS any_match
        FROM members WINDOW preferred AS (PARTITION BY profile ORDER BY matched DESC, joined DESC, entity DESC)
    )
    SELECT r.joined, r.entity, r.scope_id, e.entity_id, e.name, n.name, r.total, e.environment_id
    FROM ranked r JOIN entity e ON e.row_id = r.selected
    LEFT JOIN entity_profile_name n ON n.profile_row_id = r.profile AND {name_open}
    WHERE r.rank = 1 AND (:last_at IS NULL OR (r.joined, r.entity) < (:last_at, :last_row))
    AND (:name_match IS NULL OR r.any_match OR n.row_id IN (
        SELECT k.record_row_id FROM knowledge_fts JOIN knowledge_text k ON k.row_id = knowledge_fts.rowid
        WHERE knowledge_fts MATCH :name_match AND k.kind = '{name_kind}'))
    ORDER BY r.joined DESC, r.entity DESC LIMIT :take",
        matches = matching_entities_sql(),
        membership = open_at("m"),
        published = published_at("e"),
        name_open = open_at("n"),
        name_kind = KnowledgeText::ProfileName.as_str(),
    )
}

#[cfg(test)]
mod tests;
