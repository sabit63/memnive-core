//! Selects and renders original observations in order of their input priority.

use super::super::{ReadView, markdown};
use super::ProfileMatch;
use crate::db::Writer;
use crate::error::{Error, Result};
use crate::ids::ScopeId;
use crate::model::ClaimDecision;
use rusqlite::{CachedStatement, OptionalExtension, params};
use std::fmt::Write;

const ANY_BYTES: usize = 16 * 1024;
const CANDIDATES: &str = "\n## candidates\n";

const CLAIMS: &str = "
    SELECT c.row_id, c.text FROM entity_claim AS ec
    CROSS JOIN claim AS c ON c.row_id = ec.claim_row_id
    WHERE ec.entity_row_id = ?1 AND c.scope_id = ?2 AND c.known_from IS NOT NULL
      AND NOT EXISTS (
          SELECT 1 FROM claim_judgment AS j
          WHERE j.candidate_claim_row_id = c.row_id AND j.known_to IS NULL
            AND j.decision IN (?3, ?4)
      )
    ORDER BY ec.is_target DESC, c.chunk_index, c.row_id";

#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(in crate::llm) struct EntityComparison {
    pub(in crate::llm) id: String,
    pub(in crate::llm) name: String,
    pub(in crate::llm) description: Option<String>,
    pub(in crate::llm) context_texts: Vec<String>,
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::llm) struct ProfileComparison {
    pub(in crate::llm) id: String,
    pub(in crate::llm) name: String,
    pub(in crate::llm) members: Vec<EntityComparison>,
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::llm) struct EntityInput {
    pub(in crate::llm) source: EntityComparison,
    pub(in crate::llm) candidates: Vec<ProfileComparison>,
}

#[cfg(test)]
impl EntityComparison {
    fn with_context(&self, out: &mut String, member: bool) {
        entity_heading(
            out,
            if member { "#####" } else { "###" },
            &self.id,
            &self.name,
            self.description.as_deref(),
        );
        for (index, text) in self.context_texts.iter().enumerate() {
            out.push_str(&claim_passage(text, member, index == 0));
        }
    }
}

#[cfg(test)]
impl EntityInput {
    pub(in crate::llm) fn markdown(&self) -> String {
        let mut out = String::from(markdown::TITLE);
        out.push_str("\n## source\n");
        self.source.with_context(&mut out, false);
        out.push_str("\n## candidates\n");
        for profile in &self.candidates {
            out.push_str(&profile_heading(&profile.id, &profile.name));
            for member in &profile.members {
                member.with_context(&mut out, true);
            }
        }
        out
    }
}

pub(super) struct Evidence {
    pub(super) markdown: String,
    pub(super) source_claims: Vec<i64>,
    pub(super) shown: Vec<ProfileMatch>,
    pub(super) member_claims: Vec<i64>,
}

struct Context<'a> {
    db: &'a ReadView<'a>,
    scope: ScopeId,
    claims: CachedStatement<'a>,
    member_claims: Vec<i64>,
}

struct Budget {
    total: usize,
    side: usize,
}

impl Budget {
    fn append(&mut self, to: &mut String, passage: &str) -> bool {
        if passage.len() > self.total.min(self.side) {
            return false;
        }
        to.push_str(passage);
        self.total -= passage.len();
        self.side -= passage.len();
        true
    }
}

fn entity_heading(out: &mut String, level: &str, id: &str, name: &str, description: Option<&str>) {
    writeln!(out, "\n{level} {id}\n").expect("writing to a String cannot fail");
    markdown::fields(out, &[("name", Some(name)), ("description", description)]);
}

fn profile_heading(id: &str, name: &str) -> String {
    let mut text = format!("\n### {id}\n\n");
    markdown::fields(&mut text, &[("name", Some(name))]);
    text.push_str("\n#### members\n");
    text
}

fn claim_passage(text: &str, member: bool, first: bool) -> String {
    let mut passage = String::new();
    if first {
        passage.push_str(if member {
            "\n###### contextTexts\n"
        } else {
            "\n#### contextTexts\n"
        });
    }
    passage.push('\n');
    markdown::text(&mut passage, text);
    passage
}

