//! Organizes one group of new Claims or rebuilds a section from its surviving Claims.

use super::extraction::{Draft, Publication, publish_group, publish_topics_and_entities};
use super::{
    LlmTimeBoundary, LlmValidTime, Object, ReadView, Rebuilt, Rendered, SaveLlmOutcome, Ticket,
    input_hasher, markdown, nullable, short_id,
};
use crate::db::Writer;
use crate::error::{Error, Result};
use crate::hash::FieldHasher;
use crate::ids::{ClaimId, EntityId, GroupId, InputId, ScopeId, TopicId};
use crate::model::{Position, TimeAxis, TimeBound, TopicCategory};
use crate::text::validate_text;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize, Serializer};
use std::collections::{HashMap, HashSet};

const DESCRIPTION_BYTES: usize = 16 * 1024;
const TITLE_CHARS: usize = 512;
const NAME_CHARS: usize = 512;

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
    /// The validity boundaries as written by the extraction response.
    pub(in crate::llm) valid_time: LlmValidTime,
}

fn serialize_position<S: Serializer>(
    position: &Option<Position>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    position.map(Position::as_str).serialize(serializer)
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
    #[serde(deserialize_with = "nullable")]
    description: Option<String>,
    claim_ids: Vec<String>,
    target_claim_ids: Vec<String>,
}

pub(super) struct Prepared {
    pub(super) input: ContentsInput,
    claims: Vec<i64>,
    context: Context,
    has_more: bool,
}

enum Context {
    Draft { group: GroupId, draft: Draft },
    Section { row: i64, requested_at: i64 },
}

impl Context {
    fn load(db: &ReadView<'_>, ticket: &Ticket) -> Result<Option<Self>> {
        if let Some(group) = ticket.target_key.group() {
            return Ok(Draft::load(db, ticket.scope_id, group)?
                .filter(|draft| draft.read_complete)
                .map(|draft| Self::Draft { group, draft }));
        }
        let Some(row) = ticket.target_key.section().filter(|row| *row > 0) else {
            return Ok(None);
        };
        Ok(db
            .query_row(
                "SELECT r.requested_at FROM section_rebuild r JOIN section s ON s.row_id = r.section_row_id
                 WHERE s.row_id = ? AND s.scope_id = ?",
                params![row, ticket.scope_id],
                |r| r.get(0),
            )
            .optional()?
            .map(|requested_at| Self::Section { row, requested_at }))
    }
}

pub(super) fn prepare(db: &ReadView<'_>, ticket: &Ticket) -> Result<Option<Rebuilt<Prepared>>> {
    let Some(context) = Context::load(db, ticket)? else {
        return Ok(None);
    };
    let mut hasher = input_hasher(ticket);
    let scope = ticket.scope_id;
    let mut number = 0;
    let (sql, group, row) = match &context {
        Context::Draft { group, draft } => {
            draft.hash(&mut hasher);
            if let Some(last) = draft.organized_row {
                number = db.query_row(
                    "SELECT count(*) FROM claim WHERE scope_id = ? AND group_id = ?
                     AND known_from IS NULL AND row_id <= ?",
                    params![scope, group, last],
                    |r| r.get::<_, i64>(0),
                )?;
            }
            (
                "SELECT row_id, claim_id, text, position FROM claim
                 WHERE scope_id = ?1 AND group_id = ?2 AND row_id > ?3
                   AND known_from IS NULL AND section_row_id IS NULL ORDER BY row_id",
                Some(*group),
                draft.organized_row.unwrap_or(0),
            )
        }
        Context::Section { row, requested_at } => {
            hasher.int(*requested_at);
            (
                "SELECT c.row_id, c.claim_id, c.text, c.position FROM claim c
                 JOIN section s ON s.row_id = c.section_row_id
                 WHERE c.scope_id = ?1 AND c.section_row_id = ?3 AND ?2 IS NULL
                   AND c.group_id = s.group_id AND c.known_from IS NOT NULL ORDER BY c.row_id",
                None,
                *row,
            )
        }
    };

    let mut statement = db.prepare_cached(sql)?;
    let mut rows = statement.query(params![scope, group, row])?;
    let mut claim_rows = Vec::new();
    let mut input = ContentsInput { claims: Vec::new() };
    let mut bytes = markdown::format(&markdown::value(&input)?).len() - markdown::EMPTY_ARRAY.len();
    let limit = ticket.markdown_limit();
    let mut memory_ids = HashMap::new();
    let mut has_more = false;
    while let Some(row) = rows.next()? {
        db.check()?;
        number += 1;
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
            valid_time: load_validity(db, row_id, &mut memory_ids)?,
        };
        hash_claim(db, row_id, id, &claim, &mut hasher)?;
        if !has_more {
            bytes += markdown::array_item_len(&markdown::value(&claim)?, input.claims.len(), 3);
        }
        if bytes > limit {
            has_more = true;
            // A rebuild must process the entire section in one call. Its ticket still
            // describes all the Claims even when the input does not fit.
            if matches!(context, Context::Draft { .. }) {
                break;
            }
        } else {
            input.claims.push(claim);
            claim_rows.push(row_id);
        }
    }

    let rendered =
        if !input.claims.is_empty() && (!has_more || matches!(context, Context::Draft { .. })) {
            let markdown = markdown::format(&markdown::value(&input)?);
            (markdown.len() <= limit).then_some(Rendered {
                input: Prepared {
                    input,
                    claims: claim_rows,
                    context,
                    has_more,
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
        max_input_row_id: None,
    }))
}

