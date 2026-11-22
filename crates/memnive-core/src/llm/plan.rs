//! Prepares the next raw-text chunk and stores the Claims it supports.

use super::extraction::{Draft, body_hash, publish_group};
use super::{
    LlmTimeBoundary, LlmValidTime, Object, ReadView, Rebuilt, Rendered, SaveLlmOutcome, Ticket,
    input_hasher, markdown, nullable, object, short_id,
};
use crate::db::Writer;
use crate::error::{Error, Result};
use crate::hash::FieldHasher;
use crate::ids::{ClaimId, GroupId, InputId, ScopeId};
use crate::model::{Position, TimeAxis, TimeBound};
use crate::text::{
    scalar_len, scalar_range,
    split::{SplitError, split},
    validate_text,
};
use crate::time::bounds::{resolve_absolute, resolve_relative};
use crate::time::checked_naive_local;
use chrono::{DateTime, FixedOffset, NaiveDate, SecondsFormat, Utc};
use rusqlite::{Row, params};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

const CLAIM_TEXT_BYTES: usize = 16 * 1024;

/// The next chunk of input for Claim extraction.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::llm) struct PlanInput {
    /// The Memory ranges in reading order.
    pub(in crate::llm) memories: Vec<PlanMemory>,
}

/// One Memory range presented under a short ID.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::llm) struct PlanMemory {
    /// The range's short ID within this input.
    pub(in crate::llm) id: String,
    /// The speaker, if recorded.
    pub(in crate::llm) speaker: Option<String>,
    /// The recorded utterance time as RFC 3339, if available.
    pub(in crate::llm) observed_at: Option<String>,
    /// The original text of this range.
    pub(in crate::llm) text: String,
    /// The location of a range that covers part of a Memory.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::llm) fragment: Option<PlanFragment>,
}

/// Continuation information for a partial Memory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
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
    draft: Option<Draft>,
    max_row: i64,
    read_complete: bool,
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
        let instant = DateTime::<Utc>::from_timestamp_millis(self.occurred_at?)?;
        let local = if let Ok(zone) = self.zone.parse::<chrono_tz::Tz>() {
            instant.with_timezone(&zone).fixed_offset()
        } else if let Ok(zone) = self.zone.parse::<FixedOffset>() {
            instant.with_timezone(&zone)
        } else {
            instant.fixed_offset()
        };
        checked_naive_local(&local)?;
        Some(local.to_rfc3339_opts(SecondsFormat::AutoSi, true))
    }
}

