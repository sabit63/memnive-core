//! The schema of a new database and the mark that identifies it.

/// Every table and index.
pub(crate) const SCHEMA: &str = include_str!("schema.sql");

/// `PRAGMA application_id` of a core database ("MNVC").
pub(crate) const APPLICATION_ID: i64 = 0x4D4E_5643;

#[cfg(test)]
mod tests {
    #[test]
    fn schema_executes() {
        let _db = crate::testing::TestDb::new();
    }
}
