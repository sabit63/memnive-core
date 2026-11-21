use std::cmp::Reverse;

use rusqlite::named_params;
use rusqlite::types::ToSql;

use super::cursor::PageKey;
use super::{FindHit, FindRecord, FindTargets};
use crate::db::Reader;
use crate::error::{Error, Result};
use crate::knowledge::visibility::published_at;
use crate::model::{MemoryAttributes, Position, TopicCategory};
use crate::text::index::{Combine, KnowledgeText, match_expression};
use crate::text::lexical::{self, best_lexical_match, excerpt};
use crate::types::{Period, RecordKind};

pub(super) struct Query<'a> {
    pub(super) scopes: &'a str,
    pub(super) period: Period,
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
                let mut expressions = Vec::with_capacity(terms.len());
                for term in terms {
                    reader.check()?;
                    expressions.push(match_expression(std::slice::from_ref(term), Combine::All));
                }
                entity_terms = serde_json::to_string(&expressions)
                    .map_err(|_| Error::Corrupt("failed to encode Entity search terms"))?;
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
        let (table, at) = match kind {
            RecordKind::Memory => ("memory_input", "coalesce(r.occurred_at, r.saved_at)"),
            RecordKind::Claim => (
                "claim",
                "(SELECT max(coalesce(m.occurred_at, m.saved_at))
                FROM claim_evidence AS e JOIN memory_input AS m ON m.row_id = e.input_row_id
                WHERE e.claim_row_id = r.row_id AND m.scope_id = r.scope_id)",
            ),
            RecordKind::Topic => ("topic", "r.known_from"),
            RecordKind::Entity => ("entity", "r.known_from"),
        };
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
        // Each kind contributes at most `take` keys. No kind can contribute
        // more than that to the globally ordered page or its extra row.
        let sql = format!(
            "SELECT row_id, at FROM (
                 SELECT r.row_id, {at} AS at FROM {table} AS r
                 WHERE r.scope_id IN (SELECT unhex(value, '-') FROM json_each(:scopes))
                   AND {visible} {match_filter}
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
        RecordKind::Entity => format!(
            "AND r.row_id IN (
                 SELECT k.record_row_id FROM json_each(:matching) AS term
                 CROSS JOIN knowledge_fts ON knowledge_fts MATCH term.value
                 JOIN knowledge_text AS k ON k.row_id = knowledge_fts.rowid
                 WHERE k.kind IN ({})
                 GROUP BY k.record_row_id
                 HAVING count(DISTINCT term.key) = json_array_length(:matching)
             )",
            knowledge_index_fields(kind),
        ),
    }
}

impl PageKey {
    pub(super) fn read(self, reader: &Reader<'_>, expression: Option<&str>) -> Result<FindHit> {
        reader.check()?;
        let id = [self.row_id];
        let kind = self.kind()?;
        let (scope_id, record, text): (_, _, String) = match kind {
            RecordKind::Memory => reader
                .prepare_cached(
                    "SELECT scope_id, input_id, speaker, occurred_at, saved_at, saved_time_zone,
                        source_tag, body FROM memory_input WHERE row_id = ?",
                )?
                .query_row(id, |row| {
                    Ok((
                        row.get(0)?,
                        FindRecord::Memory(MemoryAttributes {
                            input_id: row.get(1)?,
                            speaker: row.get(2)?,
                            occurred_at: row.get(3)?,
                            saved_at: row.get(4)?,
                            saved_time_zone: row.get(5)?,
                            source_tag: row.get(6)?,
                        }),
                        row.get(7)?,
                    ))
                })?,
            RecordKind::Claim => {
                let (scope, claim_id, position, text): (_, _, Option<String>, _) = reader
                    .prepare_cached(
                        "SELECT scope_id, claim_id, position, text FROM claim WHERE row_id = ?",
                    )?
                    .query_row(id, |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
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
                        position,
                    },
                    text,
                )
            }
            RecordKind::Topic => {
                let (scope, topic_id, category, title): (_, _, String, _) = reader
                    .prepare_cached(
                        "SELECT scope_id, topic_id, category, title FROM topic WHERE row_id = ?",
                    )?
                    .query_row(id, |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                    })?;
                let category = TopicCategory::from_stored(&category)
                    .ok_or(Error::Corrupt("unknown Topic category"))?;
                (
                    scope,
                    FindRecord::Topic {
                        id: topic_id,
                        category,
                    },
                    title,
                )
            }
            RecordKind::Entity => reader
                .prepare_cached(
                    "SELECT scope_id, entity_id, name, description FROM entity WHERE row_id = ?",
                )?
                .query_row(id, |row| {
                    let mut text: String = row.get(2)?;
                    if let Some(description) = row.get::<_, Option<String>>(3)? {
                        text.push('\n');
                        text.push_str(&description);
                    }
                    Ok((row.get(0)?, FindRecord::Entity { id: row.get(1)? }, text))
                })?,
        };
        let hit = if let Some(expression) = expression {
            let terms = highlighted_terms(reader, kind, self.row_id, expression)?;
            first_match(reader, &text, &terms)?
        } else {
            None
        };
        Ok(FindHit {
            scope_id,
            at: self.at,
            record,
            excerpt: excerpt(&text, hit),
        })
    }
}

fn highlighted_terms(
    reader: &Reader<'_>,
    kind: RecordKind,
    row_id: i64,
    expression: &str,
) -> Result<Vec<String>> {
    let sql = if kind == RecordKind::Memory {
        String::from(
            "SELECT highlight(memory_fts, 0, char(1), char(2)) FROM memory_fts
             WHERE rowid = :row AND memory_fts MATCH :expression",
        )
    } else {
        format!(
            "SELECT highlight(knowledge_fts, 0, char(1), char(2)) FROM knowledge_text AS k
             JOIN knowledge_fts ON knowledge_fts.rowid = k.row_id
             WHERE k.record_row_id = :row AND k.kind IN ({}) AND knowledge_fts MATCH :expression",
            knowledge_index_fields(kind),
        )
    };
    let mut statement = reader.prepare_cached(&sql)?;
    let mut rows = statement.query(named_params! { ":row": row_id, ":expression": expression })?;
    let mut terms = Vec::new();
    while let Some(row) = rows.next()? {
        let indexed: String = row.get(0)?;
        let mut in_match = false;
        // The index joins ICU words with spaces. Recover whole ICU words even
        // when unicode61 folds accents or highlights part of an ICU word.
        const START: char = '\u{1}';
        const END: char = '\u{2}';
        for term in indexed.split(' ') {
            reader.check()?;
            if in_match || term.contains(START) {
                terms.push(term.replace([START, END], ""));
            }
            if let Some(marker) = term.rfind([START, END]) {
                in_match = term.as_bytes()[marker] == b'\x01';
            }
        }
    }
    terms.sort_unstable();
    terms.dedup();
    Ok(terms)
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
        if let Some(hit) = best_lexical_match(&passage, terms) {
            return Ok(Some((start + hit.start, start + hit.end)));
        }
    }
    Ok(None)
}
