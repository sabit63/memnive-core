//! Compares a published Entity with the profiles of its candidate matches.

#[path = "judge.rs"]
pub(super) mod judge;

mod candidates;
pub(super) mod input;

#[cfg(test)]
mod tests;

pub(crate) use candidates::{insert_pair, write_name_candidates};

use super::{
    LlmRejection, LlmWork, Object, PreparedLlmInput, ReadView, SaveLlmOutcome, Ticket, nullable,
};
use crate::db::{Reader, Writer};
use crate::entity_profiles::{self, Membership};
use crate::error::Result;
use crate::ids::{ScopeId, TargetKey};
use crate::types::Stage;
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use std::collections::{BTreeSet, HashMap, HashSet};

/// Normalizes an Entity or profile name for exact name matching.
pub(crate) fn name_key(name: &str) -> String {
    name.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn pending_condition(pair: &str, source_membership: &str, match_membership: &str) -> String {
    format!(
        "(({pair}.compared_mark IS NULL
              AND {source_membership}.profile_row_id <> {match_membership}.profile_row_id)
           OR {pair}.compared_mark <> :mark)"
    )
}

fn pending_entities_sql() -> &'static str {
    "SELECT right_entity_row_id FROM (
         SELECT right_entity_row_id
         FROM entity_candidate INDEXED BY entity_candidate_by_mark
         WHERE scope_id = :scope AND compared_mark IS NULL
         ORDER BY right_entity_row_id
     )
     UNION ALL
     SELECT right_entity_row_id
     FROM entity_candidate INDEXED BY entity_candidate_by_mark
     WHERE scope_id = :scope AND compared_mark < :mark
     UNION ALL
     SELECT right_entity_row_id
     FROM entity_candidate INDEXED BY entity_candidate_by_mark
     WHERE scope_id = :scope AND compared_mark > :mark"
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ProfileMatch {
    profile: i64,
    name_version: i64,
    pairs: Vec<Pair>,
    extra_members: Vec<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Pair {
    row: i64,
    member: i64,
}

/// Exact pair rows fix the request IDs, or the complete pending snapshot without a request.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct ComparisonTicket {
    restore_id: [u8; 16],
    mark: [u8; 32],
    source: Membership,
    matches: Vec<ProfileMatch>,
    /// The largest pair row ID for this source at preparation, or `None` if it has no pairs.
    /// The failure check uses it to detect pairs added after preparation.
    pub(super) newest_pair_row_id: Option<i64>,
    /// The source Claims quoted in the request. `None` means no request was made.
    source_claims: Option<Vec<i64>>,
    member_claims: Vec<i64>,
}

impl ComparisonTicket {
    pub(super) fn has_input(&self) -> bool {
        self.source_claims.is_some()
    }

    pub(super) fn entity_rows(&self, w: &Writer<'_>, source: i64) -> Result<BTreeSet<i64>> {
        let mut entities = BTreeSet::from([source]);
        let mut creator = w.prepare_cached(
            "SELECT creator_entity_row_id FROM entity_profile_name WHERE row_id = ?",
        )?;
        for profile in &self.matches {
            w.check()?;
            entities.insert(creator.query_row([profile.name_version], |r| r.get(0))?);
            entities.extend(profile.pairs.iter().map(|pair| pair.member));
            entities.extend(&profile.extra_members);
        }
        Ok(entities)
    }
    pub(super) fn claim_rows(&self) -> impl Iterator<Item = i64> + '_ {
        self.source_claims
            .iter()
            .flatten()
            .chain(&self.member_claims)
            .copied()
    }
}
fn source_membership(db: &ReadView<'_>, scope: ScopeId, source: i64) -> Result<Option<Membership>> {
    Ok(db
        .prepare_cached(
            "SELECT m.row_id, m.profile_row_id FROM entity AS e
         CROSS JOIN entity_profile_member AS m ON m.entity_row_id = e.row_id AND m.known_to IS NULL
         WHERE e.row_id = ? AND e.scope_id = ? AND e.known_from IS NOT NULL",
        )?
        .query_row(params![source, scope], |row| {
            Ok(Membership {
                row: row.get(0)?,
                profile: row.get(1)?,
            })
        })
        .optional()?)
}

