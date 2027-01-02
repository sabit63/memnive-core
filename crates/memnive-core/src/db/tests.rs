use super::open::{beside, new_database_sql, require_schema, schema_rows};
use super::sweeper::sweep_batch;
use super::*;
use crate::delete::scopes::Batch;
use crate::schema::{APPLICATION_ID, SCHEMA_VERSION};
use crate::testing::TestDb;
use crate::text::index::RULES_VERSION;
use crate::{FindInput, SaveInput, SearchInput};
use rusqlite::config::DbConfig;
use std::fs;
use std::path::Path;
use std::sync::atomic::AtomicUsize;
use std::sync::mpsc::{self, Sender};

type AfterBackupStep = Box<dyn FnMut(usize, rusqlite::backup::Progress)>;
const BACKUP_SIGNAL_TIMEOUT: Duration = Duration::from_secs(5);

thread_local! {
    static CONNECTION_WAITING: Cell<Option<Sender<()>>> = const { Cell::new(None) };
    pub(super) static SWEEP_RETRY: Cell<Option<SweepRetryTest>> = const { Cell::new(None) };
    pub(super) static BEFORE_RESTORE_UPDATE: Cell<Option<&'static str>> = const { Cell::new(None) };
    static AFTER_BACKUP_STEP: Cell<Option<AfterBackupStep>> = const { Cell::new(None) };
}

pub(super) fn after_backup_step(attempt: usize, progress: rusqlite::backup::Progress) {
    if let Some(mut hook) = AFTER_BACKUP_STEP.take() {
        hook(attempt, progress);
        AFTER_BACKUP_STEP.set(Some(hook));
    }
}

struct ResetAfterBackupStep;

impl Drop for ResetAfterBackupStep {
    fn drop(&mut self) {
        AFTER_BACKUP_STEP.set(None);
    }
}

pub(super) struct SweepRetryTest {
    pub(super) interval: Duration,
    attempts: Sender<bool>,
    fail_first: bool,
}

impl SweepRetryTest {
    pub(super) fn run(&mut self, sweep: impl FnOnce() -> Result<()>) -> Result<()> {
        let result = if std::mem::take(&mut self.fail_first) {
            Err(Error::Corrupt("injected scope deletion failure"))
        } else {
            sweep()
        };
        let _ = self.attempts.send(result.is_ok());
        result
    }
}