fn load_validity(
    db: &ReadView<'_>,
    claim: i64,
    memory_ids: &mut HashMap<InputId, usize>,
) -> Result<LlmValidTime> {
    let mut statement = db.prepare_cached(
        "SELECT t.axis, t.kind, t.value, t.offset_days, m.input_id
         FROM claim_time t
         LEFT JOIN claim_evidence e ON e.claim_row_id = t.claim_row_id AND e.position = t.basis_position
         LEFT JOIN memory_input m ON m.row_id = e.input_row_id
         WHERE t.claim_row_id = ? AND t.axis IN (?, ?) ORDER BY t.axis",
    )?;
    let mut rows = statement.query(params![
        claim,
        TimeAxis::ValidFrom.as_str(),
        TimeAxis::ValidTo.as_str()
    ])?;
    let mut validity = LlmValidTime {
        from: LlmTimeBoundary::Unknown {},
        to: LlmTimeBoundary::Unknown {},
    };
    while let Some(row) = rows.next()? {
        db.check()?;
        let kind: String = row.get(1)?;
        let boundary = if kind == TimeBound::Unknown.kind() {
            LlmTimeBoundary::Unknown {}
        } else if kind == TimeBound::Unbounded.kind() {
            LlmTimeBoundary::Unbounded {}
        } else if let Some(value) = row.get::<_, Option<String>>(2)? {
            LlmTimeBoundary::Absolute { value }
        } else {
            let id: InputId = row.get(4)?;
            let next = memory_ids.len() + 1;
            let index = memory_ids.entry(id).or_insert(next);
            LlmTimeBoundary::Relative {
                basis_memory_id: format!("m{index}"),
                offset_days: row.get(3)?,
            }
        };
        if row.get::<_, String>(0)? == TimeAxis::ValidFrom.as_str() {
            validity.from = boundary;
        } else {
            validity.to = boundary;
        }
    }
    Ok(validity)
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
    prepared: Prepared,
    response: &str,
) -> Result<SaveLlmOutcome> {
    let Ok(Object(response)) = serde_json::from_str::<Object<ContentsResponse>>(response) else {
        return Ok(SaveLlmOutcome::Invalid);
    };
    let Some(response) = Accepted::validate(writer, &prepared, response)? else {
        return Ok(SaveLlmOutcome::Invalid);
    };
    let scope = ticket.scope_id;
    match prepared.context {
        Context::Draft { group, draft } => {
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
            writer.execute(
                "UPDATE extraction_draft SET revision = revision + 1, organized_claim_row_id = ?3
                 WHERE scope_id = ?1 AND group_id = ?2",
                params![scope, group, prepared.claims.last()],
            )?;
            if prepared.has_more {
                Ok(SaveLlmOutcome::Saved)
            } else {
                publish_group(writer, scope, group, draft.max_row)
            }
        }
        Context::Section { row, .. } => {
            response.store(writer, scope, row)?;
            publish_topics_and_entities(writer, scope, Publication::Section(row))?;
            writer.execute(
                "DELETE FROM section_rebuild WHERE section_row_id = ?",
                [row],
            )?;
            Ok(SaveLlmOutcome::Published)
        }
    }
}

