//! Bounded newest-first scans after ambiguous submission.
use super::*;
use chrono::DateTime;

impl HttpGenerator {
    fn scan_window(
        &self,
        path: &str,
        query: &RecoveryQuery<'_>,
        cancel: &Cancel,
        mut visit: impl FnMut(&Value) -> Result<bool, ApiError>,
    ) -> Result<(), ApiError> {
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
            let page = self.json(self.builder(Method::GET, &url)?, cancel)?;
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
                if time < query.started_at.saturating_sub(600_000) {
                    return Ok(());
                }
                if query
                    .ended_at
                    .is_some_and(|t| time > t.saturating_add(600_000))
                {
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
        let submission = query.submission.to_string();
        self.scan_window(self.batch_path(), query, cancel, |v| {
            let batch = v["id"].as_str().ok_or(INVALID)?;
            if query
                .exclude
                .iter()
                .any(|r| r.provider == self.model.provider_id() && r.batch_id == batch)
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
                let Some(url) = v["results_url"].as_str().and_then(|s| Url::parse(s).ok()) else {
                    return Ok(false);
                };
                let mut matches = false;
                match self.stream(&url, cancel, |line| {
                    matches = serde_json::from_slice::<Value>(line)
                        .ok()
                        .and_then(|v| ids(&v["custom_id"]))
                        .is_some_and(|(s, _)| s == query.submission);
                    Ok(ControlFlow::Break(()))
                }) {
                    Ok(_)
                    | Err(ApiError {
                        kind: ApiErrorKind::HttpStatus(404 | 410) | ApiErrorKind::InvalidResponse,
                        ..
                    }) => {}
                    Err(e) => return Err(e),
                }
                matches
            };
            if matched {
                found = Some(BatchReceipt::new(
                    self.model.provider_id(),
                    self.model.model_id(),
                    query.submission,
                    batch,
                    v["input_file_id"].as_str(),
                )?);
            }
            Ok(matched)
        })?;
        if let Some(receipt) = found {
            return Ok(Recovery::Found(receipt));
        }
        if self.openai() {
            let filename = format!("{submission}.jsonl");
            let mut files = Vec::new();
            self.scan_window("/v1/files", query, cancel, |v| {
                if v["filename"].as_str() == Some(&filename) {
                    files.push(self.file_url(v["id"].as_str().ok_or(INVALID)?, false)?);
                }
                Ok(false)
            })?;
            // A crash can leave an upload in progress. The worker records its
            // startup time as the end of the search window before orphan cleanup.
            if query.ended_at.is_none_or(|end| {
                chrono::Utc::now().timestamp_millis() < end.saturating_add(300_000)
            }) {
                return Ok(Recovery::NotYetKnown);
            }
            for url in files {
                self.remove(&url, cancel)?;
            }
        }
        Ok(if running {
            Recovery::NotYetKnown
        } else {
            Recovery::NotFound
        })
    }
}
