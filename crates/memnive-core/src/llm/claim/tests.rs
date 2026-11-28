use super::super::entity::judge::fixtures::{
    LIMIT, PREVIOUS_PROMPT, age_judgments, built, entity, list, prepare, request, row, save,
    target, total_limit,
};
use super::ClaimInput;
use crate::llm::{Built, PreparedLlmInput, SaveLlmOutcome::*};
use crate::testing::{TestClaim, TestDb, TestMemory};
use crate::time::bounds::timestamp;
use crate::{
    Cancel, ChunkVector, ClaimId, LlmWorkQuery, Position, SaveVectorsOutcome, ScopeId, Stage,
    SubjectVectors, TargetKey, TimeAxis, TimeBound, VectorRejection, VectorSubjectId, VectorTarget,
};
use rusqlite::{named_params, params};
use serde_json::{Value, json};

const VECTOR_TARGET: VectorTarget = VectorTarget {
    max_chars: 16 * 1024,
    ..target(1)
};
const CLAIM_QUERY: LlmWorkQuery = LlmWorkQuery::Claim(VECTOR_TARGET);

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
    for &claim in claims {
        db.vector(&VECTOR_TARGET, VectorSubjectId::Claim(claim), &[1.0, 0.0]);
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
            })
        })
        .collect()
}

fn response(judgments: impl serde::Serialize) -> String {
    json!({"judgments": judgments}).to_string()
}

