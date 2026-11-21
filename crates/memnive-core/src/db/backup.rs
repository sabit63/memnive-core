//! Backup of an open database and restore into a closed one.

use super::open::{
    LockFile, beside, is_new, private_options, refuse_symbolic_link, require_marks,
    require_sqlite_features,
};
use super::{Core, CoreState, core_state};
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

impl Core {
    /// Copies the whole database to a new file at `destination` with
    /// SQLite's backup mechanism. The database stays open and usable.
    ///
    /// The copy holds Memories, knowledge and Vectors. It is created for the
    /// owner only and opens only with the same schema version.
    ///
    /// # Errors
    /// - [`Error::DestinationExists`] if `destination` already exists.
    /// - [`Error::Cancelled`] if the cancel flag was raised; no file is left.
    pub fn backup(&self, destination: impl AsRef<Path>, cancel: &Cancel) -> Result<()> {
        let destination = destination.as_ref();
        cancel.check()?;
        drop(create_private(destination)?);
        let copied = (|| {
            let mut copy = Connection::open_with_flags(
                destination,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            copy.pragma_update(None, "synchronous", "FULL")?;
            let source = self.lease();
            let backup = Backup::new(&source.db, &mut copy)?;
            loop {
                match backup.step(BACKUP_STEP_PAGES)? {
                    StepResult::Done => break,
                    StepResult::More => {}
                    _ => std::thread::sleep(BACKUP_RETRY_PAUSE),
                }
                cancel.check()?;
            }
            Ok(())
        })();
        if copied.is_err() {
            for suffix in ["", "-journal", "-wal", "-shm"] {
                let _ = remove_if_present(&beside(destination, suffix));
            }
        }
        self.retry_truncate();
        copied
    }

    /// Replaces the closed database at `db_path` with the backup at
    /// `backup_path`. Open it with [`Core::open`] afterwards.
    ///
    /// The backup is prepared in a temporary file beside the database and
    /// swapped in last, so a failure before the swap leaves the old database.
    /// The restore count becomes one more than the larger of the two, which
    /// expires every `find` cursor issued before. The time of the last write
    /// becomes the larger of the two, so later writes stay later than every
    /// record time fixed before. Everything forgotten after the backup comes
    /// back.
    ///
    /// # Errors
    /// - [`Error::InUse`] if a process has the database open.
    /// - [`Error::SymbolicLink`] if `db_path` is a symbolic link.
    /// - [`Error::NotCoreDatabase`] or [`Error::UnsupportedVersion`] if the
    ///   backup, or the file it would replace, is not a core database of
    ///   this version.
    pub fn restore(db_path: impl AsRef<Path>, backup_path: impl AsRef<Path>) -> Result<()> {
        let path = db_path.as_ref();
        refuse_symbolic_link(path)?;
        let _lock = LockFile::acquire(path)?;
        require_sqlite_features()?;
        let temporary = beside(path, &format!(".restore-{}", uuid::Uuid::new_v4()));
        let restored = restore_through(path, backup_path.as_ref(), &temporary);
        if restored.is_err() {
            for suffix in ["", "-journal", "-wal", "-shm"] {
                let _ = remove_if_present(&beside(&temporary, suffix));
            }
        }
        restored
    }
}

fn restore_through(path: &Path, backup: &Path, temporary: &Path) -> Result<()> {
    let mut source = File::open(backup)?;
    let mut copy = create_private(temporary)?;
    io::copy(&mut source, &mut copy)?;
    copy.sync_all()?;
    drop(copy);

    let old = if is_new(path)? {
        CoreState {
            last_write_at: 0,
            restore_count: 0,
        }
    } else {
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        require_marks(&db)?;
        let state = core_state(&db)?;
        // Nothing the old database deleted may stay behind in its WAL.
        db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        state
    };

    {
        let db = Connection::open_with_flags(temporary, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        require_marks(&db)?;
        // A single file with no WAL beside it can be swapped in by a rename.
        let mode: String =
            db.pragma_update_and_check(None, "journal_mode", "DELETE", |row| row.get(0))?;
        if !mode.eq_ignore_ascii_case("delete") {
            return Err(Error::SqliteUnsupported("leaving WAL"));
        }
        db.pragma_update(None, "synchronous", "FULL")?;
        let new = core_state(&db)?;
        db.execute(
            "UPDATE core_state SET last_write_at = ?, restore_count = ? WHERE id = 1",
            [
                old.last_write_at.max(new.last_write_at),
                old.restore_count.max(new.restore_count).saturating_add(1),
            ],
        )?;
    }

    // An old WAL must never be applied to the restored database.
    remove_if_present(&beside(path, "-wal"))?;
    remove_if_present(&beside(path, "-shm"))?;
    fs::rename(temporary, path)?;
    sync_directory(path)?;
    Ok(())
}