impl Context<'_> {
    fn entity(&self, entity: i64, id: &str, level: &str, out: &mut String) -> Result<()> {
        let (name, description): (String, Option<String>) = self
            .db
            .prepare_cached("SELECT name, description FROM entity WHERE row_id = ?")?
            .query_row([entity], |row| Ok((row.get(0)?, row.get(1)?)))?;
        entity_heading(out, level, id, &name, description.as_deref());
        Ok(())
    }

    fn first_claim(&mut self, entity: i64) -> Result<Option<(i64, String)>> {
        let scope = self.scope;
        Ok(self
            .claims
            .query_row(
                params![
                    entity,
                    scope,
                    ClaimDecision::Corrects.as_str(),
                    ClaimDecision::Withdraws.as_str()
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }

    fn append_claims(
        &mut self,
        entity: i64,
        mut side: ClaimSide<'_>,
        output: &mut String,
        budget: &mut Budget,
    ) -> Result<bool> {
        let (member, skipped) = match &side {
            ClaimSide::Source(rows) => (false, rows.first().copied()),
            ClaimSide::Member => (true, None),
        };
        let mut first = skipped.is_none();
        let mut rows = self.claims.query(params![
            entity,
            self.scope,
            ClaimDecision::Corrects.as_str(),
            ClaimDecision::Withdraws.as_str()
        ])?;
        while budget.total.min(budget.side) > 0 {
            let Some(row) = rows.next()? else {
                return Ok(true);
            };
            self.db.check()?;
            let claim = row.get(0)?;
            if Some(claim) == skipped {
                continue;
            }
            let text = row
                .get_ref(1)?
                .as_str()
                .map_err(|_| Error::Corrupt("Claim text"))?;
            if !budget.append(output, &claim_passage(text, member, first)) {
                return Ok(false);
            }
            first = false;
            if let ClaimSide::Source(ref mut included) = side {
                included.push(claim);
            } else {
                self.member_claims.push(claim);
            }
        }
        Ok(false)
    }

    fn candidate_headings(
        &self,
        matches: &[ProfileMatch],
        candidate_limit: usize,
    ) -> Result<(Vec<CandidateInput>, usize)> {
        let mut available = candidate_limit;
        let mut candidates = Vec::new();
        let mut names = self
            .db
            .prepare_cached("SELECT name FROM entity_profile_name WHERE row_id = ?")?;
        for profile in matches {
            self.db.check()?;
            let name: String = names.query_row([profile.name_version], |row| row.get(0))?;
            let index = candidates.len();
            let profile_id = format!("p{}", index + 1);
            let member_id = format!("e{}", index + 2);
            let mut text = profile_heading(&profile_id, &name);
            self.entity(profile.pairs[0].member, &member_id, "#####", &mut text)?;
            if text.len() > available {
                // A candidate sent alone gets the first profile and member IDs.
                let alone_bytes =
                    text.len() - profile_id.len() - member_id.len() + "p1".len() + "e2".len();
                if alone_bytes > candidate_limit {
                    continue;
                }
                break;
            }
            available -= text.len();
            candidates.push(CandidateInput {
                profile: profile.clone(),
                text,
                budget: ANY_BYTES,
                has_room: true,
            });
        }
        Ok((candidates, available))
    }

    fn append_extra_members(
        &mut self,
        entity: i64,
        candidates: &mut [CandidateInput],
        mut available: usize,
        mut next_member_id: usize,
    ) -> Result<()> {
        let db = self.db;
        let mut members = db.prepare_cached(
            "SELECT entity_row_id FROM entity_profile_member
         WHERE profile_row_id = ? AND known_to IS NULL AND entity_row_id <> ?
         ORDER BY entity_row_id DESC",
        )?;
        for candidate in candidates {
            if available == 0 {
                break;
            }
            if !candidate.has_room {
                continue;
            }
            let mut rows = members.query(params![candidate.profile.profile, entity])?;
            let mut budget = Budget {
                total: available,
                side: candidate.budget,
            };
            while let Some(row) = rows.next()? {
                db.check()?;
                let member = row.get(0)?;
                if candidate
                    .profile
                    .pairs
                    .binary_search_by_key(&member, |pair| pair.member)
                    .is_ok()
                {
                    continue;
                }
                match append_member(
                    self,
                    member,
                    &mut next_member_id,
                    &mut candidate.text,
                    &mut budget,
                )? {
                    AppendMember::Omitted => break,
                    AppendMember::Partial => {
                        candidate.profile.extra_members.push(member);
                        break;
                    }
                    AppendMember::Complete => candidate.profile.extra_members.push(member),
                }
            }
            available = budget.total;
        }
        Ok(())
    }
}

enum ClaimSide<'a> {
    Source(&'a mut Vec<i64>),
    Member,
}

struct CandidateInput {
    profile: ProfileMatch,
    text: String,
    budget: usize,
    has_room: bool,
}

pub(super) fn render(
    db: &ReadView<'_>,
    scope: ScopeId,
    entity: i64,
    matches: &[ProfileMatch],
    limit: usize,
) -> Result<Option<Evidence>> {
    let mut context = Context {
        db,
        scope,
        claims: db.prepare_cached(CLAIMS)?,
        member_claims: Vec::new(),
    };
    let mut source = String::from(markdown::TITLE);
    source.push_str("\n## source\n");
    context.entity(entity, "e1", "###", &mut source)?;
    let mut source_claims = Vec::new();
    if let Some((row, text)) = context.first_claim(entity)? {
        source.push_str(&claim_passage(&text, false, true));
        source_claims.push(row);
    }
    let Some(candidate_limit) = limit.checked_sub(source.len() + CANDIDATES.len()) else {
        return Ok(None);
    };
    let (mut candidates, available) = context.candidate_headings(matches, candidate_limit)?;
    if candidates.is_empty() {
        return Ok(None);
    }

    let mut budget = Budget {
        total: available,
        side: ANY_BYTES,
    };
    context.append_claims(
        entity,
        ClaimSide::Source(&mut source_claims),
        &mut source,
        &mut budget,
    )?;
    let mut available = budget.total;
    let mut next_member_id = candidates.len() + 2;
    for candidate in &mut candidates {
        let profile = &candidate.profile;
        let mut budget = Budget {
            total: available,
            side: candidate.budget,
        };
        candidate.has_room = context.append_claims(
            profile.pairs[0].member,
            ClaimSide::Member,
            &mut candidate.text,
            &mut budget,
        )?;
        for pair in &profile.pairs[1..] {
            if !candidate.has_room {
                break;
            }
            candidate.has_room = matches!(
                append_member(
                    &mut context,
                    pair.member,
                    &mut next_member_id,
                    &mut candidate.text,
                    &mut budget,
                )?,
                AppendMember::Complete
            );
        }
        available = budget.total;
        candidate.budget = budget.side;
    }

    context.append_extra_members(entity, &mut candidates, available, next_member_id)?;

    source.push_str(CANDIDATES);
    let mut shown = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        source.push_str(&candidate.text);
        shown.push(candidate.profile);
    }
    Ok(Some(Evidence {
        markdown: source,
        source_claims,
        shown,
        member_claims: context.member_claims,
    }))
}

enum AppendMember {
    Omitted,
    Partial,
    Complete,
}

fn append_member(
    context: &mut Context<'_>,
    member: i64,
    next_id: &mut usize,
    text: &mut String,
    budget: &mut Budget,
) -> Result<AppendMember> {
    let mut heading = String::new();
    context.entity(member, &format!("e{next_id}"), "#####", &mut heading)?;
    if !budget.append(text, &heading) {
        return Ok(AppendMember::Omitted);
    }
    *next_id += 1;
    Ok(
        if context.append_claims(member, ClaimSide::Member, text, budget)? {
            AppendMember::Complete
        } else {
            AppendMember::Partial
        },
    )
}

pub(super) fn source_contains(
    writer: &Writer<'_>,
    entity: i64,
    claims: &[i64],
    name: &str,
) -> Result<bool> {
    let (original, description): (String, Option<String>) = writer
        .prepare_cached("SELECT name, description FROM entity WHERE row_id = ?")?
        .query_row([entity], |row| Ok((row.get(0)?, row.get(1)?)))?;
    if original.contains(name)
        || description
            .as_deref()
            .is_some_and(|text| text.contains(name))
    {
        return Ok(true);
    }
    let mut select =
        writer.prepare_cached("SELECT 1 FROM claim WHERE row_id = ?1 AND instr(text, ?2) > 0")?;
    for claim in claims {
        writer.check()?;
        if select
            .query_row(params![claim, name], |_| Ok(()))
            .optional()?
            .is_some()
        {
            return Ok(true);
        }
    }
    Ok(false)
}
