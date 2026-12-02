//! Prepares the next raw-text chunk and stores the Claims it supports.

use super::extraction::body_hash;
use super::{
    LlmRejection, LlmTimeBoundary, LlmValidTime, Object, ReadView, Rebuilt, Rendered,
    SaveLlmOutcome, Ticket, input_hasher, markdown, nullable, object, origin, prompt, short_id,
};
use crate::db::Writer;
use crate::error::{Error, Result};
use crate::hash::FieldHasher;
use crate::ids::{ClaimId, GeneratorId, GroupId, InputId, ScopeId};
use crate::model::{Position, TimeAxis, TimeBound};
use crate::text::{
    scalar_len, scalar_range,
    split::{SplitError, split},
    validate_text,
};
use crate::time::bounds::{local_time, resolve_absolute, resolve_relative};
use chrono::NaiveDate;
use rusqlite::{Row, params};
use serde::Deserialize;
#[cfg(test)]
use serde::Serialize;
use std::collections::HashSet;
use std::fmt::Write;

const CLAIM_TEXT_BYTES: usize = 16 * 1024;
const MEMORIES_HEADING: &str = "\n## memories\n";

/// The next chunk of input for Claim extraction.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(Serialize))]
#[cfg_attr(test, serde(rename_all = "camelCase"))]
pub(in crate::llm) struct PlanInput {
    /// The Memory ranges in reading order.
    pub(in crate::llm) memories: Vec<PlanMemory>,
}

/// One Memory range presented under a short ID.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(Serialize))]
#[cfg_attr(test, serde(rename_all = "camelCase"))]
pub(in crate::llm) struct PlanMemory {
    /// The range's short ID within this input.
    pub(in crate::llm) id: String,
    /// The speaker, if recorded.
    pub(in crate::llm) speaker: Option<String>,
    /// The recorded utterance time in the saved time zone, without an offset.
    pub(in crate::llm) observed_at: Option<String>,
    /// The original text of this range.
    pub(in crate::llm) text: String,
    /// The location of a range that covers part of a Memory.
    #[cfg_attr(test, serde(flatten, skip_serializing_if = "Option::is_none"))]
    pub(in crate::llm) fragment: Option<PlanFragment>,
}

/// Continuation information for a partial Memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(Serialize))]
#[cfg_attr(test, serde(rename_all = "camelCase"))]
pub(in crate::llm) struct PlanFragment {
    /// Whether the Memory has text before this range.
    pub(in crate::llm) continues_before: bool,
    /// Whether the Memory has text after this range.
    pub(in crate::llm) continues_after: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PlanResponse {
    claims: Vec<Object<PlanClaim>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PlanClaim {
    id: String,
    text: String,
    #[serde(deserialize_with = "nullable")]
    position: Option<String>,
    #[serde(deserialize_with = "object")]
    valid_time: LlmValidTime,
    #[serde(deserialize_with = "nullable")]
    occurred_time: Option<Object<Occurrence>>,
    memory_ids: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Occurrence {
    from: String,
    to: String,
    basis_memory_id: String,
}

pub(super) struct Prepared {
    #[cfg(test)]
    pub(super) input: PlanInput,
    group: GroupId,

    max_row: i64,

    spans: Vec<Span>,
}

#[derive(Debug)]
struct Span {
    row: i64,
    scope: ScopeId,
    input_id: InputId,
    content_hash: [u8; 32],
    start: usize,
    end: usize,
    scalar_count: usize,
    occurred_at: Option<i64>,
    zone: String,
}

impl Span {
    fn hash(&self, hasher: &mut FieldHasher) {
        hasher
            .bytes(self.input_id.as_bytes())
            .bytes(&self.content_hash)
            .int(self.row)
            .int(self.start as i64)
            .int(self.end as i64)
            .optional_int(self.occurred_at)
            .text(&self.zone);
    }
}

struct Memory {
    row: i64,
    scope: ScopeId,
    id: InputId,
    hash: Option<[u8; 32]>,
    speaker: Option<String>,
    body: String,
    occurred_at: Option<i64>,
    zone: String,
}

impl Memory {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            row: row.get(0)?,
            scope: row.get(1)?,
            id: row.get(2)?,
            hash: row.get(3)?,
            speaker: row.get(4)?,
            body: row.get(5)?,
            occurred_at: row.get(6)?,
            zone: row.get(7)?,
        })
    }

