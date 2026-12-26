use super::*;
use rusqlite::StatementStatus::VmStep;

fn populate(db: &TestDb, scope: ScopeId, group: Option<ConversationId>, count: i64) {
    db.write(&Cancel::new(), |writer| {
        writer.execute(
            "WITH RECURSIVE times(t) AS (
                 VALUES (1) UNION ALL SELECT t + 1 FROM times WHERE t < ?1
             )
             INSERT INTO memory_input(input_id, scope_id, conversation_id, environment_id,
                                      saved_at, occurred_at, saved_time_zone, body)
             SELECT randomblob(16), ?2, ?3, ?4, ?5, 1, 'UTC', 'utterance' FROM times",
            params![
                count,
                scope,
                group,
                TestDb::DEFAULT_ENVIRONMENT,
                writer.now()
            ],
        )?;
        Ok(())
    })
    .unwrap();
}

#[test]
fn ungrouped_scope_skips_the_time_index() {
    fn steps(count: i64) -> i32 {
        let db = TestDb::new();
        let scope = db.global_scope();
        populate(&db, scope, None, count);
        let input = RecentConversationsInput {
            scope_ids: vec![scope],
            ..Default::default()
        };
        let cancel = Cancel::new();
        assert!(
            db.recent_conversations(&input, &cancel)
                .unwrap()
                .conversations
                .is_empty()
        );
        db.read(&cancel, |reader| {
            assert_eq!(
                reader.prepare_cached(LAST_MEMORIES_SQL)?.get_status(VmStep),
                0
            );
            Ok(reader
                .prepare_cached(HAS_CONVERSATION_SQL)?
                .get_status(VmStep))
        })
        .unwrap()
    }
    let small = steps(1000);
    let large = steps(2000);
    assert!(small > 0 && large < small * 3 / 2, "{small} -> {large}");
}

#[test]
fn paging_through_a_timestamp_tie_takes_linear_work() {
    fn steps(count: i64) -> i32 {
        let db = TestDb::new();
        let scope = db.global_scope();
        populate(&db, scope, Some(ConversationId::random()), count);
        let known_at = db.last_write_at();
        db.read(&Cancel::new(), |reader| {
            let mut input = ConversationContextInput {
                scope_id: scope,
                input_id: reader.query_row(
                    "SELECT input_id FROM memory_input ORDER BY row_id DESC LIMIT 1",
                    [],
                    |row| row.get(0),
                )?,
                before: 50,
                after: 0,
                known_at: Some(known_at),
            };
            let mut seen = 1;
            loop {
                let context = read_context(reader, &input, known_at)?.unwrap();
                seen += context.anchor as i64;
                if !context.more_before {
                    break;
                }
                assert_eq!(context.anchor, 50);
                input.input_id = context.memories[0].attributes.input_id;
            }
            assert_eq!(seen, count);
            let mut total = 0;
            for side in [Side::Before, Side::After] {
                for range in [TimeRange::Same, TimeRange::Other] {
                    total += reader.prepare_cached(&side.sql(range))?.get_status(VmStep);
                }
            }
            Ok(total)
        })
        .unwrap()
    }
    let small = steps(1000);
    let large = steps(2000);
    assert!(small > 0 && large < 3 * small, "{small} -> {large}");
}

#[test]
fn recent_candidates_scan_a_future_tail_only_once() {
    fn steps(n: i64, tied: bool) -> i32 {
        let db = TestDb::new();
        let scope = db.global_scope();
        let group = ConversationId::random();
        let cancel = Cancel::new();
        db.write(&cancel, |writer| {
            writer.execute(
                "WITH RECURSIVE times(t) AS (
                     VALUES (1) UNION ALL SELECT t + 1 FROM times WHERE t < 2 * ?1
                 )
                 INSERT INTO memory_input(input_id, scope_id, conversation_id, environment_id,
                                          saved_at, occurred_at, saved_time_zone, body)
                 SELECT randomblob(16), ?2, ?3, ?4, t, CASE WHEN ?5 AND t <= ?1 THEN 1 END,
                        'UTC', 'utterance' FROM times",
                params![n, scope, group, TestDb::DEFAULT_ENVIRONMENT, tied],
            )?;
            Ok(())
        })
        .unwrap();

        db.read(&cancel, |reader| {
            let mut statement = reader.prepare(LAST_MEMORIES_SQL)?;
            let mut rows = statement.query(params![scope, n, None::<String>, 2])?;
            assert_eq!(rows.next()?.unwrap().get::<_, i64>(2)?, n);
            assert!(rows.next()?.is_none());
            drop(rows);
            Ok(statement.get_status(VmStep))
        })
        .unwrap()
    }

    // Doubling both halves takes about twice the work, or four times if
    // each visible row scans the entire invisible tail.
    for tied in [false, true] {
        let small = steps(128, tied);
        let large = steps(256, tied);
        assert!(large < 3 * small, "tied={tied}: {small} -> {large}");
    }
}

