//! The LLM stages: what is left to do, the input for a call, and the saving
//! of a response.
//!
//! The caller calls the LLM. The core decides from its data what is not yet
//! processed, returns a structured input with a preparation ticket, and
//! validates and stores the response the ticket belongs to. There is no job
//! table: nothing is leased, counted or scheduled.

mod claim;
mod contents;
mod entity;
mod extraction;
mod markdown;
mod plan;
mod profile;
mod target;
mod ticket;

#[cfg(test)]
mod tests;

pub use claim::ClaimInput;
pub use contents::{ContentsClaim, ContentsInput};
pub use entity::EntityInput;
pub use plan::{PlanFragment, PlanInput, PlanMemory};
pub use profile::ProfileInput;
pub use ticket::Ticket;

pub(crate) use entity::VectorCandidates;
#[cfg(any(test, feature = "testing"))]
pub(crate) use entity::write_name_candidates;

use crate::cancel::Cancel;
use crate::db::{Core, Reader, Writer, require_scope, scope_exists};
use crate::error::{Error, Invalid, InvalidReason, Result};
use crate::hash::FieldHasher;
use crate::ids::{PromptFingerprint, ScopeId, TargetKey};
use crate::text::validate_text;
use crate::types::{LIMIT_RANGE, Stage, VectorTarget};

use rusqlite::{Connection, params};
use serde::de::{MapAccess, Visitor, value::MapAccessDeserializer};
use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;
use std::io::{self, Write};
use std::marker::PhantomData;
use std::ops::Deref;

/// One unit of work that is not yet processed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmWork {
    /// The Scope of the work.
    pub scope_id: ScopeId,
    /// The unit of work; pass it to `prepare_llm_input` and
    /// `record_llm_usage` as it is.
    pub target_key: TargetKey,
    /// For `plan`: when the first unprocessed Memory was saved, in UTC Unix
    /// milliseconds. The caller decides how long to wait before it starts.
    pub first_pending_saved_at: Option<i64>,
}

/// What `prepare_llm_input` is asked to build.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmInputRequest {
    /// The stage of the work.
    pub stage: Stage,
    /// The Scope of the work.
    pub scope_id: ScopeId,
    /// The unit of work, as returned by `list_llm_work`.
    pub target_key: TargetKey,
    /// The fingerprint of the prompt the caller will use.
    pub prompt: PromptFingerprint,
    /// The most UTF-8 bytes the Markdown body may take.
    pub input_limit_bytes: u32,
    /// The optional Vector target for ranking Claim candidates.
    pub vector_target: Option<VectorTarget>,
}

/// The structured input of one LLM call.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum LlmInput {
    /// Raw Memory ranges for Claim extraction.
    Plan(PlanInput),
    /// Claims to organize into one section or to use to rebuild a section.
    Contents(ContentsInput),
    /// Entity identity comparisons.
    Entity(EntityInput),
    /// A shared profile for a group of Entities.
    Profile(ProfileInput),
    /// Claim correction and withdrawal comparisons.
    Claim(ClaimInput),
}

/// Model-facing validity bounds, reused from the extraction response in the contents input.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LlmValidTime {
    /// Inclusive start of the period.
    #[serde(deserialize_with = "object")]
    pub from: LlmTimeBoundary,
    /// Exclusive end of the period.
    #[serde(deserialize_with = "object")]
    pub to: LlmTimeBoundary,
}

/// A validity boundary as written in the model contract.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum LlmTimeBoundary {
    /// The boundary cannot be determined.
    Unknown {},
    /// The period is open on this side.
    Unbounded {},
    /// An ISO date or RFC 3339 timestamp.
    Absolute {
        /// The date or timestamp as written.
        value: String,
    },
    /// A calendar-day offset from a Memory.
    Relative {
        /// The short ID of the basis Memory.
        #[serde(rename = "basisMemoryId")]
        basis_memory_id: String,
        /// The signed offset in calendar days.
        #[serde(rename = "offsetDays", deserialize_with = "offset_days")]
        offset_days: i64,
    },
}