    fn observed_at(&self) -> Option<String> {
        let local = local_time(self.occurred_at?, &self.zone).ok()?;
        Some(local.format("%Y-%m-%dT%H:%M:%S%.f").to_string())
    }
}

// Use the same writer for sizing a slice and for the final input.
struct MemoryView<'a> {
    id: &'a str,
    speaker: Option<&'a str>,
    observed_at: Option<&'a str>,
    text: &'a str,
    fragment: Option<PlanFragment>,
}

impl MemoryView<'_> {
    fn write_markdown(&self, out: &mut String) {
        writeln!(out, "\n### {}\n", self.id).expect("writing to a String cannot fail");
        markdown::fields(
            out,
            &[("speaker", self.speaker), ("observedAt", self.observed_at)],
        );
        if let Some(fragment) = self.fragment {
            writeln!(
                out,
                "- continuesBefore: {}\n- continuesAfter: {}",
                fragment.continues_before, fragment.continues_after
            )
            .expect("writing to a String cannot fail");
        }
        out.push('\n');
        markdown::text(out, self.text);
    }

    fn markdown_bytes(&self) -> usize {
        let mut item = String::new();
        self.write_markdown(&mut item);
        item.len()
    }
}

impl PlanInput {
    pub(super) fn markdown(&self) -> String {
        let mut out = String::from(markdown::TITLE);
        out.push_str(MEMORIES_HEADING);
        for memory in &self.memories {
            memory.write_markdown(&mut out);
        }
        out
    }
}

impl PlanMemory {
    pub(super) fn write_markdown(&self, out: &mut String) {
        MemoryView {
            id: &self.id,
            speaker: self.speaker.as_deref(),
            observed_at: self.observed_at.as_deref(),
            text: &self.text,
            fragment: self.fragment,
        }
        .write_markdown(out);
    }
}

struct Entry<'a> {
    memory: &'a Memory,
    id: String,
    start_byte: usize,
    start_char: usize,
    observed_at: Option<String>,
}

impl Entry<'_> {
    fn view<'a>(&'a self, text: &'a str) -> MemoryView<'a> {
        let continues_after = self.start_byte + text.len() < self.memory.body.len();
        let continues_before = self.start_byte != 0;
        MemoryView {
            id: &self.id,
            speaker: self.memory.speaker.as_deref(),
            observed_at: self.observed_at.as_deref(),
            text,
            fragment: (continues_before || continues_after).then_some(PlanFragment {
                continues_before,
                continues_after,
            }),
        }
    }
}

struct Chunk {
    input: PlanInput,
    spans: Vec<Span>,
    markdown_bytes: usize,
}

impl Chunk {
    fn new() -> Self {
        Self {
            input: PlanInput {
                memories: Vec::new(),
            },
            spans: Vec::new(),
            markdown_bytes: markdown::TITLE.len() + MEMORIES_HEADING.len(),
        }
    }

    fn entry<'a>(&self, memory: &'a Memory, start_byte: usize, start_char: usize) -> Entry<'a> {
        let number = self.spans.len() + 1;
        Entry {
            memory,
            id: format!("m{number}"),
            start_byte,
            start_char,
            observed_at: memory.observed_at(),
        }
    }

    fn push(&mut self, entry: Entry<'_>, text: &str, bytes: usize) {
        let fragment = entry.view(text).fragment;
        let memory = entry.memory;
        self.markdown_bytes += bytes;
        self.spans.push(Span {
            row: memory.row,
            scope: memory.scope,
            input_id: memory.id,
            content_hash: memory.hash.unwrap_or_else(|| body_hash(&memory.body)),
            start: entry.start_char,
            end: entry.start_char + scalar_len(text),
            scalar_count: scalar_len(&memory.body),
            occurred_at: memory.occurred_at,
            zone: memory.zone.clone(),
        });
        self.input.memories.push(PlanMemory {
            id: entry.id,
            speaker: memory.speaker.clone(),
            observed_at: entry.observed_at,
            text: text.to_owned(),
            fragment,
        });
    }
}

pub(super) fn prepare(db: &ReadView<'_>, ticket: &Ticket) -> Result<Option<Rebuilt<Prepared>>> {
    let Some(group) = ticket.target_key.group() else {
        return Ok(None);
    };
    let Some(row) = ticket.chunk else {
        return Ok(None);
    };
    prepare_stored(db, ticket, group, row)
}

