use std::collections::{BTreeMap, BTreeSet};

use serde::de::IntoDeserializer;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::api::GenerationModel;
use crate::model::Position;
use crate::time::bounds::resolve_absolute;
use crate::{LlmRequest, Stage};

use super::super::{
    Object,
    contents::{ContentsClaim, ContentsInput},
    entity::input::EntityInput,
    nullable,
    plan::{PlanFragment, PlanInput, PlanMemory},
    prompt, short_id,
    validity::ClaimValidity,
};

const FILES: [(Option<Stage>, &str); 4] = [
    (
        Some(Stage::Plan),
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/prompt-cases/plan.json"
        )),
    ),
    (
        Some(Stage::Contents),
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/prompt-cases/contents.json"
        )),
    ),
    (
        Some(Stage::Entity),
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/prompt-cases/entity.json"
        )),
    ),
    (
        None,
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/prompt-cases/common.json"
        )),
    ),
];
const ITEM_LIST: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/evaluation/prompt-tests.md"
));
pub(super) const MODELS: [GenerationModel; 2] =
    [GenerationModel::Gpt6Luna, GenerationModel::ClaudeHaiku55];

type Check<T> = Result<T, String>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CaseFile {
    version: u32,
    cases: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Case {
    pub(super) id: String,
    #[serde(deserialize_with = "nullable")]
    pub(super) variant: Option<String>,
    #[serde(deserialize_with = "case_stage")]
    pub(super) stage: Stage,
    pub(super) description: String,
    pub(super) input: Value,
    pub(super) expect: Value,
    pub(super) review: Object<Review>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Review {
    critical: Vec<String>,
    #[serde(rename = "tolerated")]
    _tolerated: Vec<String>,
}

fn case_stage<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Stage, D::Error> {
    let stage = String::deserialize(deserializer)?;
    Stage::from_stored(&stage)
        .ok_or_else(|| serde::de::Error::custom(format!("unknown stage {stage:?}")))
}

#[derive(Deserialize)]
#[serde(try_from = "String")]
struct CasePosition(Position);

impl TryFrom<String> for CasePosition {
    type Error = String;

    fn try_from(value: String) -> Check<Self> {
        Position::from_stored(&value)
            .map(Self)
            .ok_or_else(|| format!("invalid position {value:?}"))
    }
}

// When an expectation is present, deserialize the actual value. An Option<T>
// inside this wrapper can then distinguish an explicit null from an omitted check.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

// A unit enum's derived Deserialize also accepts externally tagged objects.
struct StringEnum<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for StringEnum<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        T::deserialize(value.into_deserializer()).map(Self)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanCaseInput {
    memories: Vec<Object<Memory>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Memory {
    id: String,
    speaker: Option<String>,
    observed_at: Option<String>,
    text: String,
    continues_before: Option<bool>,
    continues_after: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanExpect {
    #[serde(default, deserialize_with = "present")]
    claims: Option<Vec<Object<ExpectedClaim>>>,
    #[serde(default, deserialize_with = "present")]
    absent: Option<Vec<Vec<String>>>,
    #[serde(rename = "maxContaining", default, deserialize_with = "present")]
    max_containing: Option<Vec<Object<MaxContaining>>>,
    #[serde(rename = "maxClaims", default, deserialize_with = "present")]
    max_claims: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MaxContaining {
    about: Vec<String>,
    max: usize,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExpectedClaim {
    about: Vec<String>,
    #[serde(default, deserialize_with = "present")]
    memory_ids: Option<Vec<String>>,
    #[serde(default, deserialize_with = "present")]
    first_memory_id: Option<String>,
    #[serde(rename = "position", default, deserialize_with = "present")]
    _position: Option<Option<CasePosition>>,
    #[serde(default, deserialize_with = "present")]
    valid_time: Option<Object<ExpectedValidity>>,
    #[serde(default, deserialize_with = "present")]
    occurred_time: Option<Option<Object<Occurrence>>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExpectedValidity {
    #[serde(default, deserialize_with = "present")]
    from: Option<Object<TimeBoundary>>,
    #[serde(default, deserialize_with = "present")]
    to: Option<Object<TimeBoundary>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Occurrence {
    from: String,
    to: String,
    basis_memory_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContentsCaseInput {
    claims: Vec<Object<ContentsCaseClaim>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ContentsCaseClaim {
    id: String,
    text: String,
    position: Option<CasePosition>,
    valid_from: Option<String>,
    valid_to: Option<String>,
}

#[derive(Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum TimeBoundary {
    Unknown {},
    Unbounded {},
    Absolute {
        value: String,
    },
    Relative {
        basis_memory_id: String,
        #[serde(rename = "offsetDays")]
        _offset_days: i64,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContentsExpect {
    #[serde(default, deserialize_with = "present")]
    entities: Option<Vec<Object<ExpectedEntity>>>,
    #[serde(rename = "absentEntities", default, deserialize_with = "present")]
    absent_entities: Option<Vec<Vec<String>>>,
    #[serde(rename = "absentAliases", default, deserialize_with = "present")]
    absent_aliases: Option<Vec<String>>,
    #[serde(rename = "aliasCount", default, deserialize_with = "present")]
    alias_count: Option<usize>,
    #[serde(default, deserialize_with = "present")]
    topics: Option<Vec<Object<ExpectedTopic>>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExpectedEntity {
    #[serde(default, deserialize_with = "present")]
    name: Option<Vec<String>>,
    #[serde(default, deserialize_with = "present")]
    name_is: Option<Vec<String>>,
    #[serde(default, deserialize_with = "present")]
    aliases_include: Option<Vec<String>>,
    #[serde(default, deserialize_with = "present")]
    aliases_exclude: Option<Vec<String>>,
    #[serde(default, deserialize_with = "present")]
    aliases_empty: Option<bool>,
    #[serde(default, deserialize_with = "present")]
    name_or_aliases_include: Option<Vec<String>>,
    #[serde(default, deserialize_with = "present")]
    claim_ids: Option<Vec<String>>,
    #[serde(default, deserialize_with = "present")]
    target_claim_ids: Option<Object<TargetClaimIds>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TargetClaimIds {
    #[serde(default, deserialize_with = "present")]
    include: Option<Vec<String>>,
    #[serde(default, deserialize_with = "present")]
    exclude: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExpectedTopic {
    claim_ids: Vec<String>,
    #[serde(rename = "category", default, deserialize_with = "present")]
    _category: Option<StringEnum<Category>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Category {
    Episodic,
    Semantic,
    Procedural,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EntityExpect {
    #[serde(deserialize_with = "nullable")]
    profile_id: Option<String>,
    #[serde(default, deserialize_with = "present")]
    name: Option<Vec<String>>,
}

fn require(condition: bool, message: impl FnOnce() -> String) -> Check<()> {
    condition.then_some(()).ok_or_else(message)
}

fn require_id(field: &str, id: &str, expected: &str) -> Check<()> {
    require(id == expected, || {
        format!("{field}: expected {expected}, got {id:?}")
    })
}

fn check_references<'a>(
    field: &str,
    references: impl IntoIterator<Item = &'a String>,
    ids: &BTreeSet<&str>,
) -> Check<()> {
    for id in references {
        require(ids.contains(id.as_str()), || {
            format!("{field} refers to {id:?}, which is absent from input")
        })?;
    }
    Ok(())
}

fn check_match_strings(field: &str, strings: &[String]) -> Check<()> {
    require(
        !strings.is_empty() && strings.iter().all(|value| !value.is_empty()),
        || format!("{field} must contain one or more nonempty strings"),
    )
}

fn check_date(field: &str, value: &str) -> Check<i64> {
    resolve_absolute(value, "Asia/Tokyo")
        .map_err(|_| format!("{field}: expected a local date or date-time, got {value:?}"))
}

impl TimeBoundary {
    fn validate(&self, field: &str) -> Check<()> {
        match self {
            Self::Absolute { value } => check_date(field, value).map(|_| ()),
            Self::Relative {
                basis_memory_id, ..
            } => require(short_id(basis_memory_id, 'm'), || {
                format!("{field}.basisMemoryId: expected mN, got {basis_memory_id:?}")
            }),
            Self::Unknown {} | Self::Unbounded {} => Ok(()),
        }
    }
}

fn check_validity(field: &str, from: Option<&str>, to: Option<&str>) -> Check<()> {
    for (key, bound) in [("validFrom", from), ("validTo", to)] {
        if let Some(value) = bound
            && value != "unbounded"
        {
            check_date(&format!("{field}.{key}"), value)?;
        }
    }
    Ok(())
}

fn plan_input(input: PlanCaseInput, expect: PlanExpect) -> Check<PlanInput> {
    require(!input.memories.is_empty(), || {
        "memories must contain at least one Memory".into()
    })?;
    let mut ids = BTreeSet::new();
    for (index, Object(memory)) in input.memories.iter().enumerate() {
        require_id("memories[].id", &memory.id, &format!("m{}", index + 1))?;
        require(!memory.text.is_empty(), || {
            format!("{}.text must be nonempty", memory.id)
        })?;
        ids.insert(memory.id.as_str());
        require(
            matches!(
                (memory.continues_before, memory.continues_after),
                (None, None) | (Some(true), Some(_)) | (Some(false), Some(true))
            ),
            || {
                format!(
                    "{}: a partial Memory requires both continuation fields",
                    memory.id
                )
            },
        )?;
        if let Some(at) = &memory.observed_at {
            require(at.contains('T'), || {
                format!(
                    "{}.observedAt: expected a local date-time, got {at:?}",
                    memory.id
                )
            })?;
            check_date(&format!("{}.observedAt", memory.id), at)?;
        }
    }
    if let Some(max) = expect.max_claims {
        require(max > 0, || "expect.maxClaims must be at least 1".into())?;
        if let Some(claims) = &expect.claims {
            require(max >= claims.len(), || {
                format!(
                    "expect.maxClaims must cover all {} expected Claims",
                    claims.len()
                )
            })?;
        }
    }
    for Object(claim) in expect.claims.into_iter().flatten() {
        check_match_strings("expect.claims[].about", &claim.about)?;
        check_references(
            "expect.claims[].memoryIds",
            claim.memory_ids.iter().flatten(),
            &ids,
        )?;
        check_references(
            "expect.claims[].firstMemoryId",
            &claim.first_memory_id,
            &ids,
        )?;
        if let Some(Object(validity)) = claim.valid_time {
            for (field, boundary) in [("from", validity.from), ("to", validity.to)] {
                if let Some(Object(boundary)) = boundary {
                    let field = format!("expect.claims[].validTime.{field}");
                    boundary.validate(&field)?;
                    if let TimeBoundary::Relative {
                        basis_memory_id, ..
                    } = boundary
                    {
                        check_references(
                            &format!("{field}.basisMemoryId"),
                            [&basis_memory_id],
                            &ids,
                        )?;
                    }
                }
            }
        }
        if let Some(Some(Object(time))) = claim.occurred_time {
            let from = check_date("expect.claims[].occurredTime.from", &time.from)?;
            let to = check_date("expect.claims[].occurredTime.to", &time.to)?;
            require(from < to, || {
                "expect.claims[].occurredTime.from must be before to".into()
            })?;
            check_references(
                "expect.claims[].occurredTime.basisMemoryId",
                [&time.basis_memory_id],
                &ids,
            )?;
        }
    }
    for strings in expect.absent.into_iter().flatten() {
        check_match_strings("expect.absent[]", &strings)?;
    }
    for Object(limit) in expect.max_containing.into_iter().flatten() {
        check_match_strings("expect.maxContaining[].about", &limit.about)?;
        require(limit.max > 0, || {
            "expect.maxContaining[].max must be at least 1".into()
        })?;
    }
    let memories = input
        .memories
        .into_iter()
        .map(|Object(memory)| PlanMemory {
            id: memory.id,
            speaker: memory.speaker,
            observed_at: memory.observed_at,
            text: memory.text,
            fragment: memory.continues_before.zip(memory.continues_after).map(
                |(continues_before, continues_after)| PlanFragment {
                    continues_before,
                    continues_after,
                },
            ),
        })
        .collect();
    Ok(PlanInput { memories })
}

fn contents_input(input: ContentsCaseInput, expect: ContentsExpect) -> Check<ContentsInput> {
    require(!input.claims.is_empty(), || {
        "claims must contain at least one Claim".into()
    })?;
    let mut ids = BTreeSet::new();
    for Object(claim) in &input.claims {
        require(short_id(&claim.id, 'c'), || {
            format!("claims[].id: expected cN, got {:?}", claim.id)
        })?;
        require(ids.insert(claim.id.as_str()), || {
            format!("duplicate claims[].id {:?}", claim.id)
        })?;
        check_validity(
            &claim.id,
            claim.valid_from.as_deref(),
            claim.valid_to.as_deref(),
        )?;
    }
    let mut required_aliases = BTreeSet::new();
    for Object(entity) in expect.entities.into_iter().flatten() {
        match (&entity.name, &entity.name_is) {
            (Some(name), None) => check_match_strings("expect.entities[].name", name)?,
            (None, Some(name_is)) => check_match_strings("expect.entities[].nameIs", name_is)?,
            _ => return Err("expect.entities[] must contain exactly one of name or nameIs".into()),
        }
        for (field, values) in [
            ("expect.entities[].aliasesInclude", &entity.aliases_include),
            ("expect.entities[].aliasesExclude", &entity.aliases_exclude),
            (
                "expect.entities[].nameOrAliasesInclude",
                &entity.name_or_aliases_include,
            ),
        ] {
            if let Some(strings) = values {
                check_match_strings(field, strings)?;
            }
        }
        if entity.aliases_empty == Some(true) && entity.aliases_include.is_some() {
            return Err("expect.entities[].aliasesEmpty is true but aliasesInclude is set".into());
        }
        if expect.alias_count == Some(0) && entity.aliases_empty == Some(false) {
            return Err("expect.aliasCount is zero but aliasesEmpty is false".into());
        }
        for alias in entity.aliases_include.into_iter().flatten() {
            if entity.aliases_exclude.iter().flatten().any(|a| a == &alias) {
                return Err(format!(
                    "aliasesInclude and aliasesExclude both contain {alias:?}"
                ));
            }
            required_aliases.insert(alias);
        }
        check_references(
            "expect.entities[].claimIds",
            entity.claim_ids.iter().flatten(),
            &ids,
        )?;
        if let Some(Object(targets)) = entity.target_claim_ids {
            check_references(
                "expect.entities[].targetClaimIds.include",
                targets.include.iter().flatten(),
                &ids,
            )?;
            check_references(
                "expect.entities[].targetClaimIds.exclude",
                targets.exclude.iter().flatten(),
                &ids,
            )?;
        }
    }
    if let Some(strings) = expect.absent_aliases {
        check_match_strings("expect.absentAliases", &strings)?;
        for alias in strings {
            if required_aliases.contains(&alias) {
                return Err(format!(
                    "aliasesInclude and absentAliases both contain {alias:?}"
                ));
            }
        }
    }
    if let Some(count) = expect.alias_count {
        require(count >= required_aliases.len(), || {
            format!(
                "expect.aliasCount is {count} but aliasesInclude requires at least {} distinct aliases",
                required_aliases.len()
            )
        })?;
    }
    for strings in expect.absent_entities.into_iter().flatten() {
        check_match_strings("expect.absentEntities[]", &strings)?;
    }
    for Object(topic) in expect.topics.into_iter().flatten() {
        check_references("expect.topics[].claimIds", &topic.claim_ids, &ids)?;
    }
    let claims = input
        .claims
        .into_iter()
        .map(|Object(claim)| ContentsClaim {
            id: claim.id,
            text: claim.text,
            position: claim.position.map(|position| position.0),
            validity: ClaimValidity {
                valid_from: claim.valid_from,
                valid_to: claim.valid_to,
            },
        })
        .collect();
    Ok(ContentsInput { claims })
}

fn entity_input(input: EntityInput, expect: EntityExpect) -> Check<EntityInput> {
    require_id("source.id", &input.source.id, "e1")?;
    require(!input.candidates.is_empty(), || {
        "candidates must contain at least one profile".into()
    })?;
    let mut member_ids = BTreeSet::new();
    for (index, profile) in input.candidates.iter().enumerate() {
        require_id("candidates[].id", &profile.id, &format!("p{}", index + 1))?;
        require(!profile.members.is_empty(), || {
            format!("{}: members must not be empty", profile.id)
        })?;
        for member in &profile.members {
            require(
                short_id(&member.id, 'e') && member.id != "e1" && member_ids.insert(&member.id),
                || format!("invalid or duplicate member ID: {}", member.id),
            )?;
        }
    }
    match (expect.profile_id, expect.name) {
        (Some(profile), None) => require(
            input.candidates.iter().any(|item| item.id == profile),
            || format!("expect.profileId refers to an unknown profile: {profile}"),
        )?,
        (None, Some(names)) => {
            check_match_strings("expect.name", &names)?;
            for name in names {
                let response = serde_json::json!({"profileId":null,"name":name}).to_string();
                require(
                    super::super::entity::accepts_response(&input, &response),
                    || format!("expect.name is absent from the source or invalid: {name:?}"),
                )?;
            }
        }
        (None, None) => {}
        (Some(_), Some(_)) => return Err("expect.name requires a new profile".into()),
    }
    Ok(input)
}

pub(super) enum CaseInput {
    Plan(PlanInput),
    Contents(ContentsInput),
    Entity(EntityInput),
}

impl CaseInput {
    fn value(&self) -> serde_json::Result<Value> {
        match self {
            Self::Plan(input) => serde_json::to_value(input),
            Self::Contents(input) => serde_json::to_value(input),
            Self::Entity(input) => serde_json::to_value(input),
        }
    }
    fn markdown(&self) -> String {
        match self {
            Self::Plan(input) => input.markdown(),
            Self::Contents(input) => input.markdown(),
            Self::Entity(input) => input.markdown(),
        }
    }
}

impl Case {
    pub(super) fn label(&self) -> String {
        format!("{} (variant {:?})", self.id, self.variant.as_deref())
    }

    fn check_metadata(&self, file_stage: Option<Stage>) -> Check<()> {
        let prefix = file_prefix(file_stage);
        require(item_prefix(&self.id) == Some(prefix), || {
            format!("id must have the form {prefix}-NN")
        })?;
        if let Some(file_stage) = file_stage {
            require(self.stage == file_stage, || {
                format!("stage must be {prefix}")
            })?;
        } else {
            require(self.variant.as_deref() == Some(self.stage.as_str()), || {
                format!("common variant must equal stage {}", self.stage.as_str())
            })?;
        }
        if let Some(variant) = &self.variant {
            require(
                !variant.is_empty()
                    && variant.bytes().all(|byte| {
                        byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'
                    }),
                || "variant must contain only ASCII lowercase letters, digits, or hyphens".into(),
            )?;
        }
        require(!self.description.trim().is_empty(), || {
            "description must not be blank".into()
        })?;
        require(!self.review.0.critical.is_empty(), || {
            "review.critical must contain at least one entry".into()
        })
    }

    fn convert<I, E, T>(&self, convert: fn(I, E) -> Check<T>) -> Check<T>
    where
        I: for<'de> Deserialize<'de>,
        E: for<'de> Deserialize<'de>,
    {
        let Object(input) =
            Object::deserialize(&self.input).map_err(|error| format!("input: {error}"))?;
        let Object(expect) =
            Object::deserialize(&self.expect).map_err(|error| format!("expect: {error}"))?;
        convert(input, expect)
    }

    fn request(&self) -> Check<LlmRequest> {
        self.prepare().map(|(_, request)| request)
    }

    pub(super) fn prepare(&self) -> Check<(CaseInput, LlmRequest)> {
        self.build_request()
            .map_err(|error| format!("{}: {error}", self.label()))
    }

    fn build_request(&self) -> Check<(CaseInput, LlmRequest)> {
        let input = match self.stage {
            Stage::Plan => CaseInput::Plan(self.convert(plan_input)?),
            Stage::Contents => CaseInput::Contents(self.convert(contents_input)?),
            Stage::Entity => CaseInput::Entity(self.convert(entity_input)?),
        };
        let value = input.value().map_err(|error| error.to_string())?;
        if self.input != value {
            let path = first_difference(&self.input, &value, "input".to_owned())
                .unwrap_or_else(|| "input".to_owned());
            return Err(format!("{path} differs from core serialization"));
        }
        let prompt = prompt::for_stage(self.stage);
        let request = LlmRequest {
            stage: self.stage,
            input_limit_bytes: largest_input_limit_bytes(self.stage),
            instructions: prompt.instructions,
            input: input.markdown(),
            response_schema: prompt.response_schema,
        };
        Ok((input, request))
    }
}

fn first_difference(actual: &Value, expected: &Value, path: String) -> Option<String> {
    match (actual, expected) {
        (Value::Object(actual), Value::Object(expected)) => {
            for (key, expected_value) in expected {
                let field = format!("{path}.{key}");
                let Some(actual_value) = actual.get(key) else {
                    return Some(format!("{field} (missing)"));
                };
                if let Some(diff) = first_difference(actual_value, expected_value, field) {
                    return Some(diff);
                }
            }
            actual
                .keys()
                .find(|key| !expected.contains_key(*key))
                .map(|key| format!("{path}.{key} (unexpected)"))
        }
        (Value::Array(actual), Value::Array(expected)) if actual.len() == expected.len() => actual
            .iter()
            .zip(expected)
            .enumerate()
            .find_map(|(index, (actual, expected))| {
                first_difference(actual, expected, format!("{path}[{index}]"))
            }),
        _ => (actual != expected).then_some(path),
    }
}

pub(super) fn request_size_bytes(request: &LlmRequest) -> usize {
    request.instructions.len() + request.input.len() + request.response_schema.len()
}

fn largest_input_limit_bytes(stage: Stage) -> u32 {
    MODELS
        .into_iter()
        .map(|model| model.input_limit_bytes(stage))
        .max()
        .expect("at least one generation model")
}

fn check_size(label: &str, stage: Stage, request: &LlmRequest) -> Check<()> {
    let bytes = request_size_bytes(request);
    let largest_limit = largest_input_limit_bytes(stage) as usize;
    require(bytes <= largest_limit, || {
        format!("{label}: request is {bytes} UTF-8 bytes, largest model limit is {largest_limit}")
    })
}

fn item_prefix(id: &str) -> Option<&str> {
    let (prefix, number) = id.split_once('-')?;
    (number.len() == 2
        && number.bytes().all(|byte| byte.is_ascii_digit())
        && (prefix == "common" || Stage::from_stored(prefix).is_some()))
    .then_some(prefix)
}

fn file_prefix(stage: Option<Stage>) -> &'static str {
    stage.map_or("common", Stage::as_str)
}

pub(super) fn load_cases(stage: Option<Stage>, text: &str) -> Check<Vec<Case>> {
    let prefix = file_prefix(stage);
    let Object(file): Object<CaseFile> =
        serde_json::from_str(text).map_err(|error| format!("{prefix}.json: {error}"))?;
    require(file.version == 1, || {
        format!("{prefix}.json: expected version 1, got {}", file.version)
    })?;
    file.cases
        .into_iter()
        .enumerate()
        .map(|(index, raw)| {
            let Object(case) = Object::deserialize(&raw).map_err(|error| {
                let id = raw.get("id").map_or("<missing>".into(), Value::to_string);
                let variant = raw
                    .get("variant")
                    .map_or("<missing>".into(), Value::to_string);
                format!("{prefix}.json cases[{index}] id {id} (variant {variant}): {error}")
            })?;
            Ok(case)
        })
        .collect()
}

pub(super) fn all_cases() -> Check<Vec<Case>> {
    let mut cases = Vec::new();
    for (stage, text) in FILES {
        for case in load_cases(stage, text)? {
            case.check_metadata(stage)
                .map_err(|error| format!("{}: {error}", case.label()))?;
            cases.push(case);
        }
    }
    Ok(cases)
}

fn validate_files(files: &[(Option<Stage>, &str)]) -> Check<()> {
    let mut item_variants = BTreeMap::<String, BTreeSet<Option<String>>>::new();
    for &(stage, text) in files {
        for case in load_cases(stage, text)? {
            let label = case.label();
            let prefix = file_prefix(stage);
            case.check_metadata(stage)
                .map_err(|error| format!("{prefix}.json {label}: {error}"))?;
            let variants = item_variants.entry(case.id.clone()).or_default();
            require(variants.insert(case.variant.clone()), || {
                format!("{prefix}.json {label}: duplicate id and variant")
            })?;
            check_size(&label, case.stage, &case.request()?)?;
        }
    }
    for (id, variants) in item_variants {
        if item_prefix(&id) != Some("common") {
            require(variants.contains(&None) == (variants.len() == 1), || {
                format!(
                    "{id} (variants {variants:?}): use null for a single case and names for multiple cases"
                )
            })?;
        }
    }
    Ok(())
}

fn listed_ids(markdown: &str) -> BTreeSet<&str> {
    markdown
        .lines()
        .filter_map(|line| {
            let cell = line.strip_prefix("| ")?.split_once('|')?.0.trim();
            let id = cell.strip_suffix("◇").unwrap_or(cell).trim_end();
            item_prefix(id).map(|_| id)
        })
        .collect()
}

#[test]
fn every_listed_item_has_an_input() {
    let listed = listed_ids(ITEM_LIST);
    let mut actual = BTreeSet::new();
    for (stage, text) in FILES {
        let cases = load_cases(stage, text).unwrap_or_else(|error| panic!("{error}"));
        actual.extend(cases.into_iter().map(|case| case.id));
    }
    let actual: BTreeSet<&str> = actual.iter().map(String::as_str).collect();
    let missing = listed.difference(&actual).copied().collect::<Vec<_>>();
    let unlisted = actual.difference(&listed).copied().collect::<Vec<_>>();
    assert!(
        missing.is_empty() && unlisted.is_empty(),
        "{} items without inputs: {missing:?}; {} inputs with unlisted IDs: {unlisted:?}",
        missing.len(),
        unlisted.len()
    );
}

#[test]
fn prompt_case_files_are_valid() {
    validate_files(&FILES).unwrap_or_else(|error| panic!("{error}"));
}

const PLAN_CASE: &str = r#"{
    "id": "plan-01", "variant": null, "stage": "plan",
    "description": "発言から予定を抽出する。",
    "review": {"critical": ["予定を保持する"], "tolerated": []},
    "input": {"memories": [
        {"id":"m1", "speaker":null, "observedAt":null, "text":"青岬に行く。"},
        {"id":"m2", "speaker":"user", "observedAt":"2032-06-10T09:00:00",
         "text":"明日の予定。", "continuesBefore":false,"continuesAfter":true}
    ]},
    "expect": {
        "claims":[{
            "about":["青岬"], "memoryIds":["m1","m2"], "firstMemoryId":"m1",
            "position":null, "validTime":{"from":{"kind":"relative","basisMemoryId":"m2","offsetDays":1}},
            "occurredTime":null
        }],
        "absent":[["黄岬"]],
        "maxContaining":[{"about":["青岬","金曜"],"max":1}],
        "maxClaims":1
    }
}"#;

const CONTENTS_CASE: &str = r#"{
    "id": "contents-01", "variant": null, "stage": "contents",
    "description": "対象と関連する主張をまとめる。",
    "review": {"critical": ["対象を特定する"], "tolerated": []},
    "input": {"claims": [
        {"id":"c3", "text":"北星を承認した。", "position":"approved",
         "validFrom":"2032-06-10","validTo":"unbounded"},
        {"id":"c8", "text":"南星を調べる。", "position":null,
         "validFrom":null,"validTo":"2032-06-17"}
    ]},
    "expect": {
        "entities":[{"name":["北星"],"claimIds":["c3"],
        "targetClaimIds":{"include":["c3"],"exclude":["c8"]}}],
        "absentEntities":[["855組"]],
        "topics":[{"claimIds":["c3"],"category":"episodic"}]
    }
}"#;

const ENTITY_CASE: &str = r#"{
    "id": "entity-01", "variant": null, "stage": "entity",
    "description": "同名の対象を比較する。",
    "review": {"critical": ["根拠を使う"], "tolerated": []},
    "input": {
        "source": {"id":"e1","name":"北星","description":null,"contextTexts":[]},
        "candidates": [{"id":"p1","name":"北星","members":[{"id":"e2","name":"北星","description":"装置","contextTexts":["導入予定。"]}]}]
    },
    "expect": {"profileId":null,"name":["北星"]}
}"#;

fn fixture_file(cases: &str) -> String {
    format!(r#"{{"version":1,"cases":[{cases}]}}"#)
}

fn replace_fixture(text: &str, before: &str, after: &str) -> String {
    assert!(text.contains(before), "fixture does not contain {before:?}");
    text.replacen(before, after, 1)
}

fn check_fixture(
    stage: Stage,
    text: &str,
    markdown_contains: &str,
    invalid: &[(&str, &str, &str)],
) {
    let file = fixture_file(text);
    let cases = load_cases(Some(stage), &file).unwrap_or_else(|error| panic!("{error}"));
    let case = &cases[0];
    let request = case.request().unwrap_or_else(|error| panic!("{error}"));
    assert!(
        request.input.contains(markdown_contains),
        "{}: {}",
        case.label(),
        request.input
    );
    check_size(&case.label(), case.stage, &request).unwrap_or_else(|error| panic!("{error}"));
    for &(before, after, expected) in invalid {
        let invalid = fixture_file(&replace_fixture(text, before, after));
        let error =
            validate_files(&[(Some(stage), &invalid)]).expect_err("invalid case was accepted");
        assert!(
            error.contains(&case.label()) && error.contains(expected),
            "expected {} and {expected:?}, got {error}",
            case.label()
        );
    }
}

#[test]
fn plan_case_shape_and_references() {
    check_fixture(
        Stage::Plan,
        PLAN_CASE,
        "青岬に行く。",
        &[
            (
                r#"[
        {"id":"m1", "speaker":null, "observedAt":null, "text":"青岬に行く。"},
        {"id":"m2", "speaker":"user", "observedAt":"2032-06-10T09:00:00",
         "text":"明日の予定。", "continuesBefore":false,"continuesAfter":true}
    ]"#,
                "[]",
                "memories must contain at least one Memory",
            ),
            ("青岬に行く。", "", "m1.text must be nonempty"),
            (
                r#""speaker":null,"#,
                "",
                "input.memories[0].speaker (missing)",
            ),
            (
                r#""observedAt":null,"#,
                "",
                "input.memories[0].observedAt (missing)",
            ),
            (
                r#""continuesBefore":false"#,
                r#""continuesBefore":"false""#,
                "expected a boolean",
            ),
            (
                r#""continuesBefore":false"#,
                r#""continuesBefore":false,"extra":true"#,
                "unknown field",
            ),
            (r#""m2", "speaker""#, r#""m3", "speaker""#, "expected m2"),
            (
                "2032-06-10T09:00:00",
                "2032-06-10",
                "expected a local date-time",
            ),
            (
                r#""about":["青岬"]"#,
                r#""about":[""]"#,
                "expect.claims[].about",
            ),
            (
                r#""absent":[["黄岬"]]"#,
                r#""absent":[[""]]"#,
                "expect.absent[]",
            ),
            (r#"["青岬","金曜"]"#, "[]", "expect.maxContaining[].about"),
            (
                r#"["青岬","金曜"]"#,
                r#"["青岬",""]"#,
                "expect.maxContaining[].about",
            ),
            (r#""max":1"#, r#""max":0"#, "expect.maxContaining[].max"),
            (r#""max":1"#, r#""max":1,"extra":1"#, "unknown field"),
            (
                r#""maxClaims":1"#,
                r#""maxClaims":0"#,
                "expect.maxClaims must be at least 1",
            ),
            (
                r#""claims":[{"#,
                r#""claims":[{"about":["金曜"]},{"#,
                "expect.maxClaims must cover all 2 expected Claims",
            ),
            (
                r#""memoryIds":["m1","m2"]"#,
                r#""memoryIds":["m3"]"#,
                "memoryIds refers",
            ),
            (
                r#""firstMemoryId":"m1""#,
                r#""firstMemoryId":"m3""#,
                "firstMemoryId refers",
            ),
            (
                r#""basisMemoryId":"m2""#,
                r#""basisMemoryId":"m3""#,
                "validTime.from.basisMemoryId refers",
            ),
            (
                r#""occurredTime":null"#,
                r#""occurredTime":{"from":"2032-06-10","to":"2032-06-11","basisMemoryId":"m3"}"#,
                "occurredTime.basisMemoryId refers",
            ),
            (
                r#""occurredTime":null"#,
                r#""occurredTime":{"from":"2032-06-10","to":"2032-06-10T00:00:00","basisMemoryId":"m1"}"#,
                "occurredTime.from must be before to",
            ),
        ],
    );
}

#[test]
fn contents_case_shape_and_references() {
    check_fixture(
        Stage::Contents,
        CONTENTS_CASE,
        "北星を承認した。",
        &[
            (
                r#""position":null,"#,
                "",
                "input.claims[1].position (missing)",
            ),
            ("approved", "certified", "invalid position"),
            (
                "2032-06-10",
                "2032-06-31",
                "expected a local date or date-time",
            ),
            (
                r#""validFrom":null,"#,
                "",
                "input.claims[1].validFrom (missing)",
            ),
            (
                r#""validFrom":null"#,
                r#""validFrom":["unknown"]"#,
                "expected a string",
            ),
            (r#""id":"c8""#, r#""id":"c3""#, "duplicate claims[].id"),
            (r#""id":"c3""#, r#""id":"c03""#, "expected cN"),
            (
                r#""name":["北星"]"#,
                r#""name":[""]"#,
                "expect.entities[].name",
            ),
            (
                r#""name":["北星"]"#,
                r#""name":["北星"],"aliasesInclude":[] "#,
                "expect.entities[].aliasesInclude",
            ),
            (
                r#""name":["北星"]"#,
                r#""name":["北星"],"nameOrAliasesInclude":[""]"#,
                "expect.entities[].nameOrAliasesInclude",
            ),
            (r#"["855組"]"#, "[]", "expect.absentEntities[]"),
            (r#"["855組"]"#, r#"[""]"#, "expect.absentEntities[]"),
            (
                r#""claimIds":["c3"]"#,
                r#""claimIds":["c9"]"#,
                "entities[].claimIds refers",
            ),
            (
                r#""include":["c3"]"#,
                r#""include":["c9"]"#,
                "targetClaimIds.include refers",
            ),
            (
                r#""exclude":["c8"]"#,
                r#""exclude":["c9"]"#,
                "targetClaimIds.exclude refers",
            ),
            (
                r#""topics":[{"claimIds":["c3"]"#,
                r#""topics":[{"claimIds":["c9"]"#,
                "topics[].claimIds refers",
            ),
        ],
    );

    let empty = r#"{
        "id":"contents-01", "variant":null, "stage":"contents", "description":"空の入力。",
        "input":{"claims":[]}, "expect":{},
        "review":{"critical":["空の入力を拒否"],"tolerated":[]}
    }"#;
    let error = validate_files(&[(Some(Stage::Contents), &fixture_file(empty))])
        .expect_err("empty claims were accepted");
    assert!(
        error.contains("claims must contain at least one Claim"),
        "{error}"
    );
}

#[test]
fn contents_alias_expectations_must_be_consistent() {
    let fixture = replace_fixture(
        CONTENTS_CASE,
        r#""entities":[{"name":["北星"]"#,
        r#""aliasCount":1,"entities":[{"name":["北星"],"aliasesInclude":["K2"]"#,
    );
    check_fixture(
        Stage::Contents,
        &fixture,
        "北星を承認した。",
        &[
            (
                r#""aliasesInclude":["K2"]"#,
                r#""aliasesEmpty":true,"aliasesInclude":["K2"]"#,
                "aliasesEmpty is true but aliasesInclude is set",
            ),
            (
                r#""aliasesInclude":["K2"]"#,
                r#""aliasesInclude":["K2"],"aliasesExclude":["K2"]"#,
                "aliasesInclude and aliasesExclude",
            ),
            (
                r#""aliasCount":1"#,
                r#""absentAliases":["K2"]"#,
                "aliasesInclude and absentAliases",
            ),
            (
                r#""aliasCount":1"#,
                r#""aliasCount":0"#,
                "aliasCount is 0 but aliasesInclude requires at least 1",
            ),
            (
                r#""aliasesInclude":["K2"]"#,
                r#""aliasesInclude":["K2","K3"]"#,
                "aliasCount is 1 but aliasesInclude requires at least 2",
            ),
            (
                r#""aliasCount":1,"entities":[{"name":["北星"],"aliasesInclude":["K2"]"#,
                r#""aliasCount":0,"entities":[{"name":["北星"],"aliasesEmpty":false"#,
                "aliasCount is zero but aliasesEmpty is false",
            ),
        ],
    );
}

#[test]
fn contents_entity_name_is_case_shape() {
    let fixture = replace_fixture(
        CONTENTS_CASE,
        r#""name":["北星"]"#,
        r#""nameIs":["北星","北星K2"]"#,
    );
    check_fixture(
        Stage::Contents,
        &fixture,
        "北星を承認した。",
        &[
            (
                r#""nameIs":["北星","北星K2"]"#,
                r#""name":["北星"],"nameIs":["北星"]"#,
                "expect.entities[] must contain exactly one of name or nameIs",
            ),
            (
                r#""nameIs":["北星","北星K2"],"#,
                "",
                "expect.entities[] must contain exactly one of name or nameIs",
            ),
            (
                r#""nameIs":["北星","北星K2"]"#,
                r#""nameIs":[]"#,
                "expect.entities[].nameIs must contain one or more nonempty strings",
            ),
            (
                r#""nameIs":["北星","北星K2"]"#,
                r#""nameIs":["北星",""]"#,
                "expect.entities[].nameIs must contain one or more nonempty strings",
            ),
        ],
    );
}

#[test]
fn entity_case_shape_and_references() {
    check_fixture(
        Stage::Entity,
        ENTITY_CASE,
        "導入予定。",
        &[
            (
                r#""description":null,"#,
                "",
                "input.source.description (missing)",
            ),
            (r#""id":"e1""#, r#""id":"e3""#, "source.id: expected e1"),
            (
                r#""id":"p1""#,
                r#""id":"p2""#,
                "candidates[].id: expected p1",
            ),
            (
                r#""id":"e2""#,
                r#""id":"e1""#,
                "invalid or duplicate member ID",
            ),
            (
                r#""profileId":null,"name":["北星"]"#,
                r#""profileId":"p2""#,
                "expect.profileId refers",
            ),
            (
                r#""profileId":null,"name":["北星"]"#,
                r#""profileId":"p1","name":["北星"]"#,
                "expect.name requires",
            ),
            (
                r#""name":["北星"]"#,
                r#""name":["導入予定"]"#,
                "expect.name is absent",
            ),
        ],
    );
}

#[test]
fn case_file_metadata_rules() {
    let common_plan = PLAN_CASE
        .replace("plan-01", "common-01")
        .replace(r#""variant": null"#, r#""variant": "plan""#);
    let common_entity = ENTITY_CASE
        .replace("entity-01", "common-01")
        .replace(r#""variant": null"#, r#""variant": "entity""#);
    let good = fixture_file(&format!("{common_plan},{common_entity}"));
    validate_files(&[(None, &good)]).unwrap_or_else(|error| panic!("{error}"));

    let invalid = [
        (
            None,
            fixture_file(&format!("{common_plan},{common_plan}")),
            "duplicate id and variant",
        ),
        (
            None,
            fixture_file(&common_plan.replace(r#""variant": "plan""#, r#""variant": "entity""#)),
            "common variant must equal stage plan",
        ),
        (
            Some(Stage::Entity),
            fixture_file(PLAN_CASE),
            "id must have the form entity-NN",
        ),
        (
            Some(Stage::Plan),
            fixture_file(&PLAN_CASE.replace(r#""stage": "plan""#, r#""stage": "entity""#)),
            "stage must be plan",
        ),
        (
            Some(Stage::Plan),
            fixture_file(&PLAN_CASE.replace(r#""variant": null"#, r#""variant": "A""#)),
            "variant must contain only ASCII lowercase letters",
        ),
        (
            Some(Stage::Plan),
            fixture_file(&PLAN_CASE.replace(r#""variant": null"#, r#""variant": "extra""#)),
            "use null for a single case",
        ),
        (
            Some(Stage::Plan),
            fixture_file(&PLAN_CASE.replace(r#""variant": null, "#, "")),
            "missing field `variant`",
        ),
        (
            Some(Stage::Plan),
            fixture_file(&PLAN_CASE.replace("発言から予定を抽出する。", " ")),
            "description must not be blank",
        ),
        (
            Some(Stage::Plan),
            fixture_file(&PLAN_CASE.replace(r#"["予定を保持する"]"#, "[]")),
            "review.critical",
        ),
        (
            Some(Stage::Plan),
            fixture_file(
                &PLAN_CASE.replace(r#""tolerated": []"#, r#""tolerated": [], "notes": []"#),
            ),
            "unknown field",
        ),
        (
            Some(Stage::Plan),
            r#"{"version":2,"cases":[]}"#.to_owned(),
            "expected version 1",
        ),
    ];
    for (stage, text, expected) in invalid {
        let error =
            validate_files(&[(stage, &text)]).expect_err("invalid case metadata was accepted");
        assert!(
            error.contains(expected),
            "expected {expected:?}, got {error}"
        );
    }
}

#[test]
fn request_size_counts_all_three_fields_in_utf8_bytes() {
    let cases = load_cases(Some(Stage::Plan), &fixture_file(PLAN_CASE))
        .unwrap_or_else(|error| panic!("{error}"));
    let case = &cases[0];
    let mut request = case.request().unwrap_or_else(|error| panic!("{error}"));
    let largest_limit = largest_input_limit_bytes(case.stage) as usize;
    let remaining = largest_limit
        - request.instructions.len()
        - request.response_schema.len()
        - request.input.len();
    request.input.push_str(&"あ".repeat(remaining / "あ".len()));
    request.input.push_str(&" ".repeat(remaining % "あ".len()));
    check_size(&case.label(), case.stage, &request).unwrap_or_else(|error| panic!("{error}"));
    request.input.push('あ');
    let error =
        check_size(&case.label(), case.stage, &request).expect_err("oversize request was accepted");
    assert!(
        error.contains(&case.label()) && error.contains("UTF-8 bytes"),
        "{error}"
    );
}