pub(super) fn notify_connection_waiting() {
    if let Some(notify) = CONNECTION_WAITING.take() {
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

fn database_bytes(db: &TestDb) -> Vec<u8> {
    let path = db.db_path();
    [bytes_of(&path), bytes_of(&beside(&path, "-wal"))].concat()
}

fn assert_fts_secure_delete_enabled(db: &TestDb) {
    for table in ["memory_fts_config", "knowledge_fts_config"] {
        assert_eq!(
            db.query_i64(&format!("SELECT v FROM {table} WHERE k = 'secure-delete'")),
            1,
            "{table}"
        );
    }
}

fn fts_index_has_word(db: &TestDb, table: &str, word: &str) -> bool {
    db.read(&Cancel::new(), |r| {
        Ok(r.query_row(
            &format!("SELECT EXISTS (SELECT 1 FROM {table} WHERE instr(block, ?) > 0)"),
            [word.as_bytes()],
            |row| row.get(0),
        )?)
    })
    .unwrap()
}

/// Temporary files a restore left in the directory of the database.
fn restore_leftovers(db: &TestDb) -> usize {
    fs::read_dir(db.directory())
        .unwrap()
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name.starts_with(".restore-"))
        .count()
}

fn make_newer_unparseable_database(path: &Path) {
    Connection::open(path)
        .unwrap()
        .execute_batch(&format!(
            "PRAGMA user_version = {}; \
             PRAGMA writable_schema = ON; \
             UPDATE sqlite_schema SET sql = sql || ' FUTURE_SYNTAX' WHERE name = 'scope';",
            SCHEMA_VERSION + 1
        ))
        .unwrap();
}

fn restore_id(db: &TestDb) -> [u8; 16] {
    db.read(&Cancel::new(), |reader| Ok(core_state(reader)?.restore_id))
        .unwrap()
}

#[cfg(unix)]
fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn a_new_database_has_the_schema_application_id_and_wal() {
    let db = TestDb::new();
    assert_eq!(db.query_i64("PRAGMA application_id"), APPLICATION_ID);
    assert_eq!(db.query_i64("PRAGMA user_version"), SCHEMA_VERSION);
    assert_eq!(
        db.query_i64("SELECT rules_version FROM core_state WHERE id = 1"),
        RULES_VERSION
    );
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
fn text_columns_reject_embedded_nul() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let memory = db.memory(scope, "memory");
    let claim = db.claim(scope, "claim", &[memory]);
    let _ = db.topic(scope, "topic", &[claim]);
    let entity = db.entity(scope, "entity", Some("description"), &[(claim, true)]);
    let _ = db.entity_alias(entity, "nickname");

    db.write(&Cancel::new(), |writer| {
        writer.execute_batch(
            "INSERT INTO scope_path SELECT environment_id, '/path', scope_id FROM memory_input;
             INSERT INTO scope_alias SELECT scope_id, 'display_name', 'alias' FROM scope;
             UPDATE claim_time SET kind = 'absolute', value = '2026-01-01', basis_position = 0;
             INSERT INTO llm_usage (batch, call_id, scope_id, stage, target_key, provider_id,
                                    model_id, started_at, duration_ms, result, failure_reason)
             SELECT 0, randomblob(16), scope_id, 'plan', zeroblob(32), 'provider', 'model',
                    0, 1, 'failed', 'failure' FROM scope;
             INSERT INTO llm_batch (submission_id, provider_id, model_id, state, cancel_requested,
                                    started_at, expires_at)
             VALUES (randomblob(16), 'provider', 'model', 'unknown', 0, 0, 1);
             INSERT INTO llm_retry_count
             SELECT 'plan', scope_id, zeroblob(32), 0, zeroblob(32), zeroblob(32), 1 FROM scope;
             INSERT INTO llm_retry_reference
             SELECT stage, scope_id, target_key, chunk_index, 'claim', 1 FROM llm_retry_count;",
        )?;
        for (table, columns) in [
            ("environment_info", &["name", "os", "os_version"][..]),
            ("memory_input", &["saved_time_zone"]),
            ("scope", &["name"]),
            ("scope_path", &["path"]),
            ("scope_alias", &["value"]),
            ("llm_usage", &["provider_id", "model_id", "failure_reason"]),
            ("claim", &["text"]),
            ("claim_time", &["value"]),
            ("topic", &["title"]),
            ("entity", &["name", "name_key", "description"]),
            ("entity_profile_name", &["name", "name_key"]),
            ("entity_alias", &["name", "name_key"]),
            ("llm_batch", &["provider_id", "model_id"]),
            ("llm_retry_reference", &["stage"]),
        ] {
            for column in columns {
                let sql = format!("UPDATE {table} SET {column} = {column} || ?1");
                let error = writer.execute(&sql, ["\0suffix"]).expect_err(&sql);
                assert_eq!(
                    error.sqlite_extended_error_code(),
                    Some(rusqlite::ffi::SQLITE_CONSTRAINT_CHECK),
                    "{table}.{column}: {error}"
                );
            }
        }
        Ok(())
    })
    .unwrap();
}

#[test]
fn refusing_a_newer_database_preserves_the_wal() {
    let mut db = TestDb::new();
    let path = db.db_path();
    db.close();

    let writer = Connection::open(&path).unwrap();
    writer
        .set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .unwrap();
    writer
        .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
        .unwrap();
    drop(writer);

    let wal = beside(&path, "-wal");
    let main_before = fs::read(&path).unwrap();
    let wal_before = fs::read(&wal).unwrap();
    assert!(
        !wal_before.is_empty(),
        "newer schema version remains in WAL"
    );

    assert!(matches!(Core::open(&path), Err(Error::NewerDatabase)));
    assert_eq!(fs::read(&path).unwrap(), main_before);
    assert_eq!(fs::read(&wal).unwrap(), wal_before);
}

#[test]
fn memory_input_body_is_the_last_column() {
    let db = TestDb::new();
    // Metadata reads should never traverse the body's overflow pages.
    db.read(&Cancel::new(), |reader| {
        let last: String = reader.query_row(
            "SELECT name FROM pragma_table_info('memory_input') ORDER BY cid DESC LIMIT 1",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(last, "body");
        Ok(())
    })
    .unwrap();
}

#[test]
fn the_schema_check_compares_fts_shadow_tables_and_skips_internal_tables() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    db.read(&cancel, |reader| require_schema(reader)).unwrap();

    let scope = db.scope("p");
    let _ = db.memory(scope, "coppermemory");
    assert!(fts_index_has_word(&db, "memory_fts_data", "coppermemory"));
    assert_eq!(
        db.query_i64("SELECT seq FROM sqlite_sequence WHERE name = 'memory_input'"),
        1
    );

    db.read(&cancel, |reader| {
        require_schema(reader)?;
        let rows = schema_rows(reader)?;
        for table in ["memory_fts", "knowledge_fts"] {
            assert!(
                rows.iter().any(|(kind, name, _, sql)| {
                    kind == "table" && name == table && sql.starts_with("CREATE VIRTUAL TABLE")
                }),
                "missing virtual table {table}"
            );
        }

        let mut statement = reader.prepare(
            "SELECT name FROM pragma_table_list WHERE schema = 'main' AND type = 'shadow'",
        )?;
        let shadows = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert!(!shadows.is_empty(), "the fixture has FTS shadow tables");
        for (_, name, _, _) in &rows {
            assert!(
                !name.starts_with("sqlite_"),
                "included internal object {name}"
            );
        }
        for shadow in &shadows {
            assert!(
                rows.iter()
                    .any(|(_, name, _, sql)| name == shadow && sql.starts_with("CREATE TABLE")),
                "shadow table {shadow} is not compared by its definition"
            );
        }
        Ok(())
    })
    .unwrap();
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
fn scope_sweeper_retries_after_a_failure_without_another_wake() {
    let mut db = TestDb::new();
    db.stop_scope_sweeper();
    let scope = db.scope("delete");
    let _ = db.memory(scope, "pending deletion");
    let cancel = Cancel::new();
    assert_eq!(db.delete_scope(scope, &cancel).unwrap(), 1);
    assert_eq!(db.pending_scope_deletions(&cancel).unwrap(), 1);
    db.close();

    let (attempts, results) = mpsc::channel();
    SWEEP_RETRY.set(Some(SweepRetryTest {
        interval: Duration::from_millis(10),
        attempts,
        fail_first: true,
    }));
    db.reopen();
    let timeout = Duration::from_secs(2);
    assert_eq!(results.recv_timeout(timeout), Ok(false));
    assert_eq!(results.recv_timeout(timeout), Ok(true));
    assert_eq!(db.pending_scope_deletions(&cancel).unwrap(), 0);
}

#[test]
fn scope_sweeper_erases_memory_and_knowledge_words_from_the_files() {
    let db = TestDb::new();
    let deleted = db.scope("delete");
    let kept = db.scope("keep");
    let memory = db.memory(deleted, "coppermemory");
    let _ = db.claim(deleted, "amethystclaim", &[memory]);
    let kept_memory = db.memory(kept, "retained text");
    let _ = db.claim(kept, "retained claim", &[kept_memory]);
    let terms = [b"amethystclaim".as_slice(), b"coppermemory"];
    let before = database_bytes(&db);
    for term in terms {
        assert!(contains(&before, term));
    }

    let cancel = Cancel::new();
    assert_eq!(db.delete_scope(deleted, &cancel).unwrap(), 1);
    db.wait_for_scope_deletions();
    assert_fts_secure_delete_enabled(&db);
    assert!(!db.truncate_is_pending());
    let after = database_bytes(&db);
    for term in terms {
        assert!(!contains(&after, term), "{}", String::from_utf8_lossy(term));
    }
}

#[test]
fn foreground_forget_erases_index_words_after_a_failed_sweep_batch() {
    let mut db = TestDb::new();
    db.stop_scope_sweeper();
    let cancel = Cancel::new();
    let hidden = db.scope("delete");
    let hidden_memory = db.memory(hidden, "pendingmemory");
    let _ = db.claim(hidden, "pendingclaim", &[hidden_memory]);
    let foreground = db.scope("foreground");
    let forgotten = db.memory(foreground, "amethystmemory");
    let _ = db.claim(foreground, "carbonclaim", &[forgotten]);
    assert_eq!(db.delete_scope(hidden, &cancel).unwrap(), 1);
    db.write(&cancel, |w| {
        // Fail after the hidden Claim and both FTS rows have been deleted.
        w.execute_batch(
            "CREATE TEMP TRIGGER fail_hidden_memory_delete BEFORE DELETE ON memory_input
             WHEN OLD.scope_id IN (SELECT scope_id FROM scope WHERE name IS NULL) BEGIN
                 SELECT CASE WHEN
                     (SELECT v FROM memory_fts_config WHERE k = 'secure-delete') = 0
                     AND (SELECT v FROM knowledge_fts_config WHERE k = 'secure-delete') = 0
                 THEN RAISE(ABORT, 'injected sweep failure with secure-delete disabled')
                 ELSE RAISE(ABORT, 'sweep did not disable secure-delete') END;
             END;",
        )?;
        Ok(())
    })
    .unwrap();

    let Err(Error::Sqlite(error)) = db.sweep_hidden_scopes(&cancel) else {
        panic!("the hidden Memory deletion must fail");
    };
    assert_eq!(db.pending_scope_deletions(&cancel).unwrap(), 1);
    assert_eq!(db.count("memory_input"), 2);
    assert_eq!(db.count("claim"), 2);
    assert_fts_secure_delete_enabled(&db);
    // Inspect the index segments themselves. MATCH also hides ordinary deletes.
    let memory_word = || fts_index_has_word(&db, "memory_fts_data", "amethystmemory");
    let claim_word = || fts_index_has_word(&db, "knowledge_fts_data", "carbonclaim");
    assert!(memory_word());
    assert!(claim_word());
    assert_eq!(
        db.forget(foreground, &[forgotten], &cancel).unwrap(),
        [forgotten]
    );
    assert!(!memory_word(), "forget must erase the Memory posting");
    assert!(!claim_word(), "forget must erase the Claim posting");
    assert_eq!(
        error.to_string(),
        "injected sweep failure with secure-delete disabled"
    );
}

#[test]
fn reopening_resumes_a_scope_with_a_partially_merged_index() {
    let mut db = TestDb::new();
    db.stop_scope_sweeper();
    let cancel = Cancel::new();
    let hidden = db.scope("delete");
    let keep = db.scope("keep");
    db.write(&cancel, |w| {
        // Make the retained index span more than one merge budget with a small fixture.
        w.execute_batch(
            "INSERT INTO memory_fts(memory_fts, rank) VALUES ('pgsz', 64);
             INSERT INTO memory_fts(memory_fts, rank) VALUES ('automerge', 0);",
        )?;
        Ok(())
    })
    .unwrap();
    let deleted = db.memory(hidden, "xerasuremarker");
    let kept = db.memory(keep, "amethystmarker");
    let inputs: Vec<_> = (0..250)
        .map(|entry| SaveInput {
            environment_id: TestDb::DEFAULT_ENVIRONMENT,
            time_zone: None,
            scope_id: keep,
            body: (0..80)
                .map(|word| format!("entry{entry:03}word{word:02}"))
                .collect::<Vec<_>>()
                .join(" "),
            speaker: None,
            occurred_at: None,
            source_tag: None,
            conversation_id: None,
            dedupe_key: None,
        })
        .collect();
    assert_eq!(db.save_many(&inputs, &cancel).unwrap().len(), inputs.len());
    let search = SearchInput {
        scope_ids: vec![keep],
        query: "amethystmarker".into(),
        ..SearchInput::default()
    };
    let find = FindInput {
        scope_ids: vec![keep],
        words: Some("amethystmarker".into()),
        ..FindInput::default()
    };
    let search_before = db.search(&search, None, &cancel).unwrap();
    let find_before = db.find(&find, &cancel).unwrap();
    let get_before = db.get(keep, kept, &cancel).unwrap();
    assert_eq!(search_before.hits.len(), 1);
    assert_eq!(find_before.hits.len(), 1);
    assert!(get_before.is_some());

    assert_eq!(db.delete_scope(hidden, &cancel).unwrap(), 1);
    assert!(matches!(sweep_batch(&db.db, &cancel, None).unwrap(), Batch::More(id) if id == hidden));
    assert!(db.memory_row(deleted).is_none());
    assert!(fts_index_has_word(&db, "memory_fts_data", "xerasuremarker"));
    let segments = || db.query_i64("SELECT count(DISTINCT segid) FROM memory_fts_idx");
    let before_merge = segments();
    assert!(
        matches!(sweep_batch(&db.db, &cancel, Some(hidden)).unwrap(), Batch::More(id) if id == hidden)
    );
    assert!(
        segments() > before_merge,
        "a partial merge adds an output segment"
    );
    assert_eq!(db.pending_scope_deletions(&cancel).unwrap(), 1);
    assert!(contains(&database_bytes(&db), b"xerasuremarker"));
    assert_eq!(db.search(&search, None, &cancel).unwrap(), search_before);
    assert_eq!(db.find(&find, &cancel).unwrap(), find_before);
    assert_eq!(db.get(keep, kept, &cancel).unwrap(), get_before);
    db.close();

    let on_disk =
        Connection::open_with_flags(db.db_path(), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    assert!(
        on_disk
            .query_row(
                "SELECT name IS NULL FROM scope WHERE scope_id = ?",
                [hidden],
                |row| row.get::<_, bool>(0),
            )
            .unwrap()
    );
    drop(on_disk);
    db.reopen();
    db.wait_for_scope_deletions();
    assert_eq!(db.count("scope"), 1);
    assert_eq!(
        db.query_i64("SELECT count(DISTINCT segid) FROM memory_fts_idx"),
        1
    );
    assert!(!db.truncate_is_pending());
    assert!(!contains(&database_bytes(&db), b"xerasuremarker"));
    assert_eq!(db.search(&search, None, &cancel).unwrap(), search_before);
    assert_eq!(db.get(keep, kept, &cancel).unwrap(), get_before);
}

#[test]
fn a_full_disk_during_scope_merges_truncates_the_wal_before_the_retry() {
    let mut db = TestDb::new();
    db.stop_scope_sweeper();
    let cancel = Cancel::new();
    let hidden = db.scope("delete");
    let keep = db.scope("keep");
    db.write(&cancel, |w| {
        w.execute_batch(
            "INSERT INTO memory_fts(memory_fts, rank) VALUES ('pgsz', 64);
             INSERT INTO memory_fts(memory_fts, rank) VALUES ('automerge', 0);",
        )?;
        Ok(())
    })
    .unwrap();
    let _deleted = db.memory(hidden, "xerasuremarker");
    let inputs: Vec<_> = (0..5)
        .map(|entry| SaveInput {
            environment_id: TestDb::DEFAULT_ENVIRONMENT,
            time_zone: None,
            scope_id: keep,
            body: (0..80)
                .map(|word| format!("entry{entry:03}word{word:02}"))
                .collect::<Vec<_>>()
                .join(" "),
            speaker: None,
            occurred_at: None,
            source_tag: None,
            conversation_id: None,
            dedupe_key: None,
        })
        .collect();
    assert_eq!(db.save_many(&inputs, &cancel).unwrap().len(), inputs.len());
    db.delete_scope(hidden, &cancel).unwrap();
    assert!(matches!(sweep_batch(&db.db, &cancel, None).unwrap(), Batch::More(id) if id == hidden));
    assert!(
        matches!(sweep_batch(&db.db, &cancel, Some(hidden)).unwrap(), Batch::More(id) if id == hidden)
    );
    let wal = beside(&db.db_path(), "-wal");
    assert!(
        fs::metadata(&wal).unwrap().len() > 0,
        "the merges leave the WAL in place"
    );

    // A page limit at the current size fails the next growth with SQLITE_FULL.
    let limit = |pages: Option<i64>| {
        let writer = db.db.writer_for_foreground(None).unwrap();
        let pages = pages.unwrap_or_else(|| {
            writer
                .db
                .query_row("PRAGMA page_count", [], |row| row.get(0))
                .unwrap()
        });
        writer
            .db
            .pragma_update(None, "max_page_count", pages)
            .unwrap();
    };
    limit(None);
    let error = loop {
        match sweep_batch(&db.db, &cancel, Some(hidden)) {
            Ok(Batch::More(id)) if id == hidden => {}
            Ok(_) => panic!("the sweep finished without growing the database"),
            Err(error) => break error,
        }
    };
    assert!(error.is_disk_full(), "{error}");
    assert_eq!(
        fs::metadata(&wal).unwrap().len(),
        0,
        "a full disk truncates the WAL before the retry"
    );

    limit(Some(i64::from(u32::MAX)));
    db.sweep_hidden_scopes(&cancel).unwrap();
    assert_eq!(db.pending_scope_deletions(&cancel).unwrap(), 0);
    assert!(!contains(&database_bytes(&db), b"xerasuremarker"));
}

#[test]
fn a_foreground_write_after_a_scope_sweep_commits_with_a_full_sync() {
    let mut db = TestDb::new();
    db.stop_scope_sweeper();
    let cancel = Cancel::new();
    let hidden = db.scope("delete");
    let _memory = db.memory(hidden, "sweptmarker");
    db.delete_scope(hidden, &cancel).unwrap();
    assert!(matches!(
        sweep_batch(&db.db, &cancel, None).unwrap(),
        Batch::More(id) if id == hidden
    ));
    // NORMAL is 1 and FULL is 2.
    let after_sweep: i64 = db
        .db
        .writer_for_foreground(None)
        .unwrap()
        .db
        .query_row("PRAGMA synchronous", [], |row| row.get(0))
        .unwrap();
    assert_eq!(after_sweep, 1);
    let foreground: i64 = db
        .write(&cancel, |w| {
            Ok(w.query_row("PRAGMA synchronous", [], |row| row.get(0))?)
        })
        .unwrap();
    assert_eq!(foreground, 2);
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

#[cfg(unix)]
#[test]
fn opening_a_new_database_propagates_errors_checking_wal_sidecars() {
    let db = TestDb::new();
    let path = db.directory().join("other.db");
    let wal = beside(&path, "-wal");
    std::os::unix::fs::symlink(&wal, &wal).unwrap();
    assert!(matches!(Core::open(&path), Err(Error::Io(_))));
    assert!(!path.exists());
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
}

#[test]
fn opening_refuses_a_database_with_another_schema() {
    let mut db = TestDb::new();
    db.close();
    Connection::open(db.db_path())
        .unwrap()
        .execute_batch("CREATE TABLE extra (x)")
        .unwrap();

    assert!(matches!(
        Core::open(db.db_path()),
        Err(Error::SchemaMismatch)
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
    let before = db.last_write_at();
    let insert = |w: &Writer<'_>| -> Result<()> {
        w.execute(
            "INSERT INTO scope(scope_id, name, created_at) VALUES (?, 'p', ?)",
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
    assert_eq!(db.last_write_at(), before);

    db.write(&Cancel::new(), insert).unwrap();
    assert_eq!(db.count("scope"), 1);
}

#[test]
fn unwinding_a_write_rolls_back_before_the_next_lease() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let scope = db.scope("original");
    let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _: Result<()> = db.write(&cancel, |w| {
            w.execute("UPDATE scope SET name='partial' WHERE scope_id=?", [scope])?;
            panic!("interrupt the writer before commit");
        });
    }));
    assert!(unwind.is_err());
    db.write(&cancel, |w| {
        let name: String =
            w.query_row("SELECT name FROM scope WHERE scope_id=?", [scope], |row| {
                row.get(0)
            })?;
        assert_eq!(name, "original");
        Ok(())
    })
    .unwrap();
}

#[test]
fn a_read_cancelled_after_its_last_query_returns_cancelled() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let result = db.read(&cancel, |reader| {
        let state = core_state(reader)?;
        cancel.cancel();
        Ok(state)
    });
    assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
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
                        CONNECTION_WAITING.set(Some(notify));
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
    assert_eq!(lock(&db.db.readers.available).len(), READERS);
}

#[test]
fn a_waiting_read_returns_cancelled_before_any_connection_is_free() {
    let db = &TestDb::new();
    let cancel = &Cancel::new();
    let timeout = Duration::from_secs(2);
    let result = std::thread::scope(|threads| {
        db.read(&Cancel::new(), |_| {
            db.read(&Cancel::new(), |_| {
                let (notify, waiting) = mpsc::channel();
                let (done, result) = mpsc::channel();
                threads.spawn(move || {
                    CONNECTION_WAITING.set(Some(notify));
                    let outcome = db.read(cancel, |_| Ok(()));
                    let _ = done.send(outcome);
                });
                waiting.recv_timeout(timeout).expect("read must wait");
                cancel.cancel();
                Ok(result.recv_timeout(timeout))
            })
        })
        .unwrap()
    })
    .expect("cancelled read must return while both connections are in use");
    assert!(matches!(result, Err(Error::Cancelled)), "got {result:?}");
}

#[test]
fn a_waiting_write_returns_cancelled_before_the_writer_is_free() {
    let db = &TestDb::new();
    let cancel = &Cancel::new();
    let timeout = Duration::from_secs(2);
    std::thread::scope(|threads| {
        db.write(&Cancel::new(), |_| {
            let (notify, waiting) = mpsc::channel();
            let (done, result) = mpsc::channel();
            threads.spawn(move || {
                CONNECTION_WAITING.set(Some(notify));
                let outcome: Result<()> = db.write(cancel, |_| {
                    panic!("cancelled write entered its transaction")
                });
                let _ = done.send(outcome);
            });
            waiting.recv_timeout(timeout).expect("write must wait");
            cancel.cancel();
            assert!(matches!(
                result.recv_timeout(timeout),
                Ok(Err(Error::Cancelled))
            ));
            assert_eq!(db.db.waiting_writers.load(Ordering::SeqCst), 0);
            Ok(())
        })
        .unwrap();
    });
}

#[test]
fn a_cancelled_last_reader_retries_wal_truncation_after_the_writer_is_free() {
    let mut db = TestDb::new();
    db.stop_scope_sweeper();
    let scope = db.scope("deleted");
    let _ = db.memory(scope, "private archived text");
    let db = &db;
    let cancel = &Cancel::new();
    let timeout = Duration::from_secs(2);
    std::thread::scope(|threads| {
        let (started, pinned) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let (notify, waiting) = mpsc::channel();
        let read = threads.spawn(move || {
            db.read(cancel, |r| {
                let _ = core_state(r)?;
                started.send(()).unwrap();
                resume.recv_timeout(timeout).expect("forget must finish");
                CONNECTION_WAITING.set(Some(notify.clone()));
                r.check()
            })
        });
        pinned
            .recv_timeout(timeout)
            .expect("reader must have a snapshot");
        forget_all(db);
        assert!(db.truncate_is_pending());
        let writer = db.db.writer_for_foreground(None).unwrap();
        cancel.cancel();
        release.send(()).unwrap();
        waiting
            .recv_timeout(timeout)
            .expect("cancelled read must wait to truncate");
        drop(writer);
        assert!(matches!(read.join().unwrap(), Err(Error::Cancelled)));
    });
    assert!(!db.truncate_is_pending());
    assert!(!contains(&database_bytes(db), b"private archived text"));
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
    assert!(contains(&database_bytes(&db), b"zanzibarquartz"));

    forget_all(&db);
    assert!(!db.truncate_is_pending());
    assert!(!contains(&database_bytes(&db), b"zanzibarquartz"));
    db.close();
    assert!(!contains(&database_bytes(&db), b"zanzibarquartz"));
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
    let original_id = restore_id(&db);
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
    assert_eq!(restore_id(&db), original_id);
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
    let restored_id = restore_id(&db);
    assert_ne!(restored_id, original_id);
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

    // Restoring the same copy again generates another ID.
    db.close();
    Core::restore(db.db_path(), &copy).unwrap();
    db.reopen();
    let restored_again_id = restore_id(&db);
    assert_ne!(restored_again_id, restored_id);
    assert_ne!(restored_again_id, original_id);
    assert_eq!(restore_leftovers(&db), 0);
}

#[test]
fn restore_reports_in_use_when_an_external_connection_holds_an_exclusive_lock() {
    let mut db = TestDb::new();
    let scope = db.scope("p");
    let copy = db.directory().join("copy.db");
    db.backup(&copy, &Cancel::new()).unwrap();
    let kept = db.memory(scope, "written after the backup");
    let original_id = restore_id(&db);
    db.close();

    let stranger = Connection::open(db.db_path()).unwrap();
    stranger
        .execute_batch("PRAGMA locking_mode = EXCLUSIVE; BEGIN EXCLUSIVE;")
        .unwrap();
    let result = Core::restore(db.db_path(), &copy);
    assert!(matches!(result, Err(Error::InUse)), "got {result:?}");
    drop(stranger);

    db.reopen();
    assert!(db.memory_row(kept).is_some());
    assert_eq!(restore_id(&db), original_id);
    assert_eq!(restore_leftovers(&db), 0);
}

#[test]
fn a_restore_refuses_a_copy_that_is_not_a_core_database_and_keeps_the_old_one() {
    let mut db = TestDb::new();
    let scope = db.scope("p");
    let _ = db.memory(scope, "still here");
    let original_id = restore_id(&db);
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
    assert_eq!(restore_id(&db), original_id);
    assert_eq!(restore_leftovers(&db), 0);
}

#[test]
fn a_restore_refuses_a_copy_with_another_schema_and_keeps_the_old_one() {
    let mut db = TestDb::new();
    let scope = db.scope("p");
    let copy = db.directory().join("copy.db");
    db.backup(&copy, &Cancel::new()).unwrap();
    let kept = db.memory(scope, "written after the backup");
    let original_id = restore_id(&db);
    db.close();

    Connection::open(&copy)
        .unwrap()
        .execute_batch("DROP INDEX claim_vector_by_claim")
        .unwrap();
    let result = Core::restore(db.db_path(), &copy);
    assert!(
        matches!(result, Err(Error::SchemaMismatch)),
        "got {result:?}"
    );

    db.reopen();
    assert_eq!(db.count("memory_input"), 1);
    assert!(db.memory_row(kept).is_some());
    assert_eq!(restore_id(&db), original_id);
    assert_eq!(restore_leftovers(&db), 0);
}

#[test]
fn open_and_restore_reject_incompatible_versions_and_missing_state() {
    fn errors_after(change: &str) -> [Error; 2] {
        let mut db = TestDb::new();
        let scope = db.scope("project");
        let copy = db.directory().join("copy.db");
        db.backup(&copy, &Cancel::new()).unwrap();
        let kept = db.memory(scope, "written after the backup");
        db.close();

        Connection::open(&copy)
            .unwrap()
            .execute_batch(change)
            .unwrap();
        let restored = Core::restore(db.db_path(), &copy).expect_err(change);
        db.reopen();
        assert!(db.memory_row(kept).is_some());
        assert_eq!(restore_leftovers(&db), 0);
        let opened = Core::open(&copy).expect_err(change);
        [opened, restored]
    }

    for change in [
        format!("PRAGMA user_version = {}", SCHEMA_VERSION + 1),
        format!(
            "UPDATE core_state SET rules_version = {}",
            RULES_VERSION + 1
        ),
    ] {
        for error in errors_after(&change) {
            assert!(matches!(error, Error::NewerDatabase), "{change}: {error:?}");
        }
    }
    for change in [
        format!("PRAGMA user_version = {}", SCHEMA_VERSION - 1),
        format!(
            "UPDATE core_state SET rules_version = {}",
            RULES_VERSION - 1
        ),
    ] {
        for error in errors_after(&change) {
            assert!(
                matches!(error, Error::SchemaMismatch),
                "{change}: {error:?}"
            );
        }
    }
    for error in errors_after("DELETE FROM core_state") {
        assert!(matches!(error, Error::Corrupt(_)), "{error:?}");
    }
}

#[test]
fn open_and_restore_refuse_a_newer_unparseable_copy_and_keep_the_old_database() {
    let mut db = TestDb::new();
    let scope = db.scope("project");
    let kept = db.memory(scope, "still here");
    let copy = db.directory().join("copy.db");
    db.backup(&copy, &Cancel::new()).unwrap();
    db.close();

    make_newer_unparseable_database(&copy);
    assert!(matches!(Core::open(&copy), Err(Error::NewerDatabase)));

    let original = fs::read(db.db_path()).unwrap();
    assert!(matches!(
        Core::restore(db.db_path(), &copy),
        Err(Error::NewerDatabase)
    ));
    assert_eq!(fs::read(db.db_path()).unwrap(), original);
    assert_eq!(restore_leftovers(&db), 0);

    db.reopen();
    assert!(db.memory_row(kept).is_some());
}

#[test]
fn restore_refuses_a_newer_unparseable_destination_without_changing_its_bytes() {
    let mut db = TestDb::new();
    let copy = db.directory().join("copy.db");
    db.backup(&copy, &Cancel::new()).unwrap();
    db.close();

    make_newer_unparseable_database(&db.db_path());
    let original = fs::read(db.db_path()).unwrap();
    assert!(matches!(
        Core::restore(db.db_path(), &copy),
        Err(Error::NewerDatabase)
    ));
    assert_eq!(fs::read(db.db_path()).unwrap(), original);
    assert_eq!(restore_leftovers(&db), 0);
}

#[test]
fn restore_refuses_a_destination_with_newer_rules_without_changing_its_bytes() {
    let mut db = TestDb::new();
    let copy = db.directory().join("copy.db");
    db.backup(&copy, &Cancel::new()).unwrap();
    db.close();

    Connection::open(db.db_path())
        .unwrap()
        .execute(
            "UPDATE core_state SET rules_version = ? WHERE id = 1",
            [RULES_VERSION + 1],
        )
        .unwrap();
    let original = fs::read(db.db_path()).unwrap();
    assert!(matches!(
        Core::restore(db.db_path(), &copy),
        Err(Error::NewerDatabase)
    ));
    assert_eq!(fs::read(db.db_path()).unwrap(), original);
    assert_eq!(restore_leftovers(&db), 0);
}

#[test]
fn a_restore_refuses_a_copy_with_a_missing_or_reshaped_fts_shadow_table() {
    for change in [
        "DROP TABLE memory_fts_idx",
        "DROP TABLE memory_fts_idx; CREATE TABLE memory_fts_idx (segid, term, pgno)",
        "DROP TABLE memory_fts_idx;
         CREATE TABLE memory_fts_idx (segid, term, pgno CHECK (pgno < 0), PRIMARY KEY (segid, term))
             WITHOUT ROWID",
    ] {
        let mut db = TestDb::new();
        let scope = db.scope("p");
        let copy = db.directory().join("copy.db");
        db.backup(&copy, &Cancel::new()).unwrap();
        let kept = db.memory(scope, "written after the backup");
        let original_id = restore_id(&db);
        db.close();

        Connection::open(&copy)
            .unwrap()
            .execute_batch(change)
            .unwrap();
        let result = Core::restore(db.db_path(), &copy);
        assert!(
            matches!(result, Err(Error::SchemaMismatch)),
            "{change}: got {result:?}"
        );

        db.reopen();
        assert!(db.memory_row(kept).is_some());
        assert_eq!(restore_id(&db), original_id);
        assert_eq!(restore_leftovers(&db), 0);
    }
}

#[test]
fn the_secure_delete_check_reads_keys_of_a_utf16_database() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("PRAGMA encoding = 'UTF-16le'").unwrap();
    db.execute_batch(&new_database_sql()).unwrap();
    require_schema(&db).unwrap();
    db.execute_batch("INSERT INTO memory_fts_config(k, v) VALUES ('Secure-Delete', 0)")
        .unwrap();
    assert!(matches!(require_schema(&db), Err(Error::Corrupt(_))));
}

#[test]
fn text_check_rejects_nul_but_allows_text_in_a_utf16_database() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("PRAGMA encoding = 'UTF-16le'").unwrap();
    db.execute_batch(&new_database_sql()).unwrap();
    db.execute_batch("INSERT INTO environment VALUES (zeroblob(16), 0)")
        .unwrap();

    db.execute(
        "INSERT INTO environment_info (environment_id, name, os, os_version, known_from)
         VALUES (zeroblob(16), 'default', 'os', 'version', 0)",
        [],
    )
    .unwrap();
    let error = db
        .execute(
            "INSERT INTO environment_info (environment_id, name, os, os_version, known_from)
             VALUES (zeroblob(16), ?1, 'os', 'version', 1)",
            ["with\0nul"],
        )
        .unwrap_err();
    assert_eq!(
        error.sqlite_extended_error_code(),
        Some(rusqlite::ffi::SQLITE_CONSTRAINT_CHECK),
        "environment_info.name: {error}"
    );
}