// One branch for each way of naming a group, as in `group_memory_rows`.
// Each branch reads in time order from its index and the compound ORDER BY
// merges them, so no body is sorted and the read stops at the chunk limit.
macro_rules! chunk_rows {
    ($group:literal) => {
        concat!(
            "SELECT m.row_id, m.scope_id, m.input_id, m.content_hash, m.owner, m.body,
                    m.occurred_at, m.saved_time_zone, coalesce(m.occurred_at, m.saved_at) AS at
             FROM memory_input m
             WHERE ",
            $group,
            " AND m.row_id <= ?3
               AND NOT EXISTS (SELECT 1 FROM extraction_done e WHERE e.input_row_id = m.row_id)
               AND (?4 = 0 OR (coalesce(m.occurred_at, m.saved_at), m.row_id) >
                              (SELECT coalesce(occurred_at, saved_at), row_id
                               FROM memory_input WHERE row_id = ?4)
                    OR (m.row_id = ?4 AND length(m.body) > ?5))"
        )
    };
}

pub(super) const READ_CHUNK_SQL: &str = concat!(
    chunk_rows!("m.scope_id = ?1 AND m.conversation_id = ?2"),
    " UNION ALL ",
    chunk_rows!("m.scope_id = ?1 AND m.conversation_id IS NULL AND m.input_id = ?2"),
    " ORDER BY at, row_id"
);

fn read_chunk(
    db: &ReadView<'_>,
    scope: ScopeId,
    group: GroupId,
    max_row: i64,
    (read_row, read_char): (i64, usize),
    chunk: &mut Chunk,
    limit: usize,
) -> Result<bool> {
    let mut statement = db.prepare_cached(READ_CHUNK_SQL)?;
    let rows = statement.query_map(
        params![scope, group, max_row, read_row, read_char as i64],
        Memory::read,
    )?;
    for memory in rows {
        db.check()?;
        let memory = memory?;
        let start = if memory.row == read_row { read_char } else { 0 };
        let (from, _) = scalar_range(&memory.body, start, start)
            .ok_or(Error::Corrupt("extraction read position"))?;
        let entry = chunk.entry(&memory, from, start);
        let remaining = &memory.body[from..];
        let available = limit.saturating_sub(chunk.markdown_bytes);
        if remaining.len() <= available {
            let bytes = entry.view(remaining).markdown_bytes();
            if bytes <= available {
                chunk.push(entry, remaining, bytes);
                continue;
            }
        }
        if !chunk.spans.is_empty() {
            return Ok(false);
        }

        let pieces = split(remaining, |text| {
            // Only the first piece is sent now. Let the splitter leave the suffix intact.
            !std::ptr::eq(text.as_ptr(), remaining.as_ptr())
                || (db.check().is_ok()
                    && text.len() <= available
                    && entry.view(text).markdown_bytes() <= available)
        });
        db.check()?;
        let piece = match pieces {
            Ok(pieces) => pieces
                .into_iter()
                .next()
                .ok_or(Error::Corrupt("empty Memory split"))?,
            Err(SplitError::DoesNotFit) => return Ok(false),
        };
        let bytes = entry.view(piece).markdown_bytes();
        chunk.push(entry, piece, bytes);
        return Ok(false);
    }
    Ok(true)
}

pub(super) fn save(
    writer: &Writer<'_>,
    ticket: &Ticket,
    prepared: &Prepared,
    response: &str,
    generator: GeneratorId,
) -> Result<SaveLlmOutcome> {
    let scope = ticket.scope_id;
    let claims = match validate_claims(writer, &prepared.spans, scope, response)? {
        Ok(claims) => claims,
        Err(reason) => return Ok(SaveLlmOutcome::Invalid(reason)),
    };
    let group = prepared.group;
    let chunk = ticket.chunk.ok_or(Error::Corrupt("missing plan chunk"))?;
    let index = super::chunks::index(writer, chunk)?;
    for claim in claims {
        writer.check()?;
        claim.store(writer, scope, group, index)?;
    }
    origin::record_extraction(writer, ticket, group, generator)?;
    super::chunks::finish(writer, ticket, group, chunk, prepared.max_row)
}

