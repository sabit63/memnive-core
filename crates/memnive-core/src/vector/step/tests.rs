use std::cell::Cell;
use std::sync::Mutex;

use super::*;
use crate::testing::TestDb;
use crate::vector::tests::{subjects, target};

type Reply = std::result::Result<Vec<Vec<f32>>, ApiError>;

fn embedder(reply: impl Fn(&[&str], &Cancel) -> Reply + Send + Sync) -> impl Embedder {
    struct Fake<F>(F);
    impl<F: Fn(&[&str], &Cancel) -> Reply + Send + Sync> Embedder for Fake<F> {
        fn target(&self) -> VectorTarget {
            target(1)
        }

        fn embed(&self, texts: &[&str], cancel: &Cancel) -> Reply {
            (self.0)(texts, cancel)
        }
    }
    Fake(reply)
}

fn good(texts: &[&str], _: &Cancel) -> Reply {
    Ok(vec![vec![1.0, 0.0]; texts.len()])
}

fn ran(step: VectorStep) -> VectorStepReport {
    let VectorStep::Ran(report) = step else {
        panic!("expected a Vector step to run");
    };
    report
}

fn saved(count: u32) -> VectorStepOutcome {
    VectorStepOutcome::Saved {
        saved: count,
        marked: Vec::new(),
    }
}

#[test]
fn selects_kind_before_scope_and_preserves_the_given_scope_order() {
    let db = TestDb::new();
    let first = db.scope("first");
    let second = db.scope("second");
    for scope in [second, first] {
        subjects(&db, scope, ["text"; 4]);
    }
    for subject in [
        VectorSubject::Memory,
        VectorSubject::Claim,
        VectorSubject::EntityName,
        VectorSubject::EntityDescription,
    ] {
        for scope_id in [first, second] {
            let step = db
                .run_vector_step(
                    &[first, second],
                    &embedder(good),
                    &|scope| scope == scope_id,
                    &VectorPolicy::default(),
                    &Cancel::new(),
                )
                .unwrap();
            assert_eq!(
                ran(step),
                VectorStepReport {
                    scope_id,
                    subject,
                    calls: 1,
                    outcome: saved(1)
                }
            );
        }
    }
}

#[test]
fn packs_a_prefix_and_splits_only_the_calls_for_an_oversized_record() {
    let db = TestDb::new();
    let scope = db.scope("p");
    for text in ["one", "two", "abcdefghijkl", "end"] {
        let _ = db.memory(scope, text);
    }
    let calls = Mutex::new(Vec::new());
    let fake = embedder(|texts, cancel| {
        calls
            .lock()
            .unwrap()
            .push(texts.iter().map(ToString::to_string).collect::<Vec<_>>());
        good(texts, cancel)
    });
    let policy = VectorPolicy {
        texts_per_call: 2,
        ..Default::default()
    };
    let run = || {
        ran(db
            .run_vector_step(&[scope], &fake, &|_| true, &policy, &Cancel::new())
            .unwrap())
    };
    for (expected_calls, records, chunks) in [(1, 2, 2), (2, 1, 5), (1, 1, 6)] {
        let report = run();
        assert_eq!(
            (report.calls, report.outcome),
            (expected_calls, saved(records))
        );
        assert_eq!(db.count("memory_vector"), chunks);
    }
    assert_eq!(
        *calls.lock().unwrap(),
        [
            vec!["one", "two"],
            vec!["abcd", "efgh"],
            vec!["ijkl"],
            vec!["end"]
        ]
    );
}