#[test]
fn opening_and_restoring_refuse_fts_indexes_that_keep_deleted_words() {
    for table in ["memory_fts", "knowledge_fts"] {
        for change in [
            format!("INSERT INTO {table}({table}, rank) VALUES ('secure-delete', 0)"),
            // FTS5 matches setting keys without regard to case.
            format!("INSERT INTO {table}_config(k, v) VALUES ('SECURE-DELETE', 0)"),
            // It reads a key only up to its first NUL.
            format!(
                "INSERT INTO {table}_config(k, v)
                 VALUES (CAST('secure-delete' AS BLOB) || x'0078', 0)"
            ),
        ] {
            let mut db = TestDb::new();
            let copy = db.directory().join("copy.db");
            db.backup(&copy, &Cancel::new()).unwrap();
            db.close();
            Connection::open(&copy)
                .unwrap()
                .execute_batch(&change)
                .unwrap();
            let restored = Core::restore(db.db_path(), &copy);
            assert!(
                matches!(restored, Err(Error::Corrupt(_))),
                "{change}: got {restored:?}"
            );
            assert_eq!(restore_leftovers(&db), 0);

            Connection::open(db.db_path())
                .unwrap()
                .execute_batch(&change)
                .unwrap();
            let opened = Core::open(db.db_path());
            assert!(
                matches!(opened, Err(Error::Corrupt(_))),
                "{change}: got {:?}",
                opened.err()
            );
        }
    }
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
    let original_id = restore_id(&db);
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
    assert_eq!(restore_id(&db), original_id);
}

