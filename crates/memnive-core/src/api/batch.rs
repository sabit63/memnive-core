//! Provider batch delivery and recovery.
use crate::{
    ApiError, Cancel, GeneratorId, LlmRequest, RequestId, Stage, SubmissionId, TokenUsage,
};
/// Sends generation requests as a Provider batch and collects the replies later.
pub trait BatchGenerator: Send + Sync {
    /// The Provider identifier recorded with LLM usage (1 to 256 scalars).
    fn provider_id(&self) -> &str;

    /// The model identifier recorded with LLM usage (1 to 256 scalars).
    fn model_id(&self) -> &str;

    /// The same value as [`crate::Generator::input_limit_bytes`] of the synchronous path.
    fn input_limit_bytes(&self, stage: Stage) -> u32;

    /// The same value as [`crate::Generator::generator_id`] of the synchronous path.
    fn generator_id(&self, stage: Stage) -> GeneratorId;

    /// Provider hard limit on requests per batch.
    fn max_items(&self) -> usize;

    /// Provider hard limit on wire payload bytes per batch.
    fn max_bytes(&self) -> usize;

    /// Fixed bytes to add once to the sum of item sizes for a nonempty batch.
    fn batch_overhead_bytes(&self) -> usize {
        0
    }

    /// Returns one serialized item's contribution, including its separator.
    /// The overhead plus the sum of these sizes must fit within [`Self::max_bytes`].
    ///
    /// # Errors
    /// Returns a refusal if the request uses a different input limit or has an invalid schema.
    fn item_wire_bytes(&self, item: &BatchItem<'_>) -> Result<usize, BatchRefusal>;

    /// Sends the items as one batch and returns the receipt to keep.
    ///
    /// # Errors
    /// Returns [`SubmitError::Refused`] for invalid input, [`SubmitError::NotSent`]
    /// for a confirmed rejection, or [`SubmitError::Unknown`] when recovery is required.
    fn submit(
        &self,
        submission: SubmissionId,
        items: &[BatchItem<'_>],
        cancel: &Cancel,
    ) -> Result<BatchReceipt, SubmitError>;

    /// Looks for the batch of a submission whose outcome was not learned.
    ///
    /// # Errors
    /// Returns a cancellation, transport or provider error if the search cannot finish.
    /// After the listing grace period, a scan with no match also returns
    /// [`crate::ApiErrorKind::InvalidResponse`] if a candidate could not be inspected
    /// and no candidate is still running.
    fn recover(&self, query: &RecoveryQuery<'_>, cancel: &Cancel) -> Result<Recovery, ApiError>;

    /// Whether the batch has ended, and how.
    /// Anthropic HTTP 404 and 410 map to [`BatchEnd::Expired`]. After rotating or
    /// switching API keys, verify that the key still has access to the original workspace.
    ///
    /// # Errors
    /// Returns an error for cancellation, a mismatched receipt, or a failed or malformed provider response.
    fn poll(&self, receipt: &BatchReceipt, cancel: &Cancel) -> Result<BatchState, ApiError>;

    /// Streams results of an ended batch to `sink`, in no particular order.
    /// Runs `sink` outside the HTTP runtime so `sink` may perform blocking DB writes.
    /// Items delivered to `sink` before an `Err` are valid and may be delivered again on retry.
    ///
    /// # Errors
    /// Returns an error if collection is cancelled, the batch is still running, the receipt
    /// is incompatible, or the provider request or result stream is invalid.
    fn results(
        &self,
        receipt: &BatchReceipt,
        sink: &mut dyn FnMut(BatchResult) -> std::ops::ControlFlow<()>,
        cancel: &Cancel,
    ) -> Result<BatchResults, ApiError>;

    /// Asks the Provider to stop a batch that has not ended.
    ///
    /// # Errors
    /// Returns an error for an incompatible receipt, a cancelled call or a failed provider request.
    fn cancel_batch(&self, receipt: &BatchReceipt, cancel: &Cancel) -> Result<(), ApiError>;

    /// Deletes what the Provider keeps of an ended batch. Deleting twice succeeds.
    ///
    /// # Errors
    /// Returns an error if the receipt is incompatible, the call is cancelled or provider cleanup fails.
    fn delete(&self, receipt: &BatchReceipt, cancel: &Cancel) -> Result<(), ApiError>;
}

/// One leased request and its stable provider correlation key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BatchItem<'a> {
    /// The `RequestId` issued by `core`, unique in the batch.
    pub request_id: RequestId,
    /// Prepared input to send with this identifier.
    pub request: &'a LlmRequest,
}

/// What the caller keeps to poll, collect, cancel and delete a batch.
/// `to_bytes` and `from_bytes` convert it for storage. It holds no secret.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchReceipt {
    pub(super) provider: String,
    pub(super) model_id: String,
    pub(super) submission: SubmissionId,
    pub(super) batch_id: String,
    pub(super) input_file_id: Option<String>,
}

/// Why a batch was rejected locally before submission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum BatchRefusal {
    /// The batch contains no items.
    Empty,
    /// The request count exceeds [`BatchGenerator::max_items`].
    TooManyItems,
    /// The serialized batch exceeds [`BatchGenerator::max_bytes`].
    TooLarge,
    /// Two items have the same request identifier.
    DuplicateKey,
    /// An item was prepared with a different input budget.
    InputLimitMismatch,
    /// An item's response schema could not be decoded.
    InvalidSchema,
}