#[test]
fn checks_admission_before_each_call_and_never_partially_saves() {
    let db = TestDb::new();
    let scope = db.scope("p");
    let _ = db.memory(scope, "abcdefgh");
    let policy = VectorPolicy {
        texts_per_call: 1,
        ..Default::default()
    };
    for allowed in [0, 1] {
        let checks = Cell::new(0);
        let calls = Mutex::new(0);
        let fake = embedder(|texts, cancel| {
            *calls.lock().unwrap() += 1;
            good(texts, cancel)
        });
        let report = ran(db
            .run_vector_step(
                &[scope],
                &fake,
                &|s| {
                    assert_eq!(s, scope);
                    checks.set(checks.get() + 1);
                    checks.get() <= allowed
                },
                &policy,
                &Cancel::new(),
            )
            .unwrap());
        assert_eq!(report.outcome, VectorStepOutcome::NotAdmitted);
        assert_eq!(
            (report.calls, *calls.lock().unwrap(), checks.get()),
            (allowed, allowed, allowed + 1)
        );
        assert_eq!(db.count("vector_target"), 0);
    }
}

#[test]
fn provider_and_shape_errors_leave_the_batch_pending() {
    let db = TestDb::new();
    let scope = db.scope("p");
    let _ = db.memory(scope, "a");
    let _ = db.memory(scope, "b");
    for (reply, kind) in [
        (Err(ApiErrorKind::Timeout.into()), ApiErrorKind::Timeout),
        (Ok(vec![vec![1.0, 0.0]]), ApiErrorKind::InvalidResponse),
        (
            Ok(vec![vec![0.0, 1.0], vec![1.0]]),
            ApiErrorKind::InvalidResponse,
        ),
    ] {
        let report = ran(db
            .run_vector_step(
                &[scope],
                &embedder(|_, _| reply.clone()),
                &|_| true,
                &VectorPolicy::default(),
                &Cancel::new(),
            )
            .unwrap());
        assert_eq!(report.calls, 1);
        assert_eq!(report.outcome, VectorStepOutcome::ApiFailed(kind.into()));
        assert_eq!(db.count("vector_target"), 0);
        assert_eq!(
            db.count_missing_vectors(
                &target(1),
                VectorSubject::Memory,
                &[scope],
                10,
                &Cancel::new()
            )
            .unwrap(),
            2
        );
    }
}

#[test]
fn marks_only_non_comparable_records_and_saves_healthy_neighbors() {
    let db = TestDb::new();
    let scope = db.scope("p");
    let nan = db.memory(scope, "abcdefgh");
    let zero = db.memory(scope, "zero");
    let _ = db.memory(scope, "good");
    let fake = embedder(|texts, _| {
        Ok(texts
            .iter()
            .map(|&text| match text {
                "efgh" => vec![f32::NAN, 1.0],
                "zero" => vec![0.0, 0.0],
                _ => vec![1.0, 0.0],
            })
            .collect())
    });
    let run = || {
        db.run_vector_step(
            &[scope],
            &fake,
            &|_| true,
            &VectorPolicy::default(),
            &Cancel::new(),
        )
        .unwrap()
    };
    assert_eq!(
        ran(run()).outcome,
        VectorStepOutcome::Saved {
            saved: 1,
            marked: vec![VectorSubjectId::Memory(nan), VectorSubjectId::Memory(zero)]
        }
    );
    assert_eq!(run(), VectorStep::Idle);
    assert_eq!(db.count("memory_vector"), 1);
    assert_eq!(
        db.clear_vector_failures(target(1).id, &Cancel::new())
            .unwrap(),
        2
    );
}

#[test]
fn deletion_during_embedding_prevents_registration_and_marks() {
    let db = TestDb::new();
    let scope = db.scope("p");
    let old = db.memory(scope, "old");
    db.vector(&target(1), VectorSubjectId::Memory(old), &[1.0, 0.0]);
    let _ = db.memory(scope, "new");
    let fake = embedder(|_, cancel| {
        assert_eq!(db.delete_vectors(target(1).id, cancel).unwrap(), 1);
        Ok(vec![vec![0.0; 2]])
    });
    let report = ran(db
        .run_vector_step(
            &[scope],
            &fake,
            &|_| true,
            &VectorPolicy::default(),
            &Cancel::new(),
        )
        .unwrap());
    assert_eq!(report.outcome, VectorStepOutcome::Stale);
    assert_eq!(db.count("vector_target"), 0);
}

