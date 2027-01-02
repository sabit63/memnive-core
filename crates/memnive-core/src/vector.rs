//! Vectors of Memories, Claims and Entities.
//!
//! The core embeds missing subjects and stores their chunks together.

pub(crate) mod math;
mod step;
mod storage;

pub use step::{
    CompletedVectorStep, PreparedVectorStep, VectorMark, VectorPolicy, VectorStep,
    VectorStepOutcome, VectorStepReport,
};

#[cfg(test)]
mod tests;

pub(crate) use self::storage::target_registered;

use rusqlite::{OptionalExtension, params};
use std::collections::HashSet;
use std::ops::ControlFlow;

use crate::WorkFailureSummary;
use crate::cancel::Cancel;
use crate::db::{Core, Reader, Writer, require_scope};
use crate::error::{Error, Invalid, InvalidReason, Result};
use crate::ids::{ClaimId, EntityAliasId, EntityId, InputId, ScopeId, TargetId};
use crate::text::{
    scalar_len,
    split::{SplitError, split},
};
use crate::types::{VectorSubject, VectorTarget, checked_limit};

use self::storage::{
    SubjectStorage, VectorCandidates, clear_failures, delete_embeddings, register_target,
    write_candidate_pairs,
};

pub(crate) const MAX_TEXTS_PER_CALL: u32 = 64;

/// The subjects that must be ready before judgment work is listed.
pub(crate) const JUDGMENT_VECTOR_SUBJECTS: [VectorSubject; 2] =
    [VectorSubject::EntityName, VectorSubject::EntityDescription];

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
    /// One explicit alias of a published Entity.
    EntityAlias(EntityAliasId),
}

impl VectorSubjectId {
    /// The kind of subject.
    #[must_use]
    pub const fn subject(&self) -> VectorSubject {
        match self {
            Self::Memory(_) => VectorSubject::Memory,
            Self::Claim(_) => VectorSubject::Claim,
            Self::EntityAlias(_) => VectorSubject::EntityAlias,
            Self::EntityName(_) => VectorSubject::EntityName,
            Self::EntityDescription(_) => VectorSubject::EntityDescription,
        }
    }

    fn as_bytes(&self) -> &[u8; 16] {
        match self {
            Self::Memory(id) => id.as_bytes(),
            Self::Claim(id) => id.as_bytes(),
            Self::EntityAlias(id) => id.as_bytes(),
            Self::EntityName(id) | Self::EntityDescription(id) => id.as_bytes(),
        }
    }
}

/// One chunk of a subject that needs a Vector.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VectorChunk {
    /// The number of the chunk, from 0.
    pub index: u32,
    /// The text of the chunk.
    pub text: String,
}

/// A subject without Vectors for a target, with all of its chunks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MissingVectors {
    /// The subject.
    pub subject: VectorSubjectId,
    /// Every chunk, in order. Always non-empty.
    pub chunks: Vec<VectorChunk>,
}

/// The Vector for one numbered chunk of a subject.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ChunkVector {
    /// The chunk number returned in [`VectorChunk::index`].
    pub index: u32,
    /// The embedding of the chunk.
    pub vector: Vec<f32>,
}

/// The Vectors of every chunk of one subject. Chunks may arrive in any order.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SubjectVectors {
    /// The subject.
    pub subject: VectorSubjectId,
    /// Exactly one Vector for each chunk index.
    pub vectors: Vec<ChunkVector>,
}

#[cfg(any(test, feature = "testing"))]
/// Candidate selection for newly stored Vectors in one save call.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct SaveVectorsOptions {
    /// Inclusive minimum for Entity name and description matches, on the
    /// `(cosine + 1) / 2` scale. Defaults to 0.80 and accepts 0 through 1.
    pub entity_min_similarity: Option<f64>,
}

/// What `save_vectors` did with one subject.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SaveVectorsOutcome {
    /// Every chunk was stored.
    Saved,
    /// The subject already has Vectors for the target; nothing changed.
    AlreadySaved,
    /// The subject's Vectors were rejected.
    Rejected(VectorRejection),
}

/// Why the Vectors of a subject were not stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VectorRejection {
    /// No published text exists for the subject.
    SubjectMissing,
    /// The chunk indices do not match the target's chunking.
    ChunkMismatch,
    /// A Vector's length differs from the target's dimensions.
    DimensionMismatch,
    /// A Vector holds a value that is not finite, or its norm is zero.
    NotComparable,
}

