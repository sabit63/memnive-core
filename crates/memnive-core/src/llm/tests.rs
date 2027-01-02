mod contract;
mod conversations;
mod entity_threshold;
mod helpers;
mod leases;
mod markdown;
mod origins;
mod prompt_cases;
mod prompt_eval;
mod step;

use super::entity::judge::fixtures::{GENERATOR, built, entity, row, target, total_limit};
use super::extraction::Publication;
use super::plan::{PlanFragment, PlanInput};
use super::{
    Built, LlmInputRequest, LlmRequest, LlmWork, LlmWorkList, LlmWorkQuery, PreparedLlmInput,
    SaveLlmOutcome,
    SaveLlmOutcome::{Invalid, Published, Saved, Stale},
    Ticket,
};
use crate::LlmRejection::*;
use crate::ids::{ConversationId, GroupId, InputId, ScopeId, TargetKey};
use crate::testing::{TestDb, TestMemory};
use crate::time::bounds::timestamp;
use crate::{
    Cancel, Error, FailedTargets, Invalid as InvalidInput, InvalidReason, Stage, TimeAxis,
    TimeBound, VectorSubject, VectorSubjectId, VectorTarget,
};
use rusqlite::params;
use serde_json::{Value, json};

const LIMIT: u32 = 65_536;
const EMPTY_PLAN: &str = r#"{"claims":[]}"#;
const EMPTY_CONTENTS: &str = r#"{"topics":[],"entities":[]}"#;

#[test]
fn rejection_codes_are_stable() {
    for (reason, code) in [
        (NoInput, "NO_INPUT"),
        (JsonInvalid, "JSON_INVALID"),
        (IdInvalid, "ID_INVALID"),
        (TextInvalid, "TEXT_INVALID"),
        (UnlistedValue, "UNLISTED_VALUE"),
        (TimeInvalid, "TIME_INVALID"),
        (ChoiceInvalid, "CHOICE_INVALID"),
        (EmptyReferences, "EMPTY_REFERENCES"),
        (UnknownReference, "UNKNOWN_REFERENCE"),
        (DuplicateReference, "DUPLICATE_REFERENCE"),
        (UnrelatedReference, "UNRELATED_REFERENCE"),
        (NameNotGrounded, "NAME_NOT_GROUNDED"),
        (InputHandleInText, "INPUT_HANDLE_IN_TEXT"),
    ] {
        assert_eq!(reason.code(), code, "{reason:?}");
    }
}

#[test]
fn reopening_judgments_is_local_to_the_scope() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let local = db.scope("local");
    let foreign = db.scope("foreign");
    let scopes = [local, foreign];
    let stage = Stage::Entity;
    let response = r#"{"profileId":"p1","name":null}"#;
    for scope in scopes {
        entity(&db, scope, "Shared", None);
        entity(&db, scope, "Shared", None);
        db.mark_judgment_vectors_failed(&target(1), scope);
        let work = list(&db, stage, &[scope], 100);
        assert_eq!(work.len(), 1);
        let ready = prepare(&db, stage, scope, work[0].target_key, LIMIT);
        assert_eq!(save(&db, &ready.ticket, response), Published);
        assert!(list(&db, stage, &[scope], 100).is_empty());
    }
    assert_eq!(
        db.query_i64("SELECT count(*) FROM llm_origin WHERE stage = 'entity'"),
        0
    );

    db.reopen_entity_judgments(local, FailedTargets::Keep, &cancel)
        .unwrap();
    let entity_work = list(&db, Stage::Entity, &scopes, 100);
    assert_eq!(entity_work.len(), 1);
    assert_eq!(entity_work[0].scope_id, local);
}

#[test]
fn reopening_judgments_retries_failed_targets_only_when_asked() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let local = db.scope("local");
    let foreign = db.scope("foreign");
    let stage = Stage::Entity;
    for scope in [local, foreign] {
        entity(&db, scope, "Shared", None);
        entity(&db, scope, "Shared", None);
        db.mark_judgment_vectors_failed(&target(1), scope);
        let work = list(&db, stage, &[scope], 100);
        let ready = prepare(&db, stage, scope, work[0].target_key, LIMIT);
        assert!(db.mark_llm_failed(&ready.ticket, &cancel).unwrap());
        assert!(list(&db, stage, &[scope], 100).is_empty());
    }

    db.reopen_entity_judgments(local, FailedTargets::Keep, &cancel)
        .unwrap();
    assert!(list(&db, stage, &[local], 100).is_empty());

    db.reopen_entity_judgments(local, FailedTargets::Retry, &cancel)
        .unwrap();
    assert_eq!(list(&db, stage, &[local], 100).len(), 1);
    assert!(
        list(&db, stage, &[foreign], 100).is_empty(),
        "other Scopes keep their marks"
    );
}

#[test]
fn reopening_judgments_rejects_unknown_scopes() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    assert!(matches!(
        db.reopen_entity_judgments(ScopeId::random(), FailedTargets::Retry, &cancel),
        Err(Error::UnknownScope)
    ));
    assert_eq!(db.count("llm_judgment_round"), 0);
}

fn memory(
    db: &TestDb,
    scope: ScopeId,
    conversation: ConversationId,
    body: &str,
    occurred_at: Option<i64>,
) -> InputId {
    db.memory_with(&TestMemory {
        conversation_id: Some(conversation),
        occurred_at,
        ..TestMemory::new(scope, body)
    })
}

fn work_query(stage: Stage) -> LlmWorkQuery {
    match stage {
        Stage::Plan => LlmWorkQuery::Plan,
        Stage::Contents => LlmWorkQuery::Contents,
        Stage::Entity => LlmWorkQuery::Entity(target(1)),
    }
}

fn set_saved_times(db: &TestDb, rows: &[(InputId, i64)]) {
    db.write(&Cancel::new(), |writer| {
        for &(id, saved_at) in rows {
            writer.execute(
                "UPDATE memory_input SET saved_at = ? WHERE input_id = ?",
                params![saved_at, id],
            )?;
        }
        Ok(())
    })
    .unwrap();
}

fn list(db: &TestDb, stage: Stage, scopes: &[ScopeId], limit: u32) -> Vec<LlmWork> {
    let query = work_query(stage);
    let listed = db
        .list_llm_work(query, scopes, limit, &Cancel::new())
        .unwrap();
    assert!(
        listed.waiting_for_vectors.is_empty(),
        "{query:?} in {scopes:?}"
    );
    listed.work
}

fn request(stage: Stage, scope_id: ScopeId, target_key: TargetKey, limit: u32) -> LlmInputRequest {
    LlmInputRequest {
        query: work_query(stage),
        scope_id,
        target_key,
        input_limit_bytes: total_limit(stage, limit),
    }
}

fn prepare(
    db: &TestDb,
    stage: Stage,
    scope: ScopeId,
    key: TargetKey,
    limit: u32,
) -> PreparedLlmInput {
    db.prepare_llm_input(&request(stage, scope, key, limit), &Cancel::new())
        .unwrap()
        .unwrap()
}

fn plan(db: &TestDb, prepared: &PreparedLlmInput) -> PlanInput {
    let Built::Plan(prepared) = built(db, prepared) else {
        panic!("expected Plan input");
    };
    prepared.input
}

fn model_value(db: &TestDb, prepared: &PreparedLlmInput) -> Value {
    match built(db, prepared) {
        Built::Plan(prepared) => serde_json::to_value(&prepared.input),
        Built::Contents(prepared) => serde_json::to_value(&prepared.input),
    }
    .unwrap()
}

fn save(db: &TestDb, ticket: &Ticket, response: impl AsRef<str>) -> SaveLlmOutcome {
    db.save_llm_response(ticket, response.as_ref(), GENERATOR, &Cancel::new())
        .unwrap()
}

fn claim(id: &str, text: &str, evidence: &[&str]) -> Value {
    json!({
        "id":id, "text":text, "position":null,
        "validTime":{"from":{"kind":"unknown"},"to":{"kind":"unknown"}},
        "occurredTime":null, "memoryIds":evidence,
    })
}

fn extracted(claims: &[Value]) -> String {
    json!({"claims":claims}).to_string()
}

fn assert_extracted(db: &TestDb, expected: &[InputId]) {
    let mut ids = db.read(&Cancel::new(), |reader| {
        let mut statement = reader.prepare(
            "SELECT m.input_id FROM extraction_done e JOIN memory_input m ON m.row_id = e.input_row_id",
        )?;
        let rows = statement.query_map([], |row| row.get(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<InputId>>>()?)
    }).unwrap();
    let mut expected = expected.to_vec();
    ids.sort_unstable_by_key(|id| *id.as_bytes());
    expected.sort_unstable_by_key(|id| *id.as_bytes());
    assert_eq!(ids, expected);
}

fn organized(id: &str, title: &str) -> String {
    json!({
        "topics":[{"id":"d1","title":title,"category":"semantic","claimIds":[id]}],
        "entities":[{"id":"e1","name":"Example","aliases":[],"description":"Summary",
            "claimIds":[id],"targetClaimIds":[id]}],
    })
    .to_string()
}

/// The table accesses and sorts in the plan of `sql`.
fn access_paths(db: &TestDb, sql: &str, params: &[&dyn rusqlite::ToSql]) -> Vec<String> {
    db.read(&Cancel::new(), |reader| {
        let mut statement = reader.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
        let details = statement.query_map(params, |row| row.get::<_, String>(3))?;
        Ok(details.collect::<rusqlite::Result<Vec<_>>>()?)
    })
    .unwrap()
    .into_iter()
    .filter(|detail| {
        ["SEARCH ", "SCAN ", "USE TEMP B-TREE"]
            .iter()
            .any(|start| detail.starts_with(start))
    })
    .collect()
}

#[test]
fn section_rebuild_queries_use_marker_and_section_indexes() {
    let db = TestDb::new();
    let scope = db.scope("section plan");
    let rebuilds = access_paths(&db, super::extraction::SECTION_REBUILDS_SQL, params![scope]);
    // The whole plan: the queue first, then each Section by its row, and no
    // sort. Reading `section` first would walk every Section of the database.
    assert_eq!(
        rebuilds,
        ["SCAN r", "SEARCH s USING INTEGER PRIMARY KEY (rowid=?)"]
    );

    let claims = access_paths(
        &db,
        super::contents::SECTION_CLAIMS_SQL,
        params![scope, Option::<i64>::None, 1_i64],
    );
    assert!(
        claims
            .iter()
            .any(|detail| detail.contains("claim_by_section")),
        "Section claims should use claim_by_section: {claims:?}"
    );
}

#[test]
fn group_memories_are_read_by_the_conversation_and_input_id_indexes() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let group = GroupId::random();
    let by_group = [
        "SEARCH memory_input USING COVERING INDEX memory_input_by_conversation (scope_id=? AND conversation_id=?)",
        "SEARCH memory_input USING INDEX sqlite_autoindex_memory_input_1 (input_id=?)",
        "SEARCH e USING INTEGER PRIMARY KEY (rowid=?)",
    ];
    let mut expected = vec!["SEARCH m USING INTEGER PRIMARY KEY (rowid=?)"];
    expected.extend(by_group);
    assert_eq!(
        access_paths(
            &db,
            super::extraction::MARK_GROUP_DONE_SQL,
            params![scope, group, 1_i64]
        ),
        expected
    );
    // Each branch reads in time order from its index; no body is sorted.
    let unextracted = "SEARCH e USING INTEGER PRIMARY KEY (rowid=?)";
    assert_eq!(
        access_paths(
            &db,
            super::plan::READ_CHUNK_SQL,
            params![scope, group, 1_i64]
        ),
        [
            "SEARCH m USING INDEX memory_input_by_conversation (scope_id=? AND conversation_id=?)",
            unextracted,
            "SEARCH m USING INDEX sqlite_autoindex_memory_input_1 (input_id=?)",
            unextracted,
        ]
    );
}

#[test]
fn publication_finds_topics_and_entities_by_their_sections() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let group = GroupId::random();
    for (sql, table) in [
        (super::extraction::PUBLISH_TOPICS_SQL, "topic"),
        (super::extraction::PUBLISH_ENTITIES_SQL, "entity"),
    ] {
        assert_eq!(
            access_paths(
                &db,
                sql,
                params![1_i64, scope, group, 1_i64, TestDb::DEFAULT_ENVIRONMENT]
            ),
            [
                format!("SEARCH {table} USING INDEX {table}_by_section (section_row_id=?)"),
                "SEARCH section USING COVERING INDEX section_by_group (scope_id=? AND group_id=?)"
                    .into(),
                "SEARCH section USING INTEGER PRIMARY KEY (rowid=?)".into(),
            ],
            "expected the {table} rows of the published Sections, not a walk over the Scope"
        );
    }
}

#[test]
fn publication_leaves_rows_of_another_scope_that_point_at_its_sections() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let other = db.scope("other");
    let group = GroupId::random();
    db.write(&Cancel::new(), |writer| {
        writer.execute(
            "INSERT INTO section(scope_id, group_id) VALUES (?, ?)",
            params![scope, group],
        )?;
        let section = writer.last_insert_rowid();
        // Rust never writes this mismatch; the publication still must not act on it.
        writer.execute(
            "INSERT INTO topic(topic_id, scope_id, section_row_id, title, category)
             VALUES (?, ?, ?, 'beacon', 'semantic')",
            params![crate::ids::TopicId::random(), other, section],
        )?;
        writer.execute(
            "INSERT INTO entity(entity_id, scope_id, section_row_id, name, name_key)
             VALUES (?, ?, ?, 'Beacon', 'beacon')",
            params![crate::EntityId::random(), other, section],
        )?;
        for publication in [Publication::Group(group), Publication::Section(section)] {
            super::extraction::publish_topics_and_entities(
                writer,
                scope,
                publication,
                TestDb::DEFAULT_ENVIRONMENT,
            )?;
        }
        Ok(())
    })
    .unwrap();
    for table in ["topic", "entity"] {
        assert_eq!(
            db.query_i64(&format!(
                "SELECT count(*) FROM {table} WHERE known_from IS NOT NULL"
            )),
            0,
            "a {table} of another Scope was published"
        );
    }
}

