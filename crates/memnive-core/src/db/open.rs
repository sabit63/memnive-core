//! Opening a database: the lock file, schema creation, and validation.

use super::{Conn, Connections, Core, Database, READERS, sweeper::Sweeper, truncate_wal};
use crate::error::{Error, Result};
use crate::schema::{APPLICATION_ID, SCHEMA, SCHEMA_VERSION};
use crate::text::index::RULES_VERSION;
use crate::time::system_now_ms;
use rusqlite::{Connection, OptionalExtension};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
use std::sync::{Arc, Mutex};

/// The oldest SQLite with FTS5 `secure-delete` (3.42.0).
const MIN_SQLITE_VERSION: i32 = 3_042_000;

/// The exclusive lock that lets one process open a database.
#[derive(Debug)]
pub(super) struct LockFile(#[allow(dead_code, reason = "held for its lock")] File);

impl LockFile {
    /// Locks `<db>.lock`, creating it for the owner only.
    ///
    /// # Errors
    /// Returns [`Error::InUse`] at once if another process holds the lock.
    pub(super) fn acquire(db_path: &Path) -> Result<Self> {
        let file = private_options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(beside(db_path, ".lock"))?;
        match file.try_lock() {
            Ok(()) => Ok(Self(file)),
            Err(TryLockError::WouldBlock) => Err(Error::InUse),
            Err(TryLockError::Error(error)) => Err(error.into()),
        }
    }
}

/// A new hidden name in the directory of `path`, for a file that is
/// prepared there and then given its final name.
pub(super) fn temporary_beside(path: &Path, purpose: &str) -> PathBuf {
    path.with_file_name(format!(".{purpose}-{}", uuid::Uuid::new_v4()))
}

/// `<path><suffix>`, for the files SQLite and the core keep beside a database.
pub(super) fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path.as_os_str());
    name.push(suffix);
    PathBuf::from(name)
}

/// Options that create a file readable and writable by its owner only.
pub(super) fn private_options() -> OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut options = OpenOptions::new();
        options.mode(0o600);
        options
    }
    #[cfg(not(unix))]
    OpenOptions::new()
}

/// Refuses a path that is a symbolic link.
pub(super) fn refuse_symbolic_link(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(Error::SymbolicLink),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Whether the file is missing or empty, so a new database is created.
pub(super) fn is_new(path: &Path) -> Result<bool> {
    match fs::metadata(path) {
        Ok(metadata) => Ok(metadata.len() == 0),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error.into()),
    }
}

/// Refuses a SQLite without FTS5 or its `secure-delete` option.
pub(super) fn require_sqlite_features() -> Result<()> {
    if rusqlite::version_number() < MIN_SQLITE_VERSION {
        return Err(Error::SqliteUnsupported("FTS5 secure-delete"));
    }
    let fts5: bool = Connection::open_in_memory()?.query_row(
        "SELECT sqlite_compileoption_used('ENABLE_FTS5')",
        [],
        |row| row.get(0),
    )?;
    if fts5 {
        Ok(())
    } else {
        Err(Error::SqliteUnsupported("FTS5"))
    }
}

/// A file SQLite cannot read as a database is not a core database.
pub(super) fn not_a_database(error: Error) -> Error {
    match error {
        Error::Sqlite(error) if error.code() == Some(rusqlite::ErrorCode::NotADatabase) => {
            Error::NotCoreDatabase
        }
        error => error,
    }
}

/// Refuses a file whose application ID does not identify a core database.
pub(super) fn require_application_id(db: &Connection) -> Result<()> {
    let application_id: i64 = db
        .pragma_query_value(None, "application_id", |row| row.get(0))
        .map_err(|error| not_a_database(error.into()))?;
    if application_id != APPLICATION_ID {
        return Err(Error::NotCoreDatabase);
    }
    Ok(())
}

/// Refuses a core database whose schema version is newer than this build's.
///
/// Reads only the file header, which SQLite reads without parsing the
/// schema. Call it before anything that parses the schema: a newer core may
/// write definitions this SQLite cannot parse. Any other file passes, so that
/// an interrupted creation, empty again, starts over.
pub(super) fn refuse_newer_schema(db: &Connection) -> Result<()> {
    let application_id: i64 = db
        .pragma_query_value(None, "application_id", |row| row.get(0))
        .map_err(|error| not_a_database(error.into()))?;
    if application_id != APPLICATION_ID {
        return Ok(());
    }
    let version: i64 = db
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|error| not_a_database(error.into()))?;
    if version > SCHEMA_VERSION {
        return Err(Error::NewerDatabase);
    }
    Ok(())
}

/// Both open and restore validate the old database before changing it.
pub(super) fn ensure_schema(db: &mut Connection) -> Result<()> {
    let version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version != 1 {
        return require_schema(db);
    }
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    require_application_id(&tx)?;
    require_version(
        tx.pragma_query_value(None, "user_version", |row| row.get(0))?,
        1,
    )?;
    let expected = current_schema()?;
    migrate_v1(&tx, &expected)?;
    require_schema_rows(&tx, &expected)?;
    tx.commit()?;
    Ok(())
}

