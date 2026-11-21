use super::judge::fixtures::{
    NEW_PROMPT, PROMPT, entity, list, prepare, request, row, save, target,
};
use super::judge::{Pair, PairKind};
use crate::llm::{LlmInput, SaveLlmOutcome::*};
use crate::testing::TestDb;
use crate::{Cancel, EntityId, Stage, VectorSubjectId};
use rusqlite::params;
use serde_json::json;

const SAME: &str = r#"{"judgments":[{"entityIds":["e1","e2"],"decision":"same"}]}"#;
const DIFFERENT: &str = r#"{"judgments":[{"entityIds":["e1","e2"],"decision":"different"}]}"#;

fn entity_row(db: &TestDb, entity: EntityId) -> i64 {
    row(db, "entity", "entity_id", entity.as_bytes())
}

#[test]
fn stored_pairs_are_ordered_limited_and_require_two_published_endpoints_in_scope() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let outside = db.scope("outside");
    let target = target(7);
    let (_, _, a) = entity(&db, scope, "Beacon", None);
    let (_, _, b) = entity(&db, scope, "Station", None);
    let (_, _, c) = entity(&db, scope, "Beacon", None);
    let (_, _, d) = entity(&db, scope, "Station", None);
    for id in [c, b] {
        db.vector(&target, VectorSubjectId::EntityName(id), &[1.0, 0.0]);
    }
    entity(&db, outside, "Beacon", None);
    entity(&db, outside, "Beacon", None);
    let (_, _, unpublished) = entity(&db, scope, "Beacon", None);
    let cancel = Cancel::new();
    db.write(&cancel, |writer| {
        writer.execute(
            "UPDATE entity SET known_from = NULL WHERE entity_id = ?",
            [unpublished],
        )?;
        Ok(())
    })
    .unwrap();

    let work = list(&db, Stage::Entity, scope, PROMPT, None);
    let expected = [(a, c), (b, c), (b, d)].map(|(left, right)| {
        Pair::ordered(entity_row(&db, left), entity_row(&db, right)).key(PairKind::Entity)
    });
    assert_eq!(
        work.iter().map(|item| item.target_key).collect::<Vec<_>>(),
        expected
    );
    let invalid_target = crate::VectorTarget {
        dimensions: 0,
        ..target
    };
    let limited = db
        .list_llm_work(
            Stage::Entity,
            &[scope, scope],
            PROMPT,
            Some(&invalid_target),
            2,
            &cancel,
        )
        .unwrap();
    assert_eq!(limited, work[..2]);
    assert!(
        limited
            .iter()
            .all(|work| work.scope_id == scope && work.first_pending_saved_at.is_none())
    );
    let unpublished_pair =
        Pair::ordered(entity_row(&db, c), entity_row(&db, unpublished)).key(PairKind::Entity);
    let request = request(
        Stage::Entity,
        &crate::llm::LlmWork {
            target_key: unpublished_pair,
            ..work[0].clone()
        },
        PROMPT,
        None,
    );
    assert!(db.prepare_llm_input(&request, &cancel).unwrap().is_none());
}

#[test]
fn name_matches_normalize_unicode_whitespace_without_rewriting_input() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let original = "  Béacon\u{3000}\tSERVICE  ";
    entity(&db, scope, original, None);
    for _ in 0..6 {
        entity(&db, scope, "béacon service", None);
    }
    entity(&db, scope, "béaconservice", None);

    let work = list(&db, Stage::Entity, scope, PROMPT, None);
    assert_eq!(work.len(), 21);
    let prepared = prepare(&db, &request(Stage::Entity, &work[0], PROMPT, None));
    let Some(LlmInput::Entity(input)) = prepared.input else {
        panic!("expected an Entity comparison");
    };
    assert_eq!(input.source.name, original);
    assert_eq!(input.candidates[0].name, "béacon service");
}

