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
    /// Embedding calls made, including failed calls, retries and the provider check.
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
        /// Records marked failed for this target and the reason for each mark.
        marked: Vec<(VectorSubjectId, VectorMark)>,
    },
    /// A Vector deletion invalidated the selection.
    Stale,
    /// Admission was denied before a call. Nothing was saved.
    NotAdmitted,
    /// The provider failed. This step leaves no failure marks.
    ApiFailed(ApiError),
}

/// Why a Vector step marked a record failed for the target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VectorMark {
    /// A returned Vector contained a non-finite value or had a zero norm.
    NotComparable,
    /// A working provider rejected this record's input.
    InputRejected(
        /// The HTTP status returned for this record.
        u16,
    ),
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
        let mut calls = EmbeddingCalls {
            embedder,
            admit,
            scope: selection.scope_id,
            cancel,
            dimensions: target.dimensions as usize,
            limit: policy.texts_per_call as usize,
            count: 0,
        };
        let batch = match calls.send_selection(&selection.records) {
            Ok(batch) => batch,
            Err(CallFailure::NotAdmitted) => {
                return report(calls.count, VectorStepOutcome::NotAdmitted);
            }
            Err(CallFailure::Cancelled) => return Err(Error::Cancelled),
            Err(CallFailure::Api(error)) => {
                return report(calls.count, VectorStepOutcome::ApiFailed(error));
            }
        };
        let outcome = self.save_vector_batch(
            &target,
            &batch.vectors,
            floor,
            Some(selection.deletions),
            &Cancel::new(),
            |writer, outcomes| finish_step(writer, &target, &batch, outcomes),
        )?;
        report(calls.count, outcome.unwrap_or(VectorStepOutcome::Stale))
    }
}

#[derive(Default)]
struct EmbeddedRecords {
    vectors: Vec<SubjectVectors>,
    rejected: Vec<(VectorSubjectId, VectorMark)>,
}

enum CallFailure {
    NotAdmitted,
    Cancelled,
    Api(ApiError),
}

impl CallFailure {
    fn input_rejection(self) -> std::result::Result<(ApiError, u16), Self> {
        match self {
            Self::Api(
                error @ ApiError {
                    kind: ApiErrorKind::HttpStatus(status @ (400 | 413 | 422)),
                    ..
                },
            ) => Ok((error, status)),
            other => Err(other),
        }
    }
}

struct EmbeddingCalls<'a> {
    embedder: &'a dyn Embedder,
    admit: &'a dyn Fn(ScopeId) -> bool,
    scope: ScopeId,
    cancel: &'a Cancel,
    dimensions: usize,
    limit: usize,
    count: u32,
}

impl EmbeddingCalls<'_> {
    fn send_selection(
        &mut self,
        records: &[MissingVectors],
    ) -> std::result::Result<EmbeddedRecords, CallFailure> {
        let (first_error, status) = match self.embed_records(records) {
            Ok(vectors) => {
                return Ok(EmbeddedRecords {
                    vectors,
                    rejected: Vec::new(),
                });
            }
            Err(failure) => failure.input_rejection()?,
        };

        let mut batch = EmbeddedRecords::default();
        if let [only] = records {
            batch
                .rejected
                .push((only.subject, VectorMark::InputRejected(status)));
        } else {
            for record in records {
                match self.embed_records(std::slice::from_ref(record)) {
                    Ok(vectors) => batch.vectors.extend(vectors),
                    Err(failure) => {
                        let (_, status) = failure.input_rejection()?;
                        batch
                            .rejected
                            .push((record.subject, VectorMark::InputRejected(status)));
                    }
                }
            }
        }
        if batch.vectors.is_empty() {
            match self.call(&["memnive"]) {
                Ok(_) => {}
                Err(CallFailure::Api(_)) => return Err(CallFailure::Api(first_error)),
                Err(other) => return Err(other),
            }
        }
        Ok(batch)
    }

    fn embed_records(
        &mut self,
        records: &[MissingVectors],
    ) -> std::result::Result<Vec<SubjectVectors>, CallFailure> {
        let texts: Vec<_> = records
            .iter()
            .flat_map(|record| record.chunks.iter().map(|chunk| chunk.text.as_str()))
            .collect();
        let mut embeddings = Vec::with_capacity(texts.len());
        for batch in texts.chunks(self.limit) {
            embeddings.extend(self.call(batch)?);
        }
        let mut embeddings = embeddings.into_iter();
        Ok(records
            .iter()
            .map(|record| SubjectVectors {
                subject: record.subject,
                vectors: record
                    .chunks
                    .iter()
                    .zip(&mut embeddings)
                    .map(|(chunk, vector)| ChunkVector {
                        index: chunk.index,
                        vector,
                    })
                    .collect(),
            })
            .collect())
    }

    fn call(&mut self, texts: &[&str]) -> std::result::Result<Vec<Vec<f32>>, CallFailure> {
        if self.cancel.is_cancelled() {
            return Err(CallFailure::Cancelled);
        }
        if !(self.admit)(self.scope) {
            return Err(CallFailure::NotAdmitted);
        }
        if self.cancel.is_cancelled() {
            return Err(CallFailure::Cancelled);
        }
        self.count += 1;
        let vectors =
            self.embedder
                .embed(texts, self.cancel)
                .map_err(|error| match error.kind {
                    ApiErrorKind::Cancelled => CallFailure::Cancelled,
                    _ => CallFailure::Api(error),
                })?;
        if vectors.len() != texts.len()
            || vectors.iter().any(|vector| vector.len() != self.dimensions)
        {
            return Err(CallFailure::Api(ApiErrorKind::InvalidResponse.into()));
        }
        Ok(vectors)
    }
}

fn finish_step(
    writer: &Writer<'_>,
    target: &VectorTarget,
    batch: &EmbeddedRecords,
    outcomes: Vec<SaveVectorsOutcome>,
) -> Result<VectorStepOutcome> {
    let mut saved = 0;
    let mut marked = Vec::new();
    let mut registered = target_registered(writer, target)?;
    let mut mark = |subject: VectorSubjectId, reason| -> Result<()> {
        let storage = SubjectStorage::for_subject(subject.subject());
        // A forget or another save can commit between embedding and this write.
        if let Some((row, false)) = storage.subject_status(writer, target.id, subject.as_bytes())? {
            storage.mark_failure(writer, target, row, &mut registered)?;
            marked.push((subject, reason));
        }
        Ok(())
    };
    for (record, outcome) in batch.vectors.iter().zip(outcomes) {
        match outcome {
            SaveVectorsOutcome::Saved => saved += 1,
            SaveVectorsOutcome::AlreadySaved
            | SaveVectorsOutcome::Rejected(VectorRejection::SubjectMissing) => {}
            SaveVectorsOutcome::Rejected(VectorRejection::NotComparable) => {
                mark(record.subject, VectorMark::NotComparable)?;
            }
            SaveVectorsOutcome::Rejected(
                VectorRejection::ChunkMismatch | VectorRejection::DimensionMismatch,
            ) => return Err(Error::Corrupt("inconsistent Vector step chunks")),
        }
    }
    for &(subject, reason) in &batch.rejected {
        mark(subject, reason)?;
    }
    Ok(VectorStepOutcome::Saved { saved, marked })
}

#[cfg(test)]
mod tests;
