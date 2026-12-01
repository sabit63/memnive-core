//! The LLM stages: what is left to do, the input for a call, and the saving
//! of a response.
//!
//! [`Core::run_llm_step`] processes one unit of work with the caller's generator.
//! Sequential and batch workers reserve the same durable requests. Pending work
//! is derived from the data, while leases protect individual inputs and batch
//! receipts allow recovery after a restart.

pub(crate) mod request;
pub use request::INPUT_FORMAT_REVISION;
mod batch;
mod chunks;
mod request_types;
pub use request_types::{
    ActiveLlmRequest, BeginLlmBatch, CompleteLlmOutcome, ContentsWorkKind, FailLlmOutcome,
    LeaseLlmRequests, LeasedLlmRequest, LeasedLlmRequests, LlmBatchItemView, LlmBatchState,
    LlmBatchView, LlmRequestStatus, LlmWorkStatus,
};
mod claim;
mod contents;
mod conversations;
mod entity;
mod extraction;
mod markdown;
mod origin;
mod outdated;
mod plan;
mod prompt;
mod step;
mod target;
mod ticket;
mod validity;

#[cfg(test)]
mod tests;

pub use conversations::{
    ConversationExtraction, ConversationPage, ConversationPosition, ConversationSummary,
};
pub use outdated::AcceptedGenerators;
pub use step::{LlmMarkReason, LlmPolicy, LlmStep, LlmStepOutcome, LlmStepReport};
pub(crate) use ticket::Ticket;

#[cfg(any(test, feature = "testing"))]
pub(crate) use entity::write_name_candidates;
pub(crate) use entity::{insert_pair as insert_entity_candidate, name_key};
pub(crate) use extraction::group_memory_rows;
#[cfg(test)]
pub(crate) use origin::origin_row;

use crate::cancel::Cancel;
use crate::db::{Core, Reader, Writer, require_scope, scope_exists};
use crate::error::{Invalid, InvalidReason, Result};
use crate::hash::FieldHasher;
use crate::ids::{GeneratorId, ScopeId, TargetKey};
use crate::types::{Stage, VectorTarget};
use crate::vector;

use rusqlite::{Connection, params};
use serde::de::{MapAccess, Visitor, value::MapAccessDeserializer};
use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;
use std::marker::PhantomData;
use std::ops::Deref;

/// One pending unit of work in [`LlmWorkList::work`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LlmWork {
    /// The Scope of the work.
    pub scope_id: ScopeId,
    /// The target shared by preparation, failure marking and usage records.
    pub target_key: TargetKey,
    /// Latest pending Memory save time for this plan group, in UTC Unix milliseconds.
    /// An existing draft uses the pending Memories within its fixed input range.
    pub last_pending_saved_at: Option<i64>,
}

/// Which work to list or prepare.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LlmWorkQuery {
    /// Claim extraction.
    Plan,
    /// Topic and Entity creation.
    Contents,
    /// Entity identity judgment, only in Scopes ready for the target.
    Entity(VectorTarget),
    /// Correction and withdrawal review, only in Scopes ready for the target.
    Claim(VectorTarget),
}

impl LlmWorkQuery {
    /// The stage of the work.
    #[must_use]
    pub const fn stage(&self) -> Stage {
        match self {
            Self::Plan => Stage::Plan,
            Self::Contents => Stage::Contents,
            Self::Entity(_) => Stage::Entity,
            Self::Claim(_) => Stage::Claim,
        }
    }
}

/// Eligible targets and scopes still waiting on vectors.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LlmWorkList {
    /// The work, at most `limit` units.
    pub work: Vec<LlmWork>,
    /// Given Scopes whose judgment work was held back because a published
    /// Claim, Entity name or Entity description has neither a Vector nor a
    /// failure mark for the target. Sorted and without duplicates. Always
    /// empty for `Plan` and `Contents`.
    pub waiting_for_vectors: Vec<ScopeId>,
}

