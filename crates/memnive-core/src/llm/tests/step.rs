use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

use super::{
    EMPTY_CONTENTS, EMPTY_PLAN, LIMIT, assert_extracted, claim, extracted, judgment_subjects,
    memory, set_saved_times, target,
};
use crate::LlmRejection::{self, IdInvalid, JsonInvalid};
use crate::testing::TestDb;
use crate::{
    ApiError, ApiErrorKind, Cancel, ConversationId, Error, Generator, GeneratorId, Invalid,
    InvalidReason, LlmMarkReason, LlmPolicy, LlmRequest, LlmStep, LlmStepOutcome, LlmStepReport,
    LlmWorkQuery, Reply, ScopeId, Stage, TargetKey, TokenUsage,
};
use rusqlite::params;

const PROVIDER_ID: &str = "step-provider";
const MODEL_ID: &str = "step-model";
const USAGE: TokenUsage = TokenUsage {
    input_tokens: Some(12),
    output_tokens: Some(7),
    cached_input_tokens: Some(4),
    reasoning_output_tokens: None,
};

struct Fake<F> {
    calls: AtomicU32,
    preparations: AtomicU32,
    requests: Mutex<Vec<LlmRequest>>,
    limit: u32,
    reply: F,
}

impl<F> Fake<F>
where
    F: Fn(u32, &Cancel) -> Result<Reply, ApiError> + Send + Sync,
{
    fn new(reply: F) -> Self {
        Self {
            calls: AtomicU32::new(0),
            preparations: AtomicU32::new(0),
            requests: Mutex::new(Vec::new()),
            limit: LIMIT,
            reply,
        }
    }
}

impl<F> Generator for Fake<F>
where
    F: Fn(u32, &Cancel) -> Result<Reply, ApiError> + Send + Sync,
{
    fn provider_id(&self) -> &str {
        PROVIDER_ID
    }

    fn model_id(&self) -> &str {
        MODEL_ID
    }

    fn input_limit_bytes(&self, _: Stage) -> u32 {
        self.preparations.fetch_add(1, Relaxed);
        self.limit
    }

    fn generator_id(&self, _: Stage) -> GeneratorId {
        GeneratorId::from_bytes([0; 32])
    }

    fn generate(&self, request: &LlmRequest, cancel: &Cancel) -> Result<Reply, ApiError> {
        assert_eq!(request.input_limit_bytes, self.limit);
        self.requests.lock().unwrap().push(request.clone());
        (self.reply)(self.calls.fetch_add(1, Relaxed), cancel)
    }
}

fn admit_all(_: ScopeId) -> bool {
    true
}

fn unexpected_call(_: u32, _: &Cancel) -> Result<Reply, ApiError> {
    panic!("generation should not be called");
}

fn reply(text: &str) -> Reply {
    Reply {
        text: text.into(),
        usage: USAGE,
        stop_reason: None,
        generator_id: GeneratorId::from_bytes([0; 32]),
    }
}

fn ran(
    scope_id: ScopeId,
    target_key: TargetKey,
    calls: u32,
    rejections: &[LlmRejection],
    outcome: LlmStepOutcome,
) -> LlmStep {
    let responded = calls > 0 && !matches!(outcome, LlmStepOutcome::ApiFailed(_));
    ran_with(scope_id, target_key, calls, responded, rejections, outcome)
}

fn ran_with(
    scope_id: ScopeId,
    target_key: TargetKey,
    calls: u32,
    responded: bool,
    rejections: &[LlmRejection],
    outcome: LlmStepOutcome,
) -> LlmStep {
    LlmStep::Ran(LlmStepReport {
        scope_id,
        target_key,
        calls,
        responded,
        rejections: rejections.to_vec(),
        outcome,
    })
}

