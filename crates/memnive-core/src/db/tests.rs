use super::open::beside;
use super::*;
use crate::schema::{APPLICATION_ID, SCHEMA_VERSION};
use crate::testing::TestDb;
use std::fs;
use std::sync::atomic::AtomicUsize;
use std::sync::mpsc::{self, Sender};

thread_local! {
    static READER_WAITING: Cell<Option<Sender<()>>> = const { Cell::new(None) };
}

pub(super) fn notify_reader_waiting() {
    if let Some(notify) = READER_WAITING.take() {
        notify.send(()).unwrap();
    }
}

fn bytes_of(path: &Path) -> Vec<u8> {
    fs::read(path).unwrap_or_default()
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// Temporary files a restore left in the directory of the database.
fn restore_leftovers(db: &TestDb) -> usize {
    fs::read_dir(db.directory())
        .unwrap()
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name.starts_with(".restore-"))
        .count()
}

#[cfg(unix)]
fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn a_new_database_has_the_schema_the_marks_and_wal() {
    let db = TestDb::new();
    assert_eq!(db.query_i64("PRAGMA application_id"), APPLICATION_ID);
    assert_eq!(db.query_i64("PRAGMA user_version"), SCHEMA_VERSION);
    assert_eq!(db.count("core_state"), 1);
    let mode_name = db
        .read(&Cancel::new(), |reader| {
            Ok(reader.query_row("PRAGMA journal_mode", [], |row| row.get::<_, String>(0))?)
        })
        .unwrap();
    assert_eq!(mode_name, "wal");
    #[cfg(unix)]
    {
        assert_eq!(mode(&db.db_path()), 0o600);
        assert_eq!(mode(&beside(&db.db_path(), ".lock")), 0o600);
    }
}

#[test]
fn only_one_open_at_a_time() {
    let mut db = TestDb::new();
    assert!(matches!(Core::open(db.db_path()), Err(Error::InUse)));
    db.close();
    drop(Core::open(db.db_path()).unwrap());
    db.reopen();
    assert_eq!(db.count("scope"), 0);
}

#[test]
fn an_empty_file_becomes_a_new_database_but_not_beside_a_stale_wal() {
    let mut db = TestDb::new();
    db.close();
    let empty = db.directory().join("empty.db");
    fs::write(&empty, b"").unwrap();
    drop(Core::open(&empty).unwrap());
    assert!(fs::metadata(&empty).unwrap().len() > 0);

    for suffix in ["-wal", "-shm"] {
        let path = db.directory().join(format!("stale{suffix}.db"));
        fs::write(beside(&path, suffix), b"left behind").unwrap();
        assert!(matches!(Core::open(&path), Err(Error::StaleWal)));
        assert!(!path.exists() || fs::metadata(&path).unwrap().len() == 0);
    }
}

#[test]
fn files_that_are_not_this_core_database_are_refused() {
    let mut db = TestDb::new();
    db.close();
    let other = db.directory().join("other.db");
    rusqlite::Connection::open(&other)
        .unwrap()
        .execute_batch("CREATE TABLE t (x)")
        .unwrap();
    assert!(matches!(Core::open(&other), Err(Error::NotCoreDatabase)));

    let garbage = db.directory().join("garbage.db");
    fs::write(&garbage, vec![b'x'; 4096]).unwrap();
    assert!(matches!(Core::open(&garbage), Err(Error::NotCoreDatabase)));

    rusqlite::Connection::open(db.db_path())
        .unwrap()
        .pragma_update(None, "user_version", 2)
        .unwrap();
    assert!(matches!(
        Core::open(db.db_path()),
        Err(Error::UnsupportedVersion { found: 2 })
    ));
}

#[cfg(unix)]
#[test]
fn a_symbolic_link_is_refused() {
    let mut db = TestDb::new();
    db.close();
    let link = db.directory().join("link.db");
    std::os::unix::fs::symlink(db.db_path(), &link).unwrap();
    assert!(matches!(Core::open(&link), Err(Error::SymbolicLink)));
}