/// What `prepare_llm_input` returns.
#[derive(Clone, Debug, PartialEq)]
pub struct PreparedLlmInput {
    /// The ticket to pass back with the response or a failure mark.
    pub ticket: Ticket,
    /// The input, or `None` when it does not fit the given limit.
    pub input: Option<LlmInput>,
    /// The measured Markdown body, present whenever the structured input fits.
    pub markdown: Option<String>,
}

/// What `save_llm_response` did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveLlmOutcome {
    /// Stored; more calls are needed before the unit is published.
    Saved,
    /// Stored and published.
    Published,
    /// The ticket no longer matches the data; prepare again.
    Stale,
    /// The response breaks the schema or refers to something not in the
    /// input; nothing was stored.
    Invalid,
}

impl Core {
    /// Lists units of work a stage has not processed, without the ones that
    /// carry a failure mark.
    ///
    /// # Errors
    /// Returns [`crate::Error::UnknownScope`] for an unknown Scope.
    pub fn list_llm_work(
        &self,
        stage: Stage,
        scope_ids: &[ScopeId],
        prompt: PromptFingerprint,
        vector_target: Option<&VectorTarget>,
        limit: u32,
        cancel: &Cancel,
    ) -> Result<Vec<LlmWork>> {
        if !LIMIT_RANGE.contains(&limit) {
            return Err(Invalid::new("limit", InvalidReason::OutOfRange).into());
        }
        let mut scopes = scope_ids.to_vec();
        scopes.sort_unstable_by_key(|scope| *scope.as_bytes());
        scopes.dedup();
        self.read(cancel, |reader| {
            for &scope in &scopes {
                reader.check()?;
                require_scope(reader, scope)?;
            }
            match stage {
                Stage::Plan | Stage::Contents => extraction::list(reader, stage, &scopes, limit),
                Stage::Entity => entity::list(reader, &scopes, prompt, limit),
                Stage::Profile => profile::list(reader, &scopes, prompt, vector_target, limit),
                Stage::Claim => claim::list(reader, &scopes, prompt, vector_target, limit),
            }
        })
    }

    /// Builds the input of one LLM call and its ticket. Returns `None` when
    /// the target no longer exists for the requested stage or the key is malformed.
    ///
    /// # Errors
    /// Returns [`crate::Error::UnknownScope`] for an unknown Scope.
    pub fn prepare_llm_input(
        &self,
        request: &LlmInputRequest,
        cancel: &Cancel,
    ) -> Result<Option<PreparedLlmInput>> {
        self.read(cancel, |reader| {
            require_scope(reader, request.scope_id)?;
            let mut ticket = Ticket {
                stage: request.stage,
                scope_id: request.scope_id,
                target_key: request.target_key,
                prompt: request.prompt,
                input_limit_bytes: request.input_limit_bytes,
                vector_target: request
                    .vector_target
                    .filter(|_| request.stage != Stage::Entity),
                input_fingerprint: [0; 32],
                max_input_row_id: None,
            };
            let Some(rebuilt) = rebuild(&ReadView::Reader(reader), &ticket)? else {
                return Ok(None);
            };
            ticket.input_fingerprint = rebuilt.fingerprint;
            ticket.max_input_row_id = rebuilt.max_input_row_id;
            let (input, markdown) = rebuilt
                .input
                .map(|built| (built.input.into_input(), built.markdown))
                .unzip();
            Ok(Some(PreparedLlmInput {
                ticket,
                input,
                markdown,
            }))
        })
    }

    /// Validates a response against the input its ticket describes and
    /// stores it.
    ///
    /// # Errors
    /// Returns [`crate::Error::InvalidTicket`] for a malformed ticket.
    pub fn save_llm_response(
        &self,
        ticket: &Ticket,
        response: &str,
        cancel: &Cancel,
    ) -> Result<SaveLlmOutcome> {
        self.write(cancel, |writer| {
            let Some(rebuilt) = revalidate(writer, ticket)? else {
                return Ok(SaveLlmOutcome::Stale);
            };
            let outcome = match rebuilt.input.map(|built| built.input) {
                Some(Built::Plan(input)) => plan::save(writer, ticket, &input, response)?,
                Some(Built::Contents(input)) => contents::save(writer, ticket, input, response)?,
                Some(Built::Entity(input)) => entity::save(writer, ticket, input, response)?,
                Some(Built::Profile(input)) => profile::save(writer, ticket, input, response)?,
                Some(Built::Claim(input)) => claim::save(writer, ticket, input, response)?,
                None => SaveLlmOutcome::Invalid,
            };
            // Group publication and section rebuild use this write's known_from.
            if outcome == SaveLlmOutcome::Published
                && matches!(ticket.stage, Stage::Plan | Stage::Contents)
            {
                entity::write_name_candidates(writer, ticket.scope_id)?;
            }
            if matches!(outcome, SaveLlmOutcome::Saved | SaveLlmOutcome::Published) {
                // The work went through, so a mark another caller left on it
                // must not hide what the same unit needs later.
                writer.execute(
                    "DELETE FROM llm_failure WHERE stage = ? AND scope_id = ? AND target_key = ?",
                    params![ticket.stage.as_str(), ticket.scope_id, ticket.target_key],
                )?;
            }
            Ok(outcome)
        })
    }