#[test]
fn a_restore_that_cannot_update_the_copy_leaves_the_old_wal_untouched() {
    let mut db = TestDb::new();
    let scope = db.scope("p");
    let _ = db.memory(scope, "before the copy");
    let cancel = Cancel::new();
    let copy = db.directory().join("copy.db");
    db.backup(&copy, &cancel).unwrap();
    let kept = db.memory(scope, "after the copy");
    let original_id = restore_id(&db);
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
    // A persistent trigger on the backup would fail schema validation.
    BEFORE_RESTORE_UPDATE.set(Some(
        "CREATE TEMP TRIGGER abort_state_update BEFORE UPDATE ON main.core_state
         BEGIN SELECT RAISE(ABORT, 'cannot update the copy'); END;",
    ));
    assert!(matches!(
        Core::restore(db.db_path(), &copy),
        Err(Error::Sqlite(error)) if error.to_string() == "cannot update the copy"
    ));
    assert!(fs::read(wal).unwrap() == before, "the old WAL was modified");
    assert_eq!(restore_leftovers(&db), 0);
    db.reopen();
    assert!(db.memory_row(kept).is_some());
    assert_eq!(restore_id(&db), original_id);
}

#[test]
fn a_restore_stops_when_a_stranger_keeps_the_old_wal_alive() {
    let mut db = TestDb::new();
    let scope = db.scope("p");
    let _ = db.memory(scope, "before the copy");
    let copy = db.directory().join("copy.db");
    db.backup(&copy, &Cancel::new()).unwrap();
    let original_id = restore_id(&db);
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
    assert_eq!(restore_id(&db), original_id);
}

