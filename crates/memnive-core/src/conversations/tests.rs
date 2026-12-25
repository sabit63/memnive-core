use super::*;
use crate::testing::{TestDb, TestMemory};
use crate::{Error, FindInput, FindRecord};

fn utterance(
    db: &TestDb,
    scope: ScopeId,
    conversation_id: Option<ConversationId>,
    at: Option<i64>,
    body: &str,
) -> InputId {
    db.memory_with(&TestMemory {
        conversation_id,
        occurred_at: at,
        ..TestMemory::new(scope, body)
    })
}

#[test]
fn recent_conversations_count_and_order_only_visible_utterances_in_scope() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let other = db.scope("other");
    let group = ConversationId::random();
    let group2 = ConversationId::random();
    let cancel = Cancel::new();
    let text = "界".repeat(1_010);
    let last = utterance(&db, scope, Some(group), None, "saved time");
    let at = db
        .get(scope, last, &cancel)
        .unwrap()
        .unwrap()
        .attributes
        .saved_at;
    let singleton = utterance(&db, other, Some(group), Some(at), "other Scope");
    let first = utterance(&db, scope, Some(group), Some(0), &text);
    let earliest = utterance(&db, scope, Some(group2), Some(0), "earlier row");
    let tie = utterance(&db, scope, Some(group2), Some(0), "later row");
    utterance(
        &db,
        db.scope("excluded"),
        Some(group),
        Some(i64::MAX),
        "unread Scope",
    );
    let _ = db.memory(scope, "ungrouped");
    let known_at = db.query_i64("SELECT last_write_at FROM core_state");
    let future = utterance(&db, scope, Some(group2), Some(at + 1), "saved later");

    let mut input = RecentConversationsInput {
        scope_ids: vec![scope, other, scope],
        environment_ids: None,
        known_at: Some(known_at),
        limit: None,
        after: None,
    };
    let output = db.recent_conversations(&input, &cancel).unwrap();
    assert_eq!(output.known_at, known_at);
    let summaries: Vec<_> = output
        .conversations
        .iter()
        .map(|c| {
            (
                c.scope_id,
                c.conversation_id,
                c.memories,
                c.first.attributes.input_id,
                c.last.attributes.input_id,
            )
        })
        .collect();
    assert_eq!(
        summaries,
        [
            (other, group, 1, singleton, singleton),
            (scope, group, 2, first, last),
            (scope, group2, 2, earliest, tie),
        ]
    );
    let page = db
        .find(
            &FindInput {
                scope_ids: vec![scope],
                ..Default::default()
            },
            &cancel,
        )
        .unwrap();
    let find_hit = page
        .hits
        .iter()
        .find(|h| matches!(&h.record, FindRecord::Memory(a) if a.input_id == first))
        .unwrap();
    assert_eq!(
        output.conversations[1].first.excerpt.text,
        text.chars().take(150).collect::<String>()
    );
    assert_eq!(
        find_hit.excerpt.text,
        text.chars().take(1_000).collect::<String>()
    );
    assert_eq!(
        output.conversations[1].first.attributes.conversation_id,
        Some(group)
    );
    input.scope_ids = vec![scope];
    input.known_at = Some(i64::MAX);
    input.limit = Some(1);
    let output = db.recent_conversations(&input, &cancel).unwrap();
    assert_eq!(
        output.known_at,
        db.query_i64("SELECT last_write_at FROM core_state")
    );
    assert_eq!(output.conversations.len(), 1);
    assert_eq!(output.conversations[0].last.attributes.input_id, future);
    assert_eq!(output.conversations[0].memories, 3);
}