// Use the same fields for measuring a slice and serializing a PlanMemory.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MemoryView<'a> {
    id: &'a str,
    speaker: Option<&'a str>,
    observed_at: Option<&'a str>,
    text: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    fragment: Option<PlanFragment>,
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
    fn new() -> Result<Self> {
        let input = PlanInput {
            memories: Vec::new(),
        };
        let markdown_bytes =
            markdown::format(&markdown::value(&input)?).len() - markdown::EMPTY_ARRAY.len();
        Ok(Self {
            input,
            spans: Vec::new(),
            markdown_bytes,
        })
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

    fn entry_bytes(&self, entry: &Entry<'_>, text: &str) -> Result<usize> {
        Ok(markdown::array_item_len(
            &markdown::value(&entry.view(text))?,
            self.input.memories.len(),
            3,
        ))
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
    let draft = Draft::load(db, ticket.scope_id, group)?;
    if draft
        .as_ref()
        .is_some_and(|draft| draft.read_complete || ticket.max_input_row_id.is_some())
    {
        return Ok(None);
    }
    let mut hasher = input_hasher(ticket);
    let max_row = if let Some(draft) = &draft {
        draft.hash(&mut hasher);
        draft.max_row
    } else {
        let max_row = match ticket.max_input_row_id {
            Some(max) => max,
            None => db.query_row(
                "SELECT coalesce(max(row_id), 0) FROM memory_input",
                [],
                |row| row.get(0),
            )?,
        };
        hasher.int(max_row);
        if !hash_initial_range(db, ticket.scope_id, group, max_row, &mut hasher)? {
            return Ok(None);
        }
        max_row
    };
    let (read_row, read_char) = draft.as_ref().map_or((0, 0), |d| (d.read_row, d.read_char));
    let mut chunk = Chunk::new()?;
    let limit = ticket.markdown_limit();
    let read_complete = read_chunk(
        db,
        ticket.scope_id,
        group,
        max_row,
        (read_row, read_char),
        &mut chunk,
        limit,
    )?;
    let markdown = if chunk.spans.is_empty() {
        None
    } else {
        let markdown = markdown::format(&markdown::value(&chunk.input)?);
        (markdown.len() <= limit).then_some(markdown)
    };
    hasher
        .int(i64::from(markdown.is_some()))
        .int(i64::from(!read_complete));
    for (span, memory) in chunk.spans.iter().zip(&chunk.input.memories) {
        db.check()?;
        span.hash(&mut hasher);
        hasher.optional(memory.speaker.as_deref().map(str::as_bytes));
    }
    let max_input_row_id = draft.is_none().then_some(max_row);
    Ok(Some(Rebuilt {
        input: markdown.map(|markdown| Rendered {
            input: Prepared {
                #[cfg(test)]
                input: chunk.input,
                group,
                draft,
                max_row,
                read_complete,
                spans: chunk.spans,
            },
            markdown,
        }),
        fingerprint: hasher.finish(),
        max_input_row_id,
    }))
}

// Before a draft exists, forgetting even a later Memory in the fixed range must stale the ticket.
fn hash_initial_range(
    db: &ReadView<'_>,
    scope: ScopeId,
    group: GroupId,
    max_row: i64,
    hash: &mut FieldHasher,
) -> Result<bool> {
    let mut statement = db.prepare_cached(
        "SELECT m.input_id, m.content_hash, CASE WHEN m.content_hash IS NULL THEN m.body END
         FROM memory_input m
         WHERE m.scope_id = ?1 AND m.row_id <= ?3
           AND (m.conversation_id = ?2 OR (m.conversation_id IS NULL AND m.input_id = ?2))
           AND NOT EXISTS (SELECT 1 FROM extraction_done e WHERE e.input_row_id = m.row_id)
         ORDER BY m.row_id",
    )?;
    let mut rows = statement.query(params![scope, group, max_row])?;
    let mut found = false;
    while let Some(row) = rows.next()? {
        db.check()?;
        found = true;
        let id: InputId = row.get(0)?;
        let content = match row.get::<_, Option<[u8; 32]>>(1)? {
            Some(value) => value,
            None => body_hash(&row.get::<_, String>(2)?),
        };
        hash.bytes(id.as_bytes()).bytes(&content);
    }
    Ok(found)
}

fn read_chunk(
    db: &ReadView<'_>,
    scope: ScopeId,
    group: GroupId,
    max_row: i64,
    (read_row, read_char): (i64, usize),
    chunk: &mut Chunk,
    limit: usize,
) -> Result<bool> {
    let mut statement = db.prepare_cached(
        "SELECT m.row_id, m.scope_id, m.input_id, m.content_hash, m.speaker, m.body,
                m.occurred_at, m.saved_time_zone
         FROM memory_input m LEFT JOIN memory_input last ON last.row_id = ?4
         WHERE m.scope_id = ?1 AND m.row_id <= ?3
           AND (m.conversation_id = ?2 OR (m.conversation_id IS NULL AND m.input_id = ?2))
           AND NOT EXISTS (SELECT 1 FROM extraction_done e WHERE e.input_row_id = m.row_id)
           AND (?4 = 0 OR (coalesce(m.occurred_at, m.saved_at), m.row_id) >
                          (coalesce(last.occurred_at, last.saved_at), last.row_id)
                OR (m.row_id = ?4 AND length(m.body) > ?5))
         ORDER BY coalesce(m.occurred_at, m.saved_at), m.row_id",
    )?;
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
            let bytes = chunk.entry_bytes(&entry, remaining)?;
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
                    && chunk
                        .entry_bytes(&entry, text)
                        .is_ok_and(|bytes| bytes <= available))
        });
        db.check()?;
        let piece = match pieces {
            Ok(pieces) => pieces
                .into_iter()
                .next()
                .ok_or(Error::Corrupt("empty Memory split"))?,
            Err(SplitError::DoesNotFit) => return Ok(false),
            Err(SplitError::Segmentation(code)) => return Err(Error::Segmentation(code)),
        };
        let bytes = chunk.entry_bytes(&entry, piece)?;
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
) -> Result<SaveLlmOutcome> {
    let Ok(Object(response)) = serde_json::from_str::<Object<PlanResponse>>(response) else {
        return Ok(SaveLlmOutcome::Invalid);
    };
    let scope = ticket.scope_id;
    let Some(claims) = validate_claims(writer, prepared, scope, response)? else {
        return Ok(SaveLlmOutcome::Invalid);
    };
    let group = prepared.group;
    let last = prepared
        .spans
        .last()
        .ok_or(Error::Corrupt("empty plan chunk"))?;
    let read_complete = prepared.read_complete;
    if prepared.draft.is_some() {
        writer.execute(
            "UPDATE extraction_draft SET revision = revision + 1, read_input_row_id = ?3,
                 read_char = ?4, read_complete = ?5 WHERE scope_id = ?1 AND group_id = ?2",
            params![scope, group, last.row, last.end as i64, read_complete],
        )?;
    } else {
        writer.execute(
            "INSERT INTO extraction_draft (scope_id, group_id, draft_id, revision,
                 max_input_row_id, read_input_row_id, read_char, read_complete)
             VALUES (?, ?, ?, 1, ?, ?, ?, ?)",
            params![
                scope,
                group,
                GroupId::random(),
                prepared.max_row,
                last.row,
                last.end as i64,
                read_complete
            ],
        )?;
    }
    for claim in claims {
        writer.check()?;
        claim.store(writer, scope, group)?;
    }
    if read_complete
        && !writer
            .prepare_cached(
                "SELECT 1 FROM claim WHERE scope_id = ? AND group_id = ? AND known_from IS NULL",
            )?
            .exists(params![scope, group])?
    {
        return publish_group(writer, scope, group, prepared.max_row);
    }
    Ok(SaveLlmOutcome::Saved)
}