#[test]
fn write_times_never_go_back_and_survive_a_reopen() {
    let mut db = TestDb::new();
    let cancel = Cancel::new();
    let first = db.write(&cancel, |w| Ok(w.now())).unwrap();
    assert_eq!(db.query_i64("SELECT last_write_at FROM core_state"), first);

    // A write that stores no time leaves the clock alone.
    db.write(&cancel, |_| Ok(())).unwrap();
    assert_eq!(db.query_i64("SELECT last_write_at FROM core_state"), first);

    let future = first + 86_400_000;
    db.write(&cancel, |w| {
        w.execute("UPDATE core_state SET last_write_at = ?", [future])?;
        Ok(())
    })
    .unwrap();
    db.reopen();
    let (once, twice) = db.write(&cancel, |w| Ok((w.now(), w.now()))).unwrap();
    assert_eq!((once, twice), (future + 1, future + 1));
    assert_eq!(db.write(&cancel, |w| Ok(w.now())).unwrap(), future + 2);
    assert_eq!(known_at_of(&db, None), future + 2);
    assert_eq!(known_at_of(&db, Some(future + 99)), future + 2);
    assert_eq!(known_at_of(&db, Some(5)), 5);
    assert!(matches!(
        db.read(&Cancel::new(), |reader| known_at(reader, Some(-1))),
        Err(Error::Invalid(Invalid {
            field: "known_at",
            reason: InvalidReason::OutOfRange
        }))
    ));
}

fn known_at_of(db: &TestDb, requested: Option<i64>) -> i64 {
    db.read(&Cancel::new(), |reader| known_at(reader, requested))
        .unwrap()
}

#[test]
fn a_failed_or_cancelled_write_leaves_nothing() {
    let db = TestDb::new();
    let insert = |w: &Writer<'_>| -> Result<()> {
        w.execute(
            "INSERT INTO scope(scope_id, kind, name, created_at) VALUES (?, 'project', 'p', ?)",
            rusqlite::params![ScopeId::random(), w.now()],
        )?;
        Ok(())
    };

    let failed: Result<()> = db.write(&Cancel::new(), |w| {
        insert(w)?;
        Err(Error::Conflict)
    });
    assert!(matches!(failed, Err(Error::Conflict)));

    let raised = Cancel::new();
    let cancelled = db.write(&raised, |w| {
        insert(w)?;
        raised.cancel();
        Ok(())
    });
    assert!(matches!(cancelled, Err(Error::Cancelled)));

    assert!(matches!(db.write(&raised, insert), Err(Error::Cancelled)));
    assert!(matches!(
        db.read(&raised, |_| Ok(())),
        Err(Error::Cancelled)
    ));
    assert_eq!(db.count("scope"), 0);
    assert_eq!(db.query_i64("SELECT last_write_at FROM core_state"), 0);

    db.write(&Cancel::new(), insert).unwrap();
    assert_eq!(db.count("scope"), 1);
}

#[test]
fn a_read_cancelled_while_waiting_for_a_connection_returns_cancelled() {
    let db = &TestDb::new();
    let cancel = &Cancel::new();
    let result = std::thread::scope(|threads| {
        let waiting_read = db
            .read(&Cancel::new(), |_| {
                db.read(&Cancel::new(), |_| {
                    let (notify, waiting) = mpsc::channel();
                    let read = threads.spawn(move || {
                        READER_WAITING.set(Some(notify));
                        db.read(cancel, |reader| {
                            Ok(reader.query_row("SELECT 1", [], |row| row.get::<_, i64>(0))?)
                        })
                    });
                    waiting.recv().unwrap();
                    cancel.cancel();
                    Ok(read)
                })
            })
            .unwrap();
        waiting_read.join().unwrap()
    });
    assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
    assert_eq!(lock(&db.db.readers).len(), READERS);
}

