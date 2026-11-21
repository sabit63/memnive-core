//! Physical deletion of one record and the rows that refer to it.

use super::{delete_rows, row_ids};
use crate::db::Writer;
use crate::error::Result;
use crate::text::index::{KnowledgeText, unindex_knowledge, unindex_memory};

pub(super) fn delete_memory(w: &Writer<'_>, memory: i64) -> Result<()> {
    w.check()?;
    unindex_memory(w, memory)?;
    delete_rows(
        w,
        [memory],
        &[
            "DELETE FROM memory_vector WHERE input_row_id = ?",
            "DELETE FROM vector_failure WHERE input_row_id = ?",
            "DELETE FROM extraction_done WHERE input_row_id = ?",
            "DELETE FROM memory_input WHERE row_id = ?",
        ],
    )
}

pub(super) fn delete_claim(w: &Writer<'_>, claim: i64) -> Result<()> {
    w.check()?;
    unindex_knowledge(w, KnowledgeText::Claim, claim)?;
    delete_rows(
        w,
        [claim],
        &[
            "DELETE FROM claim_time WHERE claim_row_id = ?",
            "DELETE FROM claim_evidence WHERE claim_row_id = ?",
            "DELETE FROM claim_vector WHERE claim_row_id = ?",
            "DELETE FROM claim_vector_failure WHERE claim_row_id = ?",
            "DELETE FROM topic_member WHERE claim_row_id = ?",
            "DELETE FROM entity_claim WHERE claim_row_id = ?",
            "DELETE FROM claim_candidate WHERE source_claim_row_id = ?1 OR candidate_claim_row_id = ?1",
            "DELETE FROM claim_judgment WHERE source_claim_row_id = ?1 OR candidate_claim_row_id = ?1",
            "DELETE FROM claim WHERE row_id = ?",
        ],
    )
}

pub(super) fn delete_topic(w: &Writer<'_>, topic: i64) -> Result<()> {
    w.check()?;
    unindex_knowledge(w, KnowledgeText::TopicTitle, topic)?;
    delete_rows(
        w,
        [topic],
        &[
            "DELETE FROM topic_member WHERE topic_row_id = ?",
            "DELETE FROM topic WHERE row_id = ?",
        ],
    )
}

pub(super) fn delete_entity(w: &Writer<'_>, entity: i64) -> Result<()> {
    w.check()?;
    for profile in row_ids(
        w,
        "SELECT profile_row_id FROM entity_profile_member WHERE entity_row_id = ?",
        [entity],
    )? {
        delete_profile(w, profile)?;
    }
    unindex_knowledge(w, KnowledgeText::EntityName, entity)?;
    unindex_knowledge(w, KnowledgeText::EntityDescription, entity)?;
    delete_rows(
        w,
        [entity],
        &[
            "DELETE FROM entity_claim WHERE entity_row_id = ?",
            "DELETE FROM entity_vector WHERE entity_row_id = ?",
            "DELETE FROM entity_vector_failure WHERE entity_row_id = ?",
            "DELETE FROM entity_candidate WHERE left_entity_row_id = ?1 OR right_entity_row_id = ?1",
            "DELETE FROM entity_judgment WHERE left_entity_row_id = ?1 OR right_entity_row_id = ?1",
            "DELETE FROM entity WHERE row_id = ?",
        ],
    )
}

pub(super) fn delete_profile(w: &Writer<'_>, profile: i64) -> Result<()> {
    w.check()?;
    unindex_knowledge(w, KnowledgeText::ProfileName, profile)?;
    unindex_knowledge(w, KnowledgeText::ProfileDescription, profile)?;
    delete_rows(
        w,
        [profile],
        &[
            "DELETE FROM entity_profile_member WHERE profile_row_id = ?",
            "DELETE FROM entity_profile WHERE row_id = ?",
        ],
    )
}

pub(super) fn delete_section_contents(w: &Writer<'_>, section: i64) -> Result<()> {
    for topic in row_ids(
        w,
        "SELECT row_id FROM topic WHERE section_row_id = ?",
        [section],
    )? {
        delete_topic(w, topic)?;
    }
    for entity in row_ids(
        w,
        "SELECT row_id FROM entity WHERE section_row_id = ?",
        [section],
    )? {
        delete_entity(w, entity)?;
    }
    Ok(())
}
