use super::*;
use crate::llm::conversations::{FIRST_MEMORIES_AFTER_SQL, FIRST_MEMORIES_AT_SQL, GROUP_STATS_SQL};
use crate::{
    AcceptedGenerators,
    ConversationExtraction::{Done, Failed, Pending},
    ConversationPosition,
};

#[test]
fn pages_follow_first_occurrence_then_row_even_across_interleaved_groups() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let scope = db.scope("selection");
    let foreign = db.scope("other");
    let large = ConversationId::random();
    let late = ConversationId::random();
    let default = TestDb::DEFAULT_ENVIRONMENT;
    let other = db.environment("other device");
    let late_first = db.memory_with(&TestMemory {
        environment_id: other,
        conversation_id: Some(late),
        occurred_at: Some(300),
        ..TestMemory::new(scope, "saved first")
    });
    for time in 101..141 {
        memory(&db, scope, large, "interleaved", Some(time));
    }
    let earliest = memory(&db, scope, large, "earliest", Some(10));
    let standalone = db.memory_with(&TestMemory {
        occurred_at: Some(10),
        ..TestMemory::new(scope, "standalone")
    });
    let standalone_group = ConversationId::from_bytes(*standalone.as_bytes());
    memory(
        &db,
        scope,
        standalone_group,
        "same group as standalone",
        Some(200),
    );
    let tied = memory(&db, scope, ConversationId::random(), "tied", Some(10));
    memory(&db, foreign, large, "earlier in another scope", Some(1));
    let fallback = db.memory_with(&TestMemory {
        environment_id: other,
        ..TestMemory::new(scope, "use save time")
    });
    let saved = db.query_i64("SELECT max(saved_at) FROM memory_input");
    let forgotten = db.memory(scope, "forgotten");
    db.forget(scope, &[forgotten], &cancel).unwrap();
    let expected = [
        (earliest, GroupId::from(large), 10, 140, 41, default),
        (standalone, standalone.into(), 10, 200, 2, default),
        (tied, db.group_of(tied), 10, 10, 1, default),
        (late_first, late.into(), 300, 300, 1, other),
        (fallback, fallback.into(), saved, saved, 1, other),
    ];
    for limit in [1, 2, 5, 100] {
        let mut after = None;
        let mut count = 0;
        for chunk in expected.chunks(limit as usize) {
            let page = db
                .list_conversations(scope, &AcceptedGenerators::default(), limit, after, &cancel)
                .unwrap();
            let actual: Vec<_> = page
                .conversations
                .iter()
                .map(|s| {
                    (
                        s.first_input_id,
                        s.group_id,
                        s.first_at,
                        s.last_at,
                        s.memories,
                        s.environment_id,
                    )
                })
                .collect();
            assert_eq!(actual, chunk);
            count += chunk.len();
            assert_eq!(page.next.is_some(), count < expected.len());
            after = page.next.map(|position| {
                let (at, row) = position.to_parts();
                let last = chunk.last().unwrap();
                assert_eq!((at, row), (last.2, db.memory_row(last.0).unwrap()));
                ConversationPosition::from_parts(at, row)
            });
        }
    }
}

#[test]
fn summaries_of_given_groups_match_the_pages_and_leave_out_other_scopes() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let scope = db.scope("selection");
    let foreign = db.scope("other");
    let conversation = ConversationId::random();
    memory(&db, scope, conversation, "later", Some(20));
    memory(&db, scope, conversation, "first", Some(10));
    let _standalone = db.memory_with(&TestMemory {
        occurred_at: Some(5),
        ..TestMemory::new(scope, "standalone")
    });
    let elsewhere = ConversationId::random();
    memory(&db, foreign, elsewhere, "another scope", Some(1));
    let accepted = AcceptedGenerators::default();
    let page = db
        .list_conversations(scope, &accepted, 100, None, &cancel)
        .unwrap();
    assert_eq!(page.conversations.len(), 2);
    let reversed: Vec<_> = page.conversations.iter().rev().cloned().collect();
    let groups = [
        reversed[0].group_id,
        GroupId::from(elsewhere),
        reversed[1].group_id,
    ];
    assert_eq!(
        db.conversation_summaries(scope, &accepted, &groups, &cancel)
            .unwrap(),
        reversed
    );
}

