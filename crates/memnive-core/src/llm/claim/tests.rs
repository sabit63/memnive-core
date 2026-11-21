use super::super::entity::judge::fixtures::{
    LIMIT, PREVIOUS_PROMPT, age_judgments, built, entity, list, prepare, request, row, save,
    target, total_limit,
};
use super::{ClaimInput, markdown};
use crate::llm::{Built, PreparedLlmInput, SaveLlmOutcome::*};
use crate::testing::{TestClaim, TestDb, TestMemory};
use crate::{
    Cancel, ClaimId, Position, ScopeId, Stage, TargetKey, TimeAxis, TimeBound, VectorSubjectId,
    VectorTarget,
};
use rusqlite::params;
use serde_json::{Value, json};

fn claim_row(db: &TestDb, id: ClaimId) -> i64 {
    row(db, "claim", "claim_id", id.as_bytes())
}

fn plain_claim(db: &TestDb, scope: ScopeId, text: &str) -> ClaimId {
    let memory = db.memory(scope, "evidence");
    db.claim(scope, text, &[memory])
}

fn source_key(db: &TestDb, id: ClaimId) -> TargetKey {
    TargetKey::of_claim_source(claim_row(db, id))
}

fn embed(db: &TestDb, claims: &[ClaimId]) {
    let target = VectorTarget {
        max_chars: 16 * 1024,
        ..target(1)
    };
    for &claim in claims {
        db.vector(&target, VectorSubjectId::Claim(claim), &[1.0, 0.0]);
    }
}

fn input(db: &TestDb, prepared: &PreparedLlmInput) -> ClaimInput {
    let Built::Claim(prepared) = built(db, prepared) else {
        panic!("expected a Claim request");
    };
    prepared.input
}

fn outside(input: &ClaimInput) -> Vec<Value> {
    input
        .candidates
        .iter()
        .map(|candidate| {
            json!({
                "pair": candidate.pair,
                "decision": "outside",
                "notes": "",
                "supportClaims": [input.source.id.as_str(), candidate.claim.id.as_str()],
            })
        })
        .collect()
}

fn response(judgments: impl serde::Serialize) -> String {
    json!({"judgments": judgments}).to_string()
}

#[test]
fn listing_requires_vectors_and_pending_candidates_but_ignores_pending_entity_work() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let (_, first, _) = entity(&db, scope, "Shared", None);
    let (_, second, _) = entity(&db, scope, "Shared", None);
    let third = plain_claim(&db, scope, "Unattached");
    let other = db.scope("other");
    let foreign = [
        plain_claim(&db, other, "Foreign A"),
        plain_claim(&db, other, "Foreign B"),
    ];

    assert_eq!(list(&db, Stage::Entity, scope).len(), 1);
    assert!(list(&db, Stage::Claim, scope).is_empty());
    // Reverse Vector arrival order while preserving source row order.
    embed(&db, &[third, second, first]);
    embed(&db, &foreign);
    let work = list(&db, Stage::Claim, scope);
    assert_eq!(
        work.iter().map(|item| item.target_key).collect::<Vec<_>>(),
        [source_key(&db, second), source_key(&db, third)]
    );
    assert!(work.iter().all(|item| item.scope_id == scope));
    let cancel = Cancel::new();
    assert_eq!(
        db.list_llm_work(Stage::Claim, &[scope], 1, &cancel)
            .unwrap(),
        work[..1]
    );

    let request = request(Stage::Claim, &work[1]);
    let prepared = prepare(&db, &request);
    assert_eq!(input(&db, &prepared).candidates.len(), 2);
    assert!(
        db.mark_llm_failed(&prepared.ticket, "provider", &cancel)
            .unwrap()
    );
    assert_eq!(list(&db, Stage::Claim, scope), work[..1]);
    let response = response(outside(&input(&db, &prepared)));
    assert_eq!(save(&db, &prepared.ticket, &response), Published);
    assert_eq!(db.count("llm_failure"), 0);
    assert_eq!(list(&db, Stage::Claim, scope), work[..1]);
    assert!(db.prepare_llm_input(&request, &cancel).unwrap().is_none());
    age_judgments(&db, "claim_judgment");
    assert_eq!(list(&db, Stage::Claim, scope), work);
    let pending = prepare(&db, &request);
    assert!(
        db.mark_llm_failed(&pending.ticket, "provider", &cancel)
            .unwrap()
    );
    assert_eq!(list(&db, Stage::Claim, scope), work[..1]);
    assert_eq!(
        db.clear_llm_failures(Stage::Claim, scope, &cancel).unwrap(),
        1
    );

    db.delete_vectors(target(1).id, &cancel).unwrap();
    assert_eq!(list(&db, Stage::Claim, scope), work);
}

