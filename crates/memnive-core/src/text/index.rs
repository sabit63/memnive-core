//! The lexical indexes: what goes into FTS5 and how a query is written.
//!
//! Both indexes store the extracted words of a text, joined by spaces, in an
//! ordinary FTS5 table with `secure-delete`, so deleting a row removes its
//! words from the index at once.

use super::words::words;
use crate::error::{Error, Result};
use rusqlite::{Connection, params};

/// The kinds of knowledge text kept in `knowledge_fts`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KnowledgeText {
    /// The text of a Claim (`claim.row_id`).
    Claim,
    /// The title of a Topic (`topic.row_id`).
    TopicTitle,
    /// The name of an Entity (`entity.row_id`).
    EntityName,
    /// The description of an Entity (`entity.row_id`).
    EntityDescription,
    /// The name of a shared profile (`entity_profile.row_id`).
    ProfileName,
    /// The description of a shared profile (`entity_profile.row_id`).
    ProfileDescription,
}

impl KnowledgeText {
    /// The value stored in `knowledge_text.kind`.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Claim => "claim",
            Self::TopicTitle => "topic_title",
            Self::EntityName => "entity_name",
            Self::EntityDescription => "entity_description",
            Self::ProfileName => "profile_name",
            Self::ProfileDescription => "profile_description",
        }
    }
}

/// The words of `text` as stored in the `terms` column.
///
/// # Errors
/// Returns [`Error::Segmentation`] if ICU fails.
pub(crate) fn index_terms(text: &str) -> Result<String> {
    Ok(words(text).map_err(Error::Segmentation)?.join(" "))
}

/// Indexes the body of the Memory stored at `row_id`.
///
/// # Errors
/// Returns an error if ICU or SQLite fails.
pub(crate) fn index_memory(db: &Connection, row_id: i64, body: &str) -> Result<()> {
    db.prepare_cached("INSERT INTO memory_fts(rowid, terms) VALUES (?, ?)")?
        .execute(params![row_id, index_terms(body)?])?;
    Ok(())
}

/// Removes the Memory stored at `row_id` from the index.
///
/// # Errors
/// Returns an error if SQLite fails.
pub(crate) fn unindex_memory(db: &Connection, row_id: i64) -> Result<()> {
    db.prepare_cached("DELETE FROM memory_fts WHERE rowid = ?")?
        .execute([row_id])?;
    Ok(())
}

/// Indexes one text of a knowledge record.
///
/// # Errors
/// Returns an error if ICU or SQLite fails.
pub(crate) fn index_knowledge(
    db: &Connection,
    kind: KnowledgeText,
    record_row_id: i64,
    text: &str,
) -> Result<()> {
    db.prepare_cached("INSERT INTO knowledge_text(kind, record_row_id) VALUES (?, ?)")?
        .execute(params![kind.as_str(), record_row_id])?;
    db.prepare_cached("INSERT INTO knowledge_fts(rowid, terms) VALUES (?, ?)")?
        .execute(params![db.last_insert_rowid(), index_terms(text)?])?;
    Ok(())
}

/// Removes one text of a knowledge record from the index, if it is there.
///
/// # Errors
/// Returns an error if SQLite fails.
pub(crate) fn unindex_knowledge(
    db: &Connection,
    kind: KnowledgeText,
    record_row_id: i64,
) -> Result<()> {
    let row_id = db
        .prepare_cached("SELECT row_id FROM knowledge_text WHERE kind = ? AND record_row_id = ?")?
        .query_row(params![kind.as_str(), record_row_id], |row| {
            row.get::<_, i64>(0)
        });
    let row_id = match row_id {
        Ok(row_id) => row_id,
        Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    db.prepare_cached("DELETE FROM knowledge_fts WHERE rowid = ?")?
        .execute([row_id])?;
    db.prepare_cached("DELETE FROM knowledge_text WHERE row_id = ?")?
        .execute([row_id])?;
    Ok(())
}

/// How the words of a query combine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Combine {
    /// Every word must be present (`find`).
    All,
    /// Any word may be present (`search`).
    Any,
}

/// The FTS5 `MATCH` expression for already extracted words, or `None` when
/// there are no words to look for.
pub(crate) fn match_expression(terms: &[String], combine: Combine) -> Option<String> {
    if terms.is_empty() {
        return None;
    }
    let joiner = match combine {
        Combine::All => " AND ",
        Combine::Any => " OR ",
    };
    Some(
        terms
            .iter()
            .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(joiner),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn match_expressions_quote_every_word() {
        let terms = ["v1.2".to_owned(), "say \"hi\"".to_owned()];
        assert_eq!(
            match_expression(&terms, Combine::All).unwrap(),
            "\"v1.2\" AND \"say \"\"hi\"\"\""
        );
        assert_eq!(
            match_expression(&terms[..1], Combine::Any).unwrap(),
            "\"v1.2\""
        );
        assert_eq!(match_expression(&[], Combine::Any), None);
    }
}