/// Whether every eligible judgment subject in the Scope has a Vector or a
/// failure mark for the validated target.
pub(crate) fn judgment_vectors_ready(
    reader: &Reader<'_>,
    target_id: TargetId,
    scope_id: ScopeId,
) -> Result<bool> {
    for subject in JUDGMENT_VECTOR_SUBJECTS {
        reader.check()?;
        let storage = SubjectStorage::for_subject(subject);
        let missing: bool = reader
            .prepare_cached(&storage.has_missing_sql())?
            .query_row(params![target_id, scope_id], |row| row.get(0))?;
        if missing {
            return Ok(false);
        }
    }
    Ok(true)
}

impl Core {
    /// Checks a target before embedding without registering it. A valid target
    /// passes if its ID is new or its parameters match the registration.
    ///
    /// # Errors
    /// - [`crate::Error::Invalid`] if `dimensions` or `max_chars` is zero.
    /// - [`crate::Error::VectorTargetMismatch`] if the registered dimensions
    ///   or chunk size differ.
    pub fn check_vector_target(&self, target: &VectorTarget, cancel: &Cancel) -> Result<()> {
        self.read(cancel, |reader| target_registered(reader, target))?;
        Ok(())
    }

    /// Counts subjects that have no Vectors for the target and no failure
    /// mark, up to `limit`. Reads only: it never marks or registers anything.
    ///
    /// # Errors
    /// - [`crate::Error::UnknownScope`] for an unknown Scope.
    /// - [`crate::Error::VectorTargetMismatch`] if the target is registered
    ///   with other parameters.
    /// - [`crate::Error::Invalid`] for an out-of-range limit or target.
    pub fn count_missing_vectors(
        &self,
        target: &VectorTarget,
        subject: VectorSubject,
        scope_ids: &[ScopeId],
        limit: u32,
        cancel: &Cancel,
    ) -> Result<u32> {
        self.read(cancel, |reader| {
            let mut scopes = Vec::with_capacity(scope_ids.len());
            for &scope in scope_ids {
                reader.check()?;
                require_scope(reader, scope)?;
                scopes.push(serde_json::Value::String(scope.to_string()));
            }
            target_registered(reader, target)?;
            checked_limit(limit)?;
            if scopes.is_empty() {
                return Ok(0);
            }
            let scope_json = serde_json::Value::Array(scopes).to_string();
            Ok(reader
                .prepare_cached(&SubjectStorage::for_subject(subject).count_missing_sql())?
                .query_row(params![target.id, scope_json, limit], |row| row.get(0))?)
        })
    }

