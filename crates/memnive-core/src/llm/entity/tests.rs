use super::judge::fixtures::{entity, list, row, save, target, total_limit};
use crate::LlmRejection::*;
use crate::api::GenerationModel;
use crate::testing::TestDb;
use crate::{
    Cancel, EntityId, FailedTargets, Knowledge, KnowledgeRef, LlmInputRequest, LlmWorkQuery,
    PreparedLlmInput, SaveLlmOutcome::*, ScopeId, Stage, TargetKey, VectorSubjectId, VectorTarget,
};
use rusqlite::named_params;
use serde_json::json;

const EXISTING: &str = r#"{"profileId":"p1","name":null}"#;
const VECTOR_TARGET: VectorTarget = target(1);
const ENTITY_QUERY: LlmWorkQuery = LlmWorkQuery::Entity(VECTOR_TARGET);

fn key(db: &TestDb, entity: EntityId) -> TargetKey {
    TargetKey::of_entity_source(row(db, "entity", "entity_id", entity.as_bytes()))
}

fn work(db: &TestDb, scope: ScopeId, entity: EntityId) -> LlmInputRequest {
    LlmInputRequest {
        query: ENTITY_QUERY,
        scope_id: scope,
        target_key: key(db, entity),
        input_limit_bytes: total_limit(Stage::Entity, 65_536),
    }
}

fn prepare(db: &TestDb, scope: ScopeId, entity: EntityId) -> PreparedLlmInput {
    db.prepare_llm_input(&work(db, scope, entity), &Cancel::new())
        .unwrap()
        .expect("pending Entity")
}

fn markdown(prepared: &PreparedLlmInput) -> &str {
    &prepared
        .request
        .as_ref()
        .expect("mandatory evidence fits")
        .input
}

fn profile(db: &TestDb, scope: ScopeId, entity: EntityId, at: i64) -> crate::ProfileView {
    let Some(Knowledge::Entity(view)) = db
        .get_knowledge(scope, KnowledgeRef::Entity(entity), at, &Cancel::new())
        .unwrap()
    else {
        panic!("published Entity {entity} missing");
    };
    view.profile
}

fn new_name(name: &str) -> String {
    json!({"profileId":null,"name":name}).to_string()
}

fn pending_pairs(db: &TestDb) -> i64 {
    db.query_i64("SELECT count(*) FROM entity_candidate WHERE compared_mark IS NULL")
}

#[test]
fn listing_reconsiders_stale_marks_on_both_sides_of_the_current_mark() {
    let db = TestDb::new();
    let scope = db.scope("project");
    entity(&db, scope, "Shared", None);
    let (_, _, source) = entity(&db, scope, "Shared", None);
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    let ready = prepare(&db, scope, source);
    assert_eq!(save(&db, &ready.ticket, &new_name("Shared")), Published);
    assert!(list(&db, ENTITY_QUERY, scope).is_empty());

    for mark in [[0u8; 32], [0xff; 32]] {
        db.write(&Cancel::new(), |writer| {
            assert_eq!(
                writer.execute("UPDATE entity_candidate SET compared_mark = ?", [mark],)?,
                1
            );
            Ok(())
        })
        .unwrap();
        let listed = list(&db, ENTITY_QUERY, scope);
        assert_eq!(listed.len(), 1, "{mark:?}");
        assert_eq!(listed[0].target_key, key(&db, source), "{mark:?}");
    }
}

#[test]
fn entities_are_counted_within_their_scope() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let scope = db.scope("project");
    let other = db.scope("other");
    assert_eq!(db.count_entities(scope, &cancel).unwrap(), 0);
    let _ = entity(&db, scope, "First", None);
    let _ = entity(&db, scope, "Second", None);
    let _ = entity(&db, other, "Elsewhere", None);
    assert_eq!(db.count_entities(scope, &cancel).unwrap(), 2);
    assert_eq!(db.count_entities(other, &cancel).unwrap(), 1);
    assert!(matches!(
        db.count_entities(ScopeId::random(), &cancel),
        Err(crate::Error::UnknownScope)
    ));
}

#[test]
fn reopening_prioritizes_uncompared_entities_and_stales_even_unchanged_inputs() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let scope = db.scope("project");
    let (_, _, anchor) = entity(&db, scope, "Anchor", None);
    let (_, _, compared) = entity(&db, scope, "Compared", None);
    db.entity_pair(scope, anchor, compared);
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    let ready = prepare(&db, scope, compared);
    assert_eq!(save(&db, &ready.ticket, EXISTING), Published);
    let joined = profile(&db, scope, compared, i64::MAX);
    assert_eq!(joined.members, [anchor, compared]);
    assert!(list(&db, ENTITY_QUERY, scope).is_empty());

    let (_, _, other_anchor) = entity(&db, scope, "Other anchor", None);
    let (_, _, uncompared) = entity(&db, scope, "Uncompared", None);
    db.entity_pair(scope, other_anchor, uncompared);
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    let before = prepare(&db, scope, uncompared);
    assert_eq!(
        list(&db, ENTITY_QUERY, scope)[0].target_key,
        key(&db, uncompared)
    );

    db.reopen_entity_judgments(scope, FailedTargets::Keep, &cancel)
        .unwrap();
    let keys = list(&db, ENTITY_QUERY, scope)
        .into_iter()
        .map(|work| work.target_key)
        .collect::<Vec<_>>();
    assert_eq!(keys, [key(&db, uncompared), key(&db, compared)]);
    assert_eq!(profile(&db, scope, compared, i64::MAX), joined);

    let after = prepare(&db, scope, uncompared);
    assert_eq!(before.request, after.request);
    assert_eq!(save(&db, &before.ticket, EXISTING), Stale);
    assert!(!db.mark_llm_failed(&before.ticket, &cancel).unwrap());
    assert_eq!(save(&db, &after.ticket, EXISTING), Published);

    let ready = prepare(&db, scope, compared);
    assert_eq!(save(&db, &ready.ticket, &new_name("Compared")), Published);
    assert_eq!(profile(&db, scope, compared, i64::MAX).members, [compared]);
    assert!(list(&db, ENTITY_QUERY, scope).is_empty());
}

#[test]
fn listing_counts_a_source_with_uncompared_and_stale_pairs_once() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let (_, _, first) = entity(&db, scope, "First", None);
    let (_, _, second) = entity(&db, scope, "Second", None);
    let (_, _, source) = entity(&db, scope, "Source", None);
    db.entity_pair(scope, first, source);
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    let ready = prepare(&db, scope, source);
    assert_eq!(save(&db, &ready.ticket, &new_name("Source")), Published);
    db.write(&Cancel::new(), |writer| {
        assert_eq!(
            writer.execute("UPDATE entity_candidate SET compared_mark = ?", [[0u8; 32]],)?,
            1
        );
        Ok(())
    })
    .unwrap();
    db.entity_pair(scope, second, source);

    let listed = list(&db, ENTITY_QUERY, scope);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].target_key, key(&db, source));
}