#[test]
fn the_cancel_flag_interrupts_a_running_statement() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let endless = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) \
                   SELECT count(*) FROM n";
    let result = std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(50));
            cancel.cancel();
        });
        db.read(&cancel, |reader| {
            Ok(reader.query_row(endless, [], |row| row.get::<_, i64>(0))?)
        })
    });
    assert!(matches!(result, Err(Error::Cancelled)));
    // The connection is usable again.
    assert_eq!(db.count("scope"), 0);

    let cancel = Cancel::new();
    let result = std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(50));
            cancel.cancel();
        });
        db.write(&cancel, |w| {
            Ok(w.query_row(endless, [], |row| row.get::<_, i64>(0))?)
        })
    });
    assert!(matches!(result, Err(Error::Cancelled)));
    assert_eq!(db.count("scope"), 0);
}

fn forget_all(db: &TestDb) {
    db.write(&Cancel::new(), |w| {
        w.execute("DELETE FROM memory_fts", [])?;
        w.execute("DELETE FROM memory_input", [])?;
        w.mark_deleted();
        Ok(())
    })
    .unwrap();
}

#[test]
fn a_read_runs_again_when_a_deletion_commits_during_it() {
    let db = TestDb::new();
    let scope = db.scope("p");
    let _ = db.memory(scope, "remember the lighthouse");
    let runs = AtomicUsize::new(0);
    let pending_during_read = AtomicBool::new(false);

    let seen = db
        .read(&Cancel::new(), |reader| {
            let count: i64 =
                reader.query_row("SELECT count(*) FROM memory_input", [], |row| row.get(0))?;
            if runs.fetch_add(1, Ordering::SeqCst) == 0 {
                std::thread::scope(|threads| {
                    threads.spawn(|| forget_all(&db));
                });
                // This read still holds its snapshot, so the WAL cannot be cut.
                pending_during_read.store(db.truncate_is_pending(), Ordering::SeqCst);
            }
            Ok(count)
        })
        .unwrap();

    assert_eq!(seen, 0, "the result is the state after the deletion");
    assert_eq!(runs.load(Ordering::SeqCst), 2);
    assert!(pending_during_read.load(Ordering::SeqCst));
    assert!(!db.truncate_is_pending(), "retried when the read ended");
}