    /// Lists subjects that have no Vectors for the target and no failure
    /// mark, each with all of its chunks, for a worker that embeds them.
    /// Reads only: every subject can be split, so nothing is marked.
    ///
    /// # Errors
    /// - [`crate::Error::UnknownScope`] for an unknown Scope.
    /// - [`crate::Error::VectorTargetMismatch`] if the target is registered
    ///   with other parameters.
    /// - [`crate::Error::Invalid`] for an out-of-range limit or target.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn missing_vector_chunks(
        &self,
        target: &VectorTarget,
        subject: VectorSubject,
        scope_ids: &[ScopeId],
        limit: u32,
        cancel: &Cancel,
    ) -> Result<Vec<MissingVectors>> {
        self.read(cancel, |reader| {
            let mut scopes = Vec::with_capacity(scope_ids.len());
            for &scope in scope_ids {
                reader.check()?;
                require_scope(reader, scope)?;
                scopes.push(serde_json::Value::String(scope.to_string()));
            }
            target_registered(reader, target)?;
            checked_limit(limit)?;
            if scopes.is_empty() {
                return Ok(Vec::new());
            }

            missing_chunks(
                reader,
                target,
                subject,
                &serde_json::Value::Array(scopes).to_string(),
                limit,
                usize::MAX,
            )
        })
    }

    /// Stores the Vectors of whole subjects. A subject is stored only when
    /// it still exists, each chunk index occurs exactly once, and its
    /// dimensions match the target. Uses the default Entity similarity floor
    /// of 0.80 (cosine 0.60). See [`Self::save_vectors_with_options`].
    ///
    /// # Errors
    /// Returns [`crate::Error::VectorTargetMismatch`] if the target is
    /// registered with other parameters, or [`crate::Error::Invalid`] if
    /// either parameter is zero.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn save_vectors(
        &self,
        target: &VectorTarget,
        subjects: &[SubjectVectors],
        cancel: &Cancel,
    ) -> Result<Vec<SaveVectorsOutcome>> {
        self.save_vectors_with_options(target, subjects, SaveVectorsOptions::default(), cancel)
    }

    /// Stores whole subjects with a caller-selected floor for Entity candidate pairs.
    ///
    /// The floor applies to newly saved Entity names and descriptions. Existing
    /// pairs and already saved Vectors are retained.
    /// Records the same failure marks as [`Self::save_vectors`].
    ///
    /// # Errors
    /// Returns the same errors as [`Self::save_vectors`], and [`Error::Invalid`]
    /// if the Entity similarity floor is outside the inclusive range 0 to 1 or is NaN.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn save_vectors_with_options(
        &self,
        target: &VectorTarget,
        subjects: &[SubjectVectors],
        options: SaveVectorsOptions,
        cancel: &Cancel,
    ) -> Result<Vec<SaveVectorsOutcome>> {
        cancel.check()?;
        self.save_vector_batch(
            target,
            subjects,
            entity_similarity(options.entity_min_similarity)?,
            None,
            cancel,
            |_, outcomes| Ok(outcomes),
        )?
        .ok_or(Error::Corrupt("unexpected Vector deletion check"))
    }

    fn save_vector_batch<T>(
        &self,
        target: &VectorTarget,
        subjects: &[SubjectVectors],
        entity_min_similarity: f64,
        selected_at: Option<VectorSnapshot>,
        cancel: &Cancel,
        finish: impl Fn(&Writer<'_>, Vec<SaveVectorsOutcome>) -> Result<T>,
    ) -> Result<Option<T>> {
        let _save = self.lock_vector_save();
        loop {
            let prepared = self.read(cancel, |reader| {
                // The ID may already have been registered with different dimensions.
                if let Some(before) = selected_at
                    && before != vector_snapshot(reader)?
                {
                    return Ok(None);
                }
                prepare_save(reader, target, subjects, entity_min_similarity).map(Some)
            })?;
            let Some(prepared) = prepared else {
                return Ok(None);
            };
            #[cfg(test)]
            self.run_before_vector_write();

            if let ControlFlow::Break(result) = self.write(cancel, |writer| {
                if let Some(before) = selected_at
                    && before != vector_snapshot(writer)?
                {
                    return Ok(ControlFlow::Break(None));
                }
                let Some(outcomes) = write_prepared(writer, target, subjects, prepared)? else {
                    return Ok(ControlFlow::Continue(()));
                };
                Ok(ControlFlow::Break(Some(finish(writer, outcomes)?)))
            })? {
                return Ok(result);
            }
        }
    }

    /// Marks a subject the caller cannot embed, so it leaves the list of
    /// missing Vectors. Registers the target if it is new.
    ///
    /// # Errors
    /// - [`crate::Error::VectorTargetMismatch`] if the target is registered
    ///   with other parameters.
    /// - [`crate::Error::Invalid`] for a target with zero dimensions or chunk size.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn mark_vector_failed(
        &self,
        target: &VectorTarget,
        subject: VectorSubjectId,
        cancel: &Cancel,
    ) -> Result<()> {
        self.write(cancel, |writer| {
            let mut registered = target_registered(writer, target)?;
            let storage = SubjectStorage::for_subject(subject.subject());
            let Some(row_id) = writer
                .prepare_cached(&storage.subject_row_sql())?
                .query_row([subject.as_bytes().as_slice()], |row| row.get::<_, i64>(0))
                .optional()?
            else {
                return Ok(());
            };
            storage.mark_failure(
                writer,
                target,
                row_id,
                VectorMark::NotComparable,
                &mut registered,
            )?;
            Ok(())
        })
    }

    /// Removes every failure mark of a target. Returns how many it removed.
    /// The count excludes rows in Scopes being deleted.
    ///
    /// # Errors
    /// Returns an error if the write fails.
    pub fn clear_vector_failures(&self, target_id: TargetId, cancel: &Cancel) -> Result<u64> {
        self.write(cancel, |writer| clear_failures(writer, target_id))
    }

    /// Reads the remaining failure marks for one embedding target and subject in a Scope.
    ///
    /// The reason codes are `VECTOR_INPUT_REJECTED` and `VECTOR_REJECTED`.
    /// Entity names, descriptions and individual aliases are counted separately. A new target has no marks.
    ///
    /// # Errors
    /// Returns [`crate::Error::UnknownScope`] for an unknown Scope.
    /// Cancellation and database errors propagate.
    pub fn vector_failure_summary(
        &self,
        target_id: TargetId,
        subject: VectorSubject,
        scope_id: ScopeId,
        cancel: &Cancel,
    ) -> Result<WorkFailureSummary> {
        self.read(cancel, |reader| {
            require_scope(reader, scope_id)?;
            let storage = SubjectStorage::for_subject(subject);
            WorkFailureSummary::read(
                reader,
                &storage.failure_summary_from(),
                params![target_id, scope_id],
            )
        })
    }

    /// Deletes every Vector and failure mark of a target, in every Scope,
    /// the target's registration, and the cached query Vectors of that target.
    /// Returns how many Vectors it deleted. The count excludes rows in Scopes
    /// being deleted.
    ///
    /// # Errors
    /// Returns an error if the write fails.
    pub fn delete_vectors(&self, target_id: TargetId, cancel: &Cancel) -> Result<u64> {
        let deleted = self.write(cancel, |writer| {
            writer.execute(
                "UPDATE core_state SET vector_deletions = vector_deletions + 1 WHERE id = 1",
                [],
            )?;
            delete_target_vectors(writer, target_id)
        })?;
        self.lock_query_vector_cache().remove_target(target_id);
        Ok(deleted)
    }

    /// Deletes the Vectors, failure marks, registrations and cached query
    /// Vectors of every registered target other than `keep`. With `None`,
    /// deletes those of every target. Returns how many Vectors it deleted.
    /// Does not write when no other target is registered.
    ///
    /// # Errors
    /// Returns an error if the read or the write fails.
    pub fn delete_vectors_except(&self, keep: Option<TargetId>, cancel: &Cancel) -> Result<u64> {
        let targets = self.read(cancel, |reader| registered_targets_except(reader, keep))?;
        if targets.is_empty() {
            return Ok(0);
        }

        let (deleted, removed_targets) = self.write(cancel, |writer| {
            let targets = registered_targets_except(writer, keep)?;
            let mut deleted = 0;
            let mut removed_targets = Vec::with_capacity(targets.len());
            for target_id in targets {
                deleted += delete_target_vectors(writer, target_id)?;
                removed_targets.push(target_id);
            }
            if !removed_targets.is_empty() {
                writer.execute(
                    "UPDATE core_state SET vector_deletions = vector_deletions + 1 WHERE id = 1",
                    [],
                )?;
            }
            Ok((deleted, removed_targets))
        })?;
        let mut cache = self.lock_query_vector_cache();
        for target_id in removed_targets {
            cache.remove_target(target_id);
        }
        Ok(deleted)
    }
}

