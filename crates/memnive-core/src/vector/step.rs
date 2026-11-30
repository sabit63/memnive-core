use super::{
    ChunkVector, MAX_TEXTS_PER_CALL, MissingVectors, SaveVectorsOutcome, SubjectStorage,
    SubjectVectors, VectorRejection, VectorSubjectId, entity_similarity, missing_chunks,
    target_registered, vector_deletions,
};
use crate::db::{Reader, Writer, require_scope};
use crate::{
    ApiError, ApiErrorKind, Cancel, Core, Embedder, Error, Invalid, InvalidReason, Result, ScopeId,
    VectorSubject, VectorTarget,
};

/// Limits and candidate selection for one Vector step.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VectorPolicy {
    /// Maximum texts per Embedding call, from 1 through 64. Defaults to 8.
    pub texts_per_call: u32,
    /// Inclusive Entity candidate floor on the (cosine + 1) / 2 scale, from 0 to 1.
    /// Defaults to 0.80.
    pub entity_min_similarity: Option<f64>,
}

impl Default for VectorPolicy {
    fn default() -> Self {
        Self {
            texts_per_call: 8,
            entity_min_similarity: None,
        }
    }
}

/// Whether any work was selected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VectorStep {
    /// No admitted Scope has a record without Vectors for the target.
    Idle,
    /// One batch of records was selected.
    Ran(VectorStepReport),
}

/// The selected work and the number of Embedding calls attempted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VectorStepReport {
    /// The Scope of the selected records.
    pub scope_id: ScopeId,
    /// The kind of the selected records.
    pub subject: VectorSubject,
    /// Embedding calls made, including a failed last call.
    pub calls: u32,
    /// How the step ended.
    pub outcome: VectorStepOutcome,
}

/// How one Vector step ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VectorStepOutcome {
    /// The responses were stored.
    Saved {
        /// Records whose Vectors were newly stored.
        saved: u32,
        /// Records marked failed because a Vector was not finite or had a zero norm.
        marked: Vec<VectorSubjectId>,
    },
    /// A Vector deletion invalidated the selection.
    Stale,
    /// Admission was denied before a call. Nothing was saved.
    NotAdmitted,
    /// The provider failed. This step leaves no failure marks.
    ApiFailed(ApiError),
}

struct Selection {
    scope_id: ScopeId,
    subject: VectorSubject,
    records: Vec<MissingVectors>,
    deletions: i64,
}

fn select(
    reader: &Reader<'_>,
    scope_ids: &[ScopeId],
    target: &VectorTarget,
    limit: u32,
) -> Result<Option<Selection>> {
    target_registered(reader, target)?;
    for &scope in scope_ids {
        reader.check()?;
        require_scope(reader, scope)?;
    }
    for subject in [
        VectorSubject::Memory,
        VectorSubject::Claim,
        VectorSubject::EntityName,
        VectorSubject::EntityDescription,
    ] {
        for &scope_id in scope_ids {
            reader.check()?;
            let scopes = serde_json::json!([scope_id.to_string()]).to_string();
            let records = missing_chunks(reader, target, subject, &scopes, limit, limit as usize)?;
            if !records.is_empty() {
                return Ok(Some(Selection {
                    scope_id,
                    subject,
                    records,
                    deletions: vector_deletions(reader)?,
                }));
            }
        }
    }
    Ok(None)
}