#[test]
fn a_write_that_deletes_nothing_does_not_repeat_reads() {
    let db = TestDb::new();
    let scope = db.scope("p");
    let runs = AtomicUsize::new(0);
    db.read(&Cancel::new(), |_| {
        if runs.fetch_add(1, Ordering::SeqCst) == 0 {
            std::thread::scope(|threads| {
                threads.spawn(|| {
                    let _ = db.memory(scope, "added while reading");
                });
            });
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

#[test]
fn deleted_content_leaves_the_files() {
    let mut db = TestDb::new();
    let scope = db.scope("p");
    let _ = db.memory(scope, "the passphrase is zanzibarquartz for now");
    let files = |db: &TestDb| {
        let path = db.db_path();
        [bytes_of(&path), bytes_of(&beside(&path, "-wal"))].concat()
    };
    assert!(contains(&files(&db), b"zanzibarquartz"));

    forget_all(&db);
    assert!(!db.truncate_is_pending());
    assert!(!contains(&files(&db), b"zanzibarquartz"));
    db.close();
    assert!(!contains(&files(&db), b"zanzibarquartz"));
}

#[test]
fn reads_run_side_by_side_and_wait_for_a_free_connection() {
    let db = TestDb::new();
    let inside = AtomicUsize::new(0);
    let most = AtomicUsize::new(0);
    std::thread::scope(|threads| {
        for _ in 0..6 {
            threads.spawn(|| {
                db.read(&Cancel::new(), |_| {
                    let now = inside.fetch_add(1, Ordering::SeqCst) + 1;
                    most.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(30));
                    inside.fetch_sub(1, Ordering::SeqCst);
                    Ok(())
                })
                .unwrap();
            });
        }
    });
    assert_eq!(most.load(Ordering::SeqCst), READERS);
}

#[test]
fn a_backup_restores_the_state_and_expires_what_came_before() {
    let mut db = TestDb::new();
    let scope = db.scope("p");
    let kept = db.memory(scope, "saved before the backup");
    let copy = db.directory().join("copy.db");
    db.backup(&copy, &Cancel::new()).unwrap();
    #[cfg(unix)]
    assert_eq!(mode(&copy), 0o600);
    assert!(matches!(
        db.backup(&copy, &Cancel::new()),
        Err(Error::DestinationExists)
    ));

    let _ = db.memory(scope, "saved after the backup");
    forget_all(&db);
    let last = db.query_i64("SELECT last_write_at FROM core_state");
    assert!(matches!(
        Core::restore(db.db_path(), &copy),
        Err(Error::InUse)
    ));

    db.close();
    Core::restore(db.db_path(), &copy).unwrap();
    assert!(!beside(&db.db_path(), "-wal").exists());
    db.reopen();
    assert_eq!(db.count("memory_input"), 1);
    assert!(db.memory_row(kept).is_some());
    assert_eq!(db.query_i64("SELECT restore_count FROM core_state"), 1);
    assert_eq!(db.query_i64("SELECT last_write_at FROM core_state"), last);
    assert_eq!(
        db.query_i64("SELECT count(*) FROM memory_fts WHERE memory_fts MATCH 'backup'"),
        1
    );
    let integrity = db
        .read(&Cancel::new(), |reader| {
            Ok(reader.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))?)
        })
        .unwrap();
    assert_eq!(integrity, "ok");

    // A second restore of the same copy counts on from the database it replaces.
    db.close();
    Core::restore(db.db_path(), &copy).unwrap();
    db.reopen();
    assert_eq!(db.query_i64("SELECT restore_count FROM core_state"), 2);
    assert_eq!(restore_leftovers(&db), 0);
}

#[test]
fn a_restore_refuses_a_copy_that_is_not_a_core_database_and_keeps_the_old_one() {
    let mut db = TestDb::new();
    let scope = db.scope("p");
    let _ = db.memory(scope, "still here");
    db.close();
    let bogus = db.directory().join("bogus.db");
    rusqlite::Connection::open(&bogus)
        .unwrap()
        .execute_batch("CREATE TABLE t (x)")
        .unwrap();
    assert!(matches!(
        Core::restore(db.db_path(), &bogus),
        Err(Error::NotCoreDatabase)
    ));
    let garbage = db.directory().join("garbage.db");
    fs::write(&garbage, vec![b'x'; 4096]).unwrap();
    assert!(matches!(
        Core::restore(db.db_path(), &garbage),
        Err(Error::NotCoreDatabase)
    ));
    assert!(matches!(
        Core::restore(db.db_path(), db.directory().join("missing.db")),
        Err(Error::Io(_))
    ));
    db.reopen();
    assert_eq!(db.count("memory_input"), 1);
    assert_eq!(db.query_i64("SELECT restore_count FROM core_state"), 0);
    assert_eq!(restore_leftovers(&db), 0);
}

#[test]
fn a_cancelled_backup_leaves_no_file() {
    let db = TestDb::new();
    let copy = db.directory().join("copy.db");
    let cancel = Cancel::new();
    cancel.cancel();
    assert!(matches!(db.backup(&copy, &cancel), Err(Error::Cancelled)));
    assert!(!copy.exists());
}

#[test]
fn a_backup_is_one_finished_file_and_never_lands_beside_a_stale_wal() {
    let db = TestDb::new();
    let scope = db.scope("p");
    let _ = db.memory(scope, "in the copy");
    let copy = db.directory().join("copy.db");
    for suffix in ["-journal", "-wal", "-shm"] {
        fs::write(beside(&copy, suffix), b"left behind").unwrap();
        assert!(matches!(
            db.backup(&copy, &Cancel::new()),
            Err(Error::StaleWal)
        ));
        assert!(!copy.exists());
        fs::remove_file(beside(&copy, suffix)).unwrap();
    }

    db.backup(&copy, &Cancel::new()).unwrap();
    let names = fs::read_dir(db.directory())
        .unwrap()
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name.starts_with("copy.db") || name.starts_with(".backup-"))
        .collect::<Vec<_>>();
    assert_eq!(names, ["copy.db"], "no temporary file, journal or WAL");
    let raw = rusqlite::Connection::open(&copy).unwrap();
    let mode: String = raw
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "delete");
    let rows: i64 = raw
        .query_row("SELECT count(*) FROM memory_input", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 1);
}

