use super::super::entity::judge::fixtures::{
    NEW_PROMPT, PROMPT, entity, list, prepare, request, row, save,
};
use super::super::entity::judge::{Pair, PairKind};
use crate::llm::{LlmInput, SaveLlmOutcome::*};
use crate::testing::TestDb;
use crate::{Cancel, EntityDecision, EntityId, ScopeId, Stage};
use serde_json::json;

const PROFILE: &str = r#"{"name":"Beacon","description":"A monitoring service"}"#;

fn entity_request(
    db: &TestDb,
    scope: ScopeId,
    a: EntityId,
    b: EntityId,
    new_prompt: bool,
) -> crate::LlmInputRequest {
    let pair = Pair::ordered(
        row(db, "entity", "entity_id", a.as_bytes()),
        row(db, "entity", "entity_id", b.as_bytes()),
    );
    let prompt = if new_prompt { NEW_PROMPT } else { PROMPT };
    let work = list(db, Stage::Entity, scope, prompt, None);
    let pair = work
        .iter()
        .find(|work| work.target_key == pair.key(PairKind::Entity))
        .unwrap();
    request(Stage::Entity, pair, prompt, None)
}

fn open_count(db: &TestDb) -> i64 {
    db.query_i64("SELECT count(*) FROM entity_profile WHERE known_to IS NULL")
}

#[test]
fn transitive_profile_is_versioned_and_indexed_and_uses_only_its_own_input_fingerprint() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let (_, _, a) = entity(&db, scope, "Beacon", Some("Monitors requests"));
    let (_, _, b) = entity(&db, scope, "Light", None);
    let (_, _, c) = entity(&db, scope, "Tower", Some("Alerts operators"));
    entity(&db, scope, "Unconnected", None);
    db.entity_judgment(a, b, EntityDecision::Same);
    db.entity_judgment(b, c, EntityDecision::Same);

    let work = list(&db, Stage::Profile, scope, PROMPT, None);
    assert_eq!(work.len(), 1);
    let mut request = request(Stage::Profile, &work[0], PROMPT, None);
    let prepared = prepare(&db, &request);
    assert_eq!(prepare(&db, &request), prepared);
    let mut originals = [
        (a, "Beacon", Some("Monitors requests")),
        (b, "Light", None),
        (c, "Tower", Some("Alerts operators")),
    ];
    originals.sort_by_key(|(id, ..)| *id.as_bytes());
    let expected = originals
        .into_iter()
        .enumerate()
        .map(|(index, (_, name, description))| {
            json!({"id":format!("e{}", index + 1),"name":name,"description":description})
        })
        .collect::<Vec<_>>();
    assert_eq!(
        serde_json::to_value(&prepared.input).unwrap(),
        json!({"entities":expected})
    );
    assert_eq!(db.count("entity_profile"), 0);
    assert_eq!(save(&db, &prepared.ticket, PROFILE), Published);
    assert_eq!(save(&db, &prepared.ticket, PROFILE), Stale);
    assert_eq!(open_count(&db), 1);
    assert_eq!(db.count("entity_profile_member"), 3);
    assert!(list(&db, Stage::Profile, scope, PROMPT, None).is_empty());

    assert_eq!(list(&db, Stage::Profile, scope, NEW_PROMPT, None), work);
    request.prompt = NEW_PROMPT;
    request.input_limit_bytes -= 1;
    let next = prepare(&db, &request);
    assert_eq!(
        save(
            &db,
            &next.ticket,
            r#"{"name":"Light","description":"Alert service"}"#
        ),
        Published
    );
    assert!(list(&db, Stage::Profile, scope, NEW_PROMPT, None).is_empty());
    assert_eq!(open_count(&db), 1);
    assert_eq!(db.count("entity_profile"), 2);
    assert_eq!(db.count("entity_profile_member"), 6);
    assert_eq!(db.query_i64(
        "SELECT count(*) FROM entity_profile AS old JOIN entity_profile AS new ON old.known_to = new.known_from
         WHERE old.known_from < new.known_from AND new.known_to IS NULL
           AND old.input_fingerprint <> new.input_fingerprint"
    ), 1);
    assert_eq!(db.query_i64(
        "SELECT count(*) FROM knowledge_fts JOIN knowledge_text AS k ON k.row_id = knowledge_fts.rowid
         JOIN entity_profile AS p ON p.row_id = k.record_row_id
         WHERE p.known_to IS NULL AND knowledge_fts MATCH 'light OR alert'
           AND k.kind IN ('profile_name', 'profile_description')"
    ), 2);
}

