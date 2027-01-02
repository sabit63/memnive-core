mod entity_evidence;
mod extraction;

use super::{claim, extracted, memory, set_saved_times};
use crate::testing::TestDb;
use crate::*;

const GENERATOR: GeneratorId = GeneratorId::from_bytes([9; 32]);
fn spec(scopes: &[ScopeId], query: LlmWorkQuery, markdown: u32) -> LeaseLlmRequests<'_> {
    LeaseLlmRequests {
        query,
        scope_ids: scopes,
        batch: true,
        input_limit_bytes: markdown
            + super::super::prompt::for_stage(query.stage()).byte_len() as u32,
        generator_id: GENERATOR,
        limit: 100,
        ttl_ms: 96 * 3600 * 1000,
        plan_ready_before: None,
        contents_kind: ContentsWorkKind::DraftOnly,
    }
}
fn attach(db: &TestDb, ids: &[RequestId]) -> SubmissionId {
    let id = SubmissionId::random();
    let attached = db
        .begin_llm_batch(
            &BeginLlmBatch {
                submission_id: id,
                provider_id: "local",
                model_id: "test",
                request_ids: ids,
                started_at: 1,
                expires_at: 100,
            },
            &Cancel::new(),
        )
        .unwrap();
    assert_eq!(attached, ids);
    id
}

#[test]
fn llm_failure_summary_survives_reopen_and_retry_clears_only_its_scope_and_stage() {
    let mut db = TestDb::new();
    let scope = db.scope("project");
    let other = db.scope("other");
    let cancel = Cancel::new();
    let lease = |db: &TestDb, scope, markdown| {
        let _ = db.memory(scope, "Remember this");
        let scopes = [scope];
        let plan = spec(&scopes, LlmWorkQuery::Plan, markdown);
        let mut requests = db.lease_llm_requests(&plan, &cancel).unwrap().requests;
        assert_eq!(requests.len(), 1);
        requests.pop().unwrap()
    };
    let summary =
        |db: &TestDb, scope, stage| db.llm_failure_summary(stage, scope, &cancel).unwrap();

    let oversized = lease(&db, scope, 0);
    assert!(oversized.request.is_none());
    assert_eq!(
        db.fail_llm_request(oversized.request_id, Some(1), &cancel)
            .unwrap(),
        FailLlmOutcome::MarkedFailed
    );
    for s in [scope, other] {
        let item = lease(&db, s, 1000);
        assert_eq!(
            db.complete_llm_request(item.request_id, "invalid", Some(1), &cancel)
                .unwrap(),
            CompleteLlmOutcome::MarkedFailed(LlmRejection::JsonInvalid)
        );
    }
    assert_eq!(
        summary(&db, scope, Stage::Plan),
        WorkFailureSummary {
            count: 2,
            reason: Some("INPUT_TOO_LARGE".into())
        }
    );
    let item = lease(&db, scope, 1000);
    assert_eq!(
        db.fail_llm_request(item.request_id, Some(1), &cancel)
            .unwrap(),
        FailLlmOutcome::MarkedFailed
    );
    db.reopen();
    let invalid = |count| WorkFailureSummary {
        count,
        reason: Some("INVALID_RESPONSE".into()),
    };
    assert_eq!(summary(&db, scope, Stage::Plan), invalid(3));
    assert_eq!(
        summary(&db, scope, Stage::Contents),
        WorkFailureSummary::default()
    );
    assert_eq!(summary(&db, other, Stage::Plan), invalid(1));
    assert_eq!(
        db.clear_llm_failures(Stage::Plan, scope, &cancel).unwrap(),
        3
    );
    assert_eq!(
        summary(&db, scope, Stage::Plan),
        WorkFailureSummary::default()
    );
    assert_eq!(summary(&db, other, Stage::Plan), invalid(1));
}