/// Submission failure and whether recovery is required.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmitError {
    /// Cancelled before sending, or the Provider refused the batch (4xx). Nothing is left there.
    NotSent(ApiError),
    /// The items break a limit or schema rule; nothing was sent.
    Refused(BatchRefusal),
    /// The Provider may have accepted the batch (or cleanup failed). Use [`BatchGenerator::recover`].
    Unknown(ApiError),
}

/// Search window and exclusions for [`BatchGenerator::recover`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecoveryQuery<'a> {
    /// Local identifier of the submission to recover.
    pub submission: SubmissionId,
    /// When `submit` started, in UTC Unix milliseconds.
    pub started_at: i64,
    /// When `submit` returned `Unknown` (or caller startup time after a crash), in UTC Unix milliseconds.
    /// Persist this value once with [`crate::Core::record_llm_batch_unknown_ended`] and reuse it for every recovery attempt.
    pub ended_at: i64,
    /// Receipts of other batches already known, to avoid `NotYetKnown` livelocks.
    pub exclude: &'a [&'a BatchReceipt],
}

/// Outcome of looking up an ambiguous submission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Recovery {
    /// The Provider accepted the submission and its receipt was recovered.
    Found(BatchReceipt),
    /// No recoverable batch of this submission was found. This includes expired
    /// batches whose results are no longer available.
    NotFound,
    /// A batch that is still running (or not yet listed) may be this submission's. Ask again later.
    NotYetKnown,
}

/// Processing state reported when polling a batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchState {
    /// Processing has not yet ended, including while cancellation is pending.
    Running,
    /// Processing has ended and available results can be collected.
    Ended(BatchEnd),
}

/// How the batch ended. Individual items may have different outcomes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchEnd {
    /// The Provider finished processing the batch.
    Completed,
    /// The Provider reported a batch failure.
    Failed,
    /// The batch or its results expired.
    /// Anthropic also maps HTTP 404 and 410 to this outcome. Check workspace
    /// access before assuming expiry after rotating or switching API keys.
    Expired,
    /// Processing ended after cancellation.
    Cancelled,
}

/// How collection of an ended batch stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchResults {
    /// Reached the end of the Provider's results. Any missing item had no result.
    Complete,
    /// `sink` returned `ControlFlow::Break(())`; do not delete the batch yet.
    Stopped,
    /// A result file or endpoint expired (404/410). Items from other available files were delivered.
    Expired,
}

/// The result of one request delivered to the caller's sink.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchResult {
    /// Identifier originally sent with the item.
    pub request_id: RequestId,
    /// The generated reply or the failure for this item.
    pub outcome: Result<BatchReply, BatchItemError>,
}

/// A reply without the generator ID; the caller keeps the ID recorded on `llm_request`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchReply {
    /// Response text to pass unchanged to [`crate::Core::complete_llm_request`].
    pub text: String,
    /// Token counts reported by the Provider for this item.
    pub usage: TokenUsage,
    /// Provider stop reason verbatim, if reported as a string.
    pub stop_reason: Option<String>,
}

/// Why one batch item did not produce a usable reply.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum BatchItemError {
    /// Authentication failed. Release the item without counting an invalid reply.
    Authentication {
        /// Token counts reported by the Provider for this item.
        usage: TokenUsage,
    },
    /// The Provider refused this request as invalid (e.g. 400/422, `invalid_request_error`).
    Refused {
        /// HTTP status for the individual request, when available.
        status: Option<u16>,
        /// Token counts reported by the Provider for this item.
        usage: TokenUsage,
    },
    /// The Provider failed on its side (429/408/5xx), or the item expired or was cancelled.
    Retryable {
        /// Reason processing stopped for this item.
        end: BatchItemEnd,
        /// Token counts reported by the Provider for this item.
        usage: TokenUsage,
    },
    /// The reply was not what the API defines.
    InvalidResponse {
        /// Token counts reported by the Provider for this item.
        usage: TokenUsage,
    },
}

/// Reason a batch item can be retried.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchItemEnd {
    /// The Provider encountered a transient error.
    ProviderError,
    /// The item expired before completion.
    Expired,
    /// Processing ended after cancellation.
    Cancelled,
}
impl std::fmt::Display for BatchRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Empty => "batch is empty",
            Self::TooManyItems => "batch exceeds the item limit",
            Self::TooLarge => "batch exceeds the wire size limit",
            Self::DuplicateKey => "duplicate batch request ID",
            Self::InputLimitMismatch => "request input limit differs from the generator limit",
            Self::InvalidSchema => "invalid request schema",
        })
    }
}

