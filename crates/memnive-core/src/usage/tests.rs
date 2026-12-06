use super::{LlmCallResult, LlmUsageRecord, LlmUsageSummary, MAX_USAGE_INTERVALS};
use crate::testing::{TestDb, TestMemory};
use crate::{
    CallId, Cancel, Error, GroupId, Invalid, InvalidReason, Period, ScopeId, Stage, TargetKey,
};

fn record(scope_id: ScopeId, started_at: i64) -> LlmUsageRecord {
    LlmUsageRecord {
        batch: false,
        call_id: CallId::random(),
        stage: Stage::Plan,
        scope_id,
        target_key: TargetKey::of_group(GroupId::from_bytes([4; 16])),
        provider_id: "provider".into(),
        model_id: "model".into(),
        started_at,
        duration_ms: 4,
        result: LlmCallResult::Completed,
        input_tokens: Some(10),
        output_tokens: Some(2),
        cached_input_tokens: None,
        reasoning_output_tokens: None,
    }
}

#[test]
fn usage_records_the_call_once_and_keeps_unreported_counts_null() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let other = db.scope("other");
    let cancel = Cancel::new();
    let memory = db.memory_with(&TestMemory::new(scope, "the text is not usage data"));
    let call = LlmUsageRecord {
        target_key: TargetKey::of_group(db.group_of(memory)),
        result: LlmCallResult::Failed {
            reason: "timeout".into(),
        },
        cached_input_tokens: Some(0),
        ..record(scope, 0)
    };
    db.record_llm_usage(&call, &cancel).unwrap();
    db.record_llm_usage(&call, &cancel).unwrap();
    db.record_llm_usage(
        &LlmUsageRecord {
            scope_id: other,
            provider_id: String::new(),
            result: LlmCallResult::Completed,
            ..call.clone()
        },
        &cancel,
    )
    .unwrap();
    assert!(matches!(
        db.record_llm_usage(
            &LlmUsageRecord {
                scope_id: ScopeId::random(),
                ..call.clone()
            },
            &cancel
        ),
        Err(Error::UnknownScope)
    ));
    assert_eq!(db.count("llm_usage"), 1);
    assert_eq!(
        db.query_i64("SELECT seq FROM sqlite_sequence WHERE name = 'llm_usage'"),
        1
    );
    db.read(&cancel, |reader| {
        reader.query_row(
            "SELECT scope_id, stage, target_key, provider_id, model_id, started_at, duration_ms, \
             result, failure_reason, input_tokens, output_tokens, cached_input_tokens, \
             reasoning_output_tokens FROM llm_usage WHERE call_id = ?",
            [call.call_id],
            |row| {
                assert_eq!(row.get::<_, ScopeId>(0)?, scope);
                assert_eq!(row.get::<_, String>(1)?, call.stage.as_str());
                assert_eq!(row.get::<_, TargetKey>(2)?, call.target_key);
                assert_eq!(row.get::<_, String>(3)?, call.provider_id);
                assert_eq!(row.get::<_, String>(4)?, call.model_id);
                assert_eq!(row.get::<_, i64>(5)?, call.started_at);
                assert_eq!(
                    row.get::<_, i64>(6)?,
                    i64::try_from(call.duration_ms).unwrap()
                );
                assert_eq!(row.get::<_, String>(7)?, "failed");
                assert_eq!(row.get::<_, String>(8)?, "timeout");
                assert_eq!(row.get::<_, Option<i64>>(9)?, Some(10));
                assert_eq!(row.get::<_, Option<i64>>(10)?, Some(2));
                assert_eq!(row.get::<_, Option<i64>>(11)?, Some(0));
                assert_eq!(row.get::<_, Option<i64>>(12)?, None);
                Ok(())
            },
        )?;
        Ok(())
    })
    .unwrap();
}