struct Accepted {
    topics: Vec<(String, TopicCategory, Vec<i64>)>,
    entities: Vec<AcceptedEntity>,
}

struct AcceptedEntity {
    name: String,
    description: Option<String>,
    claims: Vec<i64>,
    targets: HashSet<i64>,
}

impl Accepted {
    fn validate(
        writer: &Writer<'_>,
        prepared: &Prepared,
        response: ContentsResponse,
    ) -> Result<Option<Self>> {
        let claim_ids: HashMap<&str, i64> = prepared
            .input
            .claims
            .iter()
            .map(|claim| claim.id.as_str())
            .zip(prepared.claims.iter().copied())
            .collect();
        let references = |ids: &[String]| -> Result<Option<Vec<i64>>> {
            let mut seen = HashSet::new();
            let mut rows = Vec::new();
            for id in ids {
                writer.check()?;
                let Some(&row) = claim_ids.get(id.as_str()) else {
                    return Ok(None);
                };
                if !seen.insert(row) {
                    return Ok(None);
                }
                rows.push(row);
            }
            Ok(Some(rows))
        };

        let mut seen = HashSet::new();
        let mut topics = Vec::new();
        for Object(topic) in response.topics {
            writer.check()?;
            if !short_id(&topic.id, 'd')
                || !seen.insert(topic.id)
                || validate_text("title", &topic.title, TITLE_CHARS).is_err()
                || topic.claim_ids.is_empty()
            {
                return Ok(None);
            }
            let Some(category) = TopicCategory::from_stored(&topic.category) else {
                return Ok(None);
            };
            let Some(claims) = references(&topic.claim_ids)? else {
                return Ok(None);
            };
            topics.push((topic.title, category, claims));
        }

        seen.clear();
        let mut entities = Vec::new();
        for Object(entity) in response.entities {
            writer.check()?;
            if !short_id(&entity.id, 'e')
                || !seen.insert(entity.id)
                || validate_text("name", &entity.name, NAME_CHARS).is_err()
                || entity.description.as_ref().is_some_and(|description| {
                    description.len() > DESCRIPTION_BYTES
                        || validate_text("description", description, DESCRIPTION_BYTES).is_err()
                })
                || entity.claim_ids.is_empty()
            {
                return Ok(None);
            }
            let Some(claims) = references(&entity.claim_ids)? else {
                return Ok(None);
            };
            let Some(targets) = references(&entity.target_claim_ids)? else {
                return Ok(None);
            };
            let claims_set: HashSet<_> = claims.iter().copied().collect();
            let targets: HashSet<_> = targets.into_iter().collect();
            if !targets.is_subset(&claims_set) {
                return Ok(None);
            }
            entities.push(AcceptedEntity {
                name: entity.name,
                description: entity.description,
                claims,
                targets,
            });
        }
        Ok(Some(Self { topics, entities }))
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
            for (position, claim) in claims.into_iter().enumerate() {
                writer.check()?;
                writer.execute(
                    "INSERT INTO topic_member(topic_row_id, position, claim_row_id) VALUES (?, ?, ?)",
                    params![topic, position as i64, claim],
                )?;
            }
        }
        for entity in self.entities {
            writer.check()?;
            let entity_row = writer.query_row(
                "INSERT INTO entity(entity_id, scope_id, section_row_id, name, description)
                 VALUES (?, ?, ?, ?, ?) RETURNING row_id",
                params![
                    EntityId::random(),
                    scope,
                    section,
                    entity.name,
                    entity.description
                ],
                |row| row.get::<_, i64>(0),
            )?;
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
