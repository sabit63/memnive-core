//! Stage profile will be implemented by stream F.

use super::{LlmWork, ReadView, Rebuilt, SaveLlmOutcome, Ticket};
use crate::db::{Reader, Writer};
use crate::error::Result;
use crate::ids::{PromptFingerprint, ScopeId};
use crate::types::VectorTarget;
use serde::Serialize;

/// The structured input for the profile stage.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ProfileInput {}

pub(super) struct Prepared {
    pub(super) input: ProfileInput,
}

pub(super) fn list(
    _reader: &Reader<'_>,
    _scopes: &[ScopeId],
    _prompt: PromptFingerprint,
    _vector_target: Option<&VectorTarget>,
    _limit: u32,
) -> Result<Vec<LlmWork>> {
    todo!()
}

pub(super) fn prepare(_db: &ReadView<'_>, _ticket: &Ticket) -> Result<Option<Rebuilt<Prepared>>> {
    todo!()
}

pub(super) fn save(
    _writer: &Writer<'_>,
    _ticket: &Ticket,
    _prepared: Prepared,
    _response: &str,
) -> Result<SaveLlmOutcome> {
    todo!()
}