#[test]
fn same_name_entity_pairs_follow_contents_order_when_batch_replies_arrive_out_of_order() {
    for order in [
        [0, 1, 2, 3, 4, 5, 6],
        [1, 0, 2, 3, 4, 5, 6],
        [6, 5, 4, 3, 2, 1, 0],
    ] {
        let db = TestDb::new();
        let scopes = [db.scope("scope")];
        let cancel = Cancel::new();
        let _ = db.memory(scopes[0], "Example project");
        let plan = spec(&scopes, LlmWorkQuery::Plan, 1000);
        let plan = db.lease_llm_requests(&plan, &cancel).unwrap().requests;
        let claims: Vec<_> = (1..=7)
            .map(|i| {
                claim(
                    &format!("c{i}"),
                    &format!("Example alias{i} ").repeat(9),
                    &["m1"],
                )
            })
            .collect();
        assert_eq!(
            db.complete_llm_request(plan[0].request_id, &extracted(&claims), None, &cancel)
                .unwrap(),
            CompleteLlmOutcome::Saved
        );
        let contents = spec(&scopes, LlmWorkQuery::Contents, 270);
        let requests = db.lease_llm_requests(&contents, &cancel).unwrap().requests;
        assert_eq!(requests.len(), 7);
        attach(
            &db,
            &requests.iter().map(|r| r.request_id).collect::<Vec<_>>(),
        );
        for (step, index) in order.into_iter().enumerate() {
            let mut reply: serde_json::Value = serde_json::from_str(&super::organized(
                &format!("c{}", index + 1),
                &index.to_string(),
            ))
            .unwrap();
            reply["entities"][0]["aliases"] = serde_json::json!([format!("alias{}", index + 1)]);
            let response = reply.to_string();
            assert_eq!(
                db.complete_llm_request(requests[index].request_id, &response, None, &cancel)
                    .unwrap(),
                if step == 6 {
                    CompleteLlmOutcome::Published
                } else {
                    CompleteLlmOutcome::Saved
                }
            );
            if step == 0 {
                assert_eq!(db.count("entity_alias"), 1);
                assert_eq!(
                    db.query_i64("SELECT count(*) FROM knowledge_text WHERE kind='entity_alias'"),
                    0
                );
                assert_eq!(
                    db.count_missing_vectors(
                        &super::target(1),
                        VectorSubject::EntityAlias,
                        &scopes,
                        10,
                        &cancel
                    )
                    .unwrap(),
                    0
                );
                let query = SearchInput {
                    scope_ids: scopes.to_vec(),
                    query: format!("alias{}", index + 1),
                    scope: SearchScope {
                        kinds: vec![RecordKind::Entity],
                        ..Default::default()
                    },
                    ..Default::default()
                };
                assert!(db.search(&query, None, &cancel).unwrap().hits.is_empty());
            }
        }
        assert_eq!(
            db.count_missing_vectors(
                &super::target(1),
                VectorSubject::EntityAlias,
                &scopes,
                10,
                &cancel
            )
            .unwrap(),
            7
        );
        assert_eq!(
            db.query_i64(
                "SELECT count(*) FROM entity_alias a JOIN entity_claim ec USING (entity_row_id)
             JOIN claim c ON c.row_id = ec.claim_row_id
             JOIN knowledge_text k ON k.kind = 'entity_alias' AND k.record_row_id = a.row_id
             JOIN knowledge_fts f ON f.rowid = k.row_id
             WHERE instr(c.text, a.name) > 0 AND instr(f.terms, a.name) > 0"
            ),
            7
        );
        assert_eq!(
            db.query_i64(
                "SELECT count(*) FROM entity_claim ec
                 JOIN entity e ON e.row_id = ec.entity_row_id
                 JOIN claim c ON c.row_id = ec.claim_row_id
                 WHERE ec.is_target AND e.section_row_id = c.section_row_id"
            ),
            7,
            "each Entity must still point to its own target Claim"
        );
        let pairs = db
            .read(&cancel, |r| {
                let mut q = r.prepare(
                    "SELECT lt.title, rt.title FROM entity_candidate p
                 JOIN entity l ON l.row_id = p.left_entity_row_id
                 JOIN topic lt ON lt.section_row_id = l.section_row_id
                 JOIN entity r ON r.row_id = p.right_entity_row_id
                 JOIN topic rt ON rt.section_row_id = r.section_row_id
                 ORDER BY rt.title, lt.title",
                )?;
                let rows = q.query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .unwrap();
        let expected = (1usize..7)
            .flat_map(|i| (i.saturating_sub(5)..i).map(move |j| (j.to_string(), i.to_string())))
            .collect::<Vec<_>>();
        assert_eq!(pairs, expected, "contents completion order {order:?}");
    }
}

#[test]
fn parallel_chunks_publish_together_in_conversation_order_after_a_partial_failure() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let scopes = [scope];
    let cancel = Cancel::new();
    let group = ConversationId::random();
    for (i, text) in ["first", "second", "third"].iter().enumerate() {
        memory(&db, scope, group, &text.repeat(40), Some(i as i64));
    }
    let plan = spec(&scopes, LlmWorkQuery::Plan, 400);
    let work = db.lease_llm_requests(&plan, &cancel).unwrap().requests;
    assert_eq!(
        work.iter()
            .map(|r| (r.chunk_index, r.chunk_count))
            .collect::<Vec<_>>(),
        [(0, 3), (1, 3), (2, 3)]
    );
    assert_eq!(
        db.llm_work_status(plan.query, &scopes, 100, &cancel)
            .unwrap()
            .pending_unleased,
        0
    );
    assert!(
        db.lease_llm_requests(&plan, &cancel)
            .unwrap()
            .requests
            .is_empty()
    );
    let ids = work.iter().map(|r| r.request_id).collect::<Vec<_>>();
    let batch = attach(&db, &ids);
    assert!(
        db.record_llm_batch_unknown_ended(batch, 42, &cancel)
            .unwrap()
    );
    assert!(
        db.record_llm_batch_submitted(batch, b"receipt", &cancel)
            .unwrap()
    );
    assert_eq!(
        db.fail_llm_request(ids[1], Some(1), &cancel).unwrap(),
        FailLlmOutcome::MarkedFailed
    );
    let complete = |id, text: &str| {
        db.complete_llm_request(
            id,
            &extracted(&[claim("c1", text, &["m1"])]),
            Some(1),
            &cancel,
        )
        .unwrap()
    };
    assert_eq!(
        complete(ids[2], &"third ".repeat(20)),
        CompleteLlmOutcome::Saved
    );
    assert_eq!(
        complete(ids[0], &"first ".repeat(20)),
        CompleteLlmOutcome::Saved
    );
    assert_eq!(
        complete(ids[2], "duplicate"),
        CompleteLlmOutcome::AlreadyProcessed
    );
    assert_eq!(db.count("llm_failure"), 1);
    assert!(
        db.lease_llm_requests(&plan, &cancel)
            .unwrap()
            .requests
            .is_empty()
    );
    assert_eq!(
        db.clear_llm_failures(Stage::Plan, scope, &cancel).unwrap(),
        1
    );
    let retry = db.lease_llm_requests(&plan, &cancel).unwrap().requests;
    assert_eq!(retry.len(), 1);
    assert_eq!(retry[0].chunk_index, 1);
    assert_eq!(
        complete(retry[0].request_id, &"second ".repeat(20)),
        CompleteLlmOutcome::Saved
    );
    assert_eq!(db.count("llm_retry_count"), 0);
    assert!(db.mark_llm_batch_deleting(batch, &cancel).unwrap());
    assert!(db.finish_llm_batch(batch, &cancel).unwrap());
    let contents = spec(&scopes, LlmWorkQuery::Contents, 270);
    let work = db.lease_llm_requests(&contents, &cancel).unwrap().requests;
    assert_eq!(work.len(), 3);
    for (index, word) in ["first", "second", "third"].iter().enumerate() {
        let input = &work[index].request.as_ref().unwrap().input;
        assert!(
            input.contains(word) && input.contains(&format!("### c{}", index + 1)),
            "{input}"
        );
    }
    for (n, r) in work.iter().rev().enumerate() {
        assert_eq!(
            db.complete_llm_request(
                r.request_id,
                r#"{"topics":[],"entities":[]}"#,
                Some(1),
                &cancel
            )
            .unwrap(),
            if n == 2 {
                CompleteLlmOutcome::Published
            } else {
                CompleteLlmOutcome::Saved
            }
        );
        assert_eq!(
            db.query_i64("SELECT count(*) FROM claim WHERE known_from IS NOT NULL"),
            if n == 2 { 3 } else { 0 }
        );
    }
    assert_eq!(db.count("extraction_draft"), 0);
    assert_eq!(db.count("extraction_chunk_memory"), 0);
}

#[test]
fn leases_survive_reopen_and_forgetting_only_abandons_affected_items() {
    let mut db = TestDb::new();
    let scope = db.scope("scope");
    let scopes = [scope];
    let cancel = Cancel::new();
    let forgotten = db.memory(scope, "forget");
    let _ = db.memory(scope, "keep");
    let p = spec(&scopes, LlmWorkQuery::Plan, 1000);
    let work = db.lease_llm_requests(&p, &cancel).unwrap().requests;
    let batch = attach(&db, &[work[0].request_id, work[1].request_id]);
    db.close();
    db.reopen();
    assert_eq!(db.list_llm_batches(&cancel).unwrap()[0].ended_at, None);
    assert!(
        db.record_llm_batch_unknown_ended(batch, 42, &cancel)
            .unwrap()
    );
    db.close();
    db.reopen();
    assert!(
        !db.record_llm_batch_unknown_ended(batch, 99, &cancel)
            .unwrap()
    );
    assert_eq!(db.list_llm_batches(&cancel).unwrap()[0].ended_at, Some(42));
    assert_eq!(db.release_unbatched_llm_requests(&cancel).unwrap(), 0);
    db.forget(scope, &[forgotten], &cancel).unwrap();
    let forgotten = work
        .iter()
        .find(|r| r.request.as_ref().unwrap().input.contains("forget"))
        .unwrap();
    let batch_view = db.list_llm_batches(&cancel).unwrap().pop().unwrap();
    assert_eq!(batch_view.state, LlmBatchState::Unknown);
    assert_eq!(
        batch_view
            .items
            .iter()
            .find(|i| i.request_id == forgotten.request_id)
            .unwrap()
            .status,
        LlmRequestStatus::Abandoned
    );
    assert_eq!(
        db.complete_llm_request(forgotten.request_id, "{}", Some(1), &cancel)
            .unwrap(),
        CompleteLlmOutcome::Stale
    );
    assert_eq!(
        db.list_active_llm_requests(&scopes, &cancel).unwrap().len(),
        1
    );
    assert!(db.mark_llm_batch_cancel_requested(batch, &cancel).unwrap());
    assert!(!db.mark_llm_batch_cancel_requested(batch, &cancel).unwrap());
    assert_eq!(
        db.list_active_llm_requests(&scopes, &cancel).unwrap().len(),
        0
    );
    let next = db.lease_llm_requests(&p, &cancel).unwrap().requests;
    assert_eq!(next.len(), 1);
    assert_ne!(
        next[0].request_id,
        batch_view
            .items
            .iter()
            .find(|i| i.status == LlmRequestStatus::Active)
            .unwrap()
            .request_id
    );
    assert_eq!(db.release_unbatched_llm_requests(&cancel).unwrap(), 1);
    db.finish_llm_batch(batch, &cancel).unwrap();
    assert!(db.list_llm_batches(&cancel).unwrap().is_empty());
}

#[test]
fn a_longer_prompt_resplits_a_stored_round_only_after_release() {
    let db = TestDb::new();
    let scopes = [db.global_scope()];
    let cancel = Cancel::new();
    let _ = db.memory(scopes[0], &"word ".repeat(100));
    let lease =
        |spec: &LeaseLlmRequests<'_>| db.lease_llm_requests(spec, &cancel).unwrap().requests;
    let current = spec(&scopes, LlmWorkQuery::Plan, 250);
    let first = lease(&spec(&scopes, LlmWorkQuery::Plan, 1200))
        .pop()
        .unwrap();
    assert_eq!(first.chunk_count, 1);
    // A legacy draft recorded only the total limit, before the prompt grew.
    db.write(&cancel, |w| {
        w.execute(
            "UPDATE extraction_draft SET input_limit_bytes=?",
            [current.input_limit_bytes],
        )?;
        Ok(())
    })
    .unwrap();
    assert!(lease(&current).is_empty());
    assert!(db.cancel_llm_request(first.request_id, &cancel).unwrap());
    let chunks = lease(&current);
    assert_eq!(
        db.query_i64("SELECT input_limit_bytes FROM extraction_draft"),
        250
    );
    assert!(chunks.len() > 1);
    for chunk in chunks {
        assert!(chunk.request.unwrap().input.len() <= 250);
    }
}

#[test]
fn fitting_legacy_chunks_survive_a_smaller_markdown_budget() {
    let db = TestDb::new();
    let scopes = [db.global_scope()];
    let cancel = Cancel::new();
    let group = ConversationId::random();
    for word in ["first", "second"] {
        memory(&db, scopes[0], group, &word.repeat(40), None);
    }
    let mut plan = spec(&scopes, LlmWorkQuery::Plan, 400);
    let work = db.lease_llm_requests(&plan, &cancel).unwrap().requests;
    assert_eq!(work.len(), 2);
    let reply = extracted(&[claim("c1", "kept", &["m1"])]);
    assert_eq!(
        db.complete_llm_request(work[0].request_id, &reply, None, &cancel)
            .unwrap(),
        CompleteLlmOutcome::Saved
    );
    assert!(db.cancel_llm_request(work[1].request_id, &cancel).unwrap());
    let pending = db.query_i64("SELECT chunk_row_id FROM extraction_chunk WHERE status='pending'");
    db.write(&cancel, |w| {
        w.execute(
            "UPDATE extraction_draft SET input_limit_bytes=?",
            [plan.input_limit_bytes],
        )?;
        Ok(())
    })
    .unwrap();
    for _ in 0..2 {
        plan.input_limit_bytes -= 1;
        let next = db.lease_llm_requests(&plan, &cancel).unwrap().requests;
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].chunk_index, 1);
        assert_eq!(
            db.query_i64("SELECT chunk_row_id FROM llm_request"),
            pending
        );
        assert_eq!(db.count("claim"), 1);
        assert!(db.cancel_llm_request(next[0].request_id, &cancel).unwrap());
    }
}