    /// Marks the unit of work a ticket describes as failed, so it leaves the
    /// list. Returns `false`, marking nothing, when the ticket no longer
    /// matches the data.
    ///
    /// # Errors
    /// - [`crate::Error::InvalidTicket`] for a malformed ticket.
    /// - [`crate::Error::Invalid`] for a reason code out of range.
    pub fn mark_llm_failed(&self, ticket: &Ticket, reason: &str, cancel: &Cancel) -> Result<bool> {
        validate_text("reason", reason, 64)?;
        self.write(cancel, |writer| {
            if revalidate(writer, ticket)?.is_none() {
                return Ok(false);
            }
            writer.execute(
                "INSERT INTO llm_failure(stage, scope_id, target_key, reason) VALUES (?, ?, ?, ?)
                 ON CONFLICT(stage, scope_id, target_key) DO UPDATE SET reason = excluded.reason",
                params![
                    ticket.stage.as_str(),
                    ticket.scope_id,
                    ticket.target_key,
                    reason
                ],
            )?;
            Ok(true)
        })
    }

    /// Removes every failure mark of a stage in a Scope. Returns how many it
    /// removed.
    ///
    /// # Errors
    /// Returns [`crate::Error::UnknownScope`] for an unknown Scope.
    pub fn clear_llm_failures(
        &self,
        stage: Stage,
        scope_id: ScopeId,
        cancel: &Cancel,
    ) -> Result<u64> {
        self.write(cancel, |writer| {
            require_scope(writer, scope_id)?;
            let count = writer.execute(
                "DELETE FROM llm_failure WHERE stage = ? AND scope_id = ?",
                params![stage.as_str(), scope_id],
            )?;
            Ok(count as u64)
        })
    }
}

enum Built {
    Plan(plan::Prepared),
    Contents(contents::Prepared),
    Entity(entity::Prepared),
    Profile(profile::Prepared),
    Claim(claim::Prepared),
}

impl Built {
    fn into_input(self) -> LlmInput {
        match self {
            Self::Plan(p) => LlmInput::Plan(p.input),
            Self::Contents(p) => LlmInput::Contents(p.input),
            Self::Entity(p) => LlmInput::Entity(p.input),
            Self::Profile(p) => LlmInput::Profile(p.input),
            Self::Claim(p) => LlmInput::Claim(p.input),
        }
    }
}

/// The same preparation code runs for a read and for revalidation inside a write.
enum ReadView<'a> {
    Reader(&'a Reader<'a>),
    Writer(&'a Writer<'a>),
}

impl Deref for ReadView<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        match self {
            Self::Reader(reader) => reader,
            Self::Writer(writer) => writer,
        }
    }
}

impl ReadView<'_> {
    fn check(&self) -> Result<()> {
        match self {
            Self::Reader(reader) => reader.check(),
            Self::Writer(writer) => writer.check(),
        }
    }
}

struct Rebuilt<T> {
    /// Absent if the work exists but an input will not fit.
    input: Option<Rendered<T>>,
    fingerprint: [u8; 32],
    /// Set only for the first plan ticket.
    max_input_row_id: Option<i64>,
}

struct Rendered<T> {
    input: T,
    markdown: String,
}

