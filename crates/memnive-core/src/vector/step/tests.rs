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

fn reject_text(texts: &[&str], cancel: &Cancel, rejected: &str, status: u16) -> Reply {
    if texts.contains(&rejected) {
        Err(ApiErrorKind::HttpStatus(status).into())
    } else {
        good(texts, cancel)
    }
}

fn assert_nothing_stored(db: &TestDb) {
    assert_eq!(db.count("memory_vector"), 0);
    assert_eq!(db.count("vector_failure"), 0);
    assert_eq!(db.count("vector_target"), 0);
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
fn vector_failure_summary_survives_reopen_and_separates_scope_subject_and_target() {
    use crate::WorkFailureSummary;

    let mut db = TestDb::new();
    let scope = db.scope("project");
    let other = db.scope("other");
    let cancel = Cancel::new();
    let records = subjects(&db, scope, ["bad", "zero", "zero", "bad"]);
    let _ = db.memory(scope, "zero");
    let _ = db.memory(scope, "zero");
    let _ = db.memory(other, "bad");
    let fake = embedder(|texts, _| {
        if texts.contains(&"bad") {
            return Err(ApiErrorKind::HttpStatus(400).into());
        }
        Ok(texts
            .iter()
            .map(|&text| {
                if text == "zero" {
                    vec![0.0; 2]
                } else {
                    vec![1.0; 2]
                }
            })
            .collect())
    });
    for _ in 0..5 {
        ran(db
            .run_vector_step(
                &[scope, other],
                &fake,
                &|_, _| true,
                &VectorPolicy::default(),
                &cancel,
            )
            .unwrap());
    }
    db.mark_vector_failed(&target(2), records[0], &cancel)
        .unwrap();
    db.reopen();

    let summary = |scope, subject, id| {
        db.vector_failure_summary(target(id).id, subject, scope, &cancel)
            .unwrap()
    };
    let expected = |count, reason: &str| WorkFailureSummary {
        count,
        reason: Some(reason.into()),
    };
    assert_eq!(
        summary(scope, VectorSubject::Memory, 1),
        expected(3, "VECTOR_REJECTED")
    );
    assert_eq!(
        summary(other, VectorSubject::Memory, 1),
        expected(1, "VECTOR_INPUT_REJECTED")
    );
    assert_eq!(
        summary(scope, VectorSubject::Claim, 1),
        expected(1, "VECTOR_REJECTED")
    );
    assert_eq!(
        summary(scope, VectorSubject::EntityName, 1),
        expected(1, "VECTOR_REJECTED")
    );
    assert_eq!(
        summary(scope, VectorSubject::EntityDescription, 1),
        expected(1, "VECTOR_INPUT_REJECTED")
    );
    assert_eq!(
        summary(other, VectorSubject::EntityName, 1),
        WorkFailureSummary::default()
    );
    assert_eq!(db.clear_vector_failures(target(1).id, &cancel).unwrap(), 7);
    for record in records {
        assert_eq!(
            summary(scope, record.subject(), 1),
            WorkFailureSummary::default()
        );
    }
    assert_eq!(
        summary(scope, VectorSubject::Memory, 2),
        expected(1, "VECTOR_REJECTED")
    );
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
                    &|scope, kind| scope == scope_id && kind == subject,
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
            .run_vector_step(&[scope], &fake, &|_, _| true, &policy, &Cancel::new())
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
                &|s, _| {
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
        (
            Err(ApiErrorKind::Authentication.into()),
            ApiErrorKind::Authentication,
        ),
        (
            Err(ApiErrorKind::HttpStatus(401).into()),
            ApiErrorKind::HttpStatus(401),
        ),
        (
            Err(ApiErrorKind::HttpStatus(429).into()),
            ApiErrorKind::HttpStatus(429),
        ),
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
                &|_, _| true,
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
fn isolates_one_rejected_record_and_advances_to_the_next_scope() {
    let db = TestDb::new();
    let first = db.scope("first");
    let second = db.scope("second");
    let texts = ["one", "two", "bad", "four", "five", "six", "last", "end"];
    let ids = texts.map(|text| db.memory(first, text));
    let _ = db.memory(second, "next");
    let calls = Mutex::new(Vec::new());
    let fake = embedder(|texts, cancel| {
        calls
            .lock()
            .unwrap()
            .push(texts.iter().map(ToString::to_string).collect::<Vec<_>>());
        reject_text(texts, cancel, "bad", 400)
    });
    let run = || {
        db.run_vector_step(
            &[first, second],
            &fake,
            &|_, _| true,
            &VectorPolicy::default(),
            &Cancel::new(),
        )
        .unwrap()
    };
    let report = ran(run());
    let expected = [
        &texts[..],
        &texts[..4],
        &texts[..2],
        &texts[2..4],
        &texts[2..3],
        &texts[3..4],
        &texts[4..],
    ];
    assert_eq!(*calls.lock().unwrap(), expected);
    assert_eq!(report.calls as usize, expected.len());
    assert_eq!(
        report.outcome,
        VectorStepOutcome::Saved {
            saved: 7,
            marked: vec![(
                VectorSubjectId::Memory(ids[2]),
                VectorMark::InputRejected(400)
            )],
        }
    );
    assert_eq!(db.count("memory_vector"), 7);
    assert_eq!(db.count("vector_failure"), 1);
    let next = ran(run());
    assert_eq!((next.scope_id, next.outcome), (second, saved(1)));
    assert_eq!(run(), VectorStep::Idle);
}

#[test]
fn a_comparable_chunk_confirms_the_provider_for_a_later_rejection() {
    for status in [400, 413, 422] {
        let db = TestDb::new();
        let scope = db.scope("p");
        let id = db.memory(scope, "abcdefgh");
        let calls = Mutex::new(Vec::new());
        let fake = embedder(|texts, cancel| {
            assert_eq!(texts.len(), 1);
            calls.lock().unwrap().push(texts[0].to_owned());
            reject_text(texts, cancel, "efgh", status)
        });
        let report = ran(db
            .run_vector_step(
                &[scope],
                &fake,
                &|_, _| true,
                &VectorPolicy {
                    texts_per_call: 1,
                    ..Default::default()
                },
                &Cancel::new(),
            )
            .unwrap());
        assert_eq!(*calls.lock().unwrap(), ["abcd", "efgh"]);
        assert_eq!(report.calls as usize, calls.lock().unwrap().len());
        assert_eq!(
            report.outcome,
            VectorStepOutcome::Saved {
                saved: 0,
                marked: vec![(
                    VectorSubjectId::Memory(id),
                    VectorMark::InputRejected(status)
                )],
            }
        );
        assert_eq!(db.count("memory_vector"), 0);
        assert_eq!(db.count("vector_failure"), 1);
    }
}

#[test]
fn splits_a_rejected_eight_chunk_record_and_saves_both_halves() {
    let db = TestDb::new();
    let scope = db.scope("p");
    let _ = db.memory(scope, "aaaabbbbccccddddeeeeffffgggghhhh");
    let calls = Mutex::new(Vec::new());
    let fake = embedder(|texts, cancel| {
        calls.lock().unwrap().push(texts.concat());
        if texts.len() > 4 {
            return Err(ApiErrorKind::HttpStatus(413).into());
        }
        good(texts, cancel)
    });
    let report = ran(db
        .run_vector_step(
            &[scope],
            &fake,
            &|_, _| true,
            &VectorPolicy::default(),
            &Cancel::new(),
        )
        .unwrap());
    assert_eq!(report.outcome, saved(1));
    assert_eq!(report.calls, 3);
    assert_eq!(
        *calls.lock().unwrap(),
        [
            "aaaabbbbccccddddeeeeffffgggghhhh",
            "aaaabbbbccccdddd",
            "eeeeffffgggghhhh"
        ]
    );
    assert_eq!(db.count("memory_vector"), 8);
}

#[test]
fn a_non_comparable_neighbor_cannot_confirm_an_input_rejection() {
    let db = TestDb::new();
    let scope = db.scope("p");
    let _ = db.memory(scope, "bad");
    let _ = db.memory(scope, "zero");
    let fake = embedder(|texts, _| {
        if texts.contains(&"bad") {
            Err(ApiErrorKind::HttpStatus(422).into())
        } else {
            Ok(vec![vec![0.0; 2]; texts.len()])
        }
    });
    let report = ran(db
        .run_vector_step(
            &[scope],
            &fake,
            &|_, _| true,
            &VectorPolicy::default(),
            &Cancel::new(),
        )
        .unwrap());
    assert_eq!(report.calls, 4);
    assert_eq!(
        report.outcome,
        VectorStepOutcome::ApiFailed(ApiErrorKind::HttpStatus(422).into())
    );
    assert_nothing_stored(&db);
}

#[test]
fn unsuccessful_probe_preserves_the_first_error_and_leaves_every_record_pending() {
    let db = TestDb::new();
    let scope = db.scope("p");
    let _ = db.memory(scope, "one");
    let _ = db.memory(scope, "two");
    let mut first = ApiError::new(ApiErrorKind::HttpStatus(400));
    first.usage.input_tokens = Some(17);
    for probe in [
        Err(ApiErrorKind::HttpStatus(400).into()),
        Err(ApiErrorKind::Timeout.into()),
        Ok(vec![]),
        Ok(vec![vec![1.0]]),
        Ok(vec![vec![0.0, -0.0]]),
        Ok(vec![vec![f32::NAN, 1.0]]),
    ] {
        let calls = Mutex::new(0);
        let fake = embedder(|texts, _| {
            *calls.lock().unwrap() += 1;
            match texts {
                ["one", "two"] => Err(first),
                ["one"] | ["two"] => Err(ApiErrorKind::HttpStatus(400).into()),
                ["memnive"] => probe.clone(),
                _ => panic!("unexpected texts {texts:?}"),
            }
        });
        let report = ran(db
            .run_vector_step(
                &[scope],
                &fake,
                &|_, _| true,
                &VectorPolicy::default(),
                &Cancel::new(),
            )
            .unwrap());
        assert_eq!(report.outcome, VectorStepOutcome::ApiFailed(first));
        assert_eq!((report.calls, *calls.lock().unwrap()), (4, 4));
        assert_nothing_stored(&db);
    }
}

#[test]
fn provider_failure_during_retry_discards_both_vectors_and_marks() {
    let db = TestDb::new();
    let scope = db.scope("p");
    for text in ["ok", "bad", "down", "end"] {
        let _ = db.memory(scope, text);
    }
    let calls = Mutex::new(0);
    let fake = embedder(|texts, cancel| {
        *calls.lock().unwrap() += 1;
        if texts.contains(&"bad") {
            return Err(ApiErrorKind::HttpStatus(400).into());
        }
        if texts.contains(&"down") {
            return Err(ApiErrorKind::HttpStatus(500).into());
        }
        good(texts, cancel)
    });
    let report = ran(db
        .run_vector_step(
            &[scope],
            &fake,
            &|_, _| true,
            &VectorPolicy::default(),
            &Cancel::new(),
        )
        .unwrap());
    assert_eq!(
        report.outcome,
        VectorStepOutcome::ApiFailed(ApiErrorKind::HttpStatus(500).into())
    );
    assert_eq!((report.calls, *calls.lock().unwrap()), (5, 5));
    assert_nothing_stored(&db);
}

#[test]
fn admission_denied_before_retry_or_probe_leaves_every_record_pending() {
    let db = TestDb::new();
    let scope = db.scope("p");
    let _ = db.memory(scope, "one");
    let _ = db.memory(scope, "two");
    for allowed in [1, 2, 3] {
        let calls = Mutex::new(0);
        let checks = Cell::new(0);
        let fake = embedder(|_, _| {
            *calls.lock().unwrap() += 1;
            Err(ApiErrorKind::HttpStatus(400).into())
        });
        let admit = |id, kind| {
            assert_eq!((id, kind), (scope, VectorSubject::Memory));
            checks.set(checks.get() + 1);
            checks.get() <= allowed
        };
        let report = ran(db
            .run_vector_step(
                &[scope],
                &fake,
                &admit,
                &VectorPolicy::default(),
                &Cancel::new(),
            )
            .unwrap());
        assert_eq!(report.outcome, VectorStepOutcome::NotAdmitted);
        assert_eq!(
            (report.calls, *calls.lock().unwrap(), checks.get()),
            (allowed, allowed, allowed + 1)
        );
        assert_nothing_stored(&db);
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
            &|_, _| true,
            &VectorPolicy::default(),
            &Cancel::new(),
        )
        .unwrap()
    };
    assert_eq!(
        ran(run()).outcome,
        VectorStepOutcome::Saved {
            saved: 1,
            marked: vec![
                (VectorSubjectId::Memory(nan), VectorMark::NotComparable),
                (VectorSubjectId::Memory(zero), VectorMark::NotComparable)
            ]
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
            &|_, _| true,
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
            &|_, _| true,
            &VectorPolicy::default(),
            &Cancel::new(),
        )
        .unwrap());
    assert_eq!(report.outcome, VectorStepOutcome::Stale);
    assert_eq!(db.count("vector_target"), 0);
}

#[test]
fn overlapping_steps_report_a_failure_mark_once() {
    let db = TestDb::new();
    let scope = db.scope("p");
    let memory = db.memory(scope, "bad");
    let policy = VectorPolicy::default();
    let run = |fake: &dyn Embedder, cancel: &Cancel| {
        ran(db
            .run_vector_step(&[scope], fake, &|_, _| true, &policy, cancel)
            .unwrap())
        .outcome
    };
    let invalid = embedder(|_, _| Ok(vec![vec![0.0; 2]]));
    let overlap = embedder(|_, cancel| {
        assert_eq!(
            run(&invalid, cancel),
            VectorStepOutcome::Saved {
                saved: 0,
                marked: vec![(VectorSubjectId::Memory(memory), VectorMark::NotComparable)],
            },
        );
        Ok(vec![vec![0.0; 2]])
    });
    assert_eq!(run(&overlap, &Cancel::new()), saved(0));
    assert_eq!(db.count("vector_failure"), 1);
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
            &|_, _| true,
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
        db.run_vector_step(&[scope], &stopped, &|_, _| true, &policy, &cancel),
        Err(Error::Cancelled)
    ));
    assert_eq!(db.count("vector_target"), 0);
    let completed = embedder(|texts, cancel| {
        cancel.cancel();
        good(texts, cancel)
    });
    assert_eq!(
        ran(db
            .run_vector_step(&[scope], &completed, &|_, _| true, &policy, &cancel)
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
            &|_, _| panic!("no work to admit"),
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
