//! Shared, cancellable HTTP transport with bounded JSON and streaming JSONL responses.
//!
//! Every HTTP implementation shares one client and one small runtime that
//! live for the process. A call blocks the calling thread; dropping the
//! request when the flag is raised or the timeout passes closes it.

use std::sync::OnceLock;
use std::time::Duration;

use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_ENCODING, CONTENT_TYPE, HeaderValue};
use reqwest::{Client, StatusCode};
use tokio::runtime::Runtime;
use url::Url;

use super::{ApiErrorKind, ApiKey};
use crate::cancel::{CANCEL_POLL, Cancel};

struct Transport {
    runtime: Runtime,
    client: Client,
}

/// The shared client, or `None` when it could not be built.
fn transport() -> Option<&'static Transport> {
    static TRANSPORT: OnceLock<Option<Transport>> = OnceLock::new();
    TRANSPORT
        .get_or_init(|| {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .thread_name("memnive-core-http")
                .enable_all()
                .build()
                .ok()?;
            // No compression is asked for or decoded, even when another
            // crate in the build enables a reqwest compression feature.
            let builder = Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .no_gzip()
                .no_brotli()
                .no_deflate()
                .no_zstd();
            // The tests talk to 127.0.0.1 and must not go through a proxy
            // set in the environment.
            #[cfg(test)]
            let builder = builder.no_proxy();
            let client = builder.build().ok()?;
            Some(Transport { runtime, client })
        })
        .as_ref()
}

/// How a request carries the API key.
#[derive(Clone, Copy, Debug)]
pub(super) enum Auth<'a> {
    /// No key.
    None,
    /// `Authorization: Bearer <key>`.
    Bearer(&'a ApiKey),
    /// `x-api-key: <key>`, as the Anthropic API expects.
    XApiKey(&'a ApiKey),
}

impl<'a> Auth<'a> {
    /// A bearer token when there is a key.
    pub(super) fn bearer(key: Option<&'a ApiKey>) -> Self {
        key.map_or(Self::None, Self::Bearer)
    }
}

/// A JSON request to send.
pub(super) struct Post<'a> {
    /// The full URL of the API.
    pub url: &'a Url,
    /// The JSON body.
    pub body: String,
    /// How the API key is sent.
    pub auth: Auth<'a>,
    /// Further headers the API requires, such as its version.
    pub headers: &'static [(&'static str, &'static str)],
    /// The time from sending to the end of the response.
    pub timeout: Duration,
    /// The most bytes of response body.
    pub limit: usize,
}

/// Sends `post` and returns the bytes of a 2xx response body.
///
/// The status is checked before the body is read: 401 and 403 are
/// [`ApiErrorKind::Authentication`] and any other status outside 2xx is
/// [`ApiErrorKind::HttpStatus`]. A 2xx response with an empty body, with a
/// `Content-Encoding` other than `identity`, or with more than `limit`
/// bytes is [`ApiErrorKind::InvalidResponse`]. Once the flag is raised the
/// call returns [`ApiErrorKind::Cancelled`], even if the response arrived.
pub(super) fn post_json(post: Post<'_>, cancel: &Cancel) -> Result<Vec<u8>, ApiErrorKind> {
    if cancel.is_cancelled() {
        return Err(ApiErrorKind::Cancelled);
    }
    let transport = transport().ok_or(ApiErrorKind::Connection)?;
    let Post {
        url,
        body,
        auth,
        headers,
        timeout,
        limit,
    } = post;
    let result = transport.runtime.block_on(async {
        let call = send(&transport.client, url, body, auth, headers, limit);
        tokio::select! {
            biased;
            () = raised(cancel) => Err(ApiErrorKind::Cancelled),
            () = tokio::time::sleep(timeout) => Err(ApiErrorKind::Timeout),
            result = call => result,
        }
    });
    // The flag may rise between two polls while the response completes.
    if cancel.is_cancelled() {
        return Err(ApiErrorKind::Cancelled);
    }
    result
}