fn candidate_marks(db: &TestDb, source: ClaimId) -> Vec<Option<[u8; 32]>> {
    let source = claim_row(db, source);
    db.read(&Cancel::new(), |reader| {
        let mut select = reader.prepare_cached(
            "SELECT judged_mark FROM claim_candidate WHERE source_claim_row_id = ?
             ORDER BY candidate_claim_row_id",
        )?;
        Ok(select
            .query_map([source], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    })
    .unwrap()
}

fn insert_legacy_failure(db: &TestDb, scope: ScopeId, key: TargetKey) {
    db.write(&Cancel::new(), |writer| {
        writer.execute(
            "INSERT INTO llm_failure(stage, scope_id, target_key) VALUES ('claim', ?, ?)",
            params![scope, key],
        )?;
        Ok(())
    })
    .unwrap();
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

    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    assert_eq!(
        list(&db, LlmWorkQuery::Entity(VECTOR_TARGET), scope).len(),
        1
    );
    assert!(list(&db, CLAIM_QUERY, scope).is_empty());
    // Reverse Vector arrival order while preserving source row order.
    embed(&db, &[third, second, first]);
    embed(&db, &foreign);
    let work = list(&db, CLAIM_QUERY, scope);
    assert_eq!(
        work.iter().map(|item| item.target_key).collect::<Vec<_>>(),
        [source_key(&db, second), source_key(&db, third)]
    );
    assert!(work.iter().all(|item| item.scope_id == scope));
    let cancel = Cancel::new();
    assert_eq!(
        db.list_llm_work(CLAIM_QUERY, &[scope], 1, &cancel)
            .unwrap()
            .work,
        work[..1]
    );

    let request = request(CLAIM_QUERY, &work[1]);
    let prepared = prepare(&db, &request);
    assert_eq!(input(&db, &prepared).candidates.len(), 2);
    let response = response(outside(&input(&db, &prepared)));
    assert_eq!(save(&db, &prepared.ticket, &response), Published);
    assert_eq!(db.count("llm_failure"), 0);
    assert_eq!(list(&db, CLAIM_QUERY, scope), work[..1]);
    assert!(db.prepare_llm_input(&request, &cancel).unwrap().is_none());
    age_judgments(&db);
    assert_eq!(list(&db, CLAIM_QUERY, scope), work);
    let pending = prepare(&db, &request);
    assert!(db.mark_llm_failed(&pending.ticket, &cancel).unwrap());
    assert_eq!(list(&db, CLAIM_QUERY, scope), work[..1]);
    assert_eq!(
        db.clear_llm_failures(Stage::Claim, scope, &cancel).unwrap(),
        2
    );

    db.delete_vectors(VECTOR_TARGET.id, &cancel).unwrap();
    let waiting = db
        .list_llm_work(CLAIM_QUERY, &[scope], 100, &cancel)
        .unwrap();
    assert!(waiting.work.is_empty());
    assert_eq!(waiting.waiting_for_vectors, [scope]);
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    assert_eq!(list(&db, CLAIM_QUERY, scope), work);
}

#[test]
fn reopening_lists_judged_sources_after_unjudged_sources_and_preserves_history() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let candidate = plain_claim(&db, scope, "Candidate");
    let judged = plain_claim(&db, scope, "Judged source");
    embed(&db, &[candidate, judged]);
    let work = list(&db, CLAIM_QUERY, scope);
    assert_eq!(work.len(), 1);
    assert_eq!(work[0].target_key, source_key(&db, judged));
    let ready = prepare(&db, &request(CLAIM_QUERY, &work[0]));
    let corrects = response(json!([{"pair":"p1","decision":"corrects"}]));
    let cancel = Cancel::new();
    let generator = crate::GeneratorId::from_bytes([5; 32]);
    assert_eq!(
        db.save_llm_response(&ready.ticket, &corrects, generator, &cancel)
            .unwrap(),
        Published
    );
    assert!(list(&db, CLAIM_QUERY, scope).is_empty());
    let source = claim_row(&db, judged);
    let prompt = crate::llm::prompt::for_stage(Stage::Claim).fingerprint();
    assert_eq!(db.count("llm_origin"), 0);
    assert_eq!(db.count("extraction_origin"), 0);
    let stored_mark = || {
        db.read(&cancel, |reader| {
            Ok(reader.query_row(
                "SELECT judged_mark FROM claim_candidate WHERE source_claim_row_id = ?",
                [source],
                |row| row.get::<_, [u8; 32]>(0),
            )?)
        })
        .unwrap()
    };
    let history = || {
        db.read(&cancel, |reader| {
            let mut statement = reader.prepare(
                "SELECT decision, known_from, known_to FROM claim_judgment
                 WHERE source_claim_row_id = ? ORDER BY row_id",
            )?;
            Ok(statement
                .query_map([source], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .unwrap()
    };
    let original_mark = stored_mark();
    let original_history = history();
    let expected_mark = |round| {
        crate::hash::FieldHasher::new("llm-judgment-mark")
            .bytes(&prompt)
            .int(round)
            .finish()
    };
    assert_eq!(original_mark, expected_mark(0));

    let unjudged = plain_claim(&db, scope, "Unjudged source");
    embed(&db, &[unjudged]);
    let pending = list(&db, CLAIM_QUERY, scope);
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].target_key, source_key(&db, unjudged));

    db.reopen_llm_judgments(Stage::Claim, scope, &cancel)
        .unwrap();
    assert_eq!(
        list(&db, CLAIM_QUERY, scope),
        [pending[0].clone(), work[0].clone()]
    );
    assert_eq!(stored_mark(), original_mark);
    assert_eq!(history(), original_history);

    let ready = prepare(&db, &request(CLAIM_QUERY, &work[0]));
    let outside = response(outside(&input(&db, &ready)));
    assert_eq!(save(&db, &ready.ticket, &outside), Published);
    assert_eq!(list(&db, CLAIM_QUERY, scope), pending);
    assert_eq!(stored_mark(), expected_mark(1));
    let judgments = history();
    let [old, new] = judgments.as_slice() else {
        panic!("expected two judgments, got {judgments:?}");
    };
    assert_eq!(
        old,
        &("corrects".into(), original_history[0].1, Some(new.1))
    );
    assert_eq!((new.0.as_str(), new.2), ("outside", None));

    db.reopen_llm_judgments(Stage::Claim, scope, &cancel)
        .unwrap();
    assert_eq!(
        list(&db, CLAIM_QUERY, scope),
        [pending[0].clone(), work[0].clone()]
    );
    let ready = prepare(&db, &request(CLAIM_QUERY, &work[0]));
    assert_eq!(save(&db, &ready.ticket, &corrects), Published);
    assert_eq!(stored_mark(), expected_mark(2));
}

#[test]
fn reopening_stales_claim_tickets_and_preserves_failure_marks() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let scope = db.scope("project");
    let candidate = plain_claim(&db, scope, "Candidate");
    let source = plain_claim(&db, scope, "Source");
    embed(&db, &[candidate, source]);
    let work = list(&db, CLAIM_QUERY, scope);
    let request = request(CLAIM_QUERY, &work[0]);
    let before = prepare(&db, &request);

    db.reopen_llm_judgments(Stage::Claim, scope, &cancel)
        .unwrap();
    let after = prepare(&db, &request);
    assert_eq!(before.request, after.request);
    let response = response(outside(&input(&db, &after)));
    assert_eq!(save(&db, &before.ticket, &response), Stale);
    assert!(!db.mark_llm_failed(&before.ticket, &cancel).unwrap());
    assert_eq!(list(&db, CLAIM_QUERY, scope), work);

    assert!(db.mark_llm_failed(&after.ticket, &cancel).unwrap());
    assert_eq!(candidate_marks(&db, source), [Some(super::FAILED)]);
    db.reopen_llm_judgments(Stage::Claim, scope, &cancel)
        .unwrap();
    assert!(list(&db, CLAIM_QUERY, scope).is_empty());
    assert!(db.prepare_llm_input(&request, &cancel).unwrap().is_none());
    assert_eq!(candidate_marks(&db, source), [Some(super::FAILED)]);
    assert_eq!(
        db.clear_llm_failures(Stage::Claim, scope, &cancel).unwrap(),
        1
    );
    assert_eq!(list(&db, CLAIM_QUERY, scope), work);
    assert_eq!(candidate_marks(&db, source), [None]);
    assert_eq!(prepare(&db, &request).request, before.request);
}

#[test]
fn clearing_failures_after_a_prompt_change_counts_pairs_and_legacy_rows() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let scope = db.scope("project");
    let first = plain_claim(&db, scope, "Failed candidate");
    let second = plain_claim(&db, scope, "Previously judged candidate");
    let source = plain_claim(&db, scope, "Source");
    embed(&db, &[first, source]);
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    let work = list(&db, CLAIM_QUERY, scope).pop().unwrap();
    let request = request(CLAIM_QUERY, &work);
    let ticket = prepare(&db, &request).ticket;
    assert!(db.mark_llm_failed(&ticket, &cancel).unwrap());

    embed(&db, &[second]);
    db.claim_judgment(source, second, crate::ClaimDecision::Outside);
    let source_row = claim_row(&db, source);
    let second_row = claim_row(&db, second);
    let old_mark = crate::hash::FieldHasher::new("llm-judgment-mark")
        .bytes(&PREVIOUS_PROMPT)
        .int(0)
        .finish();
    // Model a database with one failure and one judgment from before a prompt change.
    db.write(&cancel, |writer| {
        writer.execute(
            "UPDATE claim_candidate SET judged_mark = ?
             WHERE source_claim_row_id = ? AND candidate_claim_row_id = ?",
            params![old_mark, source_row, second_row],
        )?;
        Ok(())
    })
    .unwrap();
    insert_legacy_failure(&db, scope, work.target_key);

    assert!(list(&db, CLAIM_QUERY, scope).contains(&work));
    let pending = input(&db, &prepare(&db, &request));
    assert_eq!(pending.candidates.len(), 1);
    assert_eq!(
        pending.candidates[0].claim.text,
        "Previously judged candidate"
    );
    assert_eq!(
        candidate_marks(&db, source),
        [Some(super::FAILED), Some(old_mark)]
    );
    assert_eq!(
        db.clear_llm_failures(Stage::Claim, scope, &cancel).unwrap(),
        2
    );
    assert_eq!(db.count("llm_failure"), 0);
    assert_eq!(candidate_marks(&db, source), [None, Some(old_mark)]);
    assert_eq!(input(&db, &prepare(&db, &request)).candidates.len(), 2);
    assert_eq!(
        db.clear_llm_failures(Stage::Claim, scope, &cancel).unwrap(),
        0
    );
}

#[test]
fn failure_marks_the_packed_pairs_and_late_vectors_add_pending_pairs() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let scope = db.scope("project");
    let first = plain_claim(&db, scope, "First");
    let second = plain_claim(&db, scope, "Second");
    let third = plain_claim(&db, scope, "Third");
    let late = plain_claim(&db, scope, "Late");
    let source = plain_claim(&db, scope, "Source");
    embed(&db, &[first, second, third, source]);
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    let work = list(&db, CLAIM_QUERY, scope).pop().unwrap();
    assert_eq!(work.target_key, source_key(&db, source));
    let mut request = request(CLAIM_QUERY, &work);
    let mut prefix = input(&db, &prepare(&db, &request));
    assert_eq!(prefix.candidates.len(), 3);
    prefix.candidates.truncate(2);
    request.input_limit_bytes =
        total_limit(Stage::Claim, prefix.markdown().len().try_into().unwrap());
    let ready = prepare(&db, &request);
    assert_eq!(input(&db, &ready), prefix);
    assert!(db.mark_llm_failed(&ready.ticket, &cancel).unwrap());
    assert!(list(&db, CLAIM_QUERY, scope).contains(&work));
    let failed = Some([0xff; 32]);
    assert_eq!(candidate_marks(&db, source), [failed, failed, None]);
    let remaining = input(&db, &prepare(&db, &request));
    assert_eq!(remaining.candidates.len(), 1);
    assert_eq!(remaining.candidates[0].claim.text, "Third");

    // Saving an older Claim's Vector adds a pair whose source is the newer Claim.
    embed(&db, &[late]);
    assert!(list(&db, CLAIM_QUERY, scope).contains(&work));
    assert_eq!(candidate_marks(&db, source), [failed, failed, None, None]);
    let next = prepare(&db, &request);
    let remaining = input(&db, &next);
    assert_eq!(remaining.candidates.len(), 2);
    assert_eq!(remaining.candidates[0].claim.text, "Third");
    assert_eq!(remaining.candidates[1].claim.text, "Late");
    assert!(db.mark_llm_failed(&next.ticket, &cancel).unwrap());
    assert_eq!(candidate_marks(&db, source), [failed; 4]);
    assert_eq!(db.count("llm_failure"), 0);
    assert!(!list(&db, CLAIM_QUERY, scope).contains(&work));
    assert!(db.prepare_llm_input(&request, &cancel).unwrap().is_none());
}