#[test]
fn list_is_scope_qualified_ordered_limited_and_uses_standalone_groups() {
    let db = TestDb::new();
    let a = db.scope("alpha");
    let b = db.scope("beta");
    let conversation = ConversationId::from_bytes([1; 16]);
    let first = memory(&db, a, conversation, "first in alpha", Some(20));
    let second = memory(&db, a, conversation, "second in alpha", Some(10));
    let standalone = db.memory(a, "no conversation");
    set_saved_times(&db, &[(first, 1), (second, 2), (standalone, 3)]);
    memory(&db, b, conversation, "first in beta", None);
    let extracted = db.memory(b, "already finished");
    db.mark_extracted(&[extracted]);
    let group = TargetKey::of_group(conversation.into());
    let standalone_key = TargetKey::of_group(standalone.into());
    let work = list(&db, Stage::Plan, &[b, a, b], 100);
    assert_eq!(work, list(&db, Stage::Plan, &[a, b], 100));
    assert_eq!(list(&db, Stage::Plan, &[a, b], 2), work[..2]);
    let alpha = list(&db, Stage::Plan, &[a], 3);
    assert_eq!(
        alpha.iter().map(|w| w.target_key).collect::<Vec<_>>(),
        [group, standalone_key]
    );
    assert_eq!(list(&db, Stage::Plan, &[b], 100)[0].target_key, group);
    assert_eq!(alpha[0].last_pending_saved_at, Some(2));
    assert!(list(&db, Stage::Contents, &[a, b], 100).is_empty());
    assert!(matches!(
        db.list_llm_work(LlmWorkQuery::Plan, &[a], 0, &Cancel::new()),
        Err(Error::Invalid(_)),
    ));
    assert!(matches!(
        db.list_llm_work(
            LlmWorkQuery::Plan,
            &[ScopeId::from_bytes([0; 16])],
            100,
            &Cancel::new()
        ),
        Err(Error::UnknownScope),
    ));
}

#[test]
fn listing_rejects_a_limit_over_one_hundred_for_every_stage() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let cancel = Cancel::new();
    let target = target(1);
    for query in [
        LlmWorkQuery::Plan,
        LlmWorkQuery::Contents,
        LlmWorkQuery::Entity(target),
    ] {
        assert!(
            matches!(
                db.list_llm_work(query, &[scope], 101, &cancel),
                Err(Error::Invalid(_))
            ),
            "{query:?}"
        );
    }
}

#[test]
fn listing_with_no_scopes_returns_no_work_for_every_stage() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let draft = db.memory(scope, "Draft Memory");
    let planned = prepare(
        &db,
        Stage::Plan,
        scope,
        TargetKey::of_group(draft.into()),
        LIMIT,
    );
    assert_eq!(
        save(
            &db,
            &planned.ticket,
            extracted(&[claim("c1", "Draft Claim", &["m1"])])
        ),
        Saved
    );
    let (_, older, _) = entity(&db, scope, "Beacon", None);
    let (_, newer, _) = entity(&db, scope, "Beacon", None);
    for claim in [older, newer] {
        db.vector(&target(1), VectorSubjectId::Claim(claim), &[1.0, 0.0]);
    }
    db.mark_judgment_vectors_failed(&target(1), scope);
    for stage in Stage::ALL {
        assert!(!list(&db, stage, &[scope], 100).is_empty(), "{stage:?}");
        assert!(list(&db, stage, &[], 100).is_empty(), "{stage:?}");
    }
}

fn judgment_subjects(db: &TestDb, scope: ScopeId, target: &VectorTarget) -> [VectorSubjectId; 5] {
    let (_, first_claim, first_entity) = entity(db, scope, "Beacon", None);
    let (_, second_claim, second_entity) = entity(db, scope, "Beacon", Some("A service"));
    let first_claim = VectorSubjectId::Claim(first_claim);
    let second_claim = VectorSubjectId::Claim(second_claim);
    for claim in [first_claim, second_claim] {
        db.vector(target, claim, &[1.0, 0.0]);
    }
    [
        first_claim,
        second_claim,
        VectorSubjectId::EntityName(first_entity),
        VectorSubjectId::EntityName(second_entity),
        VectorSubjectId::EntityDescription(second_entity),
    ]
}

#[test]
fn judgment_readiness_blocks_entity_prepare_after_a_name_match_is_published() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let cancel = Cancel::new();
    let target = target(1);
    let memory = db.memory(scope, "many independent claims");
    let key = TargetKey::of_group(memory.into());
    let planned = prepare(&db, Stage::Plan, scope, key, LIMIT);
    let text = "large claim ".repeat(92);
    assert_eq!(
        save(
            &db,
            &planned.ticket,
            extracted(&[claim("c1", &text, &["m1"]), claim("c2", &text, &["m1"])])
        ),
        Saved
    );
    let first = prepare(&db, Stage::Contents, scope, key, 1400);
    assert_eq!(
        save(&db, &first.ticket, organized("c1", "Draft section")),
        Saved
    );

    // The unpublished Entity has a lower row ID than the source.
    let (_, _, anchor) = entity(&db, scope, "Anchor", None);
    let (_, _, source) = entity(&db, scope, "Example", None);
    db.entity_pair(scope, anchor, source);
    db.mark_judgment_vectors_failed(&target, scope);
    let listed = list(&db, Stage::Entity, &[scope], 10);
    assert_eq!(listed.len(), 1);
    let request = request(Stage::Entity, scope, listed[0].target_key, LIMIT);
    let before = db.prepare_llm_input(&request, &cancel).unwrap().unwrap();
    assert!(!before.request.unwrap().input.contains("Summary"));

    let last = prepare(&db, Stage::Contents, scope, key, 1400);
    assert_eq!(save(&db, &last.ticket, EMPTY_CONTENTS), Published);
    assert!(
        db.prepare_llm_input(&request, &cancel).unwrap().is_none(),
        "the late Entity needs Vectors before it can enter the input"
    );

    db.mark_judgment_vectors_failed(&target, scope);
    let ready = db.prepare_llm_input(&request, &cancel).unwrap().unwrap();
    assert!(ready.request.unwrap().input.contains("Summary"));
}

#[test]
fn judgment_readiness_reports_waiting_only_for_scopes_with_work() {
    let db = TestDb::new();
    let idle = db.scope("idle");
    let busy = db.scope("busy");
    let cancel = Cancel::new();
    let target = target(1);
    entity(&db, idle, "Only Entity", Some("Its description"));
    judgment_subjects(&db, busy, &target);

    let query = LlmWorkQuery::Entity(target);
    let listed = db.list_llm_work(query, &[idle, busy], 10, &cancel).unwrap();
    assert!(listed.work.is_empty(), "{query:?}");
    assert_eq!(listed.waiting_for_vectors, [busy], "{query:?}");
}

#[test]
fn judgment_listing_waits_for_each_subject_kind_until_its_vector_is_saved() {
    let cancel = Cancel::new();
    let primary = target(1);
    let other = target(2);
    for kind in [
        VectorSubject::Claim,
        VectorSubject::EntityName,
        VectorSubject::EntityDescription,
    ] {
        let db = TestDb::new();
        let scope = db.scope("scope");
        // Judgment pairs already exist through name matching and the other target.
        let subjects = judgment_subjects(&db, scope, &other);
        let missing = subjects
            .iter()
            .copied()
            .find(|id| id.subject() == kind)
            .unwrap();
        for subject in subjects {
            if subject.subject() != VectorSubject::Claim {
                db.vector(&other, subject, &[1.0, 0.0]);
            }
            if subject != missing {
                db.vector(&primary, subject, &[1.0, 0.0]);
            }
        }
        let expected = {
            let query = LlmWorkQuery::Entity(other);
            let listed = db.list_llm_work(query, &[scope], 10, &cancel).unwrap();
            assert_eq!(listed.work.len(), 1, "{query:?}");
            assert!(listed.waiting_for_vectors.is_empty(), "{query:?}");
            listed
        };

        let query = LlmWorkQuery::Entity(primary);
        let listed = db.list_llm_work(query, &[scope], 10, &cancel).unwrap();
        if kind == VectorSubject::Claim {
            // Identity candidates come only from Entity Vectors.
            assert_eq!(listed, expected, "{kind:?} for {query:?}");
            continue;
        }
        assert!(listed.work.is_empty(), "{kind:?} for {query:?}");
        assert_eq!(
            listed.waiting_for_vectors,
            [scope],
            "{kind:?} for {query:?}"
        );

        db.vector(&primary, missing, &[1.0, 0.0]);
        let query = LlmWorkQuery::Entity(primary);
        let listed = db.list_llm_work(query, &[scope], 10, &cancel).unwrap();
        assert_eq!(listed, expected, "{kind:?} for {query:?}");
    }
}

#[test]
fn judgment_listing_accepts_vector_failure_marks_for_its_target() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let cancel = Cancel::new();
    let primary = target(1);
    let other = target(2);
    judgment_subjects(&db, scope, &primary);
    db.mark_judgment_vectors_failed(&other, scope);
    let query = LlmWorkQuery::Entity(primary);
    let listed = db.list_llm_work(query, &[scope], 10, &cancel).unwrap();
    assert!(listed.work.is_empty(), "{query:?}");
    assert_eq!(listed.waiting_for_vectors, [scope], "{query:?}");

    db.mark_judgment_vectors_failed(&primary, scope);
    for query in [LlmWorkQuery::Entity(primary), LlmWorkQuery::Entity(other)] {
        let listed = db.list_llm_work(query, &[scope], 10, &cancel).unwrap();
        assert_eq!(listed.work.len(), 1, "{query:?}");
        assert!(listed.waiting_for_vectors.is_empty(), "{query:?}");
    }
    assert_eq!(db.count("entity_vector"), 0);
    assert_eq!(db.count("entity_candidate"), 1);
}

#[test]
fn judgment_listing_ignores_missing_memory_vectors_and_unpublished_knowledge() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let cancel = Cancel::new();
    let target = target(1);
    judgment_subjects(&db, scope, &target);
    db.mark_judgment_vectors_failed(&target, scope);

    let id = db.memory(scope, "many independent claims");
    let key = TargetKey::of_group(id.into());
    let planned = prepare(&db, Stage::Plan, scope, key, LIMIT);
    let text = "large claim ".repeat(92);
    assert_eq!(
        save(
            &db,
            &planned.ticket,
            extracted(&[claim("c1", &text, &["m1"]), claim("c2", &text, &["m1"])])
        ),
        Saved
    );
    let first = prepare(&db, Stage::Contents, scope, key, 1400);
    assert_eq!(
        save(&db, &first.ticket, organized("c1", "First section")),
        Saved
    );
    assert_eq!(
        db.query_i64(
            "SELECT count(*) FROM entity WHERE known_from IS NULL AND description IS NOT NULL"
        ),
        1
    );
    assert_eq!(db.count("memory_vector"), 0);

    let query = LlmWorkQuery::Entity(target);
    let listed = db.list_llm_work(query, &[scope], 10, &cancel).unwrap();
    assert_eq!(listed.work.len(), 1, "{query:?}");
    assert!(listed.waiting_for_vectors.is_empty(), "{query:?}");
}

#[test]
fn judgment_listing_reports_all_waiting_scopes_even_at_the_limit() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let target = target(1);
    let mut scopes = ["a", "b", "c", "d"].map(|name| db.scope(name));
    scopes.sort_unstable_by_key(|scope| *scope.as_bytes());
    let [before, first, second, after] = scopes;
    for scope in scopes {
        judgment_subjects(&db, scope, &target);
    }
    for scope in [first, second] {
        db.mark_judgment_vectors_failed(&target, scope);
    }
    let requested = [after, second, before, first, after, first];

    let query = LlmWorkQuery::Entity(target);
    let full = db.list_llm_work(query, &requested, 10, &cancel).unwrap();
    let work_scopes: Vec<_> = full.work.iter().map(|work| work.scope_id).collect();
    assert_eq!(work_scopes, [first, second], "{query:?}");
    assert_eq!(full.waiting_for_vectors, [before, after], "{query:?}");

    let limited = db.list_llm_work(query, &requested, 1, &cancel).unwrap();
    assert_eq!(limited.work, full.work[..1], "{query:?}");
    assert_eq!(
        limited.waiting_for_vectors, full.waiting_for_vectors,
        "{query:?}"
    );

    let limited_status = db.llm_work_status(query, &requested, 1, &cancel).unwrap();
    assert_eq!(limited_status.pending_unleased, 1, "{query:?}");
    assert_eq!(
        limited_status.waiting_for_vectors,
        [before, after],
        "{query:?}"
    );
    let full_status = db.llm_work_status(query, &requested, 100, &cancel).unwrap();
    assert_eq!(full_status.pending_unleased, 2, "{query:?}");
    assert_eq!(
        full_status.waiting_for_vectors,
        [before, after],
        "{query:?}"
    );
}

#[test]
fn extraction_listing_does_not_wait_for_vectors() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let cancel = Cancel::new();
    let pending = db.memory(scope, "Ready for Plan");
    let draft = db.memory(scope, "Ready for Contents");
    let draft_key = TargetKey::of_group(draft.into());
    let target = target(1);
    judgment_subjects(&db, scope, &target);
    let plan = prepare(&db, Stage::Plan, scope, draft_key, LIMIT);
    assert_eq!(
        save(
            &db,
            &plan.ticket,
            extracted(&[claim("c1", "Draft Claim", &["m1"])])
        ),
        Saved
    );
    let waiting = db
        .list_llm_work(LlmWorkQuery::Entity(target), &[scope], 10, &cancel)
        .unwrap();
    assert_eq!(waiting.waiting_for_vectors, [scope]);

    for (query, key) in [
        (LlmWorkQuery::Plan, TargetKey::of_group(pending.into())),
        (LlmWorkQuery::Contents, draft_key),
    ] {
        let listed = db.list_llm_work(query, &[scope], 10, &cancel).unwrap();
        assert!(
            listed.work.iter().any(|work| work.target_key == key),
            "{query:?}"
        );
        assert!(listed.waiting_for_vectors.is_empty(), "{query:?}");
    }
}

