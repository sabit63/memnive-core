//! The schema of a new database and the marks that identify it.

/// Every table and index, in the order the design document defines them.
pub(crate) const SCHEMA: &str = include_str!("schema.sql");

/// `PRAGMA application_id` of a core database ("MNVC").
pub(crate) const APPLICATION_ID: i64 = 0x4D4E_5643;

/// `PRAGMA user_version` of this schema. Other versions are refused.
pub(crate) const SCHEMA_VERSION: i64 = 1;

#[cfg(test)]
mod tests {
    use super::*;

    /// The SQL blocks of the design document, joined the way `schema.sql` was made.
    fn design_sql() -> String {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/design.md");
        let design = std::fs::read_to_string(path).unwrap();
        let mut blocks = Vec::new();
        let mut rest = design.as_str();
        while let Some(start) = rest.find("```sql\n") {
            let body = &rest[start + 7..];
            let end = body.find("```").unwrap();
            blocks.push(&body[..end]);
            rest = &body[end + 3..];
        }
        blocks.join("\n")
    }

    #[test]
    fn schema_is_the_sql_of_the_design_document() {
        assert_eq!(SCHEMA, design_sql());
    }

    #[test]
    fn schema_creates_every_table_and_index() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(SCHEMA).unwrap();
        let count = |kind: &str| -> i64 {
            db.query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = ? \
                 AND name NOT LIKE 'sqlite_%' AND name NOT LIKE '%\\_fts\\_%' ESCAPE '\\'",
                [kind],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!((count("table"), count("index")), (33, 33));
    }
}
