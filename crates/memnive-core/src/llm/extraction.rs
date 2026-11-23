//! State and publication shared by the two extraction stages.

use super::{LlmWork, ReadView, SaveLlmOutcome};
use crate::db::{Reader, Writer};
use crate::error::Result;
use crate::hash::FieldHasher;
use crate::ids::{GroupId, ScopeId, TargetKey};
use crate::text::index::{KnowledgeText, index_knowledge};
use crate::types::Stage;
use rusqlite::{OptionalExtension, params};

/// Selects the row IDs of an extraction group's Memories. `?1` is the Scope
/// and `?2` the group: a conversation ID, or the input ID of a Memory saved
/// without one.
///
/// Each branch has an index: `memory_input_by_conversation` and the input
/// ID. With one `OR` instead, SQLite walks every Memory of the Scope. The
/// list holds row IDs only; a read in time order uses its own two branches
/// so that no body is sorted.
macro_rules! group_memory_rows {
    () => {
        "SELECT row_id FROM memory_input WHERE scope_id = ?1 AND conversation_id = ?2
         UNION ALL
         SELECT row_id FROM memory_input
         WHERE scope_id = ?1 AND conversation_id IS NULL AND input_id = ?2"
    };
}
pub(crate) use group_memory_rows;

pub(super) const MARK_GROUP_DONE_SQL: &str = concat!(
    "INSERT INTO extraction_done(input_row_id)
     SELECT m.row_id FROM memory_input m
     WHERE m.row_id IN (",
    group_memory_rows!(),
    ") AND m.row_id <= ?3
       AND NOT EXISTS (SELECT 1 FROM extraction_done e WHERE e.input_row_id = m.row_id)"
);

// `INDEXED BY` keeps the lookup by Section. With the `scope_id` term, SQLite
// would walk every Topic or Entity of the Scope instead.
pub(super) const PUBLISH_TOPICS_SQL: &str = "UPDATE topic INDEXED BY topic_by_section
     SET known_from = ?1
     WHERE scope_id = ?2 AND known_from IS NULL AND section_row_id IN (
         SELECT row_id FROM section WHERE scope_id = ?2 AND group_id = ?3
         UNION ALL
         SELECT row_id FROM section WHERE scope_id = ?2 AND row_id = ?4
     )
     RETURNING row_id, title";

pub(super) const PUBLISH_ENTITIES_SQL: &str = "UPDATE entity INDEXED BY entity_by_section
     SET known_from = ?1
     WHERE scope_id = ?2 AND known_from IS NULL AND section_row_id IN (
         SELECT row_id FROM section WHERE scope_id = ?2 AND group_id = ?3
         UNION ALL
         SELECT row_id FROM section WHERE scope_id = ?2 AND row_id = ?4
     )
     RETURNING row_id, name, description, name_key";

// Start from the rebuild queue, so an empty queue never scans Sections.
// The queue's row order also avoids a temporary sort.
pub(super) const SECTION_REBUILDS_SQL: &str = "SELECT r.section_row_id FROM section_rebuild r
     CROSS JOIN section s ON s.row_id = r.section_row_id
     WHERE s.scope_id = ? ORDER BY r.section_row_id";

pub(super) fn list(
    reader: &Reader<'_>,
    stage: Stage,
    scopes: &[ScopeId],
    limit: u32,
) -> Result<Vec<LlmWork>> {
    let mut result = Vec::new();
    let mut failed = reader.prepare_cached(
        "SELECT 1 FROM llm_failure WHERE stage = ? AND scope_id = ? AND target_key = ?",
    )?;
    for &scope_id in scopes {
        reader.check()?;
        let scope_start = result.len();
        let mut statement = reader.prepare_cached(match stage {
            Stage::Plan => {
                "SELECT coalesce(m.conversation_id, m.input_id) AS extraction_group, min(m.saved_at)
                 FROM memory_input m
                 LEFT JOIN extraction_draft d
                   ON d.scope_id = m.scope_id AND d.group_id = coalesce(m.conversation_id, m.input_id)
                 WHERE m.scope_id = ?1 AND coalesce(d.read_complete, 0) = 0
                   AND NOT EXISTS (SELECT 1 FROM extraction_done e WHERE e.input_row_id = m.row_id)
                 GROUP BY extraction_group
                 ORDER BY min(m.saved_at), extraction_group"
            }
            _ => {
                "SELECT group_id, NULL FROM extraction_draft
                 WHERE scope_id = ?1 AND read_complete = 1 ORDER BY group_id"
            }
        })?;
        let mut rows = statement.query([scope_id])?;
        while let Some(row) = rows.next()? {
            reader.check()?;
            let target_key = TargetKey::of_group(row.get(0)?);
            if !failed.exists(params![stage.as_str(), scope_id, target_key])? {
                result.push(LlmWork {
                    scope_id,
                    target_key,
                    first_pending_saved_at: row.get(1)?,
                });
                if stage == Stage::Plan {
                    // Each Scope can contribute at most the requested number of items.
                    if result.len() - scope_start == limit as usize {
                        break;
                    }
                    continue;
                }
                if result.len() == limit as usize {
                    return Ok(result);
                }
            }
        }
        if stage == Stage::Contents {
            let mut statement = reader.prepare_cached(SECTION_REBUILDS_SQL)?;
            let mut rows = statement.query([scope_id])?;
            while let Some(row) = rows.next()? {
                reader.check()?;
                let target_key = TargetKey::of_section(row.get(0)?);
                if !failed.exists(params![stage.as_str(), scope_id, target_key])? {
                    result.push(LlmWork {
                        scope_id,
                        target_key,
                        first_pending_saved_at: None,
                    });
                    if result.len() == limit as usize {
                        return Ok(result);
                    }
                }
            }
        }
    }
    if stage == Stage::Plan {
        result.sort_unstable_by_key(|work| {
            (
                work.first_pending_saved_at,
                *work.scope_id.as_bytes(),
                *work.target_key.as_bytes(),
            )
        });
        result.truncate(limit as usize);
    }
    Ok(result)
}

pub(super) fn body_hash(body: &str) -> [u8; 32] {
    FieldHasher::new("llm-memory-content").text(body).finish()
}

#[derive(Debug)]
pub(super) struct Draft {
    pub(super) id: GroupId,
    pub(super) revision: i64,
    pub(super) max_row: i64,
    pub(super) read_row: i64,
    pub(super) read_char: usize,
    pub(super) read_complete: bool,
    pub(super) organized_row: Option<i64>,
}

impl Draft {
    pub(super) fn load(db: &ReadView<'_>, scope: ScopeId, group: GroupId) -> Result<Option<Self>> {
        Ok(db
            .query_row(
                "SELECT draft_id, revision, max_input_row_id, coalesce(read_input_row_id, 0),
                        coalesce(read_char, 0), read_complete, organized_claim_row_id
                 FROM extraction_draft WHERE scope_id = ? AND group_id = ?",
                params![scope, group],
                |row| {
                    Ok(Self {
                        id: row.get(0)?,
                        revision: row.get(1)?,
                        max_row: row.get(2)?,
                        read_row: row.get(3)?,
                        read_char: row.get::<_, u32>(4)? as usize,
                        read_complete: row.get(5)?,
                        organized_row: row.get(6)?,
                    })
                },
            )
            .optional()?)
    }

    pub(super) fn hash(&self, hasher: &mut FieldHasher) {
        hasher
            .bytes(self.id.as_bytes())
            .int(self.revision)
            .int(self.max_row)
            .int(self.read_row)
            .int(self.read_char as i64)
            .int(i64::from(self.read_complete))
            .optional_int(self.organized_row);
    }
}

pub(super) fn publish_group(
    writer: &Writer<'_>,
    scope: ScopeId,
    group: GroupId,
    max_row: i64,
) -> Result<SaveLlmOutcome> {
    let now = writer.now();
    let mut statement = writer.prepare_cached(
        "UPDATE claim SET known_from = ?1
         WHERE scope_id = ?2 AND group_id = ?3 AND known_from IS NULL RETURNING row_id, text",
    )?;
    let mut rows = statement.query(params![now, scope, group])?;
    while let Some(row) = rows.next()? {
        writer.check()?;
        let text: String = row.get(1)?;
        index_knowledge(writer, KnowledgeText::Claim, row.get(0)?, &text)?;
    }
    publish_topics_and_entities(writer, scope, Publication::Group(group))?;
    writer.execute(MARK_GROUP_DONE_SQL, params![scope, group, max_row])?;
    writer.execute(
        "DELETE FROM extraction_draft WHERE scope_id = ? AND group_id = ?",
        params![scope, group],
    )?;
    Ok(SaveLlmOutcome::Published)
}

#[derive(Clone, Copy)]
pub(super) enum Publication {
    Group(GroupId),
    Section(i64),
}

pub(super) fn publish_topics_and_entities(
    writer: &Writer<'_>,
    scope: ScopeId,
    publication: Publication,
) -> Result<()> {
    let now = writer.now();
    let mut topics = writer.prepare_cached(PUBLISH_TOPICS_SQL)?;
    let mut entities = writer.prepare_cached(PUBLISH_ENTITIES_SQL)?;
    let (group, section) = match publication {
        Publication::Group(group) => (Some(group), None),
        Publication::Section(section) => (None, Some(section)),
    };
    let mut rows = topics.query(params![now, scope, group, section])?;
    while let Some(row) = rows.next()? {
        writer.check()?;
        let title: String = row.get(1)?;
        index_knowledge(writer, KnowledgeText::TopicTitle, row.get(0)?, &title)?;
    }
    let mut published = Vec::new();
    let mut rows = entities.query(params![now, scope, group, section])?;
    while let Some(row) = rows.next()? {
        writer.check()?;
        let row_id = row.get(0)?;
        let name: String = row.get(1)?;
        index_knowledge(writer, KnowledgeText::EntityName, row_id, &name)?;
        if let Some(description) = row.get::<_, Option<String>>(2)? {
            index_knowledge(
                writer,
                KnowledgeText::EntityDescription,
                row_id,
                &description,
            )?;
        }
        crate::entity_profiles::create(writer, scope, row_id, &name)?;
        published.push((row_id, row.get(3)?));
    }
    // RETURNING does not guarantee row order.
    published.sort_unstable_by_key(|&(row_id, _)| row_id);
    super::entity::write_name_candidates(writer, scope, &published)
}