fn registered_targets_except(
    db: &rusqlite::Connection,
    keep: Option<TargetId>,
) -> Result<Vec<TargetId>> {
    let mut statement = db.prepare_cached(
        "SELECT target_id FROM vector_target WHERE (? IS NULL OR target_id != ?)",
    )?;
    let targets = statement
        .query_map(params![keep, keep], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(targets)
}

fn delete_target_vectors(writer: &Writer<'_>, target_id: TargetId) -> Result<u64> {
    let deleted = delete_embeddings(writer, target_id)?;
    clear_failures(writer, target_id)?;
    let removed = writer
        .prepare_cached("DELETE FROM vector_target WHERE target_id = ?")?
        .execute([target_id])?;
    if removed != 0 {
        writer.mark_deleted();
    }
    Ok(deleted)
}

fn missing_chunks(
    reader: &Reader<'_>,
    target: &VectorTarget,
    subject: VectorSubject,
    scope_json: &str,
    limit: u32,
    text_budget: usize,
) -> Result<Vec<MissingVectors>> {
    let storage = SubjectStorage::for_subject(subject);
    let mut statement = reader.prepare_cached(&storage.missing_sql())?;
    let mut rows = statement.query(params![target.id, scope_json, limit])?;
    let mut missing = Vec::new();
    let mut remaining = text_budget;
    while let Some(row) = rows.next()? {
        reader.check()?;
        let subject = match subject {
            VectorSubject::Memory => VectorSubjectId::Memory(row.get(0)?),
            VectorSubject::Claim => VectorSubjectId::Claim(row.get(0)?),
            VectorSubject::EntityAlias => VectorSubjectId::EntityAlias(row.get(0)?),
            VectorSubject::EntityName => VectorSubjectId::EntityName(row.get(0)?),
            VectorSubject::EntityDescription => VectorSubjectId::EntityDescription(row.get(0)?),
        };
        let body: String = row.get(1)?;
        let pieces = split_body(&body, target, || reader.check())?;
        if !missing.is_empty() && pieces.len() > remaining {
            break;
        }
        remaining = remaining.saturating_sub(pieces.len());
        let mut chunks = Vec::with_capacity(pieces.len());
        for (index, piece) in pieces.into_iter().enumerate() {
            reader.check()?;
            chunks.push(VectorChunk {
                index: u32::try_from(index)
                    .map_err(|_| Error::Corrupt("too many Vector chunks"))?,
                text: piece.to_owned(),
            });
        }
        missing.push(MissingVectors { subject, chunks });
        if remaining == 0 {
            break;
        }
    }
    Ok(missing)
}

fn entity_similarity(value: Option<f64>) -> Result<f64> {
    let floor = value.unwrap_or(0.80);
    if !(0.0..=1.0).contains(&floor) {
        return Err(Invalid::new("entity_min_similarity", InvalidReason::OutOfRange).into());
    }
    Ok(floor)
}

// Deletion counts are comparable only within the same database and restore.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct VectorSnapshot {
    restore_id: [u8; 16],
    deletions: i64,
}

