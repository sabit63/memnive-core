//! The lexical indexes: what goes into FTS5 and how a query is written.
//!
//! Both indexes store the extracted words of a text and the parts of words
//! joined by `.`, `_` or `:`, as given by [`index_words`]. The terms are
//! joined by spaces in an ordinary FTS5 table with `secure-delete`, so
//! deleting a row removes its terms from the index at once. The Scope sweeper
//! disables `secure-delete` for its own writes and removes the deleted words
//! by merging segments.
//!
//! A word goes into the index as a token of ASCII lowercase letters and
//! digits. FTS5's `unicode61` tokenizer would otherwise cut a word at its
//! punctuation (`can't` into `can` and `t`) and drop diacritics (`café` to
//! `cafe`), and a match would no longer be a whole extracted word.
//! With the encoding a query word from [`super::words::words`] matches an
//! exact indexed term after `NFKC_Casefold` ([`super::words::normalize`]), so
//! case and full-width or half-width forms do not matter.

use super::words::index_words;
use crate::error::Result;
use crate::hash::sha256;
use crate::{Error, RecordKind};
use rusqlite::{Connection, params};
use std::fmt::Write;

/// The kinds of knowledge text kept in `knowledge_fts`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KnowledgeText {
    /// The text of a Claim (`claim.row_id`).
    Claim,
    /// The title of a Topic (`topic.row_id`).
    TopicTitle,
    /// The name of an Entity (`entity.row_id`).
    EntityName,
    /// One alias of an Entity (`entity_alias.row_id`).
    EntityAlias,
    /// The description of an Entity (`entity.row_id`).
    EntityDescription,
    /// The name of a shared profile (`entity_profile_name.row_id`).
    ProfileName,
}

impl KnowledgeText {
    /// The value stored in `knowledge_text.kind`.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Claim => "claim",
            Self::TopicTitle => "topic_title",
            Self::EntityName => "entity_name",
            Self::EntityAlias => "entity_alias",
            Self::EntityDescription => "entity_description",
            Self::ProfileName => "profile_name",
        }
    }
}

/// The version of the rules for turning text into index terms with Unicode
/// word boundaries, `NFKC_Casefold`, IPADIC analysis, joined word parts, stop
/// words and token encoding. A database keeps the version it was indexed under
/// in `core_state.rules_version` and is refused under another, since its stored
/// terms would no longer meet the terms of a query. Raise it whenever
/// [`index_terms`] can give another result for some text.
pub(crate) const RULES_VERSION: i64 = 2;

/// The longest token stored as written, in bytes. FTS5 cuts a token at
/// 32,768 bytes, far above this.
const MAX_PLAIN_TOKEN_BYTES: usize = 256;

/// One extracted word as the token the index stores for it.
///
/// `a` to `y` and digits stand for themselves. Every other character is
/// written as `z`, its code point in hexadecimal, and `z` again, so two
/// different words never share a token.
///
/// A word whose token would be longer than [`MAX_PLAIN_TOKEN_BYTES`] is
/// stored as `zz` and the SHA-256 of the word instead: FTS5 would cut a very
/// long token, and two words that differ only past the cut would match each
/// other. No other token starts with `zz`, because a `z` that opens a code
/// point is followed by a hexadecimal digit.
fn token(word: &str) -> String {
    let mut token = String::with_capacity(word.len());
    for character in word.chars() {
        if matches!(character, 'a'..='y' | '0'..='9') {
            token.push(character);
        } else {
            write!(token, "z{:x}z", u32::from(character)).expect("writing to a String cannot fail");
        }
        if token.len() > MAX_PLAIN_TOKEN_BYTES {
            return digest_token(word);
        }
    }
    token
}

fn digest_token(word: &str) -> String {
    let mut token = String::from("zz");
    for byte in sha256(word.as_bytes()) {
        write!(token, "{byte:02x}").expect("writing to a String cannot fail");
    }
    token
}

