use super::{
    EMPTY_CONTENTS, EMPTY_PLAN, GENERATOR, Invalid, LIMIT, Published, Saved, Stale, access_paths,
    claim, extracted, memory, organized, prepare, save,
};
use crate::llm::{origin_row, outdated, prompt};
use crate::testing::TestDb;
use crate::{
    AcceptedGenerators, Cancel, ClaimDecision, ConversationId, Error, GeneratorId, GroupId,
    Invalid as InvalidInput, InvalidReason, ScopeId, Stage, TargetKey,
};
use rusqlite::params;

const ALTERNATE: GeneratorId = GeneratorId::from_bytes([1; 32]);

pub(super) fn origins(
    db: &TestDb,
    scope: ScopeId,
    group: GroupId,
) -> Vec<(String, [u8; 32], GeneratorId)> {
    db.read(&Cancel::new(), |reader| {
        let mut statement = reader.prepare(
            "SELECT o.stage, o.prompt_fingerprint, o.generator_id FROM extraction_origin e
             JOIN llm_origin o ON o.row_id = e.origin_row_id
             WHERE e.scope_id = ? AND e.group_id = ? ORDER BY o.row_id",
        )?;
        Ok(statement
            .query_map(params![scope, group], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    })
    .unwrap()
}

fn add_origin(
    db: &TestDb,
    scope: ScopeId,
    group: GroupId,
    stage: Stage,
    fingerprint: [u8; 32],
    generator: GeneratorId,
) {
    db.write(&Cancel::new(), |writer| {
        let row = origin_row(writer, stage, fingerprint, generator)?;
        writer.execute(
            "INSERT INTO extraction_origin(scope_id, group_id, origin_row_id) VALUES (?, ?, ?)",
            params![scope, group, row],
        )?;
        Ok(())
    })
    .unwrap();
}

fn publish_group(
    db: &TestDb,
    scope: ScopeId,
    group: GroupId,
    plan_generator: GeneratorId,
    contents_generator: GeneratorId,
) {
    let cancel = Cancel::new();
    let key = TargetKey::of_group(group);
    let plan = prepare(db, Stage::Plan, scope, key, LIMIT);
    let response = extracted(&[
        claim("c1", "Example first fact", &["m1"]),
        claim("c2", "Example second fact", &["m1"]),
    ]);
    assert_eq!(
        db.save_llm_response(&plan.ticket, &response, plan_generator, &cancel)
            .unwrap(),
        Saved
    );
    let contents = prepare(db, Stage::Contents, scope, key, LIMIT);
    assert_eq!(
        db.save_llm_response(
            &contents.ticket,
            &organized("c1", "Example topic"),
            contents_generator,
            &cancel,
        )
        .unwrap(),
        Published
    );
}

#[test]
fn successful_extraction_saves_record_origins_even_for_empty_responses() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let scope = db.scope("project");
    let empty = ConversationId::from_bytes([1; 16]);
    let empty_group = GroupId::from(empty);
    let empty_key = TargetKey::of_group(empty_group);
    for body in ["First Memory", "Another Memory in the same conversation"] {
        memory(&db, scope, empty, body, None);
        let prepared = prepare(&db, Stage::Plan, scope, empty_key, LIMIT);
        assert_eq!(save(&db, &prepared.ticket, EMPTY_PLAN), Published);
    }
    let plan_origin = (
        "plan".to_owned(),
        prompt::for_stage(Stage::Plan).fingerprint(),
        GENERATOR,
    );
    assert_eq!(
        origins(&db, scope, empty_group),
        std::slice::from_ref(&plan_origin)
    );
    assert_eq!(db.count("llm_origin"), 1);
    assert_eq!(db.count("claim"), 0);

    let input = db.memory(scope, "A fact");
    let key = TargetKey::of_group(input.into());
    let plan = prepare(&db, Stage::Plan, scope, key, LIMIT);
    let response = extracted(&[claim("c1", "A fact", &["m1"])]);
    assert_eq!(
        db.save_llm_response(&plan.ticket, "{}", ALTERNATE, &cancel)
            .unwrap(),
        Invalid
    );
    assert!(origins(&db, scope, input.into()).is_empty());
    assert_eq!(save(&db, &plan.ticket, response), Saved);
    assert_eq!(
        db.save_llm_response(&plan.ticket, EMPTY_PLAN, ALTERNATE, &cancel)
            .unwrap(),
        Stale
    );
    assert_eq!(db.count("llm_origin"), 1);
    let contents = prepare(&db, Stage::Contents, scope, key, LIMIT);
    assert_eq!(
        db.save_llm_response(&contents.ticket, "{}", ALTERNATE, &cancel)
            .unwrap(),
        Invalid
    );
    assert_eq!(db.count("llm_origin"), 1);
    assert_eq!(save(&db, &contents.ticket, EMPTY_CONTENTS), Published);
    assert_eq!(
        db.save_llm_response(&contents.ticket, EMPTY_CONTENTS, ALTERNATE, &cancel)
            .unwrap(),
        Stale
    );
    assert_eq!(
        origins(&db, scope, input.into()),
        [
            plan_origin,
            (
                "contents".into(),
                prompt::for_stage(Stage::Contents).fingerprint(),
                GENERATOR,
            ),
        ]
    );
    assert_eq!(db.count("llm_origin"), 2);
    assert_eq!(db.count("extraction_origin"), 3);
    assert_eq!(db.count("topic"), 0);
    assert_eq!(db.count("entity"), 0);
}

#[test]
fn outdated_groups_follow_origin_order_and_stage_acceptance() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let scope = db.scope("project");
    let foreign = db.scope("other project");
    let fallback = GeneratorId::from_bytes([2; 32]);
    let seed = |scope, id, response, generator, expected| {
        let conversation = ConversationId::from_bytes([id; 16]);
        let group = GroupId::from(conversation);
        memory(&db, scope, conversation, "A fact", None);
        let ready = prepare(&db, Stage::Plan, scope, TargetKey::of_group(group), LIMIT);
        assert_eq!(
            db.save_llm_response(&ready.ticket, response, generator, &cancel)
                .unwrap(),
            expected
        );
        group
    };
    let response = extracted(&[claim("c1", "A fact", &["m1"])]);
    let empty = seed(scope, 40, EMPTY_PLAN, GENERATOR, Published);
    let draft = seed(scope, 20, &response, GENERATOR, Saved);
    seed(foreign, 5, EMPTY_PLAN, GENERATOR, Published);
    let accepted_fallback = seed(scope, 60, EMPTY_PLAN, fallback, Published);
    let no_memory = GroupId::from_bytes([10; 16]);
    for group in [draft, no_memory] {
        add_origin(&db, scope, group, Stage::Contents, [0; 32], ALTERNATE);
    }
    let old_contents = seed(scope, 30, &response, ALTERNATE, Saved);
    let contents = prepare(
        &db,
        Stage::Contents,
        scope,
        TargetKey::of_group(old_contents),
        LIMIT,
    );
    assert_eq!(save(&db, &contents.ticket, EMPTY_CONTENTS), Published);
    // Synthetic links confirm that judgment origins are ignored even if linked to a group.
    for stage in [Stage::Claim, Stage::Entity] {
        add_origin(&db, scope, accepted_fallback, stage, [0; 32], GENERATOR);
    }
    let plan = [ALTERNATE, fallback];
    let contents = [ALTERNATE];
    let accepted = AcceptedGenerators {
        plan: Some(&plan),
        contents: Some(&contents),
    };
    let outdated = |accepted: &AcceptedGenerators<'_>, limit| {
        db.list_outdated_conversations(scope, accepted, limit, &cancel)
            .unwrap()
    };
    assert_eq!(
        outdated(&AcceptedGenerators::default(), 100),
        [no_memory, draft]
    );
    assert_eq!(
        outdated(
            &AcceptedGenerators {
                contents: None,
                ..accepted
            },
            100
        ),
        [draft, empty, no_memory]
    );
    assert_eq!(outdated(&accepted, 1), [draft]);
    assert_eq!(outdated(&accepted, 3), [draft, empty, no_memory]);
    assert_eq!(
        outdated(&accepted, 4),
        [draft, empty, no_memory, old_contents]
    );
    assert_eq!(
        outdated(&accepted, 100),
        [draft, empty, no_memory, old_contents]
    );
    assert_eq!(db.count("extraction_draft"), 1);
    for group in [no_memory, draft] {
        assert_eq!(
            db.rebuild_outdated_conversation(scope, group, &accepted, &cancel)
                .unwrap(),
            Some(0)
        );
        assert!(origins(&db, scope, group).is_empty());
    }
    assert_eq!(
        db.rebuild_outdated_conversation(scope, accepted_fallback, &accepted, &cancel)
            .unwrap(),
        None
    );
    assert_eq!(outdated(&accepted, 100), [empty, old_contents]);
    assert_eq!(db.count("extraction_draft"), 1);
}