fn current_schema() -> Result<Vec<SchemaRow>> {
    let expected = Connection::open_in_memory()?;
    expected.execute_batch(SCHEMA)?;
    Ok(schema_rows(&expected)?)
}

fn migrate_v1(db: &Connection, current: &[SchemaRow]) -> Result<()> {
    // When adding v3, freeze the v2 DDL here instead of using the current schema.
    const V1_KNOWLEDGE: &str = "CREATE TABLE knowledge_text (
    row_id INTEGER PRIMARY KEY AUTOINCREMENT,
    kind TEXT NOT NULL CHECK (kind IN ('claim', 'topic_title', 'entity_name',
        'entity_description', 'profile_name')),
    record_row_id INTEGER NOT NULL,
    UNIQUE (kind, record_row_id)
) STRICT";
    let mut old = Vec::new();
    let mut definitions = Vec::new();
    for row @ (_, name, table, _) in current {
        match table.as_str() {
            "entity_alias" | "entity_alias_vector" | "entity_alias_vector_failure" => {
                definitions.push(row);
            }
            "knowledge_text" if name == table => {
                definitions.push(row);
                let mut prior = row.clone();
                prior.3 = V1_KNOWLEDGE.to_owned();
                old.push(prior);
            }
            _ => old.push(row.clone()),
        }
    }
    require_schema_rows(db, &old)?;

    // Reuse the new database's DDL verbatim. Renaming the new table would
    // leave a quoted identifier in sqlite_schema and fail the next open.
    db.execute_batch("ALTER TABLE knowledge_text RENAME TO knowledge_text_v1")?;
    definitions.sort_by_key(|(kind, ..)| kind != "table");
    for (_, _, _, sql) in definitions {
        db.execute_batch(sql)?;
    }
    // FTS rowids refer to these keys. Keep the high-water mark even when
    // the last indexed record has already been forgotten.
    db.execute_batch(
        "INSERT INTO knowledge_text(row_id, kind, record_row_id)
         SELECT row_id, kind, record_row_id FROM knowledge_text_v1;
         UPDATE sqlite_sequence SET seq = max(seq, coalesce(
             (SELECT seq FROM sqlite_sequence WHERE name = 'knowledge_text_v1'), 0))
         WHERE name = 'knowledge_text';
         DROP TABLE knowledge_text_v1;",
    )?;
    db.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    Ok(())
}

/// Checks the schema version, stored definitions, lexical rules and FTS5 secure-delete.
pub(super) fn require_schema(db: &Connection) -> Result<()> {
    let version: i64 = db
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|error| not_a_database(error.into()))?;
    require_version(version, SCHEMA_VERSION)?;

    require_schema_rows(db, &current_schema()?)
}