#[test]
fn preparation_supplies_related_claims_and_rejects_invalid_responses() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    entity(&db, scope, "Beacon", Some("Service"));
    entity(&db, scope, "Beacon", None);
    let work = list(&db, Stage::Entity, scope, PROMPT, None);
    let request = request(Stage::Entity, &work[0], PROMPT, None);
    let prepared = prepare(&db, &request);
    assert_eq!(prepared, prepare(&db, &request));
    assert_eq!(db.count("entity_judgment"), 0);
    assert_eq!(
        serde_json::to_value(&prepared.input).unwrap(),
        json!({
            "source":{"id":"e1","name":"Beacon","description":"Service","contextTexts":["Beacon claim"]},
            "candidates":[{"id":"e2","name":"Beacon","description":null,"contextTexts":["Beacon claim"]}]
        })
    );
    for response in [
        r#"{"judgments":[{"entityIds":["e2","e1"],"decision":"same"}]}"#,
        r#"{"judgments":[{"entityIds":["e1","e3"],"decision":"same"}]}"#,
        r#"{"judgments":[{"entityIds":["e1","e2"],"decision":"unknown"}]}"#,
        r#"{"judgments":[{"entityIds":["e1","e2"],"decision":"same","extra":0}]}"#,
        r#"{"judgments":[[["e1","e2"],"same"]]}"#,
        r#"{"judgments":[{"entityIds":["e1","e2"],"decision":"same"},{"entityIds":["e1","e2"],"decision":"same"}]}"#,
    ] {
        assert_eq!(save(&db, &prepared.ticket, response), Invalid, "{response}");
    }
    assert_eq!(db.count("entity_judgment"), 0);
    assert_eq!(
        save(&db, &prepared.ticket, r#"{"judgments":[]}"#),
        Published
    );
    let actual: String = db
        .read(&Cancel::new(), |reader| {
            Ok(reader.query_row("SELECT decision FROM entity_judgment", [], |row| row.get(0))?)
        })
        .unwrap();
    assert_eq!(actual, "indeterminate");
}