#[test]
fn listing_orders_uncompared_sources_by_row_and_limits_within_scope() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let foreign = db.scope("foreign");
    entity(&db, foreign, "Anchor", None);
    let (_, _, foreign_source) = entity(&db, foreign, "Anchor", None);
    let (_, _, anchor) = entity(&db, scope, "Anchor", None);
    let (_, _, older) = entity(&db, scope, "Older", None);
    let (_, _, newer) = entity(&db, scope, "Newer", None);
    db.entity_pair(scope, anchor, newer);
    db.entity_pair(scope, anchor, older);
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, foreign);

    let keys = |scope, limit| {
        db.list_llm_work(ENTITY_QUERY, &[scope], limit, &Cancel::new())
            .unwrap()
            .work
            .into_iter()
            .map(|item| item.target_key)
            .collect::<Vec<_>>()
    };
    assert_eq!(keys(scope, 100), [key(&db, older), key(&db, newer)]);
    assert_eq!(keys(scope, 1), [key(&db, older)]);
    assert_eq!(keys(foreign, 100), [key(&db, foreign_source)]);
}

#[test]
fn name_and_vector_pairs_store_the_scope_of_both_entities() {
    let db = TestDb::new();
    let name_scope = db.scope("name");
    entity(&db, name_scope, "Shared", None);
    entity(&db, name_scope, "Shared", None);
    let vector_scope = db.scope("vector");
    let (_, _, first) = entity(&db, vector_scope, "First", None);
    let (_, _, second) = entity(&db, vector_scope, "Second", None);
    let vector_target = target(1);
    for entity in [first, second] {
        db.vector(
            &vector_target,
            VectorSubjectId::EntityName(entity),
            &[1.0, 0.0],
        );
    }

    let scopes = db
        .read(&Cancel::new(), |reader| {
            let mut select = reader.prepare(
                "SELECT c.scope_id, l.scope_id, r.scope_id FROM entity_candidate AS c
                 JOIN entity AS l ON l.row_id = c.left_entity_row_id
                 JOIN entity AS r ON r.row_id = c.right_entity_row_id
                 ORDER BY c.row_id",
            )?;
            Ok(select
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .unwrap();
    assert_eq!(
        scopes,
        [
            (name_scope, name_scope, name_scope),
            (vector_scope, vector_scope, vector_scope),
        ]
    );
}

#[test]
fn deleting_a_scope_erases_its_pending_pairs() {
    let db = TestDb::new();
    let scope = db.scope("project");
    entity(&db, scope, "Shared", None);
    entity(&db, scope, "Shared", None);
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    assert_eq!(list(&db, ENTITY_QUERY, scope).len(), 1);

    db.delete_scope(scope, &Cancel::new()).unwrap();
    db.wait_for_scope_deletions();
    assert_eq!(db.count("entity_candidate"), 0);
}

#[test]
fn clearing_a_scope_moves_its_pairs_with_the_entities() {
    let mut db = TestDb::new();
    db.stop_scope_sweeper();
    let scope = db.scope("project");
    entity(&db, scope, "Shared", None);
    entity(&db, scope, "Shared", None);
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    assert_eq!(list(&db, ENTITY_QUERY, scope).len(), 1);

    let cancel = Cancel::new();
    db.clear_scope(scope, &cancel).unwrap();
    assert!(list(&db, ENTITY_QUERY, scope).is_empty());
    assert_eq!(
        db.query_i64(
            "SELECT count(*) FROM entity_candidate AS c
             JOIN scope AS s ON s.scope_id = c.scope_id
             JOIN entity AS l ON l.row_id = c.left_entity_row_id
             JOIN entity AS r ON r.row_id = c.right_entity_row_id
             WHERE s.name IS NULL AND c.scope_id = l.scope_id AND c.scope_id = r.scope_id",
        ),
        1
    );
    db.sweep_hidden_scopes(&cancel).unwrap();
    assert_eq!(db.count("entity_candidate"), 0);
}

#[test]
fn publication_creates_a_singleton_without_work() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let (_, _, only) = entity(&db, scope, "Beacon", Some("Original description"));
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    let view = profile(&db, scope, only, i64::MAX);
    assert_eq!(view.name.as_deref(), Some("Beacon"));
    assert_eq!(view.description.as_deref(), Some("Original description"));
    assert_eq!(view.members, [only]);
    assert_eq!(db.count("entity_profile"), 1);
    assert_eq!(
        db.query_i64("SELECT count(*) FROM knowledge_text WHERE kind = 'profile_name'"),
        1
    );
    assert!(list(&db, ENTITY_QUERY, scope).is_empty());
}

#[test]
fn normalized_names_list_work_and_a_selection_moves_only_the_source() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let (_, _, first) = entity(&db, scope, "Signal Lamp", Some("Original"));
    let (_, _, source) = entity(&db, scope, "SIGNAL\u{2003}LAMP", Some("Later"));
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    let earlier = db.query_i64("SELECT last_write_at FROM core_state");
    let listed = list(&db, ENTITY_QUERY, scope);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].target_key, key(&db, source));
    let prepared = prepare(&db, scope, source);
    assert!(markdown(&prepared).contains("SIGNAL\u{2003}LAMP"));
    assert_eq!(save(&db, &prepared.ticket, EXISTING), Published);
    let current = profile(&db, scope, source, i64::MAX);
    assert_eq!(current.name.as_deref(), Some("Signal Lamp"));
    assert_eq!(current.description.as_deref(), Some("Original"));
    assert_eq!(current.members, [first, source]);
    assert_eq!(profile(&db, scope, source, earlier).members, [source]);
    assert_eq!(
        db.query_i64("SELECT count(*) FROM entity_profile_name WHERE known_to IS NULL"),
        1
    );
    assert_eq!(
        db.query_i64("SELECT count(*) FROM entity_profile_member WHERE known_to IS NULL"),
        2
    );
    assert_eq!(pending_pairs(&db), 0);
    assert!(list(&db, ENTITY_QUERY, scope).is_empty());
    assert_eq!(save(&db, &prepared.ticket, EXISTING), Stale);
}

#[test]
fn new_profile_requires_a_verbatim_source_name_and_both_fields() {
    let db = TestDb::new();
    let scope = db.scope("project");
    entity(&db, scope, "Beacon", Some("Candidate-only"));
    let (_, _, source) = entity(&db, scope, "Beacon", Some("Eastern Beacon Workshop"));
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    let ready = prepare(&db, scope, source);
    for (response, reason) in [
        (json!({"profileId":null}), JsonInvalid),
        (json!({"name":"Beacon"}), JsonInvalid),
        (json!({"profileId":"p1","name":"Beacon"}), ChoiceInvalid),
        (json!({"profileId":"p2","name":null}), UnknownReference),
        (json!({"profileId":"p01","name":null}), UnknownReference),
        (json!({"profileId":null,"name":null}), ChoiceInvalid),
        (json!({"profileId":null,"name":" \t　"}), TextInvalid),
        (
            json!({"profileId":null,"name":"界".repeat(513)}),
            TextInvalid,
        ),
        (
            json!({"profileId":null,"name":"Candidate-only"}),
            NameNotGrounded,
        ),
        (
            json!({"profileId":null,"name":"Eastern beacon"}),
            NameNotGrounded,
        ),
        (
            json!({"profileId":null,"name":"Beacon","extra":true}),
            JsonInvalid,
        ),
    ] {
        assert_eq!(
            save(&db, &ready.ticket, &response.to_string()),
            Invalid(reason),
            "{response}"
        );
        assert_eq!(pending_pairs(&db), 1);
    }
    assert_eq!(
        save(&db, &ready.ticket, &new_name("Eastern Beacon Workshop")),
        Published
    );
    let view = profile(&db, scope, source, i64::MAX);
    assert_eq!(view.name.as_deref(), Some("Eastern Beacon Workshop"));
    assert_eq!(view.members, [source]);
    assert_eq!(db.count("entity_profile"), 2);
}