fn assert_usage(
    db: &TestDb,
    stage: Stage,
    scope: ScopeId,
    key: TargetKey,
    calls: u32,
    failure_reason: Option<&str>,
) {
    let result = if failure_reason.is_some() {
        "failed"
    } else {
        "completed"
    };
    let sql_tokens = |count: Option<u64>| count.map(|count| i64::try_from(count).unwrap());
    let recorded: u32 = db
        .read(&Cancel::new(), |reader| {
            Ok(reader.query_row(
                "SELECT count(*) FROM llm_usage
                 WHERE stage = ? AND scope_id = ? AND target_key = ?
                 AND provider_id = ? AND model_id = ? AND result = ? AND failure_reason IS ?
                 AND started_at > 0 AND duration_ms >= 0
                 AND input_tokens = ? AND output_tokens = ?
                 AND cached_input_tokens = ? AND reasoning_output_tokens IS NULL",
                params![
                    stage.as_str(),
                    scope,
                    key,
                    PROVIDER_ID,
                    MODEL_ID,
                    result,
                    failure_reason,
                    sql_tokens(USAGE.input_tokens),
                    sql_tokens(USAGE.output_tokens),
                    sql_tokens(USAGE.cached_input_tokens),
                ],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(recorded, calls, "{stage:?}, {failure_reason:?}");
}

#[test]
fn idle_reports_scopes_waiting_for_vectors() {
    let db = TestDb::new();
    let idle = db.scope("idle");
    let waiting = db.scope("waiting");
    let target = target(1);
    judgment_subjects(&db, waiting, &target);
    let generator = Fake::new(unexpected_call);
    let policy = LlmPolicy::default();
    let cancel = Cancel::new();
    let query = LlmWorkQuery::Entity(target);

    for (scopes, waiting_for_vectors) in [
        (&[idle][..], vec![]),
        (&[idle, waiting, waiting][..], vec![waiting]),
    ] {
        assert_eq!(
            db.run_llm_step(query, scopes, &generator, &admit_all, &policy, &cancel)
                .unwrap(),
            LlmStep::Idle {
                waiting_for_vectors
            }
        );
    }
    assert_eq!(generator.calls.load(Relaxed), 0);
    assert_eq!(db.count("llm_request"), 0);
    assert_eq!(db.count("extraction_chunk"), 0);
    assert_eq!(db.count("llm_usage"), 0);
}

#[test]
fn plan_waits_from_the_last_pending_memory_saved_at() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let group = ConversationId::random();
    let first = memory(&db, scope, group, "old", None);
    let last = memory(&db, scope, group, "recent", None);
    set_saved_times(&db, &[(first, 1)]);
    let last_saved_at = db.query_i64("SELECT max(saved_at) FROM memory_input");
    let generator = Fake::new(unexpected_call);
    let policy = LlmPolicy {
        plan_quiet_ms: 3_600_000,
        ..LlmPolicy::default()
    };

    assert_eq!(
        db.run_llm_step(
            LlmWorkQuery::Plan,
            &[scope],
            &generator,
            &admit_all,
            &policy,
            &Cancel::new()
        )
        .unwrap(),
        LlmStep::NotYet {
            ready_at: last_saved_at + policy.plan_quiet_ms
        }
    );
    assert_eq!(generator.calls.load(Relaxed), 0);
    assert_eq!(db.count("llm_request"), 0);
    assert_eq!(db.count("extraction_chunk"), 0);
    assert_eq!(db.count("llm_usage"), 0);

    set_saved_times(&db, &[(last, 2)]);
    let generator = Fake::new(|_, _| Ok(reply(EMPTY_PLAN)));
    assert_eq!(
        db.run_llm_step(
            LlmWorkQuery::Plan,
            &[scope],
            &generator,
            &admit_all,
            &policy,
            &Cancel::new()
        )
        .unwrap(),
        ran(
            scope,
            TargetKey::of_group(group.into()),
            1,
            &[],
            LlmStepOutcome::Published
        )
    );
}

#[test]
fn saves_plan_and_publishes_contents_with_usage_for_each_call() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let memory = db.memory(scope, "Beacon is a service");
    let key = TargetKey::of_group(memory.into());
    let plan = extracted(&[claim("c1", "Beacon is a service", &["m1"])]);
    let policy = LlmPolicy {
        max_invalid: 1,
        ..LlmPolicy::default()
    };
    let cancel = Cancel::new();

    for (query, text, outcome) in [
        (LlmWorkQuery::Plan, plan.as_str(), LlmStepOutcome::Saved),
        (
            LlmWorkQuery::Contents,
            EMPTY_CONTENTS,
            LlmStepOutcome::Published,
        ),
    ] {
        let generator = Fake::new(|_, _| Ok(reply(text)));
        let admissions = AtomicU32::new(0);
        let admit = |_| admissions.fetch_add(1, Relaxed) == 0;
        assert_eq!(
            db.run_llm_step(query, &[scope], &generator, &admit, &policy, &cancel)
                .unwrap(),
            ran(scope, key, 1, &[], outcome)
        );
        assert_eq!(generator.calls.load(Relaxed), 1);
        assert_eq!(admissions.load(Relaxed), 1);
        assert_usage(&db, query.stage(), scope, key, 1, None);
    }
    assert_eq!(db.count("llm_usage"), 2);
    assert_eq!(db.count("llm_failure"), 0);
    assert_extracted(&db, &[memory]);
}

#[test]
fn marks_an_oversized_input_without_a_call() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let key = TargetKey::of_group(db.memory(scope, "pending").into());
    let generator = Fake {
        limit: 1,
        ..Fake::new(unexpected_call)
    };

    assert_eq!(
        db.run_llm_step(
            LlmWorkQuery::Plan,
            &[scope],
            &generator,
            &admit_all,
            &LlmPolicy::default(),
            &Cancel::new(),
        )
        .unwrap(),
        ran(
            scope,
            key,
            0,
            &[],
            LlmStepOutcome::Marked(LlmMarkReason::InputTooLarge)
        )
    );
    assert_eq!(db.count("llm_failure"), 1);
    assert_eq!(db.count("llm_usage"), 0);
}

#[test]
fn invalid_responses_are_prepared_again_until_marked_or_saved() {
    let bad_id = extracted(&[claim("c0", "claim", &["m1"])]);
    for (second_response, outcome, rejections, marks) in [
        (
            bad_id.as_str(),
            LlmStepOutcome::Marked(LlmMarkReason::InvalidResponse),
            &[JsonInvalid, IdInvalid][..],
            1,
        ),
        (EMPTY_PLAN, LlmStepOutcome::Published, &[JsonInvalid][..], 0),
    ] {
        let db = TestDb::new();
        let scope = db.scope("scope");
        let memory = db.memory(scope, "pending");
        let key = TargetKey::of_group(memory.into());
        let generator = Fake::new(|call, _| {
            assert!(call < 2);
            Ok(reply(if call == 0 { "{}" } else { second_response }))
        });
        let policy = LlmPolicy {
            max_invalid: 2,
            ..LlmPolicy::default()
        };

        assert_eq!(
            db.run_llm_step(
                LlmWorkQuery::Plan,
                &[scope],
                &generator,
                &admit_all,
                &policy,
                &Cancel::new()
            )
            .unwrap(),
            ran(scope, key, 2, rejections, outcome)
        );
        assert_eq!(generator.calls.load(Relaxed), 2);
        assert_eq!(generator.preparations.load(Relaxed), 2);
        assert_eq!(db.count("llm_usage"), 2);
        assert_usage(&db, Stage::Plan, scope, key, 2, None);
        assert_eq!(db.count("llm_failure"), marks);
        if marks == 0 {
            assert_extracted(&db, &[memory]);
        } else {
            assert_extracted(&db, &[]);
        }
    }
}

#[test]
fn api_errors_record_failure_codes_and_leave_work_pending() {
    for (kind, reason) in [
        (ApiErrorKind::Authentication, "AUTHENTICATION_FAILED"),
        (ApiErrorKind::Connection, "CONNECTION_FAILED"),
        (ApiErrorKind::Timeout, "TIMEOUT"),
        (ApiErrorKind::InvalidResponse, "INVALID_RESPONSE"),
        (ApiErrorKind::HttpStatus(404), "MODEL_UNAVAILABLE"),
        (ApiErrorKind::HttpStatus(500), "HTTP_ERROR"),
        (ApiErrorKind::InputLimitMismatch, "UNKNOWN"),
    ] {
        let db = TestDb::new();
        let scope = db.scope("scope");
        let key = TargetKey::of_group(db.memory(scope, "pending").into());
        let error = ApiError { kind, usage: USAGE };
        let generator = Fake::new(|_, _| Err(error));
        let cancel = Cancel::new();
        let query = LlmWorkQuery::Plan;

        assert_eq!(
            db.run_llm_step(
                query,
                &[scope],
                &generator,
                &admit_all,
                &LlmPolicy::default(),
                &cancel
            )
            .unwrap(),
            ran(scope, key, 1, &[], LlmStepOutcome::ApiFailed(error))
        );
        assert_eq!(db.count("llm_usage"), 1);
        assert_usage(&db, Stage::Plan, scope, key, 1, Some(reason));
        assert_eq!(db.count("llm_failure"), 0);
        assert_eq!(
            db.list_llm_work(query, &[scope], 1, &cancel).unwrap().work[0].target_key,
            key
        );
    }
}

#[test]
fn short_input_distinguishes_rejected_work_from_provider_failure() {
    for status in [400, 413, 422] {
        for accepts_probe in [true, false] {
            let mut db = TestDb::new();
            let scope = db.scope("scope");
            let key = TargetKey::of_group(db.memory(scope, "original source").into());
            let original = ApiError {
                kind: ApiErrorKind::HttpStatus(status),
                usage: USAGE,
            };
            let generator = Fake::new(|call, _| match call {
                0 => Err(original),
                1 if accepts_probe => Ok(reply(EMPTY_PLAN)),
                1 => Err(ApiErrorKind::HttpStatus(413).into()),
                _ => panic!("a rejected input should be checked only once"),
            });
            let cancel = Cancel::new();
            let policy = LlmPolicy::default();
            let query = LlmWorkQuery::Plan;
            let step = db
                .run_llm_step(query, &[scope], &generator, &admit_all, &policy, &cancel)
                .unwrap();
            let expected = if accepts_probe {
                LlmStepOutcome::Marked(LlmMarkReason::InputRejected(status))
            } else {
                LlmStepOutcome::ApiFailed(original)
            };
            assert_eq!(step, ran(scope, key, 2, &[], expected), "HTTP {status}");
            let requests = generator.requests.into_inner().unwrap();
            let [original, probe] = requests.as_slice() else {
                panic!("expected the original and one short request");
            };
            assert!(original.input.contains("original source"));
            assert_eq!(
                probe,
                &LlmRequest {
                    input: "memnive".into(),
                    ..*original
                }
            );
            assert_eq!(db.count("llm_request"), 0);
            assert_eq!(db.count("llm_usage"), 2);
            assert_usage(&db, Stage::Plan, scope, key, 1, Some("HTTP_ERROR"));
            assert_extracted(&db, &[]);
            db.reopen();
            let summary = db.llm_failure_summary(Stage::Plan, scope, &cancel).unwrap();
            if accepts_probe {
                assert_usage(&db, Stage::Plan, scope, key, 1, None);
                assert_eq!(summary.count, 1);
                assert_eq!(summary.reason.as_deref(), Some("INPUT_REJECTED"));
                assert_eq!(
                    db.run_llm_step(
                        query,
                        &[scope],
                        &Fake::new(unexpected_call),
                        &admit_all,
                        &policy,
                        &cancel
                    )
                    .unwrap(),
                    LlmStep::Idle {
                        waiting_for_vectors: vec![]
                    }
                );
            } else {
                assert_eq!(summary.count, 0);
                assert_eq!(summary.reason, None);
                assert_eq!(
                    db.list_llm_work(query, &[scope], 1, &cancel).unwrap().work[0].target_key,
                    key
                );
            }
        }
    }
}

#[test]
fn refused_admission_before_the_probe_or_mark_leaves_the_input_pending() {
    for permitted_calls in [1, 2] {
        let db = TestDb::new();
        let scope = db.scope("scope");
        let key = TargetKey::of_group(db.memory(scope, "original").into());
        let cancel = Cancel::new();
        let generator = Fake::new(|call, _| match call {
            0 => Err(ApiErrorKind::HttpStatus(422).into()),
            1 => Ok(reply(EMPTY_PLAN)),
            _ => panic!("unexpected call after probe"),
        });
        let admissions = AtomicU32::new(0);
        let admit = |_| admissions.fetch_add(1, Relaxed) < permitted_calls;
        let query = LlmWorkQuery::Plan;
        let step = db
            .run_llm_step(
                query,
                &[scope],
                &generator,
                &admit,
                &LlmPolicy::default(),
                &cancel,
            )
            .unwrap();
        assert_eq!(
            step,
            ran_with(
                scope,
                key,
                permitted_calls,
                permitted_calls == 2,
                &[],
                LlmStepOutcome::NotAdmitted
            )
        );
        assert_eq!(db.count("llm_request"), 0);
        assert_eq!(db.count("llm_failure"), 0);
        assert_eq!(
            db.list_llm_work(query, &[scope], 1, &cancel).unwrap().work[0].target_key,
            key
        );
    }
}

#[test]
fn rebuilding_during_a_successful_probe_leaves_new_work_pending() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let group = db.memory(scope, "original").into();
    let key = TargetKey::of_group(group);
    let cancel = Cancel::new();
    let generator = Fake::new(|call, cancel| match call {
        0 => Err(ApiErrorKind::HttpStatus(400).into()),
        1 => {
            db.rebuild_conversation(scope, group, cancel).unwrap();
            Ok(reply(EMPTY_PLAN))
        }
        _ => panic!("unexpected call after probe"),
    });
    let query = LlmWorkQuery::Plan;
    let step = db
        .run_llm_step(
            query,
            &[scope],
            &generator,
            &admit_all,
            &LlmPolicy::default(),
            &cancel,
        )
        .unwrap();
    assert_eq!(step, ran(scope, key, 2, &[], LlmStepOutcome::Stale));
    assert_eq!(db.count("llm_failure"), 0);
    assert_eq!(
        db.list_llm_work(query, &[scope], 1, &cancel).unwrap().work[0].target_key,
        key
    );
}

