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
        assert_eq!(http.check(&[]), Err(BatchRefusal::Empty));
        assert_eq!(http.check(&[item, item]), Err(BatchRefusal::DuplicateKey));
        let mut bad = req.clone();
        bad.response_schema = "bad";
        assert_eq!(
            http.check(&[BatchItem {
                request_id: id,
                request: &bad
            }]),
            Err(BatchRefusal::InvalidSchema)
        );
        bad.input_limit_bytes -= 1;
        assert_eq!(
            http.check(&[BatchItem {
                request_id: id,
                request: &bad
            }]),
            Err(BatchRefusal::InputLimitMismatch)
        );
        let cancel = Cancel::new();
        cancel.cancel();
        assert!(matches!(
            http.submit(sub, &[item], &cancel),
            Err(SubmitError::NotSent(_))
        ));
        assert!(server.requests().is_empty());
        let receipt = http.submit(sub, &[item], &Cancel::new()).unwrap();
        assert_eq!(
            BatchReceipt::from_bytes(&receipt.to_bytes()).unwrap(),
            receipt
        );
        let calls = server.requests();
        let line = if openai {
            assert_eq!(calls[0].path, "/v1/files");
            assert!(calls[0].body.contains("90000"));
            let b: Value = serde_json::from_str(&calls[1].body).unwrap();
            assert_eq!(b["output_expires_after"]["seconds"], 259200);
            calls[0]
                .body
                .lines()
                .find(|l| l.starts_with('{'))
                .unwrap()
                .to_owned()
        } else {
            let b: Value = serde_json::from_str(&calls[0].body).unwrap();
            b["requests"][0].to_string()
        };
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(ids(&v["custom_id"]), Some((sub, id)));
        assert_eq!(
            v[if openai { "body" } else { "params" }],
            serde_json::from_str::<Value>(&http.request_body(&req, json!({}))).unwrap()
        );
        assert_eq!(http.item_wire_bytes(&item).unwrap(), line.len() + 1);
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
    let status = r#"{"status":"cancelled","output_file_id":"out","error_file_id":"err"}"#;
    let id = RequestId::from_bytes([251; 16]);
    let success = json!({"custom_id":custom_id(r.submission,id),"response":{"status_code":200,"body":{"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":5}}}});
    let mut alien = success.clone();
    alien["custom_id"] = json!(custom_id(SubmissionId::random(), id));
    let lines = format!("{alien}\n{success}\n{success}\n");
    let fail = json!({"custom_id":custom_id(r.submission,RequestId::random()),"response":{"status_code":429,"body":{"usage":{"prompt_tokens":9}}}});
    let (server, http) = server(
        model,
        vec![
            Canned::json(200, status),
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

#[test]
fn result_stream_distinguishes_stop_expiry_empty_and_truncation() {
    let model = GenerationModel::Gpt6Luna;
    let r = receipt(model);
    let line = json!({"custom_id":custom_id(r.submission,RequestId::random()),"error":{"code":"batch_expired"}});
    for (status, body, want) in [
        (200, format!("{line}\n"), Ok(BatchResults::Stopped)),
        (410, "".into(), Ok(BatchResults::Expired)),
        (200, String::new(), Ok(BatchResults::Complete)),
        (200, line.to_string(), Ok(BatchResults::Stopped)),
        (200, "{".into(), Err(ApiError::from(INVALID))),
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
        ended_at: Some(2000),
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
    let (s, http) = server(
        model,
        vec![
            Canned::json(200, empty),
            Canned::json(200, &files.to_string()),
        ],
    );
    assert_eq!(
        http.recover(
            &RecoveryQuery {
                ended_at: Some(chrono::Utc::now().timestamp_millis()),
                ..query
            },
            &Cancel::new()
        ),
        Ok(Recovery::NotYetKnown)
    );
    assert_eq!(s.requests().len(), 2);
    let (s, http) = server(model, vec![Canned::json(200, &first.to_string()); 10]);
    assert!(http.recover(&query, &Cancel::new()).is_err());
    assert_eq!(s.requests().len(), 10);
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
fn anthropic_recovery_excludes_known_batches_and_skips_unrelated_results() {
    let model = GenerationModel::ClaudeHaiku55;
    let known = receipt(model);
    let submission = SubmissionId::random();
    let query = RecoveryQuery {
        submission,
        started_at: 0,
        ended_at: Some(1000),
        exclude: &[&known],
    };
    let server = TestServer::with_responses(|base| {
        let row = |id: &str, status: &str, url: Option<String>| json!({"id":id,"created_at":"1970-01-01T00:00:01Z","processing_status":status,"results_url":url});
        let page = json!({"data":[row(known.batch_id(),"in_progress",None),row("gone","ended",None),
            row("foreign","ended",Some(format!("{base}/foreign"))),row("missing","ended",Some(format!("{base}/missing"))),
            row("owned","ended",Some(format!("{base}/owned")))],"has_more":false});
        let first = json!({"custom_id":custom_id(submission,RequestId::random())});
        vec![
            Canned::json(200, &page.to_string()),
            Canned::json(200, "bad json\n"),
            Canned::json(410, ""),
            Canned::json(200, &format!("{first}\nunread garbage\n")),
        ]
    });
    let http = HttpGenerator::new_for_test(model, ApiKey::new("test").unwrap(), server.url());
    let found = http.recover(&query, &Cancel::new()).unwrap();
    assert!(matches!(found,Recovery::Found(r) if r.batch_id()=="owned"));
    assert_eq!(server.requests().len(), 4);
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
        let bytes = sum + if http.openai() { 0 } else { 14 };
        assert_eq!(http.pack(sub, &items, bytes, |_| {}), Ok(()));
        assert_eq!(
            http.pack(sub, &items, bytes - 1, |_| {}),
            Err(BatchRefusal::TooLarge)
        );
        let many = vec![items[0]; http.max_items() + 1];
        assert_eq!(http.check(&many), Err(BatchRefusal::TooManyItems));
        assert!(s.requests().is_empty());
    }
}

#[test]
fn item_refusals_transient_failures_and_incomplete_replies_remain_distinct() {
    let (s, http) = server(GenerationModel::Gpt6Luna, vec![]);
    for status in [400, 422, 408, 429, 500, 503] {
        let row = json!({"response":{"status_code":status,"body":{"usage":{"prompt_tokens":7}}}});
        let error = http.parse_item(&row).unwrap_err();
        let usage = TokenUsage {
            input_tokens: Some(7),
            ..TokenUsage::default()
        };
        if matches!(status, 400 | 422) {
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
    ] {
        let err = http
            .parse_item(&json!({"result":{"type":"errored","error":{"error":{"type":code}}}}))
            .unwrap_err();
        if code == "invalid_request_error" {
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
