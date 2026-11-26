//! The LLM stages: what is left to do, the input for a call, and the saving
//! of a response.
//!
//! [`Core::run_llm_step`] processes one unit of work with the caller's generator.
//! Listing, preparation, saving, failure marking and usage recording form the
//! lower layer for tests, benchmarks and batching. The core decides from its
//! data what is not yet processed. There is no job table: nothing is leased,
//! counted or scheduled.

mod claim;
mod contents;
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

pub use outdated::AcceptedGenerators;
pub use step::{LlmMarkReason, LlmPolicy, LlmStep, LlmStepOutcome, LlmStepReport};
pub use ticket::Ticket;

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
use crate::types::{LIMIT_RANGE, Stage, VectorTarget};
use crate::vector;

use rusqlite::{Connection, params};
use serde::de::{MapAccess, Visitor, value::MapAccessDeserializer};
use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;
use std::marker::PhantomData;
use std::ops::Deref;

/// One pending unit of work in [`LlmWorkList::work`].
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

/// What [`Core::list_llm_work`] returns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmWorkList {
    /// The work, at most `limit` units.
    pub work: Vec<LlmWork>,
    /// Given Scopes whose judgment work was held back because a published
    /// Claim, Entity name or Entity description has neither a Vector nor a
    /// failure mark for the target. Sorted and without duplicates. Always
    /// empty for `Plan` and `Contents`.
    pub waiting_for_vectors: Vec<ScopeId>,
}

/// What `prepare_llm_input` is asked to build.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmInputRequest {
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

