//! The preparation ticket: everything needed to rebuild one LLM input.
//!
//! The core records no prepared input. A ticket travels with the input, and
//! comes back with the response or a failure mark. The core rebuilds the
//! input from the ticket and its current data; if the fingerprint differs,
//! the ticket is stale. A ticket grants nothing, so it is not signed.

use crate::error::{Error, Result};
use crate::ids::{PromptFingerprint, ScopeId, TargetId, TargetKey};
use crate::types::{Stage, VectorTarget};

/// The layout version of an encoded ticket.
const VERSION: u8 = 1;

/// What one prepared LLM input was built from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ticket {
    pub(crate) stage: Stage,
    pub(crate) scope_id: ScopeId,
    pub(crate) target_key: TargetKey,
    pub(crate) prompt: PromptFingerprint,
    pub(crate) input_limit_bytes: u32,
    /// The target used to choose candidates, for the stages that choose any.
    pub(crate) vector_target: Option<VectorTarget>,
    /// The fingerprint of the input: the IDs and content hashes of what was
    /// read, the read position, the draft's ID and revision, and the prompt.
    pub(crate) input_fingerprint: [u8; 32],
    /// For the first `plan` ticket of a group: the largest `row_id` at the
    /// preparation, which fixes what this round of extraction reads.
    pub(crate) max_input_row_id: Option<i64>,
}

impl Ticket {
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

    /// The bytes to carry between `prepare_llm_input` and the calls that
    /// take a ticket.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = vec![VERSION, self.stage as u8];
        out.extend_from_slice(self.scope_id.as_bytes());
        out.extend_from_slice(self.target_key.as_bytes());
        out.extend_from_slice(self.prompt.as_bytes());
        out.extend_from_slice(&self.input_limit_bytes.to_le_bytes());
        match &self.vector_target {
            Some(target) => {
                out.push(1);
                out.extend_from_slice(target.id.as_bytes());
                out.extend_from_slice(&target.dimensions.to_le_bytes());
                out.extend_from_slice(&target.max_chars.to_le_bytes());
            }
            None => out.push(0),
        }
        out.extend_from_slice(&self.input_fingerprint);
        match self.max_input_row_id {
            Some(row_id) => {
                out.push(1);
                out.extend_from_slice(&row_id.to_le_bytes());
            }
            None => out.push(0),
        }
        out
    }

    /// Reads a ticket made by [`Ticket::to_bytes`].
    ///
    /// # Errors
    /// Returns [`Error::InvalidTicket`] for any other bytes.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let mut input = Input(bytes);
        if input.byte()? != VERSION {
            return Err(Error::InvalidTicket);
        }
        let stage = *Stage::ALL
            .get(usize::from(input.byte()?))
            .ok_or(Error::InvalidTicket)?;
        let ticket = Self {
            stage,
            scope_id: ScopeId::from_bytes(input.array()?),
            target_key: TargetKey::from_bytes(input.array()?),
            prompt: PromptFingerprint::from_bytes(input.array()?),
            input_limit_bytes: u32::from_le_bytes(input.array()?),
            vector_target: input.optional(|input| {
                Ok(VectorTarget {
                    id: TargetId::from_bytes(input.array()?),
                    dimensions: u32::from_le_bytes(input.array()?),
                    max_chars: u32::from_le_bytes(input.array()?),
                })
            })?,
            input_fingerprint: input.array()?,
            max_input_row_id: input.optional(|input| Ok(i64::from_le_bytes(input.array()?)))?,
        };
        if input.0.is_empty() {
            Ok(ticket)
        } else {
            Err(Error::InvalidTicket)
        }
    }
}

struct Input<'a>(&'a [u8]);

impl Input<'_> {
    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let (head, rest) = self
            .0
            .split_first_chunk::<N>()
            .ok_or(Error::InvalidTicket)?;
        self.0 = rest;
        Ok(*head)
    }

    fn byte(&mut self) -> Result<u8> {
        Ok(self.array::<1>()?[0])
    }

    fn optional<T>(&mut self, read: impl FnOnce(&mut Self) -> Result<T>) -> Result<Option<T>> {
        match self.byte()? {
            0 => Ok(None),
            1 => read(self).map(Some),
            _ => Err(Error::InvalidTicket),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ticket(vector_target: Option<VectorTarget>, max_input_row_id: Option<i64>) -> Ticket {
        Ticket {
            stage: Stage::Contents,
            scope_id: ScopeId::from_bytes([1; 16]),
            target_key: TargetKey::from_bytes([2; 32]),
            prompt: PromptFingerprint::from_bytes([3; 32]),
            input_limit_bytes: 65_536,
            vector_target,
            input_fingerprint: [4; 32],
            max_input_row_id,
        }
    }

    #[test]
    fn tickets_round_trip_through_bytes() {
        let target = VectorTarget {
            id: TargetId::from_bytes([5; 32]),
            dimensions: 1_536,
            max_chars: 2_000,
        };
        for ticket in [ticket(None, None), ticket(Some(target), Some(42))] {
            assert_eq!(Ticket::from_bytes(&ticket.to_bytes()).unwrap(), ticket);
        }
    }

    #[test]
    fn other_bytes_are_refused() {
        let bytes = ticket(None, None).to_bytes();
        let mut longer = bytes.clone();
        longer.push(0);
        let mut versioned = bytes.clone();
        versioned[0] = 9;
        let mut staged = bytes.clone();
        staged[1] = 5;
        for bad in [&bytes[..bytes.len() - 1], &longer, &versioned, &staged, &[]] {
            assert!(matches!(Ticket::from_bytes(bad), Err(Error::InvalidTicket)));
        }
    }
}
