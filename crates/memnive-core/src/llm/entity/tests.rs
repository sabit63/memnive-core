use super::judge::fixtures::{
    NEW_PROMPT, PROMPT, entity, list, prepare, request, row, save, target,
};
use super::judge::{Pair, PairKind};
use crate::llm::{LlmInput, SaveLlmOutcome::*};
use crate::testing::TestDb;
use crate::{Cancel, EntityId, Stage, VectorSubjectId};
use rusqlite::params;
use serde_json::json;
use std::collections::BTreeSet;

const SAME: &str = r#"{"judgments":[{"entityIds":["e1","e2"],"decision":"same"}]}"#;
const DIFFERENT: &str = r#"{"judgments":[{"entityIds":["e1","e2"],"decision":"different"}]}"#;

fn entity_row(db: &TestDb, entity: EntityId) -> i64 {
    row(db, "entity", "entity_id", entity.as_bytes())
}

#[test]
fn names_and_the_top_five_for_each_field_are_unioned_in_scope() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let outside = db.scope("outside");
    let target = target(7);
    let (_, _, anchor) = entity(&db, scope, "Beacon", Some("Identifier"));
    let anchor_row = entity_row(&db, anchor);
    db.vector(&target, VectorSubjectId::EntityName(anchor), &[1.0, 0.0]);
    db.vector(
        &target,
        VectorSubjectId::EntityDescription(anchor),
        &[1.0, 0.0],
    );

    let mut names = BTreeSet::new();
    for _ in 0..6 {
        let (_, _, id) = entity(&db, scope, "Beacon", None);
        names.insert(entity_row(&db, id));
    }
    let (_, _, lower_case) = entity(&db, scope, "beacon", None);
    names.insert(entity_row(&db, lower_case));
    entity(&db, outside, "Beacon", None);
    let (_, _, unpublished) = entity(&db, scope, "Beacon", None);
    db.write(&Cancel::new(), |writer| {
        writer.execute(
            "UPDATE entity SET known_from = NULL WHERE entity_id = ?",
            [unpublished],
        )?;
        Ok(())
    })
    .unwrap();

    let mut expected = names.clone();
    for field in [
        VectorSubjectId::EntityName,
        VectorSubjectId::EntityDescription,
    ] {
        for index in 0..6 {
            let (_, _, near) = entity(&db, scope, &format!("near {index}"), Some("near"));
            db.vector(&target, field(near), &[1.0, 1.0]);
            let (_, _, far) = entity(&db, scope, &format!("far {index}"), Some("far"));
            db.vector(&target, field(far), &[0.0, -1.0]);
            if index < 5 {
                expected.insert(entity_row(&db, near));
            }
        }
    }
    let selected = |vector_target| {
        let work = list(&db, Stage::Entity, scope, PROMPT, vector_target);
        work.iter()
            .filter_map(|work| {
                let pair = Pair::from_key(work.target_key, PairKind::Entity).unwrap();
                (pair.first == anchor_row).then_some(pair.second)
            })
            .collect::<BTreeSet<_>>()
    };
    assert_eq!(selected(None), names);
    assert_eq!(selected(Some(&target)), expected);

    let cancel = Cancel::new();
    let limited = db
        .list_llm_work(
            Stage::Entity,
            &[scope, scope],
            PROMPT,
            Some(&target),
            2,
            &cancel,
        )
        .unwrap();
    assert_eq!(
        limited,
        list(&db, Stage::Entity, scope, PROMPT, Some(&target))[..2]
    );
    assert!(
        limited
            .iter()
            .all(|work| work.scope_id == scope && work.first_pending_saved_at.is_none())
    );
}

#[test]
fn name_matches_normalize_unicode_whitespace_without_rewriting_input() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let original = "  Béacon\u{3000}\tSERVICE  ";
    entity(&db, scope, original, None);
    entity(&db, scope, "béacon service", None);
    entity(&db, scope, "béaconservice", None);

    let work = list(&db, Stage::Entity, scope, PROMPT, None);
    assert_eq!(work.len(), 1);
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
    assert_eq!(db.count("llm_failure"), 0);
}

#[test]
fn a_vector_only_pair_goes_stale_when_its_target_is_deleted() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let (_, _, a) = entity(&db, scope, "A", None);
    let (_, _, b) = entity(&db, scope, "B", None);
    let target = target(8);
    for id in [a, b] {
        db.vector(&target, VectorSubjectId::EntityName(id), &[1.0, 0.0]);
    }
    let work = list(&db, Stage::Entity, scope, PROMPT, Some(&target));
    assert_eq!(work.len(), 1);
    let ready = prepare(&db, &request(Stage::Entity, &work[0], PROMPT, Some(target)));
    assert!(matches!(ready.input, Some(LlmInput::Entity(_))));
    db.delete_vectors(target.id, &Cancel::new()).unwrap();
    assert_eq!(save(&db, &ready.ticket, SAME), Stale);
}
