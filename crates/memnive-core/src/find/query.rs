use std::cmp::Reverse;

use rusqlite::types::ToSql;

use super::cursor::PageKey;
use super::{FindHit, FindRecord, FindTargets};
use crate::db::Reader;
use crate::error::{Error, Result};
use crate::knowledge::visibility::published_at;
use crate::model::{Position, TopicCategory};
use crate::text::index::{Combine, KnowledgeText, match_expression};
use crate::text::lexical::{self, EXCERPT_LIMIT, best_lexical_match, excerpt};
use crate::types::{Period, RecordKind};

pub(super) struct Query<'a> {
    pub(super) scopes: &'a str,
    pub(super) environments: Option<&'a str>,
    pub(super) period: Period,
    pub(super) source_tag: Option<&'a str>,
    pub(super) known_at: i64,
    pub(super) memory_max: i64,
    pub(super) after: Option<PageKey>,
    pub(super) take: u32,
}

impl Query<'_> {
    pub(super) fn candidates(
        &self,
        reader: &Reader<'_>,
        targets: FindTargets,
        expression: Option<&str>,
        terms: &[String],
    ) -> Result<Vec<PageKey>> {
        let mut candidates = Vec::new();
        for (enabled, kind) in [
            (targets.memory, RecordKind::Memory),
            (targets.claim, RecordKind::Claim),
            (targets.topic, RecordKind::Topic),
            (targets.entity, RecordKind::Entity),
        ] {
            reader.check()?;
            if !enabled {
                continue;
            }
            let entity_terms;
            let matching = if kind == RecordKind::Entity && expression.is_some() {
                // Entity names and descriptions have separate FTS documents. Bind
                // one expression per word so either document can satisfy it.
                entity_terms = entity_terms_json(terms, || reader.check())?;
                Some(entity_terms.as_str())
            } else {
                expression
            };
            self.read_kind(reader, kind, matching, &mut candidates)?;
        }
        candidates.sort_unstable_by_key(|key| (Reverse(key.at), key.kind, Reverse(key.row_id)));
        Ok(candidates)
    }

    fn read_kind(
        &self,
        reader: &Reader<'_>,
        kind: RecordKind,
        matching: Option<&str>,
        candidates: &mut Vec<PageKey>,
    ) -> Result<()> {
        let (table, at) = ordered_by(kind);
        let last_at = self.after.map(|key| key.at);
        let last_kind = self.after.map(|key| key.kind);
        let last_row = self.after.map(|key| key.row_id);
        let kind_rank = kind as u8;
        let mut params: Vec<(&str, &dyn ToSql)> = vec![
            (":scopes", &self.scopes),
            (":from", &self.period.from),
            (":to", &self.period.to),
            (":last_at", &last_at),
            (":last_kind", &last_kind),
            (":last_row", &last_row),
            (":kind", &kind_rank),
            (":take", &self.take),
        ];
        let (environment_filter, binding) = crate::environment::bind_filter(self.environments);
        if let Some((name, ref ids)) = binding {
            params.push((name, ids));
        }
        let published;
        let visible = if kind == RecordKind::Memory {
            params.push((":memory_max", &self.memory_max));
            "r.row_id <= :memory_max"
        } else {
            params.push((":known_at", &self.known_at));
            published = published_at("r");
            published.as_str()
        };
        let match_filter = if matching.is_some() {
            params.push((":matching", &matching));
            match_filter(kind)
        } else {
            String::new()
        };
        let tag_filter = if self.source_tag.is_some() {
            params.push((":source_tag", &self.source_tag));
            format!("AND {}", source_tag_sql(kind, "r"))
        } else {
            String::new()
        };
        // Each kind contributes at most `take` keys. No kind can contribute
        // more than that to the globally ordered page or its extra row.
        let sql = format!(
            "SELECT row_id, at FROM (
                 SELECT r.row_id, {at} AS at FROM {table} AS r
                 WHERE r.scope_id IN (
                     SELECT scope.scope_id FROM json_each(:scopes)
                     JOIN scope ON scope.scope_id = unhex(value, '-') AND scope.name IS NOT NULL
                 ){environment_filter}
                   AND {visible} {match_filter} {tag_filter}
             )
             WHERE at IS NOT NULL AND (:from IS NULL OR at >= :from) AND (:to IS NULL OR at < :to)
               AND (:last_at IS NULL OR (at, -:kind, row_id) < (:last_at, -:last_kind, :last_row))
             ORDER BY at DESC, row_id DESC LIMIT :take"
        );
        let mut statement = reader.prepare_cached(&sql)?;
        let mut rows = statement.query(params.as_slice())?;
        while let Some(row) = rows.next()? {
            reader.check()?;
            candidates.push(PageKey {
                row_id: row.get(0)?,
                at: row.get(1)?,
                kind: kind_rank,
            });
        }
        Ok(())
    }
}