#[test]
fn judgment_queries_validate_the_target_even_without_work() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let cancel = Cancel::new();
    let target = target(1);
    let query = LlmWorkQuery::Entity(target);
    let listed = db.list_llm_work(query, &[scope], 10, &cancel).unwrap();
    assert_eq!(
        listed,
        LlmWorkList {
            work: Vec::new(),
            waiting_for_vectors: Vec::new()
        }
    );
    assert_eq!(db.count("vector_target"), 0);

    let memory = db.memory(scope, "evidence");
    db.mark_vector_failed(&target, VectorSubjectId::Memory(memory), &cancel)
        .unwrap();
    let errors = |query: LlmWorkQuery| {
        let request = LlmInputRequest {
            query,
            scope_id: scope,
            target_key: TargetKey::of_group(memory.into()),
            input_limit_bytes: LIMIT,
        };
        [
            db.list_llm_work(query, &[scope], 10, &cancel).unwrap_err(),
            db.prepare_llm_input(&request, &cancel).unwrap_err(),
        ]
    };
    for mismatch in [
        VectorTarget {
            dimensions: target.dimensions + 1,
            ..target
        },
        VectorTarget {
            max_chars: target.max_chars + 1,
            ..target
        },
    ] {
        let query = LlmWorkQuery::Entity(mismatch);
        for error in errors(query) {
            assert!(matches!(error, Error::VectorTargetMismatch), "{query:?}");
        }
    }
    for (invalid, field) in [
        (
            VectorTarget {
                dimensions: 0,
                ..target
            },
            "dimensions",
        ),
        (
            VectorTarget {
                max_chars: 0,
                ..target
            },
            "max_chars",
        ),
    ] {
        let query = LlmWorkQuery::Entity(invalid);
        for error in errors(query) {
            assert!(
                matches!(
                    error,
                    Error::Invalid(InvalidInput { field: actual, reason: InvalidReason::OutOfRange }) if actual == field
                ),
                "{query:?}"
            );
        }
    }
}

#[test]
fn plan_applies_the_limit_after_ordering_by_saved_time_scope_and_group() {
    let db = TestDb::new();
    let mut scopes = [db.scope("alpha"), db.scope("beta")];
    scopes.sort_unstable_by_key(|scope| *scope.as_bytes());
    let [a, b] = scopes;
    let group = |byte| ConversationId::from_bytes([byte; 16]);
    let rows = [
        (memory(&db, a, group(3), "latest", Some(1)), 30),
        (memory(&db, a, group(2), "tied second", Some(2)), 20),
        (memory(&db, b, group(1), "earliest", Some(5)), 10),
        (memory(&db, a, group(1), "tied first", Some(4)), 20),
        (memory(&db, b, group(2), "tied across scopes", Some(3)), 20),
    ];
    set_saved_times(&db, &rows);

    let selected = list(&db, Stage::Plan, &[b, a, b], 4);
    assert_eq!(
        selected
            .iter()
            .map(|work| (work.scope_id, work.target_key, work.last_pending_saved_at))
            .collect::<Vec<_>>(),
        [
            (b, TargetKey::of_group(group(1).into()), Some(10)),
            (a, TargetKey::of_group(group(1).into()), Some(20)),
            (a, TargetKey::of_group(group(2).into()), Some(20)),
            (b, TargetKey::of_group(group(2).into()), Some(20)),
        ]
    );
    assert_eq!(list(&db, Stage::Plan, &[a, b], 1), selected[..1]);
}

fn assert_published_environment(db: &TestDb, scope: ScopeId, environment: crate::EnvironmentId) {
    let hits = db
        .find(
            &crate::FindInput {
                scope_ids: vec![scope],
                targets: crate::FindTargets {
                    memory: false,
                    claim: true,
                    topic: true,
                    entity: true,
                },
                ..Default::default()
            },
            &Cancel::new(),
        )
        .unwrap()
        .hits;
    for kind in [
        crate::RecordKind::Claim,
        crate::RecordKind::Topic,
        crate::RecordKind::Entity,
    ] {
        assert!(hits.iter().any(|hit| hit.record.kind() == kind));
    }
    assert!(
        hits.iter()
            .all(|hit| hit.record.environment_id() == environment)
    );
}

#[test]
fn short_conversation_publishes_time_evidence_links_and_fts_together() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let conversation = ConversationId::from_bytes([2; 16]);
    let first_date = timestamp("2026-11-01T03:00:00Z").unwrap();
    let environment_id = db.environment("orchard");
    let second = db.memory_with(&TestMemory {
        environment_id,
        conversation_id: Some(conversation),
        occurred_at: Some(first_date + 10_125),
        ..TestMemory::new(scope, "後から話した")
    });
    let first = db.memory_with(&TestMemory {
        environment_id,
        conversation_id: Some(conversation),
        speaker: Some("担当者"),
        occurred_at: Some(first_date),
        saved_time_zone: "Asia/Tokyo",
        ..TestMemory::new(scope, "😀先に話した")
    });
    let key = TargetKey::of_group(conversation.into());
    let prepared = prepare(&db, Stage::Plan, scope, key, LIMIT);
    let input = plan(&db, &prepared);
    assert_eq!(input.memories[0].text, "😀先に話した");
    assert_eq!(
        input.memories[0].observed_at.as_deref(),
        Some("2026-11-01T12:00:00")
    );
    assert_eq!(input.memories[1].text, "後から話した");
    assert_eq!(
        input.memories[1].observed_at.as_deref(),
        Some("2026-11-01T03:00:10.125")
    );
    assert_eq!(prepared, prepare(&db, Stage::Plan, scope, key, LIMIT));
    assert_eq!(db.count("extraction_draft"), 1);
    assert_eq!(
        db.query_i64("SELECT count(*) FROM extraction_chunk WHERE status='done'"),
        0
    );
    assert_eq!(db.count("claim"), 0);

    let mut timed = claim("c9", "Grapefruit deployment", &["m2", "m1"]);
    timed["position"] = json!("performed");
    timed["validTime"] = json!({
        "from":{"kind":"relative","basisMemoryId":"m1","offsetDays":1},
        "to":{"kind":"absolute","value":"2026-11-03T00:00:00.250"},
    });
    timed["occurredTime"] = json!({"from":"2026-11-01","to":"2026-11-02","basisMemoryId":"m1"});
    let output = extracted(&[timed, claim("c5", "Other finding", &["m2"])]);
    assert_eq!(save(&db, &prepared.ticket, &output), Saved);
    assert_eq!(save(&db, &prepared.ticket, &output), Stale);
    assert_eq!(
        db.query_i64("SELECT count(*) FROM extraction_chunk WHERE status='done'"),
        1
    );
    assert_eq!(
        db.query_i64(
            "SELECT count(*) FROM claim WHERE known_from IS NULL AND section_row_id IS NULL"
        ),
        2
    );
    assert_eq!(db.count("knowledge_text"), 0);
    assert_eq!(db.count("extraction_done"), 0);
    assert!(list(&db, Stage::Plan, &[scope], 100).is_empty());
    assert_eq!(
        list(&db, Stage::Contents, &[scope], 100),
        [LlmWork {
            scope_id: scope,
            target_key: key,
            last_pending_saved_at: None
        }]
    );
    let first_claim = db.query_i64("SELECT min(row_id) FROM claim");
    db.read(&Cancel::new(), |reader| {
        let mut statement = reader.prepare(
            "SELECT m.input_id, e.start_char, e.end_char FROM claim_evidence e
             JOIN memory_input m ON m.row_id = e.input_row_id WHERE claim_row_id = ? ORDER BY position",
        )?;
        let evidence = statement.query_map([first_claim], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<Vec<(InputId, i64, i64)>>>()?;
        assert_eq!(evidence, [(second, 0, 6), (first, 0, 6)]);
        let when = |axis: &str| reader.query_row(
            "SELECT basis_position, resolved_at FROM claim_time WHERE claim_row_id = ? AND axis = ?",
            params![first_claim, axis], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        );
        let stored_value: String = reader.query_row(
            "SELECT value FROM claim_time WHERE claim_row_id = ? AND axis = 'valid_to'",
            [first_claim], |r| r.get(0),
        )?;
        assert_eq!(stored_value, "2026-11-03T00:00:00.250");
        assert_eq!(when("valid_from")?, (1, timestamp("2026-11-01T15:00:00Z").unwrap()));
        assert_eq!(when("valid_to")?, (0, timestamp("2026-11-03T00:00:00.250Z").unwrap()));
        assert_eq!(when("occurred_from")?, (1, timestamp("2026-10-31T15:00:00Z").unwrap()));
        assert_eq!(when("occurred_to")?, (1, timestamp("2026-11-01T15:00:00Z").unwrap()));
        Ok(())
    }).unwrap();
    let contents = prepare(&db, Stage::Contents, scope, key, LIMIT);
    let model = model_value(&db, &contents);
    assert_eq!(model["claims"][0]["id"], "c1");
    assert_eq!(model["claims"][0]["position"], "performed");
    assert_eq!(model["claims"][0]["validFrom"], "2026-11-02");
    assert_eq!(model["claims"][0]["validTo"], "2026-11-03T00:00:00.250");
    assert!(model["claims"][0].get("validTime").is_none());
    assert!(model["claims"][0].get("memoryIds").is_none());
    let output = json!({
        "topics":[{"id":"d1","title":"Citrus","category":"episodic","claimIds":["c2","c1"]}],
        "entities":[{"id":"e1","name":"Orchard","aliases":[],"description":"Botany","claimIds":["c1","c2"],"targetClaimIds":["c1"]}],
    }).to_string();
    assert_eq!(contents, prepare(&db, Stage::Contents, scope, key, LIMIT));
    db.write(&Cancel::new(), |writer| {
        writer.execute(
            "UPDATE claim_time SET resolved_at = resolved_at + 1
             WHERE claim_row_id = ? AND axis = ?",
            params![first_claim, crate::TimeAxis::ValidFrom.as_str()],
        )?;
        Ok(())
    })
    .unwrap();
    let changed = prepare(&db, Stage::Contents, scope, key, LIMIT);
    assert_eq!(changed.request, contents.request);
    assert_ne!(changed.ticket, contents.ticket);
    assert_eq!(save(&db, &contents.ticket, &output), Stale);
    assert_eq!(save(&db, &changed.ticket, &output), Published);
    assert_published_environment(&db, scope, environment_id);
    assert_eq!(save(&db, &changed.ticket, output), Stale);
    assert_eq!(db.count("extraction_done"), 2);
    assert_eq!(db.count("extraction_draft"), 0);
    assert_eq!(db.count("section"), 1);
    assert_eq!(db.count("knowledge_text"), 6);
    assert_eq!(db.query_i64("SELECT count(*) FROM knowledge_fts WHERE terms MATCH 'grapefruit OR citrus OR orchard OR botany'"), 5);
    let entity_id = db
        .read(&Cancel::new(), |reader| {
            Ok(reader.query_row("SELECT entity_id FROM entity", [], |row| {
                row.get::<_, crate::EntityId>(0)
            })?)
        })
        .unwrap();
    let Some(crate::Knowledge::Entity(entity)) = db
        .get_knowledge(
            scope,
            crate::KnowledgeRef::Entity(entity_id),
            i64::MAX,
            &Cancel::new(),
        )
        .unwrap()
    else {
        panic!("expected the published Entity");
    };
    assert_eq!(entity.profile.name.as_deref(), Some(entity.name.as_str()));
    assert_eq!(entity.profile.description, entity.description);
    assert_eq!(entity.profile.members, [entity_id]);
    db.mark_judgment_vectors_failed(&target(1), scope);
    assert!(list(&db, Stage::Entity, &[scope], 100).is_empty());
    let topic_id = db
        .read(&Cancel::new(), |reader| {
            Ok(reader.query_row("SELECT topic_id FROM topic", [], |row| row.get(0))?)
        })
        .unwrap();
    let Some(crate::Knowledge::Topic(topic)) = db
        .get_knowledge(
            scope,
            crate::KnowledgeRef::Topic(topic_id),
            i64::MAX,
            &Cancel::new(),
        )
        .unwrap()
    else {
        panic!("expected the published Topic");
    };
    let texts: Vec<_> = topic
        .claims
        .iter()
        .map(|claim| claim.text.as_str())
        .collect();
    assert_eq!(texts, ["Grapefruit deployment", "Other finding"]);
    assert_eq!(
        db.query_i64("SELECT claim_row_id FROM entity_claim WHERE is_target = 1"),
        first_claim
    );
    assert_eq!(db.query_i64("SELECT count(DISTINCT known_from) FROM (SELECT known_from FROM claim UNION ALL SELECT known_from FROM topic UNION ALL SELECT known_from FROM entity)"), 1);
    assert_eq!(
        db.query_i64("SELECT count(*) FROM claim WHERE known_from IS NOT NULL"),
        2
    );
    assert!(list(&db, Stage::Contents, &[scope], 100).is_empty());
}

#[test]
fn bounded_round_leaves_later_rows_for_the_next_round_even_with_earlier_utterances() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let other_scope = db.scope("other");
    let conversation = ConversationId::from_bytes([3; 16]);
    let first = memory(&db, scope, conversation, "initial", Some(30));
    let other = db.memory(other_scope, "database high water mark");
    let key = TargetKey::of_group(conversation.into());
    let initial = prepare(&db, Stage::Plan, scope, key, LIMIT);
    assert_eq!(
        db.query_i64("SELECT max_input_row_id FROM extraction_draft"),
        db.memory_row(other).unwrap()
    );
    let late = memory(&db, scope, conversation, "arrived later", Some(10));
    assert_eq!(
        save(
            &db,
            &initial.ticket,
            extracted(&[claim("c1", "first Claim", &["m1"])])
        ),
        Saved
    );
    assert!(list(&db, Stage::Plan, &[scope], 100).is_empty());
    let contents = prepare(&db, Stage::Contents, scope, key, LIMIT);
    assert_eq!(
        save(&db, &contents.ticket, organized("c1", "First topic")),
        Published
    );
    assert_eq!(
        db.query_i64("SELECT input_row_id FROM extraction_done"),
        db.memory_row(first).unwrap()
    );
    let old_topic = db.query_i64("SELECT row_id FROM topic");
    let old_entity = db.query_i64("SELECT row_id FROM entity");
    let next = prepare(&db, Stage::Plan, scope, key, LIMIT);
    assert_eq!(
        db.query_i64("SELECT max_input_row_id FROM extraction_draft"),
        db.memory_row(late).unwrap()
    );
    assert_eq!(plan(&db, &next).memories[0].text, "arrived later");
    assert_eq!(plan(&db, &next).memories.len(), 1);
    assert_eq!(
        save(
            &db,
            &next.ticket,
            extracted(&[claim("c1", "another Claim", &["m1"])])
        ),
        Saved
    );
    let contents = prepare(&db, Stage::Contents, scope, key, LIMIT);
    assert_eq!(
        save(&db, &contents.ticket, organized("c1", "Second topic")),
        Published
    );
    assert_eq!(db.count("section"), 2);
    assert_eq!(
        db.query_i64("SELECT row_id FROM topic WHERE title = 'First topic'"),
        old_topic
    );
    assert_eq!(db.query_i64("SELECT min(row_id) FROM entity"), old_entity);
    assert_eq!(db.count("entity"), 2);
    assert_eq!(db.count("extraction_done"), 2);
}