#[test]
fn cancellation_before_generation_writes_nothing() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let _ = db.memory(scope, "pending");
    let generator = Fake::new(unexpected_call);
    let cancel = Cancel::new();
    cancel.cancel();

    assert!(matches!(
        db.run_llm_step(
            LlmWorkQuery::Plan,
            &[scope],
            &generator,
            &admit_all,
            &LlmPolicy::default(),
            &cancel
        ),
        Err(Error::Cancelled)
    ));
    assert_eq!(db.count("llm_usage"), 0);
    assert_eq!(db.count("llm_failure"), 0);
    assert_extracted(&db, &[]);
}

#[test]
fn cancellation_returned_by_the_generator_writes_nothing() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let _ = db.memory(scope, "pending");
    let generator = Fake::new(|_, _| {
        Err(ApiError {
            kind: ApiErrorKind::Cancelled,
            usage: USAGE,
        })
    });

    assert!(matches!(
        db.run_llm_step(
            LlmWorkQuery::Plan,
            &[scope],
            &generator,
            &admit_all,
            &LlmPolicy::default(),
            &Cancel::new()
        ),
        Err(Error::Cancelled)
    ));
    assert_eq!(generator.calls.load(Relaxed), 1);
    assert_eq!(db.count("llm_usage"), 0);
    assert_eq!(db.count("llm_failure"), 0);
    assert_extracted(&db, &[]);
}