#[test]
fn pages_resume_inside_a_tie_at_time_zero() {
    let db = TestDb::new();
    let scope = db.scope("tied conversations");
    let cancel = Cancel::new();
    let expected: Vec<_> = (0..7)
        .map(|_| memory(&db, scope, ConversationId::random(), "tied", Some(0)))
        .collect();

    for limit in [1, 2, 3, 100] {
        let mut after = None;
        let mut chunks = expected.chunks(limit as usize).peekable();
        while let Some(chunk) = chunks.next() {
            let page = db
                .list_conversations(scope, &AcceptedGenerators::default(), limit, after, &cancel)
                .unwrap();
            let actual: Vec<_> = page
                .conversations
                .iter()
                .map(|s| s.first_input_id)
                .collect();
            assert_eq!(actual, chunk, "limit {limit}");
            assert!(page.conversations.iter().all(|s| s.first_at == 0));
            assert_eq!(page.next.is_some(), chunks.peek().is_some());
            after = page.next;
        }
    }
}

#[test]
fn page_seeks_by_time_and_looks_up_only_matching_group_rows() {
    let db = TestDb::new();
    let scope = db.scope("query plan");
    for (plan, outer) in [
        (
            access_paths(&db, FIRST_MEMORIES_AT_SQL, params![scope, 100, 1, 11]),
            "SEARCH m USING INDEX memory_input_by_time (scope_id=? AND <expr>=? AND row_id>?)",
        ),
        (
            access_paths(&db, FIRST_MEMORIES_AFTER_SQL, params![scope, 100, 11]),
            "SEARCH m USING INDEX memory_input_by_time (scope_id=? AND <expr>>?)",
        ),
    ] {
        assert_eq!(
            plan,
            [
                outer,
                "SEARCH c USING COVERING INDEX memory_input_by_conversation (scope_id=? AND conversation_id=? AND <expr><?)",
                "SEARCH c USING COVERING INDEX memory_input_by_conversation (scope_id=? AND conversation_id=? AND <expr>=? AND row_id<?)",
                "SEARCH s USING INDEX sqlite_autoindex_memory_input_1 (input_id=?)",
            ]
        );
    }
    let stats = access_paths(&db, GROUP_STATS_SQL, params![scope, GroupId::random()]);
    assert_eq!(
        stats,
        [
            "SEARCH memory_input USING COVERING INDEX memory_input_by_conversation (scope_id=? AND conversation_id=?)",
            "SEARCH memory_input USING INDEX sqlite_autoindex_memory_input_1 (input_id=?)",
            "SCAN g",
            "SEARCH d USING INTEGER PRIMARY KEY (rowid=?) LEFT-JOIN",
        ]
    );
}

#[test]
fn extraction_reflects_drafts_section_rebuilds_and_failure_precedence() {
    let db = TestDb::new();
    let scope = db.scope("states");
    let input = db.memory(scope, "statement");
    let group = GroupId::from(input);
    let key = TargetKey::of_group(group);
    let cancel = Cancel::new();
    let state = || {
        db.list_conversations(scope, &AcceptedGenerators::default(), 1, None, &cancel)
            .unwrap()
            .conversations[0]
            .extraction
    };
    assert_eq!(state(), Pending);
    let plan = prepare(&db, Stage::Plan, scope, key, LIMIT);
    assert_eq!(
        save(
            &db,
            &plan.ticket,
            extracted(&[claim("c1", "statement", &["m1"])])
        ),
        Saved
    );
    // Isolate the draft as the only pending condition.
    db.mark_extracted(&[input]);
    assert_eq!(state(), Pending);

    db.rebuild_conversations(scope, &[group], &cancel).unwrap();
    let plan = prepare(&db, Stage::Plan, scope, key, LIMIT);
    assert_eq!(save(&db, &plan.ticket, EMPTY_PLAN), Published);
    assert_eq!(db.count("claim"), 0);
    assert_eq!(state(), Done);
    let claim_id = db.claim(scope, "statement", &[input]);
    let _ = db.topic(scope, "topic", &[claim_id]);
    let section = db.query_i64("SELECT row_id FROM section");
    db.write(&cancel, |w| {
        w.execute("INSERT INTO section_rebuild VALUES (?)", [section])?;
        Ok(())
    })
    .unwrap();
    assert_eq!(state(), Pending);
    let mark = |stage: Stage, key| {
        db.write(&cancel, |w| {
            w.execute(
                "INSERT INTO llm_failure VALUES (?, ?, ?, 'INVALID_RESPONSE')",
                params![stage.as_str(), scope, key],
            )?;
            Ok(())
        })
        .unwrap();
    };
    mark(Stage::Contents, TargetKey::of_section(section));
    assert_eq!(state(), Failed(Stage::Contents));
    db.write(&cancel, |w| {
        w.execute("DELETE FROM llm_failure", [])?;
        w.execute("DELETE FROM section_rebuild", [])?;
        Ok(())
    })
    .unwrap();
    assert_eq!(state(), Done);
    mark(Stage::Contents, key);
    assert_eq!(state(), Failed(Stage::Contents));
    mark(Stage::Plan, key);
    assert_eq!(state(), Failed(Stage::Plan));
}