#[test]
fn shrinking_capacity_preserves_completed_ranges_and_claim_order() {
    let db = TestDb::new();
    let scopes = [db.global_scope()];
    let cancel = Cancel::new();
    let _ = db.memory(scopes[0], &"文".repeat(300));
    let lease = |limit| {
        db.lease_llm_requests(&spec(&scopes, LlmWorkQuery::Plan, limit), &cancel)
            .unwrap()
            .requests
    };
    let work = lease(400);
    assert!(work.len() >= 3);
    let middle = work[1].request_id;
    for r in work {
        if r.request_id == middle {
            assert!(db.cancel_llm_request(middle, &cancel).unwrap());
        } else {
            let reply = extracted(&[claim("c1", "kept", &["m1"])]);
            assert_eq!(
                db.complete_llm_request(r.request_id, &reply, None, &cancel)
                    .unwrap(),
                CompleteLlmOutcome::Saved
            );
        }
    }
    let kept = db.count("claim");
    let next = lease(220);
    assert!(next.len() > 1);
    assert_eq!(db.count("claim"), kept);
    assert_eq!(
        db.query_i64(
            "SELECT count(*) FROM claim JOIN extraction_chunk
                      USING(scope_id,group_id,chunk_index) WHERE status='done'"
        ),
        kept
    );
    assert_eq!(
        db.query_i64(
            "SELECT count(*) FROM (
            SELECT start_char, lag(end_char,1,0) OVER (ORDER BY chunk_index) AS prev
            FROM extraction_chunk_memory JOIN extraction_chunk USING(chunk_row_id)
        ) WHERE start_char<>prev"
        ),
        0
    );
    assert_eq!(
        db.query_i64("SELECT max(end_char) FROM extraction_chunk_memory"),
        300
    );
    for r in next {
        assert!(r.request.unwrap().input.len() <= 220);
        assert_eq!(
            db.complete_llm_request(r.request_id, super::EMPTY_PLAN, None, &cancel)
                .unwrap(),
            CompleteLlmOutcome::Saved
        );
    }
    assert_eq!(
        db.query_i64("SELECT phase='contents' FROM extraction_draft"),
        1
    );
}

#[test]
fn shrinking_contents_preserves_plan_claims_and_completed_sections() {
    let db = TestDb::new();
    let scopes = [db.global_scope()];
    let cancel = Cancel::new();
    let _ = db.memory(scopes[0], "text");
    let lease = |stage, limit| {
        db.lease_llm_requests(&spec(&scopes, stage, limit), &cancel)
            .unwrap()
            .requests
    };
    let plan = lease(LlmWorkQuery::Plan, 400).pop().unwrap();
    let reply = extracted(&["c1", "c2", "c3"].map(|id| claim(id, &"Example ".repeat(15), &["m1"])));
    assert_eq!(
        db.complete_llm_request(plan.request_id, &reply, None, &cancel)
            .unwrap(),
        CompleteLlmOutcome::Saved
    );
    let work = lease(LlmWorkQuery::Contents, 500);
    assert_eq!(work.len(), 2);
    assert!(db.cancel_llm_request(work[0].request_id, &cancel).unwrap());
    assert_eq!(
        db.complete_llm_request(
            work[1].request_id,
            &super::organized("c3", "last"),
            None,
            &cancel
        )
        .unwrap(),
        CompleteLlmOutcome::Saved
    );
    let next = lease(LlmWorkQuery::Contents, 270);
    assert_eq!(next.len(), 2);
    assert_eq!(db.count("claim"), 3);
    assert_eq!(db.count("section"), 1);
    for (i, r) in next.into_iter().enumerate() {
        let id = format!("c{}", i + 1);
        assert!(r.request.unwrap().input.contains(&format!("### {id}")));
        assert_eq!(
            db.complete_llm_request(r.request_id, &super::organized(&id, "topic"), None, &cancel)
                .unwrap(),
            if i == 0 {
                CompleteLlmOutcome::Saved
            } else {
                CompleteLlmOutcome::Published
            }
        );
    }
    assert_eq!(db.count("section"), 3);
}