#[test]
fn a_reply_returned_after_cancellation_still_records_usage_and_saves() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let memory = db.memory(scope, "pending");
    let key = TargetKey::of_group(memory.into());
    let generator = Fake::new(|_, cancel| {
        cancel.cancel();
        Ok(reply(EMPTY_PLAN))
    });
    let cancel = Cancel::new();

    assert_eq!(
        db.run_llm_step(
            LlmWorkQuery::Plan,
            &[scope],
            &generator,
            &admit_all,
            &LlmPolicy::default(),
            &cancel
        )
        .unwrap(),
        ran(scope, key, 1, &[], LlmStepOutcome::Published)
    );
    assert!(cancel.is_cancelled());
    assert_eq!(db.count("llm_usage"), 1);
    assert_usage(&db, Stage::Plan, scope, key, 1, None);
    assert_extracted(&db, &[memory]);
}

#[test]
fn forgetting_during_admission_prevents_generation() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let memory = db.memory(scope, "pending");
    let generator = Fake::new(|_, _| Ok(reply(EMPTY_PLAN)));
    let cancel = Cancel::new();
    let result = db
        .run_llm_step(
            LlmWorkQuery::Plan,
            &[scope],
            &generator,
            &|_| {
                db.forget(scope, &[memory], &cancel).unwrap();
                true
            },
            &LlmPolicy::default(),
            &cancel,
        )
        .unwrap();
    assert_eq!(generator.calls.load(Relaxed), 0);
    assert_eq!(
        result,
        ran(
            scope,
            TargetKey::of_group(memory.into()),
            0,
            &[],
            LlmStepOutcome::Stale
        )
    );
    assert_eq!(db.count("llm_usage"), 0);
}