/// A target for stage-specific prompt and response fixtures.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg(test)]
pub(crate) struct LlmInputRequest {
    /// The query used to list the work.
    pub query: LlmWorkQuery,
    /// The Scope of the work.
    pub scope_id: ScopeId,
    /// The key from [`LlmWork::target_key`].
    pub target_key: TargetKey,
    /// The total UTF-8 byte limit for instructions, input and response schema.
    pub input_limit_bytes: u32,
}

/// Model-facing validity bounds, reused from the extraction response in the contents input.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct LlmValidTime {
    /// Inclusive start of the period.
    #[serde(deserialize_with = "object")]
    from: LlmTimeBoundary,
    /// Exclusive end of the period.
    #[serde(deserialize_with = "object")]
    to: LlmTimeBoundary,
}

/// A validity boundary as written in the model contract.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
enum LlmTimeBoundary {
    /// The boundary cannot be determined.
    Unknown {},
    /// The period is open on this side.
    Unbounded {},
    /// A date, or a date and time without an offset, in the basis Memory's
    /// saved time zone.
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

/// Validation data and optional model input for one reserved unit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PreparedLlmInput {
    /// The ticket to pass back with the response or a failure mark.
    pub ticket: Ticket,
    /// The request to send, or `None` when it exceeds the given byte limit.
    pub request: Option<LlmRequest>,
}

impl PreparedLlmInput {
    fn new(ticket: Ticket, markdown: Option<String>) -> Self {
        let request = markdown.map(|input| {
            let prompt = prompt::for_stage(ticket.stage);
            LlmRequest {
                stage: ticket.stage,
                input_limit_bytes: ticket.input_limit_bytes,
                instructions: prompt.instructions,
                input,
                response_schema: prompt.response_schema,
            }
        });
        Self { ticket, request }
    }
}

/// The model-facing parts of one request, ready for the caller's provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmRequest {
    /// The stage of this request. Generators use it for stage-specific settings such as effort.
    pub stage: Stage,
    /// The byte limit used to prepare the input, from [`LeaseLlmRequests::input_limit_bytes`].
    pub input_limit_bytes: u32,
    /// Instructions for this stage.
    pub instructions: &'static str,
    /// The input data formatted as Markdown.
    pub input: String,
    /// The JSON Schema for the model response.
    pub response_schema: &'static str,
}

/// Result of validating and applying a stage response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SaveLlmOutcome {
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
    /// Removes every failure mark of a stage in a Scope. Returns how many it
    /// removed. For Claim work, the count includes restored pairs and deleted
    /// legacy source marks.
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
            writer.execute(
                "DELETE FROM llm_retry_count WHERE scope_id=? AND stage=?",
                params![scope_id, stage.as_str()],
            )?;
            let mut count = writer.execute(
                "DELETE FROM llm_failure WHERE stage = ? AND scope_id = ?",
                params![stage.as_str(), scope_id],
            )?;
            if stage == Stage::Claim {
                count += claim::clear_failures(writer, scope_id)?;
            }
            Ok(count as u64)
        })
    }

    /// Makes the judgments of a stage in a Scope pending again.
    /// Current judgments stay in effect until the pairs are judged again.
    /// Failure marks stay in effect until cleared.
    ///
    /// # Errors
    /// Returns [`crate::Error::Invalid`] for [`Stage::Plan`] or [`Stage::Contents`].
    /// Returns [`crate::Error::UnknownScope`] for an unknown Scope.
    pub fn reopen_llm_judgments(
        &self,
        stage: Stage,
        scope_id: ScopeId,
        cancel: &Cancel,
    ) -> Result<()> {
        if matches!(stage, Stage::Plan | Stage::Contents) {
            return Err(Invalid::new("stage", InvalidReason::Reserved).into());
        }
        self.write(cancel, |writer| {
            require_scope(writer, scope_id)?;
            request::invalidate(
                writer,
                "scope_id=? AND stage=?",
                params![scope_id, stage.as_str()],
            )?;
            writer.execute(
                "DELETE FROM llm_retry_count WHERE scope_id=? AND stage=?",
                params![scope_id, stage.as_str()],
            )?;
            writer.execute(
                "INSERT INTO llm_judgment_round(scope_id, stage, round) VALUES (?, ?, 1)
                 ON CONFLICT(scope_id, stage) DO UPDATE SET round = round + 1",
                params![scope_id, stage.as_str()],
            )?;
            Ok(())
        })
    }
}