#[test]
fn prompt_change_versions_the_ordered_pair_and_competing_tickets_go_stale() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let (_, _, a) = entity(&db, scope, "Beacon", Some("A"));
    let (_, _, b) = entity(&db, scope, "Beacon", Some("B"));
    let work = list(&db, Stage::Entity, scope, PROMPT, None);
    assert_eq!(work.len(), 1);
    let first = prepare(&db, &request(Stage::Entity, &work[0], PROMPT, None));
    let competing = prepare(&db, &request(Stage::Entity, &work[0], NEW_PROMPT, None));
    assert_eq!(save(&db, &first.ticket, SAME), Published);
    assert_eq!(save(&db, &first.ticket, SAME), Stale);
    assert_eq!(save(&db, &competing.ticket, DIFFERENT), Stale);
    assert!(list(&db, Stage::Entity, scope, PROMPT, None).is_empty());
    assert_eq!(list(&db, Stage::Entity, scope, NEW_PROMPT, None), work);
    let replacement = prepare(&db, &request(Stage::Entity, &work[0], NEW_PROMPT, None));
    assert_eq!(save(&db, &replacement.ticket, DIFFERENT), Published);

    let (left, right) = (entity_row(&db, a), entity_row(&db, b));
    let records = db
        .read(&Cancel::new(), |reader| {
            let mut statement = reader.prepare(
                "SELECT decision, prompt_fingerprint, known_from, known_to FROM entity_judgment
             WHERE left_entity_row_id = ? AND right_entity_row_id = ? ORDER BY row_id",
            )?;
            Ok(statement
                .query_map(params![left, right], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, crate::PromptFingerprint>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, Option<i64>>(3)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .unwrap();
    let [old, new] = records.as_slice() else {
        panic!("unexpected records: {records:?}")
    };
    assert_eq!(
        (old.0.as_str(), old.1, old.3),
        ("same", PROMPT, Some(new.2))
    );
    assert_eq!(
        (new.0.as_str(), new.1, new.3),
        ("different", NEW_PROMPT, None)
    );
    assert!(old.2 < new.2);
}

#[test]
fn failure_marks_are_scoped_and_forgotten_endpoints_make_tickets_stale() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let other = db.scope("other");
    let (memory, _, _) = entity(&db, scope, "Beacon", None);
    entity(&db, scope, "Beacon", None);
    let work = list(&db, Stage::Entity, scope, PROMPT, None);
    let prepared = prepare(&db, &request(Stage::Entity, &work[0], PROMPT, None));
    let cancel = Cancel::new();
    assert!(
        db.mark_llm_failed(&prepared.ticket, "invalid-response", &cancel)
            .unwrap()
    );
    assert!(list(&db, Stage::Entity, scope, NEW_PROMPT, None).is_empty());
    assert_eq!(
        db.clear_llm_failures(Stage::Entity, other, &cancel)
            .unwrap(),
        0
    );
    assert_eq!(
        db.clear_llm_failures(Stage::Entity, scope, &cancel)
            .unwrap(),
        1
    );
    assert_eq!(list(&db, Stage::Entity, scope, PROMPT, None), work);
    assert_eq!(db.forget(scope, &[memory], &cancel).unwrap(), [memory]);
    assert_eq!(save(&db, &prepared.ticket, SAME), Stale);
    assert!(
        !db.mark_llm_failed(&prepared.ticket, "forgotten", &cancel)
            .unwrap()
    );
    assert_eq!(db.count("entity_judgment"), 0);
    assert_eq!(db.count("entity_candidate"), 0);
    assert_eq!(
        db.query_i64("SELECT count(*) FROM pragma_foreign_key_check"),
        0
    );
    assert_eq!(db.count("llm_failure"), 0);
}

#[test]
fn vector_only_pairs_survive_target_deletion_and_entity_work_ignores_targets() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let (_, _, a) = entity(&db, scope, "A", None);
    let (_, _, b) = entity(&db, scope, "B", None);
    let target = target(8);
    let mismatched = crate::VectorTarget {
        dimensions: 3,
        ..target
    };
    for id in [a, b] {
        db.vector(&target, VectorSubjectId::EntityName(id), &[1.0, 0.0]);
    }
    let work = list(&db, Stage::Entity, scope, PROMPT, None);
    assert_eq!(work.len(), 1);
    assert_eq!(
        list(&db, Stage::Entity, scope, PROMPT, Some(&mismatched)),
        work
    );
    let without_target = request(Stage::Entity, &work[0], PROMPT, None);
    let ready = prepare(&db, &without_target);
    assert_eq!(
        prepare(
            &db,
            &request(Stage::Entity, &work[0], PROMPT, Some(mismatched))
        ),
        ready
    );
    let cancel = Cancel::new();
    db.delete_vectors(target.id, &cancel).unwrap();
    assert_eq!(list(&db, Stage::Entity, scope, PROMPT, None), work);
    let mut ticket = ready.ticket;
    ticket.vector_target = Some(crate::VectorTarget {
        max_chars: 0,
        ..target
    });
    assert_eq!(save(&db, &ticket, SAME), Published);
}

#[test]
fn a_pair_with_both_entities_but_without_a_candidate_row_is_stale() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    entity(&db, scope, "match", None);
    entity(&db, scope, "match", None);
    let work = list(&db, Stage::Entity, scope, PROMPT, None);
    let request = request(Stage::Entity, &work[0], PROMPT, None);
    let ready = prepare(&db, &request);
    let cancel = Cancel::new();
    db.write(&cancel, |writer| {
        assert_eq!(writer.execute("DELETE FROM entity_candidate", [])?, 1);
        writer.mark_deleted();
        Ok(())
    })
    .unwrap();
    assert_eq!(db.count("entity"), 2);
    assert!(db.prepare_llm_input(&request, &cancel).unwrap().is_none());
    assert_eq!(save(&db, &ready.ticket, SAME), Stale);
}