/// Waits until the cancel flag is raised.
async fn raised(cancel: &Cancel) {
    while !cancel.is_cancelled() {
        tokio::time::sleep(CANCEL_POLL).await;
    }
}

async fn send(
    client: &Client,
    url: &Url,
    body: String,
    auth: Auth<'_>,
    headers: &[(&'static str, &'static str)],
    limit: usize,
) -> Result<Vec<u8>, ApiErrorKind> {
    let mut request = client
        .post(url.clone())
        .header(ACCEPT, "application/json")
        .header(CONTENT_TYPE, "application/json")
        .body(body);
    for &(name, value) in headers {
        request = request.header(name, value);
    }
    let request = authorize(request, auth)?;
    let mut response = request.send().await.map_err(|_| ApiErrorKind::Connection)?;
    validate(&response, limit)?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| ApiErrorKind::Connection)?
    {
        if chunk.len() > limit - bytes.len() {
            return Err(ApiErrorKind::InvalidResponse);
        }
        bytes.extend_from_slice(&chunk);
    }
    if bytes.is_empty() {
        return Err(ApiErrorKind::InvalidResponse);
    }
    Ok(bytes)
}

fn authorize(
    mut request: reqwest::RequestBuilder,
    auth: Auth<'_>,
) -> Result<reqwest::RequestBuilder, ApiErrorKind> {
    let key = match auth {
        Auth::None => None,
        Auth::Bearer(key) => Some((AUTHORIZATION.as_str(), key.bearer())),
        Auth::XApiKey(key) => Some(("x-api-key", key.0.clone())),
    };
    if let Some((name, key)) = key {
        let mut value = HeaderValue::from_str(&key).map_err(|_| ApiErrorKind::Connection)?;
        value.set_sensitive(true);
        request = request.header(name, value);
    }
    Ok(request)
}

fn validate(response: &reqwest::Response, limit: usize) -> Result<(), ApiErrorKind> {
    let status = response.status();
    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        return Err(ApiErrorKind::Authentication);
    }
    if !status.is_success() {
        return Err(ApiErrorKind::HttpStatus(status.as_u16()));
    }
    if compressed(response)
        || response
            .content_length()
            .is_some_and(|length| length > limit as u64)
    {
        return Err(ApiErrorKind::InvalidResponse);
    }
    Ok(())
}

pub(super) fn client() -> Result<&'static Client, ApiErrorKind> {
    Ok(&transport().ok_or(ApiErrorKind::Connection)?.client)
}

fn receive<T>(
    cancel: &Cancel,
    timeout: Duration,
    future: impl std::future::Future<Output = Result<T, reqwest::Error>>,
) -> Result<T, ApiErrorKind> {
    check_cancel(cancel)?;
    if timeout.is_zero() {
        return Err(ApiErrorKind::Timeout);
    }
    let result = transport()
        .ok_or(ApiErrorKind::Connection)?
        .runtime
        .block_on(async {
            tokio::select! {
                biased;
                () = raised(cancel) => Err(ApiErrorKind::Cancelled),
                () = tokio::time::sleep(timeout) => Err(ApiErrorKind::Timeout),
                result = future => result.map_err(|_| ApiErrorKind::Connection),
            }
        });
    // The receive may complete between two polls of the flag.
    check_cancel(cancel)?;
    result
}

fn check_cancel(cancel: &Cancel) -> Result<(), ApiErrorKind> {
    cancel.check().map_err(|_| ApiErrorKind::Cancelled)
}

/// How consumption of a JSONL response ended.
pub(super) enum LineEnd {
    Eof,
    Stopped,
    TooLong,
}

/// A bounded response reader. The runtime is entered only while receiving bytes.
pub(super) struct Body {
    response: reqwest::Response,
    deadline: std::time::Instant,
    remaining: usize,
}

