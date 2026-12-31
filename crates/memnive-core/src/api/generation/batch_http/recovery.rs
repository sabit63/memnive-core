//! Bounded newest-first scans after ambiguous submission.
use super::{
    HEADER_TIMEOUT, HttpGenerator, INVALID, LineEnd, anthropic_results_url, ids, optional_file_id,
};
use crate::{ApiError, ApiErrorKind, BatchReceipt, BatchState, Cancel, Recovery, RecoveryQuery};
use chrono::DateTime;
use reqwest::Method;
use serde_json::Value;
use std::ops::ControlFlow;

const RECOVERY_WINDOW_MARGIN_MS: i64 = 10 * 60 * 1000;
const LISTING_GRACE_MS: i64 = 5 * 60 * 1000;

impl HttpGenerator {
    fn scan_window(
        &self,
        path: &str,
        query: &RecoveryQuery<'_>,
        cancel: &Cancel,
        mut visit: impl FnMut(&Value) -> Result<bool, ApiError>,
    ) -> Result<(), ApiError> {
        // A wall-clock adjustment can place the recorded end before the start.
        let lower = query
            .started_at
            .min(query.ended_at)
            .saturating_sub(RECOVERY_WINDOW_MARGIN_MS);
        let upper = query
            .started_at
            .max(query.ended_at)
            .saturating_add(RECOVERY_WINDOW_MARGIN_MS);
        let mut cursor: Option<String> = None;
        for _ in 0..10 {
            let mut url = self.batch_url(path);
            {
                let mut params = url.query_pairs_mut();
                params.append_pair("limit", "100");
                if path == "/v1/files" {
                    params
                        .append_pair("purpose", "batch")
                        .append_pair("order", "desc");
                }
                if let Some(id) = &cursor {
                    params.append_pair(if self.openai() { "after" } else { "after_id" }, id);
                }
            }
            let page = self.json(self.builder(Method::GET, &url)?, HEADER_TIMEOUT, cancel)?;
            for row in page["data"].as_array().ok_or(INVALID)? {
                let time = if self.openai() {
                    row["created_at"]
                        .as_i64()
                        .and_then(|t| t.checked_mul(1000))
                        .ok_or(INVALID)?
                } else {
                    DateTime::parse_from_rfc3339(row["created_at"].as_str().ok_or(INVALID)?)
                        .map_err(|_| INVALID)?
                        .timestamp_millis()
                };
                if time < lower {
                    return Ok(());
                }
                if time > upper {
                    continue;
                }
                if visit(row)? {
                    return Ok(());
                }
            }
            if !page["has_more"].as_bool().ok_or(INVALID)? {
                return Ok(());
            }
            cursor = Some(page["last_id"].as_str().ok_or(INVALID)?.to_owned());
        }
        Err(INVALID.into())
    }
    pub(super) fn recover_submission(
        &self,
        query: &RecoveryQuery<'_>,
        cancel: &Cancel,
    ) -> Result<Recovery, ApiError> {
        let mut found = None;
        let mut running = false;
        let mut undetermined = false;
        let submission = query.submission.to_string();
        let mut inspect = |v: &Value| -> Result<bool, ApiError> {
            let batch = v["id"].as_str().ok_or(INVALID)?;
            if query
                .exclude
                .iter()
                .any(|r| r.provider == self.provider_id() && r.batch_id == batch)
            {
                return Ok(false);
            }
            let matched = if self.openai() {
                v["metadata"]["submission_id"].as_str() == Some(&submission)
            } else {
                if self.state(v)? == BatchState::Running {
                    running = true;
                    return Ok(false);
                }
                let Some(url) = anthropic_results_url(v)? else {
                    return Ok(false);
                };
                // The first result identifies the submission for the entire batch.
                let mut matched = false;
                match self.stream(&url, cancel, |line| {
                    let v: Value = serde_json::from_slice(line).map_err(|_| INVALID)?;
                    v["custom_id"].as_str().ok_or(INVALID)?;
                    matched = ids(&v["custom_id"]).is_some_and(|(sub, _)| sub == query.submission);
                    Ok(ControlFlow::Break(()))
                }) {
                    Ok(LineEnd::Eof | LineEnd::TooLong) => return Err(INVALID.into()),
                    Ok(LineEnd::Stopped)
                    | Err(ApiError {
                        kind: ApiErrorKind::HttpStatus(404 | 410),
                        ..
                    }) => {}
                    Err(e) => return Err(e),
                }
                matched
            };
            if matched {
                found = Some(BatchReceipt::new(
                    self.provider_id(),
                    self.model_id(),
                    query.submission,
                    batch,
                    optional_file_id(v, "input_file_id")?,
                )?);
            }
            Ok(matched)
        };
        let scan_started_at = chrono::Utc::now().timestamp_millis();
        self.scan_window(self.batch_path(), query, cancel, |v| {
            match inspect(v) {
                // An unreadable candidate must not hide a later match or prove absence.
                Err(ApiError {
                    kind: ApiErrorKind::InvalidResponse,
                    ..
                }) if !self.openai() => {
                    undetermined = true;
                    Ok(false)
                }
                result => result,
            }
        })?;
        if let Some(receipt) = found {
            return Ok(Recovery::Found(receipt));
        }
        if running {
            return Ok(Recovery::NotYetKnown);
        }
        self.recover_unlisted(query, cancel, scan_started_at, undetermined)
    }

    pub(super) fn recover_unlisted(
        &self,
        query: &RecoveryQuery<'_>,
        cancel: &Cancel,
        scan_started_at: i64,
        undetermined: bool,
    ) -> Result<Recovery, ApiError> {
        // An early listing cannot prove absence, even if it finished after grace.
        if scan_started_at < query.ended_at.saturating_add(LISTING_GRACE_MS) {
            return Ok(Recovery::NotYetKnown);
        }
        if undetermined {
            return Err(INVALID.into());
        }
        if self.openai() {
            let filename = format!("{}.jsonl", query.submission);
            let mut files = Vec::new();
            self.scan_window("/v1/files", query, cancel, |v| {
                if v["filename"].as_str() == Some(&filename) {
                    files.push(self.file_url(v["id"].as_str().ok_or(INVALID)?, false)?);
                }
                Ok(false)
            })?;
            for url in files {
                self.remove(&url, cancel)?;
            }
        }
        Ok(Recovery::NotFound)
    }
}