#[test]
fn packs_two_whole_memories_then_reads_the_third_once() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let conversation = ConversationId::from_bytes([4; 16]);
    let a = "文".repeat(50);
    let b = "次".repeat(50);
    let c = "終".repeat(50);
    let first = memory(&db, scope, conversation, &a, Some(10));
    let second = memory(&db, scope, conversation, &b, Some(10));
    let third = memory(&db, scope, conversation, &c, None);
    let key = TargetKey::of_group(conversation.into());

    let full = prepare(&db, Stage::Plan, scope, key, LIMIT);
    let mut expected = plan(&db, &full);
    assert_eq!(expected.memories.pop().unwrap().text, c);
    let expected = expected.markdown();
    let limit = u32::try_from(expected.len()).unwrap();
    let initial = prepare(&db, Stage::Plan, scope, key, limit);
    assert_eq!(initial.request.as_ref().unwrap().input, expected);
    let input = plan(&db, &initial);
    assert_eq!(input.memories.len(), 2);
    for (memory, text) in input.memories.iter().zip([&a, &b]) {
        assert_eq!(&memory.text, text);
        assert!(memory.fragment.is_none());
    }
    let response = extracted(&[
        claim("c1", "first claim", &["m1"]),
        claim("c2", "second claim", &["m2", "m1"]),
    ]);
    assert_eq!(save(&db, &initial.ticket, &response), Saved);
    assert_eq!(save(&db, &initial.ticket, &response), Stale);
    assert_eq!(
        db.query_i64("SELECT input_row_id FROM extraction_chunk_memory JOIN extraction_chunk USING(chunk_row_id) WHERE status='done' ORDER BY chunk_index DESC,position DESC LIMIT 1"),
        db.memory_row(second).unwrap()
    );
    assert_eq!(db.query_i64("SELECT end_char FROM extraction_chunk_memory JOIN extraction_chunk USING(chunk_row_id) WHERE status='done' ORDER BY chunk_index DESC,position DESC LIMIT 1"), 50);
    assert_eq!(
        db.query_i64("SELECT phase='contents' FROM extraction_draft"),
        0
    );
    assert_eq!(list(&db, Stage::Plan, &[scope], 100).len(), 1);

    let next = prepare(&db, Stage::Plan, scope, key, limit);
    assert_eq!(
        next.ticket.chunk,
        Some(db.query_i64("SELECT chunk_row_id FROM extraction_chunk WHERE chunk_index=1"))
    );
    assert_eq!(next, prepare(&db, Stage::Plan, scope, key, limit));
    let input = plan(&db, &next);
    assert_eq!(input.memories.len(), 1);
    assert_eq!(input.memories[0].text, c);
    assert!(input.memories[0].fragment.is_none());
    let response = extracted(&[claim("c1", "third claim", &["m1"])]);
    assert_eq!(save(&db, &next.ticket, &response), Saved);
    assert_eq!(save(&db, &next.ticket, &response), Stale);
    assert_eq!(
        db.query_i64("SELECT count(*) FROM extraction_chunk WHERE status='done'"),
        2
    );
    assert_eq!(
        db.query_i64("SELECT count(*) FROM claim WHERE known_from IS NULL"),
        3
    );
    assert_eq!(db.count("extraction_done"), 0);

    let contents = prepare(&db, Stage::Contents, scope, key, LIMIT);
    assert_eq!(
        model_value(&db, &contents)["claims"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert_eq!(save(&db, &contents.ticket, EMPTY_CONTENTS), Published);
    assert_eq!(
        db.query_i64("SELECT count(*) FROM claim WHERE known_from IS NOT NULL"),
        3
    );
    assert_extracted(&db, &[first, second, third]);
}

#[test]
fn rejects_carryover_field_without_invalidating_a_nonfinal_ticket() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let conversation = ConversationId::from_bytes([8; 16]);
    for text in ["a".repeat(150), "b".repeat(150)] {
        memory(&db, scope, conversation, &text, None);
    }
    let key = TargetKey::of_group(conversation.into());
    let limit = 400;
    let initial = prepare(&db, Stage::Plan, scope, key, limit);
    assert_eq!(plan(&db, &initial).memories.len(), 1);
    let claims = [claim("c1", "supported", &["m1"])];
    for carryover in [json!([]), json!(["m1"])] {
        let response = json!({"claims":claims,"carryoverMemoryIds":carryover});
        assert_eq!(
            save(&db, &initial.ticket, response.to_string()),
            Invalid(JsonInvalid)
        );
        assert_eq!(db.count("extraction_draft"), 1);
        assert_eq!(
            db.query_i64("SELECT count(*) FROM extraction_chunk WHERE status='done'"),
            0
        );
        for table in ["claim", "claim_evidence", "extraction_done"] {
            assert_eq!(db.count(table), 0, "{table}");
        }
    }
    assert_eq!(prepare(&db, Stage::Plan, scope, key, limit), initial);
    assert_eq!(save(&db, &initial.ticket, extracted(&claims)), Saved);
}

#[test]
fn defers_a_whole_memory_even_when_its_prefix_would_fit() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let conversation = ConversationId::from_bytes([9; 16]);
    let first = "first statement";
    let sentence = "次の文。";
    let second = sentence.repeat(25);
    for text in [first, &second] {
        memory(&db, scope, conversation, text, None);
    }
    let key = TargetKey::of_group(conversation.into());
    let full = prepare(&db, Stage::Plan, scope, key, LIMIT);
    let limit = u32::try_from(full.request.as_ref().unwrap().input.len()).unwrap() - 1;
    let mut prefix = plan(&db, &full);
    assert!(full.request.as_ref().unwrap().input.len() > limit as usize);
    prefix.memories[1].text = sentence.into();
    prefix.memories[1].fragment = Some(PlanFragment {
        continues_before: false,
        continues_after: true,
    });
    assert!(prefix.markdown().len() <= limit as usize);

    let initial = prepare(&db, Stage::Plan, scope, key, limit);
    let input = plan(&db, &initial);
    assert_eq!(input.memories.len(), 1);
    assert_eq!(input.memories[0].text, first);
    assert!(input.memories[0].fragment.is_none());
    assert_eq!(save(&db, &initial.ticket, EMPTY_PLAN), Saved);
    let next = prepare(&db, Stage::Plan, scope, key, limit);
    let input = plan(&db, &next);
    assert_eq!(input.memories.len(), 1);
    assert_eq!(input.memories[0].text, second);
    assert!(input.memories[0].fragment.is_none());
    assert_eq!(save(&db, &next.ticket, EMPTY_PLAN), Published);
    assert_eq!(db.count("extraction_done"), 2);
}

#[test]
fn oversized_memory_resumes_without_losing_text_and_publishes_all_evidence() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let conversation = ConversationId::from_bytes([10; 16]);
    let paragraph = "😀界。".repeat(29) + "\n\n";
    let tail = "尾。".repeat(18);
    let body = paragraph.repeat(3) + &tail;
    let following = "following Memory";
    let first = memory(&db, scope, conversation, &body, Some(10));
    let second = memory(&db, scope, conversation, following, Some(11));
    let first_row = db.memory_row(first).unwrap();
    let second_row = db.memory_row(second).unwrap();
    let key = TargetKey::of_group(conversation.into());
    let limit = 550;
    let mut rebuilt = String::new();
    let mut expected_evidence = Vec::new();
    let pieces = [&paragraph, &paragraph, &paragraph, &tail];
    for (index, expected) in pieces.into_iter().enumerate() {
        let last = index + 1 == pieces.len();
        let prepared = prepare(&db, Stage::Plan, scope, key, limit);
        let input = plan(&db, &prepared);
        assert!(prepared.request.as_ref().unwrap().input.len() <= limit as usize);
        assert_eq!(input.memories.len(), if last { 2 } else { 1 });
        let piece = &input.memories[0];
        assert_eq!(&piece.text, expected);
        let fragment = piece.fragment.as_ref().unwrap();
        assert_eq!(fragment.continues_after, !last);
        assert_eq!(fragment.continues_before, !rebuilt.is_empty());
        let start = rebuilt.chars().count() as i64;
        rebuilt.push_str(&piece.text);
        let end = rebuilt.chars().count() as i64;
        expected_evidence.push((first_row, start, end));

        let mut claims = vec![claim("c1", &piece.text, &["m1"])];
        let mut read_position = (first_row, end);
        if last {
            assert_eq!(input.memories[1].text, following);
            assert!(input.memories[1].fragment.is_none());
            claims.push(claim("c2", following, &["m2"]));
            let end = following.chars().count() as i64;
            expected_evidence.push((second_row, 0, end));
            read_position = (second_row, end);
        }
        assert_eq!(save(&db, &prepared.ticket, extracted(&claims)), Saved);
        assert_eq!(
            db.query_i64("SELECT input_row_id FROM extraction_chunk_memory JOIN extraction_chunk USING(chunk_row_id) WHERE status='done' ORDER BY chunk_index DESC,position DESC LIMIT 1"),
            read_position.0
        );
        assert_eq!(
            db.query_i64("SELECT end_char FROM extraction_chunk_memory JOIN extraction_chunk USING(chunk_row_id) WHERE status='done' ORDER BY chunk_index DESC,position DESC LIMIT 1"),
            read_position.1
        );
        assert_eq!(
            db.query_i64("SELECT phase='contents' FROM extraction_draft"),
            i64::from(last)
        );
    }
    assert_eq!(rebuilt, body);
    assert_eq!(db.count("extraction_done"), 0);
    let contents = prepare(&db, Stage::Contents, scope, key, LIMIT);
    assert_eq!(
        model_value(&db, &contents)["claims"]
            .as_array()
            .unwrap()
            .len(),
        5
    );
    assert_eq!(save(&db, &contents.ticket, EMPTY_CONTENTS), Published);
    let evidence = db
        .read(&Cancel::new(), |reader| {
            let mut statement = reader.prepare(
                "SELECT input_row_id, start_char, end_char FROM claim_evidence
             ORDER BY claim_row_id, position",
            )?;
            let rows =
                statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
            Ok(rows.collect::<rusqlite::Result<Vec<(i64, i64, i64)>>>()?)
        })
        .unwrap();
    assert_eq!(evidence, expected_evidence);
    assert_eq!(
        db.query_i64("SELECT count(*) FROM claim WHERE known_from IS NOT NULL"),
        5
    );
    assert_eq!(db.count("extraction_draft"), 0);
    assert_extracted(&db, &[first, second]);
}

#[test]
fn oversized_memory_without_a_conversation_resumes_where_the_last_piece_ended() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let paragraph = "😀界。".repeat(29) + "\n\n";
    let body = paragraph.repeat(2) + &"尾。".repeat(18);
    let id = db.memory(scope, &body);
    let key = TargetKey::of_group(id.into());
    let mut pieces = Vec::new();
    loop {
        assert!(pieces.len() < 5, "the read did not finish: {pieces:#?}");
        let prepared = prepare(&db, Stage::Plan, scope, key, 550);
        let input = plan(&db, &prepared);
        assert_eq!(input.memories.len(), 1);
        pieces.push(input.memories[0].text.clone());
        match save(&db, &prepared.ticket, EMPTY_PLAN) {
            Saved => {}
            outcome => {
                assert_eq!(outcome, Published);
                break;
            }
        }
    }
    assert!(pieces.len() > 1, "the Memory was not split: {pieces:#?}");
    assert_eq!(pieces.concat(), body);
    assert_extracted(&db, &[id]);
}

#[test]
fn plan_cuts_a_grapheme_wider_than_the_limit_at_scalars() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let grapheme = "a".to_owned() + &"\u{0301}".repeat(70);
    let id = db.memory(scope, &grapheme.repeat(2));
    let key = TargetKey::of_group(id.into());
    let full = prepare(&db, Stage::Plan, scope, key, LIMIT);
    let baseline = plan(&db, &full);
    let first_piece = |text: &str| {
        let mut first = baseline.clone();
        first.memories[0].text = text.to_owned();
        first.memories[0].fragment = Some(PlanFragment {
            continues_before: false,
            continues_after: true,
        });
        first.markdown()
    };
    let limit = |input: &str| u32::try_from(input.len()).unwrap();
    let whole = first_piece(&grapheme);
    let exact = prepare(&db, Stage::Plan, scope, key, limit(&whole));
    assert_eq!(exact.request.unwrap().input, whole);

    // One byte less drops the grapheme's last two-byte mark from the piece.
    let cut = first_piece(&grapheme[..grapheme.len() - 2]);
    let smaller = prepare(&db, Stage::Plan, scope, key, limit(&whole) - 1);
    assert_eq!(smaller.request.unwrap().input, cut);

    // Without room for one scalar only the ticket is returned.
    let too_small = prepare(&db, Stage::Plan, scope, key, limit(&first_piece("a")) - 1);
    assert!(too_small.request.is_none());
    assert_eq!(too_small.ticket.stage, Stage::Plan);
    assert_eq!(too_small.ticket.target_key, key);
    assert_eq!(save(&db, &too_small.ticket, EMPTY_PLAN), Invalid(NoInput));
    assert_eq!(db.count("extraction_draft"), 1);
    assert_eq!(
        db.query_i64("SELECT count(*) FROM extraction_chunk WHERE status='done'"),
        0
    );
    assert_eq!(db.count("extraction_done"), 0);
}