#[test]
fn new_profile_name_can_copy_a_claim_with_markdown_fence_lines() {
    let db = TestDb::new();
    let scope = db.scope("project");
    entity(&db, scope, "Beacon", None);
    let memory = db.memory(scope, "Evidence");
    let name = format!("Beacon\n{}\n{}\nAnnex", "`".repeat(40), "~".repeat(40));
    let claim = db.claim(scope, &format!("The full name is {name}."), &[memory]);
    let source = db.entity(scope, "Beacon", None, &[(claim, true)]);
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    let ready = prepare(&db, scope, source);
    assert!(markdown(&ready).contains(&name));
    assert_eq!(save(&db, &ready.ticket, &new_name(&name)), Published);
    assert_eq!(
        profile(&db, scope, source, i64::MAX).name.as_deref(),
        Some(name.as_str())
    );
}

#[test]
fn listing_waits_for_older_sources_but_failed_sources_can_be_prepared() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let (_, _, a) = entity(&db, scope, "A", None);
    let (_, _, b) = entity(&db, scope, "B", None);
    let (_, _, c) = entity(&db, scope, "C", None);
    let (_, _, d) = entity(&db, scope, "D", None);
    db.entity_pair(scope, a, b);
    db.entity_pair(scope, b, c);
    db.entity_pair(scope, a, d);
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    let cancel = Cancel::new();
    let keys = || {
        list(&db, ENTITY_QUERY, scope)
            .into_iter()
            .map(|item| item.target_key)
            .collect::<Vec<_>>()
    };
    assert_eq!(keys(), [key(&db, b), key(&db, d)]);
    assert!(
        db.prepare_llm_input(&work(&db, scope, c), &cancel)
            .unwrap()
            .is_none()
    );
    let first = prepare(&db, scope, b);
    assert!(db.mark_llm_failed(&first.ticket, &cancel).unwrap());
    let ready = db
        .list_llm_work(ENTITY_QUERY, &[scope], 1, &cancel)
        .unwrap()
        .work;
    assert_eq!(ready[0].target_key, key(&db, c));
    assert_eq!(keys(), [key(&db, c), key(&db, d)]);

    let retry = db
        .prepare_llm_input(&work(&db, scope, b), &cancel)
        .unwrap()
        .expect("a failed Entity can be prepared by its key");
    assert!(markdown(&retry).contains("- name: `A`"));
    assert_eq!(save(&db, &retry.ticket, EXISTING), Published);
    assert_eq!(db.count("llm_failure"), 0);
    assert_eq!(keys(), [key(&db, c), key(&db, d)]);
    assert!(markdown(&prepare(&db, scope, c)).contains("- name: `B`"));
}

#[test]
fn untested_pair_in_the_same_profile_becomes_pending_after_separation() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let (_, _, a) = entity(&db, scope, "A", None);
    let (_, _, b) = entity(&db, scope, "B", None);
    let (_, _, c) = entity(&db, scope, "C", None);
    db.join_profile(c, b);
    db.entity_pair(scope, b, c);
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    assert_eq!(pending_pairs(&db), 1);
    assert!(list(&db, ENTITY_QUERY, scope).is_empty());
    assert!(
        db.prepare_llm_input(&work(&db, scope, c), &Cancel::new())
            .unwrap()
            .is_none()
    );
    db.join_profile(c, a);
    assert_eq!(list(&db, ENTITY_QUERY, scope)[0].target_key, key(&db, c));
    assert!(markdown(&prepare(&db, scope, c)).contains("- name: `B`"));
}

#[test]
fn prompt_change_reconsiders_current_membership_and_hands_over_the_name() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let (_, _, oldest) = entity(&db, scope, "Oldest", Some("First observation"));
    let (_, _, other) = entity(&db, scope, "Other", None);
    let (_, _, source) = entity(&db, scope, "Creator", Some("Creator Full Name"));
    db.entity_pair(scope, oldest, source);
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    let prepared = prepare(&db, scope, source);
    assert_eq!(save(&db, &prepared.ticket, &new_name("Creator")), Published);
    assert!(list(&db, ENTITY_QUERY, scope).is_empty());
    db.join_profile(oldest, source);
    db.join_profile(other, source);
    let before = db.query_i64("SELECT last_write_at FROM core_state");
    db.write(&Cancel::new(), |writer| {
        writer.execute("UPDATE entity_candidate SET compared_mark = ?", [[1u8; 32]])?;
        Ok(())
    })
    .unwrap();
    let ready = prepare(&db, scope, source);
    let text = markdown(&ready);
    assert_eq!(text.matches("- name: `Creator`").count(), 2, "{text}"); // source and profile heading
    assert!(
        !text
            .split("## candidates")
            .nth(1)
            .unwrap()
            .contains("Creator Full Name")
    );
    assert_eq!(
        save(&db, &ready.ticket, &new_name("Creator Full Name")),
        Published
    );
    assert!(db.query_i64("SELECT last_write_at FROM core_state") > before);
    assert_eq!(profile(&db, scope, source, i64::MAX).members, [source]);
    assert_eq!(
        profile(&db, scope, source, i64::MAX).name.as_deref(),
        Some("Creator Full Name")
    );
    let remaining = profile(&db, scope, other, i64::MAX);
    assert_eq!(remaining.name.as_deref(), Some("Oldest"));
    assert_eq!(remaining.description.as_deref(), Some("First observation"));
    assert_eq!(remaining.members, [oldest, other]);
    assert_eq!(
        profile(&db, scope, other, before).name.as_deref(),
        Some("Creator")
    );
    assert_eq!(
        profile(&db, scope, other, before).members,
        [oldest, other, source]
    );
    assert!(list(&db, ENTITY_QUERY, scope).is_empty());
    let (stored, current) = db
        .read(&Cancel::new(), |reader| {
            let stored =
                reader.query_row("SELECT compared_mark FROM entity_candidate", [], |row| {
                    row.get::<_, [u8; 32]>(0)
                })?;
            let current = super::judge::judgment_mark(reader, scope, Stage::Entity)?;
            Ok((stored, current))
        })
        .unwrap();
    assert_eq!(stored, current);
}

