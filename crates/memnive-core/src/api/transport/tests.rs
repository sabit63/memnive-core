use super::super::test_server::{Canned, TestServer};
use super::*;

fn post<'a>(url: &'a Url, api_key: Option<&'a ApiKey>, limit: usize) -> Post<'a> {
    Post {
        url,
        body: r#"{"hello":"world"}"#.to_owned(),
        auth: Auth::bearer(api_key),
        headers: &[],
        timeout: Duration::from_secs(5),
        limit,
    }
}

fn url(server: &TestServer, path: &str) -> Url {
    Url::parse(&format!("{}{path}", server.url())).unwrap()
}

#[test]
fn a_post_sends_json_with_the_bearer_token_and_returns_the_body() {
    let server = TestServer::start(vec![Canned::json(200, r#"{"ok":true}"#)]);
    let key = ApiKey::new("sk-test").unwrap();
    let url = url(&server, "/v1/chat/completions");
    let body = post_json(post(&url, Some(&key), 1024), &Cancel::new()).unwrap();
    assert_eq!(body, br#"{"ok":true}"#);
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/v1/chat/completions");
    assert_eq!(request.body, r#"{"hello":"world"}"#);
    assert_eq!(request.header("authorization"), Some("Bearer sk-test"));
    assert_eq!(request.header("content-type"), Some("application/json"));
    assert_eq!(request.header("accept"), Some("application/json"));
    assert_eq!(request.header("accept-encoding"), None);
}

#[test]
fn a_post_can_send_the_key_as_x_api_key_with_further_headers() {
    let server = TestServer::start(vec![Canned::json(200, "{}")]);
    let key = ApiKey::new("sk-ant-test").unwrap();
    let url = url(&server, "/v1/messages");
    let mut request = post(&url, None, 1024);
    request.auth = Auth::XApiKey(&key);
    request.headers = &[("anthropic-version", "2026-10-21")];
    post_json(request, &Cancel::new()).unwrap();
    let sent = &server.requests()[0];
    assert_eq!(sent.header("x-api-key"), Some("sk-ant-test"));
    assert_eq!(sent.header("anthropic-version"), Some("2026-10-21"));
    assert_eq!(sent.header("authorization"), None);
}

#[test]
fn a_post_without_a_key_sends_no_authorization() {
    let server = TestServer::start(vec![Canned::json(200, "{}")]);
    let url = url(&server, "/");
    post_json(post(&url, None, 1024), &Cancel::new()).unwrap();
    assert_eq!(server.requests()[0].header("authorization"), None);
}

#[test]
fn statuses_outside_2xx_fail_before_the_body_is_read() {
    for (status, kind) in [
        (401, ApiErrorKind::Authentication),
        (403, ApiErrorKind::Authentication),
        (302, ApiErrorKind::HttpStatus(302)),
        (429, ApiErrorKind::HttpStatus(429)),
        (500, ApiErrorKind::HttpStatus(500)),
    ] {
        let mut canned = Canned::json(status, "{}");
        canned
            .headers
            .push(("location", "http://127.0.0.1:1/".to_owned()));
        let server = TestServer::start(vec![canned]);
        let url = url(&server, "/");
        assert_eq!(post_json(post(&url, None, 1024), &Cancel::new()), Err(kind));
        assert_eq!(server.requests().len(), 1, "redirects are not followed");
    }
}

#[test]
fn bodies_over_the_limit_empty_or_compressed_are_invalid() {
    let mut gzip = Canned::json(200, "{}");
    gzip.headers.push(("content-encoding", "gzip".to_owned()));
    let mut chunked = Canned::json(200, &"x".repeat(2048));
    chunked.chunked = true;
    let mut empty_chunked = Canned::json(200, "");
    empty_chunked.chunked = true;
    for canned in [
        Canned::json(200, &"x".repeat(1025)),
        chunked,
        Canned::json(204, ""),
        Canned::json(200, ""),
        empty_chunked,
        gzip,
    ] {
        let server = TestServer::start(vec![canned]);
        let url = url(&server, "/");
        assert_eq!(
            post_json(post(&url, None, 1024), &Cancel::new()),
            Err(ApiErrorKind::InvalidResponse)
        );
    }
    let mut identity = Canned::json(200, "{}");
    identity
        .headers
        .push(("content-encoding", "identity".to_owned()));
    let server = TestServer::start(vec![identity, Canned::json(200, &"x".repeat(1024))]);
    let url = url(&server, "/");
    assert_eq!(
        post_json(post(&url, None, 1024), &Cancel::new()).unwrap(),
        b"{}"
    );
    assert_eq!(
        post_json(post(&url, None, 1024), &Cancel::new())
            .unwrap()
            .len(),
        1024
    );
}

#[test]
fn a_closed_port_is_a_connection_failure() {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let url = Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();
    assert_eq!(
        post_json(post(&url, None, 1024), &Cancel::new()),
        Err(ApiErrorKind::Connection)
    );
}

#[test]
fn a_slow_response_times_out() {
    let mut slow = Canned::json(200, "{}");
    slow.delay = Duration::from_secs(3);
    let server = TestServer::start(vec![slow]);
    let url = url(&server, "/");
    let mut request = post(&url, None, 1024);
    request.timeout = Duration::from_millis(200);
    let started = Instant::now();
    assert_eq!(
        post_json(request, &Cancel::new()),
        Err(ApiErrorKind::Timeout)
    );
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[test]
fn cancellation_at_receive_completion_wins_over_success() {
    let cancel = Cancel::new();
    let result = receive(&cancel, Duration::from_secs(5), async {
        cancel.cancel();
        Ok(())
    });
    assert_eq!(result, Err(ApiErrorKind::Cancelled));
}

#[test]
fn a_short_header_timeout_preserves_the_full_body_deadline() {
    let mut slow = Canned::json(200, "{}");
    slow.delay = Duration::from_secs(1);
    let server = TestServer::start(vec![slow]);
    let cancel = Cancel::new();
    let total = Duration::from_secs(5);
    let get = |server: &TestServer, headers| {
        Body::open(
            client().unwrap().get(url(server, "/")),
            Auth::None,
            &cancel,
            1024,
            headers,
            total,
        )
    };
    assert_eq!(
        get(&server, Duration::from_millis(50)).err(),
        Some(ApiErrorKind::Timeout)
    );

    let server = TestServer::start(vec![Canned::json(200, "{}")]);
    let start = Instant::now();
    let body = get(&server, Duration::from_secs(1)).unwrap();
    assert!(body.deadline >= start + total);
    assert_eq!(body.bytes(&cancel).unwrap(), b"{}");
}

#[test]
fn cancellation_at_an_expired_body_deadline_wins_over_timeout() {
    let server = TestServer::start(vec![Canned::json(200, "{}")]);
    let cancel = Cancel::new();
    let request = client().unwrap().get(url(&server, "/"));
    let mut body = Body::open(
        request,
        Auth::None,
        &cancel,
        1024,
        Duration::from_secs(5),
        Duration::from_secs(5),
    )
    .unwrap();
    body.deadline = Instant::now();
    assert_eq!(body.chunk(&cancel).err(), Some(ApiErrorKind::Timeout));
    cancel.cancel();
    assert_eq!(body.bytes(&cancel), Err(ApiErrorKind::Cancelled));
}

#[test]
fn raising_the_flag_stops_a_call_in_flight() {
    let mut slow = Canned::json(200, "{}");
    slow.delay = Duration::from_secs(3);
    let server = TestServer::start(vec![slow]);
    let url = url(&server, "/");
    let cancel = Cancel::new();
    let raiser = cancel.clone();
    let thread = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        raiser.cancel();
    });
    let started = Instant::now();
    assert_eq!(
        post_json(post(&url, None, 1024), &cancel),
        Err(ApiErrorKind::Cancelled)
    );
    assert!(started.elapsed() < Duration::from_secs(2));
    thread.join().unwrap();
}

#[test]
fn a_raised_flag_sends_nothing() {
    let server = TestServer::start(vec![Canned::json(200, "{}")]);
    let url = url(&server, "/");
    let cancel = Cancel::new();
    cancel.cancel();
    assert_eq!(
        post_json(post(&url, None, 1024), &cancel),
        Err(ApiErrorKind::Cancelled)
    );
    assert!(server.requests().is_empty());
}

#[test]
fn calls_work_from_spawn_blocking_of_another_runtime() {
    let server = TestServer::start(vec![Canned::json(200, "{}")]);
    let url = url(&server, "/");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let body = runtime.block_on(async move {
        tokio::task::spawn_blocking(move || post_json(post(&url, None, 1024), &Cancel::new()))
            .await
            .unwrap()
    });
    assert_eq!(body.unwrap(), b"{}");
}

#[test]
fn calls_from_many_threads_share_the_client() {
    let server = TestServer::start((0..8).map(|_| Canned::json(200, "{}")).collect());
    let url = url(&server, "/");
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                assert_eq!(
                    post_json(post(&url, None, 1024), &Cancel::new()).unwrap(),
                    b"{}"
                );
            });
        }
    });
    assert_eq!(server.requests().len(), 8);
}