fn vector_snapshot(db: &rusqlite::Connection) -> Result<VectorSnapshot> {
    Ok(db.query_row(
        "SELECT restore_id, vector_deletions FROM core_state WHERE id = 1",
        [],
        |row| {
            Ok(VectorSnapshot {
                restore_id: row.get(0)?,
                deletions: row.get(1)?,
            })
        },
    )?)
}

enum PreparedSave<'a> {
    Rejected(VectorRejection),
    AlreadySaved,
    Ready(PreparedSubject<'a>),
}

struct PreparedSubject<'a> {
    row_id: i64,
    chunks: Vec<ChunkSpan>,
    vectors: Vec<&'a ChunkVector>,
    peers: Vec<i64>,
}

struct ChunkSpan {
    start: u32,
    end: u32,
}

fn prepare_save<'a>(
    reader: &Reader<'_>,
    target: &VectorTarget,
    subjects: &'a [SubjectVectors],
    entity_min_similarity: f64,
) -> Result<Vec<PreparedSave<'a>>> {
    target_registered(reader, target)?;
    let mut candidates = VectorCandidates::new(entity_min_similarity);
    let mut prepared = Vec::with_capacity(subjects.len());
    for subject in subjects {
        reader.check()?;
        prepared.push(prepare_subject(reader, target, subject, &mut candidates)?);
    }
    Ok(prepared)
}

fn prepare_subject<'a>(
    reader: &Reader<'_>,
    target: &VectorTarget,
    input: &'a SubjectVectors,
    candidates: &mut VectorCandidates,
) -> Result<PreparedSave<'a>> {
    use PreparedSave::{AlreadySaved, Rejected};
    use VectorRejection::{ChunkMismatch, DimensionMismatch, NotComparable, SubjectMissing};

    let storage = SubjectStorage::for_subject(input.subject.subject());
    let subject = reader
        .prepare_cached(&storage.subject_text_sql())?
        .query_row(
            params![target.id, input.subject.as_bytes().as_slice()],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .optional()?;
    let Some((row_id, body)) = subject else {
        return Ok(Rejected(SubjectMissing));
    };
    let Some(body) = body else {
        return Ok(AlreadySaved);
    };
    let pieces = split_body(&body, target, || reader.check())?;
    if input.vectors.len() != pieces.len() {
        return Ok(Rejected(ChunkMismatch));
    }
    let mut vectors: Vec<_> = input.vectors.iter().collect();
    vectors.sort_unstable_by_key(|chunk| chunk.index);
    if vectors
        .iter()
        .enumerate()
        .any(|(index, chunk)| chunk.index as usize != index)
    {
        return Ok(Rejected(ChunkMismatch));
    }
    for chunk in &vectors {
        reader.check()?;
        let vector = chunk.vector.as_slice();
        if vector.len() != target.dimensions as usize {
            return Ok(Rejected(DimensionMismatch));
        }
        if !math::is_comparable(vector) {
            return Ok(Rejected(NotComparable));
        }
    }

    let mut chunks = Vec::with_capacity(pieces.len());
    let mut start = 0;
    for piece in pieces {
        reader.check()?;
        let end = u32::try_from(start as usize + scalar_len(piece))
            .map_err(|_| Error::Corrupt("Vector subject exceeds the scalar range"))?;
        chunks.push(ChunkSpan { start, end });
        start = end;
    }
    let peers = candidates.select(
        reader,
        target.id,
        input.subject.subject(),
        row_id,
        &vectors,
        || reader.check(),
    )?;
    Ok(PreparedSave::Ready(PreparedSubject {
        row_id,
        chunks,
        vectors,
        peers,
    }))
}