impl Core {
    /// Embeds a prefix of whole records of one kind in one Scope. Each call
    /// requires fresh admission. After the last response, saving runs to completion.
    ///
    /// # Errors
    /// Returns an error for invalid policy or target parameters, unknown Scopes,
    /// cancellation before or during a call, or a database failure.
    pub fn run_vector_step(
        &self,
        scope_ids: &[ScopeId],
        embedder: &dyn Embedder,
        admit: &dyn Fn(ScopeId) -> bool,
        policy: &VectorPolicy,
        cancel: &Cancel,
    ) -> Result<VectorStep> {
        if !(1..=MAX_TEXTS_PER_CALL).contains(&policy.texts_per_call) {
            return Err(Invalid::new("texts_per_call", InvalidReason::OutOfRange).into());
        }
        let floor = entity_similarity(policy.entity_min_similarity)?;
        let target = embedder.target();
        let Some(selection) = self.read(cancel, |reader| {
            select(reader, scope_ids, &target, policy.texts_per_call)
        })?
        else {
            return Ok(VectorStep::Idle);
        };
        let report = |calls, outcome| {
            Ok(VectorStep::Ran(VectorStepReport {
                scope_id: selection.scope_id,
                subject: selection.subject,
                calls,
                outcome,
            }))
        };
        let texts: Vec<_> = selection
            .records
            .iter()
            .flat_map(|r| r.chunks.iter().map(|chunk| chunk.text.as_str()))
            .collect();
        let mut calls = 0;
        let mut embeddings = Vec::with_capacity(texts.len());
        for batch in texts.chunks(policy.texts_per_call as usize) {
            cancel.check()?;
            if !admit(selection.scope_id) {
                return report(calls, VectorStepOutcome::NotAdmitted);
            }
            cancel.check()?;
            calls += 1;
            let vectors = match embedder.embed(batch, cancel) {
                Ok(vectors) => vectors,
                Err(error) if error.kind == ApiErrorKind::Cancelled => {
                    return Err(Error::Cancelled);
                }
                Err(error) => return report(calls, VectorStepOutcome::ApiFailed(error)),
            };
            if vectors.len() != batch.len()
                || vectors
                    .iter()
                    .any(|vector| vector.len() != target.dimensions as usize)
            {
                return report(
                    calls,
                    VectorStepOutcome::ApiFailed(ApiErrorKind::InvalidResponse.into()),
                );
            }
            embeddings.extend(vectors);
        }

        let mut embeddings = embeddings.into_iter();
        let subjects: Vec<_> = selection
            .records
            .into_iter()
            .map(|record| SubjectVectors {
                subject: record.subject,
                vectors: record
                    .chunks
                    .into_iter()
                    .zip(&mut embeddings)
                    .map(|(chunk, vector)| ChunkVector {
                        index: chunk.index,
                        vector,
                    })
                    .collect(),
            })
            .collect();
        let outcome = self.save_vector_batch(
            &target,
            &subjects,
            floor,
            Some(selection.deletions),
            &Cancel::new(),
            |writer, outcomes| finish_step(writer, &target, &subjects, outcomes),
        )?;
        report(calls, outcome.unwrap_or(VectorStepOutcome::Stale))
    }
}

fn finish_step(
    writer: &Writer<'_>,
    target: &VectorTarget,
    subjects: &[SubjectVectors],
    outcomes: Vec<SaveVectorsOutcome>,
) -> Result<VectorStepOutcome> {
    let mut saved = 0;
    let mut marked = Vec::new();
    let mut registered = target_registered(writer, target)?;
    for (record, outcome) in subjects.iter().zip(outcomes) {
        match outcome {
            SaveVectorsOutcome::Saved => saved += 1,
            SaveVectorsOutcome::AlreadySaved
            | SaveVectorsOutcome::Rejected(VectorRejection::SubjectMissing) => {}
            SaveVectorsOutcome::Rejected(VectorRejection::NotComparable) => {
                let storage = SubjectStorage::for_subject(record.subject.subject());
                // A forget can commit between preparation and this write.
                if let Some((row, false)) =
                    storage.subject_status(writer, target.id, record.subject.as_bytes())?
                {
                    storage.mark_failure(writer, target, row, &mut registered)?;
                    marked.push(record.subject);
                }
            }
            SaveVectorsOutcome::Rejected(
                VectorRejection::ChunkMismatch | VectorRejection::DimensionMismatch,
            ) => return Err(Error::Corrupt("inconsistent Vector step chunks")),
        }
    }
    Ok(VectorStepOutcome::Saved { saved, marked })
}

#[cfg(test)]
mod tests;