#[test]
fn growing_a_component_and_adding_an_internal_different_each_close_its_profile() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let (_, _, a) = entity(&db, scope, "Beacon", Some("A"));
    let (_, _, b) = entity(&db, scope, "Beacon", Some("B"));
    let (_, _, c) = entity(&db, scope, "Beacon", Some("C"));
    db.entity_judgment(a, b, EntityDecision::Same);
    db.profile(scope, "Beacon", Some("Old"), &[a, b]);

    let old_work = list(&db, Stage::Profile, scope, PROMPT, None);
    let old = prepare(&db, &request(Stage::Profile, &old_work[0], PROMPT, None));
    let connects = prepare(&db, &entity_request(&db, scope, b, c, false));
    assert_eq!(
        save(
            &db,
            &connects.ticket,
            r#"{"judgments":[{"entityIds":["e1","e2"],"decision":"same"}]}"#
        ),
        Published
    );
    assert_eq!(open_count(&db), 0);
    assert_eq!(save(&db, &old.ticket, PROFILE), Stale);
    let expanded = list(&db, Stage::Profile, scope, PROMPT, None);
    assert_eq!(expanded.len(), 1);
    assert_ne!(expanded[0].target_key, old_work[0].target_key);
    let expanded = prepare(&db, &request(Stage::Profile, &expanded[0], PROMPT, None));
    assert!(matches!(&expanded.input, Some(LlmInput::Profile(input)) if input.entities.len() == 3));
    assert_eq!(save(&db, &expanded.ticket, PROFILE), Published);

    let conflicts = prepare(&db, &entity_request(&db, scope, a, c, false));
    assert_eq!(
        save(
            &db,
            &conflicts.ticket,
            r#"{"judgments":[{"entityIds":["e1","e2"],"decision":"different"}]}"#
        ),
        Published
    );
    assert_eq!(open_count(&db), 0);
    assert!(list(&db, Stage::Profile, scope, NEW_PROMPT, None).is_empty());
    assert_eq!(
        db.query_i64(
            "SELECT count(*) FROM entity_profile AS p JOIN entity_judgment AS j
         ON p.known_to = j.known_from WHERE p.known_to IS NOT NULL"
        ),
        2
    );
}

#[test]
fn replacing_a_same_edge_can_split_the_component_and_close_the_profile() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let (_, _, a) = entity(&db, scope, "Beacon", Some("A"));
    let (_, _, b) = entity(&db, scope, "Beacon", Some("B"));
    let (_, _, c) = entity(&db, scope, "Beacon", Some("C"));
    db.entity_judgment(a, b, EntityDecision::Same);
    db.entity_judgment(b, c, EntityDecision::Same);
    db.profile(scope, "Beacon", Some("Old"), &[a, b, c]);

    let split = prepare(&db, &entity_request(&db, scope, b, c, true));
    assert_eq!(save(&db, &split.ticket, r#"{"judgments":[]}"#), Published);
    assert_eq!(open_count(&db), 0);
    let work = list(&db, Stage::Profile, scope, PROMPT, None);
    assert_eq!(work.len(), 1);
    let smaller = prepare(&db, &request(Stage::Profile, &work[0], PROMPT, None));
    let Some(LlmInput::Profile(input)) = smaller.input else {
        panic!("expected smaller profile")
    };
    let mut descriptions = input
        .entities
        .iter()
        .map(|entity| entity.description.as_deref())
        .collect::<Vec<_>>();
    descriptions.sort_unstable();
    assert_eq!(descriptions, [Some("A"), Some("B")]);
}

#[test]
fn responses_validate_original_names_nullable_descriptions_and_limits() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let name = "😀".repeat(512);
    // The fixture uses short evidence so the long name only exercises the profile's limit.
    let memory = db.memory(scope, "original");
    let claim = db.claim(scope, "original", &[memory]);
    let a = db.entity(scope, &name, Some("A"), &[(claim, true)]);
    let b = db.entity(scope, "Beacon", None, &[(claim, true)]);
    db.entity_judgment(a, b, EntityDecision::Same);
    let work = list(&db, Stage::Profile, scope, PROMPT, None);
    let prepared = prepare(&db, &request(Stage::Profile, &work[0], PROMPT, None));

    for response in [
        json!({"name":"Unlisted","description":null}),
        json!({"name":"Beacon"}),
        json!({"name":"Beacon","description":"","extra":false}),
        json!({"name":"Beacon","description":""}),
        json!({"name":"Beacon","description":"NUL\0"}),
        json!({"name":format!("{name}a"),"description":null}),
        json!({"name":"Beacon","description":format!("{}a","😀".repeat(4096))}),
        json!(["Beacon", null]),
    ] {
        assert_eq!(save(&db, &prepared.ticket, &response.to_string()), Invalid);
    }
    assert_eq!(open_count(&db), 0);
    assert_eq!(
        save(
            &db,
            &prepared.ticket,
            &json!({"name":name,"description":"😀".repeat(4096)}).to_string()
        ),
        Published
    );
}

#[test]
fn failure_clearing_and_forgetting_members_keep_the_profile_ticket_contract() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let (memory, _, a) = entity(&db, scope, "Beacon", None);
    let (_, _, b) = entity(&db, scope, "Other", None);
    db.entity_judgment(a, b, EntityDecision::Same);
    let work = list(&db, Stage::Profile, scope, PROMPT, None);
    let prepared = prepare(&db, &request(Stage::Profile, &work[0], PROMPT, None));
    let cancel = Cancel::new();
    assert_eq!(save(&db, &prepared.ticket, PROFILE), Invalid);
    assert!(
        db.mark_llm_failed(&prepared.ticket, "invalid-response", &cancel)
            .unwrap()
    );
    assert!(list(&db, Stage::Profile, scope, NEW_PROMPT, None).is_empty());
    assert_eq!(
        db.clear_llm_failures(Stage::Profile, scope, &cancel)
            .unwrap(),
        1
    );
    assert_eq!(list(&db, Stage::Profile, scope, PROMPT, None), work);
    db.forget(scope, &[memory], &cancel).unwrap();
    assert_eq!(
        save(
            &db,
            &prepared.ticket,
            r#"{"name":"Beacon","description":null}"#
        ),
        Stale
    );
    assert_eq!(db.count("entity_profile"), 0);
    assert!(
        !db.mark_llm_failed(&prepared.ticket, "forgotten", &cancel)
            .unwrap()
    );
}
