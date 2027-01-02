//! Backup of an open database and restore into a closed one.

#[cfg(windows)]
mod windows;

use super::open::{
    LockFile, beside, ensure_schema, is_new, not_a_database, refuse_newer_schema,
    refuse_symbolic_link, require_application_id, require_sqlite_features, temporary_beside,
};
use super::{Core, core_state, truncate_wal};
use crate::cancel::Cancel;
use crate::error::{Error, Result};
use crate::schema::SCHEMA_VERSION;
use crate::text::index::RULES_VERSION;
#[cfg(not(windows))]
use create_temporary as create_private;
use rusqlite::backup::{Backup, StepResult};
use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use std::fs::{self, File};
use std::io;
use std::path::Path;
use std::time::Duration;
#[cfg(windows)]
use windows::create_private;

/// Pages copied between two looks at the cancel flag.
pub(super) const BACKUP_STEP_PAGES: i32 = 256;

/// The pause before retrying when the source is busy.
const BACKUP_RETRY_PAUSE: Duration = Duration::from_millis(10);

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Removes a temporary database and whatever SQLite left beside it.
fn discard(temporary: &Path) {
    for suffix in ["", "-journal", "-wal", "-shm"] {
        let _ = remove_if_present(&beside(temporary, suffix));
    }
}

/// Reserves a temporary file before the caller assumes cleanup responsibility.
fn create_temporary(path: &Path) -> io::Result<File> {
    super::open::private_options()
        .write(true)
        .create_new(true)
        .open(path)
}