#[test]
fn no_claims_publishes_directly_and_never_requires_contents() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let id = db.memory(scope, "no extractable claim");
    let key = TargetKey::of_group(id.into());
    let prepared = prepare(&db, Stage::Plan, scope, key, LIMIT);
    assert_eq!(save(&db, &prepared.ticket, EMPTY_PLAN), Published);
    assert_eq!(save(&db, &prepared.ticket, EMPTY_PLAN), Stale);
    assert_eq!(db.count("extraction_done"), 1);
    assert_eq!(db.count("extraction_draft"), 0);
    assert_eq!(db.count("section"), 0);
    assert_eq!(db.count("knowledge_fts"), 0);
    assert!(list(&db, Stage::Contents, &[scope], 100).is_empty());
    assert!(list(&db, Stage::Plan, &[scope], 100).is_empty());
}

#[test]
fn contents_groups_are_private_until_the_last_response_and_do_not_share_claims() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let id = db.memory(scope, "many independent claims");
    let key = TargetKey::of_group(id.into());
    let prepared = prepare(&db, Stage::Plan, scope, key, LIMIT);
    let text = "large claim ".repeat(92);
    assert_eq!(
        save(
            &db,
            &prepared.ticket,
            extracted(&[claim("c8", &text, &["m1"]), claim("c1", &text, &["m1"])])
        ),
        Saved
    );
    let first = prepare(&db, Stage::Contents, scope, key, 1400);
    assert_eq!(
        model_value(&db, &first)["claims"].as_array().unwrap().len(),
        1
    );
    assert_eq!(
        save(&db, &first.ticket, organized("c2", "Wrong section")),
        Invalid(UnknownReference)
    );
    assert_eq!(
        save(&db, &first.ticket, organized("c1", "First section")),
        Saved
    );
    assert_eq!(db.count("llm_origin"), 2);
    assert_eq!(db.count("extraction_origin"), 2);
    assert_eq!(save(&db, &first.ticket, EMPTY_CONTENTS), Stale);
    assert_eq!(
        db.query_i64("SELECT count(*) FROM extraction_chunk WHERE status='done'"),
        2
    );
    assert_eq!(
        db.query_i64("SELECT claim_row_id FROM extraction_chunk_claim JOIN extraction_chunk USING(chunk_row_id) WHERE status='done' ORDER BY chunk_index DESC,position DESC LIMIT 1"),
        db.query_i64("SELECT min(row_id) FROM claim")
    );
    assert_eq!(
        db.query_i64("SELECT count(*) FROM claim WHERE section_row_id IS NULL"),
        1
    );
    assert_eq!(
        db.query_i64("SELECT count(*) FROM topic WHERE known_from IS NULL"),
        1
    );
    assert_eq!(
        db.query_i64("SELECT count(*) FROM entity WHERE known_from IS NULL"),
        1
    );
    assert_eq!(db.count("knowledge_fts"), 0);
    assert_eq!(db.count("entity_candidate"), 0);
    assert_eq!(db.count("extraction_done"), 0);
    let second = prepare(&db, Stage::Contents, scope, key, 1400);
    assert_eq!(model_value(&db, &second)["claims"][0]["id"], "c2");
    assert_eq!(
        save(&db, &second.ticket, organized("c1", "Wrong section")),
        Invalid(UnknownReference)
    );
    assert_eq!(
        save(&db, &second.ticket, organized("c2", "Second section")),
        Published
    );
    assert_eq!(db.count("llm_origin"), 2);
    assert_eq!(db.count("extraction_origin"), 2);
    assert_eq!(db.count("section"), 2);
    assert_eq!(db.count("topic"), 2);
    assert_eq!(db.count("entity"), 2);
    assert_eq!(db.count("entity_candidate"), 1);
    assert_eq!(db.count("knowledge_fts"), 10);
    assert_eq!(db.count("extraction_done"), 1);
}

#[test]
fn name_candidates_order_entities_by_publication_not_row() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let id = db.memory(scope, "two sections");
    let key = TargetKey::of_group(id.into());
    let prepared = prepare(&db, Stage::Plan, scope, key, LIMIT);
    let text = "large claim ".repeat(92);
    assert_eq!(
        save(
            &db,
            &prepared.ticket,
            extracted(&[claim("c1", &text, &["m1"]), claim("c2", &text, &["m1"])])
        ),
        Saved
    );
    let first = prepare(&db, Stage::Contents, scope, key, 1400);
    assert_eq!(
        save(&db, &first.ticket, organized("c1", "First section")),
        Saved
    );
    let late = db.query_i64("SELECT row_id FROM entity WHERE known_from IS NULL");
    let previous = [(); 6].map(|()| {
        let (_, _, id) = entity(&db, scope, "Example", None);
        row(&db, "entity", "entity_id", id.as_bytes())
    });
    assert!(late < previous[0]);
    assert_eq!(db.count("entity_candidate"), 15);

    let second = prepare(&db, Stage::Contents, scope, key, 1400);
    assert_eq!(save(&db, &second.ticket, EMPTY_CONTENTS), Published);
    let (_, _, next) = entity(&db, scope, "Example", None);
    let next = row(&db, "entity", "entity_id", next.as_bytes());

    let pairs = db
        .read(&Cancel::new(), |reader| {
            let mut statement = reader.prepare(
                "SELECT left_entity_row_id, right_entity_row_id FROM entity_candidate
                 WHERE left_entity_row_id = ?1 OR right_entity_row_id = ?2
                 ORDER BY left_entity_row_id, right_entity_row_id",
            )?;
            let rows =
                statement.query_map(params![late, next], |row| Ok((row.get(0)?, row.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .unwrap();
    let expected: Vec<_> = previous[1..]
        .iter()
        .map(|&peer| (late, peer))
        .chain([(late, next)])
        .chain(previous[2..].iter().map(|&peer| (peer, next)))
        .collect();
    assert_eq!(pairs, expected);
}

#[test]
fn entities_published_together_pair_in_row_order() {
    let db = TestDb::new();
    let scope = db.scope("local");
    let foreign = db.scope("foreign");
    let older = [
        "  EXAMPLE\u{3000}Service ",
        "EXAMPLE SERVICE",
        " Example Service",
        "example SERVICE",
        "Example Service ",
    ];
    for (seed_scope, name) in [(foreign, older[0])]
        .into_iter()
        .chain(older.map(|name| (scope, name)))
    {
        super::entity::judge::fixtures::entity(&db, seed_scope, name, None);
    }
    let memory = db.memory(scope, "new evidence");
    let key = TargetKey::of_group(memory.into());
    let plan = prepare(&db, Stage::Plan, scope, key, LIMIT);
    assert_eq!(
        save(
            &db,
            &plan.ticket,
            extracted(&[claim("c1", "new claim", &["m1"])])
        ),
        Saved
    );
    let contents = prepare(&db, Stage::Contents, scope, key, LIMIT);
    assert_eq!(
        save(
            &db,
            &contents.ticket,
            json!({
                "topics": [],
                "entities": [
                    {"id":"e1","name":"Example Service","aliases":[],"description":null,"claimIds":["c1"],"targetClaimIds":[]},
                    {"id":"e2","name":"example   service","aliases":[],"description":null,"claimIds":["c1"],"targetClaimIds":[]}
                ]
            }).to_string(),
        ),
        Published
    );

    let pairs = db
        .read(&Cancel::new(), |reader| {
            let mut select = reader.prepare(
                "SELECT l.name, r.name FROM entity_candidate AS p
             JOIN entity AS l ON l.row_id = p.left_entity_row_id
             JOIN entity AS r ON r.row_id = p.right_entity_row_id
             WHERE l.scope_id = ? AND r.scope_id = ?
                 AND r.name IN ('Example Service', 'example   service')
             ORDER BY p.right_entity_row_id, p.left_entity_row_id",
            )?;
            Ok(select
                .query_map([scope, scope], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .unwrap();
    let expected: Vec<_> = older
        .into_iter()
        .map(|name| (name, "Example Service"))
        .chain(older[1..].iter().map(|&name| (name, "example   service")))
        .chain([("Example Service", "example   service")])
        .map(|(left, right)| (left.to_owned(), right.to_owned()))
        .collect();
    assert_eq!(pairs, expected);
    assert_eq!(db.count("entity_candidate"), 20);
}

#[test]
fn plan_rejects_bad_schema_references_and_limits_without_writing() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let id = db.memory(scope, "source");
    let prepared = prepare(
        &db,
        Stage::Plan,
        scope,
        TargetKey::of_group(id.into()),
        LIMIT,
    );
    let good = claim("c1", "supported", &["m1"]);
    let mut missing_occurrence_basis = good.clone();
    missing_occurrence_basis["occurredTime"] =
        json!({"from":"2026-03-01","to":"2026-03-02","basisMemoryId":"m2"});
    let mut cases = vec![
        ("{".to_owned(), JsonInvalid),
        ("[[],[]]".to_owned(), JsonInvalid),
        (
            extracted(&[json!(["c1", "text", null, good["validTime"], null, ["m1"]])]),
            JsonInvalid,
        ),
        (extracted(&[claim("c0", "bad ID", &["m1"])]), IdInvalid),
        (extracted(&[good.clone(), good.clone()]), IdInvalid),
        (
            extracted(&[claim("c1", "unknown evidence", &["m2"])]),
            UnknownReference,
        ),
        (extracted(&[missing_occurrence_basis]), UnknownReference),
        (
            extracted(&[claim("c1", "duplicated evidence", &["m1", "m1"])]),
            DuplicateReference,
        ),
        (
            extracted(&[claim("c1", "empty evidence", &[])]),
            EmptyReferences,
        ),
        (extracted(&[claim("c1", "", &["m1"])]), TextInvalid),
        (
            extracted(&[claim("c1", "採用は m2の案", &["m1"])]),
            InputHandleInText,
        ),
        (
            extracted(&[claim("c1", &"界".repeat(5462), &["m1"])]),
            TextInvalid,
        ),
        (
            extracted(&[claim("c1", "text\0text", &["m1"])]),
            TextInvalid,
        ),
        (
            r#"{"claims":[],"carryoverMemoryIds":["m1"]}"#.to_owned(),
            JsonInvalid,
        ),
    ];
    for removed in ["position", "occurredTime"] {
        let mut bad = good.clone();
        bad.as_object_mut().unwrap().remove(removed);
        cases.push((extracted(&[bad]), JsonInvalid));
    }
    for (field, invalid, reason) in [
        ("position", json!("rumored"), UnlistedValue),
        (
            "validTime",
            json!([{"kind":"unknown"},{"kind":"unknown"}]),
            JsonInvalid,
        ),
        (
            "occurredTime",
            json!(["2026-11-01", "2026-11-02", "m1"]),
            JsonInvalid,
        ),
    ] {
        let mut bad = good.clone();
        bad[field] = invalid;
        cases.push((extracted(&[bad]), reason));
    }
    for (invalid_bound, reason) in [
        (json!(["unknown"]), JsonInvalid),
        (json!({"kind":"unknown","extra":true}), JsonInvalid),
        (
            json!({"kind":"relative","basisMemoryId":"m2","offsetDays":1}),
            UnknownReference,
        ),
        (
            json!({"kind":"relative","basisMemoryId":"m1","offsetDays":"1"}),
            JsonInvalid,
        ),
        (
            json!({"kind":"relative","basisMemoryId":"m1","offsetDays":1.5}),
            JsonInvalid,
        ),
        (
            json!({"kind":"relative","basisMemoryId":"m1","offsetDays":9_007_199_254_740_992_i64}),
            JsonInvalid,
        ),
        (json!({"kind":"absolute","value":"2026-02-30"}), TimeInvalid),
        (
            json!({"kind":"absolute","value":"2026-03-01t08:00:00z"}),
            TimeInvalid,
        ),
        (
            json!({"kind":"absolute","value":"2026-03-01T08:00:00Z"}),
            TimeInvalid,
        ),
        (
            json!({"kind":"absolute","value":"2026-03-01T08:00:00.125+09:00"}),
            TimeInvalid,
        ),
    ] {
        let mut bad = good.clone();
        bad["validTime"]["from"] = invalid_bound;
        cases.push((extracted(&[bad]), reason));
    }
    for (from, to) in [
        ("2026-03-01T08:00:00Z", "2026-03-02"),
        ("2026-03-01", "2026-03-02T08:00:00+09:00"),
        ("2026-03-02", "2026-03-01"),
    ] {
        let mut bad = good.clone();
        bad["occurredTime"] = json!({"from":from,"to":to,"basisMemoryId":"m1"});
        cases.push((extracted(&[bad]), TimeInvalid));
    }
    for (response, reason) in cases {
        assert_eq!(
            save(&db, &prepared.ticket, &response),
            Invalid(reason),
            "{response}"
        );
        assert_eq!(db.count("extraction_draft"), 1);
        assert_eq!(
            db.query_i64("SELECT count(*) FROM extraction_chunk WHERE status='done'"),
            0
        );
        assert_eq!(db.count("claim"), 0);
        assert_eq!(db.count("extraction_done"), 0);
    }
    assert_eq!(save(&db, &prepared.ticket, extracted(&[good])), Saved);
}

#[test]
fn plan_rejects_time_bases_in_the_input_but_outside_the_claim_evidence() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let conversation = ConversationId::random();
    memory(&db, scope, conversation, "First Memory", None);
    memory(&db, scope, conversation, "Second Memory", Some(0));
    let key = TargetKey::of_group(conversation.into());
    let prepared = prepare(&db, Stage::Plan, scope, key, LIMIT);
    let input = plan(&db, &prepared);
    assert_eq!(input.memories.len(), 2);
    assert_eq!(input.memories[1].id, "m2");

    let good = claim("c1", "supported", &["m1"]);
    let mut relative = good.clone();
    relative["validTime"]["from"] = json!({"kind":"relative","basisMemoryId":"m2","offsetDays":1});
    let mut occurred = good;
    occurred["occurredTime"] = json!({"from":"2026-03-01","to":"2026-03-02","basisMemoryId":"m2"});
    for response in [relative, occurred] {
        assert_eq!(
            save(
                &db,
                &prepared.ticket,
                extracted(std::slice::from_ref(&response))
            ),
            Invalid(UnrelatedReference),
            "{response}"
        );
        assert_eq!(db.count("extraction_draft"), 1);
        assert_eq!(
            db.query_i64("SELECT count(*) FROM extraction_chunk WHERE status='done'"),
            0
        );
        assert_eq!(db.count("claim"), 0);
        assert_eq!(db.count("extraction_done"), 0);
    }
}

#[test]
fn plan_saves_claim_text_at_the_exact_utf8_byte_limit() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let id = db.memory(scope, "source");
    let prepared = prepare(
        &db,
        Stage::Plan,
        scope,
        TargetKey::of_group(id.into()),
        LIMIT,
    );
    let text = "界".repeat(5_461) + "!";
    assert_eq!(text.len(), 16_384);
    assert_eq!(
        save(
            &db,
            &prepared.ticket,
            extracted(&[claim("c1", &text, &["m1"])])
        ),
        Saved
    );
    let stored: String = db
        .read(&Cancel::new(), |reader| {
            Ok(reader.query_row("SELECT text FROM claim", [], |row| row.get(0))?)
        })
        .unwrap();
    assert_eq!(stored, text);
}

#[test]
fn plan_saves_equal_and_reversed_absolute_validity_bounds() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let id = db.memory_with(&TestMemory {
        saved_time_zone: "Asia/Tokyo",
        ..TestMemory::new(scope, "source")
    });
    let prepared = prepare(
        &db,
        Stage::Plan,
        scope,
        TargetKey::of_group(id.into()),
        LIMIT,
    );
    let start = "2026-03-02";
    let cases = [
        ("equal", start, "2026-03-01T15:00:00Z"),
        ("reversed", "2026-03-01", "2026-02-28T15:00:00Z"),
    ];
    let claims = cases
        .iter()
        .enumerate()
        .map(|(index, (text, end, _))| {
            let mut claim = claim(&format!("c{}", index + 1), text, &["m1"]);
            claim["validTime"] = json!({
                "from":{"kind":"absolute","value":start},
                "to":{"kind":"absolute","value":end},
            });
            claim
        })
        .collect::<Vec<_>>();
    assert_eq!(save(&db, &prepared.ticket, extracted(&claims)), Saved);
    db.read(&Cancel::new(), |reader| {
        let mut query = reader.prepare(
            "SELECT t.kind, t.value, t.basis_position, t.resolved_at, t.offset_days
             FROM claim_time t JOIN claim c ON c.row_id = t.claim_row_id
             WHERE c.text = ? AND t.axis = ?",
        )?;
        for (text, end, resolved_end) in cases {
            for (axis, value, resolved) in [
                (TimeAxis::ValidFrom, start, "2026-03-01T15:00:00Z"),
                (TimeAxis::ValidTo, end, resolved_end),
            ] {
                let resolved = timestamp(resolved).unwrap();
                let expected = TimeBound::Absolute {
                    value: value.into(),
                    basis: 0,
                    resolved_at: Some(resolved),
                };
                let stored = query.query_row(params![text, axis.as_str()], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, Option<i64>>(4)?,
                    ))
                })?;
                assert_eq!(
                    stored,
                    (expected.kind().into(), value.into(), 0, resolved, None),
                    "{text} {axis:?}"
                );
            }
        }
        Ok(())
    })
    .unwrap();
}

#[test]
fn contents_rejects_bad_schema_references_and_limits_without_creating_a_section() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let id = db.memory(scope, "source");
    let key = TargetKey::of_group(id.into());
    let first = prepare(&db, Stage::Plan, scope, key, LIMIT);
    assert_eq!(
        save(
            &db,
            &first.ticket,
            extracted(&[claim("c1", "one", &["m1"]), claim("c2", "two", &["m1"])])
        ),
        Saved
    );
    let prepared = prepare(&db, Stage::Contents, scope, key, LIMIT);
    let good: Value = serde_json::from_str(&organized("c1", "title")).unwrap();
    let mut bad = vec![
        (json!([[], []]), JsonInvalid),
        (
            json!({"topics":[["d1","title","semantic",["c1"]]],"entities":[]}),
            JsonInvalid,
        ),
        (
            json!({"topics":[],"entities":[["e1","name",[],null,["c1"],[]]]}),
            JsonInvalid,
        ),
    ];
    for (pointer, value, reason) in [
        ("/topics/0/title", json!("😀".repeat(513)), TextInvalid),
        ("/topics/0/title", json!(""), TextInvalid),
        ("/topics/0/title", json!("one\0two"), TextInvalid),
        ("/topics/0/title", json!("m2の案"), InputHandleInText),
        ("/topics/0/category", json!("unknown"), UnlistedValue),
        ("/topics/0/claimIds", json!([]), EmptyReferences),
        (
            "/topics/0/claimIds",
            json!(["c1", "c1"]),
            DuplicateReference,
        ),
        ("/topics/0/id", json!("d0"), IdInvalid),
        ("/topics/0/id", json!("x1"), IdInvalid),
        ("/entities/0/name", json!("😀".repeat(513)), TextInvalid),
        ("/entities/0/name", json!(""), TextInvalid),
        ("/entities/0/name", json!("   "), TextInvalid),
        ("/entities/0/name", json!("one\0two"), TextInvalid),
        ("/entities/0/name", json!("c6"), InputHandleInText),
        ("/entities/0/aliases", json!(null), JsonInvalid),
        ("/entities/0/aliases", json!([""]), TextInvalid),
        ("/entities/0/aliases", json!(["　 "]), TextInvalid),
        ("/entities/0/aliases", json!(["a\0b"]), TextInvalid),
        (
            "/entities/0/aliases",
            json!(["界".repeat(513)]),
            TextInvalid,
        ),
        ("/entities/0/aliases", json!(["対象 c1"]), InputHandleInText),
        ("/entities/0/aliases", json!(["two"]), NameNotGrounded),
        ("/entities/0/aliases", json!(["oe"]), NameNotGrounded),
        ("/entities/0/aliases", json!(["ONE"]), NameNotGrounded),
        (
            "/entities/0/description",
            json!("m2の案"),
            InputHandleInText,
        ),
        (
            "/entities/0/description",
            json!("界".repeat(5462)),
            TextInvalid,
        ),
        ("/entities/0/description", json!(""), TextInvalid),
        ("/entities/0/description", json!("one\0two"), TextInvalid),
        (
            "/entities/0/targetClaimIds",
            json!(["c9"]),
            UnknownReference,
        ),
        ("/entities/0/claimIds", json!(["c9"]), UnknownReference),
        ("/entities/0/id", json!("e00"), IdInvalid),
    ] {
        let mut response = good.clone();
        *response.pointer_mut(pointer).unwrap() = value;
        bad.push((response, reason));
    }
    for field in ["description", "aliases"] {
        let mut missing = good.clone();
        missing["entities"][0]
            .as_object_mut()
            .unwrap()
            .remove(field);
        bad.push((missing, JsonInvalid));
    }
    let mut extra_field = good.clone();
    extra_field["topics"][0]["body"] = json!("not in the schema");
    bad.push((extra_field, JsonInvalid));
    let mut duplicate = good.clone();
    duplicate["topics"] = json!([good["topics"][0], good["topics"][0]]);
    bad.push((duplicate, IdInvalid));
    let mut duplicate = good.clone();
    duplicate["entities"] = json!([good["entities"][0], good["entities"][0]]);
    bad.push((duplicate, IdInvalid));
    let mut empty_claims = good.clone();
    empty_claims["entities"][0]["claimIds"] = json!([]);
    empty_claims["entities"][0]["targetClaimIds"] = json!([]);
    bad.push((empty_claims, EmptyReferences));
    let mut blank_name_without_claims = good.clone();
    blank_name_without_claims["entities"][0]["name"] = json!("   ");
    blank_name_without_claims["entities"][0]["claimIds"] = json!([]);
    blank_name_without_claims["entities"][0]["targetClaimIds"] = json!([]);
    bad.push((blank_name_without_claims, TextInvalid));
    for (response, reason) in bad {
        assert_eq!(
            save(&db, &prepared.ticket, response.to_string()),
            Invalid(reason),
            "{response}"
        );
        assert_eq!(db.count("section"), 0);
        assert_eq!(db.count("topic"), 0);
        assert_eq!(db.count("entity"), 0);
        assert_eq!(
            db.query_i64("SELECT count(*) FROM extraction_chunk WHERE status='done'"),
            1
        );
    }
    assert_eq!(
        save(&db, &prepared.ticket, organized("c1", &"😀".repeat(512))),
        Published
    );
}

