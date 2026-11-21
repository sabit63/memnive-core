use super::super::entity::judge::fixtures::{
    LIMIT, NEW_PROMPT, PROMPT, entity, list, prepare, request, row, save, target,
};
use super::{Pair, PairKind};
use crate::llm::{LlmInput, LlmWork, SaveLlmOutcome::*};
use crate::testing::{TestClaim, TestDb, TestMemory};
use crate::{
    Cancel, ClaimDecision, ClaimId, EntityDecision, Position, ScopeId, Stage, TimeAxis, TimeBound,
    VectorSubjectId,
};
use rusqlite::params;
use serde_json::json;
use std::collections::BTreeSet;

const OUTSIDE: &str =
    r#"[{"pair":"p1","decision":"outside","notes":"","supportClaims":["c1","c2"]}]"#;
const CORRECTS: &str = r#"[{"pair":"p1","decision":"corrects","notes":"Corrected value","supportClaims":["c2","c1"]}]"#;
const DIFFERS: &str = r#"{"judgments":[{"entityIds":["e1","e2"],"decision":"different"}]}"#;

fn claim_row(db: &TestDb, id: ClaimId) -> i64 {
    row(db, "claim", "claim_id", id.as_bytes())
}

fn plain_claim(db: &TestDb, scope: ScopeId, text: &str) -> ClaimId {
    let memory = db.memory(scope, "evidence");
    db.claim(scope, text, &[memory])
}

fn pair(work: &LlmWork) -> Pair {
    Pair::from_key(work.target_key, PairKind::Claim).unwrap()
}

#[test]
fn only_first_identity_judgments_block_both_endpoints_and_claims_without_candidates_proceed() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let (_, waiting_a, _) = entity(&db, scope, "Shared", None);
    let (_, waiting_b, _) = entity(&db, scope, "Shared", None);
    let (_, unrelated, _) = entity(&db, scope, "No candidate", None);
    let independent = plain_claim(&db, scope, "Unattached");
    let outside = db.scope("outside");
    plain_claim(&db, outside, "Foreign");
    let memory = db.memory(scope, "draft evidence");
    let _draft = db.claim_with(&TestClaim {
        published: false,
        ..TestClaim::new(scope, "Draft", &[memory])
    });

    let work = list(&db, Stage::Claim, scope, PROMPT, None);
    let ready = [claim_row(&db, unrelated), claim_row(&db, independent)];
    assert_eq!(
        work.iter().map(pair).collect::<Vec<_>>(),
        [
            Pair {
                first: ready[0],
                second: ready[1]
            },
            Pair {
                first: ready[1],
                second: ready[0]
            },
        ]
    );

    let entity_work = list(&db, Stage::Entity, scope, PROMPT, None);
    let comparison = prepare(&db, &request(Stage::Entity, &entity_work[0], PROMPT, None));
    let cancel = Cancel::new();
    assert!(
        db.mark_llm_failed(&comparison.ticket, "provider", &cancel)
            .unwrap()
    );
    let unblocked = list(&db, Stage::Claim, scope, PROMPT, None);
    assert_eq!(unblocked.len(), 12);
    let waiting = claim_row(&db, waiting_a);
    let unblocked_work = unblocked
        .iter()
        .find(|work| pair(work).first == waiting)
        .unwrap();
    let unblocked_request = request(Stage::Claim, unblocked_work, PROMPT, None);
    let prepared = prepare(&db, &unblocked_request);
    assert!(prepared.input.is_some());
    assert_eq!(
        db.clear_llm_failures(Stage::Entity, scope, &cancel)
            .unwrap(),
        1
    );
    assert_eq!(list(&db, Stage::Claim, scope, PROMPT, None), work);
    assert!(
        db.prepare_llm_input(&unblocked_request, &cancel)
            .unwrap()
            .is_none()
    );
    assert_eq!(save(&db, &prepared.ticket, OUTSIDE), Stale);
    assert_eq!(save(&db, &comparison.ticket, DIFFERS), Published);

    assert_eq!(
        list(&db, Stage::Entity, scope, NEW_PROMPT, None),
        entity_work
    );
    let included = list(&db, Stage::Claim, scope, NEW_PROMPT, None);
    assert_eq!(included.len(), 12);
    assert_eq!(
        included
            .iter()
            .flat_map(|work| {
                let p = pair(work);
                [p.first, p.second]
            })
            .collect::<BTreeSet<_>>(),
        ready
            .into_iter()
            .chain([claim_row(&db, waiting_a), claim_row(&db, waiting_b)])
            .collect()
    );
    db.write(&cancel, |writer| {
        assert_eq!(
            writer.execute("UPDATE entity_judgment SET known_to = ?", [writer.now()])?,
            1
        );
        Ok(())
    })
    .unwrap();
    assert_eq!(list(&db, Stage::Claim, scope, NEW_PROMPT, None), included);
    let request = request(Stage::Claim, &included[0], NEW_PROMPT, None);
    assert!(prepare(&db, &request).input.is_some());
}