fn seed_large_database(db: &TestDb, scope: ScopeId) {
    let filler = "p".repeat(5_000);
    let inputs: Vec<_> = (0..250)
        .map(|index| SaveInput {
            environment_id: TestDb::DEFAULT_ENVIRONMENT,
            time_zone: None,
            scope_id: scope,
            body: format!("seed{index:03} {filler}"),
            speaker: None,
            occurred_at: None,
            source_tag: None,
            conversation_id: None,
            dedupe_key: None,
        })
        .collect();
    assert_eq!(
        db.save_many(&inputs, &Cancel::new()).unwrap().len(),
        inputs.len()
    );
    assert!(db.query_i64("PRAGMA page_count") > i64::from(backup::BACKUP_STEP_PAGES));
}

fn backup_leftovers(db: &TestDb) -> usize {
    fs::read_dir(db.directory())
        .unwrap()
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name.starts_with(".backup-"))
        .count()
}

#[test]
fn a_backup_pins_its_snapshot_across_concurrent_saves() {
    let mut db = TestDb::new();
    let cancel = Cancel::new();
    let scope = db.scope("p");
    seed_large_database(&db, scope);
    let before = db
        .save(
            &SaveInput {
                environment_id: TestDb::DEFAULT_ENVIRONMENT,
                time_zone: None,
                scope_id: scope,
                body: "saved before backup".into(),
                speaker: None,
                occurred_at: None,
                source_tag: None,
                conversation_id: None,
                dedupe_key: None,
            },
            &cancel,
        )
        .unwrap();
    let copy = db.directory().join("copy.db");

    let (trigger_tx, trigger_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let steps = Arc::new(Mutex::new(Vec::new()));
    let recorded_steps = Arc::clone(&steps);
    let reset = ResetAfterBackupStep;
    AFTER_BACKUP_STEP.set(Some(Box::new(move |attempt, progress| {
        assert_eq!(attempt, 1);
        let mut recorded = recorded_steps.lock().unwrap();
        recorded.push(progress.remaining);
        if recorded.len() == 1 {
            assert!(progress.remaining > 0);
            trigger_tx.send(()).unwrap();
            done_rx
                .recv_timeout(BACKUP_SIGNAL_TIMEOUT)
                .expect("save must finish during backup");
        }
    })));

    let after = std::thread::scope(|threads| {
        let shared = &db;
        let writer = threads.spawn(move || {
            trigger_rx
                .recv_timeout(BACKUP_SIGNAL_TIMEOUT)
                .expect("backup must signal its first step before save");
            let saved = shared
                .save(
                    &SaveInput {
                        environment_id: TestDb::DEFAULT_ENVIRONMENT,
                        time_zone: None,
                        scope_id: scope,
                        body: "saved during backup".into(),
                        speaker: None,
                        occurred_at: None,
                        source_tag: None,
                        conversation_id: None,
                        dedupe_key: None,
                    },
                    &Cancel::new(),
                )
                .unwrap();
            done_tx.send(()).unwrap();
            saved
        });
        db.backup(&copy, &cancel).unwrap();
        writer.join().unwrap()
    });
    drop(reset);

    let recorded = steps.lock().unwrap();
    assert!(recorded.len() >= 2, "steps: {recorded:?}");
    assert!(
        recorded.windows(2).all(|pair| pair[0] > pair[1]),
        "remaining pages must strictly decrease without restarting: {recorded:?}"
    );
    assert_eq!(recorded.last().copied(), Some(0));
    assert_eq!(backup_leftovers(&db), 0);

    db.close();
    Core::restore(db.db_path(), &copy).unwrap();
    db.reopen();
    assert!(db.get(scope, before, &cancel).unwrap().is_some());
    assert!(db.get(scope, after, &cancel).unwrap().is_none());
    let integrity = db
        .read(&cancel, |reader| {
            Ok(reader.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))?)
        })
        .unwrap();
    assert_eq!(integrity, "ok");
}