#[test]
fn conversation_access_paths_seek_in_requested_scopes_and_conversations() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let environments = serde_json::json!([TestDb::DEFAULT_ENVIRONMENT.to_string()]).to_string();
    for (sql, bindings, prefix) in [
        (
            LAST_MEMORIES_SQL,
            params![scope, 100, environments, 10],
            "scope_id=?",
        ),
        (
            LAST_MEMORIES_AT_SQL,
            params![scope, 100, environments, 10, 1, 2],
            "scope_id=? AND <expr>=? AND row_id<?",
        ),
        (
            LAST_MEMORIES_BEFORE_SQL,
            params![scope, 100, environments, 10, 1],
            "scope_id=? AND <expr><?",
        ),
        (
            RECENT_STATS_SQL,
            params![scope, ConversationId::random(), 100, environments],
            "",
        ),
    ] {
        let paths = explain(&db, sql, bindings);
        if !prefix.is_empty() {
            assert!(
                paths
                    .iter()
                    .any(|p| p.contains(&format!("memory_input_by_time ({prefix}"))),
                "{paths:?}"
            );
        }
        assert!(
            paths
                .iter()
                .any(|p| p
                    .contains("memory_input_by_conversation (scope_id=? AND conversation_id=?")),
            "{paths:?}"
        );
        assert!(
            !paths
                .iter()
                .any(|p| p.starts_with("SCAN memory_input") || p.contains("TEMP B-TREE")),
            "{paths:?}"
        );
    }
}

fn explain(db: &TestDb, sql: &str, bindings: &[&dyn rusqlite::ToSql]) -> Vec<String> {
    db.read(&Cancel::new(), |reader| {
        let mut statement = reader.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
        Ok(statement
            .query_map(bindings, |row| row.get::<_, String>(3))?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    })
    .unwrap()
}

#[test]
fn conversation_probe_and_context_ranges_seek_without_sorting() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let paths = explain(&db, HAS_CONVERSATION_SQL, params![scope]);
    assert!(paths.iter().any(|path| path.contains(
        "SEARCH memory_input USING COVERING INDEX memory_input_by_conversation (scope_id=? AND conversation_id>?"
    )), "{paths:?}");
    assert!(!paths.iter().any(|path| path.contains("SCAN")), "{paths:?}");

    let group = ConversationId::random();
    let same = params![scope, group, 100, 10, 1, 2];
    let other = params![scope, group, 100, 10, 2];
    for (side, range, bindings, bound) in [
        (Side::Before, TimeRange::Same, same, "<expr>=? AND row_id<?"),
        (Side::After, TimeRange::Same, same, "<expr>=? AND row_id>?"),
        (Side::Before, TimeRange::Other, other, "<expr><?"),
        (Side::After, TimeRange::Other, other, "<expr>>?"),
    ] {
        let paths = explain(&db, &side.sql(range), bindings);
        let seek =
            format!("memory_input_by_conversation (scope_id=? AND conversation_id=? AND {bound}");
        assert!(
            paths
                .iter()
                .any(|path| path.starts_with("SEARCH ") && path.contains(&seek)),
            "{paths:?}"
        );
        assert!(
            !paths
                .iter()
                .any(|path| path.contains("SCAN") || path.contains("TEMP B-TREE")),
            "{paths:?}"
        );
    }
}