impl<T> Rebuilt<T> {
    fn map<U>(self, wrap: impl FnOnce(T) -> U) -> Rebuilt<U> {
        Rebuilt {
            input: self.input.map(|rendered| Rendered {
                input: wrap(rendered.input),
                markdown: rendered.markdown,
            }),
            fingerprint: self.fingerprint,
            max_input_row_id: self.max_input_row_id,
        }
    }
}

fn rebuild(db: &ReadView<'_>, ticket: &Ticket) -> Result<Option<Rebuilt<Built>>> {
    Ok(match ticket.stage {
        Stage::Plan => plan::prepare(db, ticket)?.map(|p| p.map(Built::Plan)),
        Stage::Contents => contents::prepare(db, ticket)?.map(|p| p.map(Built::Contents)),
        Stage::Entity => entity::prepare(db, ticket)?.map(|p| p.map(Built::Entity)),
        Stage::Profile => profile::prepare(db, ticket)?.map(|p| p.map(Built::Profile)),
        Stage::Claim => claim::prepare(db, ticket)?.map(|p| p.map(Built::Claim)),
    })
}

fn revalidate(writer: &Writer<'_>, ticket: &Ticket) -> Result<Option<Rebuilt<Built>>> {
    if !scope_exists(writer, ticket.scope_id)? {
        return Ok(None);
    }
    if ticket.max_input_row_id.is_some_and(|max| max < 1)
        || (ticket.stage != Stage::Plan && ticket.max_input_row_id.is_some())
    {
        return Err(Error::InvalidTicket);
    }
    Ok(
        rebuild(&ReadView::Writer(writer), ticket)?.filter(|rebuilt| {
            rebuilt.fingerprint == ticket.input_fingerprint
                && rebuilt.max_input_row_id == ticket.max_input_row_id
        }),
    )
}

fn input_hasher(ticket: &Ticket) -> FieldHasher {
    let mut hasher = FieldHasher::new("llm-input");
    let vector_target = ticket
        .vector_target
        .filter(|_| ticket.stage != Stage::Entity);
    hasher
        .text(ticket.stage.as_str())
        .bytes(ticket.scope_id.as_bytes())
        .bytes(ticket.target_key.as_bytes())
        .bytes(ticket.prompt.as_bytes())
        .int(i64::from(ticket.input_limit_bytes))
        .int(i64::from(vector_target.is_some()));
    if let Some(target) = vector_target {
        hasher
            .bytes(target.id.as_bytes())
            .int(i64::from(target.dimensions))
            .int(i64::from(target.max_chars));
    }
    hasher
}

fn json_len(value: &impl Serialize) -> Result<usize> {
    #[derive(Default)]
    struct Count(usize);

    impl Write for Count {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut count = Count::default();
    serde_json::to_writer(&mut count, value).map_err(|_| Error::Corrupt("LLM input encoding"))?;
    Ok(count.0)
}

// Serde structs also accept positional sequences. The model schema requires JSON objects.
struct Object<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        object(deserializer).map(Self)
    }
}

fn object<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct ObjectVisitor<T>(PhantomData<T>);

    impl<'de, T: Deserialize<'de>> Visitor<'de> for ObjectVisitor<T> {
        type Value = T;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a JSON object")
        }

        fn visit_map<M: MapAccess<'de>>(self, map: M) -> std::result::Result<T, M::Error> {
            T::deserialize(MapAccessDeserializer::new(map))
        }
    }

    deserializer.deserialize_map(ObjectVisitor(PhantomData))
}

fn offset_days<'de, D: Deserializer<'de>>(deserializer: D) -> std::result::Result<i64, D::Error> {
    // The response schema defines a JavaScript safe integer.
    const MAX: f64 = 9_007_199_254_740_991.0;
    let value = f64::deserialize(deserializer)?;
    if value.abs() <= MAX && value.fract() == 0.0 {
        Ok(value as i64)
    } else {
        Err(serde::de::Error::custom(
            "offsetDays must be a safe integer",
        ))
    }
}

// A nullable field in the schema is required even when its value is null.
fn nullable<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(deserializer)
}

fn short_id(id: &str, prefix: char) -> bool {
    let Some(digits) = id.strip_prefix(prefix) else {
        return false;
    };
    matches!(digits.as_bytes().split_first(), Some((b'1'..=b'9', tail))
        if tail.iter().all(u8::is_ascii_digit))
}