#[test]
fn preparation_and_listing_require_both_endpoints_to_be_published() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let old = plain_claim(&db, scope, "Candidate");
    let new = plain_claim(&db, scope, "Source");
    embed(&db, &[old, new]);
    let work = list(&db, Stage::Claim, scope);
    let request = request(Stage::Claim, &work[0]);
    let cancel = Cancel::new();
    for id in [old, new] {
        db.write(&cancel, |writer| {
            writer.execute(
                "UPDATE claim SET known_from = NULL WHERE claim_id = ?",
                [id],
            )?;
            Ok(())
        })
        .unwrap();
        assert!(list(&db, Stage::Claim, scope).is_empty());
        assert!(db.prepare_llm_input(&request, &cancel).unwrap().is_none());
        db.write(&cancel, |writer| {
            writer.execute(
                "UPDATE claim SET known_from = ? WHERE claim_id = ?",
                params![writer.now(), id],
            )?;
            Ok(())
        })
        .unwrap();
    }
    assert_eq!(list(&db, Stage::Claim, scope), work);
}

#[test]
fn preparation_packs_a_row_ordered_prefix_and_the_rest_moves_to_the_next_call() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let old = plain_claim(&db, scope, "First");
    let mid = plain_claim(&db, scope, "Second");
    let new = plain_claim(&db, scope, "Third");
    let source = plain_claim(&db, scope, "Source");
    embed(&db, &[mid, source, new, old]);
    let work = list(&db, Stage::Claim, scope);
    let mut request = request(Stage::Claim, work.last().unwrap());
    let all = prepare(&db, &request);
    let all_input = input(&db, &all);
    assert_eq!(all_input.source.text, "Source");
    assert_eq!(
        all_input
            .candidates
            .iter()
            .map(|c| (c.pair.as_str(), c.claim.id.as_str(), c.claim.text.as_str()))
            .collect::<Vec<_>>(),
        [
            ("p1", "c2", "First"),
            ("p2", "c3", "Second"),
            ("p3", "c4", "Third")
        ]
    );
    let mut prefix = all_input.clone();
    prefix.candidates.truncate(1);
    let markdown = markdown::format(&markdown::value(&prefix).unwrap());
    request.input_limit_bytes = total_limit(Stage::Claim, u32::try_from(markdown.len()).unwrap());
    let first = prepare(&db, &request);
    assert_eq!(input(&db, &first), prefix);
    assert_eq!(first.request.as_ref().unwrap().input, markdown);
    request.input_limit_bytes -= 1;
    let oversized = prepare(&db, &request);
    assert!(oversized.request.is_none());
    assert_eq!(oversized, prepare(&db, &request));
    let cancel = Cancel::new();
    assert!(
        db.mark_llm_failed(&oversized.ticket, "input-limit", &cancel)
            .unwrap()
    );
    let first_response = response(outside(&prefix));
    assert_eq!(save(&db, &oversized.ticket, &first_response), Invalid);
    assert_eq!(save(&db, &first.ticket, &first_response), Published);
    assert_eq!(db.count("llm_failure"), 0);
    assert_eq!(db.count("claim_judgment"), 1);
    assert_eq!(
        save(&db, &all.ticket, &response(outside(&all_input))),
        Stale
    );
    assert!(
        !db.mark_llm_failed(&oversized.ticket, "input-limit", &cancel)
            .unwrap()
    );

    request.input_limit_bytes = total_limit(Stage::Claim, LIMIT);
    let remaining = prepare(&db, &request);
    assert_eq!(
        input(&db, &remaining)
            .candidates
            .iter()
            .map(|c| (c.pair.as_str(), c.claim.text.as_str()))
            .collect::<Vec<_>>(),
        [("p1", "Second"), ("p2", "Third")]
    );
    assert_eq!(
        save(
            &db,
            &remaining.ticket,
            &response(outside(&input(&db, &remaining)))
        ),
        Published
    );
    assert_eq!(db.count("claim_judgment"), 3);
    assert_eq!(list(&db, Stage::Claim, scope), work[..work.len() - 1]);
    assert!(db.prepare_llm_input(&request, &cancel).unwrap().is_none());
}