/// The words of `text` as stored in the `terms` column.
///
/// # Errors
/// Returns [`crate::Error::Analysis`] if the morphological analysis fails.
pub(crate) fn index_terms(text: &str) -> Result<String> {
    Ok(index_words(text)?
        .iter()
        .map(|word| token(word))
        .collect::<Vec<_>>()
        .join(" "))
}

/// Indexes the body of the Memory stored at `row_id`.
///
/// # Errors
/// Returns an error if word extraction or SQLite fails.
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
/// Returns an error if word extraction or SQLite fails.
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
            .map(|term| format!("\"{}\"", token(term)))
            .collect::<Vec<_>>()
            .join(joiner),
    )
}

pub(crate) fn knowledge_index_fields(kind: RecordKind) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::words::words;

    #[test]
    fn match_expressions_quote_every_word() {
        let terms = ["v1.2".to_owned(), "say \"hi\"".to_owned()];
        assert_eq!(
            match_expression(&terms, Combine::All).unwrap(),
            "\"v1z2ez2\" AND \"sayz20zz22zhiz22z\""
        );
        assert_eq!(
            match_expression(&terms[..1], Combine::Any).unwrap(),
            "\"v1z2ez2\""
        );
        assert_eq!(match_expression(&[], Combine::Any), None);
    }

    #[test]
    fn tokens_are_plain_and_never_shared_by_two_words() {
        for (word, expected) in [
            ("lighthouse", "lighthouse"),
            ("can't", "canz27zt"),
            ("café", "cafze9z"),
            ("cafe", "cafe"),
            ("zebra", "z7azebra"),
            ("東京", "z6771zz4eacz"),
        ] {
            assert_eq!(token(word), expected);
            assert!(
                token(word)
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            );
        }
        // A literal run can never be read as an escape, or the reverse.
        assert_ne!(token("z7az"), token("zz"));
        assert_ne!(token("27"), token("'"));
    }

    #[test]
    fn the_index_matches_whole_words_only() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(crate::schema::SCHEMA).unwrap();
        for (row_id, body) in [(1, "I can't stay"), (2, "yes we can"), (3, "a café table")] {
            index_memory(&db, row_id, body).unwrap();
        }
        let rows = |word: &str| -> Vec<i64> {
            let expression = match_expression(&[word.to_owned()], Combine::All).unwrap();
            db.prepare("SELECT rowid FROM memory_fts WHERE memory_fts MATCH ? ORDER BY rowid")
                .unwrap()
                .query_map([expression], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        assert_eq!(rows("can"), [2]);
        assert_eq!(rows("can't"), [1]);
        assert_eq!(rows("café"), [3]);
        assert!(rows("cafe").is_empty());
    }

    #[test]
    fn long_words_keep_their_own_tokens() {
        // Each `z` takes four bytes, so the plain tokens of these two words
        // would be equal up to where FTS5 cuts a token.
        let long = "z".repeat(8_192);
        let (first, second) = (format!("{long}a"), format!("{long}b"));
        assert!(token(&first).starts_with("zz"));
        assert_eq!(token(&first).len(), 66);
        assert_ne!(token(&first), token(&second));
        assert_eq!(token(&first), token(&first.clone()));
        // The longest plain token and the shortest replaced one.
        assert_eq!(token(&"a".repeat(256)), "a".repeat(256));
        assert!(token(&"a".repeat(257)).starts_with("zz"));

        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(crate::schema::SCHEMA).unwrap();
        index_memory(&db, 1, &first).unwrap();
        let matches = |word: &str| -> bool {
            let expression = match_expression(&[word.to_owned()], Combine::All).unwrap();
            db.prepare("SELECT 1 FROM memory_fts WHERE memory_fts MATCH ?")
                .unwrap()
                .exists([expression])
                .unwrap()
        };
        assert!(matches(&first));
        assert!(!matches(&second));
    }

    #[test]
    fn full_width_and_half_width_forms_find_each_other() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(crate::schema::SCHEMA).unwrap();
        for (row_id, body) in [
            (1, "ＡＰＩキーはﾃﾞｰﾀﾍﾞｰｽに保存"),
            (2, "API key is in the database"),
            (3, "iPhone15を買った"),
        ] {
            index_memory(&db, row_id, body).unwrap();
        }
        let rows = |text: &str| -> Vec<i64> {
            let expression = match_expression(&words(text).unwrap(), Combine::Any).unwrap();
            db.prepare("SELECT rowid FROM memory_fts WHERE memory_fts MATCH ? ORDER BY rowid")
                .unwrap()
                .query_map([expression], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        assert_eq!(rows("api"), [1, 2]);
        assert_eq!(rows("ＡＰＩ"), [1, 2]);
        assert_eq!(rows("データベース"), [1]);
        assert_eq!(rows("ﾃﾞｰﾀﾍﾞｰｽ"), [1]);
        assert_eq!(rows("ｉＰｈｏｎｅ１５"), [3]);
        assert_eq!(rows("IPHONE15"), [3]);
    }

    #[test]
    fn joined_word_parts_match_in_fts() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(crate::schema::SCHEMA).unwrap();
        for (row_id, body) in [
            (1, "see src/text/words.rs"),
            (2, "https://github.com/org/repo"),
            (3, "pi is 3.14"),
            (4, "pi is 3\u{2060}.14"),
        ] {
            index_memory(&db, row_id, body).unwrap();
        }
        let mut statement = db
            .prepare("SELECT rowid FROM memory_fts WHERE memory_fts MATCH ? ORDER BY rowid")
            .unwrap();
        for (query, expected) in [
            ("words", &[1][..]),
            ("words.rs", &[1]),
            ("rs", &[1]),
            ("github", &[2]),
            ("github.com", &[2]),
            ("14", &[]),
            ("3.14", &[3, 4]),
        ] {
            let expression = match_expression(&words(query).unwrap(), Combine::Any).unwrap();
            let rows: Vec<i64> = statement
                .query_map([expression], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert_eq!(rows, expected, "query {query:?}");
        }
    }

    #[test]
    fn japanese_words_match_inside_compounds_and_across_inflections() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(crate::schema::SCHEMA).unwrap();
        for (row_id, body) in [
            (1, "東京タワーに行った"),
            (2, "寿司を食べました"),
            (3, "京都に住む"),
            (4, "会議の日は来週"),
            (5, "𠮷田さんに会った"),
        ] {
            index_memory(&db, row_id, body).unwrap();
        }
        let rows = |text: &str| -> Vec<i64> {
            let expression = match_expression(&words(text).unwrap(), Combine::All).unwrap();
            db.prepare("SELECT rowid FROM memory_fts WHERE memory_fts MATCH ? ORDER BY rowid")
                .unwrap()
                .query_map([expression], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        assert_eq!(rows("東京"), [1]);
        assert_eq!(rows("タワー"), [1]);
        assert_eq!(rows("行く"), [1]);
        assert_eq!(rows("食べる"), [2]);
        assert_eq!(rows("寿司を食べた"), [2]);
        assert_eq!(rows("京都"), [3]);
        // A word kept in a query of its own is also kept inside a sentence.
        assert_eq!(rows("会議 日"), [4]);
        // A kanji that IPADIC does not know is still a word.
        assert_eq!(rows("𠮷田"), [5]);
        assert_eq!(rows("𠮷"), [5]);
    }

    #[test]
    fn both_lowercase_sigmas_are_one_letter() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(crate::schema::SCHEMA).unwrap();
        index_memory(&db, 1, "ΟΔΟΣ").unwrap();
        index_memory(&db, 2, "ς").unwrap();
        let rows = |text: &str| -> Vec<i64> {
            let expression = match_expression(&words(text).unwrap(), Combine::All).unwrap();
            db.prepare("SELECT rowid FROM memory_fts WHERE memory_fts MATCH ? ORDER BY rowid")
                .unwrap()
                .query_map([expression], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        assert_eq!(rows("οδος"), [1]);
        assert_eq!(rows("οδοσ"), [1]);
        assert_eq!(rows("Σ"), [2]);
        assert_eq!(rows("σ"), [2]);
    }
}