fn readiness_sql() -> String {
    // The nested scan asks whether each matched Entity is itself a source of
    // pending pairs. Both scans follow the index starting with the source.
    format!(
        "SELECT c.row_id, e.row_id, m.profile_row_id, n.row_id,
            EXISTS (SELECT 1 FROM entity_candidate AS c2
                    CROSS JOIN entity AS e2 ON e2.row_id = c2.left_entity_row_id
                    CROSS JOIN entity_profile_member AS m2 ON m2.entity_row_id = e2.row_id AND m2.known_to IS NULL
                    WHERE c2.right_entity_row_id = e.row_id AND e2.scope_id = e.scope_id
                      AND e2.known_from IS NOT NULL AND {dependency_pending})
         FROM entity AS s
         CROSS JOIN entity_profile_member AS p ON p.entity_row_id = s.row_id AND p.known_to IS NULL
         CROSS JOIN entity_candidate AS c ON c.right_entity_row_id = s.row_id
         CROSS JOIN entity AS e ON e.row_id = c.left_entity_row_id AND e.scope_id = s.scope_id
         CROSS JOIN entity_profile_member AS m ON m.entity_row_id = e.row_id AND m.known_to IS NULL
         CROSS JOIN entity_profile_name AS n ON n.profile_row_id = m.profile_row_id AND n.known_to IS NULL
         WHERE s.row_id = :source AND s.scope_id = :scope
           AND s.known_from IS NOT NULL AND e.known_from IS NOT NULL AND {pending}
         ORDER BY c.left_entity_row_id",
        dependency_pending = pending_condition("c2", "m", "m2"),
        pending = pending_condition("c", "p", "m"),
    )
}

const NEWEST_PAIR_ROW_ID_SQL: &str =
    "SELECT max(row_id) FROM entity_candidate INDEXED BY entity_candidate_by_right
     WHERE right_entity_row_id = ?";

const EXTRA_MEMBER_PROFILE_SQL: &str =
    "SELECT profile_row_id FROM entity_profile_member WHERE entity_row_id = ? AND known_to IS NULL";

pub(super) fn newest_pair_row_id(db: &ReadView<'_>, source: i64) -> Result<Option<i64>> {
    Ok(db
        .prepare_cached(NEWEST_PAIR_ROW_ID_SQL)?
        .query_row([source], |row| row.get(0))?)
}

fn ready_matches(
    db: &ReadView<'_>,
    scope: ScopeId,
    source: i64,
    mark: [u8; 32],
    failed: &BTreeSet<TargetKey>,
) -> Result<Vec<ProfileMatch>> {
    let mut query = db.prepare_cached(&readiness_sql())?;
    let mut rows = query.query(rusqlite::named_params! {
        ":source": source, ":scope": scope, ":mark": mark
    })?;
    let mut matches: Vec<ProfileMatch> = Vec::new();
    let mut by_profile = HashMap::new();
    while let Some(row) = rows.next()? {
        db.check()?;
        let pair = Pair {
            row: row.get(0)?,
            member: row.get(1)?,
        };
        if row.get::<_, bool>(4)? && !failed.contains(&TargetKey::of_entity_source(pair.member)) {
            return Ok(Vec::new());
        }
        let profile = row.get(2)?;
        let index: usize = *by_profile.entry(profile).or_insert(matches.len());
        if index == matches.len() {
            matches.push(ProfileMatch {
                profile,
                name_version: row.get(3)?,
                pairs: Vec::new(),
                extra_members: Vec::new(),
            });
        }
        matches[index].pairs.push(pair);
    }
    Ok(matches)
}

pub(super) fn list(reader: &Reader<'_>, scopes: &[ScopeId], limit: u32) -> Result<Vec<LlmWork>> {
    let db = ReadView::Reader(reader);
    let mut work = Vec::new();
    let mut select = reader.prepare_cached(pending_entities_sql())?;
    for &scope in scopes {
        reader.check()?;
        let mark = judge::judgment_mark(reader, scope, Stage::Entity)?;
        let failed = judge::failures(&db, scope, Stage::Entity)?;
        let mut seen = HashSet::new();
        let mut rows = select.query(rusqlite::named_params! { ":scope": scope, ":mark": mark })?;
        while let Some(row) = rows.next()? {
            reader.check()?;
            let source = row.get(0)?;
            if !seen.insert(source) || failed.contains(&TargetKey::of_entity_source(source)) {
                continue;
            }
            if !ready_matches(&db, scope, source, mark, &failed)?.is_empty() {
                work.push(judge::work(scope, TargetKey::of_entity_source(source)));
                if work.len() == limit as usize {
                    return Ok(work);
                }
            }
        }
    }
    Ok(work)
}

