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
    pub query: LlmWorkQuery,
    pub scope_ids: &'a [ScopeId],
    /// `false` for sequential execution, `true` for batch delivery.
    pub batch: bool,
    pub input_limit_bytes: u32,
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
    pub requests: Vec<LeasedLlmRequest>,
    pub waiting_for_vectors: Vec<ScopeId>,
    /// Earliest last save time among plan groups with unleased work, in UTC Unix
    /// milliseconds, using each draft's fixed range. Add the quiet period to schedule a retry.
    pub next_ready_at: Option<i64>,
}

/// One durable reservation and its optional model-facing input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeasedLlmRequest {
    pub request_id: RequestId,
    /// Caller-agnostic ID assigned at lease time for idempotent `record_llm_usage`.
    pub call_id: CallId,
    pub scope_id: ScopeId,
    pub stage: Stage,
    pub target_key: TargetKey,
    pub chunk_index: u32,
    pub chunk_count: u32,
    pub batch: bool,
    pub work_hash: [u8; 32],
    pub expires_at: i64,
    /// `None` when the minimum input exceeds `input_limit_bytes`.
    pub request: Option<LlmRequest>,
}

/// The first validation failure that prevented a leased response from being saved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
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
        }
    }
}

/// Result of consuming a lease with a provider response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompleteLlmOutcome {
    Saved,
    Published,
    Stale,
    /// Validation rejected this response and released the lease.
    Invalid(LlmRejection),
    /// This rejection brought consecutive invalid replies to `max_invalid` and marked the work failed.
    MarkedFailed(LlmRejection),
    AlreadyProcessed,
}

/// Result of releasing a failed attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailLlmOutcome {
    Released,
    MarkedFailed,
    Stale,
    AlreadyProcessed,
}

/// The next recovery operation is determined by this persisted state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LlmBatchState {
    Unknown,
    Submitted,
    Deleting,
}

/// An attached item retains its accounting identity after cancellation or completion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LlmRequestStatus {
    Active,
    Abandoned,
    Processed,
}

/// Binds surviving leases to a submission before its first network call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BeginLlmBatch<'a> {
    pub submission_id: SubmissionId,
    pub provider_id: &'a str,
    pub model_id: &'a str,
    pub request_ids: &'a [RequestId],
    pub started_at: i64,
    pub expires_at: i64,
}

/// Metadata for one currently reserved input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveLlmRequest {
    pub request_id: RequestId,
    pub call_id: CallId,
    pub scope_id: ScopeId,
    pub stage: Stage,
    pub target_key: TargetKey,
    pub chunk_index: u32,
    pub chunk_count: u32,
    pub batch: bool,
    pub submission_id: Option<SubmissionId>,
    pub generator_id: GeneratorId,
    pub created_at: i64,
    pub expires_at: i64,
}

/// Metadata for accounting and replay of one provider result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmBatchItemView {
    pub request_id: RequestId,
    pub call_id: CallId,
    pub scope_id: ScopeId,
    pub stage: Stage,
    pub target_key: TargetKey,
    pub chunk_index: u32,
    pub generator_id: GeneratorId,
    pub status: LlmRequestStatus,
}

/// A persisted submission with its receipt and members.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmBatchView {
    pub submission_id: SubmissionId,
    pub provider_id: String,
    pub model_id: String,
    pub state: LlmBatchState,
    pub cancel_requested: bool,
    pub receipt: Option<Vec<u8>>,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub expires_at: i64,
    pub items: Vec<LlmBatchItemView>,
}

/// Unreserved work, active leases and vector readiness for the selected scopes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmWorkStatus {
    /// Unleased work units, capped at the requested limit.
    pub pending_unleased: u64,
    pub active_requests: u64,
    pub waiting_for_vectors: Vec<ScopeId>,
    /// Earliest last pending Memory save time among plan groups with unleased work,
    /// in UTC Unix milliseconds, using each draft's fixed range.
    pub earliest_last_saved_at: Option<i64>,
}