#[test]
fn contents_entity_names_must_share_alphanumeric_characters_with_referenced_claims() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let id = db.memory(scope, "source");
    let key = TargetKey::of_group(id.into());
    let plan = prepare(&db, Stage::Plan, scope, key, LIMIT);
    assert_eq!(
        save(
            &db,
            &plan.ticket,
            extracted(&[
                claim("c1", "「汐針」は流量センサーです。", &["m1"]),
                claim(
                    "c2",
                    "2027年2月14日の開館前に、搬入口の非常灯を一斉に点検する予定である。",
                    &["m1"],
                ),
                claim("c3", "vault-p is next to the entrance.", &["m1"]),
            ])
        ),
        Saved
    );
    let prepared = prepare(&db, Stage::Contents, scope, key, LIMIT);
    let Built::Contents(contents) = built(&db, &prepared) else {
        panic!("expected Contents input");
    };
    let accepted = |response: &str| {
        db.write(&Cancel::new(), |writer| {
            super::contents::accepts_response(writer, &contents.input, response)
        })
        .unwrap()
    };

    for (name, claim_id, reason) in [
        ("x", "c1", NameNotGrounded),
        (" \t\u{2003}", "c1", TextInvalid),
        ("q", "c3", NameNotGrounded),
        ("９", "c3", NameNotGrounded),
    ] {
        let response = json!({
            "topics": [],
            "entities": [{"id":"e1", "name":name, "aliases":[],"description":null,
                          "claimIds":[claim_id], "targetClaimIds":[]}],
        })
        .to_string();
        assert!(!accepted(&response), "{response}");
        assert_eq!(
            save(&db, &prepared.ticket, &response),
            Invalid(reason),
            "{response}"
        );
        assert_eq!(db.count("section"), 0);
        assert_eq!(db.count("entity"), 0);
    }

    let response = json!({
        "topics": [],
        "entities": [
            {"id":"e1", "name":"2027年2月14日開館前の非常灯一斉点検", "aliases":[],"description":null,
             "claimIds":["c1", "c2"], "targetClaimIds":[]},
            {"id":"e2", "name":"VAULT-P", "aliases":[],"description":null,
             "claimIds":["c3"], "targetClaimIds":[]},
            {"id":"e3", "name":"ＶＡＵＬＴ－Ｐ", "aliases":[],"description":null,
             "claimIds":["c3"], "targetClaimIds":[]},
            {"id":"e4", "name":"🚧", "aliases":[],"description":null,
             "claimIds":["c1"], "targetClaimIds":[]},
            {"id":"e5", "name":"２", "aliases":[],"description":null,
             "claimIds":["c2"], "targetClaimIds":[]},
        ],
    })
    .to_string();
    assert!(accepted(&response), "{response}");
    assert_eq!(save(&db, &prepared.ticket, &response), Published);
    assert_eq!(db.count("entity"), 5);
}

#[test]
fn contents_adds_targets_missing_from_claim_ids_and_merges_repeated_targets() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let id = db.memory(scope, "source");
    let key = TargetKey::of_group(id.into());
    let plan = prepare(&db, Stage::Plan, scope, key, LIMIT);
    assert_eq!(
        save(
            &db,
            &plan.ticket,
            extracted(&[
                claim("c1", "「汐針」は流量センサーです。", &["m1"]),
                claim("c2", "vault-p is next to the entrance.", &["m1"]),
            ])
        ),
        Saved
    );
    let prepared = prepare(&db, Stage::Contents, scope, key, LIMIT);
    let Built::Contents(contents) = built(&db, &prepared) else {
        panic!("expected Contents input");
    };
    let accepts = |response: &str| {
        db.write(&Cancel::new(), |writer| {
            super::contents::accepts_response(writer, &contents.input, response)
        })
        .unwrap()
    };
    let response = |targets: Value| {
        json!({
            "topics": [],
            "entities": [{"id":"e1", "name":"VAULT-P", "aliases":[],"description":null,
                          "claimIds":["c1"], "targetClaimIds":targets}],
        })
        .to_string()
    };

    let without_target = response(json!([]));
    assert!(!accepts(&without_target));
    assert_eq!(
        save(&db, &prepared.ticket, &without_target),
        Invalid(NameNotGrounded)
    );
    assert_eq!(db.count("section"), 0);
    assert_eq!(db.count("entity"), 0);

    let with_repeated_target = response(json!(["c2", "c2"]));
    assert!(accepts(&with_repeated_target));
    assert_eq!(
        save(&db, &prepared.ticket, &with_repeated_target),
        Published
    );
    assert_eq!(db.count("entity_claim"), 2);
    for (text, is_target) in [
        ("「汐針」は流量センサーです。", 0),
        ("vault-p is next to the entrance.", 1),
    ] {
        assert_eq!(
            db.query_i64(&format!(
                "SELECT ec.is_target FROM entity_claim ec
                 JOIN claim c ON c.row_id = ec.claim_row_id WHERE c.text = '{text}'"
            )),
            is_target
        );
    }
}

