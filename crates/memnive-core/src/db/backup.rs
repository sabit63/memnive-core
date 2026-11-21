//! Backup of an open database and restore into a closed one.

use super::open::{
    LockFile, beside, is_new, private_options, refuse_symbolic_link, require_marks,
    require_sqlite_features,
};
use super::{Core, CoreState, core_state, truncate_wal};
use crate::cancel::Cancel;
use crate::error::{Error, Result};
use rusqlite::backup::{Backup, StepResult};
use rusqlite::{Connection, OpenFlags};
use std::fs::{self, File};
use std::io;
use std::path::Path;
use std::time::Duration;

/// Pages copied between two looks at the cancel flag.
const BACKUP_STEP_PAGES: i32 = 256;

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

/// Creates a new owner-only file, refusing a path that already exists.
fn create_private(path: &Path) -> Result<File> {
    private_options()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| {
            if error.kind() == io::ErrorKind::AlreadyExists {
                Error::DestinationExists
            } else {
                error.into()
            }
        })
}

/// Flushes a directory so a rename inside it survives a crash.
fn sync_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty());
        File::open(parent.unwrap_or(Path::new(".")))?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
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

/// Gives a finished temporary file its final name without ever replacing a
/// file that is already there.
fn publish(temporary: &Path, destination: &Path) -> Result<()> {
    match fs::hard_link(temporary, destination) {
        Ok(()) => fs::remove_file(temporary)?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            return Err(Error::DestinationExists);
        }
        // A file system without hard links: reserve the name, then move.
        Err(_) => {
            drop(create_private(destination)?);
            fs::rename(temporary, destination)?;
        }
    }
    sync_directory(destination)?;
    Ok(())
}

impl Core {
    /// Copies the whole database to a new file at `destination` with
    /// SQLite's backup mechanism. The database stays open and usable.
    ///
    /// The copy holds Memories, knowledge and Vectors. It is one file,
    /// created for the owner only, complete from the moment it appears, and
    /// opens only with the same schema version.
    ///
    /// # Errors
    /// - [`Error::DestinationExists`] if `destination` already exists.
    /// - [`Error::StaleWal`] if a `-wal` or `-shm` file sits beside it.
    /// - [`Error::Cancelled`] if the cancel flag was raised; no file is left.
    pub fn backup(&self, destination: impl AsRef<Path>, cancel: &Cancel) -> Result<()> {
        let destination = std::path::absolute(destination.as_ref())?;
        cancel.check()?;
        if destination.try_exists()? {
            return Err(Error::DestinationExists);
        }
        if beside(&destination, "-wal").try_exists()?
            || beside(&destination, "-shm").try_exists()?
        {
            return Err(Error::StaleWal);
        }
        let temporary = beside(&destination, &format!(".backup-{}", uuid::Uuid::new_v4()));
        let copied = self
            .copy_to(&temporary, cancel)
            .and_then(|()| publish(&temporary, &destination));
        if copied.is_err() {
            discard(&temporary);
        }
        self.retry_truncate();
        copied
    }

    fn copy_to(&self, temporary: &Path, cancel: &Cancel) -> Result<()> {
        drop(create_private(temporary)?);
        let mut copy = Connection::open_with_flags(
            temporary,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        copy.pragma_update(None, "synchronous", "FULL")?;
        {
            let source = self.lease();
            let backup = Backup::new(&source.db, &mut copy)?;
            loop {
                cancel.check()?;
                match backup.step(BACKUP_STEP_PAGES)? {
                    StepResult::Done => break,
                    StepResult::More => {}
                    _ => std::thread::sleep(BACKUP_RETRY_PAUSE),
                }
            }
        }
        leave_wal(&copy)?;
        drop(copy);
        // The last look at the flag: after it the copy is published.
        cancel.check()
    }

    /// Replaces the closed database at `db_path` with the backup at
    /// `backup_path`. Open it with [`Core::open`] afterwards.
    ///
    /// The backup is prepared and checked in a temporary file beside the
    /// database and swapped in last, so a failure before the swap leaves the
    /// old database. The restore count becomes one more than the larger of
    /// the two, which expires every `find` cursor issued before. The time of
    /// the last write becomes the larger of the two, so later writes stay
    /// later than every record time fixed before. Everything forgotten after
    /// the backup comes back.
    ///
    /// # Errors
    /// - [`Error::InUse`] if a process has the database open.
    /// - [`Error::SymbolicLink`] if `db_path` is a symbolic link.
    /// - [`Error::NotCoreDatabase`] or [`Error::UnsupportedVersion`] if the
    ///   backup, or the file it would replace, is not a core database of
    ///   this version.
    /// - [`Error::Corrupt`] if the backup fails SQLite's integrity check.
    pub fn restore(db_path: impl AsRef<Path>, backup_path: impl AsRef<Path>) -> Result<()> {
        let path = db_path.as_ref();
        refuse_symbolic_link(path)?;
        let _lock = LockFile::acquire(path)?;
        require_sqlite_features()?;
        let temporary = beside(path, &format!(".restore-{}", uuid::Uuid::new_v4()));
        let restored = restore_through(path, backup_path.as_ref(), &temporary);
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

fn restore_through(path: &Path, backup: &Path, temporary: &Path) -> Result<()> {
    let mut source = File::open(backup)?;
    let mut copy = create_private(temporary)?;
    io::copy(&mut source, &mut copy)?;
    copy.sync_all()?;
    drop(copy);

    let new = {
        let db = Connection::open_with_flags(temporary, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        require_marks(&db)?;
        require_integrity(&db)?;
        leave_wal(&db)?;
        core_state(&db)?
    };

    let old = if is_new(path)? {
        CoreState {
            last_write_at: 0,
            restore_count: 0,
        }
    } else {
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        require_marks(&db)?;
        let state = core_state(&db)?;
        // Everything the old database committed must be in its main file
        // before its WAL goes away; a connection the lock file does not know
        // about can keep that from happening.
        if !truncate_wal(&db) {
            return Err(Error::InUse);
        }
        state
    };

    {
        let db = Connection::open_with_flags(temporary, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        db.pragma_update(None, "synchronous", "FULL")?;
        db.execute(
            "UPDATE core_state SET last_write_at = ?, restore_count = ? WHERE id = 1",
            [
                old.last_write_at.max(new.last_write_at),
                old.restore_count.max(new.restore_count).saturating_add(1),
            ],
        )?;
    }

    // The old WAL is fully checkpointed, so nothing is lost with it, and it
    // must never be applied to the restored database.
    remove_if_present(&beside(path, "-wal"))?;
    remove_if_present(&beside(path, "-shm"))?;
    fs::rename(temporary, path)?;
    sync_directory(path)?;
    Ok(())
}