fn write_prepared(
    writer: &Writer<'_>,
    target: &VectorTarget,
    subjects: &[SubjectVectors],
    mut prepared: Vec<PreparedSave<'_>>,
) -> Result<Option<Vec<SaveVectorsOutcome>>> {
    let mut registered = target_registered(writer, target)?;
    // Redo preparation if a subject now needs chunks and peer comparisons.
    // Check every pre-existing Vector before any subject can be written.
    for (input, entry) in subjects.iter().zip(&mut prepared) {
        writer.check()?;
        if matches!(entry, PreparedSave::AlreadySaved) {
            let storage = SubjectStorage::for_subject(input.subject.subject());
            match storage.subject_status(writer, target.id, input.subject.as_bytes())? {
                None => *entry = PreparedSave::Rejected(VectorRejection::SubjectMissing),
                Some((_, false)) => return Ok(None),
                Some((_, true)) => {}
            }
        }
    }

    let mut skipped = HashSet::new();
    let mut outcomes = Vec::with_capacity(subjects.len());
    for (subject, prepared) in subjects.iter().zip(prepared) {
        writer.check()?;
        let outcome = match prepared {
            PreparedSave::Rejected(reason) => SaveVectorsOutcome::Rejected(reason),
            PreparedSave::AlreadySaved => SaveVectorsOutcome::AlreadySaved,
            PreparedSave::Ready(mut prepared) => {
                let kind = subject.subject.subject();
                let key = (kind, prepared.row_id);
                prepared
                    .peers
                    .retain(|&peer| !skipped.contains(&(kind, peer)));
                let outcome = write_subject(writer, target, subject, prepared, &mut registered)?;
                if outcome != SaveVectorsOutcome::Saved {
                    skipped.insert(key);
                }
                outcome
            }
        };
        outcomes.push(outcome);
    }
    Ok(Some(outcomes))
}

fn write_subject(
    writer: &Writer<'_>,
    target: &VectorTarget,
    input: &SubjectVectors,
    prepared: PreparedSubject<'_>,
    registered: &mut bool,
) -> Result<SaveVectorsOutcome> {
    use SaveVectorsOutcome::{AlreadySaved, Rejected, Saved};

    let subject = input.subject.subject();
    let storage = SubjectStorage::for_subject(subject);
    let status = storage.subject_status(writer, target.id, input.subject.as_bytes())?;
    let Some((row_id, saved)) = status.filter(|(row_id, _)| *row_id == prepared.row_id) else {
        return Ok(Rejected(VectorRejection::SubjectMissing));
    };
    if saved {
        return Ok(AlreadySaved);
    }

    if !*registered {
        register_target(writer, target)?;
        *registered = true;
    }
    let mut insert = writer.prepare_cached(&storage.insert_vector_sql())?;
    for (span, chunk) in prepared.chunks.into_iter().zip(prepared.vectors) {
        writer.check()?;
        insert.execute(params![
            target.id,
            row_id,
            chunk.index,
            span.start,
            span.end,
            math::encode(&chunk.vector)
        ])?;
    }
    // A failure mark names a subject that has no Vectors; this one has them now.
    writer
        .prepare_cached(&storage.clear_failure_sql())?
        .execute(params![target.id, row_id])?;
    write_candidate_pairs(writer, target.id, subject, row_id, &prepared.peers)?;
    Ok(Saved)
}

/// Splits a subject's text for the target. Every text fits, since the
/// splitter can always cut at a scalar and the target holds at least one.
fn split_body<'a>(
    body: &'a str,
    target: &VectorTarget,
    check: impl Fn() -> Result<()>,
) -> Result<Vec<&'a str>> {
    if body.is_empty() || body.contains('\0') {
        return Err(Error::Corrupt("invalid Vector subject text"));
    }
    let pieces = split(body, |piece| {
        check().is_ok() && scalar_len(piece) <= target.max_chars as usize
    });
    check()?;
    // The target was validated before splitting, so a zero size means corruption.
    pieces.map_err(|SplitError::DoesNotFit| Error::Corrupt("Vector target chunk size"))
}
