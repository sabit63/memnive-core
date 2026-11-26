//! Vectors of Memories, Claims and Entities.
//!
//! The caller calls the embedding API. The core lists what is missing,
//! stores every chunk of a subject together and never rewrites a stored
//! Vector.

pub(crate) mod math;
mod storage;

#[cfg(test)]
mod tests;

pub(crate) use self::storage::target_registered;

use rusqlite::{OptionalExtension, params};
use std::collections::{HashMap, HashSet};

use crate::cancel::Cancel;
use crate::db::{Core, Reader, Writer, require_scope};
use crate::error::{Error, Invalid, InvalidReason, Result};
use crate::ids::{ClaimId, EntityId, InputId, ScopeId, TargetId};
use crate::text::{
    scalar_len,
    split::{SplitError, split},
};
use crate::types::{LIMIT_RANGE, VectorSubject, VectorTarget};

use self::storage::{
    SubjectStorage, VectorCandidates, clear_failures, delete_embeddings, register_target,
    write_candidate_pairs,
};

/// The subjects that must be ready before judgment work is listed.
pub(crate) const JUDGMENT_VECTOR_SUBJECTS: [VectorSubject; 3] = [
    VectorSubject::Claim,
    VectorSubject::EntityName,
    VectorSubject::EntityDescription,
];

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

    fn as_bytes(&self) -> &[u8; 16] {
        match self {
            Self::Memory(id) => id.as_bytes(),
            Self::Claim(id) => id.as_bytes(),
            Self::EntityName(id) | Self::EntityDescription(id) => id.as_bytes(),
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
    /// Every chunk, in order. Always non-empty.
    pub chunks: Vec<VectorChunk>,
}

/// The Vector for one numbered chunk of a subject.
#[derive(Clone, Debug, PartialEq)]
pub struct ChunkVector {
    /// The chunk number returned in [`VectorChunk::index`].
    pub index: u32,
    /// The embedding of the chunk.
    pub vector: Vec<f32>,
}

/// The Vectors of every chunk of one subject. Chunks may arrive in any order.
#[derive(Clone, Debug, PartialEq)]
pub struct SubjectVectors {
    /// The subject.
    pub subject: VectorSubjectId,
    /// Exactly one Vector for each chunk index.
    pub vectors: Vec<ChunkVector>,
}

/// Candidate selection for newly stored Vectors in one save call.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SaveVectorsOptions {
    /// Inclusive minimum for Entity name and description matches, on the
    /// `(cosine + 1) / 2` scale. Defaults to 0.80 and accepts 0 through 1.
    pub entity_min_similarity: Option<f64>,
}

/// What `save_vectors` did with one subject.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveVectorsOutcome {
    /// Every chunk was stored.
    Saved,
    /// The subject already has Vectors for the target; nothing changed.
    AlreadySaved,
    /// The subject's Vectors were rejected.
    Rejected(VectorRejection),
}