#[test]
fn deletion_after_preparation_is_checked_in_the_write_transaction() {
    let db = TestDb::new();
    let scope = db.scope("p");
    let _ = db.memory(scope, "new");
    db.before_vector_write(|core| {
        assert_eq!(
            core.delete_vectors(target(1).id, &Cancel::new()).unwrap(),
            0
        );
    });
    let report = ran(db
        .run_vector_step(
            &[scope],
            &embedder(good),
            &|_| true,
            &VectorPolicy::default(),
            &Cancel::new(),
        )
        .unwrap());
    assert_eq!(report.outcome, VectorStepOutcome::Stale);
    assert_eq!(db.count("vector_target"), 0);
}

#[test]
fn forgotten_and_already_saved_records_do_not_count_as_saved_or_marked() {
    let db = TestDb::new();
    let scope = db.scope("p");
    let gone = db.memory(scope, "gone");
    let done = db.memory(scope, "done");
    let _ = db.memory(scope, "ok");
    let fake = embedder(|texts, cancel| {
        db.forget(scope, &[gone], cancel).unwrap();
        db.vector(&target(1), VectorSubjectId::Memory(done), &[0.0, 1.0]);
        good(texts, cancel)
    });
    let report = ran(db
        .run_vector_step(
            &[scope],
            &fake,
            &|_| true,
            &VectorPolicy::default(),
            &Cancel::new(),
        )
        .unwrap());
    assert_eq!(report.outcome, saved(1));
    assert_eq!(db.count("memory_vector"), 2);
}

#[test]
fn cancellation_stops_calls_but_preserves_a_completed_response() {
    let db = TestDb::new();
    let scope = db.scope("p");
    let _ = db.memory(scope, "stop");
    let policy = VectorPolicy::default();
    let cancel = Cancel::new();
    let stopped = embedder(|_, _| Err(ApiErrorKind::Cancelled.into()));
    assert!(matches!(
        db.run_vector_step(&[scope], &stopped, &|_| true, &policy, &cancel),
        Err(Error::Cancelled)
    ));
    assert_eq!(db.count("vector_target"), 0);
    let completed = embedder(|texts, cancel| {
        cancel.cancel();
        good(texts, cancel)
    });
    assert_eq!(
        ran(db
            .run_vector_step(&[scope], &completed, &|_| true, &policy, &cancel)
            .unwrap())
        .outcome,
        saved(1)
    );
    assert_eq!(db.count("memory_vector"), 1);
}

#[test]
fn idle_for_empty_scopes_or_no_work_and_validates_policy_before_calling() {
    let db = TestDb::new();
    let scope = db.scope("p");
    let fake = embedder(|_, _| panic!("no work to send"));
    let run = |scopes: &[ScopeId], policy: VectorPolicy| {
        db.run_vector_step(
            scopes,
            &fake,
            &|_| panic!("no work to admit"),
            &policy,
            &Cancel::new(),
        )
    };
    assert_eq!(
        run(&[scope], VectorPolicy::default()).unwrap(),
        VectorStep::Idle
    );
    let _ = db.memory(scope, "work");
    assert_eq!(run(&[], VectorPolicy::default()).unwrap(), VectorStep::Idle);
    for texts_per_call in [0, 65] {
        assert!(matches!(
            run(
                &[scope],
                VectorPolicy {
                    texts_per_call,
                    ..Default::default()
                }
            ),
            Err(Error::Invalid(Invalid {
                field: "texts_per_call",
                ..
            }))
        ));
    }
    for floor in [-0.01, 1.01, f64::NAN] {
        assert!(matches!(
            run(
                &[scope],
                VectorPolicy {
                    entity_min_similarity: Some(floor),
                    ..Default::default()
                }
            ),
            Err(Error::Invalid(Invalid {
                field: "entity_min_similarity",
                ..
            }))
        ));
    }
}