fn list_work(
    reader: &Reader,
    query: LlmWorkQuery,
    scopes: &[ScopeId],
    limit: u32,
    contents_kind: ContentsWorkKind,
) -> Result<LlmWorkList> {
    for &scope in scopes {
        reader.check()?;
        require_scope(reader, scope)?;
    }
    let mut listed = LlmWorkList {
        work: Vec::new(),
        waiting_for_vectors: Vec::new(),
    };
    match query {
        LlmWorkQuery::Plan | LlmWorkQuery::Contents => {
            listed.work = extraction::list(reader, query.stage(), scopes, limit, contents_kind)?;
        }
        LlmWorkQuery::Entity(target) | LlmWorkQuery::Claim(target) => {
            vector::target_registered(reader, &target)?;
            let list = if matches!(query, LlmWorkQuery::Entity(_)) {
                entity::list
            } else {
                claim::list
            };
            for &scope in scopes {
                let remaining = limit - listed.work.len() as u32;
                let probe = list(reader, &[scope], 1)?;
                if probe.is_empty() {
                    continue;
                }
                if !vector::judgment_vectors_ready(reader, target.id, scope)? {
                    listed.waiting_for_vectors.push(scope);
                    continue;
                }
                if remaining == 0 {
                    continue;
                }
                let work = if remaining == 1 {
                    probe
                } else {
                    list(reader, &[scope], remaining)?
                };
                listed.work.extend(work);
            }
        }
    }
    Ok(listed)
}

/// Prepared once per writer transaction and consumed before releasing its lock.
enum CheckedWork {
    Stale,
    Entity,
    Ready(Built),
    Oversized(Option<Built>),
}

impl CheckedWork {
    fn load(writer: &Writer<'_>, ticket: &Ticket) -> Result<Self> {
        if ticket.stage == Stage::Entity {
            return Ok(
                if scope_exists(writer, ticket.scope_id)? && entity::matches_ticket(writer, ticket)?
                {
                    Self::Entity
                } else {
                    Self::Stale
                },
            );
        }
        let Some(rebuilt) = revalidate(writer, ticket)? else {
            return Ok(Self::Stale);
        };
        Ok(match rebuilt.input {
            Some(rendered) => Self::Ready(rendered.input),
            None => Self::Oversized(rebuilt.oversized_input),
        })
    }

    fn save(
        &self,
        writer: &Writer<'_>,
        ticket: &Ticket,
        response: &str,
        generator: GeneratorId,
    ) -> Result<SaveLlmOutcome> {
        let outcome = match self {
            Self::Stale => return Ok(SaveLlmOutcome::Stale),
            Self::Entity => entity::save_validated(writer, ticket, response)?,
            Self::Ready(Built::Plan(input)) => {
                plan::save(writer, ticket, input, response, generator)?
            }
            Self::Ready(Built::Contents(input)) => {
                contents::save(writer, ticket, input, response, generator)?
            }
            Self::Ready(Built::Claim(input)) => claim::save(writer, input, response)?,
            Self::Oversized(_) => SaveLlmOutcome::Invalid,
        };
        if ticket.chunk.is_none()
            && matches!(outcome, SaveLlmOutcome::Saved | SaveLlmOutcome::Published)
        {
            writer.execute(
                "DELETE FROM llm_failure WHERE stage = ? AND scope_id = ? AND target_key = ?",
                params![ticket.stage.as_str(), ticket.scope_id, ticket.target_key],
            )?;
        }
        Ok(outcome)
    }