#[cfg(test)]
pub(in crate::llm) fn accepts_response(
    writer: &Writer<'_>,
    input: &PlanInput,
    response: &str,
) -> Result<bool> {
    let scope = ScopeId::from_bytes([0; 16]);
    let zone = "Asia/Tokyo";
    let spans = input
        .memories
        .iter()
        .map(|memory| {
            let scalar_count = scalar_len(&memory.text);
            let occurred_at = memory
                .observed_at
                .as_deref()
                .map(|at| resolve_absolute(at, zone))
                .transpose()
                .map_err(|_| Error::Corrupt("prompt case observedAt"))?;
            Ok(Span {
                row: 0,
                scope,
                input_id: InputId::from_bytes([0; 16]),
                content_hash: [0; 32],
                start: 0,
                end: scalar_count,
                scalar_count,
                occurred_at,
                zone: zone.into(),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(validate_claims(writer, &spans, scope, response)?.is_ok())
}

fn validate_claims<'a>(
    writer: &Writer<'_>,
    spans: &'a [Span],
    scope: ScopeId,
    response: &str,
) -> Result<std::result::Result<Vec<AcceptedClaim<'a>>, LlmRejection>> {
    let Ok(Object(response)) = serde_json::from_str::<Object<PlanResponse>>(response) else {
        return Ok(Err(LlmRejection::JsonInvalid));
    };
    let mut ids = HashSet::new();
    let mut claims = Vec::new();
    for Object(claim) in response.claims {
        writer.check()?;
        if !short_id(&claim.id, 'c') || !ids.insert(claim.id.clone()) {
            return Ok(Err(LlmRejection::IdInvalid));
        }
        match AcceptedClaim::validate(writer, spans, scope, claim)? {
            Ok(claim) => claims.push(claim),
            Err(reason) => return Ok(Err(reason)),
        }
    }
    Ok(Ok(claims))
}

fn span<'a>(spans: &'a [Span], id: &str) -> Option<&'a Span> {
    if !short_id(id, 'm') {
        return None;
    }
    let index = id[1..].parse::<usize>().ok()?.checked_sub(1)?;
    spans.get(index)
}

struct AcceptedClaim<'a> {
    text: String,
    position: Option<Position>,
    evidence: Vec<&'a Span>,
    times: Vec<(TimeAxis, TimeBound)>,
}

impl<'a> AcceptedClaim<'a> {
    fn validate(
        writer: &Writer<'_>,
        spans: &'a [Span],
        scope: ScopeId,
        claim: PlanClaim,
    ) -> Result<std::result::Result<Self, LlmRejection>> {
        if claim.text.len() > CLAIM_TEXT_BYTES
            || validate_text("text", &claim.text, CLAIM_TEXT_BYTES).is_err()
        {
            return Ok(Err(LlmRejection::TextInvalid));
        }
        if claim.memory_ids.is_empty() {
            return Ok(Err(LlmRejection::EmptyReferences));
        }
        let position = match claim.position {
            None => None,
            Some(position) => {
                let Some(value) = Position::from_stored(&position) else {
                    return Ok(Err(LlmRejection::UnlistedValue));
                };
                Some(value)
            }
        };
        let mut seen = HashSet::new();
        let mut evidence = Vec::new();
        for id in &claim.memory_ids {
            writer.check()?;
            let Some(span) = span(spans, id) else {
                return Ok(Err(LlmRejection::UnknownReference));
            };
            if !seen.insert(id) {
                return Ok(Err(LlmRejection::DuplicateReference));
            }
            if span.scope != scope || span.start >= span.end || span.end > span.scalar_count {
                return Ok(Err(LlmRejection::UnknownReference));
            }
            evidence.push(span);
        }
        let times = match resolve_times(
            claim.valid_time,
            claim.occurred_time.map(|Object(occurrence)| occurrence),
            spans,
            &claim.memory_ids,
            &evidence,
        ) {
            Ok(times) => times,
            Err(reason) => return Ok(Err(reason)),
        };
        Ok(Ok(Self {
            text: claim.text,
            position,
            evidence,
            times,
        }))
    }