#[test]
fn a_section_rebuild_returns_no_partial_input_and_its_ticket_tracks_the_second_claim() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let conversation = ConversationId::random();
    let [original, first, second] = ["Original evidence", "First evidence", "Second evidence"]
        .map(|text| memory(&db, scope, conversation, text, None));
    db.mark_extracted(&[original, first, second]);
    for (text, evidence) in [
        ("Original Claim", original),
        ("First remaining Claim", first),
        ("Second remaining Claim", second),
    ] {
        let _ = db.claim(scope, text, &[evidence]);
    }
    let key = TargetKey::of_section(db.query_i64("SELECT row_id FROM section"));
    let cancel = Cancel::new();
    assert_eq!(db.forget(scope, &[original], &cancel).unwrap(), [original]);

    let full = prepare(&db, Stage::Contents, scope, key, LIMIT);
    let Built::Contents(full_input) = built(&db, &full) else {
        panic!("expected a Contents input");
    };
    let mut prefix = full_input.input;
    assert_eq!(
        prefix
            .claims
            .iter()
            .map(|claim| claim.text.as_str())
            .collect::<Vec<_>>(),
        ["First remaining Claim", "Second remaining Claim"]
    );
    prefix.claims.truncate(1);
    let first_only = prefix.markdown();
    assert!(first_only.len() < full.request.unwrap().input.len());
    let limit = first_only.len().try_into().unwrap();
    let partial = prepare(&db, Stage::Contents, scope, key, limit);
    assert!(partial.request.is_none());
    // This tighter limit still produces only a ticket after the second Claim is removed.
    let too_small = prepare(&db, Stage::Contents, scope, key, limit - 1);
    assert!(too_small.request.is_none());

    assert_eq!(db.forget(scope, &[second], &cancel).unwrap(), [second]);
    let next = prepare(&db, Stage::Contents, scope, key, limit);
    assert_eq!(next.request.unwrap().input, first_only);
    assert!(!db.mark_llm_failed(&partial.ticket, &cancel).unwrap());
    assert!(
        prepare(&db, Stage::Contents, scope, key, limit - 1)
            .request
            .is_none()
    );
    assert!(!db.mark_llm_failed(&too_small.ticket, &cancel).unwrap());
}

#[test]
fn contents_prioritizes_all_section_repairs_before_drafts_and_respects_limit() {
    let db = TestDb::new();
    let mut scopes = [db.scope("a"), db.scope("b")];
    scopes.sort_unstable_by_key(|scope| *scope.as_bytes());
    let cancel = Cancel::new();
    let [later, earlier] = [scopes[1], scopes[0]].map(|scope| {
        let rebuilds = [3, 4].map(|seed| {
            let conversation = ConversationId::from_bytes([seed; 16]);
            let removed = memory(&db, scope, conversation, "Removed", None);
            let kept = memory(&db, scope, conversation, "Kept", None);
            db.mark_extracted(&[removed, kept]);
            let _ = db.claim(scope, "Old Claim", &[removed]);
            let _ = db.claim(scope, "Surviving Claim", &[kept]);
            let key = TargetKey::of_section(db.query_i64("SELECT max(row_id) FROM section"));
            assert_eq!(db.forget(scope, &[removed], &cancel).unwrap(), [removed]);
            key
        });
        let [second, first] = [2, 1].map(|seed| {
            let conversation = ConversationId::from_bytes([seed; 16]);
            let _ = memory(&db, scope, conversation, "Draft Memory", None);
            let key = TargetKey::of_group(conversation.into());
            let plan = prepare(&db, Stage::Plan, scope, key, LIMIT);
            assert_eq!(
                save(
                    &db,
                    &plan.ticket,
                    extracted(&[claim("c1", "Draft Claim", &["m1"])])
                ),
                Saved
            );
            key
        });
        [first, second]
            .into_iter()
            .chain(rebuilds)
            .map(|target_key| LlmWork {
                scope_id: scope,
                target_key,
                last_pending_saved_at: None,
            })
            .collect::<Vec<_>>()
    });

    let expected = [&earlier[2..], &later[2..], &earlier[..2], &later[..2]].concat();
    let scopes = [scopes[1], scopes[0]];
    assert_eq!(list(&db, Stage::Contents, &scopes, 100), expected);
    assert_eq!(list(&db, Stage::Contents, &scopes, 3), expected[..3]);
    assert_eq!(list(&db, Stage::Contents, &scopes, 5), expected[..5]);
}

#[test]
fn forget_rebuilds_only_surviving_claims_and_invalidates_the_previous_section_ticket() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let conversation = ConversationId::from_bytes([5; 16]);
    let environment_id = db.environment("field");
    let [a, b, c] = ["A", "B", "C"].map(|body| {
        db.memory_with(&TestMemory {
            environment_id,
            conversation_id: Some(conversation),
            ..TestMemory::new(scope, body)
        })
    });
    db.mark_extracted(&[a, b, c]);
    let ca = db.claim(scope, "Claim A", &[a]);
    let cb = db.claim(scope, "Claim B", &[b]);
    let cc = db.claim(scope, "Claim C", &[c]);
    let _ = db.topic(scope, "Old topic", &[ca, cb, cc]);
    let _ = db.entity(
        scope,
        "Old entity",
        None,
        &[(ca, true), (cb, false), (cc, false)],
    );
    let original_known_from = db.query_i64("SELECT known_from FROM claim WHERE text = 'Claim C'");
    let section = db.query_i64("SELECT row_id FROM section");
    let key = TargetKey::of_section(section);
    let cancel = Cancel::new();
    assert_eq!(db.forget(scope, &[a], &cancel).unwrap(), [a]);
    let mark = LlmWork {
        scope_id: scope,
        target_key: key,
        last_pending_saved_at: None,
    };
    assert_eq!(
        list(&db, Stage::Contents, &[scope], 100),
        std::slice::from_ref(&mark)
    );
    let too_small = prepare(&db, Stage::Contents, scope, key, 124);
    assert!(too_small.request.is_none());
    assert!(db.mark_llm_failed(&too_small.ticket, &cancel).unwrap());
    assert!(list(&db, Stage::Contents, &[scope], 100).is_empty());
    assert_eq!(
        db.clear_llm_failures(Stage::Contents, scope, &cancel)
            .unwrap(),
        1
    );
    let prepared = prepare(&db, Stage::Contents, scope, key, LIMIT);
    let model = model_value(&db, &prepared);
    assert_eq!(model["claims"].as_array().unwrap().len(), 2);
    assert_eq!(model["claims"][0]["text"], "Claim B");
    assert_eq!(model["claims"][1]["text"], "Claim C");
    assert_eq!(db.count("extraction_draft"), 0);
    assert_eq!(db.count("topic"), 0);
    assert_eq!(db.count("entity"), 0);
    assert_eq!(db.count("knowledge_fts"), 2);
    assert_eq!(db.forget(scope, &[b], &cancel).unwrap(), [b]);
    assert_eq!(save(&db, &prepared.ticket, EMPTY_CONTENTS), Stale);
    assert_eq!(db.count("llm_origin"), 0);
    assert!(!db.mark_llm_failed(&prepared.ticket, &cancel).unwrap());
    assert_eq!(list(&db, Stage::Contents, &[scope], 100), [mark]);
    let next = prepare(&db, Stage::Contents, scope, key, LIMIT);
    let model = model_value(&db, &next);
    assert_eq!(model["claims"].as_array().unwrap().len(), 1);
    assert_eq!(model["claims"][0]["text"], "Claim C");
    assert_eq!(
        save(&db, &next.ticket, organized("c1", "New topic")),
        Published
    );
    assert_published_environment(&db, scope, environment_id);
    assert_eq!(save(&db, &next.ticket, EMPTY_CONTENTS), Stale);
    assert_eq!(
        origins::origins(&db, scope, conversation.into()),
        [(
            "contents".into(),
            super::prompt::for_stage(Stage::Contents).fingerprint(),
            GENERATOR,
        )]
    );
    assert_eq!(db.count("section_rebuild"), 0);
    assert_eq!(db.count("extraction_draft"), 0);
    assert_eq!(db.count("claim"), 1);
    assert_eq!(
        db.query_i64("SELECT known_from FROM claim"),
        original_known_from
    );
    assert_eq!(db.query_i64("SELECT section_row_id FROM topic"), section);
    assert_eq!(db.query_i64("SELECT section_row_id FROM entity"), section);
    assert_eq!(
        db.query_i64("SELECT count(*) FROM topic WHERE known_from IS NOT NULL"),
        1
    );
    assert_eq!(
        db.query_i64(
            "SELECT count(*) FROM knowledge_fts WHERE terms MATCH 'new OR example OR summary'"
        ),
        4
    );
    assert!(list(&db, Stage::Contents, &[scope], 100).is_empty());
    assert!(list(&db, Stage::Plan, &[scope], 100).is_empty());
}

#[test]
fn rebuilding_a_section_publishes_new_name_pairs_after_forgetting_old_ones() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let conversation = ConversationId::random();
    let erased = memory(&db, scope, conversation, "erased", None);
    let kept = memory(&db, scope, conversation, "kept", None);
    let other = db.memory(scope, "other");
    db.mark_extracted(&[erased, kept, other]);
    let erased_claim = db.claim(scope, "erased claim", &[erased]);
    let kept_claim = db.claim(scope, "kept claim", &[kept]);
    let other_claim = db.claim(scope, "other claim", &[other]);
    let original = db.entity(
        scope,
        "Example",
        None,
        &[(erased_claim, true), (kept_claim, false)],
    );
    let old_alias = db.entity_alias(original, "erased");
    db.vector(
        &target(1),
        VectorSubjectId::EntityAlias(old_alias),
        &[1.0, 0.0],
    );
    db.mark_vector_failed(
        &target(2),
        VectorSubjectId::EntityAlias(old_alias),
        &Cancel::new(),
    )
    .unwrap();
    let _ = db.entity(scope, "  EXAMPLE ", None, &[(other_claim, true)]);
    db.mark_judgment_vectors_failed(&target(1), scope);
    let work = list(&db, Stage::Entity, &[scope], 10);
    assert_eq!(work.len(), 1);
    let cancel = Cancel::new();
    assert_eq!(db.forget(scope, &[erased], &cancel).unwrap(), [erased]);
    assert_eq!(db.count("entity_candidate"), 0);
    assert_eq!(
        db.query_i64("SELECT count(*) FROM pragma_foreign_key_check"),
        0
    );

    let rebuild = list(&db, Stage::Contents, &[scope], 10);
    assert_eq!(rebuild.len(), 1);
    let contents = prepare(&db, Stage::Contents, scope, rebuild[0].target_key, LIMIT);
    for table in [
        "entity_alias",
        "entity_alias_vector",
        "entity_alias_vector_failure",
    ] {
        assert_eq!(db.count(table), 0, "{table}");
    }
    let mut reply: Value = serde_json::from_str(&organized("c1", "Rebuilt topic")).unwrap();
    reply["entities"][0]["aliases"] = json!(["kept"]);
    assert_eq!(save(&db, &contents.ticket, reply.to_string()), Published);
    assert_eq!(db.query_i64(
        "SELECT count(*) FROM entity_alias a JOIN knowledge_text k ON k.record_row_id = a.row_id
         WHERE k.kind = 'entity_alias' AND a.name = 'kept'"
    ), 1);
    db.mark_judgment_vectors_failed(&target(1), scope);
    let next = list(&db, Stage::Entity, &[scope], 10);
    assert_eq!(next.len(), 1);
    assert_ne!(next, work);
    assert_eq!(db.count("entity_candidate"), 1);
    assert_eq!(
        db.query_i64("SELECT count(*) FROM pragma_foreign_key_check"),
        0
    );
}

#[test]
fn failed_marks_validate_the_ticket_and_clear_only_one_stage_and_scope() {
    let db = TestDb::new();
    let a = db.scope("alpha");
    let b = db.scope("beta");
    let alpha = db.memory(a, "alpha source");
    let other_alpha = db.memory(a, "another alpha source");
    let beta = db.memory(b, "beta source");
    let alpha = TargetKey::of_group(alpha.into());
    let other_alpha = TargetKey::of_group(other_alpha.into());
    let beta = TargetKey::of_group(beta.into());
    let cancel = Cancel::new();
    let prepared = prepare(&db, Stage::Plan, a, alpha, 1);
    assert_eq!(prepared, prepare(&db, Stage::Plan, a, alpha, 1));
    assert!(prepared.request.is_none());
    assert_eq!(save(&db, &prepared.ticket, EMPTY_PLAN), Invalid(NoInput));
    assert_eq!(db.count("llm_failure"), 0);
    let mut wrong_fingerprint = prepared.ticket.clone();
    wrong_fingerprint.input_fingerprint = [0; 32];
    assert!(!db.mark_llm_failed(&wrong_fingerprint, &cancel).unwrap());
    assert_eq!(save(&db, &wrong_fingerprint, EMPTY_PLAN), Stale);
    assert!(db.mark_llm_failed(&prepared.ticket, &cancel).unwrap());
    // Marking the same unit again keeps the one mark.
    assert!(db.mark_llm_failed(&prepared.ticket, &cancel).unwrap());
    assert_eq!(db.count("llm_failure"), 1);
    let beta = prepare(&db, Stage::Plan, b, beta, 1);
    assert!(db.mark_llm_failed(&beta.ticket, &cancel).unwrap());
    let other_alpha = prepare(&db, Stage::Plan, a, other_alpha, LIMIT);
    assert_eq!(
        save(
            &db,
            &other_alpha.ticket,
            extracted(&[claim("c1", "result", &["m1"])])
        ),
        Saved
    );
    let contents = prepare(&db, Stage::Contents, a, other_alpha.ticket.target_key, 1);
    assert!(db.mark_llm_failed(&contents.ticket, &cancel).unwrap());
    assert!(list(&db, Stage::Plan, &[a, b], 100).is_empty());
    assert!(list(&db, Stage::Contents, &[a, b], 100).is_empty());
    assert_eq!(db.clear_llm_failures(Stage::Plan, a, &cancel).unwrap(), 1);
    assert_eq!(db.clear_llm_failures(Stage::Plan, a, &cancel).unwrap(), 0);
    assert_eq!(list(&db, Stage::Plan, &[a, b], 100)[0].target_key, alpha);
    assert!(list(&db, Stage::Contents, &[a], 100).is_empty());
    assert!(list(&db, Stage::Plan, &[b], 100).is_empty());
    assert_eq!(
        db.clear_llm_failures(Stage::Contents, a, &cancel).unwrap(),
        1
    );
    assert_eq!(
        list(&db, Stage::Contents, &[a], 100)[0].target_key,
        other_alpha.ticket.target_key
    );
    assert_eq!(db.count("llm_failure"), 1);
}