impl std::error::Error for BatchRefusal {}

impl std::fmt::Display for SubmitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotSent(e) => write!(f, "batch was not accepted: {e}"),
            Self::Refused(e) => write!(f, "batch validation failed: {e}"),
            Self::Unknown(e) => write!(f, "batch submission outcome is unknown: {e}"),
        }
    }
}

impl std::error::Error for SubmitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NotSent(e) | Self::Unknown(e) => Some(e),
            Self::Refused(e) => Some(e),
        }
    }
}

impl std::fmt::Display for BatchItemError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Authentication { .. } => f.write_str("batch item authentication failed"),
            Self::Refused {
                status: Some(status),
                ..
            } => write!(f, "provider refused batch item (HTTP {status})"),
            Self::Refused { .. } => f.write_str("provider refused batch item"),
            Self::Retryable { end, .. } => f.write_str(match end {
                BatchItemEnd::ProviderError => "provider failed to process batch item",
                BatchItemEnd::Expired => "batch item expired",
                BatchItemEnd::Cancelled => "batch item was cancelled",
            }),
            Self::InvalidResponse { .. } => f.write_str("invalid response for batch item"),
        }
    }
}

impl std::error::Error for BatchItemError {}

pub(super) fn valid_remote_id(id: &str) -> bool {
    (1..=256).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

impl BatchReceipt {
    /// Builds a receipt containing only provider identifiers.
    ///
    /// # Errors
    /// Returns [`crate::ApiErrorKind::InvalidResponse`] for invalid provider, model, batch or file identifiers.
    pub fn new(
        provider: &str,
        model_id: &str,
        submission: SubmissionId,
        batch_id: &str,
        input_file_id: Option<&str>,
    ) -> Result<Self, ApiError> {
        if !valid_remote_id(batch_id)
            || input_file_id.is_some_and(|id| !valid_remote_id(id))
            || crate::text::validate_text("provider_id", provider, 256).is_err()
            || crate::text::validate_text("model_id", model_id, 256).is_err()
        {
            return Err(crate::ApiErrorKind::InvalidResponse.into());
        }
        Ok(Self {
            provider: provider.into(),
            model_id: model_id.into(),
            submission,
            batch_id: batch_id.into(),
            input_file_id: input_file_id.map(str::to_owned),
        })
    }
    /// Provider that issued this receipt.
    #[must_use]
    pub fn provider_id(&self) -> &str {
        &self.provider
    }
    /// Model used for the submitted batch.
    #[must_use]
    pub fn model_id(&self) -> &str {
        &self.model_id
    }
    /// Local correlation ID assigned before submission.
    #[must_use]
    pub fn submission_id(&self) -> SubmissionId {
        self.submission
    }
    /// Provider-assigned batch identifier.
    #[must_use]
    pub fn batch_id(&self) -> &str {
        &self.batch_id
    }
    /// Provider input file to delete with the batch, when present.
    #[must_use]
    pub fn input_file_id(&self) -> Option<&str> {
        self.input_file_id.as_deref()
    }

    /// Encodes the receipt for persistent storage.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        serde_json::json!([
            1,
            self.provider,
            self.model_id,
            self.submission.as_bytes(),
            self.batch_id,
            self.input_file_id
        ])
        .to_string()
        .into_bytes()
    }
    /// Checks the format version and provider identifiers before reuse.
    ///
    /// # Errors
    /// Returns [`crate::ApiErrorKind::InvalidResponse`] for malformed data, an unknown version or invalid identifiers.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, ApiError> {
        let (version, provider, model, id, batch, file): (
            u32,
            String,
            String,
            [u8; 16],
            String,
            Option<String>,
        ) = serde_json::from_slice(bytes).map_err(|_| crate::ApiErrorKind::InvalidResponse)?;
        if version != 1 {
            return Err(crate::ApiErrorKind::InvalidResponse.into());
        }
        Self::new(
            &provider,
            &model,
            SubmissionId::from_bytes(id),
            &batch,
            file.as_deref(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receipt_limits_provider_and_model_by_unicode_scalars() {
        let id = SubmissionId::random();
        let good = "界".repeat(256);
        assert!(BatchReceipt::new(&good, &good, id, "a", None).is_ok());
        for bad in ["界".repeat(257), "x\0y".into()] {
            for (provider, model) in [(&*bad, "model"), ("provider", &*bad)] {
                assert_eq!(
                    BatchReceipt::new(provider, model, id, "a", None),
                    Err(crate::ApiErrorKind::InvalidResponse.into())
                );
            }
        }
    }

    #[test]
    fn receipt_round_trips_json_escaped_identifiers() {
        let submission = SubmissionId::from_bytes([7; 16]);
        for (provider, model) in [("provider", r#"model "test""#), (r"provider\test", "model")] {
            let receipt =
                BatchReceipt::new(provider, model, submission, "batch-1", Some("file-1")).unwrap();
            assert_eq!(BatchReceipt::from_bytes(&receipt.to_bytes()), Ok(receipt));
        }
    }
}