impl Body {
    pub(super) fn open(
        request: reqwest::RequestBuilder,
        auth: Auth<'_>,
        cancel: &Cancel,
        limit: usize,
        header_timeout: Duration,
        total_timeout: Duration,
    ) -> Result<Self, ApiErrorKind> {
        let deadline = std::time::Instant::now() + total_timeout;
        let response = receive(
            cancel,
            header_timeout.min(total_timeout),
            authorize(request, auth)?.send(),
        )?;
        validate(&response, limit)?;
        check_cancel(cancel)?;
        Ok(Self {
            response,
            deadline,
            remaining: limit,
        })
    }

    fn chunk(&mut self, cancel: &Cancel) -> Result<Option<impl AsRef<[u8]> + use<>>, ApiErrorKind> {
        const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
        let timeout = self
            .deadline
            .saturating_duration_since(std::time::Instant::now())
            .min(READ_IDLE_TIMEOUT);
        let chunk = receive(cancel, timeout, self.response.chunk())?;
        if let Some(bytes) = &chunk {
            self.remaining = self
                .remaining
                .checked_sub(bytes.len())
                .ok_or(ApiErrorKind::InvalidResponse)?;
        }
        Ok(chunk)
    }

    pub(super) fn bytes(mut self, cancel: &Cancel) -> Result<Vec<u8>, ApiErrorKind> {
        let mut bytes = Vec::new();
        while let Some(chunk) = self.chunk(cancel)? {
            bytes.extend_from_slice(chunk.as_ref());
        }
        check_cancel(cancel)?;
        Ok(bytes)
    }

    /// Delivers bounded lines until EOF, an oversized line, or the sink stops.
    pub(super) fn lines(
        mut self,
        cancel: &Cancel,
        mut sink: impl FnMut(&[u8]) -> Result<std::ops::ControlFlow<()>, ApiErrorKind>,
    ) -> Result<LineEnd, ApiErrorKind> {
        const LINE_LIMIT: usize = 16 * 1024 * 1024;
        let mut deliver = |line: &[u8]| {
            check_cancel(cancel)?;
            let flow = sink(line);
            check_cancel(cancel)?;
            flow
        };
        let mut line = Vec::new();
        while let Some(chunk) = self.chunk(cancel)? {
            for part in chunk.as_ref().split_inclusive(|b| *b == b'\n') {
                if line.len() + part.len() > LINE_LIMIT + 2 {
                    return Ok(LineEnd::TooLong);
                }
                line.extend_from_slice(part);
                if let Some(payload) = line.strip_suffix(b"\n") {
                    let payload = payload.strip_suffix(b"\r").unwrap_or(payload);
                    if payload.len() > LINE_LIMIT {
                        return Ok(LineEnd::TooLong);
                    }
                    if deliver(payload)?.is_break() {
                        return Ok(LineEnd::Stopped);
                    }
                    line.clear();
                }
            }
        }
        if line.len() > LINE_LIMIT {
            return Ok(LineEnd::TooLong);
        }
        if !line.is_empty() {
            // A complete final JSON value may omit the optional trailing newline.
            if deliver(&line)?.is_break() {
                return Ok(LineEnd::Stopped);
            }
        }
        check_cancel(cancel)?;
        Ok(LineEnd::Eof)
    }
}

/// Whether the response names a content coding other than `identity`.
fn compressed(response: &reqwest::Response) -> bool {
    response
        .headers()
        .get_all(CONTENT_ENCODING)
        .iter()
        .any(|value| {
            value.to_str().map_or(true, |value| {
                value
                    .split(',')
                    .map(str::trim)
                    .any(|coding| !coding.is_empty() && !coding.eq_ignore_ascii_case("identity"))
            })
        })
}

#[cfg(test)]
mod tests {
    use super::super::test_server::{Canned, TestServer};
    use super::*;
    use std::time::Instant;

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
}