#[test]
fn a_pair_added_after_the_cut_does_not_stale_the_failure_ticket() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let scope = db.scope("project");
    let first = plain_claim(&db, scope, "First");
    let second = plain_claim(&db, scope, "Second");
    let late = plain_claim(&db, scope, "Late");
    let source = plain_claim(&db, scope, "Source");
    embed(&db, &[first, second, source]);
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    let work = list(&db, CLAIM_QUERY, scope).pop().unwrap();
    assert_eq!(work.target_key, source_key(&db, source));
    let full_request = request(CLAIM_QUERY, &work);
    let mut prefix = input(&db, &prepare(&db, &full_request));
    assert_eq!(prefix.candidates.len(), 2);
    prefix.candidates.truncate(1);
    assert_eq!(prefix.candidates[0].claim.text, "First");
    let mut request = full_request.clone();
    request.input_limit_bytes = total_limit(
        Stage::Claim,
        u32::try_from(prefix.markdown().len()).unwrap(),
    );
    let packed = prepare(&db, &request);
    assert_eq!(input(&db, &packed), prefix);
    embed(&db, &[late]);
    assert!(db.mark_llm_failed(&packed.ticket, &cancel).unwrap());
    assert_eq!(
        candidate_marks(&db, source),
        [Some(super::FAILED), None, None]
    );
    assert!(list(&db, CLAIM_QUERY, scope).contains(&work));
    let remaining = input(&db, &prepare(&db, &full_request));
    assert_eq!(
        remaining
            .candidates
            .iter()
            .map(|c| c.claim.text.as_str())
            .collect::<Vec<_>>(),
        ["Second", "Late"]
    );
}

