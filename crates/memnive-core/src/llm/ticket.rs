//! The preparation ticket for saving an LLM response or marking failure.
//!
//! Pass the ticket returned by [`Core::prepare_llm_input`](crate::Core::prepare_llm_input)
//! directly to [`Core::save_llm_response`](crate::Core::save_llm_response) or
//! [`Core::mark_llm_failed`](crate::Core::mark_llm_failed). The core rebuilds the
//! input for extraction and Claim work. For an Entity it checks the
//! membership and candidate matches recorded on the ticket.
//! Marking an Entity failure also checks whether any of that source's pairs
//! changed since preparation. A Claim failure applies to the pairs described
//! by the rebuilt input, including the first pair if it did not fit.

use super::prompt;
use crate::ids::{ScopeId, TargetKey};
use crate::types::Stage;

/// What one prepared LLM input was built from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ticket {
    pub(crate) stage: Stage,
    pub(crate) scope_id: ScopeId,
    pub(crate) target_key: TargetKey,
    pub(crate) input_limit_bytes: u32,
    /// The fingerprint of the input: the IDs and content hashes of what was
    /// read, the read position, the draft's ID and revision, and the prompt
    /// fingerprint (for Claim work, the judgment mark of the Scope).
    /// Entity tickets leave this field at its initial value and do not use it.
    pub(crate) input_fingerprint: [u8; 32],
    /// The Entity source's pair digest at preparation, including pairs outside
    /// the input. Used when marking Entity work as failed.
    pub(crate) source_pairs_digest: Option<[u8; 32]>,
    /// For the first `plan` ticket of a group: the largest `row_id` at the
    /// preparation, which fixes what this round of extraction reads.
    pub(crate) max_input_row_id: Option<i64>,
    /// Set for Entity work even when no candidate could be sent.
    pub(super) entity_comparison: Option<super::entity::ComparisonTicket>,
}

impl Ticket {
    pub(super) fn markdown_limit(&self) -> usize {
        (self.input_limit_bytes as usize).saturating_sub(prompt::for_stage(self.stage).byte_len())
    }

    /// The stage of the work.
    #[must_use]
    pub const fn stage(&self) -> Stage {
        self.stage
    }

    /// The Scope of the work.
    #[must_use]
    pub const fn scope_id(&self) -> ScopeId {
        self.scope_id
    }

    /// The unit of work.
    #[must_use]
    pub const fn target_key(&self) -> TargetKey {
        self.target_key
    }
}
