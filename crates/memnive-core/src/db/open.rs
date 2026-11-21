//! Opening a database: the lock file, a new database, and the marks.

use super::{Conn, Core, Database, READERS, sweeper::Sweeper, truncate_wal};
use crate::error::{Error, Result};
use crate::schema::{APPLICATION_ID, SCHEMA, SCHEMA_VERSION};
use rusqlite::Connection;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
use std::sync::{Arc, Condvar, Mutex};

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
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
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
        Error::Sqlite(rusqlite::Error::SqliteFailure(failure, _))
            if failure.code == rusqlite::ErrorCode::NotADatabase =>
        {
            Error::NotCoreDatabase
        }
        error => error,
    }
}

/// Refuses a file that is not a core database of this schema version.
pub(super) fn require_marks(db: &Connection) -> Result<()> {
    let pragma = |name: &str| -> Result<i64> {
        db.pragma_query_value(None, name, |row| row.get(0))
            .map_err(|error| not_a_database(error.into()))
    };
    if pragma("application_id")? != APPLICATION_ID {
        return Err(Error::NotCoreDatabase);
    }
    match pragma("user_version")? {
        SCHEMA_VERSION => Ok(()),
        found => Err(Error::UnsupportedVersion { found }),
    }
}

/// Writes the schema and both marks in one transaction, before WAL is on.
/// If this stops midway the file stays empty and the next open starts over.
fn create_schema(db: &Connection) -> Result<()> {
    db.execute_batch(&format!(
        "BEGIN IMMEDIATE;\n{SCHEMA}\nPRAGMA application_id = {APPLICATION_ID};\n\
         PRAGMA user_version = {SCHEMA_VERSION};\nCOMMIT;"
    ))?;
    Ok(())
}

impl Core {
    /// Opens the database at `db_path`, creating it when the file is missing
    /// or empty.
    ///
    /// # Errors
    /// - [`Error::InUse`] if another process has the database open.
    /// - [`Error::SymbolicLink`] if the path is a symbolic link.
    /// - [`Error::StaleWal`] if a `-wal` or `-shm` file sits beside a missing
    ///   or empty database.
    /// - [`Error::NotCoreDatabase`] or [`Error::UnsupportedVersion`] if the
    ///   file is not a core database of this version.
    /// - [`Error::SqliteUnsupported`] if SQLite lacks FTS5 `secure-delete`.
    pub fn open(db_path: impl AsRef<Path>) -> Result<Self> {
        let path = db_path.as_ref();
        refuse_symbolic_link(path)?;
        let lock = LockFile::acquire(path)?;
        require_sqlite_features()?;
        let stale_wal = || beside(path, "-wal").exists() || beside(path, "-shm").exists();
        let mut new = is_new(path)?;
        if new {
            if stale_wal() {
                return Err(Error::StaleWal);
            }
            private_options()
                .write(true)
                .create(true)
                .truncate(false)
                .open(path)?;
        }
        let writer = Conn::writer(path).map_err(not_a_database)?;
        if !new {
            // A creation that stopped inside its commit leaves a journal.
            // SQLite rolls it back on the first read, and the file is empty
            // again: start over, as with a file that never got that far.
            let pages: i64 = writer
                .db
                .pragma_query_value(None, "page_count", |row| row.get(0))
                .map_err(|error| not_a_database(error.into()))?;
            if pages == 0 {
                if stale_wal() {
                    return Err(Error::StaleWal);
                }
                new = true;
            }
        }
        if new {
            create_schema(&writer.db)?;
        } else {
            require_marks(&writer.db)?;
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
            vector_save: Mutex::new(()),
            writer: Mutex::new(writer),
            waiting_writers: AtomicUsize::new(0),
            readers: Mutex::new(readers),
            reader_returned: Condvar::new(),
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