#[test]
fn a_new_name_with_current_profile_absent_keeps_shared_membership() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let (_, _, a) = entity(&db, scope, "Anchor", None);
    let (_, _, b) = entity(&db, scope, "Other profile", None);
    let (_, _, e) = entity(&db, scope, "Source", Some("Source Full Name"));
    db.join_profile(e, a);
    db.entity_pair(scope, b, e);
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    let prepared = prepare(&db, scope, e);
    let before = db.query_i64("SELECT last_write_at FROM core_state");
    assert_eq!(
        save(&db, &prepared.ticket, &new_name("Source Full Name")),
        Published
    );
    assert_eq!(db.query_i64("SELECT last_write_at FROM core_state"), before);
    let view = profile(&db, scope, e, i64::MAX);
    assert_eq!(view.members, [a, e]);
    assert_eq!(view.name.as_deref(), Some("Anchor"));
}

#[test]
fn tickets_detect_source_membership_match_and_name_version_changes() {
    for change in [
        "source moves",
        "candidate moves",
        "candidate forgotten",
        "name changes",
    ] {
        let db = TestDb::new();
        let scope = db.scope("project");
        let (memory, _, a) = entity(&db, scope, "First", None);
        let (_, _, b) = entity(&db, scope, "Second", None);
        let (_, _, e) = entity(&db, scope, "Source", None);
        db.entity_pair(scope, a, e);
        db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
        let prepared = prepare(&db, scope, e);
        match change {
            "source moves" => db.join_profile(e, b),
            "candidate moves" => db.join_profile(a, b),
            "candidate forgotten" => {
                assert_eq!(
                    db.forget(scope, &[memory], &Cancel::new()).unwrap(),
                    [memory]
                );
            }
            "name changes" => db.rename_profile(a, "Another name"),
            _ => unreachable!("{change}"),
        }
        assert_eq!(save(&db, &prepared.ticket, EXISTING), Stale, "{change}");
        assert!(
            !db.mark_llm_failed(&prepared.ticket, &Cancel::new())
                .unwrap(),
            "{change}"
        );
    }
}

#[test]
fn tickets_allow_other_members_to_join_and_new_pairs_do_not_shift_ids() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let (_, _, earlier) = entity(&db, scope, "Unshown", None);
    let (_, _, shown) = entity(&db, scope, "Shown", None);
    let (_, _, joiner) = entity(&db, scope, "Joining", None);
    let (_, _, source) = entity(&db, scope, "Source", None);
    db.entity_pair(scope, shown, source);
    db.entity_pair(scope, shown, joiner);
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    let first = prepare(&db, scope, joiner);
    let second = prepare(&db, scope, source);
    assert_eq!(save(&db, &first.ticket, EXISTING), Published);
    db.entity_pair(scope, earlier, source);
    assert_eq!(save(&db, &second.ticket, EXISTING), Published);
    assert_eq!(
        profile(&db, scope, source, i64::MAX).members,
        [shown, joiner, source]
    );
    assert_eq!(pending_pairs(&db), 1);
    assert!(markdown(&prepare(&db, scope, source)).contains("- name: `Unshown`"));
}

#[test]
fn context_prioritizes_targets_within_the_evidence_budget() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let memory = db.memory(scope, "Evidence");
    let claim = |text: &str| db.claim(scope, text, &[memory]);
    let source_related = claim("source related first row");
    let source_target = claim("source target first");
    let profile_related = claim("candidate related first row");
    let profile_target = claim("candidate target first");
    let source_any = claim(&format!("source allowed extra {}", "s".repeat(9_000)));
    let source_omitted = claim(&format!("source omitted extra {}", "t".repeat(9_000)));
    let member_any = claim(&format!("candidate allowed extra {}", "u".repeat(9_000)));
    let member_omitted = claim(&format!("candidate omitted extra {}", "v".repeat(9_000)));
    let _ = db.entity(
        scope,
        "Needle",
        None,
        &[
            (profile_related, false),
            (profile_target, true),
            (member_any, true),
            (member_omitted, true),
        ],
    );
    let source = db.entity(
        scope,
        "Needle",
        None,
        &[
            (source_related, false),
            (source_target, true),
            (source_any, false),
            (source_omitted, false),
        ],
    );
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    let ready = prepare(&db, scope, source);
    let text = markdown(&ready);
    let at = |part| text.find(part).expect(part);
    assert!(at("source target first") < at("source related first row"));
    assert!(at("candidate target first") < at("candidate allowed extra"));
    for omitted in ["source omitted extra", "candidate omitted extra"] {
        assert!(!text.contains(omitted), "{omitted}");
    }
    assert!(text.contains("source allowed extra"));
    assert_eq!(
        save(&db, &ready.ticket, &new_name("source omitted extra")),
        Invalid(NameNotGrounded)
    );
    assert_eq!(
        save(&db, &ready.ticket, &new_name("source allowed extra")),
        Published
    );
}

#[test]
fn mandatory_evidence_precedes_any_and_unshown_profiles_resume_in_order() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let first_desc = format!("first mandatory {}", "m".repeat(16_368));
    let second_desc = format!("second mandatory {}", "m".repeat(16_367));
    let (_, _, first) = entity(&db, scope, "First candidate", Some(&first_desc));
    let (_, _, second) = entity(&db, scope, "Second candidate", Some(&second_desc));
    let (_, _, third) = entity(&db, scope, "Third candidate", None);
    let memory = db.memory(scope, "Source");
    let required = db.claim(
        scope,
        &format!("source required {}", "r".repeat(16_368)),
        &[memory],
    );
    let extra = db.claim(
        scope,
        &format!("source optional {}", "s".repeat(12_000)),
        &[memory],
    );
    let desc = "d".repeat(16_384);
    let source = db.entity(
        scope,
        "Source",
        Some(&desc),
        &[(required, true), (extra, false)],
    );
    db.entity_pair(scope, first, source);
    db.entity_pair(scope, second, source);
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    let mut request = work(&db, scope, source);
    let cancel = Cancel::new();
    request.input_limit_bytes = total_limit(Stage::Entity, 67_000);
    let both = db.prepare_llm_input(&request, &cancel).unwrap().unwrap();
    let text = markdown(&both);
    assert!(text.contains("first mandatory"));
    assert!(text.contains("second mandatory"));
    assert!(!text.contains("source optional"));
    db.entity_pair(scope, third, source);
    request.input_limit_bytes = total_limit(Stage::Entity, 50_000);
    let batch = db.prepare_llm_input(&request, &cancel).unwrap().unwrap();
    assert!(markdown(&batch).contains("source required"));
    assert!(markdown(&batch).contains("first mandatory"));
    assert!(!markdown(&batch).contains("second mandatory"));
    assert!(!markdown(&batch).contains("Third candidate"));
    assert_eq!(save(&db, &batch.ticket, &new_name("Source")), Published);
    assert_eq!(pending_pairs(&db), 2);
    let next = db.prepare_llm_input(&request, &cancel).unwrap().unwrap();
    assert!(markdown(&next).contains("\n### p1\n\n- name: `Second candidate`\n"));
    assert!(markdown(&next).contains("\n### p2\n\n- name: `Third candidate`\n"));
    assert!(!markdown(&next).contains("first mandatory"));
}