#[test]
fn outdated_operations_validate_the_limit_generators_and_scope() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let scope = db.scope("project");
    let group = GroupId::random();
    let accepted = AcceptedGenerators::default();
    for limit in [0, 101] {
        assert!(matches!(
            db.list_outdated_conversations(scope, &accepted, limit, &cancel),
            Err(Error::Invalid(InvalidInput {
                field: "limit",
                reason: InvalidReason::OutOfRange,
            }))
        ));
    }
    for accepted in [
        AcceptedGenerators {
            plan: Some(&[]),
            ..accepted
        },
        AcceptedGenerators {
            contents: Some(&[]),
            ..accepted
        },
    ] {
        let list = db.list_outdated_conversations(scope, &accepted, 1, &cancel);
        let rebuild = db.rebuild_outdated_conversation(scope, group, &accepted, &cancel);
        for error in [list.unwrap_err(), rebuild.unwrap_err()] {
            assert!(matches!(
                error,
                Error::Invalid(InvalidInput {
                    field: "accepted",
                    reason: InvalidReason::Empty,
                })
            ));
        }
    }
    let unknown = ScopeId::random();
    assert!(matches!(
        db.list_outdated_conversations(unknown, &accepted, 1, &cancel),
        Err(Error::UnknownScope)
    ));
    assert!(matches!(
        db.rebuild_outdated_conversation(unknown, group, &accepted, &cancel),
        Err(Error::UnknownScope)
    ));
}

