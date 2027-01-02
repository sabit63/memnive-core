//! Organizes one group of new Claims or rebuilds a section from its surviving Claims.

use super::entity::name_key;
use super::extraction::{Publication, group_environment, publish_topics_and_entities};
use super::handles::SourceHandles;
use super::{
    LlmRejection, Object, ReadView, Rebuilt, Rendered, SaveLlmOutcome, Ticket, input_hasher,
    markdown, nullable, origin, prompt, short_id,
    validity::{self, ClaimValidity, serialize_position},
};
use crate::db::Writer;
use crate::error::{Error, Result};
use crate::hash::FieldHasher;
use crate::ids::{
    ClaimId, EntityAliasId, EntityId, GeneratorId, GroupId, InputId, ScopeId, TopicId,
};
use crate::model::{Position, TopicCategory};
use crate::text::validate_text;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fmt::Write;

const DESCRIPTION_BYTES: usize = 16 * 1024;
const TITLE_CHARS: usize = 512;
const NAME_CHARS: usize = 512;
const CLAIMS_HEADING: &str = "\n## claims\n";

/// The Claims submitted together for Topic and Entity creation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(in crate::llm) struct ContentsInput {
    /// Claims in extraction order.
    pub(in crate::llm) claims: Vec<ContentsClaim>,
}

/// A Claim as presented to the Topic and Entity creation stage.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::llm) struct ContentsClaim {
    /// The Claim's short ID in this extraction round or rebuild.
    pub(in crate::llm) id: String,
    /// The Claim as originally extracted.
    pub(in crate::llm) text: String,
    /// The Claim's position, if there is one.
    #[serde(serialize_with = "serialize_position")]
    pub(in crate::llm) position: Option<Position>,
    #[serde(flatten)]
    pub(in crate::llm) validity: ClaimValidity,
}

impl ContentsClaim {
    pub(super) fn write_markdown(&self, out: &mut String) {
        writeln!(out, "\n### {}\n", self.id).expect("writing to a String cannot fail");
        self.validity.write_claim(out, self.position, &self.text);
    }
}

