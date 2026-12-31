//! Batch protocol built on the synchronous generator's model configuration.
use super::{HttpGenerator, RequestFormat, read_reply_value, reply_usage};
use crate::api::{
    batch::{
        BatchEnd, BatchGenerator, BatchItem, BatchItemEnd, BatchItemError, BatchReceipt,
        BatchRefusal, BatchReply, BatchResult, BatchResults, BatchState, Recovery, RecoveryQuery,
        SubmitError, valid_remote_id,
    },
    endpoint::api_url,
    transport::{self, Auth, Body, LineEnd},
};
use crate::{ApiError, ApiErrorKind, Cancel, GeneratorId, RequestId, Stage, SubmissionId};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Method, RequestBuilder};
use serde_json::{Value, json};
use std::fmt::Write as _;
use std::{collections::HashSet, ops::ControlFlow, time::Duration};
use url::Url;
mod recovery;
#[cfg(test)]
mod tests;

const INVALID: ApiErrorKind = ApiErrorKind::InvalidResponse;
const JSON_LIMIT: usize = 16 * 1024 * 1024;
const HEADER_TIMEOUT: Duration = Duration::from_secs(60);
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(600);
const OPENAI_INPUT_RETENTION_SECS: u32 = 25 * 60 * 60;
const OPENAI_OUTPUT_RETENTION_SECS: u32 = 72 * 60 * 60;
const CHAT: &str = "/v1/chat/completions";

fn optional_file_id<'a>(details: &'a Value, key: &str) -> Result<Option<&'a str>, ApiError> {
    match details.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => Ok(Some(value.as_str().ok_or(INVALID)?)),
    }
}

fn anthropic_results_url(details: &Value) -> Result<Option<Url>, ApiError> {
    match details.get("results_url") {
        Some(Value::Null) => Ok(None),
        Some(Value::String(url)) => Ok(Some(Url::parse(url).map_err(|_| INVALID)?)),
        _ => Err(INVALID.into()),
    }
}

fn custom_id(submission: SubmissionId, request: RequestId) -> String {
    format!(
        "{}-{}",
        URL_SAFE_NO_PAD.encode(submission.as_bytes()),
        URL_SAFE_NO_PAD.encode(request.as_bytes())
    )
}
fn ids(value: &Value) -> Option<(SubmissionId, RequestId)> {
    let bytes = value.as_str()?.as_bytes();
    if bytes.len() != 45 || bytes[22] != b'-' {
        return None;
    }
    let decode = |s: &[u8]| URL_SAFE_NO_PAD.decode(s).ok()?.try_into().ok();
    Some((
        SubmissionId::from_bytes(decode(&bytes[..22])?),
        RequestId::from_bytes(decode(&bytes[23..])?),
    ))
}