fn validate_claims<'a>(
    writer: &Writer<'_>,
    prepared: &'a Prepared,
    scope: ScopeId,
    response: PlanResponse,
) -> Result<Option<Vec<AcceptedClaim<'a>>>> {
    let mut ids = HashSet::new();
    let mut claims = Vec::new();
    for Object(claim) in response.claims {
        writer.check()?;
        if !short_id(&claim.id, 'c') || !ids.insert(claim.id.clone()) {
            return Ok(None);
        }
        let Some(claim) = AcceptedClaim::validate(writer, prepared, scope, claim)? else {
            return Ok(None);
        };
        claims.push(claim);
    }
    Ok(Some(claims))
}

impl Prepared {
    fn span(&self, id: &str) -> Option<&Span> {
        if !short_id(id, 'm') {
            return None;
        }
        let index = id[1..].parse::<usize>().ok()?.checked_sub(1)?;
        self.spans.get(index)
    }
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
        prepared: &'a Prepared,
        scope: ScopeId,
        claim: PlanClaim,
    ) -> Result<Option<Self>> {
        if claim.text.len() > CLAIM_TEXT_BYTES
            || validate_text("text", &claim.text, CLAIM_TEXT_BYTES).is_err()
            || claim.memory_ids.is_empty()
        {
            return Ok(None);
        }
        let position = match claim.position {
            None => None,
            Some(position) => {
                let Some(value) = Position::from_stored(&position) else {
                    return Ok(None);
                };
                Some(value)
            }
        };
        let mut seen = HashSet::new();
        let mut evidence = Vec::new();
        for id in &claim.memory_ids {
            writer.check()?;
            let Some(span) = prepared.span(id) else {
                return Ok(None);
            };
            if !seen.insert(id)
                || span.scope != scope
                || span.start >= span.end
                || span.end > span.scalar_count
            {
                return Ok(None);
            }
            evidence.push(span);
        }
        let Some(times) = resolve_times(
            claim.valid_time,
            claim.occurred_time.map(|Object(occurrence)| occurrence),
            &claim.memory_ids,
            &evidence,
        ) else {
            return Ok(None);
        };
        Ok(Some(Self {
            text: claim.text,
            position,
            evidence,
            times,
        }))
    }

    fn store(self, writer: &Writer<'_>, scope: ScopeId, group: GroupId) -> Result<()> {
        let row = writer.query_row(
            "INSERT INTO claim(claim_id, scope_id, group_id, text, position)
             VALUES (?, ?, ?, ?, ?) RETURNING row_id",
            params![
                ClaimId::random(),
                scope,
                group,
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
                TimeBound::Absolute { value, basis, .. } => (Some(value.as_str()), *basis, None),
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
    ids: &[String],
    evidence: &[&Span],
) -> Option<Vec<(TimeAxis, TimeBound)>> {
    let basis = |id: &str| {
        let position = ids.iter().position(|candidate| candidate == id)?;
        Some((u32::try_from(position).ok()?, evidence[position]))
    };
    let resolve = |bound: LlmTimeBoundary| match bound {
        LlmTimeBoundary::Unknown {} => Some(TimeBound::Unknown),
        LlmTimeBoundary::Unbounded {} => Some(TimeBound::Unbounded),
        LlmTimeBoundary::Absolute { value } => absolute(value, 0, evidence[0], false),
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
                return None;
            }
            let resolved_at =
                resolve_relative(span.occurred_at, Some(&span.zone), offset_days).ok()?;
            Some(TimeBound::Relative {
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
        let from = absolute(occurrence.from, basis, span, true)?;
        let to = absolute(occurrence.to, basis, span, true)?;
        if from.resolved_at()? >= to.resolved_at()? {
            return None;
        }
        times.extend([(TimeAxis::OccurredFrom, from), (TimeAxis::OccurredTo, to)]);
    }
    Some(times)
}

fn absolute(value: String, basis: u32, span: &Span, occurrence: bool) -> Option<TimeBound> {
    if !absolute_shape(&value) {
        return None;
    }
    let resolved_at = resolve_absolute(&value, Some(&span.zone)).ok()?;
    let basis = (occurrence || value.len() == 10).then_some(basis);
    Some(TimeBound::Absolute {
        value,
        basis,
        resolved_at,
    })
}

fn absolute_shape(value: &str) -> bool {
    fn digits(value: &[u8]) -> bool {
        value.iter().all(u8::is_ascii_digit)
    }

    let [y1, y2, y3, y4, b'-', m1, m2, b'-', d1, d2, suffix @ ..] = value.as_bytes() else {
        return false;
    };
    if !digits(&[*y1, *y2, *y3, *y4, *m1, *m2, *d1, *d2]) {
        return false;
    }
    if suffix.is_empty() {
        return true;
    }
    let [b'T', h1, h2, b':', m1, m2, b':', s1, s2, zone @ ..] = suffix else {
        return false;
    };
    if !digits(&[*h1, *h2, *m1, *m2, *s1, *s2]) {
        return false;
    }
    let zone = if let Some(fraction) = zone.strip_prefix(b".") {
        let count = fraction
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if count == 0 {
            return false;
        }
        &fraction[count..]
    } else {
        zone
    };
    match zone {
        [b'Z'] => true,
        [b'+' | b'-', h1, h2, b':', m1, m2] => digits(&[*h1, *h2, *m1, *m2]),
        _ => false,
    }
}
