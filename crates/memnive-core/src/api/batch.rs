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

    /// Validates one item and returns its serialized wire size (including
    /// one item separator) so callers can pack batches in O(N). For an Anthropic
    /// batch add 14 bytes to the sum for the enclosing requests object.
    fn item_wire_bytes(&self, item: &BatchItem<'_>) -> Result<usize, BatchRefusal>;

    /// Checks the items as [`Self::submit`] does, without sending anything.
    fn check(&self, items: &[BatchItem<'_>]) -> Result<(), BatchRefusal>;

    /// Sends the items as one batch and returns the receipt to keep.
    fn submit(
        &self,
        submission: SubmissionId,
        items: &[BatchItem<'_>],
        cancel: &Cancel,
    ) -> Result<BatchReceipt, SubmitError>;

    /// Looks for the batch of a submission whose outcome was not learned.
    fn recover(&self, query: &RecoveryQuery<'_>, cancel: &Cancel) -> Result<Recovery, ApiError>;

    /// Whether the batch has ended, and how.
    fn poll(&self, receipt: &BatchReceipt, cancel: &Cancel) -> Result<BatchState, ApiError>;

    /// Streams results of an ended batch to `sink`, in no particular order.
    /// Runs `sink` outside the HTTP runtime so `sink` may perform blocking DB writes.
    fn results(
        &self,
        receipt: &BatchReceipt,
        sink: &mut dyn FnMut(BatchResult) -> std::ops::ControlFlow<()>,
        cancel: &Cancel,
    ) -> Result<BatchResults, ApiError>;

    /// Asks the Provider to stop a batch that has not ended.
    fn cancel_batch(&self, receipt: &BatchReceipt, cancel: &Cancel) -> Result<(), ApiError>;

    /// Deletes what the Provider keeps of an ended batch. Deleting twice succeeds.
    fn delete(&self, receipt: &BatchReceipt, cancel: &Cancel) -> Result<(), ApiError>;
}

/// One leased request and its stable provider correlation key.
#[derive(Clone, Copy, Debug)]
pub struct BatchItem<'a> {
    /// The `RequestId` issued by `core`, unique in the batch.
    pub request_id: RequestId,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchRefusal {
    Empty,
    TooManyItems,
    TooLarge,
    DuplicateKey,
    InputLimitMismatch,
    InvalidSchema,
}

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
pub struct RecoveryQuery<'a> {
    pub submission: SubmissionId,
    /// When `submit` started, in UTC Unix milliseconds.
    pub started_at: i64,
    /// When `submit` returned `Unknown` (or caller startup time after a crash), in UTC Unix milliseconds.
    pub ended_at: Option<i64>,
    /// Receipts of other batches already known, to avoid `NotYetKnown` livelocks.
    pub exclude: &'a [&'a BatchReceipt],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Recovery {
    Found(BatchReceipt),
    /// No batch of this submission exists.
    NotFound,
    /// A batch that is still running (or not yet listed) may be this submission's. Ask again later.
    NotYetKnown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchState {
    Running,
    Ended(BatchEnd),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchEnd {
    Completed,
    Failed,
    Expired,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchResults {
    /// Reached the end of the Provider's results. Any missing item had no result.
    Complete,
    /// `sink` returned `ControlFlow::Break(())`; do not delete the batch yet.
    Stopped,
    /// The Provider's result file/endpoint expired (404/410) before collection.
    Expired,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchResult {
    pub request_id: RequestId,
    pub outcome: Result<BatchReply, BatchItemError>,
}

/// A reply without the generator ID; the caller keeps the ID recorded on `llm_request`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchReply {
    pub text: String,
    pub usage: TokenUsage,
    pub stop_reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BatchItemError {
    /// The Provider refused this request as invalid (e.g. 400/422, invalid_request_error).
    Refused {
        status: Option<u16>,
        usage: TokenUsage,
    },
    /// The Provider failed on its side (429/408/5xx), or the item expired or was cancelled.
    Retryable {
        end: BatchItemEnd,
        usage: TokenUsage,
    },
    /// The reply was not what the API defines.
    InvalidResponse { usage: TokenUsage },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchItemEnd {
    ProviderError,
    Expired,
    Cancelled,
}
impl BatchReceipt {
    /// Builds a receipt containing only provider identifiers.
    pub fn new(
        provider: &str,
        model_id: &str,
        submission: SubmissionId,
        batch_id: &str,
        input_file_id: Option<&str>,
    ) -> Result<Self, ApiError> {
        let valid = |id: &str| {
            !id.is_empty()
                && id.len() <= 256
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        };
        if !valid(batch_id)
            || input_file_id.is_some_and(|id| !valid(id))
            || provider.is_empty()
            || model_id.is_empty()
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
    pub fn provider_id(&self) -> &str {
        &self.provider
    }
    pub fn model_id(&self) -> &str {
        &self.model_id
    }
    pub fn submission_id(&self) -> SubmissionId {
        self.submission
    }
    pub fn batch_id(&self) -> &str {
        &self.batch_id
    }
    pub fn input_file_id(&self) -> Option<&str> {
        self.input_file_id.as_deref()
    }

    /// Encodes the receipt for persistent storage.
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
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, ApiError> {
        let (version, provider, model, id, batch, file): (
            u32,
            &str,
            &str,
            [u8; 16],
            &str,
            Option<&str>,
        ) = serde_json::from_slice(bytes).map_err(|_| crate::ApiErrorKind::InvalidResponse)?;
        if version != 1 {
            return Err(crate::ApiErrorKind::InvalidResponse.into());
        }
        Self::new(provider, model, SubmissionId::from_bytes(id), batch, file)
    }
}