/// The table of `kind` and the SQL of the time its hits are ordered by, for
/// its row `r`. The time is NULL for a Claim without evidence in its Scope.
pub(crate) const fn ordered_by(kind: RecordKind) -> (&'static str, &'static str) {
    match kind {
        RecordKind::Memory => ("memory_input", "coalesce(r.occurred_at, r.saved_at)"),
        // CROSS JOIN fixes the order: the evidence of the Claim first. Left
        // to choose, SQLite walks every Memory of the Scope for each Claim.
        RecordKind::Claim => (
            "claim",
            "(SELECT max(coalesce(m.occurred_at, m.saved_at))
                FROM claim_evidence AS e CROSS JOIN memory_input AS m ON m.row_id = e.input_row_id
                WHERE e.claim_row_id = r.row_id AND m.scope_id = r.scope_id
                  AND m.saved_at <= :known_at)",
        ),
        RecordKind::Topic => ("topic", "r.known_from"),
        RecordKind::Entity => ("entity", "r.known_from"),
    }
}

/// Matches `:source_tag` on a Memory or on evidence for a Claim visible at `:known_at`.
pub(crate) fn source_tag_sql(kind: RecordKind, alias: &str) -> String {
    let (relation, owner) = match kind {
        RecordKind::Memory => return format!("{alias}.source_tag = :source_tag"),
        RecordKind::Claim => {
            return format!(
                "EXISTS (SELECT 1 FROM claim_evidence AS e
                    CROSS JOIN memory_input AS m ON m.row_id = e.input_row_id
                    WHERE e.claim_row_id = {alias}.row_id AND m.scope_id = {alias}.scope_id
                      AND m.saved_at <= :known_at AND m.source_tag = :source_tag)"
            );
        }
        RecordKind::Topic => ("topic_member", "topic_row_id"),
        RecordKind::Entity => ("entity_claim", "entity_row_id"),
    };
    let evidence = source_tag_sql(RecordKind::Claim, "c");
    let published = published_at("c");
    format!(
        "EXISTS (SELECT 1 FROM {relation} AS link
            CROSS JOIN claim AS c ON c.row_id = link.claim_row_id
            WHERE link.{owner} = {alias}.row_id AND c.scope_id = {alias}.scope_id
              AND {published} AND {evidence})"
    )
}

fn knowledge_index_fields(kind: RecordKind) -> String {
    match kind {
        RecordKind::Memory => String::new(),
        RecordKind::Claim => format!("'{}'", KnowledgeText::Claim.as_str()),
        RecordKind::Topic => format!("'{}'", KnowledgeText::TopicTitle.as_str()),
        RecordKind::Entity => format!(
            "'{}', '{}'",
            KnowledgeText::EntityName.as_str(),
            KnowledgeText::EntityDescription.as_str(),
        ),
    }
}

fn match_filter(kind: RecordKind) -> String {
    match kind {
        RecordKind::Memory => String::from(
            "AND r.row_id IN (SELECT rowid FROM memory_fts WHERE memory_fts MATCH :matching)",
        ),
        RecordKind::Claim | RecordKind::Topic => format!(
            "AND r.row_id IN (
                     SELECT k.record_row_id FROM knowledge_fts
                     JOIN knowledge_text AS k ON k.row_id = knowledge_fts.rowid
                     WHERE knowledge_fts MATCH :matching AND k.kind IN ({})
                 )",
            knowledge_index_fields(kind),
        ),
        RecordKind::Entity => format!("AND r.row_id IN ({})", matching_entities_sql()),
    }
}