#[test]
fn expiry_during_admission_blocks_both_generation_and_the_probe() {
    for expires_before in [0, 1] {
        let db = TestDb::new();
        let scope = db.scope("scope");
        let memory = db.memory(scope, "pending");
        let cancel = Cancel::new();
        let generator = Fake::new(|_, _| Err(ApiErrorKind::HttpStatus(413).into()));
        let result = db
            .run_llm_step(
                LlmWorkQuery::Plan,
                &[scope],
                &generator,
                &|_| {
                    if generator.calls.load(Relaxed) == expires_before {
                        db.write(&cancel, |w| {
                            w.execute("UPDATE llm_request SET expires_at=created_at", [])?;
                            Ok(())
                        })
                        .unwrap();
                    }
                    true
                },
                &LlmPolicy::default(),
                &cancel,
            )
            .unwrap();
        assert_eq!(generator.calls.load(Relaxed), expires_before);
        assert_eq!(
            result,
            ran_with(
                scope,
                TargetKey::of_group(memory.into()),
                expires_before,
                false,
                &[],
                LlmStepOutcome::Stale
            )
        );
        assert_eq!(db.count("llm_failure"), 0);
    }
}

#[test]
fn stale_reply_records_usage_and_leaves_the_next_unit_for_another_step() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let memory = db.memory(scope, "pending");
    let key = TargetKey::of_group(memory.into());
    let generator = Fake::new(|call, cancel| {
        assert_eq!(call, 0);
        db.forget(scope, &[memory], cancel).unwrap();
        let _ = db.memory(scope, "next unit");
        Ok(reply(EMPTY_PLAN))
    });

    assert_eq!(
        db.run_llm_step(
            LlmWorkQuery::Plan,
            &[scope],
            &generator,
            &admit_all,
            &LlmPolicy::default(),
            &Cancel::new(),
        )
        .unwrap(),
        ran(scope, key, 1, &[], LlmStepOutcome::Stale)
    );
    assert_eq!(generator.calls.load(Relaxed), 1);
    assert_eq!(db.count("llm_usage"), 1);
    assert_usage(&db, Stage::Plan, scope, key, 1, None);
    assert_extracted(&db, &[]);
}

#[test]
fn validates_policy_even_without_work() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let generator = Fake::new(unexpected_call);
    let default = LlmPolicy::default();
    assert_eq!(
        default,
        LlmPolicy {
            max_invalid: 3,
            plan_quiet_ms: 0
        }
    );
    for (policy, field) in [
        (
            LlmPolicy {
                max_invalid: 0,
                ..default
            },
            "max_invalid",
        ),
        (
            LlmPolicy {
                plan_quiet_ms: -1,
                ..default
            },
            "plan_quiet_ms",
        ),
    ] {
        assert!(matches!(
            db.run_llm_step(LlmWorkQuery::Plan, &[scope], &generator, &admit_all, &policy, &Cancel::new()),
            Err(Error::Invalid(Invalid { field: actual, reason: InvalidReason::OutOfRange }))
                if actual == field
        ));
    }
    assert_eq!(db.count("llm_usage"), 0);
}

struct BadIds;

impl Generator for BadIds {
    fn provider_id(&self) -> &str {
        "bad\0provider"
    }

    fn model_id(&self) -> &str {
        MODEL_ID
    }

    fn input_limit_bytes(&self, _: Stage) -> u32 {
        LIMIT
    }

    fn generator_id(&self, _: Stage) -> GeneratorId {
        GeneratorId::from_bytes([0; 32])
    }

    fn generate(&self, _: &LlmRequest, _: &Cancel) -> Result<Reply, ApiError> {
        panic!("a paid call must not be made with IDs the usage record refuses");
    }
}

#[test]
fn generator_ids_are_validated_before_any_call() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let _ = db.memory(scope, "pending");

    assert!(matches!(
        db.run_llm_step(
            LlmWorkQuery::Plan,
            &[scope],
            &BadIds,
            &admit_all,
            &LlmPolicy::default(),
            &Cancel::new()
        ),
        Err(Error::Invalid(Invalid {
            field: "provider_id",
            reason: InvalidReason::ContainsNul
        }))
    ));
    assert_eq!(db.count("llm_usage"), 0);
}

#[test]
fn a_scope_deleted_during_the_call_is_stale_work() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let key = TargetKey::of_group(db.memory(scope, "pending").into());
    let generator = Fake::new(|_, cancel| {
        db.delete_scope(scope, cancel).unwrap();
        Ok(reply(EMPTY_PLAN))
    });

    assert_eq!(
        db.run_llm_step(
            LlmWorkQuery::Plan,
            &[scope],
            &generator,
            &admit_all,
            &LlmPolicy::default(),
            &Cancel::new()
        )
        .unwrap(),
        ran(scope, key, 1, &[], LlmStepOutcome::Stale)
    );
}

/// Runs a hook as `run_llm_step` is about to prepare, and always replies invalid.
struct BeforePreparing<H> {
    preparations: AtomicU32,
    hook: H,
}

impl<H: Fn(u32) + Send + Sync> Generator for BeforePreparing<H> {
    fn provider_id(&self) -> &str {
        PROVIDER_ID
    }

    fn model_id(&self) -> &str {
        MODEL_ID
    }

    fn input_limit_bytes(&self, _: Stage) -> u32 {
        (self.hook)(self.preparations.fetch_add(1, Relaxed));
        LIMIT
    }

    fn generator_id(&self, _: Stage) -> GeneratorId {
        GeneratorId::from_bytes([0; 32])
    }

    fn generate(&self, _: &LlmRequest, _: &Cancel) -> Result<Reply, ApiError> {
        Ok(reply("{}"))
    }
}

