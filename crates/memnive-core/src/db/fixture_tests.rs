//! Before the first release, regenerate after changing schema.sql:
//! `CARGO_BUILD_JOBS=4 cargo test -p memnive-core --features testing regenerate_v1_fixture -- --ignored`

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

const REGENERATE: &str = "CARGO_BUILD_JOBS=4 cargo test -p memnive-core --features testing regenerate_v1_fixture -- --ignored";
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
    for table in ordinary_tables(db) {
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

// v1 exercises every ordinary table. A future exception needs a reason here.
fn check_coverage(db: &Connection) {
    for table in ordinary_tables(db) {
        assert!(
            db.prepare(&format!("SELECT 1 FROM {} LIMIT 1", identifier(&table)))
                .unwrap()
                .exists([])
                .unwrap(),
            "populate {table} in regenerate_v1_fixture"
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
    let claim = db.claim(scope, "Atlas surveys copper.", &[saved]);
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
    ] {
        db.vector(&target, subject, &[0.6, 0.8]);
    }
    for subject in [
        VectorSubjectId::Memory(other),
        VectorSubjectId::Claim(sample),
        VectorSubjectId::EntityName(team),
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
#[ignore = "regenerates the pre-release v1 migration fixture"]
fn regenerate_v1_fixture() {
    assert_eq!(
        crate::schema::SCHEMA_VERSION,
        1,
        "preserve the v1 fixture after a version bump"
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
    let lab = db.scope_with_id(ScopeId::from_bytes([11; 16]), "project", "lab");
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
    let backup = db.directory().join("v1.db");
    db.backup(&backup, &cancel).unwrap();
    let snapshot = Connection::open_with_flags(&backup, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    check_coverage(&snapshot);
    let dump = fixture_dump(&snapshot);
    drop(snapshot);
    let dir = fixtures();
    fs::create_dir_all(&dir).unwrap();
    fs::copy(backup, dir.join("v1.db")).unwrap();
    fs::write(dir.join("v1.txt"), dump).unwrap();
}

#[test]
fn v1_fixture_matches_and_opens() {
    let stored = fixtures().join("v1.db");
    let temp = TestDb::new();
    let copy = temp.directory().join("v1.db");
    for suffix in ["-wal", "-shm"] {
        assert!(
            !super::open::beside(&stored, suffix).try_exists().unwrap(),
            "v1.db{suffix} accompanies the fixture"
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
        fs::read_to_string(fixtures().join("v1.txt")).unwrap()
    );
    check_coverage(&snapshot);
    let covered = ordinary_tables(&snapshot);
    drop(snapshot);

    // Opening starts the sweeper and changes journal mode. Restore from the untouched copy first.
    Core::restore(temp.directory().join("restored.db"), &copy).unwrap_or_else(|e| {
        panic!("restore v1 fixture: {e}; regenerate before release with {REGENERATE}")
    });
    Core::open(&copy).unwrap_or_else(|e| {
        panic!("open v1 fixture: {e}; regenerate before release with {REGENERATE}")
    });
    let current = temp
        .read(&Cancel::new(), |r| Ok(ordinary_tables(r)))
        .unwrap();
    assert_eq!(
        covered, current,
        "populate added tables and regenerate with {REGENERATE}"
    );
}