#[test]
fn recent_pages_keep_the_last_visible_row_across_scopes_and_timestamp_ties() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let other = db.scope("other");
    let cancel = Cancel::new();
    let shared = ConversationId::random();
    let oldest = ConversationId::random();
    let newest = ConversationId::random();
    let first = utterance(&db, scope, Some(oldest), Some(0), "first");
    let last = utterance(&db, scope, Some(oldest), Some(1), "last");
    utterance(&db, scope, Some(newest), Some(0), "already paged");
    let saved = utterance(&db, scope, Some(shared), None, "use save time");
    let at = db.last_write_at();
    let tied = utterance(
        &db,
        other,
        Some(shared),
        Some(at),
        "same ID in another Scope",
    );
    let latest = utterance(&db, scope, Some(newest), Some(i64::MAX), "latest");
    utterance(&db, other, None, Some(at), "ungrouped");
    let _ = db.memory_with(&TestMemory {
        conversation_id: Some(ConversationId::random()),
        environment_id: db.environment("excluded"),
        occurred_at: Some(at),
        ..TestMemory::new(scope, "excluded")
    });
    let mut input = RecentConversationsInput {
        scope_ids: vec![scope, other, scope],
        environment_ids: Some(vec![TestDb::DEFAULT_ENVIRONMENT]),
        limit: Some(2),
        ..Default::default()
    };
    let page = db.recent_conversations(&input, &cancel).unwrap();
    assert_eq!(page.conversations.len(), 2);
    assert_eq!(page.conversations[0].last.attributes.input_id, latest);
    assert_eq!(page.conversations[1].last.attributes.input_id, tied);
    let (time, row_id) = page.next.unwrap().to_parts();
    assert_eq!(time, at);
    input.after = Some(RecentConversationPosition::from_parts(time, row_id));
    input.known_at = Some(page.known_at);

    // Neither a newer endpoint nor a backdated save may change the remaining page.
    utterance(&db, scope, Some(shared), Some(at + 1), "saved later");
    utterance(&db, scope, Some(oldest), Some(0), "backdated");
    utterance(
        &db,
        other,
        Some(ConversationId::random()),
        Some(1),
        "new group",
    );
    let end = db.recent_conversations(&input, &cancel).unwrap();
    assert_eq!(end.known_at, page.known_at);
    assert_eq!(end.next, None);
    assert_eq!(end.conversations.len(), 2);
    assert_eq!(end.conversations[0].last.attributes.input_id, saved);
    assert_eq!(end.conversations[1].first.attributes.input_id, first);
    assert_eq!(end.conversations[1].last.attributes.input_id, last);
    assert_eq!(end.conversations[1].memories, 2);
}

#[test]
fn recent_pages_resume_within_a_scope_until_the_last_partial_page() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let cancel = Cancel::new();
    let mut expected = Vec::new();
    for _ in 0..5 {
        expected.push(utterance(
            &db,
            scope,
            Some(ConversationId::random()),
            Some(0),
            "tie",
        ));
    }
    expected.reverse();
    let mut input = RecentConversationsInput {
        scope_ids: vec![scope],
        known_at: Some(db.last_write_at()),
        limit: Some(2),
        ..Default::default()
    };
    for chunk in expected.chunks(2) {
        let page = db.recent_conversations(&input, &cancel).unwrap();
        let ids: Vec<_> = page
            .conversations
            .iter()
            .map(|c| c.last.attributes.input_id)
            .collect();
        assert_eq!(ids, chunk);
        assert_eq!(page.next.is_some(), chunk.len() == 2);
        input.after = page.next;
    }
}

#[test]
fn recent_conversation_excerpts_limit_each_endpoint_to_150_scalars() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let cancel = Cancel::new();
    let long_conversation = ConversationId::random();
    let boundary_conversation = ConversationId::random();
    let first_body = "界".repeat(151);
    let last_body = "😀".repeat(180);
    let boundary_body = "界".repeat(150);
    utterance(&db, scope, Some(long_conversation), Some(1), &first_body);
    utterance(&db, scope, Some(long_conversation), Some(2), &last_body);
    utterance(
        &db,
        scope,
        Some(boundary_conversation),
        Some(3),
        &boundary_body,
    );

    let output = db
        .recent_conversations(
            &RecentConversationsInput {
                scope_ids: vec![scope],
                ..Default::default()
            },
            &cancel,
        )
        .unwrap();
    let long = output
        .conversations
        .iter()
        .find(|conversation| conversation.conversation_id == long_conversation)
        .unwrap();
    for (excerpt, body) in [
        (&long.first.excerpt, &first_body),
        (&long.last.excerpt, &last_body),
    ] {
        assert_eq!(excerpt.text, body.chars().take(150).collect::<String>());
        assert_eq!(excerpt.end, 150);
        assert_eq!(excerpt.total, body.chars().count());
        assert!(excerpt.omitted_after);
        assert!(!excerpt.omitted_before);
    }

    let boundary = output
        .conversations
        .iter()
        .find(|conversation| conversation.conversation_id == boundary_conversation)
        .unwrap();
    for excerpt in [&boundary.first.excerpt, &boundary.last.excerpt] {
        assert_eq!(excerpt.text, boundary_body);
        assert_eq!(excerpt.end, boundary_body.chars().count());
        assert_eq!(excerpt.total, boundary_body.chars().count());
        assert!(!excerpt.omitted_after);
        assert!(!excerpt.omitted_before);
    }
}