/// Flushes a directory so a new name inside it survives a crash. The file
/// is already in place when this runs, so a directory that cannot be flushed
/// does not turn the operation into a failure.
fn sync_directory(path: &Path) {
    #[cfg(unix)]
    {
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty());
        let _ =
            File::open(parent.unwrap_or(Path::new("."))).and_then(|directory| directory.sync_all());
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Turns a database into a single file with no WAL beside it, so it can be
/// moved by a rename and opened beside any leftover files.
fn leave_wal(db: &Connection) -> Result<()> {
    let mode: String =
        db.pragma_update_and_check(None, "journal_mode", "DELETE", |row| row.get(0))?;
    if mode.eq_ignore_ascii_case("delete") {
        Ok(())
    } else {
        Err(Error::SqliteUnsupported("leaving WAL"))
    }
}

/// Gives a finished temporary file its final name without ever replacing or
/// exposing an unfinished file: the name appears only as a hard link to the
/// complete copy.
fn publish(temporary: &Path, destination: &Path) -> Result<()> {
    fs::hard_link(temporary, destination).map_err(|error| {
        if error.kind() == io::ErrorKind::AlreadyExists {
            Error::DestinationExists
        } else {
            Error::Io(error)
        }
    })?;
    let _ = fs::remove_file(temporary);
    sync_directory(destination);
    Ok(())
}

/// Whether SQLite left a journal, WAL or shared-memory file beside `path`.
/// A database placed there would have them applied to it.
fn has_leftovers(path: &Path) -> io::Result<bool> {
    for suffix in ["-journal", "-wal", "-shm"] {
        if beside(path, suffix).try_exists()? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn require_standalone(backup: &Path, resolved: &Path) -> Result<()> {
    if has_leftovers(backup)? || (backup != resolved && has_leftovers(resolved)?) {
        return Err(Error::StaleWal);
    }
    Ok(())
}

fn same_file(path: &Path, resolved_backup: &Path) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let target = fs::metadata(path)?;
        let source = fs::metadata(resolved_backup)?;
        Ok((target.dev(), target.ino()) == (source.dev(), source.ino()))
    }
    #[cfg(not(unix))]
    {
        Ok(fs::canonicalize(path)? == resolved_backup)
    }
}

impl Core {
    /// Copies the whole database to a new file at `destination` with
    /// SQLite's backup mechanism. The database stays open and usable.
    ///
    /// Pins a WAL read snapshot so the copy can finish while saves continue.
    /// If a foreground deletion commits during the copy, the backup retries.
    /// The copy holds Memories, knowledge and Vectors. It is one file, created
    /// for the owner only and complete from the moment it appears.
    ///
    /// # Errors
    /// - [`Error::DestinationExists`] if `destination` already exists.
    /// - [`Error::StaleWal`] if a `-journal`, `-wal` or `-shm` file sits beside it.
    /// - [`Error::Cancelled`] if the cancel flag was raised; no file is left.
    pub fn backup(&self, destination: impl AsRef<Path>, cancel: &Cancel) -> Result<()> {
        let destination = std::path::absolute(destination.as_ref())?;
        cancel.check()?;
        if destination.try_exists()? {
            return Err(Error::DestinationExists);
        }
        if has_leftovers(&destination)? {
            return Err(Error::StaleWal);
        }
        let temporary = temporary_beside(&destination, "backup");
        let copied = {
            let file = create_private(&temporary)?;
            self.copy_to(&temporary, &file, cancel)
        }
        .and_then(|()| publish(&temporary, &destination));
        if copied.is_err() {
            discard(&temporary);
        }
        copied
    }

    fn copy_to(&self, temporary: &Path, file: &File, cancel: &Cancel) -> Result<()> {
        let mut retrying = false;
        #[cfg(test)]
        let mut attempt = 0usize;
        let copy = self.read(cancel, |reader| {
            if retrying {
                // The previous SQLite connection has closed. Keep ownership of
                // the same file while discarding every page of the old snapshot.
                for suffix in ["-journal", "-wal", "-shm"] {
                    remove_if_present(&beside(temporary, suffix))?;
                }
                file.set_len(0)?;
            }
            retrying = true;
            #[cfg(test)]
            {
                attempt += 1;
            }
            // Pin SQLite's WAL read snapshot inside the deferred read transaction
            // before `Backup::new`, so concurrent saves do not restart from page 1.
            let _ = core_state(reader)?;
            let mut copy = Connection::open_with_flags(
                temporary,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            copy.pragma_update(None, "synchronous", "FULL")?;
            let backup = Backup::new(reader, &mut copy)?;
            loop {
                reader.check()?;
                match backup.step(BACKUP_STEP_PAGES)? {
                    StepResult::Done => {
                        #[cfg(test)]
                        super::tests::after_backup_step(attempt, backup.progress());
                        break;
                    }
                    StepResult::More => {
                        #[cfg(test)]
                        super::tests::after_backup_step(attempt, backup.progress());
                    }
                    _ => std::thread::sleep(BACKUP_RETRY_PAUSE),
                }
            }
            drop(backup);
            Ok(copy)
        })?;
        leave_wal(&copy)?;
        drop(copy);
        // The last look at the flag: after it the copy is published.
        cancel.check()
    }

    /// Replaces the closed database at `db_path` with the backup at
    /// `backup_path`. Open it with [`Core::open`] afterwards.
    ///
    /// The backup is checked in a temporary file beside the database.
    /// Version 1 backups are upgraded there. A failure before the final
    /// swap leaves the old database in place. A new random restore ID expires every `find` cursor
    /// issued before, even when the old database has been moved aside.
    /// The restored database keeps the backup's last write time unless the
    /// old database has a later one.
    /// Everything forgotten after the backup comes back.
    ///
    /// # Errors
    /// - [`Error::InUse`] if a process has the database open or the backup changes during copying.
    /// - [`Error::StaleWal`] if a journal, WAL or shared-memory file accompanies the backup.
    /// - [`Error::DestinationExists`] if the backup and destination resolve to the same file.
    /// - [`Error::SymbolicLink`] if `db_path` is a symbolic link.
    /// - [`Error::NotCoreDatabase`] if the backup or the file it would
    ///   replace is not a core database.
    /// - [`Error::Corrupt`] if the backup fails SQLite's integrity check,
    ///   is missing its core state row or has FTS5 secure-delete turned off.
    /// - [`Error::NewerDatabase`] if the backup or the database it would replace
    ///   was created by a newer core.
    /// - [`Error::SchemaMismatch`] if a version is unsupported or the DDL differs.
    /// - If the old database is damaged and cannot be read, restore fails.
    ///   Move it and any `-wal`, `-shm`, or `-journal` files aside before
    ///   restoring.
    pub fn restore(db_path: impl AsRef<Path>, backup_path: impl AsRef<Path>) -> Result<()> {
        let path = db_path.as_ref();
        refuse_symbolic_link(path)?;
        let _lock = LockFile::acquire(path)?;
        require_sqlite_features()?;
        let temporary = temporary_beside(path, "restore");
        let backup = backup_path.as_ref();
        let resolved = fs::canonicalize(backup)?;
        if path.try_exists()? && same_file(path, &resolved)? {
            return Err(Error::DestinationExists);
        }
        require_standalone(backup, &resolved)?;
        let source = File::open(&resolved)?;
        let copy = create_temporary(&temporary)?;
        let restored = restore_through(path, backup, &resolved, source, &temporary, copy);
        if restored.is_err() {
            discard(&temporary);
        }
        restored
    }
}

/// Refuses a database that SQLite finds damaged.
fn require_integrity(db: &Connection) -> Result<()> {
    const DAMAGED: Error = Error::Corrupt("the backup fails the integrity check");
    match db.query_row("PRAGMA integrity_check(1)", [], |row| {
        row.get::<_, String>(0)
    }) {
        Ok(result) if result == "ok" => Ok(()),
        Ok(_) => Err(DAMAGED),
        Err(rusqlite::Error::SqliteFailure(failure, _))
            if matches!(
                failure.code,
                rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
            ) =>
        {
            Err(DAMAGED)
        }
        Err(error) => Err(error.into()),
    }
}

fn old_database_error(error: Error) -> Error {
    match error {
        Error::Sqlite(error)
            if matches!(
                error.code(),
                Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
            ) =>
        {
            Error::InUse
        }
        error => error,
    }
}

/// Refuses to replace a database a newer core wrote: a newer schema, or the
/// supported schema with newer lexical rules.
fn refuse_newer_destination(db: &Connection) -> Result<()> {
    refuse_newer_schema(db)?;
    let version: i64 = db
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|error| not_a_database(error.into()))?;
    if (1..=SCHEMA_VERSION).contains(&version) {
        let rules: Option<i64> = db
            .query_row(
                "SELECT rules_version FROM core_state WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        if rules.is_some_and(|rules| rules > RULES_VERSION) {
            return Err(Error::NewerDatabase);
        }
    }
    Ok(())
}

// The source is unlocked. A WAL-only commit can leave both size and mtime unchanged.
fn verify_backup_copy(
    backup: &Path,
    resolved: &Path,
    before: &fs::Metadata,
    copied: u64,
) -> Result<()> {
    let after = fs::metadata(resolved)?;
    require_standalone(backup, resolved)?;
    if copied != before.len()
        || copied != after.len()
        || before.modified().ok() != after.modified().ok()
    {
        return Err(Error::InUse);
    }
    Ok(())
}

fn restore_through(
    path: &Path,
    backup: &Path,
    resolved: &Path,
    mut source: File,
    temporary: &Path,
    mut copy: File,
) -> Result<()> {
    let before = source.metadata()?;
    let copied = io::copy(&mut source, &mut copy)?;
    verify_backup_copy(backup, resolved, &before, copied)?;
    copy.sync_all()?;
    drop(copy);

    let mut copy = Connection::open_with_flags(temporary, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    require_application_id(&copy)?;
    refuse_newer_schema(&copy)?;
    require_integrity(&copy)?;
    ensure_schema(&mut copy)?;
    leave_wal(&copy)?;
    let backup_last_write_at = core_state(&copy)?.last_write_at;

    let old_db = if is_new(path)? {
        None
    } else {
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        // Closing the old connection after a failed rewrite must not checkpoint it.
        db.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
        require_application_id(&db).map_err(old_database_error)?;
        refuse_newer_destination(&db).map_err(old_database_error)?;
        Some(db)
    };
    let last_write_at = match &old_db {
        Some(db) => core_state(db)
            .map_err(old_database_error)?
            .last_write_at
            .max(backup_last_write_at),
        None => backup_last_write_at,
    };

    copy.pragma_update(None, "synchronous", "FULL")?;
    #[cfg(test)]
    if let Some(sql) = super::tests::BEFORE_RESTORE_UPDATE.take() {
        copy.execute_batch(sql)?;
    }
    copy.execute(
        "UPDATE core_state SET last_write_at = ?, restore_id = randomblob(16) WHERE id = 1",
        [last_write_at],
    )?;
    drop(copy);

    if let Some(db) = old_db {
        // Everything the old database committed must be in its main file
        // before its WAL goes away; a connection the lock file does not know
        // about can keep that from happening.
        if !truncate_wal(&db)? {
            return Err(Error::InUse);
        }
    }

    // The old WAL is fully checkpointed, so nothing is lost with it. Neither
    // it nor an old journal may ever be applied to the restored database.
    for suffix in ["-journal", "-wal", "-shm"] {
        remove_if_present(&beside(path, suffix))?;
    }
    fs::rename(temporary, path)?;
    sync_directory(path);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backup_copy_rechecks_sidecars_size_and_modification_time() {
        let db = crate::testing::TestDb::new();
        let backup = db.directory().join("copy.db");
        fs::write(&backup, b"data").unwrap();
        let before = fs::metadata(&backup).unwrap();
        let verify = || verify_backup_copy(&backup, &backup, &before, before.len());
        verify().unwrap();
        let wal = beside(&backup, "-wal");
        fs::write(&wal, b"pending").unwrap();
        assert!(matches!(verify(), Err(Error::StaleWal)));
        fs::remove_file(wal).unwrap();
        if before.modified().is_ok() {
            File::options()
                .write(true)
                .open(&backup)
                .unwrap()
                .set_modified(std::time::SystemTime::UNIX_EPOCH)
                .unwrap();
            assert!(matches!(verify(), Err(Error::InUse)));
        }
        fs::write(&backup, b"longer").unwrap();
        assert!(matches!(verify(), Err(Error::InUse)));
    }

    #[test]
    fn restore_requires_a_separate_standalone_backup() {
        let db = crate::testing::TestDb::new();
        let backup = db.directory().join("copy.db");
        let target = db.directory().join("target.db");
        db.backup(&backup, &Cancel::new()).unwrap();
        let original = fs::read(&backup).unwrap();
        for suffix in ["-wal", "-shm", "-journal"] {
            let sidecar = beside(&backup, suffix);
            fs::write(&sidecar, b"pending").unwrap();
            assert!(matches!(
                Core::restore(&target, &backup),
                Err(Error::StaleWal)
            ));
            assert!(!target.exists());
            fs::remove_file(sidecar).unwrap();
        }
        let alias = db.directory().join(".").join("copy.db");
        assert!(matches!(
            Core::restore(&backup, alias),
            Err(Error::DestinationExists)
        ));
        #[cfg(unix)]
        {
            fs::hard_link(&backup, &target).unwrap();
            assert!(matches!(
                Core::restore(&target, &backup),
                Err(Error::DestinationExists)
            ));
        }
        assert_eq!(fs::read(backup).unwrap(), original);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn temporary_and_published_files_are_owner_only() {
        #[cfg(unix)]
        fn assert_owner_only(file: &File) {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
        #[cfg(windows)]
        use windows::assert_owner_only;

        let db = crate::testing::TestDb::new();
        // Include paths beyond the legacy Win32 MAX_PATH limit.
        let directory = db.directory().join("a".repeat(120)).join("b".repeat(120));
        fs::create_dir_all(&directory).unwrap();
        let temporary = directory.join("temporary.db");
        assert_owner_only(&create_private(&temporary).unwrap());
        let destination = db.directory().join("copy.db");
        db.backup(&destination, &Cancel::new()).unwrap();
        assert_owner_only(&File::open(destination).unwrap());
    }

    #[test]
    fn an_existing_temporary_file_is_an_io_error_and_keeps_its_contents() {
        let db = crate::testing::TestDb::new();
        let path = db.directory().join("temporary.db");
        fs::write(&path, b"existing").unwrap();
        assert!(
            matches!(create_private(&path), Err(error) if error.kind() == io::ErrorKind::AlreadyExists)
        );
        assert_eq!(fs::read(path).unwrap(), b"existing");
    }
}
