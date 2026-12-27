use crate::{
    CallId, GeneratorId, LlmRequest, LlmWorkQuery, RequestId, ScopeId, Stage, SubmissionId,
    TargetKey,
};

/// Which `contents` work to lease.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ContentsWorkKind {
    /// Both `section_rebuild` (first) and finished `plan` groups.
    #[default]
    All,
    /// Only finished `plan` groups (for batch ingestion).
    DraftOnly,
    /// Only `section_rebuild` work left by forgetting (for sequential repair).
    SectionRebuildOnly,
}

/// Selection, input budget and delivery lifetime for an atomic reservation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeaseLlmRequests<'a> {
    /// Stage and selection criteria for the work.
    pub query: LlmWorkQuery,
    /// Scopes eligible for this reservation.
    pub scope_ids: &'a [ScopeId],
    /// `false` for sequential execution, `true` for batch delivery.
    pub batch: bool,
    /// Generator's byte budget for instructions, input and response schema together.
    pub input_limit_bytes: u32,
    /// Identifier of the generation settings for this stage.
    pub generator_id: GeneratorId,
    /// Maximum number of requests to lease (1..=100).
    pub limit: u32,
    /// Lease lifetime in milliseconds (> 0).
    pub ttl_ms: i64,
    /// Only lease plan groups whose latest pending Memory save time is at or before
    /// this cutoff (UTC Unix milliseconds). A draft uses its fixed input range.
    pub plan_ready_before: Option<i64>,
    /// Filter for `Contents`; ignored for other stages. Batch delivery treats
    /// `All` as `DraftOnly` and rejects `SectionRebuildOnly`.
    pub contents_kind: ContentsWorkKind,
}

/// Reserved work plus information needed to schedule the next attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeasedLlmRequests {
    /// Newly reserved requests, including any whose minimum input did not fit.
    pub requests: Vec<LeasedLlmRequest>,
    /// Scopes with work waiting for Vectors.
    pub waiting_for_vectors: Vec<ScopeId>,
    /// Earliest last save time among plan groups with unleased work, in UTC Unix
    /// milliseconds, using each draft's fixed range. Add the quiet period to schedule a retry.
    pub next_ready_at: Option<i64>,
}

/// One durable reservation and its optional model-facing input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeasedLlmRequest {
    /// Lease identifier used to correlate and settle the request.
    pub request_id: RequestId,
    /// Caller-agnostic ID assigned at lease time for idempotent `record_llm_usage`.
    pub call_id: CallId,
    /// Scope that owns the work.
    pub scope_id: ScopeId,
    /// Stage that prepared the request.
    pub stage: Stage,
    /// Work target within the Scope and stage.
    pub target_key: TargetKey,
    /// Zero-based index of this chunk, or zero for unsplit work.
    pub chunk_index: u32,
    /// Total chunks for this target and stage, including already processed chunks.
    pub chunk_count: u32,
    /// Whether this request was leased for batch delivery.
    pub batch: bool,
    /// Fingerprint used to detect changed work between attempts.
    pub work_hash: [u8; 32],
    /// Lease expiration in UTC Unix milliseconds.
    pub expires_at: i64,
    /// `None` when the minimum input exceeds `input_limit_bytes`.
    pub request: Option<LlmRequest>,
}

/// The first validation failure that prevented a leased response from being saved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum LlmRejection {
    /// The lease has no input because it exceeded the request size limit.
    NoInput,
    /// The response could not be decoded according to the stage's JSON schema.
    JsonInvalid,
    /// An item's short ID is malformed or repeated.
    IdInvalid,
    /// A text field is empty, blank where prohibited, too long, or contains NUL.
    TextInvalid,
    /// A position or category is outside its allowed set.
    UnlistedValue,
    /// A time boundary or day offset is invalid, or an occurrence ends at or before its start.
    TimeInvalid,
    /// An Entity response must choose exactly one of a profile ID and a new name.
    ChoiceInvalid,
    /// A required list of Memory or Claim references is empty.
    EmptyReferences,
    /// A reference identifies no item in the input.
    UnknownReference,
    /// An ID occurs more than once in a single reference list. Repeated target
    /// Claims of an Entity are merged instead.
    DuplicateReference,
    /// A time basis is absent from its Claim's own Memory references.
    UnrelatedReference,
    /// The referenced input text does not support the proposed name.
    NameNotGrounded,
    /// Generated natural language contains an input-local handle absent from the full input text.
    InputHandleInText,
}

impl LlmRejection {
    /// Returns the stable code for logging this rejection.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::NoInput => "NO_INPUT",
            Self::JsonInvalid => "JSON_INVALID",
            Self::IdInvalid => "ID_INVALID",
            Self::TextInvalid => "TEXT_INVALID",
            Self::UnlistedValue => "UNLISTED_VALUE",
            Self::TimeInvalid => "TIME_INVALID",
            Self::ChoiceInvalid => "CHOICE_INVALID",
            Self::EmptyReferences => "EMPTY_REFERENCES",
            Self::UnknownReference => "UNKNOWN_REFERENCE",
            Self::DuplicateReference => "DUPLICATE_REFERENCE",
            Self::UnrelatedReference => "UNRELATED_REFERENCE",
            Self::NameNotGrounded => "NAME_NOT_GROUNDED",
            Self::InputHandleInText => "INPUT_HANDLE_IN_TEXT",
        }
    }
}