#[test]
fn conversation_context_bounds_visible_neighbours_and_returns_full_bodies() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let other = db.scope("other");
    let group = Some(ConversationId::random());
    let cancel = Cancel::new();
    let anchor = utterance(&db, scope, group, None, "anchor");
    let at = db
        .get(scope, anchor, &cancel)
        .unwrap()
        .unwrap()
        .attributes
        .saved_at;
    let end = utterance(&db, scope, group, Some(at + 2), "end");
    let start = utterance(&db, scope, group, Some(0), "start");
    let long = "🌊".repeat(1_100);
    let before = utterance(&db, scope, group, Some(at - 1), &long);
    let after = utterance(&db, scope, group, Some(at), "timestamp tie");
    let separate = utterance(&db, scope, None, Some(at), "ungrouped");
    let _ = utterance(
        &db,
        scope,
        Some(ConversationId::random()),
        Some(at),
        "another conversation",
    );
    let _ = utterance(&db, other, group, Some(at), "another Scope");
    let known_at = db.query_i64("SELECT last_write_at FROM core_state");
    let hidden = utterance(&db, scope, group, Some(at - 1), "late save");
    let mut input = ConversationContextInput {
        scope_id: scope,
        input_id: anchor,
        before: 1,
        after: 1,
        known_at: Some(known_at),
    };
    for (before_count, after_count, ids, index, more_before, more_after) in [
        (1, 1, vec![before, anchor, after], 1, true, true),
        (0, 0, vec![anchor], 0, true, true),
        (1, 2, vec![before, anchor, after, end], 1, true, false),
        (50, 0, vec![start, before, anchor], 2, false, true),
        (
            50,
            50,
            vec![start, before, anchor, after, end],
            2,
            false,
            false,
        ),
    ] {
        input.before = before_count;
        input.after = after_count;
        let context = db.conversation_context(&input, &cancel).unwrap().unwrap();
        assert_eq!(
            (
                context.known_at,
                context.conversation_id,
                context.anchor,
                context.more_before,
                context.more_after
            ),
            (known_at, group, index, more_before, more_after)
        );
        let expected: Vec<_> = ids
            .iter()
            .map(|&id| db.get(scope, id, &cancel).unwrap().unwrap())
            .collect();
        assert_eq!(context.memories, expected);
    }

    input.input_id = separate;
    let context = db.conversation_context(&input, &cancel).unwrap().unwrap();
    assert_eq!(
        context.memories,
        [db.get(scope, separate, &cancel).unwrap().unwrap()]
    );
    assert_eq!(
        (
            context.conversation_id,
            context.anchor,
            context.more_before,
            context.more_after
        ),
        (None, 0, false, false)
    );

    for (scope_id, input_id) in [(scope, hidden), (scope, InputId::random()), (other, anchor)] {
        input.scope_id = scope_id;
        input.input_id = input_id;
        assert!(db.conversation_context(&input, &cancel).unwrap().is_none());
    }
}

#[test]
fn conversation_contexts_matches_single_reads_in_input_order() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let other = db.scope("other");
    let cancel = Cancel::new();
    let group = Some(ConversationId::random());
    let first = utterance(&db, scope, group, None, "first");
    let earlier = db.last_write_at();
    let last = utterance(&db, scope, group, None, "last");
    let separate = utterance(&db, other, None, None, "separate");
    let input = ConversationContextInput {
        scope_id: scope,
        input_id: last,
        before: 50,
        after: 50,
        known_at: None,
    };
    let inputs = [
        input.clone(),
        ConversationContextInput {
            input_id: InputId::random(),
            ..input
        },
        ConversationContextInput {
            scope_id: other,
            input_id: separate,
            ..input
        },
        ConversationContextInput {
            known_at: Some(earlier),
            ..input
        },
        ConversationContextInput {
            input_id: first,
            known_at: Some(earlier),
            ..input
        },
        input,
    ];
    let expected = inputs
        .each_ref()
        .map(|item| db.conversation_context(item, &cancel).unwrap());
    assert_eq!(
        db.conversation_contexts(&inputs, &cancel).unwrap(),
        expected
    );
}