/// Why the Vectors of a subject were not stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VectorRejection {
    /// No published text exists for the subject.
    SubjectMissing,
    /// The chunk indices do not match the target's chunking.
    ChunkMismatch,
    /// A grapheme or other indivisible piece exceeds the target's chunk size.
    ChunkDoesNotFit,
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
    /// Counts subjects that have no Vectors for the target and no failure
    /// mark, up to `limit`. Reads only: it never marks or registers anything.
    /// Subjects that cannot be split count until
    /// [`Self::missing_vector_chunks`] marks them.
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
            if !LIMIT_RANGE.contains(&limit) {
                return Err(Invalid::new("limit", InvalidReason::OutOfRange).into());
            }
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
    /// Marks subjects that cannot be split as failed, registering the target
    /// if needed, unless the target was deleted during the call. Committed
    /// marks remain if the call is later cancelled. Use
    /// [`Self::count_missing_vectors`] for a read-only count.
    ///
    /// # Errors
    /// - [`crate::Error::UnknownScope`] for an unknown Scope.
    /// - [`crate::Error::VectorTargetMismatch`] if the target is registered
    ///   with other parameters.
    /// - [`crate::Error::Invalid`] for an out-of-range limit or target.
    /// - [`crate::Error::Cancelled`] if cancelled while listing or marking subjects.
    /// - [`crate::Error::Sqlite`] if the read or failure-mark write fails.
    pub fn missing_vector_chunks(
        &self,
        target: &VectorTarget,
        subject: VectorSubject,
        scope_ids: &[ScopeId],
        limit: u32,
        cancel: &Cancel,
    ) -> Result<Vec<MissingVectors>> {
        let sql = SubjectStorage::for_subject(subject).missing_sql();
        let mut missing = Vec::new();
        let mut first_row_id = i64::MIN;
        let mut delete_seq = self.settled_delete_seq();
        // Once this call has seen the target registered, by a read or by its
        // own mark, finding it unregistered means `delete_vectors` removed it;
        // marks must not register it again.
        let mut seen_registered = false;
        loop {
            let remaining = limit - missing.len() as u32;
            let (page, unsplittable, last_row_id, registered) = self.read(cancel, |reader| {
                let mut scopes = Vec::with_capacity(scope_ids.len());
                for &scope in scope_ids {
                    reader.check()?;
                    require_scope(reader, scope)?;
                    scopes.push(serde_json::Value::String(scope.to_string()));
                }
                let registered = target_registered(reader, target)?;
                if !LIMIT_RANGE.contains(&limit) {
                    return Err(Invalid::new("limit", InvalidReason::OutOfRange).into());
                }
                if scopes.is_empty() {
                    return Ok((Vec::new(), Vec::new(), first_row_id, registered));
                }

                let mut statement = reader.prepare_cached(&sql)?;
                let scope_json = serde_json::Value::Array(scopes).to_string();
                let mut rows =
                    statement.query(params![target.id, scope_json, remaining, first_row_id])?;
                let mut page = Vec::new();
                let mut unsplittable = Vec::new();
                let mut last_row_id = first_row_id;
                while let Some(row) = rows.next()? {
                    reader.check()?;
                    let subject = match subject {
                        VectorSubject::Memory => VectorSubjectId::Memory(row.get(0)?),
                        VectorSubject::Claim => VectorSubjectId::Claim(row.get(0)?),
                        VectorSubject::EntityName => VectorSubjectId::EntityName(row.get(0)?),
                        VectorSubject::EntityDescription => {
                            VectorSubjectId::EntityDescription(row.get(0)?)
                        }
                    };
                    let body: String = row.get(1)?;
                    last_row_id = row.get(2)?;
                    let Some(pieces) = split_body(&body, target, || reader.check())? else {
                        unsplittable.push(subject);
                        continue;
                    };
                    let mut chunks = Vec::with_capacity(pieces.len());
                    for span in chunk_spans(&pieces) {
                        reader.check()?;
                        let (piece, span) = span?;
                        chunks.push(VectorChunk {
                            index: span.index,
                            start_char: span.start,
                            end_char: span.end,
                            text: piece.to_owned(),
                        });
                    }
                    page.push(MissingVectors { subject, chunks });
                }
                Ok((page, unsplittable, last_row_id, registered))
            })?;
            seen_registered |= registered;
            missing.extend(page);
            if !unsplittable.is_empty() {
                #[cfg(test)]
                self.run_before_vector_write();
                let registered = self.write(cancel, |writer| {
                    let mut registered = target_registered(writer, target)?;
                    if seen_registered && !registered {
                        return Ok(false);
                    }
                    for subject in unsplittable {
                        writer.check()?;
                        mark_unsplittable(writer, target, subject, &mut registered)?;
                    }
                    Ok(registered)
                })?;
                seen_registered |= registered;
                #[cfg(test)]
                self.run_after_vector_mark();

                // The collected subjects still count as missing in the database.
                if let Some(next_row_id) = last_row_id.checked_add(1) {
                    first_row_id = next_row_id;
                    continue;
                }
            }

            let current_delete_seq = self.settled_delete_seq();
            if delete_seq == current_delete_seq {
                return Ok(missing);
            }
            // Earlier pages may contain text removed by a foreground write.
            missing.clear();
            first_row_id = i64::MIN;
            delete_seq = current_delete_seq;
        }
    }

    /// Stores the Vectors of whole subjects. A subject is stored only when
    /// it still exists, each chunk index occurs exactly once, and its
    /// dimensions match the target. Uses the default Entity similarity floor
    /// of 0.80 (cosine 0.60). See [`Self::save_vectors_with_options`].
    /// Marks subjects rejected with [`VectorRejection::ChunkDoesNotFit`] if
    /// they are still missing Vectors and cannot be split.
    ///
    /// # Errors
    /// Returns [`crate::Error::VectorTargetMismatch`] if the target is
    /// registered with other parameters, or [`crate::Error::Invalid`] if
    /// either parameter is zero.
    pub fn save_vectors(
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
    /// pairs and already saved Vectors are retained. Claim selection uses its
    /// usual nearest neighbors regardless of the Entity floor.
    /// Records the same failure marks as [`Self::save_vectors`].
    ///
    /// # Errors
    /// Returns the same errors as [`Self::save_vectors`], and [`Error::Invalid`]
    /// if the Entity similarity floor is outside the inclusive range 0 to 1 or is NaN.
    pub fn save_vectors_with_options(
        &self,
        target: &VectorTarget,
        subjects: &[SubjectVectors],
        options: SaveVectorsOptions,
        cancel: &Cancel,
    ) -> Result<Vec<SaveVectorsOutcome>> {
        cancel.check()?;
        let entity_min_similarity = options.entity_min_similarity.unwrap_or(0.80);
        if !(0.0..=1.0).contains(&entity_min_similarity) {
            return Err(Invalid::new("entity_min_similarity", InvalidReason::OutOfRange).into());
        }
        let _save = self.lock_vector_save();
        loop {
            let prepared = self.read(cancel, |reader| {
                prepare_save(reader, target, subjects, entity_min_similarity)
            })?;
            #[cfg(test)]
            self.run_before_vector_write();

            if let Some(outcomes) = self.write(cancel, |writer| {
                write_prepared(writer, target, subjects, prepared)
            })? {
                return Ok(outcomes);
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
    pub fn mark_vector_failed(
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
            storage.mark_failure(writer, target, row_id, &mut registered)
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

    /// Deletes every Vector and failure mark of a target, in every Scope,
    /// and the target's registration. Returns how many Vectors it deleted.
    /// The count excludes rows in Scopes being deleted.
    ///
    /// # Errors
    /// Returns an error if the write fails.
    pub fn delete_vectors(&self, target_id: TargetId, cancel: &Cancel) -> Result<u64> {
        self.write(cancel, |writer| {
            let deleted = delete_embeddings(writer, target_id)?;
            clear_failures(writer, target_id)?;
            let removed = writer
                .prepare_cached("DELETE FROM vector_target WHERE target_id = ?")?
                .execute([target_id])?;
            if removed != 0 {
                writer.mark_deleted();
            }
            Ok(deleted)
        })
    }
}

/// Marks a subject a reader found unsplittable, if it is still eligible and
/// has neither a Vector nor a mark. Published text never changes, so the
/// split is not repeated while holding the writer.
fn mark_unsplittable(
    writer: &Writer<'_>,
    target: &VectorTarget,
    subject: VectorSubjectId,
    registered: &mut bool,
) -> Result<()> {
    let storage = SubjectStorage::for_subject(subject.subject());
    let row_id = writer
        .prepare_cached(&storage.missing_subject_sql())?
        .query_row(params![target.id, subject.as_bytes().as_slice()], |row| {
            row.get::<_, i64>(0)
        })
        .optional()?;
    if let Some(row_id) = row_id {
        storage.mark_failure(writer, target, row_id, registered)?;
    }
    Ok(())
}

enum PreparedSave<'a> {
    Rejected(VectorRejection),
    AlreadySaved,
    Repeat(usize),
    Ready(PreparedSubject<'a>),
}

struct PreparedSubject<'a> {
    row_id: i64,
    chunks: Vec<ChunkSpan>,
    vectors: Vec<&'a ChunkVector>,
    peers: Vec<i64>,
}

struct ChunkSpan {
    index: u32,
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
    let mut earlier_saves = HashMap::new();
    let mut prepared = Vec::with_capacity(subjects.len());
    for (index, subject) in subjects.iter().enumerate() {
        reader.check()?;
        if let Some(&earlier) = earlier_saves.get(&subject.subject) {
            // A repeat only counts as saved if the earlier write can still go ahead.
            prepared.push(PreparedSave::Repeat(earlier));
            continue;
        }
        let entry = prepare_subject(reader, target, subject, &mut candidates)?;
        if matches!(entry, PreparedSave::Ready(_)) {
            earlier_saves.insert(subject.subject, index);
        }
        prepared.push(entry);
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
    use VectorRejection::{
        ChunkDoesNotFit, ChunkMismatch, DimensionMismatch, NotComparable, SubjectMissing,
    };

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
    let Some(pieces) = split_body(&body, target, || reader.check())? else {
        return Ok(Rejected(ChunkDoesNotFit));
    };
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
    for span in chunk_spans(&pieces) {
        reader.check()?;
        chunks.push(span?.1);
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
            PreparedSave::Rejected(reason @ VectorRejection::ChunkDoesNotFit) => {
                mark_unsplittable(writer, target, subject.subject, &mut registered)?;
                SaveVectorsOutcome::Rejected(reason)
            }
            PreparedSave::Rejected(reason) => SaveVectorsOutcome::Rejected(reason),
            PreparedSave::AlreadySaved => SaveVectorsOutcome::AlreadySaved,
            PreparedSave::Repeat(earlier) => match outcomes[earlier] {
                SaveVectorsOutcome::Saved => SaveVectorsOutcome::AlreadySaved,
                outcome => outcome,
            },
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
            span.index,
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

fn split_body<'a>(
    body: &'a str,
    target: &VectorTarget,
    check: impl Fn() -> Result<()>,
) -> Result<Option<Vec<&'a str>>> {
    if body.is_empty() || body.contains('\0') {
        return Err(Error::Corrupt("invalid Vector subject text"));
    }
    let pieces = split(body, |piece| {
        check().is_ok() && scalar_len(piece) <= target.max_chars as usize
    });
    check()?;
    match pieces {
        Ok(pieces) => Ok(Some(pieces)),
        Err(SplitError::DoesNotFit) => Ok(None),
    }
}

fn chunk_spans<'a>(pieces: &'a [&'a str]) -> impl Iterator<Item = Result<(&'a str, ChunkSpan)>> {
    let mut start = 0;
    pieces.iter().enumerate().map(move |(index, &piece)| {
        let end = start + scalar_len(piece);
        let too_long = |_| Error::Corrupt("Vector subject exceeds the scalar range");
        let span = ChunkSpan {
            index: u32::try_from(index).map_err(too_long)?,
            start: u32::try_from(start).map_err(too_long)?,
            end: u32::try_from(end).map_err(too_long)?,
        };
        start = end;
        Ok((piece, span))
    })
}