#[test]
fn outdated_rebuild_preserves_knowledge_after_a_stale_selection() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let scope = db.scope("project");
    let conversation = ConversationId::random();
    let group = GroupId::from(conversation);
    memory(&db, scope, conversation, "Example facts", None);
    publish_group(&db, scope, group, ALTERNATE, ALTERNATE);
    let accepted = AcceptedGenerators {
        plan: Some(&[GENERATOR]),
        contents: Some(&[GENERATOR]),
    };
    let listed = db
        .list_outdated_conversations(scope, &accepted, 1, &cancel)
        .unwrap();
    assert_eq!(listed, [group]);
    let selected = listed[0];
    assert_eq!(
        db.rebuild_outdated_conversation(scope, selected, &accepted, &cancel)
            .unwrap(),
        Some(1)
    );
    publish_group(&db, scope, group, GENERATOR, GENERATOR);
    let claims = db
        .read(&cancel, |reader| {
            let mut stmt = reader.prepare("SELECT claim_id FROM claim ORDER BY row_id")?;
            Ok(stmt
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .unwrap();
    assert_eq!(claims.len(), 2);
    db.claim_judgment(claims[0], claims[1], ClaimDecision::Corrects);
    let tables = [
        "claim",
        "topic",
        "entity",
        "extraction_origin",
        "claim_judgment",
    ];
    let before = tables.map(|table| db.count(table));
    assert_eq!(before, [2, 1, 1, 2, 1]);
    assert_eq!(
        db.rebuild_outdated_conversation(scope, selected, &accepted, &cancel)
            .unwrap(),
        None
    );
    assert_eq!(tables.map(|table| db.count(table)), before);
}

#[test]
fn outdated_rebuild_resets_groups_with_old_contents_or_prompt() {
    let cancel = Cancel::new();
    let contents_only = AcceptedGenerators {
        plan: Some(&[GENERATOR]),
        contents: Some(&[GENERATOR]),
    };
    for (contents_generator, accepted) in [
        (ALTERNATE, contents_only),
        (GENERATOR, AcceptedGenerators::default()),
    ] {
        let db = TestDb::new();
        let scope = db.scope("project");
        let conversation = ConversationId::random();
        let group = GroupId::from(conversation);
        memory(&db, scope, conversation, "Example facts", None);
        publish_group(&db, scope, group, GENERATOR, contents_generator);
        if accepted.contents.is_none() {
            // Model a stored origin from an older prompt with the same generator.
            add_origin(&db, scope, group, Stage::Contents, [0; 32], GENERATOR);
        }
        assert_eq!(
            db.list_outdated_conversations(scope, &accepted, 1, &cancel)
                .unwrap(),
            [group]
        );
        assert_eq!(
            db.rebuild_outdated_conversation(scope, group, &accepted, &cancel)
                .unwrap(),
            Some(1)
        );
        assert_eq!(db.count("memory_input"), 1);
        for table in [
            "claim",
            "topic",
            "entity",
            "extraction_origin",
            "extraction_done",
        ] {
            assert_eq!(db.count(table), 0, "{table}");
        }
        assert_eq!(
            db.query_i64(
                "SELECT count(*) FROM extraction_draft WHERE revision = 1 AND read_complete = 0
                 AND read_input_row_id IS NULL AND read_char IS NULL AND organized_claim_row_id IS NULL"
            ),
            1
        );
        assert_eq!(db.count("extraction_draft"), 1);
    }
}

#[test]
fn outdated_rebuild_ignores_missing_origins_and_origins_in_other_scopes() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let scope = db.scope("project");
    let foreign = db.scope("other project");
    let conversation = ConversationId::random();
    let group = GroupId::from(conversation);
    memory(&db, scope, conversation, "Unextracted Memory", None);
    let accepted = AcceptedGenerators {
        plan: Some(&[GENERATOR]),
        contents: Some(&[GENERATOR]),
    };
    assert_eq!(
        db.rebuild_outdated_conversation(scope, group, &accepted, &cancel)
            .unwrap(),
        None
    );
    assert_eq!(db.count("extraction_draft"), 0);

    memory(&db, foreign, conversation, "Example facts", None);
    publish_group(&db, foreign, group, ALTERNATE, ALTERNATE);
    assert!(origins(&db, scope, group).is_empty());
    assert_eq!(
        db.list_outdated_conversations(foreign, &accepted, 1, &cancel)
            .unwrap(),
        [group]
    );
    let before = origins(&db, foreign, group);
    assert_eq!(
        db.rebuild_outdated_conversation(scope, group, &accepted, &cancel)
            .unwrap(),
        None
    );
    assert!(origins(&db, scope, group).is_empty());
    assert_eq!(origins(&db, foreign, group), before);
    assert_eq!(db.count("extraction_draft"), 0);
    assert_eq!(db.count("extraction_done"), 1);
    assert_eq!(db.count("claim"), 2);
    assert_eq!(db.count("topic"), 1);
    assert_eq!(db.count("entity"), 1);
}

#[test]
fn outdated_list_reads_origin_and_group_order_without_sorting() {
    let db = TestDb::new();
    let scope = db.scope("project");
    assert_eq!(
        access_paths(&db, outdated::ORIGINS_SQL, &[]),
        ["SCAN llm_origin"]
    );
    assert_eq!(
        access_paths(&db, outdated::GROUPS_SQL, params![1_i64, scope]),
        [
            "SEARCH extraction_origin USING COVERING INDEX extraction_origin_by_origin (origin_row_id=? AND scope_id=?)"
        ],
    );
}

#[test]
fn outdated_rebuild_looks_up_origins_by_scope_and_group() {
    let db = TestDb::new();
    let scope = db.scope("project");
    assert_eq!(
        access_paths(
            &db,
            outdated::GROUP_ORIGINS_SQL,
            params![scope, GroupId::random()],
        ),
        [
            "SEARCH extraction_origin USING PRIMARY KEY (scope_id=? AND group_id=?)",
            "SEARCH llm_origin USING INTEGER PRIMARY KEY (rowid=?)",
        ],
    );
}

#[test]
fn forget_keeps_origins_until_the_last_memory_of_the_group_is_deleted() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let scope = db.scope("project");
    let conversation = ConversationId::random();
    let group = GroupId::from(conversation);
    let a = memory(&db, scope, conversation, "First Memory", None);
    let b = memory(&db, scope, conversation, "Second Memory", None);
    let prepared = prepare(&db, Stage::Plan, scope, TargetKey::of_group(group), LIMIT);
    assert_eq!(save(&db, &prepared.ticket, EMPTY_PLAN), Published);
    let recorded = origins(&db, scope, group);
    assert_eq!(recorded.len(), 1);
    assert_eq!(db.forget(scope, &[a], &cancel).unwrap(), [a]);
    assert_eq!(origins(&db, scope, group), recorded);
    assert_eq!(db.forget(scope, &[b], &cancel).unwrap(), [b]);
    assert!(origins(&db, scope, group).is_empty());
    assert_eq!(db.count("llm_origin"), 1);
}

#[test]
fn clear_scope_erases_origins_before_background_purge() {
    let mut db = TestDb::new();
    db.stop_scope_sweeper();
    let cancel = Cancel::new();
    let scope = db.scope("project");
    let other_scope = db.scope("other project");
    let save_plan = |scope| {
        let group = GroupId::from(db.memory(scope, "A Memory"));
        let ready = prepare(&db, Stage::Plan, scope, TargetKey::of_group(group), LIMIT);
        assert_eq!(save(&db, &ready.ticket, EMPTY_PLAN), Published);
        group
    };
    let cleared = save_plan(scope);
    let kept = save_plan(other_scope);
    assert_eq!(db.clear_scope(scope, &cancel).unwrap(), 1);
    assert_eq!(db.pending_scope_deletions(&cancel).unwrap(), 1);
    assert!(origins(&db, scope, cleared).is_empty());
    assert_eq!(origins(&db, other_scope, kept).len(), 1);
    assert_eq!(
        db.count("extraction_origin"),
        1,
        "no origin moved to the hidden Scope"
    );
    assert_eq!(db.count("llm_origin"), 1);
}