#[test]
fn first_plan_ticket_stales_when_a_later_memory_in_its_range_is_forgotten() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let conversation = ConversationId::from_bytes([6; 16]);
    let text = "x".repeat(150);
    memory(&db, scope, conversation, &text, None);
    memory(&db, scope, conversation, &text, None);
    let third = memory(&db, scope, conversation, &text, None);
    let key = TargetKey::of_group(conversation.into());
    let prepared = prepare(&db, Stage::Plan, scope, key, 400);
    assert_eq!(plan(&db, &prepared).memories.len(), 1);
    assert_eq!(db.forget(scope, &[third], &Cancel::new()).unwrap(), [third]);
    assert_eq!(save(&db, &prepared.ticket, EMPTY_PLAN), Stale);
    assert!(
        !db.mark_llm_failed(&prepared.ticket, &Cancel::new())
            .unwrap()
    );
    assert_eq!(db.count("extraction_draft"), 0);
    assert_eq!(db.count("llm_failure"), 0);
}

#[test]
fn rebuilding_a_draft_invalidates_an_old_ticket_with_identical_input() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let conversation = ConversationId::from_bytes([7; 16]);
    let group: GroupId = conversation.into();
    let key = TargetKey::of_group(group);
    for _ in 0..2 {
        memory(&db, scope, conversation, &"x".repeat(150), None);
    }
    let first = prepare(&db, Stage::Plan, scope, key, 400);
    assert_eq!(save(&db, &first.ticket, EMPTY_PLAN), Saved);
    let obsolete = prepare(&db, Stage::Plan, scope, key, 400);
    let obsolete_input = plan(&db, &obsolete);
    db.rebuild_conversation(scope, group, &Cancel::new())
        .unwrap();
    let first = prepare(&db, Stage::Plan, scope, key, 400);
    assert_eq!(save(&db, &first.ticket, EMPTY_PLAN), Saved);
    let current = prepare(&db, Stage::Plan, scope, key, 400);
    assert_eq!(obsolete_input, plan(&db, &current));
    assert_eq!(obsolete.request, current.request);
    assert_ne!(obsolete.ticket, current.ticket);
    assert_eq!(save(&db, &obsolete.ticket, EMPTY_PLAN), Stale);
    assert_eq!(save(&db, &current.ticket, EMPTY_PLAN), Published);
}

#[test]
fn relative_boundary_without_utterance_stays_unresolved() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let id = db.memory(scope, "missing utterance time");
    let prepared = prepare(
        &db,
        Stage::Plan,
        scope,
        TargetKey::of_group(id.into()),
        LIMIT,
    );
    assert!(plan(&db, &prepared).memories[0].observed_at.is_none());
    let mut result = claim("c1", "claim", &["m1"]);
    for days in [
        200_000_000,
        -9_007_199_254_740_991_i64,
        9_007_199_254_740_991,
    ] {
        result["validTime"]["to"] =
            json!({"kind":"relative","basisMemoryId":"m1","offsetDays":days});
        assert_eq!(
            save(
                &db,
                &prepared.ticket,
                extracted(std::slice::from_ref(&result))
            ),
            Invalid(TimeInvalid)
        );
        assert_eq!(db.count("extraction_draft"), 1);
        assert_eq!(
            db.query_i64("SELECT count(*) FROM extraction_chunk WHERE status='done'"),
            0
        );
        assert_eq!(db.count("claim"), 0);
    }
    result["validTime"]["to"] = json!({"kind":"relative","basisMemoryId":"m1","offsetDays":-1.0});
    let output = extracted(&[result]);
    assert_eq!(save(&db, &prepared.ticket, output), Saved);
    assert_eq!(db.query_i64("SELECT count(*) FROM claim_time WHERE offset_days = -1 AND basis_position = 0 AND resolved_at IS NULL"), 1);
}

fn assert_exact_markdown(
    db: &TestDb,
    stage: Stage,
    scope: ScopeId,
    key: TargetKey,
    expected: &str,
) -> PreparedLlmInput {
    let probe = |input_limit_bytes| {
        db.write(&Cancel::new(), |w| {
            w.execute_batch("SAVEPOINT probe_limit")?;
            let spec = LlmInputRequest {
                query: work_query(stage),
                scope_id: scope,
                target_key: key,
                input_limit_bytes,
            };
            let result = helpers::prepare_work(w, &spec)?.expect("pending work");
            w.execute_batch("ROLLBACK TO probe_limit; RELEASE probe_limit")?;
            Ok(result)
        })
        .unwrap()
    };
    let all = probe(total_limit(stage, LIMIT));
    let request = all.request.as_ref().unwrap();
    assert_eq!(request.input_limit_bytes, total_limit(stage, LIMIT));
    let body = &request.input;
    assert!(body.starts_with("# Input data\n"), "{stage:?}");
    assert!(body.contains(expected), "{stage:?}");
    let overhead = request.instructions.len() + request.response_schema.len();
    let bytes = u32::try_from(overhead + body.len()).unwrap();
    let with_limit = |input_limit_bytes| {
        let request = LlmInputRequest {
            query: work_query(stage),
            scope_id: scope,
            target_key: key,
            input_limit_bytes,
        };
        db.prepare_llm_input(&request, &Cancel::new())
            .unwrap()
            .unwrap()
    };
    let too_small = probe(bytes - 1);
    // An oversized Plan Memory may fit after splitting.
    if let Some(request) = &too_small.request {
        assert_eq!(stage, Stage::Plan);
        assert!(request.input.contains("- continuesAfter: true"));
        assert!(overhead + request.input.len() < bytes as usize);
    }
    let no_body = probe(u32::try_from(overhead - 1).unwrap());
    assert!(no_body.request.is_none(), "{stage:?}");
    assert_eq!(no_body.ticket.stage, stage);
    assert_eq!(no_body.ticket.target_key, key);
    let exact = with_limit(bytes);
    assert_eq!(
        exact.request,
        Some(LlmRequest {
            input_limit_bytes: bytes,
            ..request.clone()
        }),
        "{stage:?}"
    );
    assert_eq!(exact, with_limit(bytes), "{stage:?}");
    exact
}

#[test]
fn json_can_fit_while_markdown_exceeds_the_budget() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let id = db.memory(scope, "短い");
    let key = TargetKey::of_group(id.into());
    let full = assert_exact_markdown(&db, Stage::Plan, scope, key, "短い");
    let json_bytes = serde_json::to_vec(&model_value(&db, &full)).unwrap().len();
    assert!(json_bytes < full.request.as_ref().unwrap().input.len());
    let too_small = prepare(&db, Stage::Plan, scope, key, json_bytes.try_into().unwrap());
    assert!(too_small.request.is_none());
}

#[test]
fn plan_and_contents_accept_markdown_that_fits_when_json_does_not() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let text = "\"\\\r\n😀".repeat(250) + "  ```\r\n末尾  ";
    let id = db.memory(scope, &text);
    let key = TargetKey::of_group(id.into());
    let fence = format!("````text\n{text}\n````\n");
    let plan = assert_exact_markdown(&db, Stage::Plan, scope, key, &fence);
    assert!(
        plan.request.as_ref().unwrap().input.len()
            < serde_json::to_vec(&model_value(&db, &plan)).unwrap().len()
    );
    assert_eq!(
        save(&db, &plan.ticket, extracted(&[claim("c1", &text, &["m1"])])),
        Saved
    );

    let contents = assert_exact_markdown(&db, Stage::Contents, scope, key, &fence);
    assert!(
        contents.request.as_ref().unwrap().input.len()
            < serde_json::to_vec(&model_value(&db, &contents))
                .unwrap()
                .len()
    );
    assert_eq!(save(&db, &contents.ticket, EMPTY_CONTENTS), Published);
}

#[test]
fn entity_returns_the_measured_markdown() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    entity(&db, scope, "Beacon", Some("A service"));
    entity(&db, scope, "Beacon", None);
    db.mark_judgment_vectors_failed(&target(1), scope);
    let work = list(&db, Stage::Entity, &[scope], 1);
    let at_limit = prepare(&db, Stage::Entity, scope, work[0].target_key, LIMIT);
    let input = at_limit.request.unwrap().input;
    assert!(input.starts_with("# Input data\n"));
    assert!(input.contains("A service"));
    assert!(input.contains("### p1"));
    assert_eq!(
        input,
        prepare(&db, Stage::Entity, scope, work[0].target_key, LIMIT)
            .request
            .unwrap()
            .input
    );
}

#[test]
fn preparation_returns_none_for_forgotten_published_rebuilt_and_malformed_targets() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let cancel = Cancel::new();
    let prepare_work = |stage, work: &LlmWork| {
        db.prepare_llm_input(&request(stage, scope, work.target_key, LIMIT), &cancel)
            .unwrap()
    };

    let forgotten = db.memory(scope, "forget this");
    let work = list(&db, Stage::Plan, &[scope], 1);
    db.forget(scope, &[forgotten], &cancel).unwrap();
    assert!(prepare_work(Stage::Plan, &work[0]).is_none());

    let conversation = ConversationId::from_bytes([8; 16]);
    memory(&db, scope, conversation, "extract this", None);
    let work = list(&db, Stage::Plan, &[scope], 1);
    let plan = prepare_work(Stage::Plan, &work[0]).unwrap();
    let response = extracted(&[claim("c1", "one claim", &["m1"])]);
    assert_eq!(save(&db, &plan.ticket, &response), Saved);
    let contents_work = list(&db, Stage::Contents, &[scope], 1);
    let contents = prepare_work(Stage::Contents, &contents_work[0]).unwrap();
    assert_eq!(save(&db, &contents.ticket, EMPTY_CONTENTS), Published);
    assert!(prepare_work(Stage::Contents, &contents_work[0]).is_none());
    assert!(prepare_work(Stage::Plan, &work[0]).is_none());

    db.rebuild_conversation(scope, conversation.into(), &cancel)
        .unwrap();
    let plan = prepare_work(Stage::Plan, &work[0]).unwrap();
    assert_eq!(save(&db, &plan.ticket, &response), Saved);
    let contents_work = list(&db, Stage::Contents, &[scope], 1);
    db.rebuild_conversation(scope, conversation.into(), &cancel)
        .unwrap();
    assert!(prepare_work(Stage::Contents, &contents_work[0]).is_none());
    assert!(prepare_work(Stage::Plan, &work[0]).is_some());

    let malformed = TargetKey::from_bytes([255; 32]);
    for stage in Stage::ALL {
        let request = request(stage, scope, malformed, LIMIT);
        assert!(db.prepare_llm_input(&request, &cancel).unwrap().is_none());
    }
}

#[test]
fn plan_omits_utterance_times_out_of_range_in_the_saved_zone() {
    const MAX_UTC: i64 = 8_210_266_876_799_999;
    let db = TestDb::new();
    let scope = db.scope("time boundaries");
    for (at, fits) in [
        (MAX_UTC, [false, false, true, true]),
        (MAX_UTC - 3_600_000, [false, false, true, true]),
        (i64::MAX, [false; 4]),
        (0, [true; 4]),
    ] {
        for (zone, fits) in ["Asia/Tokyo", "+14:00", "-12:00", "UTC"]
            .into_iter()
            .zip(fits)
        {
            let conversation = ConversationId::random();
            let _ = db.memory_with(&TestMemory {
                conversation_id: Some(conversation),
                occurred_at: Some(at),
                saved_time_zone: zone,
                ..TestMemory::new(scope, "utterance")
            });
            let key = TargetKey::of_group(conversation.into());
            let prepared = prepare(&db, Stage::Plan, scope, key, LIMIT);
            assert_eq!(
                plan(&db, &prepared).memories[0].observed_at.is_some(),
                fits,
                "{at} in {zone}"
            );
        }
    }
}

#[test]
fn relative_boundary_uses_an_unresolved_basis_when_saved_zone_time_is_out_of_range() {
    const MAX_UTC: i64 = 8_210_266_876_799_999;
    let db = TestDb::new();
    let scope = db.scope("time boundaries");
    let conversation = ConversationId::random();
    let _ = db.memory_with(&TestMemory {
        conversation_id: Some(conversation),
        occurred_at: Some(MAX_UTC),
        saved_time_zone: "Asia/Tokyo",
        ..TestMemory::new(scope, "utterance")
    });
    let prepared = prepare(
        &db,
        Stage::Plan,
        scope,
        TargetKey::of_group(conversation.into()),
        LIMIT,
    );
    assert!(plan(&db, &prepared).memories[0].observed_at.is_none());

    let mut result = claim("c1", "claim", &["m1"]);
    result["validTime"]["from"] = json!({"kind":"relative","basisMemoryId":"m1","offsetDays":0});
    assert_eq!(save(&db, &prepared.ticket, extracted(&[result])), Saved);
    assert_eq!(
        db.query_i64(
            "SELECT count(*) FROM claim_time WHERE axis = 'valid_from' AND kind = 'relative' \
             AND basis_position = 0 AND offset_days = 0 AND resolved_at IS NULL"
        ),
        1
    );
}

#[test]
fn plan_rejects_a_relative_boundary_outside_the_utc_range() {
    use chrono::NaiveDate;

    let db = TestDb::new();
    let scope = db.scope("time boundaries");
    let epoch = NaiveDate::from_ymd_opt(1970, 1, 1).unwrap();
    let days = NaiveDate::MIN.signed_duration_since(epoch).num_days();
    for (index, zone) in ["+09:00", "Asia/Tokyo"].into_iter().enumerate() {
        let id = db.memory_with(&TestMemory {
            occurred_at: Some(0),
            saved_time_zone: zone,
            ..TestMemory::new(scope, "utterance")
        });
        let prepared = prepare(
            &db,
            Stage::Plan,
            scope,
            TargetKey::of_group(id.into()),
            LIMIT,
        );
        assert!(
            plan(&db, &prepared).memories[0].observed_at.is_some(),
            "{zone}"
        );
        let mut response = claim("c1", "claim", &["m1"]);
        response["validTime"]["from"] =
            json!({"kind":"relative","basisMemoryId":"m1","offsetDays":days});
        assert_eq!(
            save(&db, &prepared.ticket, extracted(&[response])),
            Invalid(TimeInvalid),
            "{zone}"
        );
        assert_eq!(db.count("extraction_draft"), index as i64 + 1);
        assert_eq!(
            db.query_i64("SELECT count(*) FROM extraction_chunk WHERE status='done'"),
            0
        );
        assert_eq!(db.count("claim"), 0);
        assert_eq!(db.count("claim_time"), 0);
    }
}