#[test]
fn a_pair_added_before_the_packed_pairs_stales_the_failure_ticket() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let scope = db.scope("project");
    let earlier = plain_claim(&db, scope, "Early");
    let first = plain_claim(&db, scope, "First");
    let second = plain_claim(&db, scope, "Second");
    let source = plain_claim(&db, scope, "Source");
    embed(&db, &[first, second, source]);
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    let work = list(&db, CLAIM_QUERY, scope).pop().unwrap();
    let mut request = request(CLAIM_QUERY, &work);
    let mut prefix = input(&db, &prepare(&db, &request));
    prefix.candidates.truncate(1);
    request.input_limit_bytes =
        total_limit(Stage::Claim, prefix.markdown().len().try_into().unwrap());
    let packed = prepare(&db, &request);
    assert_eq!(input(&db, &packed), prefix);

    embed(&db, &[earlier]);
    assert!(!db.mark_llm_failed(&packed.ticket, &cancel).unwrap());
    assert_eq!(candidate_marks(&db, source), [None; 3]);
    let next = input(&db, &prepare(&db, &request));
    assert_eq!(next.candidates.len(), 1);
    assert_eq!(next.candidates[0].claim.text, "Early");
}

#[test]
fn a_legacy_claim_source_failure_is_ignored_until_save_removes_it() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let scope = db.scope("project");
    let first = plain_claim(&db, scope, "First candidate");
    let second = plain_claim(&db, scope, "Second candidate");
    let source = plain_claim(&db, scope, "Source");
    embed(&db, &[first, source]);
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    let work = list(&db, CLAIM_QUERY, scope);
    let request = request(CLAIM_QUERY, &work[0]);
    let before = prepare(&db, &request);
    insert_legacy_failure(&db, scope, request.target_key);

    assert_eq!(list(&db, CLAIM_QUERY, scope), work);
    assert_eq!(prepare(&db, &request), before);
    embed(&db, &[second]);
    assert_eq!(db.count("llm_failure"), 1);
    let next = prepare(&db, &request);
    let pending = input(&db, &next);
    assert_eq!(pending.candidates.len(), 2);
    assert_eq!(
        save(&db, &next.ticket, &response(outside(&pending))),
        Published
    );
    assert_eq!(db.count("llm_failure"), 0);
    assert!(db.prepare_llm_input(&request, &cancel).unwrap().is_none());
}