#[test]
fn a_rebuilt_round_starts_with_a_fresh_invalid_count() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let said = crate::testing::TestMemory {
        conversation_id: Some(crate::ConversationId::random()),
        ..crate::testing::TestMemory::new(scope, "The first remark.")
    };
    let key = TargetKey::of_group(db.group_of(db.memory_with(&said)));
    let query = LlmWorkQuery::Plan;
    let cancel = Cancel::new();
    // A Memory joins the conversation after the first invalid reply is refused
    // and before the input is prepared again, so the second input differs.
    let generator = BeforePreparing {
        preparations: AtomicU32::new(0),
        hook: |preparation| {
            if preparation == 1 {
                db.rebuild_conversation(
                    scope,
                    said.conversation_id.unwrap().into(),
                    &Cancel::new(),
                )
                .unwrap();
                let _ = db.memory_with(&crate::testing::TestMemory {
                    body: "A later remark.",
                    ..said.clone()
                });
            }
        },
    };
    let policy = LlmPolicy {
        max_invalid: 2,
        ..LlmPolicy::default()
    };

    assert_eq!(
        db.run_llm_step(query, &[scope], &generator, &admit_all, &policy, &cancel)
            .unwrap(),
        ran(scope, key, 1, &[JsonInvalid], LlmStepOutcome::Stale)
    );
    assert_eq!(
        db.list_llm_work(query, &[scope], 1, &cancel).unwrap().work[0].target_key,
        key,
        "the changed work stays pending without a failure mark"
    );
}

#[test]
fn saves_elsewhere_do_not_reset_the_invalid_count_of_a_first_plan() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let other = db.scope("other");
    let key = TargetKey::of_group(db.memory(scope, "pending").into());
    // A save in another Scope moves the database-wide Memory row the first
    // plan ticket carries, but not this target's input.
    let generator = BeforePreparing {
        preparations: AtomicU32::new(0),
        hook: |preparation| {
            if preparation == 1 {
                let _ = db.memory(other, "unrelated");
            }
        },
    };
    let policy = LlmPolicy {
        max_invalid: 2,
        ..LlmPolicy::default()
    };

    assert_eq!(
        db.run_llm_step(
            LlmWorkQuery::Plan,
            &[scope],
            &generator,
            &admit_all,
            &policy,
            &Cancel::new()
        )
        .unwrap(),
        ran(
            scope,
            key,
            2,
            &[JsonInvalid, JsonInvalid],
            LlmStepOutcome::Marked(LlmMarkReason::InvalidResponse)
        )
    );
}

#[test]
fn a_target_marked_by_another_caller_is_not_called_again() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let key = TargetKey::of_group(db.memory(scope, "pending").into());
    let request = crate::LlmInputRequest {
        query: LlmWorkQuery::Plan,
        scope_id: scope,
        target_key: key,
        input_limit_bytes: LIMIT,
    };
    let generator = BeforePreparing {
        preparations: AtomicU32::new(0),
        hook: |preparation| {
            if preparation == 1 {
                let cancel = Cancel::new();
                let prepared = db.prepare_llm_input(&request, &cancel).unwrap().unwrap();
                assert!(db.mark_llm_failed(&prepared.ticket, &cancel).unwrap());
            }
        },
    };
    let policy = LlmPolicy {
        max_invalid: 3,
        ..LlmPolicy::default()
    };

    assert_eq!(
        db.run_llm_step(
            LlmWorkQuery::Plan,
            &[scope],
            &generator,
            &admit_all,
            &policy,
            &Cancel::new()
        )
        .unwrap(),
        ran(scope, key, 1, &[JsonInvalid], LlmStepOutcome::Stale)
    );
    assert_eq!(db.count("llm_usage"), 1);
}

#[test]
fn a_refused_admission_makes_no_call_and_leaves_the_work_pending() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let key = TargetKey::of_group(db.memory(scope, "pending").into());
    let generator = Fake::new(unexpected_call);
    let cancel = Cancel::new();

    assert_eq!(
        db.run_llm_step(
            LlmWorkQuery::Plan,
            &[scope],
            &generator,
            &|_| false,
            &LlmPolicy::default(),
            &cancel
        )
        .unwrap(),
        ran(scope, key, 0, &[], LlmStepOutcome::NotAdmitted)
    );
    assert_eq!(db.count("llm_usage"), 0);
    assert_eq!(db.count("llm_failure"), 0);
    assert_eq!(
        db.list_llm_work(LlmWorkQuery::Plan, &[scope], 1, &cancel)
            .unwrap()
            .work[0]
            .target_key,
        key
    );
}

#[test]
fn admission_is_checked_again_before_each_retry() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let key = TargetKey::of_group(db.memory(scope, "pending").into());
    let generator = Fake::new(|call, _| {
        assert_eq!(
            call, 0,
            "the retry must not be sent once admission is refused"
        );
        Ok(reply("{}"))
    });
    let admissions = AtomicU32::new(0);
    // Admits the first call only, as if the Scope's permission were revoked
    // while it ran.
    let admit = |_| admissions.fetch_add(1, Relaxed) == 0;

    assert_eq!(
        db.run_llm_step(
            LlmWorkQuery::Plan,
            &[scope],
            &generator,
            &admit,
            &LlmPolicy::default(),
            &Cancel::new()
        )
        .unwrap(),
        ran(scope, key, 1, &[JsonInvalid], LlmStepOutcome::NotAdmitted)
    );
    assert_eq!(admissions.load(Relaxed), 2);
    assert_usage(&db, Stage::Plan, scope, key, 1, None);
    assert_eq!(db.count("llm_failure"), 0);
}