#[test]
fn full_claims_keep_their_text_position_and_validity_boundaries() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let memory = db.memory_with(&TestMemory {
        saved_time_zone: "Asia/Tokyo",
        ..TestMemory::new(scope, "evidence")
    });
    let text = "界".repeat(5_461) + "!";
    assert_eq!(text.len(), 16 * 1024);
    let candidate = plain_claim(&db, scope, &text);
    let source = db.claim_with(&TestClaim {
        position: Some(Position::Withdrawn),
        ..TestClaim::new(scope, &text, &[memory])
    });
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
    embed(&db, &[candidate, source]);
    let work = list(&db, Stage::Claim, scope);
    let request = request(Stage::Claim, &work[0]);
    let ready = prepare(&db, &request);
    assert_eq!(prepare(&db, &request), ready);
    assert_eq!(db.count("claim_judgment"), 0);
    assert_eq!(
        serde_json::to_value(input(&db, &ready)).unwrap(),
        json!({
            "source":{"id":"c1","text":text,"position":"withdrawn",
                "validTime":{"from":"2026-11-22 (Asia/Tokyo)","to":"unbounded"}},
            "candidates":[{"pair":"p1","claim":{"id":"c2","text":text,"position":null,
                "validTime":{"from":"1970-01-01T00:00:01.000Z","to":null}}}]
        })
    );
    assert_eq!(ready.request.unwrap().input.matches(&text).count(), 2);
}