#[test]
fn synchronous_line_delivery_does_not_spend_the_transfer_budget() {
    let server = TestServer::start(vec![Canned::json(200, "{}\n{}\n")]);
    let cancel = Cancel::new();
    let mut body = Body::open(
        client().unwrap().get(url(&server, "/")),
        Auth::None,
        &cancel,
        1024,
        Duration::from_secs(5),
        Duration::from_secs(5),
    )
    .unwrap();
    body.deadline = Instant::now() + Duration::from_millis(200);
    let mut calls = 0;
    let end = body
        .lines(&cancel, |_| {
            calls += 1;
            if calls == 1 {
                std::thread::sleep(Duration::from_millis(250));
            }
            Ok(std::ops::ControlFlow::Continue(()))
        })
        .unwrap();
    assert!(matches!(end, LineEnd::Eof));
    assert_eq!(calls, 2);
}

#[test]
fn a_partial_response_is_not_a_complete_body() {
    assert_eq!(
        validate_status(&Method::GET, StatusCode::PARTIAL_CONTENT),
        Err(ApiErrorKind::InvalidResponse)
    );
}

#[test]
fn delivery_preserves_the_remaining_time_without_resetting_it() {
    let before = Instant::now();
    let mut deadline = before + Duration::from_secs(3);
    let delay = Duration::from_millis(10);
    let flow = deliver_line(&Cancel::new(), &mut deadline, || {
        std::thread::sleep(delay);
        Ok(std::ops::ControlFlow::Continue(()))
    })
    .unwrap();
    assert!(flow.is_continue());
    assert!(deadline >= before + Duration::from_secs(3) + delay);
    assert!(deadline <= Instant::now() + Duration::from_secs(3));
}