#[test]
fn listing_validates_limits_accepted_generators_and_scope() {
    let db = TestDb::new();
    let scope = db.scope("validation");
    let cancel = Cancel::new();
    let accepted = AcceptedGenerators::default();
    let list =
        |scope, accepted, limit| db.list_conversations(scope, &accepted, limit, None, &cancel);
    for limit in [0, 101] {
        assert!(matches!(
            list(scope, accepted, limit),
            Err(Error::Invalid(InvalidInput {
                field: "limit",
                reason: InvalidReason::OutOfRange
            }))
        ));
    }
    for invalid in [
        AcceptedGenerators {
            plan: Some(&[]),
            ..accepted
        },
        AcceptedGenerators {
            contents: Some(&[]),
            ..accepted
        },
    ] {
        assert!(matches!(
            list(scope, invalid, 1),
            Err(Error::Invalid(InvalidInput {
                field: "accepted",
                reason: InvalidReason::Empty
            }))
        ));
    }
    assert!(matches!(
        list(ScopeId::random(), accepted, 1),
        Err(Error::UnknownScope)
    ));
    assert!(list(scope, accepted, 1).unwrap().conversations.is_empty());
}

#[test]
fn outdated_compares_each_stage_and_includes_provisional_origins() {
    use crate::GeneratorId;
    use crate::llm::{origin_row, prompt};

    let db = TestDb::new();
    let scope = db.scope("origins");
    let group = GroupId::from(db.memory(scope, "memory"));
    let cancel = Cancel::new();
    let accepted = AcceptedGenerators {
        plan: Some(&[GENERATOR]),
        contents: Some(&[GENERATOR]),
    };
    let outdated = |accepted: &AcceptedGenerators<'_>| {
        db.list_conversations(scope, accepted, 1, None, &cancel)
            .unwrap()
            .conversations[0]
            .outdated
    };
    let add = |stage, fingerprint, generator, draft_only: bool| {
        db.write(&cancel, |w| {
            let origin = origin_row(w, stage, fingerprint, generator)?;
            w.execute(
                "INSERT INTO extraction_origin VALUES (?, ?, ?, ?)",
                params![scope, group, origin, draft_only],
            )?;
            Ok(())
        })
        .unwrap();
    };
    assert!(!outdated(&accepted));
    add(
        Stage::Plan,
        prompt::for_stage(Stage::Plan).fingerprint(),
        GENERATOR,
        false,
    );
    assert!(!outdated(&accepted));
    add(
        Stage::Contents,
        prompt::for_stage(Stage::Contents).fingerprint(),
        GeneratorId::from_bytes([42; 32]),
        true,
    );
    assert!(outdated(&accepted));
    assert!(!outdated(&AcceptedGenerators {
        contents: None,
        ..accepted
    }));
    add(Stage::Plan, [0; 32], GENERATOR, true);
    assert!(outdated(&AcceptedGenerators::default()));
}