#[test]
fn usage_validates_text_and_start_time() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let cancel = Cancel::new();
    let base = record(scope, 0);
    for reason in [
        InvalidReason::Empty,
        InvalidReason::ContainsNul,
        InvalidReason::TooLong,
    ] {
        let text = |max| match reason {
            InvalidReason::Empty => String::new(),
            InvalidReason::ContainsNul => "a\0b".into(),
            InvalidReason::TooLong => "😀".repeat(max),
            _ => unreachable!("the test only enumerates text validation errors"),
        };
        for (field, invalid) in [
            (
                "provider_id",
                LlmUsageRecord {
                    provider_id: text(257),
                    ..base.clone()
                },
            ),
            (
                "model_id",
                LlmUsageRecord {
                    model_id: text(257),
                    ..base.clone()
                },
            ),
            (
                "reason",
                LlmUsageRecord {
                    result: LlmCallResult::Failed { reason: text(65) },
                    ..base.clone()
                },
            ),
        ] {
            assert!(
                matches!(
                    db.record_llm_usage(&invalid, &cancel),
                    Err(Error::Invalid(got)) if got == Invalid::new(field, reason)
                ),
                "{field} {reason:?}"
            );
        }
    }
    let negative_start = LlmUsageRecord {
        started_at: -1,
        ..base.clone()
    };
    assert!(matches!(
        db.record_llm_usage(&negative_start, &cancel),
        Err(Error::Invalid(got)) if got == Invalid::new("started_at", InvalidReason::OutOfRange)
    ));
    assert!(matches!(
        db.record_llm_usage(&record(ScopeId::random(), 0), &cancel),
        Err(Error::UnknownScope)
    ));
    assert_eq!(db.count("llm_usage"), 0);

    db.record_llm_usage(
        &LlmUsageRecord {
            provider_id: "😀".repeat(256),
            model_id: "界".repeat(256),
            result: LlmCallResult::Failed {
                reason: "界".repeat(64),
            },
            duration_ms: 0,
            ..base
        },
        &cancel,
    )
    .unwrap();
    assert_eq!(db.count("llm_usage"), 1);
}

#[test]
fn usage_saves_oversized_tokens_as_null_and_saturates_duration() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let cancel = Cancel::new();
    let call = LlmUsageRecord {
        duration_ms: u64::MAX,
        input_tokens: Some(u64::MAX),
        output_tokens: Some(u64::MAX),
        cached_input_tokens: Some(u64::MAX),
        reasoning_output_tokens: Some(u64::MAX),
        ..record(scope, 0)
    };
    db.record_llm_usage(&call, &cancel).unwrap();

    let duration = db
        .read(&cancel, |reader| {
            Ok(reader.query_row(
                "SELECT duration_ms FROM llm_usage WHERE call_id = ? \
                 AND input_tokens IS NULL AND output_tokens IS NULL \
                 AND cached_input_tokens IS NULL AND reasoning_output_tokens IS NULL",
                [call.call_id],
                |row| row.get::<_, i64>(0),
            )?)
        })
        .unwrap();
    assert_eq!(duration, i64::MAX);
}

#[test]
fn usage_summarizes_only_calls_in_scope_and_period_by_stage_model_and_result() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let other = db.scope("other");
    let cancel = Cancel::new();
    let from = LlmUsageRecord {
        cached_input_tokens: Some(3),
        ..record(scope, 10)
    };
    let until = LlmUsageRecord {
        provider_id: "another provider".into(),
        duration_ms: 100,
        input_tokens: None,
        output_tokens: Some(8),
        reasoning_output_tokens: Some(5),
        ..record(scope, 19)
    };
    for call in [
        from,
        until,
        LlmUsageRecord {
            result: LlmCallResult::Failed {
                reason: "timeout".into(),
            },
            ..record(scope, 10)
        },
        LlmUsageRecord {
            model_id: "another model".into(),
            ..record(scope, 10)
        },
        LlmUsageRecord {
            stage: Stage::Contents,
            ..record(scope, 10)
        },
        LlmUsageRecord {
            stage: Stage::Entity,
            ..record(scope, 10)
        },
        LlmUsageRecord {
            duration_ms: 20,
            ..record(scope, 9)
        },
        record(scope, 20),
        record(other, 10),
    ] {
        db.record_llm_usage(&call, &cancel).unwrap();
    }
    let summaries = db
        .llm_usage(
            scope,
            Period {
                from: Some(10),
                to: Some(20),
            },
            &cancel,
        )
        .unwrap();
    let grouped = LlmUsageSummary {
        batch: false,
        stage: Stage::Plan,
        model_id: "model".into(),
        completed: true,
        calls: 2,
        duration_ms: 104,
        input_tokens: 10,
        output_tokens: 10,
        cached_input_tokens: 3,
        reasoning_output_tokens: 5,
    };
    let single = LlmUsageSummary {
        batch: false,
        stage: Stage::Plan,
        model_id: "model".into(),
        completed: true,
        calls: 1,
        duration_ms: 4,
        input_tokens: 10,
        output_tokens: 2,
        cached_input_tokens: 0,
        reasoning_output_tokens: 0,
    };
    assert_eq!(
        summaries,
        [
            LlmUsageSummary {
                model_id: "another model".into(),
                ..single.clone()
            },
            LlmUsageSummary {
                completed: false,
                ..single.clone()
            },
            grouped,
            LlmUsageSummary {
                stage: Stage::Contents,
                ..single.clone()
            },
            LlmUsageSummary {
                stage: Stage::Entity,
                ..single.clone()
            },
        ]
    );
    for (period, calls) in [
        (Period::default(), 8),
        (
            Period {
                from: None,
                to: Some(10),
            },
            1,
        ),
        (
            Period {
                from: Some(20),
                to: None,
            },
            1,
        ),
        (
            Period {
                from: None,
                to: Some(i64::MIN),
            },
            0,
        ),
    ] {
        assert_eq!(
            db.llm_usage(scope, period, &cancel)
                .unwrap()
                .iter()
                .map(|item| item.calls)
                .sum::<u64>(),
            calls,
            "{period:?}"
        );
    }
    assert!(matches!(
        db.llm_usage(ScopeId::random(), Period::default(), &cancel),
        Err(Error::UnknownScope)
    ));
}

