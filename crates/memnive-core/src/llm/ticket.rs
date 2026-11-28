//! Internal reconstruction and validation data for an active request.

use super::prompt;
use crate::ids::{ScopeId, TargetKey};
use crate::types::Stage;

/// What one prepared LLM input was built from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Ticket {
    pub(super) chunk: Option<i64>,
    pub(crate) stage: Stage,
    pub(crate) scope_id: ScopeId,
    pub(crate) target_key: TargetKey,
    pub(crate) input_limit_bytes: u32,
    /// The fingerprint of the input: the IDs and content hashes of what was
    /// read for this chunk or section, their order and the prompt
    /// fingerprint (for Claim work, the judgment mark of the Scope).
    /// Entity tickets leave this field at its initial value and do not use it.
    pub(crate) input_fingerprint: [u8; 32],
    /// Set for Entity work even when no candidate could be sent.
    pub(super) entity_comparison: Option<super::entity::ComparisonTicket>,
}

impl Ticket {
    pub(super) fn markdown_limit(&self) -> usize {
        (self.input_limit_bytes as usize).saturating_sub(prompt::for_stage(self.stage).byte_len())
    }
}
