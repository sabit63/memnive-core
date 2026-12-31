use super::*;
use crate::api::test_server::{Canned, TestServer};
use crate::{ApiKey, GenerationModel, LlmRequest, TokenUsage};

fn server(model: GenerationModel, responses: Vec<Canned>) -> (TestServer, HttpGenerator) {
    let server = TestServer::start(responses);
    let http = HttpGenerator::new_for_test(model, ApiKey::new("test").unwrap(), server.url());
    (server, http)
}
fn request(model: GenerationModel) -> LlmRequest {
    LlmRequest {
        stage: Stage::Plan,
        input_limit_bytes: model.input_limit_bytes(Stage::Plan),
        instructions: "instruction",
        input: "data".into(),
        response_schema: "{}",
    }
}
fn receipt(model: GenerationModel) -> BatchReceipt {
    BatchReceipt::new(
        model.provider_id(),
        "previous-model",
        SubmissionId::from_bytes([251; 16]),
        "batch-1",
        Some("input-1"),
    )
    .unwrap()
}

#[test]
fn both_providers_wrap_the_same_generation_body_and_validate_before_sending() {
    for model in [GenerationModel::Gpt6Luna, GenerationModel::ClaudeHaiku55] {
        let openai = model == GenerationModel::Gpt6Luna;
        let mut responses = vec![];
        if openai {
            responses.push(Canned::json(200, r#"{"id":"file1"}"#));
        }
        responses.push(Canned::json(200, r#"{"id":"batch1"}"#));
        let (server, http) = server(model, responses);
        let req = request(model);
        let id = RequestId::from_bytes([251; 16]);
        let sub = SubmissionId::from_bytes([251; 16]);
        let item = BatchItem {
            request_id: id,
            request: &req,
        };
        let submit = |items: &[BatchItem<'_>]| http.submit(sub, items, &Cancel::new());
        assert_eq!(submit(&[]), Err(SubmitError::Refused(BatchRefusal::Empty)));
        assert_eq!(
            submit(&[item, item]),
            Err(SubmitError::Refused(BatchRefusal::DuplicateKey))
        );
        let mut bad = req.clone();
        bad.response_schema = "bad";
        assert_eq!(
            submit(&[BatchItem {
                request_id: id,
                request: &bad
            }]),
            Err(SubmitError::Refused(BatchRefusal::InvalidSchema))
        );
        bad.input_limit_bytes -= 1;
        assert_eq!(
            submit(&[BatchItem {
                request_id: id,
                request: &bad
            }]),
            Err(SubmitError::Refused(BatchRefusal::InputLimitMismatch))
        );
        let cancel = Cancel::new();
        cancel.cancel();
        assert!(matches!(
            http.submit(sub, &[item], &cancel),
            Err(SubmitError::NotSent(_))
        ));
        assert!(server.requests().is_empty());
        let second = BatchItem {
            request_id: RequestId::random(),
            ..item
        };
        let receipt = http.submit(sub, &[item, second], &Cancel::new()).unwrap();
        assert_eq!(
            BatchReceipt::from_bytes(&receipt.to_bytes()).unwrap(),
            receipt
        );
        let calls = server.requests();
        let lines: Vec<String> = if openai {
            assert_eq!(calls[0].path, "/v1/files");
            assert!(calls[0].body.contains("90000"));
            let b: Value = serde_json::from_str(&calls[1].body).unwrap();
            assert_eq!(b["output_expires_after"]["seconds"], 259_200);
            calls[0]
                .body
                .lines()
                .filter(|l| l.starts_with('{'))
                .map(str::to_owned)
                .collect()
        } else {
            let b: Value = serde_json::from_str(&calls[0].body).unwrap();
            b["requests"]
                .as_array()
                .unwrap()
                .iter()
                .map(Value::to_string)
                .collect()
        };
        assert_eq!(lines.len(), 2);
        for (line, item) in lines.iter().zip([item, second]) {
            let v: Value = serde_json::from_str(line).unwrap();
            assert_eq!(ids(&v["custom_id"]), Some((sub, item.request_id)));
            assert_eq!(
                v[if openai { "body" } else { "params" }],
                serde_json::from_str::<Value>(&http.request_body(&req, json!({}))).unwrap()
            );
            assert_eq!(http.item_wire_bytes(&item).unwrap(), line.len() + 1);
        }
    }
}

#[test]
fn ambiguous_submission_keeps_files_and_definite_rejection_cleans_up() {
    for (status, cleanup, expected) in [
        (400, 200, "not-sent"),
        (401, 404, "not-sent"),
        (422, 503, "unknown"),
        (502, 0, "unknown"),
    ] {
        let mut responses = vec![
            Canned::json(200, r#"{"id":"upload"}"#),
            Canned::json(status, "{}"),
        ];
        if cleanup != 0 {
            responses.push(Canned::json(cleanup, "{}"));
        }
        let (server, http) = server(GenerationModel::Gpt6Luna, responses);
        let r = request(http.model);
        let result = http.submit(
            SubmissionId::random(),
            &[BatchItem {
                request_id: RequestId::random(),
                request: &r,
            }],
            &Cancel::new(),
        );
        assert_eq!(
            matches!(result, Err(SubmitError::NotSent(_))),
            expected == "not-sent"
        );
        assert_eq!(
            matches!(result, Err(SubmitError::Unknown(_))),
            expected == "unknown"
        );
        let calls = server.requests();
        if cleanup == 0 {
            assert_eq!(calls.len(), 2);
        } else {
            assert_eq!(calls[2].method, "DELETE");
            assert_eq!(calls[2].path, "/v1/files/upload");
        }
    }
}

#[test]
fn streaming_filters_ids_reports_partial_errors_and_runs_sink_outside_tokio() {
    let model = GenerationModel::Gpt6Luna;
    let r = receipt(model);
    for state in ["cancelled", "failed"] {
        let status =
            json!({"status":state,"output_file_id":"out","error_file_id":"err"}).to_string();
        let id = RequestId::from_bytes([251; 16]);
        let success = json!({"custom_id":custom_id(r.submission,id),"response":{"status_code":200,"body":{"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":5}}}});
        let mut alien = success.clone();
        alien["custom_id"] = json!(custom_id(SubmissionId::random(), id));
        let lines = format!("{alien}\n{success}\n{success}\n");
        let fail = json!({"custom_id":custom_id(r.submission,RequestId::random()),"response":{"status_code":429,"body":{"usage":{"prompt_tokens":9}}}});
        let (server, http) = server(
            model,
            vec![
                Canned::json(200, &status),
                Canned::json(200, &lines),
                Canned::json(200, &format!("{fail}\n")),
            ],
        );
        let mut received = vec![];
        let outcome = http
            .results(
                &r,
                &mut |item| {
                    assert!(tokio::runtime::Handle::try_current().is_err());
                    received.push(item);
                    ControlFlow::Continue(())
                },
                &Cancel::new(),
            )
            .unwrap();
        assert_eq!(outcome, BatchResults::Complete);
        assert_eq!(received.len(), 2);
        assert_eq!(received[0].outcome.as_ref().unwrap().text, "ok");
        assert!(matches!(
            received[1].outcome,
            Err(BatchItemError::Retryable {
                end: BatchItemEnd::ProviderError,
                usage: TokenUsage {
                    input_tokens: Some(9),
                    ..
                }
            })
        ));
        assert_eq!(server.requests()[2].path, "/v1/files/err/content");
    }
}

#[test]
fn an_expired_output_file_still_delivers_the_available_error_file() {
    let model = GenerationModel::Gpt6Luna;
    let receipt = receipt(model);
    let request = RequestId::random();
    let id = custom_id(receipt.submission, request);
    let error = json!({"custom_id": id, "error": {"code": "batch_expired"}});
    for (status, flow, expected) in [
        (404, ControlFlow::Continue(()), BatchResults::Expired),
        (410, ControlFlow::Break(()), BatchResults::Stopped),
    ] {
        let (_server, http) = server(
            model,
            vec![
                Canned::json(
                    200,
                    r#"{"status":"completed","output_file_id":"out","error_file_id":"err"}"#,
                ),
                Canned::json(status, ""),
                Canned::json(200, &error.to_string()),
            ],
        );
        let mut delivered = Vec::new();
        let result = http.results(
            &receipt,
            &mut |item| {
                delivered.push(item.request_id);
                flow
            },
            &Cancel::new(),
        );
        assert_eq!(delivered, [request]);
        assert_eq!(result, Ok(expected));
    }
}

#[test]
fn cancellation_at_the_last_result_prevents_batch_completion() {
    let model = GenerationModel::Gpt6Luna;
    let r = receipt(model);
    let id = RequestId::random();
    let line = json!({"custom_id":custom_id(r.submission,id),"error":{"code":"batch_expired"}});
    for (ending, flow) in [
        ("", ControlFlow::Continue(())),
        ("", ControlFlow::Break(())),
        ("\n", ControlFlow::Break(())),
    ] {
        let (_server, http) = server(
            model,
            vec![
                Canned::json(200, r#"{"status":"expired","output_file_id":"out"}"#),
                Canned::json(200, &format!("{line}{ending}")),
            ],
        );
        let cancel = Cancel::new();
        let mut delivered = Vec::new();
        let result = http.results(
            &r,
            &mut |item| {
                delivered.push(item.request_id);
                cancel.cancel();
                flow
            },
            &cancel,
        );
        assert_eq!(delivered, [id]);
        assert_eq!(result, Err(ApiErrorKind::Cancelled.into()));
    }
}

#[test]
fn result_stream_distinguishes_stop_expiry_empty_and_truncation() {
    let model = GenerationModel::Gpt6Luna;
    let r = receipt(model);
    let line = json!({"custom_id":custom_id(r.submission,RequestId::random()),"error":{"code":"batch_expired"}});
    for (status, body, want) in [
        (200, format!("{line}\n"), Ok(BatchResults::Stopped)),
        (200, format!("{{}}\n{line}"), Ok(BatchResults::Stopped)),
        (410, "".into(), Ok(BatchResults::Expired)),
        (200, String::new(), Ok(BatchResults::Complete)),
        (200, line.to_string(), Ok(BatchResults::Stopped)),
        (200, "{".into(), Err(ApiError::from(INVALID))),
        (200, "\n".into(), Err(ApiError::from(INVALID))),
    ] {
        let (s, http) = server(
            model,
            vec![
                Canned::json(200, r#"{"status":"expired","output_file_id":"out"}"#),
                Canned::json(status, &body),
            ],
        );
        assert_eq!(
            http.results(&r, &mut |_| ControlFlow::Break(()), &Cancel::new()),
            want
        );
        assert_eq!(s.requests().len(), 2);
    }
}

#[test]
fn recovery_paginates_and_cleans_only_the_matching_orphan_after_grace() {
    let model = GenerationModel::Gpt6Luna;
    let sub = SubmissionId::random();
    let first =
        json!({"has_more":true,"last_id":"one","data":[{"id":"one","created_at":2,"metadata":{}}]});
    let second = json!({"has_more":false,"data":[{"id":"two","created_at":1,"metadata":{"submission_id":sub.to_string()},"input_file_id":"owned"}]});
    let query = RecoveryQuery {
        submission: sub,
        started_at: 0,
        ended_at: 2000,
        exclude: &[],
    };
    let (s, http) = server(
        model,
        vec![
            Canned::json(200, &first.to_string()),
            Canned::json(200, &second.to_string()),
        ],
    );
    assert!(matches!(
        http.recover(&query, &Cancel::new()),
        Ok(Recovery::Found(_))
    ));
    assert!(s.requests()[1].path.contains("after=one"));
    let files = json!({"has_more":false,"data":[{"id":"other","created_at":1,"filename":"other.jsonl"},{"id":"owned","created_at":1,"filename":format!("{sub}.jsonl")}]});
    let empty = r#"{"has_more":false,"data":[]}"#;
    let (s, http) = server(
        model,
        vec![
            Canned::json(200, empty),
            Canned::json(200, &files.to_string()),
            Canned::json(404, ""),
        ],
    );
    assert_eq!(http.recover(&query, &Cancel::new()), Ok(Recovery::NotFound));
    assert_eq!(s.requests()[2].path, "/v1/files/owned");
    let (s, http) = server(model, vec![Canned::json(200, empty); 2]);
    assert_eq!(http.recover(&query, &Cancel::new()), Ok(Recovery::NotFound));
    assert_eq!(s.requests().len(), 2);
    let (s, http) = server(model, vec![Canned::json(200, empty)]);
    assert_eq!(
        http.recover(
            &RecoveryQuery {
                ended_at: chrono::Utc::now().timestamp_millis(),
                ..query
            },
            &Cancel::new()
        ),
        Ok(Recovery::NotYetKnown)
    );
    assert_eq!(s.requests().len(), 1);
    let (s, http) = server(model, vec![Canned::json(200, &first.to_string()); 10]);
    assert!(http.recover(&query, &Cancel::new()).is_err());
    assert_eq!(s.requests().len(), 10);
}

#[test]
fn deleting_a_missing_openai_batch_removes_its_known_input() {
    let model = GenerationModel::Gpt6Luna;
    for status in [404, 410] {
        let (server, http) = server(model, vec![Canned::json(status, ""), Canned::json(410, "")]);
        http.delete(&receipt(model), &Cancel::new()).unwrap();
        let calls = server.requests();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1].method, "DELETE");
        assert_eq!(calls[1].path, "/v1/files/input-1");
    }
}

#[test]
fn only_the_receipt_provider_can_collect_and_delete() {
    let model = GenerationModel::Gpt6Luna;
    let r = receipt(model);
    let cancel = Cancel::new();
    let (s, http) = server(
        model,
        vec![
            Canned::json(200, r#"{"status":"in_progress"}"#),
            Canned::json(
                200,
                r#"{"status":"completed","output_file_id":"out","error_file_id":"err"}"#,
            ),
            Canned::json(404, ""),
            Canned::json(200, "{}"),
            Canned::json(200, "{}"),
        ],
    );
    assert!(http.delete(&r, &cancel).is_err());
    http.delete(&r, &cancel).unwrap();
    assert_eq!(
        s.requests()
            .iter()
            .skip(2)
            .map(|x| x.path.as_str())
            .collect::<Vec<_>>(),
        ["/v1/files/input-1", "/v1/files/out", "/v1/files/err"]
    );
    let (s, anth) = server(
        GenerationModel::ClaudeHaiku55,
        vec![Canned::json(
            200,
            r#"{"processing_status":"ended","results_url":"https://other.test/private"}"#,
        )],
    );
    assert!(anth.poll(&r, &cancel).is_err());
    assert!(s.requests().is_empty());
    assert!(
        anth.results(
            &receipt(anth.model),
            &mut |_| panic!("foreign origin"),
            &cancel
        )
        .is_err()
    );
    assert_eq!(s.requests().len(), 1);
}

#[test]
fn anthropic_recovery_waits_for_an_unlisted_submission() {
    let (_server, http) = server(
        GenerationModel::ClaudeHaiku55,
        vec![Canned::json(200, r#"{"data":[],"has_more":false}"#)],
    );
    let now = chrono::Utc::now().timestamp_millis();
    let query = RecoveryQuery {
        submission: SubmissionId::random(),
        started_at: now,
        ended_at: now,
        exclude: &[],
    };
    assert_eq!(
        http.recover(&query, &Cancel::new()).unwrap(),
        Recovery::NotYetKnown
    );
}

#[test]
fn anthropic_recovery_excludes_known_batches_and_skips_unrelated_results() {
    let model = GenerationModel::ClaudeHaiku55;
    let known = receipt(model);
    let submission = SubmissionId::random();
    let query = RecoveryQuery {
        submission,
        started_at: 0,
        ended_at: 1000,
        exclude: &[&known],
    };
    let server = TestServer::with_responses(|base| {
        let row = |id: &str, status: &str, url: Option<String>| json!({"id":id,"created_at":"1970-01-01T00:00:01Z","processing_status":status,"results_url":url});
        let page = json!({"data":[row(known.batch_id(),"in_progress",None),row("gone","ended",None),
            row("foreign","ended",Some(format!("{base}/foreign"))),row("oversized","ended",Some(format!("{base}/oversized"))),row("missing","ended",Some(format!("{base}/missing"))),
            row("owned","ended",Some(format!("{base}/owned")))],"has_more":false});
        let first = json!({"custom_id":custom_id(submission,RequestId::random())});
        vec![
            Canned::json(200, &page.to_string()),
            Canned::json(200, "bad json\n"),
            Canned::json(200, &"x".repeat(16 * 1024 * 1024 + 2)),
            Canned::json(410, ""),
            Canned::json(200, &format!("\u{feff}{first}\nunread garbage\n")),
        ]
    });
    let http = HttpGenerator::new_for_test(model, ApiKey::new("test").unwrap(), server.url());
    let found = http.recover(&query, &Cancel::new()).unwrap();
    assert!(matches!(found,Recovery::Found(r) if r.batch_id()=="owned"));
    assert_eq!(server.requests().len(), 5);
    let running = json!({"id":"unidentified","created_at":"1970-01-01T00:00:01Z","processing_status":"in_progress"});
    let newer =
        json!({"id":"newer","created_at":"1970-01-02T00:00:00Z","processing_status":"in_progress"});
    for (rows, want) in [
        (json!([running]), Recovery::NotYetKnown),
        (json!([newer]), Recovery::NotFound),
    ] {
        let page = json!({"data":rows,"has_more":false});
        let server = TestServer::start(vec![Canned::json(200, &page.to_string())]);
        let http = HttpGenerator::new_for_test(model, ApiKey::new("test").unwrap(), server.url());
        assert_eq!(http.recover(&query, &Cancel::new()).unwrap(), want);
    }
}

#[test]
fn cancellation_after_provider_received_the_request_is_ambiguous() {
    let model = GenerationModel::ClaudeHaiku55;
    let mut slow = Canned::json(200, r#"{"id":"batch1"}"#);
    slow.delay = std::time::Duration::from_secs(2);
    let (s, http) = server(model, vec![slow]);
    let stop = Cancel::new();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let end = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while s.requests().is_empty() {
                assert!(std::time::Instant::now() < end);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            stop.cancel();
        });
        let req = request(model);
        let result = http.submit(
            SubmissionId::random(),
            &[BatchItem {
                request_id: RequestId::random(),
                request: &req,
            }],
            &stop,
        );
        assert!(matches!(
            result,
            Err(SubmitError::Unknown(ApiError {
                kind: ApiErrorKind::Cancelled,
                ..
            }))
        ));
    });
}

#[test]
fn packing_accounts_for_the_exact_frame_and_checks_limits_before_upload() {
    for model in [GenerationModel::Gpt6Luna, GenerationModel::ClaudeHaiku55] {
        let (s, http) = server(model, vec![]);
        let req = request(model);
        let items = [1, 2].map(|n| BatchItem {
            request_id: RequestId::from_bytes([n; 16]),
            request: &req,
        });
        let sub = SubmissionId::random();
        let sum = items
            .iter()
            .map(|i| http.item_wire_bytes(i).unwrap())
            .sum::<usize>();
        assert_eq!(
            http.batch_overhead_bytes(),
            if http.openai() { 0 } else { 14 }
        );
        let bytes = sum + http.batch_overhead_bytes();
        assert_eq!(http.pack(sub, &items, bytes, |_| {}), Ok(()));
        assert_eq!(
            http.pack(sub, &items, bytes - 1, |_| {}),
            Err(BatchRefusal::TooLarge)
        );
        let many = vec![items[0]; http.max_items() + 1];
        assert_eq!(
            http.submit(sub, &many, &Cancel::new()),
            Err(SubmitError::Refused(BatchRefusal::TooManyItems))
        );
        assert!(s.requests().is_empty());
    }
}

#[test]
fn batch_item_transient_errors_without_a_response_body_are_retryable() {
    let cases = [
        (
            GenerationModel::Gpt6Luna,
            json!({
                "response": null, "error": {"code": "rate_limit_exceeded"}
            }),
        ),
        (
            GenerationModel::ClaudeHaiku55,
            json!({
                "result": {"type": "errored", "error": {"type": "error", "error": {"type": "timeout_error"}}}
            }),
        ),
    ];
    let outcomes = cases.map(|(model, row)| {
        HttpGenerator::new(model, ApiKey::new("test").unwrap()).parse_item(&row)
    });
    let expected = Err(BatchItemError::Retryable {
        end: BatchItemEnd::ProviderError,
        usage: TokenUsage::default(),
    });
    assert_eq!(outcomes, [expected.clone(), expected]);
}

#[test]
fn batch_item_openai_unknown_error_with_success_status_keeps_usage() {
    let http = HttpGenerator::new(GenerationModel::Gpt6Luna, ApiKey::new("test").unwrap());
    let row = json!({
        "error": {"code": "unknown_code"},
        "response": {"status_code": 200, "body": {
            "choices": [{"message": {"content": "text"}}],
            "usage": {"prompt_tokens": 7}
        }}
    });
    assert_eq!(
        http.parse_item(&row),
        Err(BatchItemError::InvalidResponse {
            usage: TokenUsage {
                input_tokens: Some(7),
                ..TokenUsage::default()
            }
        })
    );
}

#[test]
fn batch_item_anthropic_success_uses_its_own_result_fields() {
    let http = HttpGenerator::new(GenerationModel::ClaudeHaiku55, ApiKey::new("test").unwrap());
    let mut row = json!({
        "response": {"status_code": 429},
        "result": {"type": "succeeded", "message": {
            "content": [{"type": "text", "text": "ok"}],
            "stop_reason": "end_turn", "usage": {"output_tokens": 3}, "error": null
        }}
    });
    let usage = TokenUsage {
        output_tokens: Some(3),
        ..TokenUsage::default()
    };
    assert_eq!(
        http.parse_item(&row),
        Ok(BatchReply {
            text: "ok".into(),
            stop_reason: Some("end_turn".into()),
            usage,
        })
    );
    row["result"]["message"]["error"] = json!({"message": "failed"});
    assert_eq!(
        http.parse_item(&row),
        Err(BatchItemError::InvalidResponse { usage })
    );
}

#[test]
fn item_refusals_transient_failures_and_incomplete_replies_remain_distinct() {
    let (s, http) = server(GenerationModel::Gpt6Luna, vec![]);
    for status in [400, 413, 422, 408, 429, 500, 503] {
        let row = json!({"response":{"status_code":status,"body":{"usage":{"prompt_tokens":7}}}});
        let error = http.parse_item(&row).unwrap_err();
        let usage = TokenUsage {
            input_tokens: Some(7),
            ..TokenUsage::default()
        };
        if matches!(status, 400 | 413 | 422) {
            assert_eq!(
                error,
                BatchItemError::Refused {
                    status: Some(status),
                    usage
                }
            );
        } else {
            assert_eq!(
                error,
                BatchItemError::Retryable {
                    end: BatchItemEnd::ProviderError,
                    usage
                }
            );
        }
    }
    assert!(s.requests().is_empty());
    let (s, http) = server(GenerationModel::ClaudeHaiku55, vec![]);
    for (code, end) in [
        ("expired", BatchItemEnd::Expired),
        ("canceled", BatchItemEnd::Cancelled),
    ] {
        assert!(
            matches!(http.parse_item(&json!({"result":{"type":code}})),Err(BatchItemError::Retryable{end:e,..}) if e==end)
        );
    }
    for code in [
        "rate_limit_error",
        "overloaded_error",
        "api_error",
        "invalid_request_error",
        "request_too_large",
    ] {
        let err = http
            .parse_item(&json!({"result":{"type":"errored","error":{"error":{"type":code}}}}))
            .unwrap_err();
        if matches!(code, "invalid_request_error" | "request_too_large") {
            assert!(matches!(err, BatchItemError::Refused { .. }));
        } else {
            assert!(matches!(
                err,
                BatchItemError::Retryable {
                    end: BatchItemEnd::ProviderError,
                    ..
                }
            ));
        }
    }
    assert!(matches!(
        http.parse_item(&json!({"result":{"type":"succeeded","message":{}}})),
        Err(BatchItemError::InvalidResponse { .. })
    ));
    assert!(s.requests().is_empty());
}

#[test]
fn both_providers_cancel_with_an_empty_post() {
    for model in [GenerationModel::Gpt6Luna, GenerationModel::ClaudeHaiku55] {
        let (s, http) = server(model, vec![Canned::json(200, "{}")]);
        http.cancel_batch(&receipt(model), &Cancel::new()).unwrap();
        let calls = s.requests();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].method, "POST");
        assert_eq!(
            calls[0].path,
            format!("{}/batch-1/cancel", http.batch_path())
        );
        assert!(calls[0].body.is_empty());
    }
}

#[test]
fn anthropic_recovery_checks_later_candidates_after_invalid_responses() {
    let model = GenerationModel::ClaudeHaiku55;
    let query = RecoveryQuery {
        submission: SubmissionId::random(),
        started_at: 0,
        ended_at: 2000,
        exclude: &[],
    };
    for (status, endpoint) in [
        ("ended", Some("bad url")),
        ("ended", Some("https://other.test/results")),
        ("unknown", None),
        ("ended", None),
    ] {
        let compressed = status == "ended" && endpoint.is_none();
        for owned in [false, true] {
            let server = TestServer::with_responses(|base| {
                let row = |id: &str, status: &str, url: &str| {
                    json!({
                        "id":id, "created_at":"1970-01-01T00:00:01Z",
                        "processing_status":status, "results_url":url
                    })
                };
                let url = format!("{base}/results");
                let mut rows = vec![row("batch", status, endpoint.unwrap_or(&url))];
                if owned {
                    rows.push(row("owned", "ended", &format!("{base}/owned")));
                }
                let page = json!({"has_more":false,"data":rows});
                let mut responses = vec![Canned::json(200, &page.to_string())];
                if compressed {
                    let mut response = Canned::json(200, "{}");
                    response.headers.push(("content-encoding", "gzip".into()));
                    responses.push(response);
                }
                if owned {
                    let id = custom_id(query.submission, RequestId::random());
                    responses.push(Canned::json(200, &json!({"custom_id":id}).to_string()));
                }
                responses
            });
            let http =
                HttpGenerator::new_for_test(model, ApiKey::new("test").unwrap(), server.url());
            let result = http.recover(&query, &Cancel::new());
            if owned {
                assert!(
                    matches!(&result, Ok(Recovery::Found(r)) if r.batch_id() == "owned"),
                    "{status} {endpoint:?}: {result:?}"
                );
            } else {
                assert_eq!(result, Err(INVALID.into()), "{status} {endpoint:?}");
            }
            assert_eq!(
                server.requests().len(),
                1 + usize::from(compressed) + usize::from(owned)
            );
        }
    }
}

#[test]
fn result_line_limit_excludes_lf_and_crlf() {
    let model = GenerationModel::Gpt6Luna;
    let r = receipt(model);
    let row = json!({"custom_id":custom_id(r.submission,RequestId::random()),"error":{"code":"batch_expired"}}).to_string();
    for ending in ["\r\n", "\n", ""] {
        for excess in [0, 1] {
            let width = 16 * 1024 * 1024 + excess;
            let mut body = row.clone();
            body.extend(std::iter::repeat_n(' ', width - body.len()));
            body.push_str(ending);
            let (_s, http) = server(
                model,
                vec![
                    Canned::json(200, r#"{"status":"completed","output_file_id":"out"}"#),
                    Canned::json(200, &body),
                ],
            );
            let expected = if excess == 0 {
                Ok(BatchResults::Stopped)
            } else {
                Err(INVALID.into())
            };
            assert_eq!(
                http.results(&r, &mut |_| ControlFlow::Break(()), &Cancel::new()),
                expected,
                "{ending:?}, {width}"
            );
        }
    }
}

#[test]
fn file_ids_have_the_same_length_limit_in_results_and_receipts() {
    let (_s, http) = server(GenerationModel::Gpt6Luna, vec![]);
    assert!(http.file_url(&"a".repeat(256), true).is_ok());
    assert_eq!(http.file_url(&"a".repeat(257), true), Err(INVALID.into()));
}

#[test]
fn malformed_upload_id_stops_before_batch_creation() {
    let (server, http) = server(
        GenerationModel::Gpt6Luna,
        vec![
            Canned::json(200, r#"{"id":"invalid/id"}"#),
            Canned::json(200, r#"{"id":"batch1"}"#),
        ],
    );
    let req = request(http.model);
    let result = http.submit(
        SubmissionId::random(),
        &[BatchItem {
            request_id: RequestId::random(),
            request: &req,
        }],
        &Cancel::new(),
    );
    assert_eq!(result, Err(SubmitError::Unknown(INVALID.into())));
    let calls = server.requests();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].path, "/v1/files");
}

#[test]
fn bom_is_accepted_only_at_the_start_of_each_json_response_or_result_file() {
    let model = GenerationModel::Gpt6Luna;
    let r = receipt(model);
    let ids = [RequestId::random(), RequestId::random()];
    let lines = ids
        .map(|id| json!({"custom_id":custom_id(r.submission,id),"error":{"code":"batch_expired"}}));
    let status =
        "\u{feff}{\"status\":\"completed\",\"output_file_id\":\"out\",\"error_file_id\":\"err\"}";
    for (suffix, expected) in [
        ("", Ok(BatchResults::Complete)),
        ("\n\u{feff}{}", Err(INVALID.into())),
    ] {
        let (_server, http) = server(
            model,
            vec![
                Canned::json(200, status),
                Canned::json(200, &format!("\u{feff}{}", lines[0])),
                Canned::json(200, &format!("\u{feff}{}{suffix}", lines[1])),
            ],
        );
        let mut seen = Vec::new();
        let result = http.results(
            &r,
            &mut |item| {
                seen.push(item.request_id);
                ControlFlow::Continue(())
            },
            &Cancel::new(),
        );
        assert_eq!(seen, ids);
        assert_eq!(result, expected);
    }
}

#[test]
fn anthropic_results_distinguish_malformed_details_from_expiry() {
    let model = GenerationModel::ClaudeHaiku55;
    for (details, expected) in [
        (json!({"processing_status":"ended"}), Err(INVALID.into())),
        (
            json!({"processing_status":"ended","results_url":42}),
            Err(INVALID.into()),
        ),
        (
            json!({"processing_status":"ended","results_url":null}),
            Ok(BatchResults::Expired),
        ),
    ] {
        let (server, http) = server(model, vec![Canned::json(200, &details.to_string())]);
        assert_eq!(
            http.results(
                &receipt(model),
                &mut |_| panic!("unexpected result"),
                &Cancel::new()
            ),
            expected,
            "{details}"
        );
        assert_eq!(server.requests().len(), 1);
    }
}

#[test]
fn openai_malformed_file_ids_fail_before_fetching_or_deleting_files() {
    let model = GenerationModel::Gpt6Luna;
    for bad_id in [json!(42), json!("bad/id")] {
        let details = json!({"status":"completed","output_file_id":"out","error_file_id":bad_id});
        for delete in [false, true] {
            let (server, http) = server(
                model,
                vec![
                    Canned::json(200, &details.to_string()),
                    Canned::json(200, ""),
                    Canned::json(200, ""),
                ],
            );
            let cancel = Cancel::new();
            let result = if delete {
                http.delete(&receipt(model), &cancel)
            } else {
                http.results(
                    &receipt(model),
                    &mut |_| panic!("unexpected result"),
                    &cancel,
                )
                .map(|_| ())
            };
            assert_eq!(result, Err(INVALID.into()), "delete={delete}, {details}");
            assert_eq!(server.requests().len(), 1, "delete={delete}, {details}");
        }
    }
}

#[test]
fn recovery_finds_the_batch_when_the_clock_moved_back_during_submission() {
    let submission = SubmissionId::random();
    let query = RecoveryQuery {
        submission,
        started_at: 30 * 60_000,
        ended_at: 0,
        exclude: &[],
    };
    let batch = json!({
        "has_more": false,
        "data": [{"id":"owned", "created_at":28 * 60, "metadata":{"submission_id":submission.to_string()}}]
    });
    let (server, http) = server(
        GenerationModel::Gpt6Luna,
        vec![
            Canned::json(200, &batch.to_string()),
            Canned::json(200, r#"{"has_more":false,"data":[]}"#),
        ],
    );
    let result = http.recover(&query, &Cancel::new()).unwrap();
    assert!(
        matches!(&result, Recovery::Found(r) if r.batch_id() == "owned"),
        "{result:?}"
    );
    assert_eq!(server.requests().len(), 1);
}

#[test]
fn recovery_rejects_a_malformed_input_file_id() {
    let submission = SubmissionId::random();
    let page = json!({"has_more":false, "data":[{
        "id":"owned", "created_at":0, "input_file_id":42,
        "metadata":{"submission_id":submission.to_string()}
    }]});
    let (_server, http) = server(
        GenerationModel::Gpt6Luna,
        vec![Canned::json(200, &page.to_string())],
    );
    let query = RecoveryQuery {
        submission,
        started_at: 0,
        ended_at: 0,
        exclude: &[],
    };
    assert_eq!(http.recover(&query, &Cancel::new()), Err(INVALID.into()));
}

#[test]
fn anthropic_recovery_requires_readable_evidence_after_grace() {
    let query = RecoveryQuery {
        submission: SubmissionId::random(),
        started_at: 0,
        ended_at: 1000,
        exclude: &[],
    };
    let foreign = json!({"custom_id": custom_id(SubmissionId::random(), RequestId::random())});
    for (body, expected) in [
        ("bad json\n".into(), Err(INVALID.into())),
        ("x".repeat(16 * 1024 * 1024 + 2), Err(INVALID.into())),
        (String::new(), Err(INVALID.into())),
        ("{}".into(), Err(INVALID.into())),
        (r#"{"custom_id":null}"#.into(), Err(INVALID.into())),
        (r#"{"custom_id":42}"#.into(), Err(INVALID.into())),
        (foreign.to_string(), Ok(Recovery::NotFound)),
        (
            json!({"custom_id":"foreign"}).to_string(),
            Ok(Recovery::NotFound),
        ),
    ] {
        let server = TestServer::with_responses(|base| {
            let page = json!({"data":[{
                "id":"candidate", "created_at":"1970-01-01T00:00:01Z",
                "processing_status":"ended", "results_url":format!("{base}/results")
            }],"has_more":false});
            vec![
                Canned::json(200, &page.to_string()),
                Canned::json(200, &body),
            ]
        });
        let http = HttpGenerator::new_for_test(
            GenerationModel::ClaudeHaiku55,
            ApiKey::new("test").unwrap(),
            server.url(),
        );
        assert_eq!(http.recover(&query, &Cancel::new()), expected);
    }
}

#[test]
fn results_deliver_valid_items_across_files_before_reporting_malformed_lines() {
    let model = GenerationModel::Gpt6Luna;
    let receipt = receipt(model);
    let requests = [1, 2, 3].map(|n| RequestId::from_bytes([n; 16]));
    let [first, second, third] = requests.map(|id| custom_id(receipt.submission, id));
    let success = |id: String| {
        json!({
            "custom_id":id,
            "response":{"status_code":200,"body":{"choices":[{"message":{"content":"ok"}}]}}
        })
    };
    let (first, second) = (success(first), success(second));
    let error = json!({"custom_id":third,"error":{"code":"batch_expired"}});
    for row in ["{", "{}", r#"{"custom_id":"not-an-id"}"#] {
        let output = format!("{first}\n{row}\n{second}");
        let (_server, http) = server(
            model,
            vec![
                Canned::json(
                    200,
                    r#"{"status":"completed","output_file_id":"out","error_file_id":"err"}"#,
                ),
                Canned::json(200, &output),
                Canned::json(200, &error.to_string()),
            ],
        );
        let mut delivered = Vec::new();
        let result = http.results(
            &receipt,
            &mut |item| {
                delivered.push(item.request_id);
                ControlFlow::Continue(())
            },
            &Cancel::new(),
        );
        assert_eq!(delivered, requests);
        assert_eq!(result, Err(INVALID.into()));
    }
}

#[test]
fn poll_treats_missing_batches_as_expired_only_for_anthropic() {
    for status in [404, 410] {
        for (model, expected) in [
            (
                GenerationModel::ClaudeHaiku55,
                Ok(BatchState::Ended(BatchEnd::Expired)),
            ),
            (
                GenerationModel::Gpt6Luna,
                Err(ApiErrorKind::HttpStatus(status).into()),
            ),
        ] {
            let (_server, http) = server(model, vec![Canned::json(status, "")]);
            assert_eq!(http.poll(&receipt(model), &Cancel::new()), expected);
        }
    }
}

#[test]
fn completed_items_require_an_output_file() {
    let model = GenerationModel::Gpt6Luna;
    for output in [json!({}), json!({"output_file_id":null})] {
        let mut details = output;
        details["status"] = json!("completed");
        details["request_counts"] = json!({"completed":1});
        let http = HttpGenerator::new(model, ApiKey::new("test").unwrap());
        assert_eq!(
            http.collect_results(
                &receipt(model),
                &details,
                &mut |_| panic!(),
                |_, _| panic!()
            ),
            Err(INVALID.into())
        );
    }
}

#[test]
fn partial_details_and_partial_result_files_are_rejected() {
    let model = GenerationModel::Gpt6Luna;
    let r = receipt(model);
    for (status, file_status) in [(206, 200), (200, 206)] {
        let (_server, http) = server(
            model,
            vec![
                Canned::json(status, r#"{"status":"completed","output_file_id":"out"}"#),
                Canned::json(
                    file_status,
                    &json!({"custom_id": custom_id(r.submission,RequestId::random())}).to_string(),
                ),
            ],
        );
        assert_eq!(
            http.results(&r, &mut |_| panic!(), &Cancel::new()),
            Err(INVALID.into())
        );
    }
}

#[test]
fn item_authentication_errors_do_not_count_as_invalid_responses() {
    let openai = HttpGenerator::new(GenerationModel::Gpt6Luna, ApiKey::new("test").unwrap());
    for status in [401, 403] {
        let row = json!({"response":{"status_code":status,"body":{"usage":{"prompt_tokens":7}}}});
        assert!(matches!(
            openai.parse_item(&row),
            Err(BatchItemError::Authentication {
                usage: TokenUsage {
                    input_tokens: Some(7),
                    ..
                }
            })
        ));
    }
    let anthropic =
        HttpGenerator::new(GenerationModel::ClaudeHaiku55, ApiKey::new("test").unwrap());
    for (http, row) in [
        (&openai, json!({"error":{"code":"authentication_error"}})),
        (&openai, json!({"error":{"code":"invalid_api_key"}})),
        (
            &anthropic,
            json!({"result":{"type":"errored","error":{"type":"error","error":{"type":"permission_error"}}}}),
        ),
        (
            &anthropic,
            json!({"result":{"type":"errored","error":{"type":"permission_error"}}}),
        ),
        (
            &openai,
            json!({"response":{"body":{"error":{"type":"authentication_error"}}}}),
        ),
        (
            &anthropic,
            json!({"result":{"type":"errored","error":{"error":{"type":"authentication_error"}}}}),
        ),
    ] {
        assert!(matches!(
            http.parse_item(&row),
            Err(BatchItemError::Authentication { .. })
        ));
    }
}

#[test]
fn listing_started_before_grace_cannot_prove_absence_after_grace() {
    let http = HttpGenerator::new(GenerationModel::Gpt6Luna, ApiKey::new("test").unwrap());
    let query = RecoveryQuery {
        submission: SubmissionId::random(),
        started_at: 0,
        ended_at: 1_000,
        exclude: &[],
    };
    // Simulate an empty response arriving long after grace. Any attempt
    // to list or remove files would encounter cancellation.
    let start = query.ended_at + 5 * 60 * 1000 - 1;
    let cancel = Cancel::new();
    cancel.cancel();
    assert_eq!(
        http.recover_unlisted(&query, &cancel, start, false),
        Ok(Recovery::NotYetKnown)
    );
    assert_eq!(
        http.recover_unlisted(&query, &cancel, start + 1, false),
        Err(ApiErrorKind::Cancelled.into())
    );
}

#[test]
fn json_syntax_error_does_not_interrupt_either_result_file() {
    let model = GenerationModel::Gpt6Luna;
    let http = HttpGenerator::new(model, ApiKey::new("test").unwrap());
    let receipt = receipt(model);
    let details = json!({"status":"completed","output_file_id":"out","error_file_id":"err"});
    let requests = [RequestId::random(), RequestId::random()];
    let mut delivered = Vec::new();
    let result = http.collect_results(&receipt, &details, &mut |item| {
        delivered.push(item.request_id);
        ControlFlow::Continue(())
    }, |url, visit| {
        let id = if url.path() == "/v1/files/out/content" {
            assert!(visit(b"{")?.is_continue());
            requests[0]
        } else {
            assert_eq!(url.path(), "/v1/files/err/content");
            requests[1]
        };
        let line = json!({"custom_id":custom_id(receipt.submission,id),"error":{"code":"batch_expired"}});
        assert!(visit(line.to_string().as_bytes())?.is_continue());
        Ok(LineEnd::Eof)
    });
    assert_eq!(delivered, requests);
    assert_eq!(result, Err(INVALID.into()));
}
