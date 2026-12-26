use super::*;
use serde_json::{Value, json};

fn recent_input(db: &TestDb, scope: ScopeId) -> RecentConversationsInput {
    for at in [1, 2, 3, i64::MAX] {
        utterance(db, scope, Some(ConversationId::random()), Some(at), "one");
    }
    RecentConversationsInput {
        scope_ids: vec![scope],
        limit: Some(1),
        ..Default::default()
    }
}

#[test]
fn continuations_keep_the_original_request_and_clamped_time() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let scope = db.global_scope();
    let base = recent_input(&db, scope);
    for requested in [None, Some(db.last_write_at()), Some(i64::MAX)] {
        let mut input = RecentConversationsInput {
            known_at: requested,
            ..base.clone()
        };
        let first = db.recent_conversations(&input, &cancel).unwrap();
        assert_eq!(
            first.conversations[0].last.attributes.occurred_at,
            Some(i64::MAX)
        );
        assert_eq!(
            first.known_at,
            requested.unwrap_or(i64::MAX).min(db.last_write_at())
        );
        let cursor = first.next_cursor.unwrap();
        assert!(cursor.len() <= 1024);
        input.cursor = Some(cursor);
        let _ = db.memory(scope, "advance the record clock");

        input.known_at = Some(first.known_at - 1);
        assert!(matches!(
            db.recent_conversations(&input, &cancel),
            Err(Error::KnownAtMismatch)
        ));
        if requested.is_some() {
            input.known_at = None;
            assert!(matches!(
                db.recent_conversations(&input, &cancel),
                Err(Error::KnownAtMismatch)
            ));
        }
        input.known_at = requested;
        let second = db.recent_conversations(&input, &cancel).unwrap();
        assert_eq!(second.known_at, first.known_at);
        assert_eq!(second.conversations[0].last.attributes.occurred_at, Some(3));
        input.known_at = Some(first.known_at);
        let continued = db.recent_conversations(&input, &cancel).unwrap();
        assert_eq!(continued, second);
        input.cursor = Some(continued.next_cursor.unwrap());
        input.known_at = requested;
        input.limit = Some(2);
        let end = db.recent_conversations(&input, &cancel).unwrap();
        assert_eq!(end.known_at, first.known_at);
        assert_eq!(end.conversations.len(), 2);
        assert!(end.next_cursor.is_none());
    }
}

#[test]
fn forgetting_a_last_utterance_can_return_the_conversation_on_a_later_page() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let scope = db.global_scope();
    let conversation_a = ConversationId::random();
    let conversation_b = ConversationId::random();
    let a_old = utterance(&db, scope, Some(conversation_a), Some(10), "A old");
    let a_last = utterance(&db, scope, Some(conversation_a), Some(40), "A last");
    let b_last = utterance(&db, scope, Some(conversation_b), Some(30), "B last");
    let mut input = RecentConversationsInput {
        scope_ids: vec![scope],
        limit: Some(1),
        ..Default::default()
    };

    let first = db.recent_conversations(&input, &cancel).unwrap();
    assert_eq!(first.conversations[0].conversation_id, conversation_a);
    assert_eq!(first.conversations[0].last.attributes.input_id, a_last);
    assert_eq!(first.conversations[0].last.attributes.occurred_at, Some(40));
    input.cursor = first.next_cursor;
    db.forget(scope, &[a_last], &cancel).unwrap();

    let second = db.recent_conversations(&input, &cancel).unwrap();
    assert_eq!(second.conversations[0].conversation_id, conversation_b);
    assert_eq!(second.conversations[0].last.attributes.input_id, b_last);
    input.cursor = second.next_cursor;

    let third = db.recent_conversations(&input, &cancel).unwrap();
    assert_eq!(third.conversations[0].conversation_id, conversation_a);
    assert_eq!(third.conversations[0].last.attributes.input_id, a_old);
    assert_eq!(third.conversations[0].last.attributes.occurred_at, Some(10));
    assert!(third.next_cursor.is_none());
}