#[test]
fn vector_identity_candidates_can_make_a_prepared_claim_pair_stale() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let (_, source, first) = entity(&db, scope, "Source", None);
    let (_, _, second) = entity(&db, scope, "Peer", None);
    let target = target(11);
    let initial = list(&db, Stage::Claim, scope, PROMPT, None);
    assert_eq!(initial.len(), 2);
    assert_eq!(pair(&initial[0]).first, claim_row(&db, source));
    let prepared = prepare(&db, &request(Stage::Claim, &initial[0], PROMPT, None));
    for id in [first, second] {
        db.vector(&target, VectorSubjectId::EntityName(id), &[1.0, 0.0]);
    }
    assert!(list(&db, Stage::Claim, scope, PROMPT, Some(&target)).is_empty());
    assert!(list(&db, Stage::Claim, scope, PROMPT, None).is_empty());
    assert_eq!(save(&db, &prepared.ticket, OUTSIDE), Stale);
    assert!(
        !db.mark_llm_failed(&prepared.ticket, "blocked", &Cancel::new())
            .unwrap()
    );

    let identity = list(&db, Stage::Entity, scope, PROMPT, Some(&target));
    let identity = prepare(
        &db,
        &request(Stage::Entity, &identity[0], PROMPT, Some(target)),
    );
    assert_eq!(save(&db, &identity.ticket, DIFFERS), Published);
    assert_eq!(
        list(&db, Stage::Claim, scope, PROMPT, Some(&target)),
        initial
    );
}

#[test]
fn candidates_are_ranked_by_shared_identity_words_and_vector_without_filtering() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let source = plain_claim(&db, scope, "switch deploy");
    let lonely = plain_claim(&db, scope, "island");
    let lower_vector = plain_claim(&db, scope, "deploy low");
    let higher_vector = plain_claim(&db, scope, "deploy high");
    let lexical = plain_claim(&db, scope, "switch deploy similar");
    let shared = plain_claim(&db, scope, "totally different");
    let a = db.entity(scope, "First", None, &[(source, false)]);
    let b = db.entity(scope, "Alternate", None, &[(shared, false)]);
    db.entity_judgment(a, b, EntityDecision::Same);

    let target = target(12);
    for (id, vector) in [
        (source, [1.0, 0.0]),
        (lower_vector, [0.0, 1.0]),
        (higher_vector, [1.0, 0.0]),
    ] {
        db.vector(&target, VectorSubjectId::Claim(id), &vector);
    }
    let with_vectors = list(&db, Stage::Claim, scope, PROMPT, Some(&target));
    assert_eq!(with_vectors.len(), 30);
    let ranked = |work: &[LlmWork]| {
        let source = claim_row(&db, source);
        work.iter()
            .map(pair)
            .filter(|pair| pair.first == source)
            .map(|pair| pair.second)
            .collect::<Vec<_>>()
    };
    let expected = |ids: [ClaimId; 5]| ids.map(|id| claim_row(&db, id));
    assert_eq!(
        ranked(&with_vectors),
        expected([shared, lexical, higher_vector, lower_vector, lonely])
    );
    assert_eq!(
        ranked(&list(&db, Stage::Claim, scope, PROMPT, None)),
        expected([shared, lexical, lower_vector, higher_vector, lonely])
    );
    let limited = db
        .list_llm_work(
            Stage::Claim,
            &[scope],
            PROMPT,
            Some(&target),
            2,
            &Cancel::new(),
        )
        .unwrap();
    assert_eq!(limited, with_vectors[..2]);
}