#[test]
fn matched_members_of_every_profile_take_priority_over_other_members() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let (_, _, a) = entity(&db, scope, "First", Some(&"a".repeat(8_000)));
    let (_, _, b) = entity(&db, scope, "Second", Some(&"b".repeat(8_000)));
    let (_, _, match_again) = entity(&db, scope, "Another matched member", None);
    let (_, _, optional) = entity(&db, scope, "Other member", Some(&"z".repeat(7_000)));
    db.join_profile(match_again, a);
    db.join_profile(optional, a);
    let memory = db.memory(scope, "Source");
    let core = db.claim(scope, &"c".repeat(16_384), &[memory]);
    let extra = db.claim(scope, &"e".repeat(6_000), &[memory]);
    let source = db.entity(
        scope,
        "Source",
        Some(&"d".repeat(16_384)),
        &[(core, true), (extra, false)],
    );
    for member in [a, b, match_again] {
        db.entity_pair(scope, member, source);
    }
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    let mut request = work(&db, scope, source);
    request.input_limit_bytes = total_limit(Stage::Entity, 57_344);
    let result = db
        .prepare_llm_input(&request, &Cancel::new())
        .unwrap()
        .unwrap();
    let text = markdown(&result);
    assert!(text.contains("Another matched member claim"));
    assert!(text.contains("Second claim"));
    assert!(!text.contains("Other member"));
    assert_eq!(save(&db, &result.ticket, EXISTING), Published);
    assert_eq!(pending_pairs(&db), 0);
}

#[test]
fn a_new_profile_name_creates_pairs_and_reopens_the_later_source() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let (_, _, base) = entity(&db, scope, "Old", None);
    let (_, _, rename) = entity(&db, scope, "Old", Some("Full Beacon"));
    let (_, _, by_name) = entity(&db, scope, "Full Beacon", None);
    let (_, _, alternative) = entity(&db, scope, "Alternative", None);
    db.entity_pair(scope, by_name, alternative);
    // Give the later source a candidate that is outside rename's profile.
    db.entity_pair(scope, base, by_name);
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    let cancel = Cancel::new();
    let failed = prepare(&db, scope, by_name);
    assert!(db.mark_llm_failed(&failed.ticket, &cancel).unwrap());
    let ready = prepare(&db, scope, rename);
    assert_eq!(
        save(&db, &ready.ticket, &new_name("Full Beacon")),
        Published
    );
    assert_eq!(db.count("llm_failure"), 0);
    let ready = prepare(&db, scope, by_name);
    assert!(markdown(&ready).contains("- name: `Full Beacon`"));
    assert!(markdown(&ready).contains("- name: `Old`"));
    assert!(db.mark_llm_failed(&ready.ticket, &cancel).unwrap());
    db.entity_pair(scope, base, by_name);
    assert_eq!(
        db.count("llm_failure"),
        1,
        "existing pairs do not clear a mark"
    );
    db.clear_llm_failures(Stage::Entity, scope, &cancel)
        .unwrap();
    assert_eq!(
        save(&db, &ready.ticket, &new_name("Full Beacon")),
        Published
    );
    let (_, _, new_source) = entity(&db, scope, "Full Beacon", None);
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    let prepared = prepare(&db, scope, new_source);
    let text = markdown(&prepared);
    assert!(text.contains("- name: `Old`"), "{text}");
}

