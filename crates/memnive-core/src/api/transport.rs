//! Shared, cancellable HTTP transport with bounded JSON and streaming JSONL responses.
//!
//! Every HTTP implementation shares one client and one small runtime that
//! live for the process. A call blocks the calling thread; dropping the
//! request when the flag is raised or the timeout passes closes it.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_ENCODING, CONTENT_TYPE, HeaderValue};
use reqwest::{Client, Method, StatusCode};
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
    validate(&Method::POST, &response, limit)?;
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

fn validate_status(method: &Method, status: StatusCode) -> Result<(), ApiErrorKind> {
    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        return Err(ApiErrorKind::Authentication);
    }
    // Every GET requests the complete resource.
    if method == Method::GET && status == StatusCode::PARTIAL_CONTENT {
        return Err(ApiErrorKind::InvalidResponse);
    }
    if !status.is_success() {
        return Err(ApiErrorKind::HttpStatus(status.as_u16()));
    }
    Ok(())
}

fn validate(
    method: &Method,
    response: &reqwest::Response,
    limit: usize,
) -> Result<(), ApiErrorKind> {
    validate_status(method, response.status())?;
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
    deadline: Instant,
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
        let deadline = Instant::now() + total_timeout;
        let (client, request) = authorize(request, auth)?.build_split();
        let request = request.map_err(|_| ApiErrorKind::Connection)?;
        let method = request.method().clone();
        let response = receive(cancel, header_timeout.min(total_timeout), async {
            client.execute(request).await
        })?;
        validate(&method, &response, limit)?;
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
            .saturating_duration_since(Instant::now())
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
                    if deliver_line(cancel, &mut self.deadline, || sink(payload))?.is_break() {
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
            if deliver_line(cancel, &mut self.deadline, || sink(&line))?.is_break() {
                return Ok(LineEnd::Stopped);
            }
        }
        check_cancel(cancel)?;
        Ok(LineEnd::Eof)
    }
}

// Preserve the remaining transfer budget across synchronous delivery.
fn deliver_line(
    cancel: &Cancel,
    deadline: &mut Instant,
    deliver: impl FnOnce() -> Result<std::ops::ControlFlow<()>, ApiErrorKind>,
) -> Result<std::ops::ControlFlow<()>, ApiErrorKind> {
    check_cancel(cancel)?;
    let started = Instant::now();
    let flow = deliver();
    *deadline += started.elapsed();
    check_cancel(cancel)?;
    flow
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
mod tests;