#[test]
fn admission_is_asked_for_the_scope_of_the_selected_work() {
    let db = TestDb::new();
    let empty = db.scope("empty");
    let busy = db.scope("busy");
    let key = TargetKey::of_group(db.memory(busy, "pending").into());
    let generator = Fake::new(|_, _| Ok(reply(EMPTY_PLAN)));
    let asked = std::sync::Mutex::new(Vec::new());
    let admit = |scope| {
        asked.lock().unwrap().push(scope);
        true
    };

    assert_eq!(
        db.run_llm_step(
            LlmWorkQuery::Plan,
            &[empty, busy],
            &generator,
            &admit,
            &LlmPolicy::default(),
            &Cancel::new()
        )
        .unwrap(),
        ran(busy, key, 1, &[], LlmStepOutcome::Published)
    );
    assert_eq!(*asked.lock().unwrap(), [busy]);
}

#[test]
fn a_refused_generator_does_not_mark_an_oversized_input() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let key = TargetKey::of_group(db.memory(scope, "pending").into());
    let generator = Fake {
        limit: 1,
        ..Fake::new(unexpected_call)
    };

    assert_eq!(
        db.run_llm_step(
            LlmWorkQuery::Plan,
            &[scope],
            &generator,
            &|_| false,
            &LlmPolicy::default(),
            &Cancel::new(),
        )
        .unwrap(),
        ran(scope, key, 0, &[], LlmStepOutcome::NotAdmitted)
    );
    assert_eq!(db.count("llm_failure"), 0);
}

#[test]
fn an_api_failure_in_a_scope_deleted_during_the_call_is_stale_work() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let key = TargetKey::of_group(db.memory(scope, "pending").into());
    let generator = Fake::new(|_, cancel| {
        db.delete_scope(scope, cancel).unwrap();
        Err(ApiError {
            kind: ApiErrorKind::Timeout,
            usage: USAGE,
        })
    });

    assert_eq!(
        db.run_llm_step(
            LlmWorkQuery::Plan,
            &[scope],
            &generator,
            &admit_all,
            &LlmPolicy::default(),
            &Cancel::new()
        )
        .unwrap(),
        ran_with(scope, key, 1, false, &[], LlmStepOutcome::Stale)
    );
}

#[test]
fn a_refused_generator_does_not_mark_its_last_invalid_reply() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let key = TargetKey::of_group(db.memory(scope, "pending").into());
    let generator = Fake::new(|_, _| Ok(reply("{}")));
    let admissions = AtomicU32::new(0);
    // Both calls are admitted; the generator is switched before the mark.
    let admit = |_| admissions.fetch_add(1, Relaxed) < 2;
    let policy = LlmPolicy {
        max_invalid: 2,
        ..LlmPolicy::default()
    };

    assert_eq!(
        db.run_llm_step(
            LlmWorkQuery::Plan,
            &[scope],
            &generator,
            &admit,
            &policy,
            &Cancel::new()
        )
        .unwrap(),
        ran(scope, key, 2, &[JsonInvalid], LlmStepOutcome::NotAdmitted)
    );
    assert_usage(&db, Stage::Plan, scope, key, 2, None);
    assert_eq!(db.count("llm_failure"), 0);
    assert_eq!(db.query_i64("SELECT failures FROM llm_retry_count"), 1);
    assert_eq!(db.count("llm_request"), 0);
}

/// Fits the first preparation only, and always replies invalid.
struct ShrinkingLimit {
    preparations: AtomicU32,
}

impl Generator for ShrinkingLimit {
    fn provider_id(&self) -> &str {
        PROVIDER_ID
    }

    fn model_id(&self) -> &str {
        MODEL_ID
    }

    fn input_limit_bytes(&self, _: Stage) -> u32 {
        if self.preparations.fetch_add(1, Relaxed) == 0 {
            LIMIT
        } else {
            1
        }
    }

    fn generator_id(&self, _: Stage) -> GeneratorId {
        GeneratorId::from_bytes([0; 32])
    }

    fn generate(&self, _: &LlmRequest, _: &Cancel) -> Result<Reply, ApiError> {
        Ok(reply("{}"))
    }
}

#[test]
fn a_retry_that_no_longer_fits_is_other_work_and_is_not_marked() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let key = TargetKey::of_group(db.memory(scope, "pending").into());
    let generator = ShrinkingLimit {
        preparations: AtomicU32::new(0),
    };

    assert_eq!(
        db.run_llm_step(
            LlmWorkQuery::Plan,
            &[scope],
            &generator,
            &admit_all,
            &LlmPolicy::default(),
            &Cancel::new()
        )
        .unwrap(),
        ran(scope, key, 1, &[JsonInvalid], LlmStepOutcome::Stale)
    );
    assert_eq!(db.count("llm_failure"), 0);
}