#[test]
fn name_candidates_use_only_the_newest_member_of_each_of_five_profiles() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let older: Vec<_> = (0..8)
        .map(|_| entity(&db, scope, "Beacon", None).2)
        .collect();
    db.join_profile(older[7], older[6]);
    db.join_profile(older[5], older[6]);
    let (_, _, later) = entity(&db, scope, "Beacon", None);
    let source = key(&db, later).entity_source().unwrap();
    let matched = db
        .read(&Cancel::new(), |reader| {
            let mut query = reader.prepare(
                "SELECT e.entity_id FROM entity_candidate AS c
             JOIN entity AS e ON e.row_id = c.left_entity_row_id
             WHERE c.right_entity_row_id = ? ORDER BY e.row_id",
            )?;
            Ok(query
                .query_map([source], |row| row.get::<_, EntityId>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .unwrap();
    assert_eq!(matched, [older[1], older[2], older[3], older[4], older[7]]);
}

#[test]
fn vector_only_tickets_survive_deletion_of_embeddings() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let (_, _, a) = entity(&db, scope, "First", None);
    let (_, _, b) = entity(&db, scope, "Second", None);
    let v = target(1);
    for entity in [a, b] {
        db.vector(&v, VectorSubjectId::EntityName(entity), &[1.0, 0.0]);
    }
    db.mark_judgment_vectors_failed(&v, scope);
    let ready = prepare(&db, scope, b);
    assert_eq!(db.delete_vectors(v.id, &Cancel::new()).unwrap(), 2);
    assert_eq!(save(&db, &ready.ticket, EXISTING), Published);
}

#[test]
fn entity_listing_streams_sources_and_dependency_checks_by_index() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let cancel = Cancel::new();
    let explain = |query: &str, source: Option<i64>| {
        db.read(&cancel, |reader| {
            let mut select = reader.prepare(&format!("EXPLAIN QUERY PLAN {query}"))?;
            let mark = [0u8; 32];
            let bindings: &[(&str, &dyn rusqlite::ToSql)] = if let Some(source) = &source {
                &[(":scope", &scope), (":mark", &mark), (":source", source)]
            } else {
                named_params! {":scope":scope, ":mark":mark}
            };
            Ok(select
                .query_map(bindings, |row| row.get::<_, String>(3))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .unwrap()
    };
    assert_eq!(
        explain(super::pending_entities_sql(), None),
        [
            "COMPOUND QUERY",
            "LEFT-MOST SUBQUERY",
            "SEARCH entity_candidate USING COVERING INDEX entity_candidate_by_mark (scope_id=? AND compared_mark=?)",
            "UNION ALL",
            "SEARCH entity_candidate USING COVERING INDEX entity_candidate_by_mark (scope_id=? AND compared_mark<?)",
            "UNION ALL",
            "SEARCH entity_candidate USING COVERING INDEX entity_candidate_by_mark (scope_id=? AND compared_mark>?)",
        ]
    );
    assert_eq!(
        explain(&super::readiness_sql(), Some(1)),
        [
            "SEARCH s USING INTEGER PRIMARY KEY (rowid=?)",
            "SEARCH p USING INDEX entity_profile_member_current (entity_row_id=?)",
            "SEARCH c USING INDEX entity_candidate_by_right (right_entity_row_id=?)",
            "SEARCH e USING INTEGER PRIMARY KEY (rowid=?)",
            "SEARCH m USING INDEX entity_profile_member_current (entity_row_id=?)",
            "SEARCH n USING COVERING INDEX entity_profile_name_current (profile_row_id=?)",
            "CORRELATED SCALAR SUBQUERY 1",
            "SEARCH c2 USING INDEX entity_candidate_by_right (right_entity_row_id=?)",
            "SEARCH e2 USING INTEGER PRIMARY KEY (rowid=?)",
            "SEARCH m2 USING INDEX entity_profile_member_current (entity_row_id=?)",
        ]
    );
}

#[test]
fn newest_entity_pair_row_id_uses_the_right_entity_index_range() {
    let db = TestDb::new();
    let plan = db
        .read(&Cancel::new(), |reader| {
            let mut select = reader.prepare(&format!(
                "EXPLAIN QUERY PLAN {}",
                super::NEWEST_PAIR_ROW_ID_SQL
            ))?;
            Ok(select
                .query_map([1], |row| row.get::<_, String>(3))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .unwrap();
    assert_eq!(
        plan,
        [
            "SEARCH entity_candidate USING COVERING INDEX entity_candidate_by_right (right_entity_row_id=?)"
        ]
    );
}

#[test]
fn deleted_pair_makes_ticket_stale_even_if_both_entities_remain() {
    let db = TestDb::new();
    let scope = db.scope("project");
    entity(&db, scope, "Shared", None);
    let (_, _, source) = entity(&db, scope, "Shared", None);
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    let ready = prepare(&db, scope, source);
    db.write(&Cancel::new(), |writer| {
        assert_eq!(writer.execute("DELETE FROM entity_candidate", [])?, 1);
        Ok(())
    })
    .unwrap();
    assert_eq!(save(&db, &ready.ticket, EXISTING), Stale);
    assert_eq!(db.count("entity"), 2);
}

#[test]
fn late_entity_pair_prevents_failure_marking_even_if_not_pending() {
    for (same_profile, fits) in [(false, true), (false, false), (true, true)] {
        let db = TestDb::new();
        let cancel = Cancel::new();
        let scope = db.scope("project");
        let (_, _, candidate) = entity(&db, scope, "Candidate", None);
        let (_, _, late) = entity(&db, scope, "Late match", None);
        let (_, _, source) = entity(&db, scope, "Source", None);
        db.entity_pair(scope, candidate, source);
        if same_profile {
            db.join_profile(late, source);
        }
        db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
        let mut request = work(&db, scope, source);
        if !fits {
            request.input_limit_bytes = total_limit(Stage::Entity, 0);
        }
        let prepared = db.prepare_llm_input(&request, &cancel).unwrap().unwrap();
        assert_eq!(prepared.request.is_some(), fits);
        assert!(db.mark_llm_failed(&prepared.ticket, &cancel).unwrap());
        assert_eq!(
            db.clear_llm_failures(Stage::Entity, scope, &cancel)
                .unwrap(),
            1
        );

        db.entity_pair(scope, late, source);
        if same_profile {
            assert_eq!(prepare(&db, scope, source).request, prepared.request);
        }
        assert!(
            !db.mark_llm_failed(&prepared.ticket, &cancel).unwrap(),
            "same profile: {same_profile}, request fits: {fits}"
        );
        assert_eq!(db.count("llm_failure"), 0);
        assert_eq!(
            list(&db, ENTITY_QUERY, scope)[0].target_key,
            request.target_key
        );
    }
}

#[test]
fn oversized_source_returns_a_ticket_for_failure_marking() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let (_, _, candidate) = entity(&db, scope, "Candidate", None);
    let memory = db.memory(scope, "Source");
    let claim = db.claim(scope, &"c".repeat(2_048), &[memory]);
    let source = db.entity(scope, "Source", None, &[(claim, true)]);
    db.entity_pair(scope, candidate, source);
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    let mut request = work(&db, scope, source);
    request.input_limit_bytes = total_limit(Stage::Entity, 1_024);
    let cancel = Cancel::new();
    assert_eq!(
        list(&db, ENTITY_QUERY, scope)[0].target_key,
        request.target_key
    );
    let prepared = db.prepare_llm_input(&request, &cancel).unwrap().unwrap();
    assert!(prepared.request.is_none());
    assert!(db.mark_llm_failed(&prepared.ticket, &cancel).unwrap());
    assert!(list(&db, ENTITY_QUERY, scope).is_empty());

    let before = db.query_i64("SELECT last_write_at FROM core_state");
    assert_eq!(save(&db, &prepared.ticket, EXISTING), Invalid(NoInput));
    assert_eq!(
        save(&db, &prepared.ticket, &new_name("Source")),
        Invalid(NoInput)
    );
    assert_eq!(db.query_i64("SELECT last_write_at FROM core_state"), before);
    assert_eq!(pending_pairs(&db), 1);
    assert_eq!(db.count("llm_failure"), 1);
    assert_eq!(profile(&db, scope, source, i64::MAX).members, [source]);

    db.join_profile(source, candidate);
    assert_eq!(save(&db, &prepared.ticket, EXISTING), Stale);
    assert!(!db.mark_llm_failed(&prepared.ticket, &cancel).unwrap());
}

#[test]
fn oversized_ticket_becomes_stale_after_candidate_is_forgotten() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let (candidate_memory, _, candidate) = entity(&db, scope, "Candidate", None);
    let memory = db.memory(scope, "Source");
    let claim = db.claim(scope, &"c".repeat(2_048), &[memory]);
    let source = db.entity(scope, "Source", None, &[(claim, true)]);
    db.entity_pair(scope, candidate, source);
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    let mut request = work(&db, scope, source);
    request.input_limit_bytes = total_limit(Stage::Entity, 1_024);
    let prepared = db
        .prepare_llm_input(&request, &Cancel::new())
        .unwrap()
        .unwrap();
    assert!(prepared.request.is_none());

    assert_eq!(
        db.forget(scope, &[candidate_memory], &Cancel::new())
            .unwrap(),
        [candidate_memory]
    );
    assert!(
        !db.mark_llm_failed(&prepared.ticket, &Cancel::new())
            .unwrap()
    );
    assert_eq!(save(&db, &prepared.ticket, EXISTING), Stale);
    assert_eq!(db.count("llm_failure"), 0);
}

#[test]
fn oversized_ticket_becomes_stale_after_same_comparison_is_saved() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let (_, _, candidate) = entity(&db, scope, "Candidate", None);
    let memory = db.memory(scope, "Source");
    let claim = db.claim(scope, &"c".repeat(2_048), &[memory]);
    let source = db.entity(scope, "Source", None, &[(claim, true)]);
    db.entity_pair(scope, candidate, source);
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    let mut small = work(&db, scope, source);
    small.input_limit_bytes = total_limit(Stage::Entity, 1_024);
    let old = db
        .prepare_llm_input(&small, &Cancel::new())
        .unwrap()
        .unwrap();
    assert!(old.request.is_none());

    let source_members = profile(&db, scope, source, i64::MAX).members;
    let refreshed = prepare(&db, scope, source);
    assert_eq!(save(&db, &refreshed.ticket, &new_name("Source")), Published);
    assert_eq!(
        profile(&db, scope, source, i64::MAX).members,
        source_members
    );
    assert!(!db.mark_llm_failed(&old.ticket, &Cancel::new()).unwrap());
    assert_eq!(save(&db, &old.ticket, EXISTING), Stale);
    assert_eq!(db.count("llm_failure"), 0);
}

#[test]
fn oversized_ticket_becomes_stale_when_candidate_joins_source_profile() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let (_, _, candidate) = entity(&db, scope, "Candidate", None);
    let memory = db.memory(scope, "Source");
    let claim = db.claim(scope, &"c".repeat(2_048), &[memory]);
    let source = db.entity(scope, "Source", None, &[(claim, true)]);
    db.entity_pair(scope, candidate, source);
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    let mut request = work(&db, scope, source);
    request.input_limit_bytes = total_limit(Stage::Entity, 1_024);
    let prepared = db
        .prepare_llm_input(&request, &Cancel::new())
        .unwrap()
        .unwrap();
    assert!(prepared.request.is_none());

    db.join_profile(candidate, source);
    assert_eq!(
        profile(&db, scope, source, i64::MAX).members,
        [candidate, source]
    );
    assert!(
        !db.mark_llm_failed(&prepared.ticket, &Cancel::new())
            .unwrap()
    );
    assert_eq!(save(&db, &prepared.ticket, EXISTING), Stale);
}

#[test]
fn saving_the_current_name_does_not_advance_last_write_at() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let (_, _, candidate) = entity(&db, scope, "Candidate", None);
    let (_, _, source) = entity(&db, scope, "Source", None);
    db.entity_pair(scope, candidate, source);
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    let prepared = prepare(&db, scope, source);
    let before = db.query_i64("SELECT last_write_at FROM core_state");

    assert_eq!(save(&db, &prepared.ticket, &new_name("Source")), Published);
    assert_eq!(db.query_i64("SELECT last_write_at FROM core_state"), before);
}

#[test]
fn an_oversized_candidate_is_skipped_and_remains_pending_after_save() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let long = format!("{}\nLong description", "`".repeat(400));
    let (_, _, oversized) = entity(&db, scope, "Oversized candidate", Some(&long));
    let (_, _, fits) = entity(&db, scope, "Fitting candidate", None);
    let (_, _, source) = entity(&db, scope, "Source", None);
    db.entity_pair(scope, oversized, source);
    db.entity_pair(scope, fits, source);
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    let mut request = work(&db, scope, source);
    request.input_limit_bytes = total_limit(Stage::Entity, 1_024);
    let prepared = db
        .prepare_llm_input(&request, &Cancel::new())
        .unwrap()
        .unwrap();
    let text = markdown(&prepared);
    assert!(text.contains("\n### p1\n\n- name: `Fitting candidate`\n"));
    assert!(text.contains("\n##### e2\n\n- name: `Fitting candidate`\n"));
    assert!(!text.contains("Oversized candidate"));
    assert_eq!(save(&db, &prepared.ticket, EXISTING), Published);
    assert_eq!(
        profile(&db, scope, source, i64::MAX).members,
        [fits, source]
    );
    assert_eq!(pending_pairs(&db), 1);
    let pending = prepare(&db, scope, source);
    assert!(markdown(&pending).contains("\n### p1\n\n- name: `Oversized candidate`\n"));
}

#[test]
fn no_candidate_fits_returns_a_ticket_without_a_request() {
    let db = TestDb::new();
    let scope = db.scope("project");
    entity(&db, scope, "Beacon", Some(&"d".repeat(2_048)));
    let (_, _, source) = entity(&db, scope, "Beacon", None);
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    let mut request = work(&db, scope, source);
    request.input_limit_bytes = total_limit(Stage::Entity, 1_024);
    let prepared = db
        .prepare_llm_input(&request, &Cancel::new())
        .unwrap()
        .unwrap();
    assert!(prepared.request.is_none());
    assert_eq!(
        save(&db, &prepared.ticket, &new_name("Beacon")),
        Invalid(NoInput)
    );
    assert_eq!(pending_pairs(&db), 1);
}

#[test]
fn ordinary_entity_input_fits_the_haiku_model_limit() {
    let db = TestDb::new();
    let scope = db.scope("project");
    entity(&db, scope, "Beacon", Some("First observation"));
    let (_, _, source) = entity(&db, scope, "Beacon", Some("Later observation"));
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    let mut request = work(&db, scope, source);
    request.input_limit_bytes = GenerationModel::ClaudeHaiku55.input_limit_bytes(Stage::Entity);
    let prepared = db
        .prepare_llm_input(&request, &Cancel::new())
        .unwrap()
        .unwrap();
    let call = prepared
        .request
        .expect("ordinary Entity input fits the Haiku budget");
    assert!(call.input.contains("Later observation"));
    assert!(call.input.contains("First observation"));
    let bytes = call.instructions.len() + call.input.len() + call.response_schema.len();
    assert!(bytes <= request.input_limit_bytes as usize);
}

#[test]
fn tickets_expire_after_restore_when_row_ids_are_reused() {
    let mut db = TestDb::new();
    let cancel = Cancel::new();
    let scope = db.scope("project");
    let copy = db.directory().join("copy.db");
    db.backup(&copy, &cancel).unwrap();

    entity(&db, scope, "Mercury", Some("First planet"));
    let (_, _, mercury_second) = entity(&db, scope, "Mercury", Some("Smallest planet"));
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    let normal = prepare(&db, scope, mercury_second);
    assert!(normal.request.is_some());
    let mut small = work(&db, scope, mercury_second);
    small.input_limit_bytes = total_limit(Stage::Entity, 0);
    let oversized = db.prepare_llm_input(&small, &cancel).unwrap().unwrap();
    assert!(oversized.request.is_none());

    db.close();
    crate::Core::restore(db.db_path(), &copy).unwrap();
    db.reopen();

    let (_, _, paris_fr) = entity(&db, scope, "Paris", Some("Capital of France"));
    let (_, _, paris_tx) = entity(&db, scope, "Paris", Some("City in Texas"));
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    for ticket in [&normal.ticket, &oversized.ticket] {
        assert_eq!(save(&db, ticket, EXISTING), Stale);
        assert!(!db.mark_llm_failed(ticket, &cancel).unwrap());
    }
    assert_eq!(profile(&db, scope, paris_fr, i64::MAX).members, [paris_fr]);
    assert_eq!(profile(&db, scope, paris_tx, i64::MAX).members, [paris_tx]);
    assert_eq!(db.count("llm_failure"), 0);
    let listed = list(&db, ENTITY_QUERY, scope);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].target_key, key(&db, paris_tx));

    let fresh = prepare(&db, scope, paris_tx);
    assert_eq!(save(&db, &fresh.ticket, &new_name("Paris")), Published);
    assert!(list(&db, ENTITY_QUERY, scope).is_empty());
}