#[test]
fn conversation_contexts_checks_cancellation_even_when_empty() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    assert!(db.conversation_contexts(&[], &cancel).unwrap().is_empty());
    cancel.cancel();
    assert!(matches!(
        db.conversation_contexts(&[], &cancel),
        Err(Error::Cancelled)
    ));
}

#[test]
fn conversation_reads_validate_limits_scopes_and_record_time() {
    let db = TestDb::new();
    let scope = db.global_scope();
    let cancel = Cancel::new();
    for _ in 0..11 {
        utterance(&db, scope, Some(ConversationId::random()), None, "one");
    }
    let mut recent = RecentConversationsInput {
        scope_ids: vec![scope],
        ..Default::default()
    };
    assert_eq!(
        db.recent_conversations(&recent, &cancel)
            .unwrap()
            .conversations
            .len(),
        10
    );
    recent.limit = Some(100);
    assert_eq!(
        db.recent_conversations(&recent, &cancel)
            .unwrap()
            .conversations
            .len(),
        11
    );
    let assert_range = |error, field| {
        assert!(
            matches!(error, Error::Invalid(value) if value == Invalid::new(field, InvalidReason::OutOfRange)),
            "{error:?}"
        );
    };
    for limit in [0, 101] {
        recent.limit = Some(limit);
        assert_range(
            db.recent_conversations(&recent, &cancel).unwrap_err(),
            "limit",
        );
    }
    recent.limit = None;
    recent.known_at = Some(-1);
    assert_range(
        db.recent_conversations(&recent, &cancel).unwrap_err(),
        "known_at",
    );
    recent.known_at = None;
    recent.scope_ids.push(ScopeId::random());
    assert!(matches!(
        db.recent_conversations(&recent, &cancel).unwrap_err(),
        Error::UnknownScope
    ));

    let mut context = ConversationContextInput {
        scope_id: scope,
        input_id: InputId::random(),
        before: 0,
        after: 0,
        known_at: None,
    };
    let unknown = ConversationContextInput {
        scope_id: ScopeId::random(),
        ..context
    };
    for (before, after, field) in [(51, 0, "before"), (0, 51, "after")] {
        context.before = before;
        context.after = after;
        assert_range(
            db.conversation_context(&context, &cancel).unwrap_err(),
            field,
        );
        // Validate every window before looking up even the first Scope.
        assert_range(
            db.conversation_contexts(&[unknown.clone(), context.clone()], &cancel)
                .unwrap_err(),
            field,
        );
    }
    context.after = 0;
    context.known_at = Some(-1);
    assert_range(
        db.conversation_context(&context, &cancel).unwrap_err(),
        "known_at",
    );
    assert_range(
        db.conversation_contexts(std::slice::from_ref(&context), &cancel)
            .unwrap_err(),
        "known_at",
    );
    context = unknown;
    assert!(matches!(
        db.conversation_contexts(std::slice::from_ref(&context), &cancel),
        Err(Error::UnknownScope)
    ));
    assert!(matches!(
        db.conversation_context(&context, &cancel).unwrap_err(),
        Error::UnknownScope
    ));
    cancel.cancel();
    recent.limit = Some(0);
    context.after = 51;
    assert!(matches!(
        db.recent_conversations(&recent, &cancel),
        Err(Error::Cancelled)
    ));
    assert!(matches!(
        db.conversation_context(&context, &cancel),
        Err(Error::Cancelled)
    ));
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
            Ok(statement.get_status(rusqlite::StatementStatus::VmStep))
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
    let sql_before = Side::Before.sql();
    let sql_after = Side::After.sql();
    let neighbour_params = params![scope, ConversationId::random(), 100, 10, 1, 2];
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
        (sql_before.as_str(), neighbour_params, ""),
        (sql_after.as_str(), neighbour_params, ""),
    ] {
        let paths = db
            .read(&Cancel::new(), |reader| {
                let mut statement = reader.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
                Ok(statement
                    .query_map(bindings, |row| row.get::<_, String>(3))?
                    .collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .unwrap();
        if !prefix.is_empty() {
            assert!(
                paths
                    .iter()
                    .any(|p| p.contains(&format!("memory_input_by_time ({prefix}"))),
                "{paths:?}"
            );
        }
        let range = if sql == sql_before || sql == sql_after {
            " AND <expr>"
        } else {
            ""
        };
        assert!(
            paths.iter().any(|p| p.contains(&format!(
                "memory_input_by_conversation (scope_id=? AND conversation_id=?{range}"
            ))),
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
