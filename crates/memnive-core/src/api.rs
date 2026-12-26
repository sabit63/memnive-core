//! Calls to Embedding and generation LLM APIs.
//!
//! These parts call APIs without accessing the database. Pass a [`Generator`]
//! to [`crate::Core::run_llm_step`] to process LLM work. Callers may provide
//! their own [`Generator`] or [`Embedder`].
//!
//! Calls block the calling thread. Make them outside an async runtime; a
//! caller on tokio uses `spawn_blocking`, as for every other operation.

mod batch;
pub use batch::{
    BatchEnd, BatchGenerator, BatchItem, BatchItemEnd, BatchItemError, BatchReceipt, BatchRefusal,
    BatchReply, BatchResult, BatchResults, BatchState, Recovery, RecoveryQuery, SubmitError,
};
mod embedding;
mod endpoint;
mod generation;
mod transport;

#[cfg(test)]
mod test_server;

use std::fmt;

use crate::cancel::Cancel;
use crate::error::{Error, Invalid, InvalidReason, Result};
use crate::ids::GeneratorId;
use crate::llm::LlmRequest;
use crate::types::{Stage, VectorTarget};

pub use self::embedding::HttpEmbedder;
pub use self::endpoint::HttpEndpoint;
pub use self::generation::{GenerationModel, HttpGenerator};

/// Fixed input for checking whether a provider accepts a small request.
pub(crate) const PROBE_TEXT: &str = "memnive";

/// Calls a generation LLM with the request `Core::lease_llm_requests` built.
pub trait Generator: Send + Sync {
    /// The Provider identifier recorded with LLM usage (1 to 256 scalars).
    fn provider_id(&self) -> &str;

    /// The model identifier recorded with LLM usage (1 to 256 scalars).
    fn model_id(&self) -> &str;

    /// The stage's byte limit to pass to [`crate::Core::lease_llm_requests`].
    /// It covers instructions, input and response schema together in UTF-8 bytes.
    fn input_limit_bytes(&self, stage: Stage) -> u32;

    /// The identifier of this stage's calls, to pass in [`crate::AcceptedGenerators`].
    fn generator_id(&self, stage: Stage) -> GeneratorId;

    /// Sends one request and returns the response text as the model wrote it.
    ///
    /// Implementors must refuse a request whose [`LlmRequest::input_limit_bytes`] differs from
    /// [`Self::input_limit_bytes`] for its stage. This ensures [`Reply::generator_id`] describes
    /// the settings that shaped the input.
    /// [`crate::Core::run_llm_step`] leases work for 30 minutes, so synchronous
    /// calls should finish within that window.
    ///
    /// # Errors
    /// Returns an [`ApiError`]. Returns [`ApiErrorKind::InputLimitMismatch`] for a different
    /// input limit and [`ApiErrorKind::Cancelled`] once the flag is raised, even during the call.
    fn generate(
        &self,
        request: &LlmRequest,
        cancel: &Cancel,
    ) -> std::result::Result<Reply, ApiError>;
}

/// Calls an Embedding API.
pub trait Embedder: Send + Sync {
    /// The target to pass to the Vector operations with these Vectors.
    fn target(&self) -> VectorTarget;

    /// Returns one Vector per text, in the order of `texts`.
    ///
    /// # Errors
    /// Returns an [`ApiError`] for the whole call when any request fails;
    /// [`ApiErrorKind::Cancelled`] once the flag is raised.
    fn embed(
        &self,
        texts: &[&str],
        cancel: &Cancel,
    ) -> std::result::Result<Vec<Vec<f32>>, ApiError>;

    /// Embeds texts for storage in the same order as [`Self::embed`]. May return
    /// non-comparable Vectors so the core can mark only the affected records.
    ///
    /// # Errors
    /// Returns the same request and response-shape errors as [`Self::embed`].
    fn embed_for_storage(
        &self,
        texts: &[&str],
        cancel: &Cancel,
    ) -> std::result::Result<Vec<Vec<f32>>, ApiError> {
        self.embed(texts, cancel)
    }
}

/// What a generation call returned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply {
    /// The response text, to pass to `Core::complete_llm_request` as it is.
    pub text: String,
    /// The tokens the Provider reported.
    pub usage: TokenUsage,
    /// The Provider's stop reason verbatim, or `None` if no string was reported.
    pub stop_reason: Option<String>,
    /// The identifier of the settings this call used. Must match [`Generator::generator_id`] for its stage.
    pub generator_id: GeneratorId,
}

/// Token counts a Provider reported; `None` when it did not report one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TokenUsage {
    /// Input tokens.
    pub input_tokens: Option<u64>,
    /// Output tokens.
    pub output_tokens: Option<u64>,
    /// Input tokens served from the Provider's cache.
    pub cached_input_tokens: Option<u64>,
    /// Output tokens spent on reasoning.
    pub reasoning_output_tokens: Option<u64>,
}