impl HttpGenerator {
    fn openai(&self) -> bool {
        matches!(
            self.model.spec().format,
            RequestFormat::OpenAiChatCompletions
        )
    }
    fn batch_path(&self) -> &'static str {
        if self.openai() {
            "/v1/batches"
        } else {
            "/v1/messages/batches"
        }
    }
    fn batch_url(&self, path: &str) -> Url {
        api_url(&self.base, path)
    }
    fn item(&self, submission: SubmissionId, item: &BatchItem<'_>) -> Result<String, BatchRefusal> {
        let r = item.request;
        if r.input_limit_bytes != self.input_limit_bytes(r.stage) {
            return Err(BatchRefusal::InputLimitMismatch);
        }
        let schema =
            serde_json::from_str(r.response_schema).map_err(|_| BatchRefusal::InvalidSchema)?;
        let body = self.request_body(r, schema);
        let id = custom_id(submission, item.request_id);
        Ok(if self.openai() {
            format!(r#"{{"custom_id":"{id}","method":"POST","url":"{CHAT}","body":{body}}}"#)
        } else {
            format!(r#"{{"custom_id":"{id}","params":{body}}}"#)
        })
    }
    fn pack(
        &self,
        submission: SubmissionId,
        items: &[BatchItem<'_>],
        byte_limit: usize,
        mut emit: impl FnMut(&str),
    ) -> Result<(), BatchRefusal> {
        if items.is_empty() {
            return Err(BatchRefusal::Empty);
        }
        if items.len() > self.max_items() {
            return Err(BatchRefusal::TooManyItems);
        }
        let mut seen = HashSet::new();
        let mut size = self.batch_overhead_bytes();
        for item in items {
            if !seen.insert(item.request_id) {
                return Err(BatchRefusal::DuplicateKey);
            }
            let line = self.item(submission, item)?;
            size += line.len() + 1;
            if size > byte_limit {
                return Err(BatchRefusal::TooLarge);
            }
            emit(&line);
        }
        Ok(())
    }
    fn builder(&self, method: Method, url: &Url) -> Result<RequestBuilder, ApiError> {
        if url.origin() != self.base.origin()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(INVALID.into());
        }
        let mut req = transport::client()?.request(method, url.clone());
        if !self.openai() {
            req = req.header("anthropic-version", super::ANTHROPIC_VERSION);
        }
        Ok(req)
    }
    fn body(
        &self,
        req: RequestBuilder,
        limit: usize,
        header_timeout: Duration,
        cancel: &Cancel,
    ) -> Result<Body, ApiError> {
        let auth = if self.openai() {
            Auth::Bearer(&self.api_key)
        } else {
            Auth::XApiKey(&self.api_key)
        };
        Ok(Body::open(
            req,
            auth,
            cancel,
            limit,
            header_timeout,
            TRANSFER_TIMEOUT,
        )?)
    }
    fn json(
        &self,
        req: RequestBuilder,
        header_timeout: Duration,
        cancel: &Cancel,
    ) -> Result<Value, ApiError> {
        let bytes = self
            .body(
                req.header("accept", "application/json"),
                JSON_LIMIT,
                header_timeout,
                cancel,
            )?
            .bytes(cancel)?;
        serde_json::from_slice(without_bom(&bytes)).map_err(|_| INVALID.into())
    }
    fn post(&self, path: &str, body: String, cancel: &Cancel) -> Result<Value, ApiError> {
        self.json(
            self.builder(Method::POST, &self.batch_url(path))?
                .header("content-type", "application/json")
                .body(body),
            if self.openai() {
                HEADER_TIMEOUT
            } else {
                TRANSFER_TIMEOUT
            },
            cancel,
        )
    }
    fn receipt_path(&self, r: &BatchReceipt) -> Result<String, ApiError> {
        if r.provider != self.provider_id() {
            return Err(INVALID.into());
        }
        Ok(format!("{}/{}", self.batch_path(), r.batch_id))
    }
    fn details(&self, r: &BatchReceipt, cancel: &Cancel) -> Result<Value, ApiError> {
        self.json(
            self.builder(Method::GET, &self.batch_url(&self.receipt_path(r)?))?,
            HEADER_TIMEOUT,
            cancel,
        )
    }
    fn state(&self, v: &Value) -> Result<BatchState, ApiError> {
        use BatchEnd::*;
        let end = if self.openai() {
            match v["status"].as_str() {
                Some("completed") => Completed,
                Some("failed") => Failed,
                Some("expired") => Expired,
                Some("cancelled") => Cancelled,
                Some("validating" | "in_progress" | "finalizing" | "cancelling") => {
                    return Ok(BatchState::Running);
                }
                _ => return Err(INVALID.into()),
            }
        } else {
            match v["processing_status"].as_str() {
                Some("ended") => {}
                Some("in_progress" | "canceling") => return Ok(BatchState::Running),
                _ => return Err(INVALID.into()),
            }
            let counts = &v["request_counts"];
            if !v["cancel_initiated_at"].is_null() {
                Cancelled
            } else if counts["succeeded"].as_u64().unwrap_or(0) > 0 {
                Completed
            } else if counts["expired"].as_u64().unwrap_or(0) > 0
                && counts["errored"] == 0
                && counts["canceled"] == 0
            {
                Expired
            } else {
                Failed
            }
        };
        Ok(BatchState::Ended(end))
    }
    fn file_url(&self, id: &str, content: bool) -> Result<Url, ApiError> {
        if !valid_remote_id(id) {
            return Err(INVALID.into());
        }
        let suffix = if content { "/content" } else { "" };
        Ok(self.batch_url(&format!("/v1/files/{id}{suffix}")))
    }
    fn remove(&self, url: &Url, cancel: &Cancel) -> Result<(), ApiError> {
        match self.body(
            self.builder(Method::DELETE, url)?,
            JSON_LIMIT,
            HEADER_TIMEOUT,
            cancel,
        ) {
            Ok(_)
            | Err(ApiError {
                kind: ApiErrorKind::HttpStatus(404 | 410),
                ..
            }) => Ok(()),
            Err(e) => Err(e),
        }
    }
    fn stream(
        &self,
        url: &Url,
        cancel: &Cancel,
        mut lines: impl FnMut(&[u8]) -> Result<ControlFlow<()>, ApiErrorKind>,
    ) -> Result<LineEnd, ApiError> {
        let req = self
            .builder(Method::GET, url)?
            .header("accept", "application/x-ndjson, application/jsonl");
        let mut first = true;
        Ok(self
            .body(req, 1024 * 1024 * 1024, HEADER_TIMEOUT, cancel)?
            .lines(cancel, |line| {
                if first {
                    first = false;
                    lines(without_bom(line))
                } else {
                    lines(line)
                }
            })?)
    }
    fn parse_item(&self, v: &Value) -> Result<BatchReply, BatchItemError> {
        let format = self.model.spec().format;
        let (body, status, code, succeeded) = if self.openai() {
            let response = &v["response"];
            let body = &response["body"];
            let status = response["status_code"]
                .as_u64()
                .and_then(|s| u16::try_from(s).ok());
            let code = v["error"]["code"]
                .as_str()
                .or(body["error"]["code"].as_str());
            let succeeded = matches!(status, Some(200..=299))
                && v["error"].is_null()
                && body["error"].is_null();
            (body, status, code, succeeded)
        } else {
            let result = &v["result"];
            let kind = result["type"].as_str();
            let code = result["error"]["error"]["type"]
                .as_str()
                .or(result["error"]["type"].as_str())
                .or(kind);
            (
                &result["message"],
                None,
                code,
                kind == Some("succeeded") && result["error"].is_null(),
            )
        };
        let usage = || reply_usage(format, body);
        if matches!(status, Some(401 | 403))
            || [
                code,
                body["error"]["type"].as_str(),
                v["error"]["type"].as_str(),
            ]
            .into_iter()
            .any(|kind| {
                matches!(
                    kind,
                    Some("authentication_error" | "permission_error" | "invalid_api_key")
                )
            })
        {
            return Err(BatchItemError::Authentication { usage: usage() });
        }
        let end = match code {
            Some("batch_cancelled" | "canceled" | "cancelled") => Some(BatchItemEnd::Cancelled),
            Some("batch_expired" | "expired") => Some(BatchItemEnd::Expired),
            Some(
                "rate_limit_error"
                | "rate_limit_exceeded"
                | "timeout_error"
                | "overloaded_error"
                | "api_error"
                | "server_error",
            ) => Some(BatchItemEnd::ProviderError),
            _ if matches!(status, Some(408 | 429 | 500..=599)) => Some(BatchItemEnd::ProviderError),
            _ if matches!(status, Some(400 | 413 | 422))
                || matches!(code, Some("invalid_request_error" | "request_too_large")) =>
            {
                return Err(BatchItemError::Refused {
                    status,
                    usage: usage(),
                });
            }
            _ => None,
        };
        if let Some(end) = end {
            return Err(BatchItemError::Retryable {
                end,
                usage: usage(),
            });
        }
        if !succeeded || body.is_null() {
            return Err(BatchItemError::InvalidResponse { usage: usage() });
        }
        read_reply_value(format, body)
            .map_err(|e| BatchItemError::InvalidResponse { usage: e.usage })
    }
}

fn without_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)
}

