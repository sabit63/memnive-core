//! Before releasing v2, regenerate after changing schema.sql:
//! `CARGO_BUILD_JOBS=4 cargo test -p memnive-core --features testing regenerate_v2_fixture -- --ignored`

use crate::testing::{TestClaim, TestDb, TestMemory};
use crate::{
    AliasKind, BeginLlmBatch, Cancel, ClaimId, CompleteLlmOutcome, ContentsWorkKind,
    ConversationId, Core, EnvironmentInfo, FailLlmOutcome, FailedTargets, GeneratorId, InputId,
    LeaseLlmRequests, LeasedLlmRequest, LlmCallResult, LlmUsageRecord, LlmWorkQuery, SaveInput,
    ScopeAlias, ScopeId, ScopePathsUpdate, ScopeUpdate, SubmissionId, TargetId, TimeAxis,
    TimeBound, VectorSubjectId, VectorTarget,
};
use rusqlite::{Connection, OpenFlags, params};
use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};

const REGENERATE: &str = "CARGO_BUILD_JOBS=4 cargo test -p memnive-core --features testing regenerate_v2_fixture -- --ignored";
const DAY: i64 = 86_400_000;
const EPOCH: i64 = 1_735_689_600_000; // 2025-01-01 00:00 UTC

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn ordinary_tables(db: &Connection) -> Vec<String> {
    db.prepare(
        "SELECT name FROM pragma_table_list WHERE schema='main' AND type='table'
                AND name NOT GLOB 'sqlite_*' ORDER BY name",
    )
    .unwrap()
    .query_map([], |r| r.get(0))
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

fn identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn fixture_dump(db: &Connection) -> String {
    dump_tables(db, ordinary_tables(db))
}

fn dump_tables(db: &Connection, tables: Vec<String>) -> String {
    let mut dump = String::new();
    for (name, sql) in [
        ("application_id", "PRAGMA application_id"),
        ("user_version", "PRAGMA user_version"),
        (
            "core_state.rules_version",
            "SELECT rules_version FROM core_state WHERE id=1",
        ),
    ] {
        let value: i64 = db.query_row(sql, [], |r| r.get(0)).unwrap();
        writeln!(dump, "{name} = {value}").unwrap();
    }
    for table in tables {
        let columns: Vec<(String, i64)> = db
            .prepare("SELECT name, pk FROM pragma_table_info(?) ORDER BY cid")
            .unwrap()
            .query_map([&table], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let mut key: Vec<_> = columns.iter().filter(|(_, pk)| *pk > 0).collect();
        key.sort_by_key(|(_, pk)| *pk);
        let order = if key.is_empty() {
            "rowid".into()
        } else {
            key.iter()
                .map(|(name, _)| identifier(name))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let names = columns
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>();
        writeln!(dump, "\n[{table}]\n{}", names.join("\t")).unwrap();
        // SQLite's quote() distinguishes text, decimal numbers, X'...' blobs and NULL.
        let values = names
            .iter()
            .map(|name| format!("quote({})", identifier(name)))
            .collect::<Vec<_>>()
            .join(", ");
        let mut statement = db
            .prepare(&format!(
                "SELECT {values} FROM {} ORDER BY {order}",
                identifier(&table)
            ))
            .unwrap();
        let mut rows = statement.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            let cells = (0..columns.len())
                .map(|i| row.get::<_, String>(i).unwrap())
                .collect::<Vec<_>>();
            writeln!(dump, "{}", cells.join("\t")).unwrap();
        }
    }
    for table in ["memory_fts", "knowledge_fts"] {
        let mut stmt = db
            .prepare(&format!(
                "SELECT rowid FROM {table} WHERE {table} MATCH ? ORDER BY rowid"
            ))
            .unwrap();
        for term in ["atlas", "copper"] {
            let ids = stmt
                .query_map([term], |r| r.get::<_, i64>(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            assert!(!ids.is_empty(), "{table} has no match for {term}");
            writeln!(dump, "{table} MATCH {term} = {ids:?}").unwrap();
        }
    }
    dump
}

// v2 exercises every ordinary table. A future exception needs a reason here.
fn check_coverage(db: &Connection) {
    for table in ordinary_tables(db) {
        assert!(
            db.prepare(&format!("SELECT 1 FROM {} LIMIT 1", identifier(&table)))
                .unwrap()
                .exists([])
                .unwrap(),
            "populate {table} in regenerate_v2_fixture"
        );
    }
}

fn seed_knowledge(db: &TestDb, scope: ScopeId) {
    let cancel = Cancel::new();
    let saved = db
        .save(
            &SaveInput {
                scope_id: scope,
                environment_id: TestDb::DEFAULT_ENVIRONMENT,
                time_zone: Some("UTC".into()),
                speaker: Some("Ari".into()),
                body: "Atlas surveys copper deposits.".into(),
                occurred_at: Some(EPOCH),
                source_tag: Some("field notes".into()),
                conversation_id: Some(ConversationId::from_bytes([2; 16])),
                dedupe_key: Some(b"survey-01".to_vec()),
            },
            &cancel,
        )
        .unwrap();
    let other = db.memory(scope, "Copper samples arrived.");
    db.mark_extracted(&[saved, other]);
    let claim = db.claim(scope, "Atlas (Surveyors, AT) surveys copper.", &[saved]);
    let sample = db.claim(scope, "Copper samples arrived.", &[other]);
    db.claim_time(claim, TimeAxis::ValidTo, &TimeBound::Unbounded);
    db.claim_time(
        claim,
        TimeAxis::OccurredFrom,
        &TimeBound::Absolute {
            value: "2025-01-01".into(),
            basis: 0,
            resolved_at: Some(EPOCH),
        },
    );
    db.claim_time(
        claim,
        TimeAxis::OccurredTo,
        &TimeBound::Relative {
            basis: 0,
            offset_days: 1,
            resolved_at: Some(EPOCH + DAY),
        },
    );
    let _ = db.topic(scope, "Copper survey", &[claim]);
    let atlas = db.entity(scope, "Atlas", Some("Field team"), &[(claim, true)]);
    let team = db.entity(scope, "Atlas", None, &[(sample, false)]);
    let alias = db.entity_alias(atlas, "Surveyors");
    let failed_alias = db.entity_alias(atlas, "AT");
    db.rename_profile(atlas, "Atlas team");
    db.join_profile(team, atlas);
    db.reopen_entity_judgments(scope, FailedTargets::Keep, &cancel)
        .unwrap();

    let target = VectorTarget {
        id: TargetId::from_bytes([3; 32]),
        dimensions: 2,
        max_chars: 128,
    };
    for subject in [
        VectorSubjectId::Memory(saved),
        VectorSubjectId::Claim(claim),
        VectorSubjectId::EntityName(atlas),
        VectorSubjectId::EntityAlias(alias),
    ] {
        db.vector(&target, subject, &[0.6, 0.8]);
    }
    for subject in [
        VectorSubjectId::Memory(other),
        VectorSubjectId::Claim(sample),
        VectorSubjectId::EntityName(team),
        VectorSubjectId::EntityAlias(failed_alias),
    ] {
        db.mark_vector_failed(&target, subject, &cancel).unwrap();
    }
}

fn lease(db: &TestDb, scope: ScopeId, query: LlmWorkQuery, batch: bool) -> LeasedLlmRequest {
    let spec = LeaseLlmRequests {
        query,
        scope_ids: &[scope],
        batch,
        input_limit_bytes: 32_768,
        generator_id: GeneratorId::from_bytes([4; 32]),
        limit: 1,
        ttl_ms: DAY,
        plan_ready_before: None,
        contents_kind: ContentsWorkKind::All,
    };
    db.lease_llm_requests(&spec, &Cancel::new())
        .unwrap()
        .requests
        .pop()
        .expect("one fixture request")
}

fn seed_draft(db: &TestDb, scope: ScopeId) {
    let cancel = Cancel::new();
    let _ = db.memory_with(&TestMemory {
        conversation_id: Some(ConversationId::from_bytes([12; 16])),
        ..TestMemory::new(scope, "Atlas ordered a compass.")
    });
    let plan = lease(db, scope, LlmWorkQuery::Plan, false);
    let reply = r#"{"claims":[{"id":"c1","text":"Atlas ordered a compass.","position":"performed",
        "validTime":{"from":{"kind":"unknown"},"to":{"kind":"unknown"}},
        "occurredTime":null,"memoryIds":["m1"]}]}"#;
    assert_eq!(
        db.complete_llm_request(plan.request_id, reply, None, &cancel)
            .unwrap(),
        CompleteLlmOutcome::Saved
    );
    db.record_llm_usage(
        &LlmUsageRecord {
            batch: plan.batch,
            call_id: plan.call_id,
            stage: plan.stage,
            scope_id: scope,
            target_key: plan.target_key,
            provider_id: "local".into(),
            model_id: "fixture".into(),
            started_at: EPOCH + 100,
            duration_ms: 8,
            result: LlmCallResult::Completed,
            input_tokens: Some(70),
            output_tokens: Some(24),
            cached_input_tokens: Some(10),
            reasoning_output_tokens: Some(2),
        },
        &cancel,
    )
    .unwrap();
    // Preparing contents splits the draft Claims into chunks. Release it for a later worker.
    let contents = lease(db, scope, LlmWorkQuery::Contents, false);
    assert!(db.cancel_llm_request(contents.request_id, &cancel).unwrap());
}

fn seed_requests(db: &TestDb, scope: ScopeId) {
    let cancel = Cancel::new();
    // The persisted fingerprints include scope, Claim and evidence IDs.
    let group = ConversationId::from_bytes([5; 16]);
    let kept = db.memory_with_id(
        InputId::from_bytes([6; 16]),
        &TestMemory {
            conversation_id: Some(group),
            ..TestMemory::new(scope, "Atlas retained this sample.")
        },
    );
    let removed = db.memory_with(&TestMemory {
        conversation_id: Some(group),
        ..TestMemory::new(scope, "Discarded sample.")
    });
    db.mark_extracted(&[kept, removed]);
    let _ = db.claim_with_id(
        ClaimId::from_bytes([7; 16]),
        &TestClaim::new(scope, "Retained sample.", &[kept]),
    );
    let _ = db.claim(scope, "Discarded sample.", &[removed]);
    db.forget(scope, &[removed], &cancel).unwrap();
    let repair = lease(db, scope, LlmWorkQuery::Contents, false);
    assert_eq!(
        db.fail_llm_request(repair.request_id, Some(2), &cancel)
            .unwrap(),
        FailLlmOutcome::Released
    );
    let _ = lease(db, scope, LlmWorkQuery::Contents, false);

    let _ = db.memory_with_id(
        InputId::from_bytes([8; 16]),
        &TestMemory::new(scope, "Unreadable note."),
    );
    let rejected = lease(db, scope, LlmWorkQuery::Plan, false);
    assert_eq!(
        db.fail_llm_request(rejected.request_id, Some(1), &cancel)
            .unwrap(),
        FailLlmOutcome::MarkedFailed
    );

    let _ = db.memory_with_id(
        InputId::from_bytes([9; 16]),
        &TestMemory::new(scope, "Copper analysis pending."),
    );
    let pending = lease(db, scope, LlmWorkQuery::Plan, true);
    let submission = SubmissionId::from_bytes([10; 16]);
    assert_eq!(
        db.begin_llm_batch(
            &BeginLlmBatch {
                submission_id: submission,
                provider_id: "local",
                model_id: "fixture",
                request_ids: &[pending.request_id],
                started_at: EPOCH + 200,
                expires_at: EPOCH + 200 + DAY,
            },
            &cancel
        )
        .unwrap(),
        [pending.request_id]
    );
    assert!(
        db.record_llm_batch_submitted(submission, b"fixture-receipt", &cancel)
            .unwrap()
    );

    // Lease TTLs use the wall clock independently of the injected record clock.
    // Freeze the real leases only after the last operation that can expire them.
    db.write(&cancel, |w| {
        assert_eq!(
            w.execute(
                "UPDATE llm_request SET created_at=?1, expires_at=?1+?2 WHERE status='active'",
                params![EPOCH + 200, DAY]
            )?,
            2
        );
        Ok(())
    })
    .unwrap();
}

#[test]
#[ignore = "regenerates the pre-release v2 migration fixture"]
fn regenerate_v2_fixture() {
    assert_eq!(
        crate::schema::SCHEMA_VERSION,
        2,
        "preserve the v2 fixture after a version bump"
    );
    let mut db = TestDb::with_clock(|| EPOCH);
    db.stop_scope_sweeper();
    let cancel = Cancel::new();
    db.register_environment(
        TestDb::DEFAULT_ENVIRONMENT,
        &EnvironmentInfo {
            name: "default".into(),
            os: "test".into(),
            os_version: "2".into(),
        },
        &cancel,
    )
    .unwrap();
    let global = db.global_scope();
    let survey = db.scope("survey");
    let lab = db.scope_with_id(ScopeId::from_bytes([11; 16]), "lab");
    for (scope, name) in [(global, "global"), (survey, "survey"), (lab, "lab")] {
        db.update_scope(
            scope,
            &ScopeUpdate {
                aliases: Some(vec![ScopeAlias {
                    kind: AliasKind::DisplayName,
                    value: name.into(),
                }]),
                paths: Some(ScopePathsUpdate {
                    environment_id: TestDb::DEFAULT_ENVIRONMENT,
                    paths: vec![format!("/fixture/{name}")],
                }),
                ..ScopeUpdate::default()
            },
            &cancel,
        )
        .unwrap();
    }
    seed_knowledge(&db, survey);
    seed_draft(&db, survey);
    let _ = db.memory(global, "Superseded field note.");
    assert_eq!(db.clear_scope(global, &cancel).unwrap(), 1);
    seed_requests(&db, lab);

    // Core::backup requires a new path. Finish and check the backup before replacing the fixture.
    let backup = db.directory().join("v2.db");
    db.backup(&backup, &cancel).unwrap();
    let snapshot = Connection::open_with_flags(&backup, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    check_coverage(&snapshot);
    let dump = fixture_dump(&snapshot);
    drop(snapshot);
    let dir = fixtures();
    fs::create_dir_all(&dir).unwrap();
    fs::copy(backup, dir.join("v2.db")).unwrap();
    fs::write(dir.join("v2.txt"), dump).unwrap();
}

#[test]
fn v2_fixture_matches_and_opens() {
    let stored = fixtures().join("v2.db");
    let temp = TestDb::new();
    let copy = temp.directory().join("v2.db");
    for suffix in ["-wal", "-shm"] {
        assert!(
            !super::open::beside(&stored, suffix).try_exists().unwrap(),
            "v2.db{suffix} accompanies the fixture"
        );
    }
    fs::copy(stored, &copy).unwrap();
    let snapshot = Connection::open_with_flags(&copy, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let mode: String = snapshot
        .pragma_query_value(None, "journal_mode", |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "delete");
    assert_eq!(
        fixture_dump(&snapshot),
        fs::read_to_string(fixtures().join("v2.txt")).unwrap()
    );
    check_coverage(&snapshot);
    let covered = ordinary_tables(&snapshot);
    drop(snapshot);

    // Opening starts the sweeper and changes journal mode. Restore from the untouched copy first.
    Core::restore(temp.directory().join("restored.db"), &copy).unwrap_or_else(|e| {
        panic!("restore v2 fixture: {e}; regenerate before release with {REGENERATE}")
    });
    Core::open(&copy).unwrap_or_else(|e| {
        panic!("open v2 fixture: {e}; regenerate before release with {REGENERATE}")
    });
    let current = temp
        .read(&Cancel::new(), |r| Ok(ordinary_tables(r)))
        .unwrap();
    assert_eq!(
        covered, current,
        "populate added tables and regenerate with {REGENERATE}"
    );
}

#[test]
fn v1_fixture_migrates_without_changing_existing_rows_or_fts() {
    let temp = TestDb::new();
    let copy = temp.directory().join("v1.db");
    let stored = fixtures().join("v1.db");
    for suffix in ["-wal", "-shm"] {
        assert!(!super::open::beside(&stored, suffix).try_exists().unwrap());
    }
    fs::copy(&stored, &copy).unwrap();
    let mut db = Connection::open(&copy).unwrap();
    let dump = fs::read_to_string(fixtures().join("v1.txt")).unwrap();
    assert_eq!(fixture_dump(&db), dump);
    check_coverage(&db);
    let tables = ordinary_tables(&db);
    let restore_id = |db: &Connection| {
        db.query_row("SELECT quote(restore_id) FROM core_state", [], |r| {
            r.get::<_, String>(0)
        })
        .unwrap()
    };
    let original_id = restore_id(&db);

    // Inspect both paths before the sweeper can remove the fixture's hidden Scope.
    let restored = temp.directory().join("restored.db");
    Core::restore(&restored, &copy).unwrap();
    assert_eq!(fs::read(&copy).unwrap(), fs::read(&stored).unwrap());
    let restored = Connection::open(restored).unwrap();
    assert_ne!(restore_id(&restored), original_id);
    super::open::ensure_schema(&mut db).unwrap();
    assert_eq!(restore_id(&db), original_id);
    let current = temp
        .read(&Cancel::new(), |r| Ok(super::open::schema_rows(r)?))
        .unwrap();
    for migrated in [&db, &restored] {
        assert_eq!(super::open::schema_rows(migrated).unwrap(), current);
        assert_eq!(
            dump_tables(migrated, tables.clone()).replace(&restore_id(migrated), &original_id),
            dump.replacen("user_version = 1", "user_version = 2", 1),
        );
        for table in [
            "entity_alias",
            "entity_alias_vector",
            "entity_alias_vector_failure",
        ] {
            assert!(
                !migrated
                    .prepare(&format!("SELECT 1 FROM {table}"))
                    .unwrap()
                    .exists([])
                    .unwrap()
            );
        }
    }
}

#[test]
fn migrating_v1_preserves_the_sequence_of_empty_knowledge_text() {
    let temp = TestDb::new();
    let copy = temp.directory().join("v1.db");
    fs::copy(fixtures().join("v1.db"), &copy).unwrap();
    let mut db = Connection::open(copy).unwrap();
    db.execute_batch(
        "DELETE FROM knowledge_fts;
         DELETE FROM knowledge_text;
         UPDATE sqlite_sequence SET seq = 999 WHERE name = 'knowledge_text';",
    )
    .unwrap();

    super::open::ensure_schema(&mut db).unwrap();
    let seq: i64 = db
        .query_row(
            "SELECT seq FROM sqlite_sequence WHERE name = 'knowledge_text'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(seq, 999);
    db.execute(
        "INSERT INTO knowledge_text(kind, record_row_id) VALUES ('entity_alias', 1)",
        [],
    )
    .unwrap();
    assert_eq!(db.last_insert_rowid(), 1000);
}

#[test]
fn migrating_v1_in_wal_mode_preserves_database_integrity() {
    let temp = TestDb::new();
    let copy = temp.directory().join("v1.db");
    fs::copy(fixtures().join("v1.db"), &copy).unwrap();
    let mut db = Connection::open(copy).unwrap();
    let mode: String = db
        .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "wal");

    super::open::ensure_schema(&mut db).unwrap();
    let version: i64 = db
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 2);
    let integrity: String = db
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
    assert!(
        !db.prepare("PRAGMA foreign_key_check")
            .unwrap()
            .exists([])
            .unwrap()
    );
}

#[test]
fn opening_v1_preserves_deleted_row_numbers_and_supports_alias_search_and_forget() {
    let mut db = TestDb::new();
    db.close();
    fs::copy(fixtures().join("v1.db"), db.db_path()).unwrap();
    Connection::open(db.db_path())
        .unwrap()
        .execute(
            "UPDATE sqlite_sequence SET seq = 999 WHERE name = 'knowledge_text'",
            [],
        )
        .unwrap();
    db.reopen();
    assert_eq!(db.query_i64("PRAGMA user_version"), 2);
    let cancel = Cancel::new();
    let (scope, entity, input) = db.read(&cancel, |r| {
        Ok(r.query_row(
            "SELECT e.scope_id, e.entity_id, m.input_id FROM entity e
             JOIN entity_claim ec ON ec.entity_row_id = e.row_id
             JOIN claim_evidence ce ON ce.claim_row_id = ec.claim_row_id
             JOIN memory_input m ON m.row_id = ce.input_row_id WHERE e.name = 'Atlas' AND ec.is_target",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        )?)
    }).unwrap();
    let _ = db.entity_alias(entity, "Pathfinder");
    assert_eq!(
        db.query_i64("SELECT row_id FROM knowledge_text WHERE kind = 'entity_alias'"),
        1000
    );
    db.reopen();
    let search = crate::SearchInput {
        scope_ids: vec![scope],
        query: "Pathfinder".into(),
        scope: crate::SearchScope {
            kinds: vec![crate::RecordKind::Entity],
            ..Default::default()
        },
        ..Default::default()
    };
    assert_eq!(db.search(&search, None, &cancel).unwrap().hits.len(), 1);
    db.forget(scope, &[input], &cancel).unwrap();
    assert!(db.search(&search, None, &cancel).unwrap().hits.is_empty());
    assert_eq!(db.count("entity_alias"), 0);
}

#[test]
fn v1_validation_precedes_any_migration_write() {
    let temp = TestDb::new();
    for (i, sql) in [
        "PRAGMA application_id = 0",
        "CREATE TABLE unexpected(x INTEGER)",
        "UPDATE core_state SET rules_version = rules_version + 1",
        "UPDATE knowledge_fts_config SET v = 0 WHERE k = 'secure-delete'",
    ]
    .iter()
    .enumerate()
    {
        let copy = temp.directory().join(format!("invalid-{i}.db"));
        fs::copy(fixtures().join("v1.db"), &copy).unwrap();
        Connection::open(&copy).unwrap().execute_batch(sql).unwrap();
        let before = fs::read(&copy).unwrap();
        assert!(Core::open(&copy).is_err(), "{sql}");
        assert!(
            Core::restore(temp.directory().join("restored.db"), &copy).is_err(),
            "{sql}"
        );
        assert_eq!(fs::read(&copy).unwrap(), before, "{sql}");
    }
}