#[test]
fn tickets_survive_reopen_without_restore() {
    let mut db = TestDb::new();
    let scope = db.scope("project");
    let (_, _, first) = entity(&db, scope, "Mercury", Some("First planet"));
    let (_, _, second) = entity(&db, scope, "Mercury", Some("Smallest planet"));
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    let prepared = prepare(&db, scope, second);

    db.reopen();
    assert_eq!(save(&db, &prepared.ticket, EXISTING), Published);
    assert_eq!(
        profile(&db, scope, second, i64::MAX).members,
        [first, second]
    );
}

#[test]
fn forgetting_or_moving_a_shown_extra_member_invalidates_the_ticket() {
    let setup = |db: &TestDb, scope: ScopeId| {
        let (_, _, e1) = entity(db, scope, "Beacon", Some("Profile anchor"));
        let m2 = db.memory(scope, "Extra memory");
        let c2 = db.claim(
            scope,
            &format!("Extra member claim {}", "x".repeat(2_000)),
            &[m2],
        );
        let e2 = db.entity(scope, "Beacon", Some("Extra member detail"), &[(c2, true)]);
        db.join_profile(e2, e1);
        let (_, _, e3) = entity(db, scope, "Beacon", Some("Matched member"));
        db.join_profile(e3, e1);
        let (_, _, e4) = entity(db, scope, "Beacon", Some("Source entity"));
        db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);

        let full = prepare(db, scope, e4);
        let full_text = markdown(&full);
        let partial_bytes = full_text.find("Extra member claim").unwrap();
        let omitted_bytes = full_text.find("Extra member detail").unwrap();

        let mut partial_req = work(db, scope, e4);
        partial_req.input_limit_bytes = total_limit(Stage::Entity, partial_bytes as u32);
        let partial = db
            .prepare_llm_input(&partial_req, &Cancel::new())
            .unwrap()
            .unwrap();
        let partial_text = markdown(&partial);
        assert!(partial_text.contains("Extra member detail"));
        assert!(!partial_text.contains("Extra member claim"));
        assert!(!partial_text.contains("Profile anchor"));

        let mut omitted_req = work(db, scope, e4);
        omitted_req.input_limit_bytes = total_limit(Stage::Entity, omitted_bytes as u32);
        let omitted = db
            .prepare_llm_input(&omitted_req, &Cancel::new())
            .unwrap()
            .unwrap();
        let omitted_text = markdown(&omitted);
        assert!(omitted_text.contains("Matched member"));
        assert!(!omitted_text.contains("Extra member detail"));
        assert!(!omitted_text.contains("Profile anchor"));

        (m2, e1, e2, e3, e4, full, partial, omitted)
    };

    // Forgetting a shown extra member invalidates full and heading-only tickets,
    // while leaving a ticket that omitted it valid.
    {
        let db = TestDb::new();
        let cancel = Cancel::new();
        let scope = db.scope("project");
        let (m2, e1, _, e3, e4, full, partial, omitted) = setup(&db, scope);

        assert_eq!(db.forget(scope, &[m2], &cancel).unwrap(), [m2]);
        for stale in [&full.ticket, &partial.ticket] {
            assert_eq!(save(&db, stale, EXISTING), Stale);
            assert!(!db.mark_llm_failed(stale, &cancel).unwrap());
        }
        assert_eq!(db.count("llm_failure"), 0);
        let listed = list(&db, ENTITY_QUERY, scope);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].target_key, key(&db, e4));

        assert_eq!(save(&db, &omitted.ticket, EXISTING), Published);
        assert_eq!(profile(&db, scope, e4, i64::MAX).members, [e1, e3, e4]);
    }

    // Moving a shown extra member to another profile invalidates the ticket.
    {
        let db = TestDb::new();
        let cancel = Cancel::new();
        let scope = db.scope("project");
        let (_, _, other) = entity(&db, scope, "Unrelated", None);
        let (_, _, e2, _, _, _, partial, _) = setup(&db, scope);

        db.join_profile(e2, other);
        assert_eq!(save(&db, &partial.ticket, EXISTING), Stale);
        assert!(!db.mark_llm_failed(&partial.ticket, &cancel).unwrap());
    }

    // Adding a new member to the candidate profile after preparation leaves the ticket valid.
    {
        let db = TestDb::new();
        let scope = db.scope("project");
        let (_, e1, e2, e3, e4, _, partial, _) = setup(&db, scope);
        let (_, _, e5) = entity(&db, scope, "Unrelated", None);
        db.join_profile(e5, e1);

        assert_eq!(save(&db, &partial.ticket, EXISTING), Published);
        assert_eq!(
            profile(&db, scope, e4, i64::MAX).members,
            [e1, e2, e3, e4, e5]
        );
    }
}