    fn failure_target(self, writer: &Writer<'_>, ticket: &Ticket) -> Result<Option<FailureTarget>> {
        match self {
            Self::Stale => return Ok(None),
            Self::Ready(Built::Claim(input)) | Self::Oversized(Some(Built::Claim(input))) => {
                return Ok(Some(FailureTarget::ClaimPairs {
                    source: input.source,
                    candidates: input.candidate_rows,
                }));
            }
            Self::Entity => {
                // New pairs allow saving the original comparison, but prevent marking it failed.
                let (Some(comparison), Some(source)) =
                    (&ticket.entity_comparison, ticket.target_key.entity_source())
                else {
                    return Ok(None);
                };
                if entity::newest_pair_row_id(&ReadView::Writer(writer), source)?
                    != comparison.newest_pair_row_id
                {
                    return Ok(None);
                }
            }
            _ if ticket.stage == Stage::Claim => {
                return Err(crate::Error::Corrupt("Claim ticket input"));
            }
            _ => {}
        }
        Ok(Some(FailureTarget::Work(
            ticket.stage,
            ticket.scope_id,
            ticket.target_key,
        )))
    }
}

enum FailureTarget {
    Work(Stage, ScopeId, TargetKey),
    ClaimPairs { source: i64, candidates: Vec<i64> },
}

impl FailureTarget {
    fn mark(&self, writer: &Writer<'_>) -> Result<()> {
        match self {
            Self::Work(stage, scope, key) => {
                writer.execute(
                    "INSERT INTO llm_failure(stage, scope_id, target_key) VALUES (?, ?, ?)
                     ON CONFLICT(stage, scope_id, target_key) DO NOTHING",
                    params![stage.as_str(), scope, key],
                )?;
                Ok(())
            }
            Self::ClaimPairs { source, candidates } => {
                claim::mark_failed(writer, *source, candidates)
            }
        }
    }
}

enum Built {
    Plan(plan::Prepared),
    Contents(contents::Prepared),
    Claim(claim::Prepared),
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
    /// Retains the first Claim pair for failure marking when no request fits.
    oversized_input: Option<T>,
    fingerprint: [u8; 32],
}

struct Rendered<T> {
    input: T,
    markdown: String,
}

impl<T> Rebuilt<T> {
    fn map<U>(self, wrap: impl Fn(T) -> U) -> Rebuilt<U> {
        Rebuilt {
            input: self.input.map(|rendered| Rendered {
                input: wrap(rendered.input),
                markdown: rendered.markdown,
            }),
            oversized_input: self.oversized_input.map(wrap),
            fingerprint: self.fingerprint,
        }
    }
}

fn rebuild(db: &ReadView<'_>, ticket: &Ticket) -> Result<Option<Rebuilt<Built>>> {
    Ok(match ticket.stage {
        Stage::Plan => plan::prepare(db, ticket)?.map(|p| p.map(Built::Plan)),
        Stage::Contents => contents::prepare(db, ticket)?.map(|p| p.map(Built::Contents)),
        Stage::Entity => return Err(crate::Error::Corrupt("LLM ticket stage")),
        Stage::Claim => claim::prepare(db, ticket)?.map(|p| p.map(Built::Claim)),
    })
}

fn revalidate(writer: &Writer<'_>, ticket: &Ticket) -> Result<Option<Rebuilt<Built>>> {
    if !scope_exists(writer, ticket.scope_id)? {
        return Ok(None);
    }
    Ok(rebuild(&ReadView::Writer(writer), ticket)?
        .filter(|rebuilt| rebuilt.fingerprint == ticket.input_fingerprint))
}

fn input_hasher(ticket: &Ticket, fingerprint: &[u8; 32]) -> FieldHasher {
    let mut hasher = FieldHasher::new("llm-input");
    hasher
        .text(ticket.stage.as_str())
        .bytes(ticket.scope_id.as_bytes())
        .bytes(ticket.target_key.as_bytes())
        .bytes(fingerprint)
        .int(i64::from(ticket.input_limit_bytes));
    hasher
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