/// Result of consuming a lease with a provider response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompleteLlmOutcome {
    /// The response was stored and the work still needs more calls.
    Saved,
    /// The response was stored and the completed work was published.
    Published,
    /// The lease or its input is no longer current.
    Stale,
    /// Validation rejected this response and released the lease.
    Invalid(LlmRejection),
    /// This rejection brought consecutive invalid replies to `max_invalid` and marked the work failed.
    MarkedFailed(LlmRejection),
    /// This batch item was already settled.
    AlreadyProcessed,
}

/// Result of releasing a failed attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailLlmOutcome {
    /// The lease was released without marking the work failed.
    Released,
    /// The work reached the failure limit and was marked failed.
    MarkedFailed,
    /// The lease or its input is no longer current.
    Stale,
    /// This batch item was already settled.
    AlreadyProcessed,
}

/// The next recovery operation is determined by this persisted state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LlmBatchState {
    /// The submission was registered locally but acceptance is unconfirmed.
    Unknown,
    /// A provider receipt is available for polling and collection.
    Submitted,
    /// Remote cleanup is pending and active leases have been released.
    Deleting,
}

/// An attached item retains its accounting identity after cancellation or completion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LlmRequestStatus {
    /// The lease can still accept a result.
    Active,
    /// The lease was released or expired without processing the item.
    Abandoned,
    /// The result or failure has already been handled.
    Processed,
}

/// Binds surviving leases to a submission before its first network call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BeginLlmBatch<'a> {
    /// Local identifier assigned before contacting the Provider.
    pub submission_id: SubmissionId,
    /// Provider identifier for this submission.
    pub provider_id: &'a str,
    /// Model identifier for this submission.
    pub model_id: &'a str,
    /// Batch leases to attach, in submission order.
    pub request_ids: &'a [RequestId],
    /// Start of the submission attempt in UTC Unix milliseconds.
    pub started_at: i64,
    /// Submission expiration in UTC Unix milliseconds.
    pub expires_at: i64,
}

/// Metadata for one currently reserved input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveLlmRequest {
    /// Lease identifier used to correlate and settle the request.
    pub request_id: RequestId,
    /// Stable identifier for recording usage once, including during replay.
    pub call_id: CallId,
    /// Scope that owns the work.
    pub scope_id: ScopeId,
    /// Stage that prepared the request.
    pub stage: Stage,
    /// Work target within the Scope and stage.
    pub target_key: TargetKey,
    /// Zero-based index of this chunk, or zero for unsplit work.
    pub chunk_index: u32,
    /// Total chunks for this target and stage, including already processed chunks.
    pub chunk_count: u32,
    /// Whether this request was leased for batch delivery.
    pub batch: bool,
    /// Attached submission, if the batch has been registered.
    pub submission_id: Option<SubmissionId>,
    /// Identifier of the generation settings for this stage.
    pub generator_id: GeneratorId,
    /// Lease creation time in UTC Unix milliseconds.
    pub created_at: i64,
    /// Lease expiration in UTC Unix milliseconds.
    pub expires_at: i64,
}

/// Metadata for accounting and replay of one provider result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmBatchItemView {
    /// Lease identifier used to correlate and settle the request.
    pub request_id: RequestId,
    /// Stable identifier for recording usage once, including during replay.
    pub call_id: CallId,
    /// Scope that owns the work.
    pub scope_id: ScopeId,
    /// Stage that prepared the request.
    pub stage: Stage,
    /// Work target within the Scope and stage.
    pub target_key: TargetKey,
    /// Zero-based index of this chunk, or zero for unsplit work.
    pub chunk_index: u32,
    /// Identifier of the generation settings for this stage.
    pub generator_id: GeneratorId,
    /// Whether this item can still accept a result.
    pub status: LlmRequestStatus,
}

/// A persisted submission with its receipt and members.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmBatchView {
    /// Local identifier assigned before contacting the Provider.
    pub submission_id: SubmissionId,
    /// Provider identifier for this submission.
    pub provider_id: String,
    /// Model identifier for this submission.
    pub model_id: String,
    /// Current recovery state of the submission.
    pub state: LlmBatchState,
    /// Whether cancellation intent has been recorded locally.
    pub cancel_requested: bool,
    /// Stored provider receipt, if submission was confirmed.
    pub receipt: Option<Vec<u8>>,
    /// Start of the submission attempt in UTC Unix milliseconds.
    pub started_at: i64,
    /// Recorded end of an ambiguous submission attempt in UTC Unix milliseconds, if known.
    pub ended_at: Option<i64>,
    /// Submission expiration in UTC Unix milliseconds.
    pub expires_at: i64,
    /// Attached requests, including abandoned and processed items.
    pub items: Vec<LlmBatchItemView>,
}

/// Unreserved work, active leases and vector readiness for the selected scopes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmWorkStatus {
    /// Unleased work units, capped at the requested limit.
    pub pending_unleased: u64,
    /// Number of active, unexpired leases for this selection.
    pub active_requests: u64,
    /// Scopes with work waiting for Vectors.
    pub waiting_for_vectors: Vec<ScopeId>,
    /// Earliest last pending Memory save time among plan groups with unleased work,
    /// in UTC Unix milliseconds, using each draft's fixed range.
    pub earliest_last_saved_at: Option<i64>,
}