fn require_schema_rows(db: &Connection, expected: &[SchemaRow]) -> Result<()> {
    let rows = schema_rows(db).map_err(|error| not_a_database(error.into()))?;
    if rows != expected {
        return Err(Error::SchemaMismatch);
    }
    let rules: i64 = db
        .query_row(
            "SELECT rules_version FROM core_state WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .optional()?
        .ok_or(Error::Corrupt("core_state row is missing"))?;
    require_version(rules, RULES_VERSION)?;
    // FTS5 reads a setting key as UTF-8 C text, up to its first NUL, and
    // matches it without regard to case; the last matching row wins.
    // `printf('%s', k)` reads the key the same way. Every row it would
    // read as `secure-delete` must turn the setting on. The sweeper turns it
    // off only inside its own transaction.
    for table in ["memory_fts_config", "knowledge_fts_config"] {
        let (found, on): (i64, i64) = db
            .query_row(
                &format!(
                    "SELECT count(*), coalesce(sum(typeof(v) = 'integer' AND v = 1), 0)
                     FROM {table}
                     WHERE printf('%s', k) = 'secure-delete' COLLATE NOCASE"
                ),
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|error| not_a_database(error.into()))?;
        if found == 0 || on != found {
            return Err(Error::Corrupt("FTS5 secure-delete is off"));
        }
    }
    Ok(())
}

type SchemaRow = (String, String, String, String);

/// Reads the definitions word for word, leaving out SQLite's internal
/// objects. FTS5 shadow tables are compared too, as this SQLite writes them:
/// a bundled SQLite that words them differently fails earlier files here, so
/// that update ships with a migration.
pub(super) fn schema_rows(db: &Connection) -> rusqlite::Result<Vec<SchemaRow>> {
    let mut statement = db.prepare(
        r"SELECT type, name, tbl_name, sql FROM sqlite_schema
          WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite\_%' ESCAPE '\'
          ORDER BY type, name",
    )?;
    statement
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect()
}

/// A version above this build's was written by a newer core; one below it
/// predates this build's format.
fn require_version(stored: i64, supported: i64) -> Result<()> {
    match stored.cmp(&supported) {
        std::cmp::Ordering::Greater => Err(Error::NewerDatabase),
        std::cmp::Ordering::Less => Err(Error::SchemaMismatch),
        std::cmp::Ordering::Equal => Ok(()),
    }
}

/// The statements that make a new database: the schema, the `core_state`
/// row with the lexical rules version, and the header marks. Only the Rust
/// constants hold the versions.
pub(super) fn new_database_sql() -> String {
    format!(
        "{SCHEMA}
         INSERT INTO core_state (id, last_write_at, rules_version, restore_id)
         VALUES (1, 0, {RULES_VERSION}, randomblob(16));
         PRAGMA application_id = {APPLICATION_ID};
         PRAGMA user_version = {SCHEMA_VERSION};"
    )
}

/// Writes the schema, initial state and header pragmas in one transaction
/// before enabling WAL. An interrupted creation can start over on the next open.
fn create_schema(db: &Connection) -> Result<()> {
    db.execute_batch(&format!(
        "BEGIN IMMEDIATE;\n{}\nCOMMIT;",
        new_database_sql()
    ))?;
    Ok(())
}

impl Core {
    /// Opens the database at `db_path`, creating it when the file is missing
    /// or empty. Upgrades a version 1 database in place.
    ///
    /// # Errors
    /// - [`Error::InUse`] if another process has the database open.
    /// - [`Error::SymbolicLink`] if the path is a symbolic link.
    /// - [`Error::StaleWal`] if a `-wal` or `-shm` file sits beside a missing
    ///   or empty database.
    /// - [`Error::NotCoreDatabase`] if the file is not a core database.
    /// - [`Error::NewerDatabase`] if the schema or lexical rules version is newer.
    /// - [`Error::SchemaMismatch`] if a version is unsupported or the DDL differs.
    /// - [`Error::Corrupt`] if the core state row is missing or FTS5 secure-delete is off.
    /// - [`Error::SqliteUnsupported`] if SQLite lacks FTS5 `secure-delete`.
    pub fn open(db_path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_clock(db_path.as_ref(), system_now_ms)
    }

    pub(crate) fn open_with_clock(path: &Path, record_clock: fn() -> i64) -> Result<Self> {
        refuse_symbolic_link(path)?;
        let lock = LockFile::acquire(path)?;
        require_sqlite_features()?;
        let stale_wal = || -> io::Result<bool> {
            Ok(beside(path, "-wal").try_exists()? || beside(path, "-shm").try_exists()?)
        };
        let mut new = is_new(path)?;
        if new {
            if stale_wal()? {
                return Err(Error::StaleWal);
            }
            private_options()
                .write(true)
                .create(true)
                .truncate(false)
                .open(path)?;
        }
        if !new {
            // The writer's settings parse the schema; read the header first.
            let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
                .map_err(|error| not_a_database(error.into()))?;
            // Leave a newer core's WAL untouched when this connection closes.
            db.set_db_config(
                rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
                true,
            )?;
            refuse_newer_schema(&db)?;
        }
        let mut writer = Conn::writer(path).map_err(not_a_database)?;
        if !new {
            // A creation that stopped inside its commit leaves a journal.
            // SQLite rolls it back on the first read, and the file is empty
            // again: start over, as with a file that never got that far.
            let pages: i64 = writer
                .db
                .pragma_query_value(None, "page_count", |row| row.get(0))
                .map_err(|error| not_a_database(error.into()))?;
            if pages == 0 {
                if stale_wal()? {
                    return Err(Error::StaleWal);
                }
                new = true;
            }
        }
        if new {
            create_schema(&writer.db)?;
        } else {
            require_application_id(&writer.db)?;
            ensure_schema(&mut writer.db)?;
        }
        let mode: String =
            writer
                .db
                .pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(Error::SqliteUnsupported("WAL"));
        }
        // An abnormal exit may have left deleted content in the WAL. If the
        // WAL cannot be cut now, the first operations try again.
        let truncated = truncate_wal(&writer.db)?;
        let readers = (0..READERS)
            .map(|_| Conn::reader(path))
            .collect::<Result<Vec<_>>>()?;
        let db = Arc::new(Database {
            path: path.to_path_buf(),
            record_clock,
            vector_save: Mutex::new(()),
            query_vector_cache: Mutex::default(),
            writer: Connections::new(vec![writer]),
            waiting_writers: AtomicUsize::new(0),
            readers: Connections::new(readers),
            delete_seq: AtomicU64::new(0),
            truncate_pending: AtomicBool::new(!truncated),
            _lock: lock,
        });
        let sweeper = Sweeper::start(Arc::clone(&db))?;
        Ok(Self {
            db,
            sweeper,
            #[cfg(test)]
            before_vector_write: Mutex::new(None),
        })
    }
}