#[test]
fn extra_member_profile_check_uses_current_membership_index() {
    let db = TestDb::new();
    let plan = db
        .read(&Cancel::new(), |reader| {
            let mut select = reader.prepare(&format!(
                "EXPLAIN QUERY PLAN {}",
                super::EXTRA_MEMBER_PROFILE_SQL
            ))?;
            Ok(select
                .query_map([1], |row| row.get::<_, String>(3))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .unwrap();
    assert_eq!(
        plan,
        [
            "SEARCH entity_profile_member USING INDEX entity_profile_member_current (entity_row_id=?)"
        ]
    );
}

#[test]
fn forgetting_undisplayed_profile_name_creator_releases_lease_and_retry_after_restart() {
    let mut db = TestDb::new();
    let scope = db.scope("profile");
    let (memory, _, creator) = entity(&db, scope, "Creator", None);
    let (_, _, member) = entity(&db, scope, "Member", None);
    db.join_profile(member, creator);
    let (_, _, source) = entity(&db, scope, "Source", None);
    db.entity_pair(scope, member, source);
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    let cancel = Cancel::new();
    let spec = crate::LeaseLlmRequests {
        scope_ids: &[scope],
        query: ENTITY_QUERY,
        batch: false,
        input_limit_bytes: 1,
        generator_id: crate::GeneratorId::from_bytes([1; 32]),
        limit: 1,
        ttl_ms: 60000,
        plan_ready_before: None,
        contents_kind: crate::ContentsWorkKind::All,
    };
    let lease = |db: &TestDb| {
        db.lease_llm_requests(&spec, &cancel)
            .unwrap()
            .requests
            .remove(0)
    };
    let first = lease(&db);
    assert_eq!(first.target_key, key(&db, source));
    assert!(first.request.is_none());
    assert_eq!(
        db.fail_llm_request(first.request_id, Some(2), &cancel)
            .unwrap(),
        crate::FailLlmOutcome::Released
    );
    assert_eq!(db.count("llm_retry_count"), 1);
    let second = lease(&db);
    db.close();
    db.reopen();
    assert_eq!(
        db.list_active_llm_requests(&[scope], &cancel).unwrap()[0].request_id,
        second.request_id
    );
    db.forget(scope, &[memory], &cancel).unwrap();
    assert!(
        db.list_active_llm_requests(&[scope], &cancel)
            .unwrap()
            .is_empty()
    );
    assert_eq!(db.count("llm_retry_count"), 0);
    assert_eq!(lease(&db).target_key, first.target_key);
}