#[test]
fn a_backup_retries_when_a_concurrent_forget_commits_during_copy() {
    let mut db = TestDb::new();
    let cancel = Cancel::new();
    let scope = db.scope("p");
    seed_large_database(&db, scope);
    let kept = db
        .save(
            &SaveInput {
                environment_id: TestDb::DEFAULT_ENVIRONMENT,
                time_zone: None,
                scope_id: scope,
                body: "kept during backup".into(),
                speaker: None,
                occurred_at: None,
                source_tag: None,
                conversation_id: None,
                dedupe_key: None,
            },
            &cancel,
        )
        .unwrap();
    let forgotten = db
        .save(
            &SaveInput {
                environment_id: TestDb::DEFAULT_ENVIRONMENT,
                time_zone: None,
                scope_id: scope,
                body: "forgottenmarker removed during backup".into(),
                speaker: None,
                occurred_at: None,
                source_tag: None,
                conversation_id: None,
                dedupe_key: None,
            },
            &cancel,
        )
        .unwrap();
    let copy = db.directory().join("copy.db");

    let (trigger_tx, trigger_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let attempts = Arc::new(Mutex::new((Vec::new(), Vec::new())));
    let recorded_attempts = Arc::clone(&attempts);
    let reset = ResetAfterBackupStep;
    AFTER_BACKUP_STEP.set(Some(Box::new(move |attempt, progress| {
        let mut recorded = recorded_attempts.lock().unwrap();
        match attempt {
            1 => {
                recorded.0.push(progress.remaining);
                if recorded.0.len() == 1 {
                    assert!(progress.remaining > 0);
                    trigger_tx.send(()).unwrap();
                    done_rx
                        .recv_timeout(BACKUP_SIGNAL_TIMEOUT)
                        .expect("forget must finish during backup");
                }
            }
            2 => recorded.1.push(progress.remaining),
            _ => panic!("unexpected backup attempt {attempt}"),
        }
    })));

    std::thread::scope(|threads| {
        let shared = &db;
        let deleter = threads.spawn(move || {
            trigger_rx
                .recv_timeout(BACKUP_SIGNAL_TIMEOUT)
                .expect("backup must signal its first step before forget");
            assert_eq!(
                shared.forget(scope, &[forgotten], &Cancel::new()).unwrap(),
                [forgotten]
            );
            done_tx.send(()).unwrap();
        });
        db.backup(&copy, &cancel).unwrap();
        deleter.join().unwrap();
    });
    drop(reset);

    let recorded = attempts.lock().unwrap();
    assert!(recorded.0.len() >= 2, "attempt 1 steps: {:?}", recorded.0);
    assert!(recorded.1.len() >= 2, "attempt 2 steps: {:?}", recorded.1);
    for (label, steps) in [("attempt 1", &recorded.0), ("attempt 2", &recorded.1)] {
        assert!(
            steps.windows(2).all(|pair| pair[0] > pair[1]),
            "{label} must strictly decrease: {steps:?}"
        );
        assert_eq!(steps.last().copied(), Some(0), "{label}");
    }
    assert!(!db.truncate_is_pending());
    assert_eq!(backup_leftovers(&db), 0);
    assert!(!contains(&bytes_of(&copy), b"forgottenmarker"));

    db.close();
    Core::restore(db.db_path(), &copy).unwrap();
    db.reopen();
    assert!(db.get(scope, kept, &cancel).unwrap().is_some());
    assert!(db.get(scope, forgotten, &cancel).unwrap().is_none());
    let integrity = db
        .read(&cancel, |reader| {
            Ok(reader.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))?)
        })
        .unwrap();
    assert_eq!(integrity, "ok");
}