#[test]
fn full_length_claims_fit_one_request_and_small_limits_return_only_a_ticket() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let memory = db.memory_with(&TestMemory {
        saved_time_zone: "Asia/Tokyo",
        ..TestMemory::new(scope, "evidence")
    });
    let text = "界".repeat(5_461) + "!";
    assert_eq!(text.len(), 16 * 1024);
    let source = db.claim_with(&TestClaim {
        position: Some(Position::Withdrawn),
        ..TestClaim::new(scope, &text, &[memory])
    });
    let candidate = plain_claim(&db, scope, &text);
    db.claim_time(
        source,
        TimeAxis::ValidFrom,
        &TimeBound::Absolute {
            value: "2026-11-22".into(),
            basis: Some(0),
            resolved_at: Some(1),
        },
    );
    db.claim_time(source, TimeAxis::ValidTo, &TimeBound::Unbounded);
    db.claim_time(
        candidate,
        TimeAxis::ValidFrom,
        &TimeBound::Relative {
            basis: 0,
            offset_days: 1,
            resolved_at: Some(1_000),
        },
    );

    let work = list(&db, Stage::Claim, scope, PROMPT, None);
    let mut request = request(Stage::Claim, &work[0], PROMPT, None);
    assert_eq!(request.input_limit_bytes, LIMIT);
    let ready = prepare(&db, &request);
    assert_eq!(prepare(&db, &request), ready);
    assert_eq!(db.count("claim_judgment"), 0);
    let Some(LlmInput::Claim(input)) = &ready.input else {
        panic!("expected full Claim comparison")
    };
    assert_eq!(
        serde_json::to_value(input).unwrap(),
        json!({
            "pair":"p1","notes":"",
            "source":{"id":"c1","text":text,"complete":true,"position":"withdrawn",
                "validTime":{"from":"2026-11-22 (Asia/Tokyo)","to":"unbounded"}},
            "candidate":{"id":"c2","text":text,"complete":true,"position":null,
                "validTime":{"from":"1970-01-01T00:00:01.000Z","to":null}}
        })
    );
    request.input_limit_bytes = u32::try_from(ready.markdown.as_ref().unwrap().len()).unwrap();
    let exact = prepare(&db, &request);
    assert_eq!(exact.input, ready.input);
    assert_eq!(exact.markdown, ready.markdown);
    request.input_limit_bytes -= 1;
    let small = prepare(&db, &request);
    assert!(small.input.is_none());
    assert!(small.markdown.is_none());
    assert_eq!(prepare(&db, &request), small);
    assert_eq!(save(&db, &small.ticket, OUTSIDE), Invalid);

    let cancel = Cancel::new();
    assert!(
        db.mark_llm_failed(&small.ticket, "input-limit", &cancel)
            .unwrap()
    );
    assert_eq!(list(&db, Stage::Claim, scope, PROMPT, None), work[1..]);
    assert_eq!(
        db.clear_llm_failures(Stage::Claim, scope, &cancel).unwrap(),
        1
    );
    assert_eq!(list(&db, Stage::Claim, scope, PROMPT, None), work);
    assert_eq!(
        save(
            &db,
            &ready.ticket,
            r#"[{"pair":"p1","decision":"withdraws","notes":"","supportClaims":["c1","c2"]}]"#
        ),
        Published
    );
}