#[test]
fn clearing_a_scope_moves_its_candidate_pairs_with_the_claims() {
    let mut db = TestDb::new();
    db.stop_scope_sweeper();
    let scope = db.scope("project");
    let candidate = plain_claim(&db, scope, "Candidate");
    let source = plain_claim(&db, scope, "Source");
    embed(&db, &[candidate, source]);
    let cancel = Cancel::new();
    let work = list(&db, CLAIM_QUERY, scope);
    assert_eq!(work.len(), 1);
    let ready = prepare(&db, &request(CLAIM_QUERY, &work[0]));
    assert!(db.mark_llm_failed(&ready.ticket, &cancel).unwrap());
    db.clear_scope(scope, &cancel).unwrap();
    assert!(list(&db, CLAIM_QUERY, scope).is_empty());
    assert_eq!(candidate_marks(&db, source), [Some(super::FAILED)]);
    assert_eq!(
        db.query_i64(
            "SELECT count(*) FROM claim_candidate AS c
             JOIN scope AS s ON s.scope_id = c.scope_id
             JOIN claim AS source ON source.row_id = c.source_claim_row_id
             JOIN claim AS candidate ON candidate.row_id = c.candidate_claim_row_id
             WHERE s.name IS NULL AND c.scope_id = source.scope_id AND c.scope_id = candidate.scope_id",
        ),
        1
    );
    db.sweep_hidden_scopes(&cancel).unwrap();
    assert_eq!(db.count("claim_candidate"), 0);
}

#[test]
fn forgetting_a_claim_removes_its_failed_pairs() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let scope = db.scope("project");
    let evidence = db.memory(scope, "forget this");
    let candidate = db.claim(scope, "Candidate", &[evidence]);
    let source = plain_claim(&db, scope, "Source");
    embed(&db, &[candidate, source]);
    let work = list(&db, CLAIM_QUERY, scope);
    let ready = prepare(&db, &request(CLAIM_QUERY, &work[0]));
    assert!(db.mark_llm_failed(&ready.ticket, &cancel).unwrap());
    assert_eq!(candidate_marks(&db, source), [Some(super::FAILED)]);

    assert_eq!(db.forget(scope, &[evidence], &cancel).unwrap(), [evidence]);
    assert_eq!(db.count("claim"), 1);
    assert!(candidate_marks(&db, source).is_empty());
    assert_eq!(
        db.clear_llm_failures(Stage::Claim, scope, &cancel).unwrap(),
        0
    );
}

