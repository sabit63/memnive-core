//! Vectors of Memories, Claims and Entities.
//!
//! The caller calls the embedding API. The core lists what is missing,
//! stores every chunk of a subject together and never rewrites a stored
//! Vector.

pub(crate) mod math;

use crate::cancel::Cancel;
use crate::db::Core;
use crate::error::Result;
use crate::ids::{ClaimId, EntityId, InputId, ScopeId, TargetId};
use crate::types::{VectorSubject, VectorTarget};

/// The record a Vector is made from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VectorSubjectId {
    /// The body of a Memory.
    Memory(InputId),
    /// The text of a Claim.
    Claim(ClaimId),
    /// The name of an Entity.
    EntityName(EntityId),
    /// The description of an Entity.
    EntityDescription(EntityId),
}

impl VectorSubjectId {
    /// The kind of subject.
    #[must_use]
    pub const fn subject(&self) -> VectorSubject {
        match self {
            Self::Memory(_) => VectorSubject::Memory,
            Self::Claim(_) => VectorSubject::Claim,
            Self::EntityName(_) => VectorSubject::EntityName,
            Self::EntityDescription(_) => VectorSubject::EntityDescription,
        }
    }
}

/// One chunk of a subject that needs a Vector.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VectorChunk {
    /// The number of the chunk, from 0.
    pub index: u32,
    /// The first scalar of the chunk in the subject's text.
    pub start_char: u32,
    /// The scalar after the chunk.
    pub end_char: u32,
    /// The text of the chunk.
    pub text: String,
}

/// A subject without Vectors for a target, with all of its chunks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MissingVectors {
    /// The subject.
    pub subject: VectorSubjectId,
    /// Every chunk, in order.
    pub chunks: Vec<VectorChunk>,
}

/// The Vectors of every chunk of one subject, in chunk order.
#[derive(Clone, Debug, PartialEq)]
pub struct SubjectVectors {
    /// The subject.
    pub subject: VectorSubjectId,
    /// One Vector per chunk.
    pub vectors: Vec<Vec<f32>>,
}

/// What `save_vectors` did with one subject.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveVectorsOutcome {
    /// Every chunk was stored.
    Saved,
    /// The subject already has Vectors for the target; nothing changed.
    AlreadySaved,
    /// Nothing was stored for the subject.
    Rejected(VectorRejection),
}

/// Why the Vectors of a subject were not stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VectorRejection {
    /// The subject no longer exists.
    SubjectMissing,
    /// The number of Vectors differs from the number of chunks.
    ChunkCountMismatch,
    /// A Vector's length differs from the target's dimensions.
    DimensionMismatch,
    /// A Vector holds a value that is not finite, or its norm is zero.
    NotComparable,
}

#[expect(unused_variables, reason = "implemented by stream C")]
impl Core {
    /// Lists subjects that have no Vectors for the target and no failure
    /// mark, each with all of its chunks.
    ///
    /// # Errors
    /// - [`crate::Error::UnknownScope`] for an unknown Scope.
    /// - [`crate::Error::VectorTargetMismatch`] if the target is registered
    ///   with other parameters.
    pub fn missing_vector_chunks(
        &self,
        target: &VectorTarget,
        subject: VectorSubject,
        scope_ids: &[ScopeId],
        limit: u32,
        cancel: &Cancel,
    ) -> Result<Vec<MissingVectors>> {
        todo!()
    }

    /// Stores the Vectors of whole subjects. A subject is stored only when
    /// it still exists and its chunks and dimensions match the target.
    ///
    /// # Errors
    /// Returns [`crate::Error::VectorTargetMismatch`] if the target is
    /// registered with other parameters.
    pub fn save_vectors(
        &self,
        target: &VectorTarget,
        subjects: &[SubjectVectors],
        cancel: &Cancel,
    ) -> Result<Vec<SaveVectorsOutcome>> {
        todo!()
    }

    /// Marks a subject the caller cannot embed, so it leaves the list of
    /// missing Vectors. Registers the target if it is new.
    ///
    /// # Errors
    /// - [`crate::Error::VectorTargetMismatch`] if the target is registered
    ///   with other parameters.
    /// - [`crate::Error::Invalid`] for a reason code out of range.
    pub fn mark_vector_failed(
        &self,
        target: &VectorTarget,
        subject: VectorSubjectId,
        reason: &str,
        cancel: &Cancel,
    ) -> Result<()> {
        todo!()
    }

    /// Removes every failure mark of a target. Returns how many it removed.
    ///
    /// # Errors
    /// Returns an error if the write fails.
    pub fn clear_vector_failures(&self, target_id: TargetId, cancel: &Cancel) -> Result<u64> {
        todo!()
    }

    /// Deletes every Vector and failure mark of a target, in every Scope,
    /// and the target's registration. Returns how many Vectors it deleted.
    ///
    /// # Errors
    /// Returns an error if the write fails.
    pub fn delete_vectors(&self, target_id: TargetId, cancel: &Cancel) -> Result<u64> {
        todo!()
    }
}