/// Why an API call failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ApiErrorKind {
    /// The Provider refused the credentials (HTTP 401 or 403).
    Authentication,
    /// The Provider answered with another status outside 2xx, including a
    /// redirect, which is never followed.
    HttpStatus(u16),
    /// The connection could not be made, or broke before the response ended.
    Connection,
    /// The call took longer than the endpoint's timeout.
    Timeout,
    /// The response was not what the API defines: malformed, too large,
    /// compressed, or missing the content.
    InvalidResponse,
    /// The request was prepared for another input limit than this generator's.
    /// Prepare it again with [`Generator::input_limit_bytes`].
    InputLimitMismatch,
    /// The cancel flag was raised.
    Cancelled,
}

impl ApiErrorKind {
    pub(crate) const fn input_rejection_status(self) -> Option<u16> {
        match self {
            Self::HttpStatus(status @ (400 | 413 | 422)) => Some(status),
            _ => None,
        }
    }
}

/// A failed API call, with the tokens the Provider reported, if any.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApiError {
    /// Why the call failed.
    pub kind: ApiErrorKind,
    /// The tokens the Provider reported before the call failed. Empty for
    /// cancelled HTTP calls.
    pub usage: TokenUsage,
}

impl ApiError {
    /// A failure without reported tokens.
    #[must_use]
    pub const fn new(kind: ApiErrorKind) -> Self {
        Self {
            kind,
            usage: TokenUsage {
                input_tokens: None,
                output_tokens: None,
                cached_input_tokens: None,
                reasoning_output_tokens: None,
            },
        }
    }
}

impl From<ApiErrorKind> for ApiError {
    fn from(kind: ApiErrorKind) -> Self {
        Self::new(kind)
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            ApiErrorKind::Authentication => f.write_str("the Provider refused the credentials"),
            ApiErrorKind::HttpStatus(status) => write!(f, "the Provider returned HTTP {status}"),
            ApiErrorKind::Connection => f.write_str("the connection to the Provider failed"),
            ApiErrorKind::Timeout => f.write_str("the call timed out"),
            ApiErrorKind::InvalidResponse => {
                f.write_str("the Provider returned an invalid response")
            }
            ApiErrorKind::InputLimitMismatch => {
                f.write_str("the request was prepared for a different input limit")
            }
            ApiErrorKind::Cancelled => f.write_str("the call was cancelled"),
        }
    }
}

impl std::error::Error for ApiError {}

/// An API key for HTTP authentication, redacted in debug output.
#[derive(Clone, PartialEq, Eq)]
pub struct ApiKey(String);

impl ApiKey {
    /// Wraps a key of visible ASCII characters.
    ///
    /// # Errors
    /// Returns [`Error::Invalid`] for an empty key or one with another
    /// character, which an HTTP header cannot carry as it is.
    pub fn new(key: impl Into<String>) -> Result<Self> {
        let key = key.into();
        if key.is_empty() {
            return Err(Error::Invalid(Invalid::new(
                "api_key",
                InvalidReason::Empty,
            )));
        }
        if !key.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(Error::Invalid(Invalid::new(
                "api_key",
                InvalidReason::Malformed,
            )));
        }
        Ok(Self(key))
    }

    /// The value of the `Authorization` header.
    fn bearer(&self) -> String {
        format!("Bearer {}", self.0)
    }
}

impl fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ApiKey(..)")
    }
}

/// Returns `result`, or a cancellation once the flag is raised, so a call
/// with no request to send and the work after the last response honor it too.
pub(super) fn unless_cancelled<T>(
    cancel: &Cancel,
    result: std::result::Result<T, ApiError>,
) -> std::result::Result<T, ApiError> {
    if cancel.is_cancelled() {
        Err(ApiErrorKind::Cancelled.into())
    } else {
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_keys_hold_visible_ascii_and_never_print() {
        let key = ApiKey::new("sk-test_123").unwrap();
        assert_eq!(format!("{key:?}"), "ApiKey(..)");
        assert_eq!(key.bearer(), "Bearer sk-test_123");
        for (bad, reason) in [
            ("", InvalidReason::Empty),
            ("sk test", InvalidReason::Malformed),
            ("sk-\n", InvalidReason::Malformed),
            ("sk-ü", InvalidReason::Malformed),
        ] {
            let Err(Error::Invalid(invalid)) = ApiKey::new(bad) else {
                panic!("accepted {bad:?}");
            };
            assert_eq!(invalid, Invalid::new("api_key", reason));
        }
    }

    #[test]
    fn errors_carry_no_tokens_unless_given() {
        let error = ApiError::from(ApiErrorKind::Timeout);
        assert_eq!(error.usage, TokenUsage::default());
        assert_eq!(error.to_string(), "the call timed out");
    }
}