impl ContentsInput {
    pub(super) fn markdown(&self) -> String {
        let mut out = String::from(markdown::TITLE);
        out.push_str(CLAIMS_HEADING);
        for claim in &self.claims {
            claim.write_markdown(&mut out);
        }
        out
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContentsResponse {
    topics: Vec<Object<TopicResponse>>,
    entities: Vec<Object<EntityResponse>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TopicResponse {
    id: String,
    title: String,
    category: String,
    claim_ids: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EntityResponse {
    id: String,
    name: String,
    aliases: Vec<String>,
    #[serde(deserialize_with = "nullable")]
    description: Option<String>,
    claim_ids: Vec<String>,
    target_claim_ids: Vec<String>,
}

pub(super) struct Prepared {
    pub(super) input: ContentsInput,
    claims: Vec<i64>,
    context: Context,
}

enum Context {
    Draft {
        group: GroupId,
        chunk: i64,
        max_row: i64,
    },
    Section {
        row: i64,
        group: GroupId,
    },
}

// `INDEXED BY` keeps this lookup on the Section. Otherwise SQLite can read
// every Claim in the extraction group through `claim_by_group`.
pub(super) const SECTION_CLAIMS_SQL: &str =
    "SELECT c.row_id, c.claim_id, c.text, c.position FROM claim c INDEXED BY claim_by_section
                 JOIN section s ON s.row_id = c.section_row_id
                 WHERE c.scope_id = ?1 AND c.section_row_id = ?3 AND ?2 IS NULL
                   AND c.group_id = s.group_id AND c.known_from IS NOT NULL
                 ORDER BY c.chunk_index, c.row_id";

impl Context {
    fn load(db: &ReadView<'_>, ticket: &Ticket) -> Result<Option<Self>> {
        if let Some(group) = ticket.target_key.group() {
            let Some(chunk) = ticket.chunk else {
                return Ok(None);
            };
            return Ok(db
                .query_row(
                    "SELECT d.max_input_row_id FROM extraction_chunk c
                 JOIN extraction_draft d USING(scope_id,group_id)
                 WHERE c.chunk_row_id=? AND c.stage='contents' AND c.status='pending'
                   AND d.scope_id=? AND d.group_id=?",
                    params![chunk, ticket.scope_id, group],
                    |row| {
                        Ok(Self::Draft {
                            group,
                            chunk,
                            max_row: row.get(0)?,
                        })
                    },
                )
                .optional()?);
        }
        let Some(row) = ticket.target_key.section() else {
            return Ok(None);
        };
        Ok(db
            .query_row(
                "SELECT s.group_id FROM section_rebuild r JOIN section s ON s.row_id = r.section_row_id
                 WHERE s.row_id = ? AND s.scope_id = ?",
                params![row, ticket.scope_id],
                |r| r.get(0),
            )
            .optional()?
            .map(|group| Self::Section { row, group }))
    }
}

pub(super) fn prepare(db: &ReadView<'_>, ticket: &Ticket) -> Result<Option<Rebuilt<Prepared>>> {
    let Some(context) = Context::load(db, ticket)? else {
        return Ok(None);
    };
    let mut hasher = input_hasher(ticket, &prompt::for_stage(ticket.stage).fingerprint());
    let scope = ticket.scope_id;
    let mut number = 0;
    let (sql, group, row) = match &context {
        Context::Draft { group, chunk, .. } => (
            "SELECT c.row_id, c.claim_id, c.text, c.position, i.short_id_number
                    FROM extraction_chunk_claim i
                    JOIN claim c ON c.row_id=i.claim_row_id
                    WHERE i.chunk_row_id=?3 AND c.scope_id=?1 AND c.group_id=?2
                    ORDER BY i.position",
            Some(*group),
            *chunk,
        ),
        Context::Section { row, .. } => {
            // The remaining Claims below carry the rebuild fingerprint.
            (SECTION_CLAIMS_SQL, None, *row)
        }
    };

    let mut statement = db.prepare_cached(sql)?;
    let mut rows = statement.query(params![scope, group, row])?;
    let mut claim_rows = Vec::new();
    let mut input = ContentsInput { claims: Vec::new() };
    let mut markdown = input.markdown();
    let limit = ticket.markdown_limit();
    let mut has_more = false;
    while let Some(row) = rows.next()? {
        db.check()?;
        number = if ticket.chunk.is_some() {
            row.get(4)?
        } else {
            number + 1
        };
        let row_id = row.get(0)?;
        let id: ClaimId = row.get(1)?;
        let text: String = row.get(2)?;
        let position: Option<String> = row.get(3)?;
        let position = position
            .as_deref()
            .map(|value| Position::from_stored(value).ok_or(Error::Corrupt("Claim position")))
            .transpose()?;
        let claim = ContentsClaim {
            id: format!("c{number}"),
            text,
            position,
            validity: validity::load(db, scope, row_id, &mut hasher)?,
        };
        hash_claim(db, row_id, id, &claim, &mut hasher)?;
        let mut item = String::new();
        if !has_more {
            claim.write_markdown(&mut item);
        }
        if has_more || markdown.len() + item.len() > limit {
            has_more = true;
            // A rebuild must process the entire section in one call. Its ticket still
            // describes all the Claims even when the input does not fit.
            if matches!(context, Context::Draft { .. }) {
                break;
            }
        } else {
            markdown.push_str(&item);
            input.claims.push(claim);
            claim_rows.push(row_id);
        }
    }

    let rendered = if !input.claims.is_empty() && !has_more {
        Some(Rendered {
            input: Prepared {
                input,
                claims: claim_rows,
                context,
            },
            markdown,
        })
    } else {
        None
    };
    hasher
        .int(i64::from(rendered.is_some()))
        .int(i64::from(has_more));
    Ok(Some(Rebuilt {
        input: rendered,
        fingerprint: hasher.finish(),
    }))
}

fn hash_claim(
    db: &ReadView<'_>,
    row: i64,
    id: ClaimId,
    claim: &ContentsClaim,
    hash: &mut FieldHasher,
) -> Result<()> {
    let encoded =
        serde_json::to_vec(claim).map_err(|_| Error::Corrupt("contents Claim encoding"))?;
    hash.bytes(id.as_bytes()).bytes(&encoded);
    let mut statement = db.prepare_cached(
        "SELECT m.input_id, m.content_hash, CASE WHEN m.content_hash IS NULL THEN m.body END,
                e.start_char, e.end_char
         FROM claim_evidence e JOIN memory_input m ON m.row_id = e.input_row_id
         WHERE e.claim_row_id = ? ORDER BY e.position",
    )?;
    let mut rows = statement.query([row])?;
    while let Some(row) = rows.next()? {
        db.check()?;
        let input_id: InputId = row.get(0)?;
        let content = match row.get::<_, Option<[u8; 32]>>(1)? {
            Some(value) => value,
            None => super::extraction::body_hash(&row.get::<_, String>(2)?),
        };
        hash.bytes(input_id.as_bytes())
            .bytes(&content)
            .int(row.get(3)?)
            .int(row.get(4)?);
    }
    Ok(())
}

pub(super) fn save(
    writer: &Writer<'_>,
    ticket: &Ticket,
    prepared: &Prepared,
    response: &str,
    generator: GeneratorId,
) -> Result<SaveLlmOutcome> {
    let response = match Accepted::validate(writer, &prepared.input, &prepared.claims, response)? {
        Ok(response) => response,
        Err(reason) => return Ok(SaveLlmOutcome::Invalid(reason)),
    };
    let scope = ticket.scope_id;
    let group = match &prepared.context {
        Context::Draft { group, .. } | Context::Section { group, .. } => *group,
    };
    origin::record_extraction(writer, ticket, group, generator)?;
    match prepared.context {
        Context::Draft {
            group,
            chunk,
            max_row,
        } => {
            let section = writer.query_row(
                "INSERT INTO section(scope_id, group_id) VALUES (?, ?) RETURNING row_id",
                params![scope, group],
                |row| row.get::<_, i64>(0),
            )?;
            for &claim in &prepared.claims {
                writer.check()?;
                let changed = writer.execute(
                    "UPDATE claim SET section_row_id = ?1
                     WHERE row_id = ?2 AND scope_id = ?3 AND group_id = ?4
                       AND section_row_id IS NULL AND known_from IS NULL",
                    params![section, claim, scope, group],
                )?;
                if changed != 1 {
                    return Err(Error::Corrupt("extraction section Claim"));
                }
            }
            response.store(writer, scope, section)?;
            super::chunks::finish(writer, ticket, group, chunk, max_row)
        }
        Context::Section { row, .. } => {
            response.store(writer, scope, row)?;
            let environment = group_environment(writer, scope, group)?;
            publish_topics_and_entities(writer, scope, Publication::Section(row), environment)?;
            writer.execute(
                "DELETE FROM section_rebuild WHERE section_row_id = ?",
                [row],
            )?;
            Ok(SaveLlmOutcome::Published)
        }
    }
}

#[cfg(test)]
pub(in crate::llm) fn accepts_response(
    writer: &Writer<'_>,
    input: &ContentsInput,
    response: &str,
) -> Result<bool> {
    let rows: Vec<_> = (0..input.claims.len() as i64).collect();
    Ok(Accepted::validate(writer, input, &rows, response)?.is_ok())
}

/// The lowercase letters and digits of `texts`, with full-width ASCII forms
/// folded to ASCII, used to check that an Entity name is grounded in its Claims.
fn grounding_chars<'a>(texts: impl IntoIterator<Item = &'a str>) -> HashSet<char> {
    texts
        .into_iter()
        .flat_map(str::chars)
        .map(|character| match character {
            '\u{FF01}'..='\u{FF5E}' => {
                char::from_u32(u32::from(character) - 0xFEE0).unwrap_or(character)
            }
            _ => character,
        })
        .filter(|character| character.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

struct Accepted {
    topics: Vec<(String, TopicCategory, Vec<i64>)>,
    entities: Vec<AcceptedEntity>,
}

struct AcceptedEntity {
    name: String,
    aliases: Vec<String>,
    description: Option<String>,
    claims: Vec<i64>,
    targets: HashSet<i64>,
}

impl Accepted {
    fn validate(
        writer: &Writer<'_>,
        input: &ContentsInput,
        rows: &[i64],
        response: &str,
    ) -> Result<std::result::Result<Self, LlmRejection>> {
        let Ok(Object(response)) = serde_json::from_str::<Object<ContentsResponse>>(response)
        else {
            return Ok(Err(LlmRejection::JsonInvalid));
        };
        let claim_ids: HashMap<&str, i64> = input
            .claims
            .iter()
            .map(|claim| claim.id.as_str())
            .zip(rows.iter().copied())
            .collect();
        let source = SourceHandles::new(input.claims.iter().map(|claim| claim.text.as_str()));
        let references = |ids: &[String]| -> Result<std::result::Result<Vec<i64>, LlmRejection>> {
            let mut seen = HashSet::new();
            let mut rows = Vec::new();
            for id in ids {
                writer.check()?;
                let Some(&row) = claim_ids.get(id.as_str()) else {
                    return Ok(Err(LlmRejection::UnknownReference));
                };
                if !seen.insert(row) {
                    return Ok(Err(LlmRejection::DuplicateReference));
                }
                rows.push(row);
            }
            Ok(Ok(rows))
        };

        let mut seen = HashSet::new();
        let mut topics = Vec::new();
        for Object(topic) in response.topics {
            writer.check()?;
            if !short_id(&topic.id, 'd') || !seen.insert(topic.id) {
                return Ok(Err(LlmRejection::IdInvalid));
            }
            if validate_text("title", &topic.title, TITLE_CHARS).is_err() {
                return Ok(Err(LlmRejection::TextInvalid));
            }
            if source.lacks_any([topic.title.as_str()]) {
                return Ok(Err(LlmRejection::InputHandleInText));
            }
            if topic.claim_ids.is_empty() {
                return Ok(Err(LlmRejection::EmptyReferences));
            }
            let Some(category) = TopicCategory::from_stored(&topic.category) else {
                return Ok(Err(LlmRejection::UnlistedValue));
            };
            let claims = match references(&topic.claim_ids)? {
                Ok(claims) => claims,
                Err(reason) => return Ok(Err(reason)),
            };
            topics.push((topic.title, category, claims));
        }

        seen.clear();
        let claim_texts: HashMap<_, _> = rows
            .iter()
            .copied()
            .zip(input.claims.iter().map(|claim| claim.text.as_str()))
            .collect();
        let mut entities = Vec::new();
        for Object(entity) in response.entities {
            writer.check()?;
            if !short_id(&entity.id, 'e') || !seen.insert(entity.id) {
                return Ok(Err(LlmRejection::IdInvalid));
            }
            if validate_text("name", &entity.name, NAME_CHARS).is_err()
                || entity.name.trim().is_empty()
                || entity.description.as_ref().is_some_and(|description| {
                    description.len() > DESCRIPTION_BYTES
                        || validate_text("description", description, DESCRIPTION_BYTES).is_err()
                })
            {
                return Ok(Err(LlmRejection::TextInvalid));
            }
            if source.lacks_any(
                std::iter::once(entity.name.as_str()).chain(entity.description.as_deref()),
            ) {
                return Ok(Err(LlmRejection::InputHandleInText));
            }
            if entity.claim_ids.is_empty() {
                return Ok(Err(LlmRejection::EmptyReferences));
            }
            let mut claims = match references(&entity.claim_ids)? {
                Ok(claims) => claims,
                Err(reason) => return Ok(Err(reason)),
            };
            // A target is also related to the Entity, so a target missing from
            // claimIds is added to them, and a repeated target counts once. The
            // prompt asks for a subset, but the schema cannot express one.
            let mut claims_set: HashSet<_> = claims.iter().copied().collect();
            let mut targets = HashSet::new();
            for id in &entity.target_claim_ids {
                writer.check()?;
                let Some(&row) = claim_ids.get(id.as_str()) else {
                    return Ok(Err(LlmRejection::UnknownReference));
                };
                if targets.insert(row) && claims_set.insert(row) {
                    claims.push(row);
                }
            }
            // A name must be grounded in its Claims: a name with letters or digits
            // that share none with the Claims' text rejects the response. Names of
            // symbols alone are kept as written.
            let name_chars = grounding_chars([entity.name.as_str()]);
            if !name_chars.is_empty()
                && name_chars
                    .is_disjoint(&grounding_chars(claims.iter().map(|row| claim_texts[row])))
            {
                return Ok(Err(LlmRejection::NameNotGrounded));
            }
            let mut aliases = Vec::new();
            let mut names = HashSet::from([name_key(&entity.name)]);
            for alias in entity.aliases {
                writer.check()?;
                if alias.trim().is_empty() || validate_text("alias", &alias, NAME_CHARS).is_err() {
                    return Ok(Err(LlmRejection::TextInvalid));
                }
                if source.lacks_any([alias.as_str()]) {
                    return Ok(Err(LlmRejection::InputHandleInText));
                }
                if !claims.iter().any(|row| claim_texts[row].contains(&alias)) {
                    return Ok(Err(LlmRejection::NameNotGrounded));
                }
                if names.insert(name_key(&alias)) {
                    aliases.push(alias);
                }
            }
            entities.push(AcceptedEntity {
                name: entity.name,
                aliases,
                description: entity.description,
                claims,
                targets,
            });
        }
        Ok(Ok(Self { topics, entities }))
    }

    fn store(self, writer: &Writer<'_>, scope: ScopeId, section: i64) -> Result<()> {
        for (title, category, claims) in self.topics {
            writer.check()?;
            let topic = writer.query_row(
                "INSERT INTO topic(topic_id, scope_id, section_row_id, title, category)
                 VALUES (?, ?, ?, ?, ?) RETURNING row_id",
                params![TopicId::random(), scope, section, title, category.as_str()],
                |row| row.get::<_, i64>(0),
            )?;
            for claim in claims {
                writer.check()?;
                writer.execute(
                    "INSERT INTO topic_member(topic_row_id, claim_row_id) VALUES (?, ?)",
                    params![topic, claim],
                )?;
            }
        }
        let mut insert_alias = writer.prepare_cached(
            "INSERT INTO entity_alias(alias_id, entity_row_id, name, name_key) VALUES (?, ?, ?, ?)",
        )?;
        for entity in self.entities {
            writer.check()?;
            let entity_row = writer.query_row(
                "INSERT INTO entity(entity_id, scope_id, section_row_id, name, name_key, description)
                 VALUES (?, ?, ?, ?, ?, ?) RETURNING row_id",
                params![
                    EntityId::random(),
                    scope,
                    section,
                    entity.name,
                    name_key(&entity.name),
                    entity.description
                ],
                |row| row.get::<_, i64>(0),
            )?;
            for alias in entity.aliases {
                writer.check()?;
                insert_alias.execute(params![
                    EntityAliasId::random(),
                    entity_row,
                    alias,
                    name_key(&alias)
                ])?;
            }
            for claim in entity.claims {
                writer.check()?;
                writer.execute(
                    "INSERT INTO entity_claim(entity_row_id, claim_row_id, is_target) VALUES (?, ?, ?)",
                    params![entity_row, claim, entity.targets.contains(&claim)],
                )?;
            }
        }
        Ok(())
    }
}

pub(super) fn split_round(
    w: &Writer<'_>,
    t: &Ticket,
    group: GroupId,
    mut index: u32,
) -> Result<u32> {
    let db = ReadView::Writer(w);
    let mut q = w.prepare_cached(if t.chunk.is_some() {
        "SELECT c.row_id, c.text, c.position, i.short_id_number
         FROM extraction_chunk_claim i JOIN claim c ON c.row_id=i.claim_row_id
         WHERE i.chunk_row_id=? ORDER BY i.position"
    } else {
        "SELECT row_id, text, position FROM claim
         WHERE scope_id=? AND group_id=? AND known_from IS NULL ORDER BY chunk_index, row_id"
    })?;
    let mut rows = match t.chunk {
        Some(id) => q.query([id])?,
        None => q.query(params![t.scope_id, group])?,
    };
    let heading = ContentsInput { claims: Vec::new() }.markdown().len();
    let mut size = heading;
    let mut number = 0;
    let mut position = 0;
    let mut chunk = None;
    while let Some(row) = rows.next()? {
        w.check()?;
        number = if t.chunk.is_some() {
            row.get(3)?
        } else {
            number + 1
        };
        let claim_row: i64 = row.get(0)?;
        let claim = ContentsClaim {
            id: format!("c{number}"),
            text: row.get(1)?,
            position: row
                .get::<_, Option<String>>(2)?
                .as_deref()
                .map(|p| Position::from_stored(p).ok_or(Error::Corrupt("Claim position")))
                .transpose()?,
            validity: validity::load(
                &db,
                t.scope_id,
                claim_row,
                &mut FieldHasher::new("contents-sizing"),
            )?,
        };
        let mut item = String::new();
        claim.write_markdown(&mut item);
        if chunk.is_none() || size + item.len() > t.markdown_limit() {
            chunk = Some(super::chunks::insert(w, t, group, index)?);
            index += 1;
            position = 0;
            size = heading;
        }
        w.execute(
            "INSERT INTO extraction_chunk_claim VALUES (?,?,?,?)",
            params![chunk, position, claim_row, number],
        )?;
        size += item.len();
        position += 1;
    }
    Ok(index)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cancel, testing::TestDb};
    use serde_json::json;

    #[test]
    fn aliases_are_grounded_after_target_repair_and_deduplicated_per_entity() {
        let long = "界".repeat(512);
        let input = ContentsInput {
            claims: [
                String::from("Beacon BEACON"),
                format!("North Star NORTH  STAR {long}"),
            ]
            .into_iter()
            .enumerate()
            .map(|(i, text)| ContentsClaim {
                id: format!("c{}", i + 1),
                text,
                position: None,
                validity: ClaimValidity::default(),
            })
            .collect(),
        };
        let response = json!({"topics":[],"entities":[
            {"id":"e1","name":"Beacon","aliases":["BEACON","North Star","NORTH  STAR",long],
             "description":null,"claimIds":["c1"],"targetClaimIds":["c2"]},
            {"id":"e2","name":"North Star","aliases":[long],
             "description":null,"claimIds":["c2"],"targetClaimIds":[]}
        ]})
        .to_string();
        let accepted = TestDb::new()
            .write(&Cancel::new(), |writer| {
                Accepted::validate(writer, &input, &[10, 20], &response)
            })
            .unwrap()
            .unwrap();
        assert_eq!(accepted.entities[0].aliases, ["North Star", long.as_str()]);
        assert_eq!(accepted.entities[1].aliases, [long]);
    }
}