#[test]
fn invalid_responses_leave_no_rows_and_rejudgments_keep_direction_and_history() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let memory = db.memory(scope, "source evidence");
    let source = db.claim(scope, "Source", &[memory]);
    let candidate = plain_claim(&db, scope, "Candidate");
    let work = list(&db, Stage::Claim, scope, PROMPT, None);
    assert_eq!(
        work.iter().map(pair).collect::<Vec<_>>(),
        [
            Pair {
                first: claim_row(&db, source),
                second: claim_row(&db, candidate)
            },
            Pair {
                first: claim_row(&db, candidate),
                second: claim_row(&db, source)
            },
        ]
    );
    let first = prepare(&db, &request(Stage::Claim, &work[0], PROMPT, None));
    let reverse = prepare(&db, &request(Stage::Claim, &work[1], PROMPT, None));
    let competing = prepare(&db, &request(Stage::Claim, &work[0], NEW_PROMPT, None));
    for response in [
        "[]",
        r#"[["p1","outside","",["c1","c2"]]]"#,
        r#"[{"pair":"p2","decision":"outside","notes":"","supportClaims":["c1","c2"]}]"#,
        r#"[{"pair":"p1","decision":"outside","notes":"","supportClaims":["c1","c3"]}]"#,
        r#"[{"pair":"p1","decision":"outside","notes":"","supportClaims":["c1","c1"]}]"#,
        r#"[{"pair":"p1","decision":null,"notes":"","supportClaims":["c1","c2"]}]"#,
        r#"[{"pair":"p1","decision":"wrong","notes":"","supportClaims":["c1","c2"]}]"#,
        r#"[{"pair":"p1","decision":"outside","notes":"","supportClaims":["c1","c2"],"extra":0}]"#,
        r#"[{"pair":"p1","decision":"outside","supportClaims":["c1","c2"]}]"#,
        &json!([{"pair":"p1","decision":"outside","notes":"a".repeat(8193),"supportClaims":["c1","c2"]}]).to_string(),
        &json!([{"pair":"p1","decision":"outside","notes":"NUL\0","supportClaims":["c1","c2"]}]).to_string(),
    ] {
        assert_eq!(save(&db, &first.ticket, response), Invalid);
    }
    assert_eq!(db.count("claim_judgment"), 0);
    assert_eq!(save(&db, &first.ticket, OUTSIDE), Published);
    assert_eq!(save(&db, &competing.ticket, CORRECTS), Stale);
    assert_eq!(list(&db, Stage::Claim, scope, PROMPT, None), work[1..]);
    let next = prepare(&db, &request(Stage::Claim, &work[0], NEW_PROMPT, None));
    assert_eq!(save(&db, &next.ticket, CORRECTS), Published);
    assert_eq!(
        save(
            &db,
            &reverse.ticket,
            r#"[{"pair":"p1","decision":"indeterminate","notes":"","supportClaims":["c1","c2"]}]"#
        ),
        Published
    );
    assert_eq!(db.count("claim_judgment"), 3);

    let pair = pair(&work[0]);
    let actual = db
        .read(&Cancel::new(), |reader| {
            let mut statement = reader.prepare(
                "SELECT decision, prompt_fingerprint, known_from, known_to FROM claim_judgment
             WHERE source_claim_row_id = ? AND candidate_claim_row_id = ? ORDER BY row_id",
            )?;
            Ok(statement
                .query_map(params![pair.first, pair.second], |row| {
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
    let [old, new] = actual.as_slice() else {
        panic!("unexpected judgments: {actual:?}")
    };
    assert_eq!(
        (old.0.as_str(), old.1, old.3),
        (ClaimDecision::Outside.as_str(), PROMPT, Some(new.2))
    );
    assert_eq!(
        (new.0.as_str(), new.1, new.3),
        (ClaimDecision::Corrects.as_str(), NEW_PROMPT, None)
    );
    let pending = list(&db, Stage::Claim, scope, NEW_PROMPT, None);
    assert_eq!(pending, work[1..]);
    let pending = prepare(&db, &request(Stage::Claim, &pending[0], NEW_PROMPT, None));
    db.forget(scope, &[memory], &Cancel::new()).unwrap();
    assert_eq!(save(&db, &pending.ticket, OUTSIDE), Stale);
    assert_eq!(db.count("claim_judgment"), 0);
}