#[test]
fn usage_rejects_periods_with_start_at_or_after_end() {
    let db = TestDb::new();
    let scope = db.scope("period validation");
    let cancel = Cancel::new();
    db.record_llm_usage(&record(scope, 10), &cancel).unwrap();
    let valid = Period {
        from: Some(10),
        to: Some(11),
    };
    assert_eq!(db.llm_usage(scope, valid, &cancel).unwrap()[0].calls, 1);
    for to in [10, 9] {
        let period = Period {
            to: Some(to),
            ..valid
        };
        assert!(
            matches!(
                db.llm_usage(scope, period, &cancel),
                Err(Error::Invalid(Invalid {
                    field: "period",
                    reason: InvalidReason::OutOfRange
                }))
            ),
            "{period:?}"
        );
    }
}

#[test]
fn invalid_stored_usage_is_reported_as_corrupt() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let cancel = Cancel::new();
    db.record_llm_usage(&record(scope, 1), &cancel).unwrap();
    for assignment in ["stage = 'other'", "stage = 'plan', duration_ms = -1"] {
        db.write(&cancel, |w| {
            w.execute_batch(&format!(
                "PRAGMA ignore_check_constraints=ON;
                 UPDATE llm_usage SET {assignment};
                 PRAGMA ignore_check_constraints=OFF;"
            ))?;
            Ok(())
        })
        .unwrap();
        assert!(matches!(
            db.llm_usage(scope, Period::default(), &cancel),
            Err(Error::Corrupt(_))
        ));
    }
}

#[test]
fn usage_totals_preserve_unsigned_precision_and_saturate() {
    let db = TestDb::new();
    let scope = db.scope("project");
    let cancel = Cancel::new();
    let max = i64::MAX as u64;
    for started_at in [1, i64::MAX] {
        db.record_llm_usage(
            &LlmUsageRecord {
                duration_ms: max,
                output_tokens: Some(max),
                ..record(scope, started_at)
            },
            &cancel,
        )
        .unwrap();
    }
    let summary = db.llm_usage(scope, Period::default(), &cancel).unwrap();
    assert_eq!(summary[0].duration_ms, u64::MAX - 1);
    assert_eq!(summary[0].output_tokens, u64::MAX - 1);
    assert_eq!(
        db.llm_usage(
            scope,
            Period {
                from: None,
                to: Some(i64::MAX)
            },
            &cancel
        )
        .unwrap()[0]
            .calls,
        1
    );
    db.record_llm_usage(
        &LlmUsageRecord {
            duration_ms: 2,
            output_tokens: Some(max),
            ..record(scope, 2)
        },
        &cancel,
    )
    .unwrap();
    let summary = db.llm_usage(scope, Period::default(), &cancel).unwrap();
    assert_eq!(summary[0].calls, 3);
    assert_eq!(summary[0].duration_ms, u64::MAX);
    assert_eq!(summary[0].output_tokens, u64::MAX);
}