#[test]
fn limits_revision_expiry_and_retry_counts_are_persistent() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let other = db.scope("other");
    let scopes = [scope];
    let cancel = Cancel::new();
    let _ = db.memory(scope, &"word ".repeat(100));
    let old = spec(&scopes, LlmWorkQuery::Plan, 250);
    let mut big = spec(&scopes, LlmWorkQuery::Plan, 1200);
    big.limit = 1;
    let lease = |p: &LeaseLlmRequests<'_>| db.lease_llm_requests(p, &cancel).unwrap().requests;
    let first = lease(&LeaseLlmRequests {
        limit: 1,
        ..old.clone()
    })
    .pop()
    .unwrap();
    assert!(first.chunk_count > 1);
    let parallel = lease(&big).pop().unwrap();
    assert_eq!(parallel.chunk_index, 1);
    assert_eq!(parallel.chunk_count, first.chunk_count);
    assert!(db.cancel_llm_request(parallel.request_id, &cancel).unwrap());
    assert!(db.cancel_llm_request(first.request_id, &cancel).unwrap());
    let next = lease(&big).pop().unwrap();
    assert_eq!(next.chunk_index, first.chunk_index);
    assert_eq!(next.chunk_count, first.chunk_count);
    assert_eq!(
        db.fail_llm_request(next.request_id, Some(2), &cancel)
            .unwrap(),
        FailLlmOutcome::Released
    );
    let _ = db.memory(other, "unrelated");
    let same = lease(&big).pop().unwrap();
    assert_eq!(same.work_hash, next.work_hash);
    assert_eq!(
        db.complete_llm_request(same.request_id, "{}", None, &cancel)
            .unwrap(),
        CompleteLlmOutcome::Invalid(LlmRejection::JsonInvalid)
    );
    assert_eq!(db.query_i64("SELECT failures FROM llm_retry_count"), 1);
    let stale = lease(&big).pop().unwrap();
    db.write(&cancel, |w| {
        w.execute(
            "UPDATE llm_request SET input_format_revision=input_format_revision+1",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    assert_eq!(
        db.fail_llm_request(stale.request_id, Some(2), &cancel)
            .unwrap(),
        FailLlmOutcome::Stale
    );
    let expired = lease(&big).pop().unwrap();
    db.write(&cancel, |w| {
        w.execute("UPDATE llm_request SET expires_at=created_at", [])?;
        Ok(())
    })
    .unwrap();
    assert!(
        db.list_active_llm_requests(&scopes, &cancel)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        db.complete_llm_request(expired.request_id, "{}", Some(2), &cancel)
            .unwrap(),
        CompleteLlmOutcome::Stale
    );
    let last = lease(&big).pop().unwrap();
    assert_eq!(
        db.complete_llm_request(
            last.request_id,
            &extracted(&[claim("c0", "claim", &["m1"])]),
            Some(2),
            &cancel
        )
        .unwrap(),
        CompleteLlmOutcome::MarkedFailed(LlmRejection::IdInvalid)
    );
}

#[test]
fn plan_leases_a_quiet_group_past_recently_updated_groups() {
    let db = TestDb::new();
    let scopes = [db.scope("queue")];
    let cancel = Cancel::new();
    let plan = LeaseLlmRequests {
        limit: 1,
        plan_ready_before: Some(20),
        ..spec(&scopes, LlmWorkQuery::Plan, 1000)
    };
    // With one lease requested and none active, only two groups will be listed.
    let mut times = Vec::new();
    for _ in 0..3 {
        let group = ConversationId::random();
        times.push((memory(&db, scopes[0], group, "early", None), 10));
        times.push((memory(&db, scopes[0], group, "still talking", None), 30));
    }
    let quiet = db.memory(scopes[0], "quiet");
    times.push((quiet, 20));
    set_saved_times(&db, &times);

    let status = || {
        db.llm_work_status(plan.query, &scopes, 100, &cancel)
            .unwrap()
    };
    assert_eq!(status().earliest_last_saved_at, Some(20));
    let leased = db.lease_llm_requests(&plan, &cancel).unwrap();
    assert_eq!(leased.requests.len(), 1);
    assert_eq!(
        leased.requests[0].target_key,
        TargetKey::of_group(quiet.into())
    );
    assert_eq!(leased.next_ready_at, Some(30));
    assert_eq!(status().earliest_last_saved_at, Some(30));
}

#[test]
fn work_status_limits_unleased_work_while_skipping_active_targets() {
    let db = TestDb::new();
    let scopes = [db.scope("queue")];
    let cancel = Cancel::new();
    let times: Vec<_> = (10..=40)
        .step_by(10)
        .map(|saved_at| {
            let id = memory(
                &db,
                scopes[0],
                ConversationId::random(),
                "one quiet conversation",
                None,
            );
            (id, saved_at)
        })
        .collect();
    set_saved_times(&db, &times);
    let query = LlmWorkQuery::Plan;
    let status = |limit| db.llm_work_status(query, &scopes, limit, &cancel).unwrap();

    assert_eq!(status(1).pending_unleased, 1);
    assert_eq!(status(1).earliest_last_saved_at, Some(10));
    assert_eq!(status(3).pending_unleased, 3);
    assert_eq!(status(100).pending_unleased, 4);

    let lease = LeaseLlmRequests {
        limit: 2,
        ..spec(&scopes, query, 1000)
    };
    assert_eq!(
        db.lease_llm_requests(&lease, &cancel)
            .unwrap()
            .requests
            .len(),
        2
    );
    let limited = status(1);
    assert_eq!(
        (
            limited.active_requests,
            limited.pending_unleased,
            limited.earliest_last_saved_at,
        ),
        (2, 1, Some(30))
    );
    let full = status(100);
    assert_eq!(
        (
            full.active_requests,
            full.pending_unleased,
            full.earliest_last_saved_at,
        ),
        (2, 2, Some(30))
    );
}

#[test]
fn work_status_rejects_limits_outside_the_supported_range() {
    let db = TestDb::new();
    let scopes = [db.scope("queue")];
    let cancel = Cancel::new();

    for limit in [0, 101] {
        assert!(matches!(
            db.llm_work_status(LlmWorkQuery::Plan, &scopes, limit, &cancel),
            Err(Error::Invalid(Invalid {
                field: "limit",
                reason: InvalidReason::OutOfRange
            }))
        ));
    }
}

#[test]
fn new_memory_waits_for_the_next_plan_without_delaying_fixed_chunks() {
    let db = TestDb::new();
    let scopes = [db.scope("scope")];
    let group = ConversationId::random();
    let cancel = Cancel::new();
    let first = memory(&db, scopes[0], group, &"first ".repeat(30), None);
    let second = memory(&db, scopes[0], group, &"second ".repeat(30), None);
    set_saved_times(&db, &[(first, 10), (second, 20)]);
    let plan = LeaseLlmRequests {
        limit: 1,
        plan_ready_before: Some(20),
        ..spec(&scopes, LlmWorkQuery::Plan, 400)
    };
    let lease = || db.lease_llm_requests(&plan, &cancel).unwrap();
    let complete = |id| {
        db.complete_llm_request(id, super::EMPTY_PLAN, None, &cancel)
            .unwrap()
    };
    let first_lease = lease();
    let [first_chunk] = first_lease.requests.as_slice() else {
        panic!("expected the first plan chunk");
    };
    assert_eq!((first_chunk.chunk_index, first_chunk.chunk_count), (0, 2));
    assert_eq!(complete(first_chunk.request_id), CompleteLlmOutcome::Saved);

    let new = memory(&db, scopes[0], group, "next round", None);
    set_saved_times(&db, &[(new, 30)]);
    assert_eq!(
        db.llm_work_status(plan.query, &scopes, 100, &cancel)
            .unwrap()
            .earliest_last_saved_at,
        Some(20)
    );
    let second_lease = lease();
    let [second_chunk] = second_lease.requests.as_slice() else {
        panic!("expected the remaining plan chunk");
    };
    assert_eq!((second_chunk.chunk_index, second_chunk.chunk_count), (1, 2));
    assert_eq!(
        complete(second_chunk.request_id),
        CompleteLlmOutcome::Published
    );
    let next_round = lease();
    assert!(next_round.requests.is_empty());
    assert_eq!(next_round.next_ready_at, Some(30));
}

#[test]
fn changing_the_plan_limit_keeps_new_memory_for_the_next_quiet_round() {
    let db = TestDb::new();
    let scopes = [db.scope("scope")];
    let group = ConversationId::random();
    let cancel = Cancel::new();
    let old = memory(&db, scopes[0], group, "original input", None);
    set_saved_times(&db, &[(old, 10)]);
    let mut plan = LeaseLlmRequests {
        plan_ready_before: Some(20),
        ..spec(&scopes, LlmWorkQuery::Plan, 400)
    };
    let lease = |spec: &LeaseLlmRequests<'_>| db.lease_llm_requests(spec, &cancel).unwrap();
    let first = lease(&plan).requests.pop().unwrap();
    assert!(db.cancel_llm_request(first.request_id, &cancel).unwrap());
    let new = memory(&db, scopes[0], group, "recent input", None);
    set_saved_times(&db, &[(new, 30)]);

    plan.input_limit_bytes += 100;
    let next = lease(&plan).requests.pop().unwrap();
    let markdown = &next.request.as_ref().unwrap().input;
    assert!(markdown.contains("original input"));
    assert!(!markdown.contains("recent input"));
    assert_eq!(
        db.complete_llm_request(next.request_id, super::EMPTY_PLAN, None, &cancel)
            .unwrap(),
        CompleteLlmOutcome::Published
    );
    let waiting = lease(&plan);
    assert!(waiting.requests.is_empty());
    assert_eq!(waiting.next_ready_at, Some(30));
}

#[test]
fn lending_passes_one_hundred_active_targets_and_attachment_filters_races() {
    let db = TestDb::new();
    let scopes = [db.scope("queue")];
    let cancel = Cancel::new();
    for _ in 0..103 {
        let _ = db.memory(scopes[0], "pending");
    }
    let spec = spec(&scopes, LlmWorkQuery::Plan, 1000);
    let late = db
        .lease_llm_requests(
            &LeaseLlmRequests {
                plan_ready_before: Some(0),
                ..spec.clone()
            },
            &cancel,
        )
        .unwrap();
    assert!(late.requests.is_empty());
    assert!(late.next_ready_at.is_some());
    let first = db.lease_llm_requests(&spec, &cancel).unwrap();
    assert_eq!(first.requests.len(), 100);
    assert!(first.next_ready_at.is_some());
    let last = db.lease_llm_requests(&spec, &cancel).unwrap();
    assert_eq!(last.requests.len(), 3);
    assert_eq!(last.next_ready_at, None);
    let ids = [last.requests[0].request_id, last.requests[1].request_id];
    let key = last.requests[0].target_key.group().unwrap();
    db.rebuild_conversation(scopes[0], key, &cancel).unwrap();
    let sequential = db
        .lease_llm_requests(
            &LeaseLlmRequests {
                batch: false,
                ..spec
            },
            &cancel,
        )
        .unwrap()
        .requests;
    assert_eq!(sequential.len(), 1);
    let sub = SubmissionId::random();
    let survivors = db
        .begin_llm_batch(
            &BeginLlmBatch {
                submission_id: sub,
                provider_id: "local",
                model_id: "test",
                started_at: 1,
                expires_at: 100,
                request_ids: &[ids[0], sequential[0].request_id, ids[1], ids[1]],
            },
            &cancel,
        )
        .unwrap();
    assert_eq!(survivors, [ids[1]]);
    assert_eq!(
        db.complete_llm_request(ids[0], "{}", None, &cancel)
            .unwrap(),
        CompleteLlmOutcome::Stale
    );
}

#[test]
fn clear_and_delete_scope_invalidate_and_sweep_submitted_requests() {
    for delete in [false, true] {
        let db = TestDb::new();
        let scopes = [db.scope("remove")];
        let cancel = Cancel::new();
        let _ = db.memory(scopes[0], "pending");
        let work = db
            .lease_llm_requests(&spec(&scopes, LlmWorkQuery::Plan, 1000), &cancel)
            .unwrap()
            .requests;
        let id = work[0].request_id;
        let batch = attach(&db, &[id]);
        if delete {
            db.delete_scope(scopes[0], &cancel).unwrap();
        } else {
            db.clear_scope(scopes[0], &cancel).unwrap();
        }
        db.wait_for_scope_deletions();
        let view = db.list_llm_batches(&cancel).unwrap().pop().unwrap();
        if delete {
            assert!(view.items.is_empty());
        } else {
            assert_eq!(view.items[0].status, LlmRequestStatus::Abandoned);
        }
        assert_eq!(db.count("llm_request_input"), 0);
        assert_eq!(
            db.complete_llm_request(id, "{}", Some(1), &cancel).unwrap(),
            CompleteLlmOutcome::Stale
        );
        assert!(db.finish_llm_batch(batch, &cancel).unwrap());
    }
}

#[test]
fn a_new_pair_reopens_a_failed_entity_with_a_fresh_retry_budget() {
    let db = TestDb::new();
    let scopes = [db.scope("judgments")];
    let scope = scopes[0];
    let cancel = Cancel::new();
    let target = super::target(1);
    let (late_memory, _, late) = super::entity(&db, scope, "Late match", None);
    let (_, _, prior) = super::entity(&db, scope, "First match", None);
    let (_, _, source) = super::entity(&db, scope, "Source", None);
    db.entity_pair(scope, prior, source);
    db.mark_judgment_vectors_failed(&target, scope);
    let spec = LeaseLlmRequests {
        batch: false,
        ..spec(&scopes, LlmWorkQuery::Entity(target), 64_000)
    };
    let lease = || db.lease_llm_requests(&spec, &cancel).unwrap().requests;
    let fail = |id| db.fail_llm_request(id, Some(2), &cancel).unwrap();
    let first = lease().pop().unwrap();
    assert_eq!(fail(first.request_id), FailLlmOutcome::Released);
    assert_eq!(fail(lease()[0].request_id), FailLlmOutcome::MarkedFailed);

    db.entity_pair(scope, prior, source);
    assert!(lease().is_empty());
    db.entity_pair(scope, late, source);
    db.forget(scope, &[late_memory], &cancel).unwrap();
    let reopened = lease().pop().unwrap();
    assert_eq!(reopened.work_hash, first.work_hash);
    assert_eq!(fail(reopened.request_id), FailLlmOutcome::Released);
}

#[test]
fn reopen_and_forget_invalidate_only_leases_referencing_the_changed_judgments() {
    let db = TestDb::new();
    let scopes = [db.scope("judgments")];
    let cancel = Cancel::new();
    let target = super::target(1);
    super::judgment_subjects(&db, scopes[0], &target);
    db.mark_judgment_vectors_failed(&target, scopes[0]);
    let lease = |query| {
        db.lease_llm_requests(
            &LeaseLlmRequests {
                batch: false,
                ..spec(&scopes, query, 64000)
            },
            &cancel,
        )
        .unwrap()
        .requests
    };
    let entity = lease(LlmWorkQuery::Entity(target)).pop().unwrap();
    let active = || db.list_active_llm_requests(&scopes, &cancel).unwrap();
    assert_eq!(active().len(), 1);
    db.reopen_entity_judgments(scopes[0], FailedTargets::Keep, &cancel)
        .unwrap();
    assert!(active().is_empty());
    assert_eq!(
        db.fail_llm_request(entity.request_id, Some(1), &cancel)
            .unwrap(),
        FailLlmOutcome::Stale
    );
    let replacement = lease(LlmWorkQuery::Entity(target)).pop().unwrap();
    let input = db
        .read(&cancel, |r| {
            Ok(r.query_row(
                "SELECT input_id FROM memory_input ORDER BY row_id LIMIT 1",
                [],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    db.forget(scopes[0], &[input], &cancel).unwrap();
    assert_eq!(
        db.fail_llm_request(replacement.request_id, Some(1), &cancel)
            .unwrap(),
        FailLlmOutcome::Stale
    );
    assert!(active().is_empty());
    assert_eq!(db.count("llm_request_reference"), 0);
}

#[test]
fn section_rebuild_keeps_claim_order_after_reversed_plan_replies_and_forgetting() {
    let db = TestDb::new();
    let scopes = [db.scope("scope")];
    let cancel = Cancel::new();
    let group = ConversationId::random();
    let memories = [0, 1, 2].map(|i| {
        memory(
            &db,
            scopes[0],
            group,
            &format!("Example{i} ").repeat(23),
            Some(i),
        )
    });
    let plan = spec(&scopes, LlmWorkQuery::Plan, 400);
    let requests = db.lease_llm_requests(&plan, &cancel).unwrap().requests;
    assert_eq!(requests.len(), 3);
    attach(
        &db,
        &requests.iter().map(|r| r.request_id).collect::<Vec<_>>(),
    );
    for request in requests.iter().rev() {
        let text = format!("Example{}", request.chunk_index);
        assert!(request.request.as_ref().unwrap().input.contains(&text));
        let mut claims = vec![claim("c1", &text, &["m1"])];
        if request.chunk_index == 0 {
            claims.push(claim("c2", "Example0 detail", &["m1"]));
        }
        assert_eq!(
            db.complete_llm_request(request.request_id, &extracted(&claims), None, &cancel)
                .unwrap(),
            CompleteLlmOutcome::Saved
        );
    }
    let publish = |spec: &LeaseLlmRequests<'_>, expected: &[&str], member: &str, title: &str| {
        let requests = db.lease_llm_requests(spec, &cancel).unwrap().requests;
        assert_eq!(requests.len(), 1);
        let input = &requests[0].request.as_ref().unwrap().input;
        let claim_lines: Vec<_> = input
            .lines()
            .filter(|line| line.starts_with("### c") || line.starts_with("Example"))
            .collect();
        assert_eq!(claim_lines, expected);
        assert_eq!(
            db.complete_llm_request(
                requests[0].request_id,
                &super::organized(member, title),
                None,
                &cancel
            )
            .unwrap(),
            CompleteLlmOutcome::Published
        );
    };
    let contents = spec(&scopes, LlmWorkQuery::Contents, 3000);
    publish(
        &contents,
        &[
            "### c1",
            "Example0",
            "### c2",
            "Example0 detail",
            "### c3",
            "Example1",
            "### c4",
            "Example2",
        ],
        "c4",
        "original",
    );

    db.forget(scopes[0], &[memories[1]], &cancel).unwrap();
    let repair = LeaseLlmRequests {
        batch: false,
        contents_kind: ContentsWorkKind::SectionRebuildOnly,
        ..contents
    };
    publish(
        &repair,
        &[
            "### c1",
            "Example0",
            "### c2",
            "Example0 detail",
            "### c3",
            "Example2",
        ],
        "c3",
        "repaired",
    );
    assert_eq!(
        db.query_i64(
            "SELECT count(*) FROM topic t
             JOIN topic_member tm ON tm.topic_row_id = t.row_id
             JOIN claim c ON c.row_id = tm.claim_row_id
             WHERE t.title = 'repaired' AND c.text = 'Example2'"
        ),
        1
    );
}

#[test]
fn contents_filters_route_section_repairs_and_topic_rebuild_rejects_an_old_response() {
    let mut db = TestDb::new();
    let scopes = [db.scope("repair")];
    let scope = scopes[0];
    let cancel = Cancel::new();
    let group = ConversationId::random();
    let removed = memory(&db, scope, group, "removed", None);
    let kept = memory(&db, scope, group, "kept", None);
    db.mark_extracted(&[removed, kept]);
    let one = db.claim(scope, "removed", &[removed]);
    let two = db.claim(scope, "kept", &[kept]);
    let _ = db.topic(scope, "before", &[one, two]);
    db.forget(scope, &[removed], &cancel).unwrap();
    let _ = db.memory(scope, "separate draft");
    let plan = db
        .lease_llm_requests(&spec(&scopes, LlmWorkQuery::Plan, 1000), &cancel)
        .unwrap()
        .requests;
    db.complete_llm_request(
        plan[0].request_id,
        &extracted(&[claim("c1", "a claim", &["m1"])]),
        None,
        &cancel,
    )
    .unwrap();
    let contents = spec(&scopes, LlmWorkQuery::Contents, 1000);
    let drafts = db.lease_llm_requests(&contents, &cancel).unwrap().requests;
    assert_eq!(drafts.len(), 1);
    assert!(drafts[0].target_key.group().is_some());
    let repairs = db
        .lease_llm_requests(
            &LeaseLlmRequests {
                batch: false,
                contents_kind: ContentsWorkKind::SectionRebuildOnly,
                ..contents.clone()
            },
            &cancel,
        )
        .unwrap()
        .requests;
    assert_eq!(repairs.len(), 1);
    assert!(repairs[0].target_key.section().is_some());
    db.close();
    db.reopen();
    assert_eq!(
        db.complete_llm_request(
            repairs[0].request_id,
            &super::organized("c1", "repaired"),
            None,
            &cancel
        )
        .unwrap(),
        CompleteLlmOutcome::Published
    );
    let topic = db
        .read(&cancel, |r| {
            Ok(r.query_row(
                "SELECT topic_id FROM topic WHERE known_from IS NOT NULL",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    let _ = memory(&db, scope, group, "new input", None);
    let update = db
        .lease_llm_requests(&spec(&scopes, LlmWorkQuery::Plan, 1000), &cancel)
        .unwrap()
        .requests;
    db.rebuild_topic(scope, topic, &cancel).unwrap();
    assert_eq!(
        db.complete_llm_request(update[0].request_id, "{}", None, &cancel)
            .unwrap(),
        CompleteLlmOutcome::Stale
    );
    assert_eq!(
        db.list_active_llm_requests(&scopes, &cancel).unwrap()[0].request_id,
        drafts[0].request_id
    );
}

#[test]
fn contents_lease_reuses_fitting_splits_after_a_limit_increase() {
    let db = TestDb::new();
    let scopes = [db.scope("scope")];
    let cancel = Cancel::new();
    let groups = [1, 2, 3].map(|n| ConversationId::from_bytes([n; 16]));
    for group in groups {
        memory(&db, scopes[0], group, "text", None);
    }
    let plan = spec(&scopes, LlmWorkQuery::Plan, 400);
    for work in db.lease_llm_requests(&plan, &cancel).unwrap().requests {
        assert_eq!(
            db.complete_llm_request(
                work.request_id,
                &extracted(&[claim("c1", "text", &["m1"])]),
                None,
                &cancel
            )
            .unwrap(),
            CompleteLlmOutcome::Saved
        );
    }
    let mut contents = spec(&scopes, LlmWorkQuery::Contents, 400);
    contents.limit = 2;
    let old = db.lease_llm_requests(&contents, &cancel).unwrap().requests;
    assert_eq!(old.len(), 2);
    for r in old {
        assert!(db.cancel_llm_request(r.request_id, &cancel).unwrap());
    }
    contents.input_limit_bytes += 100;
    contents.limit = 1;
    let ready = db.lease_llm_requests(&contents, &cancel).unwrap().requests;
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].target_key, TargetKey::of_group(groups[0].into()));
    assert_eq!(db.count("claim"), 3);
}

#[test]
fn increasing_capacity_keeps_appended_claims_and_their_origins() {
    for draft_generator in [GENERATOR, GeneratorId::from_bytes([2; 32])] {
        let db = TestDb::new();
        let scopes = [db.scope("scope")];
        let cancel = Cancel::new();
        let group = ConversationId::random();
        let mut plan = spec(&scopes, LlmWorkQuery::Plan, 400);
        plan.limit = 1;
        let lease = |p: &LeaseLlmRequests<'_>| {
            db.lease_llm_requests(p, &cancel)
                .unwrap()
                .requests
                .pop()
                .unwrap()
        };
        memory(&db, scopes[0], group, "published", None);
        assert_eq!(
            db.complete_llm_request(lease(&plan).request_id, &extracted(&[]), None, &cancel)
                .unwrap(),
            CompleteLlmOutcome::Published
        );
        for word in ["first", "second"] {
            memory(&db, scopes[0], group, &word.repeat(40), None);
        }
        plan.generator_id = draft_generator;
        let pending = lease(&plan);
        assert_eq!(pending.chunk_count, 2);
        assert_eq!(
            db.complete_llm_request(
                pending.request_id,
                &extracted(&[claim("c1", "kept", &["m1"])]),
                None,
                &cancel
            )
            .unwrap(),
            CompleteLlmOutcome::Saved
        );
        plan.input_limit_bytes += 500;
        let next = lease(&plan);
        assert_eq!(next.chunk_index, 1);
        assert_eq!(db.count("claim"), 1);
        assert_eq!(
            db.count("extraction_origin"),
            if draft_generator == GENERATOR { 1 } else { 2 }
        );
        assert_eq!(
            db.list_outdated_conversations(
                scopes[0],
                &AcceptedGenerators {
                    plan: Some(&[GENERATOR]),
                    contents: None
                },
                10,
                &cancel
            )
            .unwrap()
            .is_empty(),
            draft_generator == GENERATOR
        );
    }
}

#[test]
fn forgetting_a_draft_keeps_only_previously_published_origins_after_reextraction() {
    for old_generator_published in [true, false] {
        let db = TestDb::new();
        let scopes = [db.scope("scope")];
        let cancel = Cancel::new();
        let group = ConversationId::random();
        let mut plan = spec(&scopes, LlmWorkQuery::Plan, 400);
        plan.limit = 1;
        let lease = |plan: &LeaseLlmRequests<'_>| {
            let mut requests = db.lease_llm_requests(plan, &cancel).unwrap().requests;
            assert_eq!(requests.len(), 1);
            requests.pop().unwrap()
        };
        let complete = |work: &LeasedLlmRequest| {
            db.complete_llm_request(work.request_id, &extracted(&[]), None, &cancel)
                .unwrap()
        };

        if old_generator_published {
            memory(&db, scopes[0], group, "published earlier", None);
            assert_eq!(complete(&lease(&plan)), CompleteLlmOutcome::Published);
        }
        let forgotten = memory(&db, scopes[0], group, &"first".repeat(40), None);
        memory(&db, scopes[0], group, &"second".repeat(40), None);
        let draft = lease(&plan);
        assert_eq!(draft.chunk_count, 2);
        assert_eq!(complete(&draft), CompleteLlmOutcome::Saved);
        assert_eq!(
            db.forget(scopes[0], &[forgotten], &cancel).unwrap(),
            [forgotten]
        );

        plan.generator_id = GeneratorId::from_bytes([2; 32]);
        let next = lease(&plan);
        assert!(db.cancel_llm_request(next.request_id, &cancel).unwrap());
        plan.input_limit_bytes += 100;
        assert_eq!(complete(&lease(&plan)), CompleteLlmOutcome::Published);

        let outdated = db
            .list_outdated_conversations(
                scopes[0],
                &AcceptedGenerators {
                    plan: Some(&[plan.generator_id]),
                    contents: None,
                },
                10,
                &cancel,
            )
            .unwrap();
        if old_generator_published {
            assert_eq!(outdated, [GroupId::from(group)]);
        } else {
            assert!(
                outdated.is_empty(),
                "discarded draft still marks the conversation outdated: {outdated:?}"
            );
        }
    }
}

#[test]
fn empty_queue_rejects_overflowing_lease_lifetime() {
    let db = TestDb::new();
    let scopes = [db.scope("empty")];
    let mut lease = spec(&scopes, LlmWorkQuery::Plan, 1000);
    lease.ttl_ms = i64::MAX;
    assert!(
        matches!(db.lease_llm_requests(&lease, &Cancel::new()), Err(Error::Invalid(e)) if e == Invalid::new("ttl_ms", InvalidReason::OutOfRange))
    );
}

#[test]
fn begin_batch_identifies_negative_start_and_duplicate_submission() {
    let db = TestDb::new();
    let scopes = [db.scope("batch")];
    let _ = db.memory(scopes[0], "pending");
    let cancel = Cancel::new();
    let work = db
        .lease_llm_requests(&spec(&scopes, LlmWorkQuery::Plan, 1000), &cancel)
        .unwrap();
    let ids = [work.requests[0].request_id];
    let mut batch = BeginLlmBatch {
        submission_id: SubmissionId::random(),
        provider_id: "local",
        model_id: "test",
        request_ids: &ids,
        started_at: -1,
        expires_at: 1,
    };
    assert!(
        matches!(db.begin_llm_batch(&batch,&cancel), Err(Error::Invalid(e)) if e == Invalid::new("started_at", InvalidReason::OutOfRange))
    );
    batch.started_at = 0;
    assert_eq!(db.begin_llm_batch(&batch, &cancel).unwrap(), ids);
    assert!(
        matches!(db.begin_llm_batch(&batch,&cancel), Err(Error::Invalid(e)) if e == Invalid::new("submission_id", InvalidReason::Reserved))
    );
    assert_eq!(db.list_llm_batches(&cancel).unwrap().len(), 1);
}

#[test]
fn status_reads_expired_leases_while_the_writer_is_busy() {
    use std::{sync::mpsc, thread, time::Duration};

    let db = TestDb::new();
    let scopes = [db.scope("scope")];
    let cancel = Cancel::new();
    let _ = db.memory(scopes[0], "pending");
    let _ = db.memory(scopes[0], "another conversation");
    let plan = spec(&scopes, LlmWorkQuery::Plan, 1000);
    let leased = db.lease_llm_requests(&plan, &cancel).unwrap();
    let [pending, done] = leased.requests.as_slice() else {
        panic!("expected one lease for each conversation");
    };
    let id = pending.request_id;
    let processed_id = done.request_id;
    attach(&db, &[id, processed_id]);
    assert_eq!(
        db.complete_llm_request(processed_id, &extracted(&[]), None, &cancel)
            .unwrap(),
        CompleteLlmOutcome::Published
    );
    // Reach the expiry boundary without racing the test runner's clock.
    db.write(&cancel, |w| {
        w.execute("UPDATE llm_request SET expires_at=created_at", [])?;
        Ok(())
    })
    .unwrap();

    thread::scope(|threads| {
        let (send, receive) = mpsc::channel();
        let db = &db;
        let cancel = &cancel;
        let result = db
            .write(cancel, |_| {
                threads.spawn(move || {
                    let status = db
                        .llm_work_status(LlmWorkQuery::Plan, &scopes, 100, cancel)
                        .unwrap();
                    let active = db.list_active_llm_requests(&scopes, cancel).unwrap();
                    let batches = db.list_llm_batches(cancel).unwrap();
                    let _ = send.send((status, active, batches));
                });
                Ok(receive.recv_timeout(Duration::from_secs(5)))
            })
            .unwrap();
        let (status, active, batches) = result.expect("status queries waited for the writer");
        assert_eq!((status.active_requests, status.pending_unleased), (0, 1));
        assert!(active.is_empty());
        let items = &batches[0].items;
        assert_eq!(items.len(), 2);
        for (id, status) in [
            (id, LlmRequestStatus::Abandoned),
            (processed_id, LlmRequestStatus::Processed),
        ] {
            assert_eq!(
                items
                    .iter()
                    .find(|item| item.request_id == id)
                    .unwrap()
                    .status,
                status
            );
        }
    });
    assert_eq!(
        db.query_i64("SELECT count(*) FROM llm_request WHERE status='active'"),
        1
    );
    let next = db.lease_llm_requests(&plan, &cancel).unwrap();
    assert_eq!(next.requests.len(), 1);
    assert_ne!(next.requests[0].request_id, id);
    assert_eq!(
        db.query_i64("SELECT count(*) FROM llm_request WHERE status='abandoned'"),
        1
    );
}

#[test]
fn batch_completion_uses_the_leased_generator_after_reopen() {
    let mut db = TestDb::new();
    let scopes = [db.scope("scope")];
    let _ = db.memory(scopes[0], "pending");
    let cancel = Cancel::new();
    let mut plan = spec(&scopes, LlmWorkQuery::Plan, 1000);
    plan.generator_id = GeneratorId::from_bytes([3; 32]);
    let work = db.lease_llm_requests(&plan, &cancel).unwrap();
    let id = work.requests[0].request_id;
    attach(&db, &[id]);
    db.reopen();
    assert_eq!(
        db.complete_llm_request(id, &extracted(&[]), None, &cancel)
            .unwrap(),
        CompleteLlmOutcome::Published
    );
    for (accepted, expected) in [(plan.generator_id, 0), (GENERATOR, 1)] {
        let outdated = db
            .list_outdated_conversations(
                scopes[0],
                &AcceptedGenerators {
                    plan: Some(&[accepted]),
                    contents: None,
                },
                10,
                &cancel,
            )
            .unwrap();
        assert_eq!(outdated.len(), expected);
    }
}

#[test]
fn rebuilding_selected_groups_invalidates_leases_and_republishes_from_memory() {
    let db = TestDb::new();
    let scopes = [db.scope("rebuild")];
    let conversation = ConversationId::random();
    memory(&db, scopes[0], conversation, "example", None);
    let cancel = Cancel::new();
    let lease = |query| {
        let request = LeaseLlmRequests {
            batch: false,
            ..spec(&scopes, query, 3000)
        };
        let requests = db.lease_llm_requests(&request, &cancel).unwrap().requests;
        assert_eq!(requests.len(), 1);
        requests[0].request_id
    };
    let complete = |id, reply: &str| db.complete_llm_request(id, reply, None, &cancel).unwrap();
    let publish = || {
        let plan = lease(LlmWorkQuery::Plan);
        assert_eq!(
            complete(plan, &extracted(&[claim("c1", "example", &["m1"])])),
            CompleteLlmOutcome::Saved
        );
        assert_eq!(
            complete(
                lease(LlmWorkQuery::Contents),
                &super::organized("c1", "example")
            ),
            CompleteLlmOutcome::Published
        );
    };
    let state = || {
        db.list_conversations(scopes[0], &AcceptedGenerators::default(), 1, None, &cancel)
            .unwrap()
            .conversations[0]
            .extraction
    };
    publish();
    memory(&db, scopes[0], conversation, "additional evidence", None);
    let old = lease(LlmWorkQuery::Plan);
    assert_eq!(
        db.rebuild_conversations(scopes[0], &[conversation.into()], &cancel)
            .unwrap()
            .topics,
        1
    );
    assert_eq!(complete(old, super::EMPTY_PLAN), CompleteLlmOutcome::Stale);
    assert_eq!(state(), ConversationExtraction::Pending);
    publish();
    for table in ["claim", "topic", "entity"] {
        assert_eq!(db.count(table), 1, "{table}");
    }
    assert_eq!(state(), ConversationExtraction::Done);
    memory(&db, scopes[0], conversation, "next round", None);
    assert_eq!(state(), ConversationExtraction::Pending);
}
