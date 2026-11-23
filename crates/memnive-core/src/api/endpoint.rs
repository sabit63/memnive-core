//! Connection settings for HTTP Embedding.

use std::time::Duration;

use url::Url;

use super::ApiKey;
use crate::error::{Error, Invalid, InvalidReason, Result};

/// The most Unicode scalars in an embedding model name.
const MODEL_MAX_CHARS: usize = 256;
/// The supported timeouts, in seconds.
const TIMEOUT_SECONDS: std::ops::RangeInclusive<u32> = 1..=1800;

/// An HTTP(S) Embedding endpoint, the model to ask for, an optional API key and the
/// timeout of one request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpEndpoint {
    url: Url,
    model: String,
    api_key: Option<ApiKey>,
    timeout: Duration,
}

impl HttpEndpoint {
    /// Checks the settings for the HTTP Embedding endpoint.
    ///
    /// `url` is the base for the Embedding API path, such as
    /// `http://127.0.0.1:5455/v1` or `https://api.openai.com/v1`.
    ///
    /// # Errors
    /// Returns [`Error::Invalid`] for `url` unless it is an absolute HTTP(S)
    /// URL without credentials, query or fragment; for an empty `model`, one
    /// longer than 256 scalars or one with a NUL; and for `timeout_seconds`
    /// outside 1–1800.
    pub fn new(
        url: &str,
        model: &str,
        api_key: Option<ApiKey>,
        timeout_seconds: u32,
    ) -> Result<Self> {
        let invalid = |field, reason| Error::Invalid(Invalid::new(field, reason));
        let url = Url::parse(url).map_err(|_| invalid("url", InvalidReason::Malformed))?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(invalid("url", InvalidReason::Malformed));
        }
        if model.is_empty() {
            return Err(invalid("model", InvalidReason::Empty));
        }
        if model.chars().count() > MODEL_MAX_CHARS {
            return Err(invalid("model", InvalidReason::TooLong));
        }
        if model.contains('\0') {
            return Err(invalid("model", InvalidReason::ContainsNul));
        }
        if !TIMEOUT_SECONDS.contains(&timeout_seconds) {
            return Err(invalid("timeout_seconds", InvalidReason::OutOfRange));
        }
        Ok(Self {
            url,
            model: model.to_owned(),
            api_key,
            timeout: Duration::from_secs(u64::from(timeout_seconds)),
        })
    }

    /// The normalized base URL.
    #[must_use]
    pub fn url(&self) -> &str {
        self.url.as_str()
    }

    pub(super) fn parsed_url(&self) -> &Url {
        &self.url
    }

    /// The model to ask for.
    #[must_use]
    pub fn model(&self) -> &str {
        &self.model
    }

    /// The API key, if any.
    pub(crate) fn api_key(&self) -> Option<&ApiKey> {
        self.api_key.as_ref()
    }

    /// The timeout of one request, from sending to the end of the response.
    #[must_use]
    pub fn timeout(&self) -> Duration {
        self.timeout
    }
}

/// The URL of an API path on `base`, without repeating what `base` already
/// ends with: `/v1/embeddings` on `https://host` and on `https://host/v1`
/// both give `https://host/v1/embeddings`.
pub(super) fn api_url(base: &Url, path: &str) -> Url {
    let prefix = base.path().trim_end_matches('/');
    let suffix = if prefix.ends_with(path) {
        ""
    } else if let Some(rest) = path.strip_prefix("/v1").filter(|_| prefix.ends_with("/v1")) {
        rest
    } else {
        path
    };
    let mut url = base.clone();
    url.set_path(&format!("{prefix}{suffix}"));
    url
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rejects(url: &str, model: &str, timeout: u32) -> Invalid {
        match HttpEndpoint::new(url, model, None, timeout) {
            Err(Error::Invalid(invalid)) => invalid,
            other => panic!("accepted {url:?} {model:?} {timeout}: {other:?}"),
        }
    }

    #[test]
    fn endpoints_accept_plain_http_urls_with_a_path() {
        for (url, normalized) in [
            ("http://127.0.0.1:11434", "http://127.0.0.1:11434/"),
            ("http://[::1]:8080/v1/", "http://[::1]:8080/v1/"),
            ("https://api.openai.com/v1", "https://api.openai.com/v1"),
        ] {
            let endpoint = HttpEndpoint::new(url, "model", None, 60).unwrap();
            assert_eq!(endpoint.url(), normalized);
            assert_eq!(endpoint.timeout(), Duration::from_secs(60));
            assert_eq!(endpoint.model(), "model");
        }
    }

    #[test]
    fn endpoints_reject_credentials_queries_fragments_and_other_schemes() {
        for url in [
            "127.0.0.1:11434",
            "ftp://example.test",
            "file:///tmp/socket",
            "https://user@example.test",
            "https://user:secret@example.test",
            "https://example.test/v1?key=secret",
            "https://example.test/v1?",
            "https://example.test/v1#part",
        ] {
            assert_eq!(
                rejects(url, "model", 60),
                Invalid::new("url", InvalidReason::Malformed)
            );
        }
    }

    #[test]
    fn endpoints_check_the_model_and_timeout() {
        let url = "http://127.0.0.1:1";
        assert_eq!(rejects(url, "", 60).reason, InvalidReason::Empty);
        assert_eq!(
            rejects(url, &"m".repeat(257), 60).reason,
            InvalidReason::TooLong
        );
        assert_eq!(rejects(url, "a\0b", 60).reason, InvalidReason::ContainsNul);
        assert!(HttpEndpoint::new(url, &"m".repeat(256), None, 1).is_ok());
        assert!(HttpEndpoint::new(url, "m", None, 1800).is_ok());
        for timeout in [0, 1801] {
            assert_eq!(
                rejects(url, "m", timeout),
                Invalid::new("timeout_seconds", InvalidReason::OutOfRange)
            );
        }
    }
}