pub(crate) fn entity_terms_json(
    terms: &[String],
    check: impl Fn() -> Result<()>,
) -> Result<String> {
    let mut expressions = Vec::with_capacity(terms.len());
    for term in terms {
        check()?;
        expressions.push(match_expression(std::slice::from_ref(term), Combine::All));
    }
    serde_json::to_string(&expressions)
        .map_err(|_| Error::Corrupt("failed to encode Entity search terms"))
}

pub(crate) fn matching_entities_sql() -> String {
    format!(
        "SELECT k.record_row_id FROM json_each(:matching) AS term
             CROSS JOIN knowledge_fts ON knowledge_fts MATCH term.value
             JOIN knowledge_text AS k ON k.row_id = knowledge_fts.rowid
             WHERE k.kind IN ({})
             GROUP BY k.record_row_id
             HAVING count(DISTINCT term.key) = json_array_length(:matching)",
        knowledge_index_fields(RecordKind::Entity)
    )
}

impl PageKey {
    /// Reads the hit of the key. Without terms, the excerpt starts at the
    /// beginning of the text.
    pub(crate) fn read(self, reader: &Reader<'_>, terms: &[String]) -> Result<FindHit> {
        reader.check()?;
        let id = [self.row_id];
        let kind = self.kind()?;
        let (scope_id, record, text): (_, _, String) = match kind {
            RecordKind::Memory => {
                let memory = crate::memory::memory_by_row(reader, self.row_id)?;
                (
                    memory.scope_id,
                    FindRecord::Memory(memory.attributes),
                    memory.body,
                )
            }
            RecordKind::Claim => {
                let (scope, claim_id, position, text, environment_id): (_, _, Option<String>, _, _) = reader
                    .prepare_cached(
                        "SELECT scope_id, claim_id, position, text, environment_id FROM claim WHERE row_id = ?",
                    )?
                    .query_row(id, |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?))
                    })?;
                let position = position
                    .as_deref()
                    .map(|stored| {
                        Position::from_stored(stored)
                            .ok_or(Error::Corrupt("unknown Claim position"))
                    })
                    .transpose()?;
                (
                    scope,
                    FindRecord::Claim {
                        id: claim_id,
                        environment_id,
                        position,
                    },
                    text,
                )
            }
            RecordKind::Topic => {
                let (scope, topic_id, category, title, environment_id): (_, _, String, _, _) = reader
                    .prepare_cached(
                        "SELECT scope_id, topic_id, category, title, environment_id FROM topic WHERE row_id = ?",
                    )?
                    .query_row(id, |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?))
                    })?;
                let category = TopicCategory::from_stored(&category)
                    .ok_or(Error::Corrupt("unknown Topic category"))?;
                (
                    scope,
                    FindRecord::Topic {
                        id: topic_id,
                        environment_id,
                        category,
                    },
                    title,
                )
            }
            RecordKind::Entity => reader
                .prepare_cached(
                    "SELECT scope_id, entity_id, name, description, environment_id FROM entity WHERE row_id = ?",
                )?
                .query_row(id, |row| {
                    let mut text: String = row.get(2)?;
                    if let Some(description) = row.get::<_, Option<String>>(3)? {
                        text.push('\n');
                        text.push_str(&description);
                    }
                    Ok((row.get(0)?, FindRecord::Entity { id: row.get(1)?, environment_id: row.get(4)? }, text))
                })?,
        };
        // The index matches whole words exactly, so the words of the query
        // are the words to look for in the text.
        let hit = first_match(reader, &text, terms)?;
        Ok(FindHit {
            scope_id,
            at: self.at,
            record,
            excerpt: excerpt(&text, hit, EXCERPT_LIMIT),
        })
    }
}

fn first_match(
    reader: &Reader<'_>,
    text: &str,
    terms: &[String],
) -> Result<Option<(usize, usize)>> {
    if terms.is_empty() {
        return Ok(None);
    }
    // The shared lexical scorer prefers passages with more terms. Applying it
    // one passage at a time keeps a later passage from moving the find excerpt.
    let chars: Vec<_> = text.chars().collect();
    for (start, end) in lexical::passages(text) {
        reader.check()?;
        let passage: String = chars[start..end].iter().collect();
        if let Some(hit) = best_lexical_match(&passage, terms)? {
            return Ok(Some((start + hit.start, start + hit.end)));
        }
    }
    Ok(None)
}