#[test]
fn batch_and_sequential_usage_have_separate_totals_after_replay() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let cancel = Cancel::new();
    let seq = record(scope, 1);
    let batch = LlmUsageRecord {
        batch: true,
        ..record(scope, 1)
    };
    for r in [&seq, &batch, &batch] {
        db.record_llm_usage(r, &cancel).unwrap();
    }
    let groups = db
        .llm_usage(
            scope,
            Period {
                from: None,
                to: None,
            },
            &cancel,
        )
        .unwrap();
    assert_eq!(
        groups
            .iter()
            .map(|g| (g.batch, g.calls, g.input_tokens))
            .collect::<Vec<_>>(),
        [(false, 1, 10), (true, 1, 10)]
    );
}

#[test]
fn intervals_include_the_start_and_report_each_requested_scope_once_in_order() {
    let db = TestDb::new();
    let mut scopes = [db.scope("first"), db.scope("second")];
    scopes.sort();
    let [low, high] = scopes;
    let unlisted = db.scope("unlisted");
    let cancel = Cancel::new();
    for (scope, start) in [
        (low, 20),
        (high, 41),
        (high, 9),
        (high, 19),
        (high, 10),
        (high, 40),
        (high, 20),
        (unlisted, 20),
    ] {
        db.record_llm_usage(&record(scope, start), &cancel).unwrap();
    }

    let groups = db
        .llm_usage_by_interval(&[high, low, high], &[10, 20, 25, 40, 41], &cancel)
        .unwrap();
    assert_eq!(
        groups
            .iter()
            .map(|g| (g.scope_id, g.interval, g.summary.calls))
            .collect::<Vec<_>>(),
        [(high, 0, 2), (high, 1, 1), (high, 3, 1), (low, 1, 1)]
    );
}

#[test]
fn single_interval_matches_all_period_summaries_in_order() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let cancel = Cancel::new();
    for call in [
        LlmUsageRecord {
            batch: true,
            ..record(scope, 5)
        },
        LlmUsageRecord {
            stage: Stage::Entity,
            ..record(scope, 5)
        },
        LlmUsageRecord {
            model_id: "another".into(),
            ..record(scope, 5)
        },
        LlmUsageRecord {
            result: LlmCallResult::Failed {
                reason: "timeout".into(),
            },
            ..record(scope, 5)
        },
        record(scope, 5),
    ] {
        db.record_llm_usage(&call, &cancel).unwrap();
    }
    for start in 6..9 {
        let call = LlmUsageRecord {
            input_tokens: Some(i64::MAX as u64),
            output_tokens: None,
            cached_input_tokens: Some(3),
            reasoning_output_tokens: Some(7),
            ..record(scope, start)
        };
        db.record_llm_usage(&call, &cancel).unwrap();
    }
    let period = Period {
        from: Some(-1),
        to: Some(9),
    };
    let expected = db.llm_usage(scope, period, &cancel).unwrap();
    let groups = db
        .llm_usage_by_interval(&[scope], &[-1, 9], &cancel)
        .unwrap();
    assert_eq!(
        groups.into_iter().map(|g| g.summary).collect::<Vec<_>>(),
        expected
    );
}

#[test]
fn intervals_require_each_scope_and_accept_an_empty_list() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let cancel = Cancel::new();
    assert!(matches!(
        db.llm_usage_by_interval(&[scope, ScopeId::random()], &[0, 1], &cancel),
        Err(Error::UnknownScope)
    ));
    assert!(
        db.llm_usage_by_interval(&[], &[0, 1], &cancel)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn intervals_validate_bounds_before_reading_and_accept_the_maximum() {
    let db = TestDb::new();
    let scope = db.scope("scope");
    let cancel = Cancel::new();
    let max = i64::try_from(MAX_USAGE_INTERVALS).unwrap();
    let bounds: Vec<_> = (0..=max).collect();
    db.record_llm_usage(&record(scope, max - 1), &cancel)
        .unwrap();
    let groups = db
        .llm_usage_by_interval(&[scope], &bounds, &cancel)
        .unwrap();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].interval, MAX_USAGE_INTERVALS - 1);

    let too_many: Vec<_> = (0..=max + 1).collect();
    cancel.cancel();
    for invalid in [&[][..], &[0], &[0, 1, 1], &[0, 2, 1], &too_many] {
        assert!(
            matches!(
                db.llm_usage_by_interval(&[scope], invalid, &cancel),
                Err(Error::Invalid(Invalid {
                    field: "bounds",
                    reason: InvalidReason::OutOfRange
                }))
            ),
            "{invalid:?}"
        );
    }
    assert!(matches!(
        db.llm_usage_by_interval(&[scope], &bounds, &cancel),
        Err(Error::Cancelled)
    ));
}