pub(super) fn prepare(db: &ReadView<'_>, mut ticket: Ticket) -> Result<Option<PreparedLlmInput>> {
    let Some(entity) = ticket.target_key.entity_source() else {
        return Ok(None);
    };
    let scope = ticket.scope_id;
    let mark = judge::judgment_mark(db, scope, Stage::Entity)?;
    let failed = judge::failures(db, scope, Stage::Entity)?;
    let matches = ready_matches(db, scope, entity, mark, &failed)?;
    if matches.is_empty() {
        return Ok(None);
    }
    let restore_id = crate::db::core_state(db)?.restore_id;
    let source = source_membership(db, scope, entity)?
        .ok_or(crate::Error::Corrupt("published Entity membership"))?;
    let evidence = input::render(db, scope, entity, &matches, ticket.markdown_limit())?;
    let (markdown, matches, source_claims, member_claims) = match evidence {
        Some(data) => (
            Some(data.markdown),
            data.shown,
            Some(data.source_claims),
            data.member_claims,
        ),
        None => (None, matches, None, Vec::new()),
    };
    ticket.entity_comparison = Some(ComparisonTicket {
        restore_id,
        mark,
        source,
        matches,
        newest_pair_row_id: newest_pair_row_id(db, entity)?,
        source_claims,
        member_claims,
    });
    Ok(Some(PreparedLlmInput::new(ticket, markdown)))
}