/// What `prepare_llm_input` returns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedLlmInput {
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
    /// The byte limit used to prepare the input, from [`LlmInputRequest::input_limit_bytes`].
    pub input_limit_bytes: u32,
    /// Instructions for this stage.
    pub instructions: &'static str,
    /// The input data formatted as Markdown.
    pub input: String,
    /// The JSON Schema for the model response.
    pub response_schema: &'static str,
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
    /// Lists pending units of work, excluding failed work. A Claim source is
    /// listed while it has at least one pending pair without a failure mark.
    ///
    /// Checks Vector readiness only for Scopes with judgment work. Reports all
    /// Scopes whose work is waiting for Vectors, even if the work reaches `limit`.
    ///
    /// Use [`Self::run_llm_step`] to process one unit end to end.
    ///
    /// # Errors
    /// Returns [`crate::Error::Invalid`] if the limit is outside 1–100 or a
    /// Vector target has zero dimensions or chunk size.
    /// Returns [`crate::Error::UnknownScope`] for an unknown Scope.
    /// Returns [`crate::Error::VectorTargetMismatch`] if the target is registered
    /// with different parameters.
    pub fn list_llm_work(
        &self,
        query: LlmWorkQuery,
        scope_ids: &[ScopeId],
        limit: u32,
        cancel: &Cancel,
    ) -> Result<LlmWorkList> {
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
            let mut listed = LlmWorkList {
                work: Vec::new(),
                waiting_for_vectors: Vec::new(),
            };
            match query {
                LlmWorkQuery::Plan | LlmWorkQuery::Contents => {
                    listed.work = extraction::list(reader, query.stage(), &scopes, limit)?;
                }
                LlmWorkQuery::Entity(target) | LlmWorkQuery::Claim(target) => {
                    vector::target_registered(reader, &target)?;
                    let list = if matches!(query, LlmWorkQuery::Entity(_)) {
                        entity::list
                    } else {
                        claim::list
                    };
                    for &scope in &scopes {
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
        })
    }

    /// Builds the input of one LLM call and its ticket. Returns `None` when
    /// the work no longer exists for the requested stage or the key is malformed.
    /// For Claim work, it also returns `None` when no unfailed pending pair remains.
    ///
    /// Entity and Claim work return `None` while the Scope waits for Vectors.
    /// Use [`Self::list_llm_work`] to list the work again.
    ///
    /// # Errors
    /// Returns [`crate::Error::UnknownScope`] for an unknown Scope.
    /// Returns [`crate::Error::Invalid`] if the Vector target has zero dimensions
    /// or chunk size, or [`crate::Error::VectorTargetMismatch`] if it is registered
    /// with different parameters.
    pub fn prepare_llm_input(
        &self,
        request: &LlmInputRequest,
        cancel: &Cancel,
    ) -> Result<Option<PreparedLlmInput>> {
        self.read(cancel, |reader| {
            require_scope(reader, request.scope_id)?;
            if let LlmWorkQuery::Entity(target) | LlmWorkQuery::Claim(target) = request.query {
                vector::target_registered(reader, &target)?;
                if !vector::judgment_vectors_ready(reader, target.id, request.scope_id)? {
                    return Ok(None);
                }
            }
            let mut ticket = Ticket {
                stage: request.query.stage(),
                scope_id: request.scope_id,
                target_key: request.target_key,
                input_limit_bytes: request.input_limit_bytes,
                input_fingerprint: [0; 32],
                max_input_row_id: None,
                entity_comparison: None,
            };
            let db = ReadView::Reader(reader);
            if ticket.stage == Stage::Entity {
                return entity::prepare(&db, ticket);
            }
            let Some(rebuilt) = rebuild(&db, &ticket)? else {
                return Ok(None);
            };
            ticket.input_fingerprint = rebuilt.fingerprint;
            ticket.max_input_row_id = rebuilt.max_input_row_id;
            Ok(Some(PreparedLlmInput::new(
                ticket,
                rebuilt.input.map(|built| built.markdown),
            )))
        })
    }

    /// Validates a response against the input its ticket describes and
    /// stores it.
    ///
    /// Pass the identifier from [`crate::Reply::generator_id`]. The `entity`
    /// and `claim` stages accept the identifier without recording it.
    ///
    /// # Errors
    /// Returns [`crate::Error::Cancelled`] if cancelled before commit, or an
    /// error if rebuilding the input or saving the response fails.
    pub fn save_llm_response(
        &self,
        ticket: &Ticket,
        response: &str,
        generator: GeneratorId,
        cancel: &Cancel,
    ) -> Result<SaveLlmOutcome> {
        self.write(cancel, |writer| {
            let outcome = if ticket.stage == Stage::Entity {
                if !scope_exists(writer, ticket.scope_id)? {
                    return Ok(SaveLlmOutcome::Stale);
                }
                entity::save(writer, ticket, response)?
            } else {
                let Some(rebuilt) = revalidate(writer, ticket)? else {
                    return Ok(SaveLlmOutcome::Stale);
                };
                match rebuilt.input.map(|built| built.input) {
                    Some(Built::Plan(input)) => {
                        plan::save(writer, ticket, &input, response, generator)?
                    }
                    Some(Built::Contents(input)) => {
                        contents::save(writer, ticket, input, response, generator)?
                    }
                    Some(Built::Claim(input)) => claim::save(writer, input, response)?,
                    None => SaveLlmOutcome::Invalid,
                }
            };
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

    /// Marks the work a ticket describes as failed. For Claim work, this
    /// marks the input pairs, or the first pair if it exceeded the limit.
    /// The Claim source stays listed while other pending pairs remain.
    /// Returns `false`, marking nothing, when the ticket no longer matches
    /// the data or when a pair was added to an Entity source after preparation.
    ///
    /// # Errors
    /// Returns [`crate::Error::Cancelled`] if cancelled before commit, or an
    /// error if rebuilding the input, checking the pairs, or storing the
    /// failure mark fails.
    pub fn mark_llm_failed(&self, ticket: &Ticket, cancel: &Cancel) -> Result<bool> {
        self.write(cancel, |writer| {
            let current = match ticket.stage {
                Stage::Entity => {
                    let (Some(comparison), Some(source)) =
                        (&ticket.entity_comparison, ticket.target_key.entity_source())
                    else {
                        return Ok(false);
                    };
                    scope_exists(writer, ticket.scope_id)?
                        && entity::matches_ticket(writer, ticket)?
                        && entity::newest_pair_row_id(&ReadView::Writer(writer), source)?
                            == comparison.newest_pair_row_id
                }
                Stage::Claim => {
                    let Some(rebuilt) = revalidate(writer, ticket)? else {
                        return Ok(false);
                    };
                    let Some(Built::Claim(input)) = rebuilt
                        .input
                        .map(|rendered| rendered.input)
                        .or(rebuilt.oversized_input)
                    else {
                        return Err(crate::Error::Corrupt("Claim ticket input"));
                    };
                    claim::mark_failed(writer, &input)?;
                    return Ok(true);
                }
                Stage::Plan | Stage::Contents => revalidate(writer, ticket)?.is_some(),
            };
            if !current {
                return Ok(false);
            }
            writer.execute(
                "INSERT INTO llm_failure(stage, scope_id, target_key) VALUES (?, ?, ?)
                 ON CONFLICT(stage, scope_id, target_key) DO NOTHING",
                params![ticket.stage.as_str(), ticket.scope_id, ticket.target_key],
            )?;
            Ok(true)
        })
    }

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
            writer.execute(
                "INSERT INTO llm_judgment_round(scope_id, stage, round) VALUES (?, ?, 1)
                 ON CONFLICT(scope_id, stage) DO UPDATE SET round = round + 1",
                params![scope_id, stage.as_str()],
            )?;
            Ok(())
        })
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
    /// Set only for the first plan ticket.
    max_input_row_id: Option<i64>,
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
            max_input_row_id: self.max_input_row_id,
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
    Ok(
        rebuild(&ReadView::Writer(writer), ticket)?.filter(|rebuilt| {
            rebuilt.fingerprint == ticket.input_fingerprint
                && rebuilt.max_input_row_id == ticket.max_input_row_id
        }),
    )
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