    fn store(self, writer: &Writer<'_>, scope: ScopeId, group: GroupId, index: u32) -> Result<()> {
        let row = writer.query_row(
            "INSERT INTO claim(claim_id, scope_id, group_id, chunk_index, text, position)
             VALUES (?, ?, ?, ?, ?, ?) RETURNING row_id",
            params![
                ClaimId::random(),
                scope,
                group,
                index,
                self.text,
                self.position.map(Position::as_str)
            ],
            |row| row.get::<_, i64>(0),
        )?;
        for (position, span) in self.evidence.into_iter().enumerate() {
            writer.check()?;
            writer.execute(
                "INSERT INTO claim_evidence(claim_row_id, position, input_row_id, start_char, end_char)
                 VALUES (?, ?, ?, ?, ?)",
                params![row, position as i64, span.row, span.start as i64, span.end as i64],
            )?;
        }
        for (axis, time) in self.times {
            writer.check()?;
            let (value, basis, offset) = match &time {
                TimeBound::Absolute { value, basis, .. } => {
                    (Some(value.as_str()), Some(*basis), None)
                }
                TimeBound::Relative {
                    basis, offset_days, ..
                } => (None, Some(*basis), Some(*offset_days)),
                TimeBound::Unknown | TimeBound::Unbounded => (None, None, None),
            };
            writer.execute(
                "INSERT INTO claim_time(claim_row_id, axis, kind, value, basis_position, offset_days, resolved_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
                params![row, axis.as_str(), time.kind(), value, basis, offset, time.resolved_at()],
            )?;
        }
        Ok(())
    }
}

fn resolve_times(
    validity: LlmValidTime,
    occurrence: Option<Occurrence>,
    spans: &[Span],
    ids: &[String],
    evidence: &[&Span],
) -> std::result::Result<Vec<(TimeAxis, TimeBound)>, LlmRejection> {
    let basis = |id: &str| {
        let position = ids
            .iter()
            .position(|candidate| candidate == id)
            .ok_or_else(|| {
                if span(spans, id).is_none() {
                    LlmRejection::UnknownReference
                } else {
                    LlmRejection::UnrelatedReference
                }
            })?;
        Ok((
            u32::try_from(position).map_err(|_| LlmRejection::TimeInvalid)?,
            evidence[position],
        ))
    };
    let resolve = |bound: LlmTimeBoundary| match bound {
        LlmTimeBoundary::Unknown {} => Ok(TimeBound::Unknown),
        LlmTimeBoundary::Unbounded {} => Ok(TimeBound::Unbounded),
        LlmTimeBoundary::Absolute { value } => absolute(value, 0, evidence[0]),
        LlmTimeBoundary::Relative {
            basis_memory_id,
            offset_days,
        } => {
            let (basis, span) = basis(&basis_memory_id)?;
            // With no basis date, reject offsets that cannot fit between any two
            // representable dates. The resolver checks the actual date when known.
            let max_days = NaiveDate::MAX
                .signed_duration_since(NaiveDate::MIN)
                .num_days();
            if !(-max_days..=max_days).contains(&offset_days) {
                return Err(LlmRejection::TimeInvalid);
            }
            // Match preparation by treating times invalid in the saved zone as missing.
            let basis_at = span
                .occurred_at
                .filter(|&at| local_time(at, &span.zone).is_ok());
            let resolved_at = resolve_relative(basis_at, Some(&span.zone), offset_days)
                .map_err(|_| LlmRejection::TimeInvalid)?;
            Ok(TimeBound::Relative {
                basis,
                offset_days,
                resolved_at,
            })
        }
    };
    let mut times = vec![
        (TimeAxis::ValidFrom, resolve(validity.from)?),
        (TimeAxis::ValidTo, resolve(validity.to)?),
    ];
    if let Some(occurrence) = occurrence {
        let (basis, span) = basis(&occurrence.basis_memory_id)?;
        let from = absolute(occurrence.from, basis, span)?;
        let to = absolute(occurrence.to, basis, span)?;
        if from.resolved_at().ok_or(LlmRejection::TimeInvalid)?
            >= to.resolved_at().ok_or(LlmRejection::TimeInvalid)?
        {
            return Err(LlmRejection::TimeInvalid);
        }
        times.extend([(TimeAxis::OccurredFrom, from), (TimeAxis::OccurredTo, to)]);
    }
    Ok(times)
}