pub(super) fn matches_ticket(writer: &Writer<'_>, ticket: &Ticket) -> Result<bool> {
    let (Some(data), Some(source)) = (&ticket.entity_comparison, ticket.target_key.entity_source())
    else {
        return Ok(false);
    };
    let db = ReadView::Writer(writer);
    if data.restore_id != crate::db::core_state(writer)?.restore_id
        || data.mark != judge::judgment_mark(writer, ticket.scope_id, Stage::Entity)?
        || source_membership(&db, ticket.scope_id, source)? != Some(data.source)
    {
        return Ok(false);
    }
    let mut select = writer.prepare_cached(&format!(
        "SELECT m.profile_row_id, n.row_id
         FROM entity_candidate AS c
         CROSS JOIN entity AS e ON e.row_id = c.left_entity_row_id
         CROSS JOIN entity_profile_member AS m ON m.entity_row_id = e.row_id AND m.known_to IS NULL
         CROSS JOIN entity_profile_member AS p ON p.row_id = :membership
         CROSS JOIN entity_profile_name AS n ON n.profile_row_id = m.profile_row_id AND n.known_to IS NULL
         WHERE c.row_id = :pair AND c.right_entity_row_id = :source AND e.row_id = :member
           AND e.scope_id = :scope AND e.known_from IS NOT NULL AND {}",
        pending_condition("c", "p", "m"),
    ))?;
    let mut member_profile = writer.prepare_cached(EXTRA_MEMBER_PROFILE_SQL)?;
    for profile in &data.matches {
        for pair in &profile.pairs {
            writer.check()?;
            let found = select
                .query_row(
                    rusqlite::named_params! {
                        ":membership": data.source.row, ":pair": pair.row, ":source": source,
                        ":member": pair.member, ":scope": ticket.scope_id, ":mark": data.mark,
                    },
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if found != Some((profile.profile, profile.name_version)) {
                return Ok(false);
            }
        }
        for &member in &profile.extra_members {
            writer.check()?;
            let current: Option<i64> = member_profile
                .query_row([member], |row| row.get(0))
                .optional()?;
            if current != Some(profile.profile) {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EntityResponse {
    #[serde(deserialize_with = "nullable")]
    profile_id: Option<String>,
    #[serde(deserialize_with = "nullable")]
    name: Option<String>,
}

enum Choice {
    Existing(usize),
    New(String),
}

fn choice(response: &str, candidates: usize) -> std::result::Result<Choice, LlmRejection> {
    let Object(response) = serde_json::from_str::<Object<EntityResponse>>(response)
        .map_err(|_| LlmRejection::JsonInvalid)?;
    match (response.profile_id, response.name) {
        (Some(id), None) => {
            if !super::short_id(&id, 'p') {
                return Err(LlmRejection::UnknownReference);
            }
            let index = id[1..]
                .parse::<usize>()
                .ok()
                .and_then(|n| n.checked_sub(1))
                .filter(|&index| index < candidates)
                .ok_or(LlmRejection::UnknownReference)?;
            Ok(Choice::Existing(index))
        }
        (None, Some(name)) => {
            if name.trim().is_empty() || name.contains('\0') || name.chars().count() > 512 {
                return Err(LlmRejection::TextInvalid);
            }
            Ok(Choice::New(name))
        }
        _ => Err(LlmRejection::ChoiceInvalid),
    }
}

fn validated_choice(
    writer: &Writer<'_>,
    data: &ComparisonTicket,
    source: i64,
    response: &str,
) -> Result<std::result::Result<Choice, LlmRejection>> {
    let Some(source_claims) = data.source_claims.as_deref() else {
        return Ok(Err(LlmRejection::NoInput));
    };
    let choice = match choice(response, data.matches.len()) {
        Ok(choice) => choice,
        Err(reason) => return Ok(Err(reason)),
    };
    if let Choice::New(name) = &choice
        && !input::source_contains(writer, source, source_claims, name)?
    {
        return Ok(Err(LlmRejection::NameNotGrounded));
    }
    Ok(Ok(choice))
}

#[cfg(test)]
pub(in crate::llm) fn accepts_prepared_response(
    writer: &Writer<'_>,
    ticket: &Ticket,
    response: &str,
) -> Result<bool> {
    let data = ticket.entity_comparison.as_ref().expect("Entity ticket");
    let source = ticket.target_key.entity_source().expect("Entity source");
    Ok(validated_choice(writer, data, source, response)?.is_ok())
}

#[cfg(test)]
pub(in crate::llm) fn accepts_response(input: &input::EntityInput, response: &str) -> bool {
    match choice(response, input.candidates.len()) {
        Ok(Choice::Existing(_)) => true,
        Ok(Choice::New(name)) => {
            let source = &input.source;
            let contains = |text: &str| text.contains(&name);
            contains(&source.name)
                || source.description.as_deref().is_some_and(contains)
                || source.context_texts.iter().any(|text| contains(text))
        }
        Err(_) => false,
    }
}

pub(super) fn save_validated(
    writer: &Writer<'_>,
    ticket: &Ticket,
    response: &str,
) -> Result<SaveLlmOutcome> {
    let (Some(data), Some(source)) = (&ticket.entity_comparison, ticket.target_key.entity_source())
    else {
        return Err(crate::Error::Corrupt("Entity comparison ticket"));
    };
    let choice = match validated_choice(writer, data, source, response)? {
        Ok(choice) => choice,
        Err(reason) => return Ok(SaveLlmOutcome::Invalid(reason)),
    };

    let mut mark =
        writer.prepare_cached("UPDATE entity_candidate SET compared_mark = ? WHERE row_id = ?")?;
    for profile in &data.matches {
        for pair in &profile.pairs {
            writer.check()?;
            mark.execute(params![data.mark, pair.row])?;
        }
    }
    let current = data.source.profile;
    let scope = ticket.scope_id;
    match choice {
        Choice::Existing(index) => {
            let selected = data.matches[index].profile;
            if selected != current {
                entity_profiles::move_to(writer, data.source, source, selected)?;
            }
        }
        Choice::New(name) => {
            if data
                .matches
                .iter()
                .any(|profile| profile.profile == current)
            {
                entity_profiles::leave(writer, data.source, source)?;
                let profile = entity_profiles::create(writer, scope, source, &name)?;
                candidates::write_renamed_candidates(writer, scope, source, profile, &name)?;
            } else if entity_profiles::rename_singleton(writer, current, source, &name)? {
                candidates::write_renamed_candidates(writer, scope, source, current, &name)?;
            }
        }
    }
    Ok(SaveLlmOutcome::Published)
}