fn classify(e: ApiError) -> SubmitError {
    match e.kind {
        ApiErrorKind::Authentication | ApiErrorKind::HttpStatus(400..=499) => {
            SubmitError::NotSent(e)
        }
        _ => SubmitError::Unknown(e),
    }
}

impl BatchGenerator for HttpGenerator {
    fn provider_id(&self) -> &str {
        self.provider_id()
    }

    fn model_id(&self) -> &str {
        self.model_id()
    }

    fn input_limit_bytes(&self, stage: Stage) -> u32 {
        self.input_limit_bytes(stage)
    }

    fn generator_id(&self, stage: Stage) -> GeneratorId {
        self.generator_id(stage)
    }

    fn max_items(&self) -> usize {
        if self.openai() { 50_000 } else { 100_000 }
    }
    fn max_bytes(&self) -> usize {
        if self.openai() {
            200_000_000
        } else {
            256_000_000
        }
    }
    fn batch_overhead_bytes(&self) -> usize {
        // Each item already counts one separator, including the first item.
        if self.openai() {
            0
        } else {
            r#"{"requests":[]}"#.len() - 1
        }
    }
    fn item_wire_bytes(&self, item: &BatchItem<'_>) -> Result<usize, BatchRefusal> {
        Ok(self.item(SubmissionId::from_bytes([0; 16]), item)?.len() + 1)
    }
    fn submit(
        &self,
        submission: SubmissionId,
        items: &[BatchItem<'_>],
        cancel: &Cancel,
    ) -> Result<BatchReceipt, SubmitError> {
        if cancel.is_cancelled() {
            return Err(SubmitError::NotSent(ApiErrorKind::Cancelled.into()));
        }
        // A UUID boundary cannot occur as a complete delimiter line inside JSON strings.
        let boundary = self
            .openai()
            .then(|| uuid::Uuid::new_v4().simple().to_string());
        let mut payload = if let Some(boundary) = &boundary {
            let mut form = String::new();
            for (key, value) in [
                ("purpose", "batch"),
                ("expires_after[anchor]", "created_at"),
                (
                    "expires_after[seconds]",
                    &OPENAI_INPUT_RETENTION_SECS.to_string(),
                ),
            ] {
                write!(form, "--{boundary}\r\nContent-Disposition: form-data; name=\"{key}\"\r\n\r\n{value}\r\n").expect("writing to String");
            }
            write!(form, "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{submission}.jsonl\"\r\nContent-Type: application/jsonl\r\n\r\n").expect("writing to String");
            form
        } else {
            String::from(r#"{"requests":["#)
        };
        let prefix_len = payload.len();
        self.pack(submission, items, self.max_bytes(), |line| {
            if boundary.is_none() && payload.len() > prefix_len {
                payload.push(',');
            }
            payload.push_str(line);
            if boundary.is_some() {
                payload.push('\n');
            }
        })
        .map_err(SubmitError::Refused)?;
        if cancel.is_cancelled() {
            return Err(SubmitError::NotSent(ApiErrorKind::Cancelled.into()));
        }
        let mut input = None;
        let body = if let Some(boundary) = boundary {
            write!(payload, "\r\n--{boundary}--\r\n").expect("writing to String");
            let req = self
                .builder(Method::POST, &self.batch_url("/v1/files"))
                .map_err(SubmitError::NotSent)?
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(payload);
            let file = self.json(req, TRANSFER_TIMEOUT, cancel).map_err(classify)?;
            let id = file["id"]
                .as_str()
                .filter(|id| valid_remote_id(id))
                .ok_or(SubmitError::Unknown(INVALID.into()))?
                .to_owned();
            let data = json!({
                "input_file_id": id,
                "endpoint": CHAT,
                "completion_window": "24h",
                "output_expires_after": {"anchor": "created_at", "seconds": OPENAI_OUTPUT_RETENTION_SECS},
                "metadata": {"submission_id": submission.to_string()}
            });
            input = Some(id);
            data.to_string()
        } else {
            payload.push_str("]}");
            payload
        };
        let batch = self.post(self.batch_path(), body, cancel).map_err(|e| {
            let outcome = classify(e);
            if matches!(outcome, SubmitError::NotSent(_))
                && let Some(id) = &input
                && let Err(clean) = self
                    .file_url(id, false)
                    .and_then(|u| self.remove(&u, cancel))
            {
                return SubmitError::Unknown(clean);
            }
            outcome
        })?;
        BatchReceipt::new(
            self.provider_id(),
            self.model_id(),
            submission,
            batch["id"]
                .as_str()
                .ok_or(SubmitError::Unknown(INVALID.into()))?,
            input.as_deref(),
        )
        .map_err(SubmitError::Unknown)
    }
    fn recover(&self, query: &RecoveryQuery<'_>, cancel: &Cancel) -> Result<Recovery, ApiError> {
        self.recover_submission(query, cancel)
    }
    fn poll(&self, r: &BatchReceipt, cancel: &Cancel) -> Result<BatchState, ApiError> {
        match self.details(r, cancel) {
            Err(ApiError {
                kind: ApiErrorKind::HttpStatus(404 | 410),
                ..
            }) if !self.openai() => Ok(BatchState::Ended(BatchEnd::Expired)),
            result => self.state(&result?),
        }
    }
    fn results(
        &self,
        r: &BatchReceipt,
        sink: &mut dyn FnMut(BatchResult) -> ControlFlow<()>,
        cancel: &Cancel,
    ) -> Result<BatchResults, ApiError> {
        let v = match self.details(r, cancel) {
            Err(ApiError {
                kind: ApiErrorKind::HttpStatus(404 | 410),
                ..
            }) if !self.openai() => return Ok(BatchResults::Expired),
            result => result?,
        };
        self.collect_results(r, &v, sink, |url, visit| self.stream(url, cancel, visit))
    }
    fn cancel_batch(&self, r: &BatchReceipt, cancel: &Cancel) -> Result<(), ApiError> {
        let url = self.batch_url(&format!("{}/cancel", self.receipt_path(r)?));
        self.json(self.builder(Method::POST, &url)?, HEADER_TIMEOUT, cancel)?;
        Ok(())
    }
    fn delete(&self, r: &BatchReceipt, cancel: &Cancel) -> Result<(), ApiError> {
        let path = self.receipt_path(r)?;
        if !self.openai() {
            return self.remove(&self.batch_url(&path), cancel);
        }
        let v = match self.details(r, cancel) {
            Err(ApiError {
                kind: ApiErrorKind::HttpStatus(404 | 410),
                ..
            }) => {
                if let Some(id) = &r.input_file_id {
                    self.remove(&self.file_url(id, false)?, cancel)?;
                }
                return Ok(());
            }
            result => result?,
        };
        if self.state(&v)? == BatchState::Running {
            return Err(INVALID.into());
        }
        let mut seen = HashSet::new();
        let urls = [
            r.input_file_id.as_deref(),
            optional_file_id(&v, "input_file_id")?,
            optional_file_id(&v, "output_file_id")?,
            optional_file_id(&v, "error_file_id")?,
        ]
        .into_iter()
        .flatten()
        .filter(|&id| seen.insert(id))
        .map(|id| self.file_url(id, false))
        .collect::<Result<Vec<_>, _>>()?;
        for url in urls {
            self.remove(&url, cancel)?;
        }
        Ok(())
    }
}

impl HttpGenerator {
    fn collect_results(
        &self,
        r: &BatchReceipt,
        v: &Value,
        sink: &mut dyn FnMut(BatchResult) -> ControlFlow<()>,
        mut stream: impl FnMut(
            &Url,
            &mut dyn FnMut(&[u8]) -> Result<ControlFlow<()>, ApiErrorKind>,
        ) -> Result<LineEnd, ApiError>,
    ) -> Result<BatchResults, ApiError> {
        let BatchState::Ended(_) = self.state(v)? else {
            return Err(INVALID.into());
        };
        let mut urls = Vec::new();
        let mut malformed = false;
        if self.openai() {
            malformed = v["request_counts"]["completed"]
                .as_u64()
                .is_some_and(|n| n > 0)
                && v["output_file_id"].is_null();
            for key in ["output_file_id", "error_file_id"] {
                if let Some(id) = optional_file_id(v, key)? {
                    urls.push(self.file_url(id, true)?);
                }
            }
        } else if let Some(url) = anthropic_results_url(v)? {
            urls.push(url);
        } else {
            return Ok(BatchResults::Expired);
        }
        let mut seen = HashSet::new();
        let mut collected = BatchResults::Complete;
        for url in urls {
            match stream(&url, &mut |line| {
                let Ok(v) = serde_json::from_slice::<Value>(line) else {
                    malformed = true;
                    return Ok(ControlFlow::Continue(()));
                };
                let Some((sub, request_id)) = ids(&v["custom_id"]) else {
                    malformed = true;
                    return Ok(ControlFlow::Continue(()));
                };
                if sub != r.submission || !seen.insert(request_id) {
                    return Ok(ControlFlow::Continue(()));
                }
                Ok(sink(BatchResult {
                    request_id,
                    outcome: self.parse_item(&v),
                }))
            }) {
                Ok(LineEnd::Eof) => {}
                Ok(LineEnd::Stopped) => return Ok(BatchResults::Stopped),
                Ok(LineEnd::TooLong) => return Err(INVALID.into()),
                Err(ApiError {
                    kind: ApiErrorKind::HttpStatus(404 | 410),
                    ..
                }) => collected = BatchResults::Expired,
                Err(e) => return Err(e),
            }
        }
        if malformed {
            return Err(INVALID.into());
        }
        Ok(collected)
    }
}