fn absolute(
    value: String,
    basis: u32,
    span: &Span,
) -> std::result::Result<TimeBound, LlmRejection> {
    let resolved_at =
        resolve_absolute(&value, &span.zone).map_err(|_| LlmRejection::TimeInvalid)?;
    Ok(TimeBound::Absolute {
        value,
        basis,
        resolved_at: Some(resolved_at),
    })
}

/// Fixes the complete set of Memory ranges before any provider call.
pub(super) fn split_round(w: &Writer<'_>, t: &Ticket, group: GroupId, max: i64) -> Result<()> {
    let db = ReadView::Writer(w);
    let mut cursor = (0, 0);
    for index in 0u32.. {
        let mut chunk = Chunk::new();
        let done = read_chunk(
            &db,
            t.scope_id,
            group,
            max,
            cursor,
            &mut chunk,
            t.markdown_limit(),
        )?;
        let oversized = chunk.spans.is_empty();
        if oversized && done {
            break;
        }
        let id = super::chunks::insert(w, t, group, index)?;
        if oversized {
            let memory = w.query_row(
                READ_CHUNK_SQL,
                params![t.scope_id, group, max, cursor.0, cursor.1 as i64],
                Memory::read,
            )?;
            let end = scalar_len(&memory.body);
            let start = if cursor.0 == memory.row { cursor.1 } else { 0 };
            w.execute(
                "INSERT INTO extraction_chunk_memory VALUES (?,0,?,?,?)",
                params![id, memory.row, start as i64, end as i64],
            )?;
            cursor = (memory.row, end);
        } else {
            for (position, span) in chunk.spans.iter().enumerate() {
                w.execute(
                    "INSERT INTO extraction_chunk_memory VALUES (?,?,?,?,?)",
                    params![
                        id,
                        position as i64,
                        span.row,
                        span.start as i64,
                        span.end as i64
                    ],
                )?;
                cursor = (span.row, span.end);
            }
        }
        if done {
            break;
        }
    }
    Ok(())
}

fn prepare_stored(
    db: &ReadView<'_>,
    t: &Ticket,
    group: GroupId,
    id: i64,
) -> Result<Option<Rebuilt<Prepared>>> {
    use rusqlite::OptionalExtension;
    let Some(max_row) = db
        .query_row(
            "SELECT d.max_input_row_id
            FROM extraction_chunk c
            JOIN extraction_draft d
            USING(scope_id, group_id)
            WHERE c.chunk_row_id=? AND c.scope_id=? AND c.group_id=? AND c.stage='plan' AND
            c.status='pending'",
            params![id, t.scope_id, group],
            |r| r.get(0),
        )
        .optional()?
    else {
        return Ok(None);
    };
    let mut q = db.prepare_cached(
        "SELECT m.row_id, m.scope_id, m.input_id, m.content_hash, m.owner, m.body, m.occurred_at,
            m.saved_time_zone, i.start_char, i.end_char
            FROM extraction_chunk_memory i
            JOIN memory_input m ON m.row_id=i.input_row_id
            WHERE i.chunk_row_id=?
            ORDER BY i.position",
    )?;
    let mut rows = q.query([id])?;
    let mut chunk = Chunk::new();
    let mut hash = input_hasher(t, &prompt::for_stage(t.stage).fingerprint());
    while let Some(row) = rows.next()? {
        db.check()?;
        let memory = Memory::read(row)?;
        let start = row.get::<_, u32>(8)? as usize;
        let end = row.get::<_, u32>(9)? as usize;
        let (a, b) =
            scalar_range(&memory.body, start, end).ok_or(Error::Corrupt("plan Memory range"))?;
        let text = &memory.body[a..b];
        let entry = chunk.entry(&memory, a, start);
        let bytes = entry.view(text).markdown_bytes();
        chunk.push(entry, text, bytes);
        hash.optional(memory.speaker.as_deref().map(str::as_bytes));
    }
    for span in &chunk.spans {
        span.hash(&mut hash);
    }
    let markdown = chunk.input.markdown();
    let input = (markdown.len() <= t.markdown_limit()).then_some(Rendered {
        markdown,
        input: Prepared {
            group,
            max_row,
            spans: chunk.spans,
            #[cfg(test)]
            input: chunk.input,
        },
    });
    Ok(Some(Rebuilt {
        input,
        fingerprint: hash.finish(),
    }))
}