#[test]
fn all_judgments_are_validated_before_saving_and_rejudgment_closes_history() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let a = plain_claim(&db, scope, "A");
    let b = plain_claim(&db, scope, "B");
    let source = plain_claim(&db, scope, "Source");
    embed(&db, &[a, b, source]);
    let work = list(&db, Stage::Claim, scope);
    let first = prepare(&db, &request(Stage::Claim, &work[1]));
    let competing = prepare(&db, &request(Stage::Claim, &work[1]));
    let valid = outside(&input(&db, &first));
    let [one, two] = valid.as_slice() else {
        panic!("expected two judgments")
    };
    assert_eq!(save(&db, &first.ticket, &json!(valid).to_string()), Invalid);
    for invalid in [
        response(json!([])),
        response([one]),
        response([one, two, two]),
        response([one, one]),
        response(json!([one, ["p2", "outside", "", ["c1", "c3"]]])),
    ] {
        assert_eq!(save(&db, &first.ticket, &invalid), Invalid);
    }
    for (field, invalid) in [
        ("pair", json!("p3")),
        ("supportClaims", json!(["c1", "c2"])),
        ("supportClaims", json!(["c1", "c1"])),
        ("decision", Value::Null),
        ("decision", json!("wrong")),
        ("extra", json!(0)),
        ("notes", json!("a".repeat(8_193))),
        ("notes", json!("\\ ".repeat(3_000))),
        ("notes", json!("NUL\0")),
    ] {
        let mut wrong = two.clone();
        wrong[field] = invalid;
        assert_eq!(
            save(&db, &first.ticket, &response([one, &wrong])),
            Invalid,
            "{field}"
        );
    }
    let mut missing_notes = two.clone();
    missing_notes.as_object_mut().unwrap().remove("notes");
    assert_eq!(
        save(&db, &first.ticket, &response([one, &missing_notes])),
        Invalid
    );
    assert_eq!(db.count("claim_judgment"), 0);

    assert_eq!(save(&db, &first.ticket, &response([two, one])), Published);
    assert_eq!(db.count("claim_judgment"), 2);
    assert_eq!(save(&db, &competing.ticket, &response(valid)), Stale);
    assert_eq!(list(&db, Stage::Claim, scope), work[..1]);
    age_judgments(&db, "claim_judgment");
    assert_eq!(list(&db, Stage::Claim, scope), work);
    let next = prepare(&db, &request(Stage::Claim, &work[1]));
    let mut replacements = outside(&input(&db, &next));
    replacements[0]["decision"] = json!("corrects");
    replacements[0]["notes"] = json!("corrected value");
    replacements[0]["supportClaims"] = json!(["c2", "c1"]);
    replacements[1]["decision"] = json!("withdraws");
    assert_eq!(save(&db, &next.ticket, &response(replacements)), Published);
    assert_eq!(db.count("claim_judgment"), 4);

    let source = claim_row(&db, source);
    for (candidate, expected) in [(a, "corrects"), (b, "withdraws")] {
        let candidate = claim_row(&db, candidate);
        let history = db
            .read(&Cancel::new(), |reader| {
                let mut statement = reader.prepare(
                    "SELECT decision, prompt_fingerprint, known_from, known_to FROM claim_judgment
                 WHERE source_claim_row_id = ? AND candidate_claim_row_id = ? ORDER BY row_id",
                )?;
                Ok(statement
                    .query_map(params![source, candidate], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, [u8; 32]>(1)?,
                            row.get::<_, i64>(2)?,
                            row.get::<_, Option<i64>>(3)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .unwrap();
        let [old, new] = history.as_slice() else {
            panic!("unexpected history: {history:?}")
        };
        assert_eq!(
            (old.0.as_str(), old.1, old.3),
            ("outside", PREVIOUS_PROMPT, Some(new.2))
        );
        assert_eq!(
            (new.0.as_str(), new.1, new.3),
            (
                expected,
                super::prompt::for_stage(Stage::Claim).fingerprint(),
                None
            )
        );
    }
    assert_eq!(list(&db, Stage::Claim, scope), work[..1]);
}

#[test]
fn deleting_a_candidate_stales_the_batch_even_while_the_source_has_work() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let memory = db.memory(scope, "forget this");
    let deleted = db.claim(scope, "Candidate 1", &[memory]);
    let kept = plain_claim(&db, scope, "Candidate 2");
    let source = plain_claim(&db, scope, "Source");
    embed(&db, &[deleted, kept, source]);
    let work = list(&db, Stage::Claim, scope);
    let request = request(Stage::Claim, &work[1]);
    let before = prepare(&db, &request);
    assert_eq!(input(&db, &before).candidates.len(), 2);
    let response = response(outside(&input(&db, &before)));
    assert_eq!(
        db.forget(scope, &[memory], &Cancel::new()).unwrap(),
        [memory]
    );
    let after = prepare(&db, &request);
    assert_eq!(input(&db, &after).candidates.len(), 1);
    assert_eq!(input(&db, &after).candidates[0].claim.text, "Candidate 2");
    assert_eq!(save(&db, &before.ticket, &response), Stale);
    assert_eq!(db.count("claim_judgment"), 0);
    assert_eq!(db.count("claim_candidate"), 1);
    assert_eq!(
        db.query_i64("SELECT count(*) FROM pragma_foreign_key_check"),
        0
    );
}

#[test]
fn oversized_markdown_fences_count_toward_the_input_limit() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let text = "`".repeat(16 * 1024);
    let old = plain_claim(&db, scope, &text);
    let new = plain_claim(&db, scope, &text);
    embed(&db, &[old, new]);
    let work = list(&db, Stage::Claim, scope);
    let mut request = request(Stage::Claim, &work[0]);
    let oversized = prepare(&db, &request);
    assert!(oversized.request.is_none());

    request.input_limit_bytes = total_limit(Stage::Claim, 100_000);
    let full = prepare(&db, &request);
    assert_eq!(input(&db, &full).candidates[0].claim.text, text);
    assert!(full.request.as_ref().unwrap().input.len() > LIMIT as usize);
}

#[test]
fn source_row_order_and_limit_apply_across_the_selected_scopes() {
    let db = TestDb::new();
    let mut scopes = [db.scope("a"), db.scope("b")];
    scopes.sort_unstable_by_key(|scope| *scope.as_bytes());
    let sources = [scopes[1], scopes[0]].map(|scope| {
        let old = plain_claim(&db, scope, "Candidate");
        let new = plain_claim(&db, scope, "Source");
        embed(&db, &[old, new]);
        source_key(&db, new)
    });
    let list = |limit| {
        db.list_llm_work(Stage::Claim, &scopes, limit, &Cancel::new())
            .unwrap()
            .into_iter()
            .map(|item| item.target_key)
            .collect::<Vec<_>>()
    };
    assert_eq!(list(2), sources);
    assert_eq!(list(1), sources[..1]);
}