#[test]
fn a_persisted_invalid_attempt_requires_admission_before_the_final_mark() {
    let db = TestDb::new();
    let scope = db.scope("retry");
    let cancel = Cancel::new();
    let key = TargetKey::of_group(db.memory(scope, "pending").into());
    let generator = Fake::new(|_, _| Ok(reply("{}")));
    let work = db
        .lease_llm_requests(
            &crate::LeaseLlmRequests {
                query: LlmWorkQuery::Plan,
                scope_ids: &[scope],
                batch: true,
                input_limit_bytes: LIMIT,
                generator_id: generator.generator_id(Stage::Plan),
                limit: 1,
                ttl_ms: 60000,
                plan_ready_before: None,
                contents_kind: crate::ContentsWorkKind::All,
            },
            &cancel,
        )
        .unwrap()
        .requests;
    db.fail_llm_request(work[0].request_id, Some(2), &cancel)
        .unwrap();
    let admissions = AtomicU32::new(0);
    let outcome = db
        .run_llm_step(
            LlmWorkQuery::Plan,
            &[scope],
            &generator,
            &|_| admissions.fetch_add(1, Relaxed) == 0,
            &LlmPolicy {
                max_invalid: 2,
                ..LlmPolicy::default()
            },
            &cancel,
        )
        .unwrap();
    assert_eq!(
        outcome,
        ran(scope, key, 1, &[], LlmStepOutcome::NotAdmitted)
    );
    assert_eq!(db.count("llm_failure"), 0);
    assert_eq!(db.query_i64("SELECT failures FROM llm_retry_count"), 1);
}

#[test]
fn rebuilding_during_final_admission_leaves_the_new_round_pending() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let group = db.memory(scope, "pending").into();
    let key = TargetKey::of_group(group);
    let generator = Fake::new(|_, _| Ok(reply("{}")));
    let cancel = Cancel::new();
    let admissions = AtomicU32::new(0);
    let admit = |_| {
        if admissions.fetch_add(1, Relaxed) == 1 {
            db.rebuild_conversation(scope, group, &cancel).unwrap();
        }
        true
    };
    let policy = LlmPolicy {
        max_invalid: 1,
        ..LlmPolicy::default()
    };
    assert_eq!(
        db.run_llm_step(
            LlmWorkQuery::Plan,
            &[scope],
            &generator,
            &admit,
            &policy,
            &cancel
        )
        .unwrap(),
        ran(scope, key, 1, &[], LlmStepOutcome::Stale)
    );
    assert_eq!(admissions.load(Relaxed), 2);
    assert_eq!(db.count("llm_failure"), 0);
    assert_eq!(db.count("llm_retry_count"), 0);
    assert_usage(&db, Stage::Plan, scope, key, 1, None);
}

#[test]
fn mismatched_generator_keeps_usage_and_releases_work_without_saving() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let key = TargetKey::of_group(db.memory(scope, "pending").into());
    let cancel = Cancel::new();
    let generator = Fake::new(|_, _| {
        Ok(Reply {
            generator_id: GeneratorId::from_bytes([2; 32]),
            ..reply(EMPTY_PLAN)
        })
    });
    let result = db
        .run_llm_step(
            LlmWorkQuery::Plan,
            &[scope],
            &generator,
            &admit_all,
            &LlmPolicy::default(),
            &cancel,
        )
        .unwrap();
    assert_eq!(
        result,
        ran_with(
            scope,
            key,
            1,
            true,
            &[],
            LlmStepOutcome::ApiFailed(ApiError {
                kind: ApiErrorKind::InvalidResponse,
                usage: USAGE,
            })
        )
    );
    assert_usage(&db, Stage::Plan, scope, key, 1, None);
    assert_eq!(db.count("extraction_origin"), 0);
    assert_eq!(db.count("llm_retry_count"), 0);
    assert_eq!(db.count("llm_failure"), 0);
    let good = Fake::new(|_, _| Ok(reply(EMPTY_PLAN)));
    assert_eq!(
        db.run_llm_step(
            LlmWorkQuery::Plan,
            &[scope],
            &good,
            &admit_all,
            &LlmPolicy::default(),
            &cancel
        )
        .unwrap(),
        ran(scope, key, 1, &[], LlmStepOutcome::Published)
    );
}

#[test]
fn cancellation_during_admission_releases_work_without_marking_it() {
    for limit in [1, LIMIT] {
        let db = TestDb::new();
        let scope = db.scope("scope");
        let _memory = db.memory(scope, "pending");
        let generator = Fake {
            limit,
            ..Fake::new(unexpected_call)
        };
        let cancel = Cancel::new();
        let result = db.run_llm_step(
            LlmWorkQuery::Plan,
            &[scope],
            &generator,
            &|_| {
                cancel.cancel();
                true
            },
            &LlmPolicy::default(),
            &cancel,
        );
        assert!(matches!(result, Err(Error::Cancelled)));
        assert_eq!(db.count("llm_request"), 0);
        assert_eq!(db.count("llm_failure"), 0);
        assert_eq!(db.count("llm_usage"), 0);
    }
}

#[test]
fn clearing_zero_failure_marks_resets_below_threshold_retries() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let _memory = db.memory(scope, "pending");
    let generator = Fake::new(|_, _| Ok(reply("{}")));
    let admissions = AtomicU32::new(0);
    let cancel = Cancel::new();
    db.run_llm_step(
        LlmWorkQuery::Plan,
        &[scope],
        &generator,
        &|_| admissions.fetch_add(1, Relaxed) == 0,
        &LlmPolicy::default(),
        &cancel,
    )
    .unwrap();
    assert_eq!(db.query_i64("SELECT failures FROM llm_retry_count"), 1);
    assert_eq!(
        db.clear_llm_failures(Stage::Plan, scope, &cancel).unwrap(),
        0
    );
    assert_eq!(db.count("llm_retry_count"), 0);
}
