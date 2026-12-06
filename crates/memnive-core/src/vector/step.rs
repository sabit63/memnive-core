use super::{
    ChunkVector, MAX_TEXTS_PER_CALL, MissingVectors, SaveVectorsOutcome, SubjectStorage,
    SubjectVectors, VectorChunk, VectorRejection, VectorSubjectId, entity_similarity, math,
    missing_chunks, target_registered, vector_deletions,
};
use crate::api::PROBE_TEXT;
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

impl VectorMark {
    /// Stable reason code stored in the failure mark and returned by [`Core::vector_failure_summary`].
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::NotComparable => "VECTOR_REJECTED",
            Self::InputRejected(_) => "VECTOR_INPUT_REJECTED",
        }
    }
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
    /// requires fresh admission for the selected Scope and kind. After the last
    /// response, saving runs to completion.
    ///
    /// # Errors
    /// Returns an error for invalid policy or target parameters, unknown Scopes,
    /// cancellation before or during a call, or a database failure.
    pub fn run_vector_step(
        &self,
        scope_ids: &[ScopeId],
        embedder: &dyn Embedder,
        admit: &dyn Fn(ScopeId, VectorSubject) -> bool,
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
            subject: selection.subject,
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
            Self::Api(error) => error
                .kind
                .input_rejection_status()
                .map(|status| (error, status))
                .ok_or(Self::Api(error)),
            other => Err(other),
        }
    }
}

struct EmbeddingCalls<'a> {
    embedder: &'a dyn Embedder,
    admit: &'a dyn Fn(ScopeId, VectorSubject) -> bool,
    scope: ScopeId,
    subject: VectorSubject,
    cancel: &'a Cancel,
    dimensions: usize,
    limit: usize,
    count: u32,
}

// A record becomes permanently rejected within this batch only after one of
// its chunks is rejected on its own. Earlier successful replies stay in order.
struct BatchReplies {
    records: Vec<std::result::Result<Vec<ChunkVector>, u16>>,
    first_rejection: Option<ApiError>,
    saw_comparable: bool,
}

impl EmbeddingCalls<'_> {
    fn send_selection(
        &mut self,
        records: &[MissingVectors],
    ) -> std::result::Result<EmbeddedRecords, CallFailure> {
        let mut replies = BatchReplies {
            records: vec![Ok(Vec::new()); records.len()],
            first_rejection: None,
            saw_comparable: false,
        };
        let chunks: Vec<_> = records
            .iter()
            .enumerate()
            .flat_map(|(record, entry)| entry.chunks.iter().map(move |chunk| (record, chunk)))
            .collect();
        for batch in chunks.chunks(self.limit) {
            self.send_chunks(batch, &mut replies)?;
        }

        let mut batch = EmbeddedRecords::default();
        for (record, reply) in records.iter().zip(replies.records) {
            match reply {
                Ok(vectors) => batch.vectors.push(SubjectVectors {
                    subject: record.subject,
                    vectors,
                }),
                Err(status) => batch
                    .rejected
                    .push((record.subject, VectorMark::InputRejected(status))),
            }
        }
        if !batch.rejected.is_empty()
            && !replies.saw_comparable
            && let Some(first) = replies.first_rejection
        {
            match self.call(&[PROBE_TEXT]) {
                Ok(vectors) if math::is_comparable(&vectors[0]) => {}
                Ok(_) | Err(CallFailure::Api(_)) => return Err(CallFailure::Api(first)),
                Err(other) => return Err(other),
            }
        }
        Ok(batch)
    }

    fn send_chunks(
        &mut self,
        chunks: &[(usize, &VectorChunk)],
        replies: &mut BatchReplies,
    ) -> std::result::Result<(), CallFailure> {
        // We visit chunks left to right in record order. A previous call can
        // already have rejected the record at the start of this slice.
        let skipped = chunks.partition_point(|(record, _)| replies.records[*record].is_err());
        let chunks = &chunks[skipped..];
        if chunks.is_empty() {
            return Ok(());
        }
        let texts: Vec<_> = chunks
            .iter()
            .map(|(_, chunk)| chunk.text.as_str())
            .collect();
        match self.call(&texts) {
            Ok(vectors) => {
                for (&(record, chunk), vector) in chunks.iter().zip(vectors) {
                    replies.saw_comparable = replies.saw_comparable || math::is_comparable(&vector);
                    if let Ok(stored) = &mut replies.records[record] {
                        stored.push(ChunkVector {
                            index: chunk.index,
                            vector,
                        });
                    }
                }
            }
            Err(failure) => {
                let (error, status) = failure.input_rejection()?;
                replies.first_rejection.get_or_insert(error);
                if let [(record, _)] = chunks {
                    replies.records[*record] = Err(status);
                } else {
                    let (left, right) = chunks.split_at(chunks.len() / 2);
                    self.send_chunks(left, replies)?;
                    self.send_chunks(right, replies)?;
                }
            }
        }
        Ok(())
    }

    fn call(&mut self, texts: &[&str]) -> std::result::Result<Vec<Vec<f32>>, CallFailure> {
        if self.cancel.is_cancelled() {
            return Err(CallFailure::Cancelled);
        }
        if !(self.admit)(self.scope, self.subject) {
            return Err(CallFailure::NotAdmitted);
        }
        if self.cancel.is_cancelled() {
            return Err(CallFailure::Cancelled);
        }
        self.count += 1;
        let vectors = self
            .embedder
            .embed_for_storage(texts, self.cancel)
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
        if let Some((row, false)) = storage.subject_status(writer, target.id, subject.as_bytes())?
            && storage.mark_failure(writer, target, row, reason, &mut registered)?
        {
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