#[test]
fn cancelling_during_either_conversation_restores_all_deleted_rows() {
    let db = TestDb::new();
    let scope = db.scope("atomic rebuild");
    let inputs = ["first", "second"].map(|body| {
        let input = db.memory(scope, body);
        let claim = db.claim(scope, body, &[input]);
        let _ = db.topic(scope, body, &[claim]);
        db.mark_extracted(&[input]);
        input
    });
    for stop_after in [1, 2] {
        let cancel = Cancel::new();
        let signal = cancel.clone();
        let mut deletes = 0;
        // Raise the real cancellation flag after SQLite deletes the chosen group's Topic.
        db.db
            .writer_for_foreground(None)
            .unwrap()
            .db
            .update_hook(Some(move |action, _: &str, table: &str, _| {
                if action == rusqlite::hooks::Action::SQLITE_DELETE && table == "topic" {
                    deletes += 1;
                    if deletes == stop_after {
                        signal.cancel();
                    }
                }
            }))
            .unwrap();
        assert!(matches!(
            db.rebuild_conversations(scope, &inputs.map(Into::into), &cancel),
            Err(Error::Cancelled)
        ));
        assert!(cancel.is_cancelled());
        for table in [
            "topic",
            "claim",
            "claim_evidence",
            "topic_member",
            "section",
            "extraction_done",
            "memory_input",
        ] {
            assert_eq!(db.count(table), 2, "{table}, stopped in group {stop_after}");
        }
    }
}