#[test]
fn scope_set_is_checked_even_while_deletion_waits_for_the_sweeper() {
    let mut db = TestDb::new();
    db.stop_scope_sweeper();
    let cancel = Cancel::new();
    let scope = db.global_scope();
    let removed = db.scope("removed");
    let mut input = recent_input(&db, scope);
    utterance(
        &db,
        removed,
        Some(ConversationId::random()),
        Some(0),
        "pending",
    );
    input.scope_ids.push(removed);
    input.cursor = db
        .recent_conversations(&input, &cancel)
        .unwrap()
        .next_cursor;
    assert!(input.cursor.is_some());
    input.scope_ids = vec![scope];
    assert!(matches!(
        db.recent_conversations(&input, &cancel),
        Err(Error::InvalidCursor)
    ));
    input.scope_ids = vec![removed, scope, scope];
    assert_eq!(
        db.recent_conversations(&input, &cancel)
            .unwrap()
            .conversations
            .len(),
        1
    );
    assert_eq!(db.delete_scope(removed, &cancel).unwrap(), 1);
    assert_eq!(db.query_i64("SELECT count(*) FROM memory_input"), 5);
    assert!(matches!(
        db.recent_conversations(&input, &cancel),
        Err(Error::UnknownScope)
    ));
}

#[test]
fn restore_expires_the_cursor_even_if_the_record_clock_moves_back() {
    let mut db = TestDb::new();
    let cancel = Cancel::new();
    let scope = db.global_scope();
    let backup = db.directory().join("backup.db");
    db.backup(&backup, &cancel).unwrap();
    let mut input = recent_input(&db, scope);
    input.cursor = db
        .recent_conversations(&input, &cancel)
        .unwrap()
        .next_cursor;
    db.close();
    Core::restore(db.db_path(), backup).unwrap();
    db.reopen();
    assert!(matches!(
        db.recent_conversations(&input, &cancel),
        Err(Error::CursorExpired)
    ));
}

#[test]
fn malformed_cursors_are_rejected_before_reading_candidates() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let scope = db.global_scope();
    let mut input = recent_input(&db, scope);
    let page = db.recent_conversations(&input, &cancel).unwrap();
    let encoded = page.next_cursor.unwrap();
    let original: Value =
        serde_json::from_str(encoded.strip_prefix("conversations:").unwrap()).unwrap();
    assert_eq!(original["requested_at"], Value::Null);
    assert_eq!(original["last"]["at"], i64::MAX);
    assert_eq!(original["restore_id"].as_str().unwrap().len(), 32);

    for invalid in ["1_2", "find:{}", "conversations:{", "conversations:{}"] {
        input.cursor = Some(invalid.into());
        assert!(
            matches!(
                db.recent_conversations(&input, &cancel),
                Err(Error::InvalidCursor)
            ),
            "{invalid}"
        );
    }
    input.known_at = Some(-1);
    assert!(
        matches!(db.recent_conversations(&input, &cancel), Err(Error::Invalid(value))
        if value == Invalid::new("known_at", InvalidReason::OutOfRange))
    );
    input.known_at = None;

    for (path, value) in [
        ("/known_at", json!(-1)),
        ("/known_at", json!(page.known_at + 1)),
        ("/requested_at", json!(page.known_at - 1)),
        ("/last/at", json!(-1)),
        ("/last/row", json!(0)),
        ("/last/row", json!(-1)),
        ("/restore_id", json!("A".repeat(32))),
        ("/fingerprint", json!([0])),
    ] {
        let mut changed = original.clone();
        *changed.pointer_mut(path).unwrap() = value;
        input.cursor = Some(format!("conversations:{changed}"));
        assert!(
            matches!(
                db.recent_conversations(&input, &cancel),
                Err(Error::InvalidCursor)
            ),
            "{changed}"
        );
    }
    let mut missing = original.clone();
    missing.as_object_mut().unwrap().remove("requested_at");
    let mut extra = original.clone();
    extra["unknown"] = json!(1);
    let mut extra_key = original;
    extra_key["last"]["unknown"] = json!(1);
    for changed in [missing, extra, extra_key] {
        input.cursor = Some(format!("conversations:{changed}"));
        assert!(
            matches!(
                db.recent_conversations(&input, &cancel),
                Err(Error::InvalidCursor)
            ),
            "{changed}"
        );
    }
}