#[test]
fn a_restore_refuses_a_damaged_copy_and_keeps_the_old_database() {
    let mut db = TestDb::new();
    let scope = db.scope("p");
    for index in 0..200 {
        let _ = db.memory(scope, &format!("filler {index} {}", "x".repeat(2_000)));
    }
    let copy = db.directory().join("copy.db");
    db.backup(&copy, &Cancel::new()).unwrap();
    let mut bytes = fs::read(&copy).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle..middle + 8_192].fill(0xA5);
    fs::write(&copy, bytes).unwrap();

    db.close();
    assert!(matches!(
        Core::restore(db.db_path(), &copy),
        Err(Error::Corrupt(_))
    ));
    assert_eq!(restore_leftovers(&db), 0);
    db.reopen();
    assert_eq!(db.count("memory_input"), 200);
    assert_eq!(db.query_i64("SELECT restore_count FROM core_state"), 0);
}

#[test]
fn a_restore_that_cannot_update_the_copy_leaves_the_old_wal_untouched() {
    let mut db = TestDb::new();
    let scope = db.scope("p");
    let _ = db.memory(scope, "before the copy");
    let cancel = Cancel::new();
    db.write(&cancel, |writer| {
        writer.execute_batch(
            "CREATE TRIGGER abort_state_update BEFORE UPDATE ON core_state
             BEGIN SELECT RAISE(ABORT, 'cannot update the copy'); END;",
        )?;
        Ok(())
    })
    .unwrap();
    let copy = db.directory().join("copy.db");
    db.backup(&copy, &cancel).unwrap();
    db.write(&cancel, |writer| {
        writer.execute_batch("DROP TRIGGER abort_state_update")?;
        Ok(())
    })
    .unwrap();
    let kept = db.memory(scope, "after the copy");
    db.close();

    // Leave a checkpointable WAL with no other connections to hold it open.
    let stranger = Connection::open(db.db_path()).unwrap();
    stranger
        .set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .unwrap();
    stranger
        .execute(
            "UPDATE core_state SET last_write_at = last_write_at + 1",
            [],
        )
        .unwrap();
    drop(stranger);
    let wal = beside(&db.db_path(), "-wal");
    let before = fs::read(&wal).unwrap();
    assert!(!before.is_empty());
    assert!(matches!(
        Core::restore(db.db_path(), &copy),
        Err(Error::Sqlite(rusqlite::Error::SqliteFailure(_, Some(message))))
            if message == "cannot update the copy"
    ));
    assert!(fs::read(wal).unwrap() == before, "the old WAL was modified");
    assert_eq!(restore_leftovers(&db), 0);
    db.reopen();
    assert!(db.memory_row(kept).is_some());
    assert_eq!(db.query_i64("SELECT restore_count FROM core_state"), 0);
}

#[test]
fn a_restore_stops_when_a_stranger_keeps_the_old_wal_alive() {
    let mut db = TestDb::new();
    let scope = db.scope("p");
    let _ = db.memory(scope, "before the copy");
    let copy = db.directory().join("copy.db");
    db.backup(&copy, &Cancel::new()).unwrap();
    db.close();

    // A connection the lock file does not know about: it wrote to the WAL
    // and another one still reads from it.
    let stranger = rusqlite::Connection::open(db.db_path()).unwrap();
    stranger
        .execute(
            "UPDATE core_state SET last_write_at = last_write_at + 1",
            [],
        )
        .unwrap();
    let reader = rusqlite::Connection::open(db.db_path()).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    let _: i64 = reader
        .query_row("SELECT count(*) FROM memory_input", [], |row| row.get(0))
        .unwrap();
    stranger
        .execute(
            "UPDATE core_state SET last_write_at = last_write_at + 1",
            [],
        )
        .unwrap();

    assert!(matches!(
        Core::restore(db.db_path(), &copy),
        Err(Error::InUse)
    ));
    assert!(
        beside(&db.db_path(), "-wal").exists(),
        "the old WAL is untouched"
    );
    assert_eq!(restore_leftovers(&db), 0);
    drop(reader);
    drop(stranger);
    db.reopen();
    assert_eq!(db.query_i64("SELECT restore_count FROM core_state"), 0);
}