#[test]
fn claim_preparation_searches_only_the_selected_source() {
    let db = TestDb::new();
    let scope = db.scope("project");
    db.read(&Cancel::new(), |reader| {
        let sql = format!("EXPLAIN QUERY PLAN {}", super::PENDING_CANDIDATES);
        let plan = reader
            .prepare(&sql)?
            .query_map(
                named_params! {
                    ":scope": scope, ":mark": [0x80u8; 32], ":failed": super::FAILED, ":source": 1,
                },
                |row| row.get::<_, String>(3),
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert!(
            plan.iter()
                .any(|line| line.contains("SEARCH c USING PRIMARY KEY (source_claim_row_id=?)")),
            "{plan:?}"
        );
        Ok(())
    })
    .unwrap();
}

#[test]
fn claim_listing_streams_sources_by_mark_index() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let plan = db
        .read(&Cancel::new(), |reader| {
            let mut select = reader.prepare(&format!(
                "EXPLAIN QUERY PLAN {}",
                super::pending_claims_sql()
            ))?;
            let mark = [0x80u8; 32];
            Ok(select
                .query_map(
                    named_params! { ":scope": scope, ":mark": mark, ":failed": super::FAILED },
                    |row| row.get::<_, String>(3),
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .unwrap();
    assert_eq!(
        plan,
        [
            "COMPOUND QUERY",
            "LEFT-MOST SUBQUERY",
            "SEARCH claim_candidate USING COVERING INDEX claim_candidate_by_mark (scope_id=? AND judged_mark=?)",
            "UNION ALL",
            "SEARCH claim_candidate USING COVERING INDEX claim_candidate_by_mark (scope_id=? AND judged_mark<?)",
            "UNION ALL",
            "SEARCH claim_candidate USING COVERING INDEX claim_candidate_by_mark (scope_id=? AND judged_mark>? AND judged_mark<?)",
        ]
    );
}

#[test]
fn preparation_and_listing_only_use_pairs_of_published_claims() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let candidate = plain_claim(&db, scope, "Candidate");
    let evidence = db.memory(scope, "draft evidence");
    let draft = db.claim_with(&TestClaim {
        published: false,
        ..TestClaim::new(scope, "Draft", &[evidence])
    });
    let source = plain_claim(&db, scope, "Source");
    let cancel = Cancel::new();
    embed(&db, &[candidate]);
    let draft_vector = SubjectVectors {
        subject: VectorSubjectId::Claim(draft),
        vectors: vec![ChunkVector {
            index: 0,
            vector: vec![1.0, 0.0],
        }],
    };
    assert_eq!(
        db.save_vectors(&VECTOR_TARGET, &[draft_vector], &cancel)
            .unwrap(),
        [SaveVectorsOutcome::Rejected(
            VectorRejection::SubjectMissing
        )]
    );
    db.mark_judgment_vectors_failed(&VECTOR_TARGET, scope);
    assert!(list(&db, CLAIM_QUERY, scope).is_empty());

    embed(&db, &[source]);
    let work = list(&db, CLAIM_QUERY, scope);
    assert_eq!(work.len(), 1);
    assert_eq!(work[0].target_key, source_key(&db, source));
    let ready = prepare(&db, &request(CLAIM_QUERY, &work[0]));
    let input = input(&db, &ready);
    assert_eq!(input.candidates.len(), 1);
    assert_eq!(input.candidates[0].claim.text, "Candidate");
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
    let work = list(&db, CLAIM_QUERY, scope);
    let mut request = request(CLAIM_QUERY, work.last().unwrap());
    let all = prepare(&db, &request);
    let all_input = input(&db, &all);
    assert_eq!(all_input.source.text, "Source");
    assert_eq!(
        all_input
            .candidates
            .iter()
            .map(|c| (c.pair.as_str(), c.claim.text.as_str()))
            .collect::<Vec<_>>(),
        [("p1", "First"), ("p2", "Second"), ("p3", "Third")]
    );
    let mut prefix = all_input.clone();
    prefix.candidates.truncate(1);
    let markdown = prefix.markdown();
    request.input_limit_bytes = total_limit(Stage::Claim, u32::try_from(markdown.len()).unwrap());
    let first = prepare(&db, &request);
    assert_eq!(input(&db, &first), prefix);
    assert_eq!(first.request.as_ref().unwrap().input, markdown);
    request.input_limit_bytes -= 1;
    let oversized = prepare(&db, &request);
    assert!(oversized.request.is_none());
    assert_eq!(oversized, prepare(&db, &request));
    let cancel = Cancel::new();
    let first_response = response(outside(&prefix));
    assert_eq!(save(&db, &oversized.ticket, &first_response), Invalid);
    assert_eq!(save(&db, &first.ticket, &first_response), Published);
    assert_eq!(db.count("llm_failure"), 0);
    assert_eq!(db.count("claim_judgment"), 1);
    assert_eq!(
        save(&db, &all.ticket, &response(outside(&all_input))),
        Stale
    );
    assert!(!db.mark_llm_failed(&oversized.ticket, &cancel).unwrap());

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
    assert_eq!(list(&db, CLAIM_QUERY, scope), work[..work.len() - 1]);
    assert!(db.prepare_llm_input(&request, &cancel).unwrap().is_none());
}

#[test]
fn an_oversized_first_candidate_returns_only_a_ticket_even_if_the_next_fits() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let scope = db.scope("scope");
    let long = "Long candidate. ".repeat(256);
    let first = plain_claim(&db, scope, &long);
    let second = plain_claim(&db, scope, "Short candidate");
    let source = plain_claim(&db, scope, "Source");
    embed(&db, &[first, second, source]);
    let work = list(&db, CLAIM_QUERY, scope);
    let mut request = request(CLAIM_QUERY, work.last().unwrap());
    assert_eq!(request.target_key, source_key(&db, source));

    let mut long_only = input(&db, &prepare(&db, &request));
    assert_eq!(long_only.candidates.len(), 2);
    assert_eq!(long_only.candidates[0].claim.text, long);
    assert_eq!(long_only.candidates[1].claim.text, "Short candidate");
    let mut short_only = long_only.clone();
    short_only.candidates.remove(0);
    short_only.candidates[0].pair = "p1".into();
    let limit = short_only.markdown().len();
    long_only.candidates.truncate(1);
    assert!(long_only.markdown().len() > limit);

    request.input_limit_bytes = total_limit(Stage::Claim, limit.try_into().unwrap());
    let ready = prepare(&db, &request);
    assert!(ready.request.is_none());
    assert!(db.mark_llm_failed(&ready.ticket, &cancel).unwrap());
    assert_eq!(candidate_marks(&db, source), [Some(super::FAILED), None]);
    assert!(list(&db, CLAIM_QUERY, scope).contains(work.last().unwrap()));
    assert_eq!(input(&db, &prepare(&db, &request)), short_only);
    assert!(!db.mark_llm_failed(&ready.ticket, &cancel).unwrap());
}

#[test]
fn the_first_of_saving_or_marking_the_same_pairs_wins() {
    let cancel = Cancel::new();
    for pairs in [1, 2] {
        for mark_first in [false, true] {
            let db = TestDb::new();
            let scope = db.scope("project");
            let mut claims = (0..pairs)
                .map(|index| plain_claim(&db, scope, &format!("Candidate {index}")))
                .collect::<Vec<_>>();
            let source = plain_claim(&db, scope, "Source");
            claims.push(source);
            embed(&db, &claims);
            let work = list(&db, CLAIM_QUERY, scope).pop().unwrap();
            let request = request(CLAIM_QUERY, &work);
            let to_save = prepare(&db, &request);
            let to_mark = prepare(&db, &request);
            assert_eq!(to_save, to_mark);
            let input = input(&db, &to_save);
            assert_eq!(input.candidates.len(), pairs);
            let response = response(outside(&input));

            if mark_first {
                assert!(db.mark_llm_failed(&to_mark.ticket, &cancel).unwrap());
                assert_eq!(save(&db, &to_save.ticket, &response), Stale);
                assert_eq!(
                    candidate_marks(&db, source),
                    vec![Some(super::FAILED); pairs]
                );
                assert_eq!(db.count("claim_judgment"), 0);
            } else {
                assert_eq!(save(&db, &to_save.ticket, &response), Published);
                let saved = candidate_marks(&db, source);
                assert!(!db.mark_llm_failed(&to_mark.ticket, &cancel).unwrap());
                assert_eq!(candidate_marks(&db, source), saved);
                assert_eq!(db.count("claim_judgment"), i64::try_from(pairs).unwrap());
            }
            assert!(!list(&db, CLAIM_QUERY, scope).contains(&work));
            assert!(db.prepare_llm_input(&request, &cancel).unwrap().is_none());
        }
    }
}

#[test]
fn an_indeterminate_claim_judgment_is_published_and_stored() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let candidate = plain_claim(&db, scope, "Candidate");
    let source = plain_claim(&db, scope, "Source");
    embed(&db, &[candidate, source]);
    let work = list(&db, CLAIM_QUERY, scope);
    assert_eq!(work.len(), 1);
    assert_eq!(work[0].target_key, source_key(&db, source));
    let ready = prepare(&db, &request(CLAIM_QUERY, &work[0]));
    let response = response(json!([{"pair":"p1","decision":"indeterminate"}]));
    assert_eq!(save(&db, &ready.ticket, &response), Published);

    let candidate = claim_row(&db, candidate);
    let source = claim_row(&db, source);
    let decision: String = db
        .read(&Cancel::new(), |reader| {
            Ok(reader.query_row(
                "SELECT decision FROM claim_judgment
                 WHERE source_claim_row_id = ? AND candidate_claim_row_id = ?",
                params![source, candidate],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(decision, crate::ClaimDecision::Indeterminate.as_str());
}

#[test]
fn full_claims_keep_their_text_position_and_validity_boundaries() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let memory = db.memory_with(&TestMemory {
        occurred_at: Some(timestamp("2026-11-22T01:00:00Z").unwrap()),
        saved_time_zone: "Asia/Tokyo",
        ..TestMemory::new(scope, "evidence")
    });
    let undated = db.memory(scope, "undated evidence");
    let text = "界".repeat(5_461) + "!";
    assert_eq!(text.len(), 16 * 1024);
    let candidate = db.claim(scope, &text, &[memory, undated]);
    // Shared evidence keeps the utterance times equal even when saved_at is used.
    let source = db.claim_with(&TestClaim {
        position: Some(Position::Withdrawn),
        ..TestClaim::new(scope, &text, &[memory, undated])
    });
    db.claim_time(
        source,
        TimeAxis::ValidFrom,
        &TimeBound::Absolute {
            value: "2026-11-22".into(),
            basis: 0,
            resolved_at: Some(timestamp("2026-11-21T15:00:00Z").unwrap()),
        },
    );
    db.claim_time(source, TimeAxis::ValidTo, &TimeBound::Unbounded);
    db.claim_time(
        candidate,
        TimeAxis::ValidFrom,
        &TimeBound::Relative {
            basis: 0,
            offset_days: 1,
            resolved_at: Some(timestamp("2026-11-22T15:00:00Z").unwrap()),
        },
    );
    db.claim_time(
        candidate,
        TimeAxis::ValidTo,
        &TimeBound::Relative {
            basis: 1,
            offset_days: 2,
            resolved_at: None,
        },
    );
    embed(&db, &[candidate, source]);
    let work = list(&db, CLAIM_QUERY, scope);
    let request = request(CLAIM_QUERY, &work[0]);
    let ready = prepare(&db, &request);
    assert_eq!(prepare(&db, &request), ready);
    assert_eq!(db.count("claim_judgment"), 0);
    assert_eq!(
        serde_json::to_value(input(&db, &ready)).unwrap(),
        json!({
            "source":{"text":text,"position":"withdrawn",
                "validFrom":"2026-11-22","validTo":"unbounded"},
            "candidates":[{"pair":"p1","claim":{"text":text,"position":null,
                "validFrom":"2026-11-23","validTo":null}}]
        })
    );
    assert_eq!(
        ready.request.as_ref().unwrap().input.matches(&text).count(),
        2
    );

    db.claim_time(
        candidate,
        TimeAxis::ValidTo,
        &TimeBound::Relative {
            basis: 1,
            offset_days: 3,
            resolved_at: None,
        },
    );
    let changed = prepare(&db, &request);
    assert_eq!(changed.request, ready.request);
    assert_ne!(changed.ticket, ready.ticket);
    assert_eq!(
        save(
            &db,
            &ready.ticket,
            &response(outside(&input(&db, &changed)))
        ),
        Stale
    );
}

#[test]
fn all_judgments_are_validated_before_saving_and_rejudgment_closes_history() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let a = plain_claim(&db, scope, "A");
    let b = plain_claim(&db, scope, "B");
    let source = plain_claim(&db, scope, "Source");
    embed(&db, &[a, b, source]);
    let work = list(&db, CLAIM_QUERY, scope);
    let first = prepare(&db, &request(CLAIM_QUERY, &work[1]));
    let competing = prepare(&db, &request(CLAIM_QUERY, &work[1]));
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
        response(json!([one, ["p2", "outside"]])),
    ] {
        assert_eq!(save(&db, &first.ticket, &invalid), Invalid);
    }
    for (field, invalid) in [
        ("pair", json!("p3")),
        ("decision", Value::Null),
        ("decision", json!("wrong")),
        ("extra", json!(0)),
        ("notes", json!("old field")),
        ("supportClaims", json!(["c1", "c3"])),
    ] {
        let mut wrong = two.clone();
        wrong[field] = invalid;
        assert_eq!(
            save(&db, &first.ticket, &response([one, &wrong])),
            Invalid,
            "{field}"
        );
    }
    let mut missing_decision = two.clone();
    missing_decision.as_object_mut().unwrap().remove("decision");
    assert_eq!(
        save(&db, &first.ticket, &response([one, &missing_decision])),
        Invalid
    );
    assert_eq!(db.count("claim_judgment"), 0);

    assert_eq!(save(&db, &first.ticket, &response([two, one])), Published);
    assert_eq!(db.count("claim_judgment"), 2);
    assert_eq!(save(&db, &competing.ticket, &response(valid)), Stale);
    assert_eq!(list(&db, CLAIM_QUERY, scope), work[..1]);
    age_judgments(&db);
    assert_eq!(list(&db, CLAIM_QUERY, scope), work);
    let next = prepare(&db, &request(CLAIM_QUERY, &work[1]));
    let mut replacements = outside(&input(&db, &next));
    replacements[0]["decision"] = json!("corrects");
    replacements[1]["decision"] = json!("withdraws");
    assert_eq!(save(&db, &next.ticket, &response(replacements)), Published);
    assert_eq!(db.count("claim_judgment"), 4);

    let source = claim_row(&db, source);
    for (candidate, expected) in [(a, "corrects"), (b, "withdraws")] {
        let candidate = claim_row(&db, candidate);
        let history = db
            .read(&Cancel::new(), |reader| {
                let mut statement = reader.prepare(
                    "SELECT decision, known_from, known_to FROM claim_judgment
                     WHERE source_claim_row_id = ? AND candidate_claim_row_id = ? ORDER BY row_id",
                )?;
                Ok(statement
                    .query_map(params![source, candidate], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, Option<i64>>(2)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .unwrap();
        let [old, new] = history.as_slice() else {
            panic!("unexpected history: {history:?}")
        };
        assert_eq!((old.0.as_str(), old.2), ("outside", Some(new.1)));
        assert_eq!((new.0.as_str(), new.2), (expected, None));
    }
    assert_eq!(list(&db, CLAIM_QUERY, scope), work[..1]);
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
    let work = list(&db, CLAIM_QUERY, scope);
    let request = request(CLAIM_QUERY, &work[1]);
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
    let work = list(&db, CLAIM_QUERY, scope);
    let mut request = request(CLAIM_QUERY, &work[0]);
    let oversized = prepare(&db, &request);
    assert!(oversized.request.is_none());

    request.input_limit_bytes = total_limit(Stage::Claim, 100_000);
    let full = prepare(&db, &request);
    assert_eq!(input(&db, &full).candidates[0].claim.text, text);
    assert!(full.request.as_ref().unwrap().input.len() > LIMIT as usize);
}

#[test]
fn scope_id_order_and_limit_apply_across_the_selected_scopes() {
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
        db.list_llm_work(CLAIM_QUERY, &[scopes[1], scopes[0]], limit, &Cancel::new())
            .unwrap()
            .work
            .into_iter()
            .map(|item| item.target_key)
            .collect::<Vec<_>>()
    };
    assert_eq!(list(2), [sources[1], sources[0]]);
    assert_eq!(list(1), [sources[1]]);
}
