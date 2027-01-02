//! Runs the bundled prompt cases and records their mechanical checks.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::env;
use std::error::Error;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::Instant;

use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api::{ApiErrorKind, ApiKey, GenerationModel, Generator, HttpGenerator, TokenUsage};
use crate::db::Writer;
use crate::hash::sha256;
use crate::testing::TestDb;
use crate::{Cancel, LlmRequest, Stage};

use super::super::{contents, entity, offset_days, plan, prompt};
use super::prompt_cases::{Case, CaseInput, MODELS, all_cases, request_size_bytes};

type EvalResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

#[derive(Debug, Serialize)]
struct ExpectCheck {
    field: String,
    expected: Value,
    passed: bool,
    reason: Option<String>,
}

impl ExpectCheck {
    fn new(field: impl Into<String>, expected: &Value, reason: Option<String>) -> Self {
        Self {
            field: field.into(),
            expected: expected.clone(),
            passed: reason.is_none(),
            reason,
        }
    }
}

fn array(value: &Value) -> &[Value] {
    value.as_array().expect("validated JSON array")
}

fn includes_text(text: &Value, fragments: &Value) -> bool {
    let text = text.as_str().expect("validated response string");
    array(fragments)
        .iter()
        .all(|fragment| text.contains(fragment.as_str().expect("validated case string")))
}

fn mismatch(field: &str, expected: &Value, actual: &Value) -> Option<String> {
    (actual != expected).then(|| format!("{field}: expected {expected}, got {actual}"))
}

fn validity_mismatch(field: &str, expected: &Value, actual: &Value) -> Option<String> {
    if actual["kind"] == "relative"
        && let Some(days) = actual.get("offsetDays")
        && let Ok(days) = offset_days(days)
    {
        let mut normalized = actual.clone();
        normalized["offsetDays"] = json!(days);
        return mismatch(field, expected, &normalized);
    }
    mismatch(field, expected, actual)
}

fn missing_ids(field: &str, expected: &Value, actual: &Value) -> Option<String> {
    let actual = array(actual);
    let missing: Vec<_> = array(expected)
        .iter()
        .filter(|id| !actual.contains(id))
        .collect();
    (!missing.is_empty()).then(|| format!("{field}: missing IDs {}", json!(missing)))
}

// All requested conditions must hold on the same row. If none matches, show
// the mismatches on the closest candidate, identified by its response-local ID.
fn match_rows<'a>(
    rows: impl Iterator<Item = &'a Value>,
    missing: &str,
    differences: impl Fn(&Value) -> Vec<String>,
) -> Option<String> {
    let mut closest: Option<(&Value, Vec<String>)> = None;
    for row in rows {
        let differences = differences(row);
        if differences.is_empty() {
            return None;
        }
        if closest
            .as_ref()
            .is_none_or(|(_, best)| differences.len() < best.len())
        {
            closest = Some((row, differences));
        }
    }
    Some(closest.map_or_else(
        || missing.to_owned(),
        |(row, differences)| format!("{}: {}", row["id"], differences.join("; ")),
    ))
}

fn claim_differences(requirement: &Value, claim: &Value) -> Vec<String> {
    let mut differences = Vec::new();
    if let Some(ids) = requirement.get("memoryIds") {
        differences.extend(missing_ids("memoryIds", ids, &claim["memoryIds"]));
    }
    if let Some(first) = requirement.get("firstMemoryId") {
        differences.extend(mismatch("firstMemoryId", first, &claim["memoryIds"][0]));
    }
    for field in ["position", "occurredTime"] {
        if let Some(value) = requirement.get(field) {
            differences.extend(mismatch(field, value, &claim[field]));
        }
    }
    for (side, field) in [("from", "validTime.from"), ("to", "validTime.to")] {
        if let Some(bound) = requirement["validTime"].get(side) {
            differences.extend(validity_mismatch(field, bound, &claim["validTime"][side]));
        }
    }
    differences
}

// Follow an augmenting path by moving an assigned requirement to another Claim.
fn assign_claim(
    requirement: usize,
    candidates: &[Vec<usize>],
    assigned_to: &mut [Option<usize>],
    visited: &mut [bool],
) -> bool {
    for &claim in &candidates[requirement] {
        if visited[claim] {
            continue;
        }
        visited[claim] = true;
        if assigned_to[claim]
            .is_none_or(|other| assign_claim(other, candidates, assigned_to, visited))
        {
            assigned_to[claim] = Some(requirement);
            return true;
        }
    }
    false
}

fn plan_checks(expected: &Value, response: &Value, checks: &mut Vec<ExpectCheck>) {
    let claims = array(&response["claims"]);
    if let Some(required) = expected.get("claims") {
        if array(required).is_empty() {
            let reason =
                (!claims.is_empty()).then(|| format!("expected zero Claims, got {}", claims.len()));
            checks.push(ExpectCheck::new("claims", required, reason));
        }
        let required = array(required);
        let candidates: Vec<Vec<usize>> = required
            .iter()
            .map(|requirement| {
                claims
                    .iter()
                    .enumerate()
                    .filter(|(_, claim)| {
                        includes_text(&claim["text"], &requirement["about"])
                            && claim_differences(requirement, claim).is_empty()
                    })
                    .map(|(index, _)| index)
                    .collect()
            })
            .collect();
        let mut assigned_to = vec![None; claims.len()];
        let mut visited = vec![false; claims.len()];
        for (index, requirement) in required.iter().enumerate() {
            visited.fill(false);
            let reason = if candidates[index].is_empty() {
                match_rows(
                    claims
                        .iter()
                        .filter(|claim| includes_text(&claim["text"], &requirement["about"])),
                    "no Claim text contains all the about strings",
                    |claim| claim_differences(requirement, claim),
                )
            } else if assign_claim(index, &candidates, &mut assigned_to, &mut visited) {
                None
            } else {
                let ids: Vec<_> = candidates[index]
                    .iter()
                    .map(|&claim| &claims[claim]["id"])
                    .collect();
                Some(format!(
                    "matching Claims already assigned to other requirements: {}",
                    json!(ids)
                ))
            };
            checks.push(ExpectCheck::new(
                format!("claims[{index}]"),
                requirement,
                reason,
            ));
        }
    }
    if let Some(absent) = expected.get("absent") {
        for (index, terms) in array(absent).iter().enumerate() {
            let reason = claims
                .iter()
                .find(|claim| includes_text(&claim["text"], terms))
                .map(|claim| format!("Claim {} contains all the forbidden strings", claim["id"]));
            checks.push(ExpectCheck::new(format!("absent[{index}]"), terms, reason));
        }
    }
    if let Some(limits) = expected.get("maxContaining") {
        for (index, limit) in array(limits).iter().enumerate() {
            let ids: Vec<_> = claims
                .iter()
                .filter(|claim| includes_text(&claim["text"], &limit["about"]))
                .map(|claim| &claim["id"])
                .collect();
            let count = ids.len();
            let max = limit["max"].as_u64().expect("validated Claim limit");
            let reason = (count as u64 > max)
                .then(|| format!("{count} matching Claims exceed limit {max}: {}", json!(ids)));
            checks.push(ExpectCheck::new(
                format!("maxContaining[{index}]"),
                limit,
                reason,
            ));
        }
    }
    if let Some(limit) = expected.get("maxClaims") {
        let count = claims.len();
        let max = limit.as_u64().expect("validated Claim limit");
        let reason = (count as u64 > max).then(|| {
            let ids: Vec<_> = claims.iter().map(|claim| &claim["id"]).collect();
            format!("{count} Claims exceed limit {max}: {}", json!(ids))
        });
        checks.push(ExpectCheck::new("maxClaims", limit, reason));
    }
}

fn contents_checks(expected: &Value, response: &Value, checks: &mut Vec<ExpectCheck>) {
    let entities = array(&response["entities"]);
    let topics = array(&response["topics"]);
    if let Some(required) = expected.get("entities") {
        for (index, requirement) in array(required).iter().enumerate() {
            let exact_names = requirement.get("nameIs").map(array);
            let missing = if exact_names.is_some() {
                "no Entity name equals any nameIs string"
            } else {
                "no Entity name contains all the name strings"
            };
            let reason = match_rows(
                entities.iter().filter(|entity| {
                    let name = &entity["name"];
                    match exact_names {
                        Some(names) => names.contains(name),
                        None => includes_text(name, &requirement["name"]),
                    }
                }),
                missing,
                |entity| {
                    let mut differences = Vec::new();
                    if let Some(ids) = requirement.get("claimIds") {
                        differences.extend(missing_ids("claimIds", ids, &entity["claimIds"]));
                    }
                    let aliases = array(&entity["aliases"]);
                    for field in ["aliasesInclude", "aliasesExclude", "nameOrAliasesInclude"] {
                        if let Some(values) = requirement.get(field) {
                            for value in array(values) {
                                let present = aliases.contains(value)
                                    || (field == "nameOrAliasesInclude"
                                        && entity["name"] == *value);
                                if present == (field == "aliasesExclude") {
                                    let issue = if present { "forbidden" } else { "missing" };
                                    differences.push(format!("{field}: {issue} {value}"));
                                }
                            }
                        }
                    }
                    if let Some(empty) = requirement.get("aliasesEmpty") {
                        differences.extend(mismatch(
                            "aliasesEmpty",
                            empty,
                            &json!(aliases.is_empty()),
                        ));
                    }
                    let targets = &entity["targetClaimIds"];
                    if let Some(ids) = requirement["targetClaimIds"].get("include") {
                        differences.extend(missing_ids("targetClaimIds.include", ids, targets));
                    }
                    if let Some(ids) = requirement["targetClaimIds"].get("exclude") {
                        let present: Vec<_> = array(ids)
                            .iter()
                            .filter(|id| array(targets).contains(id))
                            .collect();
                        if !present.is_empty() {
                            differences.push(format!(
                                "targetClaimIds.exclude: contains forbidden IDs {}",
                                json!(present)
                            ));
                        }
                    }
                    differences
                },
            );
            checks.push(ExpectCheck::new(
                format!("entities[{index}]"),
                requirement,
                reason,
            ));
        }
    }
    if let Some(count) = expected.get("aliasCount") {
        let actual: usize = entities.iter().map(|e| array(&e["aliases"]).len()).sum();
        checks.push(ExpectCheck::new(
            "aliasCount",
            count,
            mismatch("aliasCount", count, &json!(actual)),
        ));
    }
    if let Some(absent) = expected.get("absentAliases") {
        for (index, alias) in array(absent).iter().enumerate() {
            let reason = entities
                .iter()
                .find(|e| array(&e["aliases"]).contains(alias))
                .map(|e| format!("Entity {} has forbidden alias {alias}", e["id"]));
            checks.push(ExpectCheck::new(
                format!("absentAliases[{index}]"),
                alias,
                reason,
            ));
        }
    }
    if let Some(absent) = expected.get("absentEntities") {
        for (index, terms) in array(absent).iter().enumerate() {
            let reason = entities
                .iter()
                .find(|entity| includes_text(&entity["name"], terms))
                .map(|entity| {
                    format!(
                        "Entity {} name {} contains all the forbidden strings",
                        entity["id"], entity["name"]
                    )
                });
            checks.push(ExpectCheck::new(
                format!("absentEntities[{index}]"),
                terms,
                reason,
            ));
        }
    }
    if let Some(required) = expected.get("topics") {
        for (index, requirement) in array(required).iter().enumerate() {
            let reason = match_rows(topics.iter(), "no Topics were returned", |topic| {
                let mut differences = Vec::new();
                differences.extend(missing_ids(
                    "claimIds",
                    &requirement["claimIds"],
                    &topic["claimIds"],
                ));
                if let Some(category) = requirement.get("category") {
                    differences.extend(mismatch("category", category, &topic["category"]));
                }
                differences
            });
            checks.push(ExpectCheck::new(
                format!("topics[{index}]"),
                requirement,
                reason,
            ));
        }
    }
}

fn check_expectations(
    stage: Stage,
    expected: &Value,
    response: &Value,
    _input: &Value,
) -> Vec<ExpectCheck> {
    let mut checks = Vec::new();
    match stage {
        Stage::Plan => plan_checks(expected, response, &mut checks),
        Stage::Contents => contents_checks(expected, response, &mut checks),
        Stage::Entity => {
            if let Some(profile) = expected.get("profileId") {
                checks.push(ExpectCheck::new(
                    "profileId",
                    profile,
                    mismatch("profileId", profile, &response["profileId"]),
                ));
            }
            if let Some(names) = expected.get("name") {
                let actual = &response["name"];
                let reason = (!array(names).contains(actual))
                    .then(|| format!("name: {actual} is not among {names}"));
                checks.push(ExpectCheck::new("name", names, reason));
            }
        }
    }
    checks
}

fn accepts_response(writer: &Writer<'_>, input: &CaseInput, response: &str) -> crate::Result<bool> {
    match input {
        CaseInput::Plan(input) => plan::accepts_response(writer, input, response),
        CaseInput::Contents(input) => contents::accepts_response(writer, input, response),
        CaseInput::Entity(input) => Ok(entity::accepts_response(input, response)),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    List,
    Record,
}

struct Settings {
    output: PathBuf,
    mode: Mode,
    models: Vec<GenerationModel>,
    reasoning_effort_override: Option<&'static str>,
    selectors: Vec<String>,
    repeats: usize,
    max_calls: usize,
    parallel: usize,
}

const OUTPUT: &str = "MEMNIVE_PROMPT_EVAL_OUTPUT";
const MODE: &str = "MEMNIVE_PROMPT_EVAL_MODE";
const MODELS_VAR: &str = "MEMNIVE_PROMPT_EVAL_MODELS";
const EFFORT: &str = "MEMNIVE_PROMPT_EVAL_EFFORT";
const EFFORT_LEVELS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
const CASES: &str = "MEMNIVE_PROMPT_EVAL_CASES";
const REPEATS: &str = "MEMNIVE_PROMPT_EVAL_REPEATS";
const MAX_CALLS: &str = "MEMNIVE_PROMPT_EVAL_MAX_CALLS";
const PARALLEL: &str = "MEMNIVE_PROMPT_EVAL_PARALLEL";

fn env_value(name: &str) -> EvalResult<Option<String>> {
    match env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => Err(format!("{name} must be valid Unicode").into()),
    }
}

impl Settings {
    fn read(get: impl Fn(&str) -> EvalResult<Option<String>>) -> EvalResult<Self> {
        let output = get(OUTPUT)?
            .filter(|value| !value.is_empty())
            .ok_or_else(|| format!("{OUTPUT} is required"))?;
        let mode = match get(MODE)?.as_deref() {
            None | Some("list") => Mode::List,
            Some("record") => Mode::Record,
            Some(_) => return Err(format!("{MODE} must be list or record").into()),
        };
        let mut models = Vec::new();
        if let Some(value) = get(MODELS_VAR)? {
            for name in value.split(',').map(str::trim) {
                let model = MODELS
                    .into_iter()
                    .find(|model| model.model_id() == name)
                    .ok_or_else(|| format!("{MODELS_VAR}: unknown model {name:?}"))?;
                if !models.contains(&model) {
                    models.push(model);
                }
            }
        } else {
            models.extend(MODELS);
        }
        let reasoning_effort_override = get(EFFORT)?
            .map(|value| {
                EFFORT_LEVELS
                    .into_iter()
                    .find(|&effort| effort == value)
                    .ok_or_else(|| format!("{EFFORT} must be one of {}", EFFORT_LEVELS.join(", ")))
            })
            .transpose()?;
        let selectors = get(CASES)?.map_or_else(Vec::new, |value| {
            value
                .split(',')
                .map(|selector| selector.trim().to_owned())
                .collect()
        });
        let number = |name, default, max| -> EvalResult<usize> {
            let Some(value) = get(name)? else {
                return Ok(default);
            };
            let parsed = value.parse::<usize>().ok();
            if let Some(max) = max {
                parsed
                    .filter(|n| (1..=max).contains(n))
                    .ok_or_else(|| format!("{name} must be an integer from 1 to {max}").into())
            } else {
                parsed.ok_or_else(|| format!("{name} must be a nonnegative integer").into())
            }
        };
        Ok(Self {
            output: PathBuf::from(output),
            mode,
            models,
            reasoning_effort_override,
            selectors,
            repeats: number(REPEATS, 1, Some(10))?,
            max_calls: number(MAX_CALLS, 250, None)?,
            parallel: number(PARALLEL, 4, Some(8))?,
        })
    }

    fn effort_override(&self, model: GenerationModel) -> Option<&'static str> {
        self.reasoning_effort_override
            .filter(|_| model.sends_reasoning_effort())
    }

    fn reasoning_effort(&self, model: GenerationModel, stage: Stage) -> Option<&'static str> {
        self.effort_override(model)
            .or(model.reasoning_effort(stage))
    }

    fn model(&self, model: GenerationModel, stage: Stage) -> Model {
        Model {
            provider_id: model.provider_id().into(),
            model_id: model.model_id().into(),
            reasoning_effort: self.reasoning_effort(model, stage).map(str::to_owned),
        }
    }
}

fn api_key(
    model: GenerationModel,
    get: impl Fn(&str) -> EvalResult<Option<String>>,
) -> EvalResult<ApiKey> {
    let name = model.default_api_key_env();
    let value = get(name)?.ok_or_else(|| format!("{name} is required for {}", model.model_id()))?;
    ApiKey::new(value).map_err(|_| format!("{name} must be a nonempty visible ASCII key").into())
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "camelCase")]
struct Model {
    provider_id: String,
    model_id: String,
    reasoning_effort: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
struct CaseKey {
    id: String,
    variant: Option<String>,
}

impl CaseKey {
    fn selector(&self) -> String {
        self.variant.as_ref().map_or_else(
            || self.id.clone(),
            |variant| format!("{}/{variant}", self.id),
        )
    }

    fn path(&self, output: &Path, model_id: &str, repeat: usize) -> PathBuf {
        let basename = self.variant.as_ref().map_or_else(
            || self.id.clone(),
            |variant| format!("{}.{variant}", self.id),
        );
        output
            .join(model_id)
            .join(format!("{basename}.{repeat}.json"))
    }

    fn matches(&self, stage: Stage, selector: &str) -> bool {
        selector == stage.as_str()
            || selector == self.id
            || self
                .variant
                .as_deref()
                .is_some_and(|variant| selector.split_once('/') == Some((&self.id, variant)))
            || (selector == "common" && self.id.starts_with("common-"))
    }
}

struct PreparedCase<'a> {
    case: &'a Case,
    input: CaseInput,
    request: LlmRequest,
    prompt_fingerprint: String,
    input_sha256: String,
}

fn hex(bytes: [u8; 32]) -> String {
    let mut text = String::with_capacity(64);
    for byte in bytes {
        write!(text, "{byte:02x}").expect("writing to a String cannot fail");
    }
    text
}

impl<'a> PreparedCase<'a> {
    fn new(case: &'a Case) -> EvalResult<Self> {
        let (input, request) = case.prepare()?;
        Ok(Self {
            case,
            input,
            prompt_fingerprint: hex(prompt::for_stage(case.stage).fingerprint()),
            input_sha256: hex(sha256(request.input.as_bytes())),
            request,
        })
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Usage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cached_input_tokens: Option<u64>,
    reasoning_output_tokens: Option<u64>,
}

impl From<TokenUsage> for Usage {
    fn from(usage: TokenUsage) -> Self {
        Self {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cached_input_tokens: usage.cached_input_tokens,
            reasoning_output_tokens: usage.reasoning_output_tokens,
        }
    }
}

impl Usage {
    fn add(&mut self, other: &Self) {
        let add = |a: Option<u64>, b: Option<u64>| a.zip(b).map(|(a, b)| a.saturating_add(b));
        self.input_tokens = add(self.input_tokens, other.input_tokens);
        self.output_tokens = add(self.output_tokens, other.output_tokens);
        self.cached_input_tokens = add(self.cached_input_tokens, other.cached_input_tokens);
        self.reasoning_output_tokens =
            add(self.reasoning_output_tokens, other.reasoning_output_tokens);
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Checks {
    saveable: Option<bool>,
    #[serde(skip_deserializing)]
    expect: Option<Vec<ExpectCheck>>,
    expect_passed: Option<bool>,
}

#[derive(Deserialize)]
struct RecordedCase {
    #[serde(flatten)]
    key: CaseKey,
    stage: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", tag = "status")]
enum RecordedOutcome {
    Completed,
    Failed { kind: String },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecordedCall {
    case: RecordedCase,
    model: Model,
    repeat: usize,
    prompt_fingerprint: String,
    input_sha256: String,
    outcome: RecordedOutcome,
    usage: Usage,
    checks: Checks,
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> EvalResult<T> {
    let read =
        || -> EvalResult<T> { Ok(serde_json::from_reader(BufReader::new(File::open(path)?))?) };
    read().map_err(|error| format!("{}: {error}", path.display()).into())
}

fn atomic_write(
    path: &Path,
    write: impl FnOnce(&mut BufWriter<File>) -> EvalResult<()>,
) -> EvalResult<()> {
    let directory = path.parent().expect("output files have a parent");
    let temp = directory.join(format!(".{}.tmp", uuid::Uuid::new_v4()));
    fs::create_dir_all(directory).map_err(|error| format!("{}: {error}", directory.display()))?;
    let mut file = BufWriter::new(
        File::options()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(|error| format!("{}: {error}", temp.display()))?,
    );
    let result = (|| -> EvalResult<()> {
        write(&mut file)?;
        file.flush()?;
        file.get_ref().sync_all()?;
        drop(file);
        fs::rename(&temp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result.map_err(|error| format!("{}: {error}", path.display()).into())
}

fn write_json(path: &Path, value: &impl Serialize) -> EvalResult<()> {
    atomic_write(path, |file| {
        serde_json::to_writer_pretty(&mut *file, value)?;
        file.write_all(b"\n")?;
        Ok(())
    })
}

fn load_records(settings: &Settings) -> EvalResult<BTreeMap<PathBuf, RecordedCall>> {
    let output = &settings.output;
    let mut records = BTreeMap::new();
    for model in MODELS {
        let directory = output.join(model.model_id());
        let paths = match directory.read_dir() {
            Ok(paths) => paths,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("{}: {error}", directory.display()).into()),
        };
        for entry in paths {
            let path = entry
                .map_err(|error| format!("{}: {error}", directory.display()))?
                .path();
            if path
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                let record: RecordedCall = read_json(&path)?;
                if record.model.provider_id != model.provider_id()
                    || record.model.model_id != model.model_id()
                    || record
                        .case
                        .key
                        .path(output, model.model_id(), record.repeat)
                        != path
                {
                    return Err(format!(
                        "{}: path differs from recorded model, case or repeat",
                        path.display()
                    )
                    .into());
                }
                let stage = Stage::from_stored(&record.case.stage).ok_or_else(|| {
                    format!(
                        "{}: unknown recorded stage {:?}",
                        path.display(),
                        record.case.stage
                    )
                })?;
                let expected = settings.reasoning_effort(model, stage);
                if record.model.reasoning_effort.as_deref() != expected {
                    return Err(format!(
                        "{}: recorded model.reasoningEffort differs from the current setting (recorded {:?}, current {:?})",
                        path.display(),
                        record.model.reasoning_effort,
                        expected,
                    )
                    .into());
                }
                records.insert(path, record);
            }
        }
    }
    Ok(records)
}

fn write_prompts(output: &Path, stages: &BTreeSet<Stage>) -> EvalResult<()> {
    let directory = output.join("prompts");
    for &stage in stages {
        let prompt = prompt::for_stage(stage);
        for (extension, bytes) in [
            ("txt", prompt.instructions.as_bytes()),
            ("schema.json", prompt.response_schema.as_bytes()),
        ] {
            let path = directory.join(format!("{}.{extension}", stage.as_str()));
            match fs::read(&path) {
                Ok(existing) if existing == bytes => continue,
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(format!("{}: {error}", path.display()).into()),
            }
            atomic_write(&path, |file| Ok(file.write_all(bytes)?))?;
        }
    }
    Ok(())
}

struct Job<'a> {
    case: &'a CaseKey,
    model: &'a Model,
    repeat: usize,
    path: PathBuf,
}

type SkippedCalls<'a> = BTreeMap<(&'a Model, &'a CaseKey), usize>;

#[derive(Default)]
struct PendingCalls<'a> {
    jobs: VecDeque<Job<'a>>,
    skipped: SkippedCalls<'a>,
}

struct Evaluation<'a> {
    settings: &'a Settings,
    models: Vec<(GenerationModel, BTreeMap<Stage, Model>)>,
    cases: BTreeMap<CaseKey, PreparedCase<'a>>,
    selected: BTreeSet<CaseKey>,
    records: BTreeMap<PathBuf, RecordedCall>,
}

impl<'a> Evaluation<'a> {
    fn prepare(settings: &'a Settings, cases: &'a [Case]) -> EvalResult<Self> {
        let mut by_key = BTreeMap::new();
        for case in cases {
            let key = CaseKey {
                id: case.id.clone(),
                variant: case.variant.clone(),
            };
            if by_key.insert(key, case).is_some() {
                return Err(format!("{}: duplicate case", case.label()).into());
            }
        }
        let mut selected = BTreeSet::new();
        if settings.selectors.is_empty() {
            selected.extend(by_key.keys().cloned());
        } else {
            for selector in &settings.selectors {
                let matches: Vec<_> = by_key
                    .iter()
                    .filter(|(key, case)| key.matches(case.stage, selector))
                    .map(|(key, _)| key.clone())
                    .collect();
                if matches.is_empty() {
                    return Err(format!("{CASES}: no input matches {selector:?}").into());
                }
                selected.extend(matches);
            }
        }
        let records = load_records(settings)?;
        let mut prepared = BTreeMap::new();
        for (path, record) in &records {
            let key = &record.case.key;
            let case = by_key.get(key).ok_or_else(|| {
                format!(
                    "{}: unknown recorded input {}",
                    path.display(),
                    key.selector()
                )
            })?;
            if !prepared.contains_key(key) {
                prepared.insert(key.clone(), PreparedCase::new(case)?);
            }
            let current = &prepared[key];
            for (field, saved, actual) in [
                (
                    "stage",
                    record.case.stage.as_str(),
                    current.case.stage.as_str(),
                ),
                (
                    "promptFingerprint",
                    record.prompt_fingerprint.as_str(),
                    &current.prompt_fingerprint,
                ),
                (
                    "inputSha256",
                    record.input_sha256.as_str(),
                    &current.input_sha256,
                ),
            ] {
                if saved != actual {
                    return Err(format!(
                        "{}: recorded {field} differs from the current input",
                        path.display()
                    )
                    .into());
                }
            }
        }
        for key in &selected {
            if !prepared.contains_key(key) {
                prepared.insert(key.clone(), PreparedCase::new(by_key[key])?);
            }
        }
        Ok(Self {
            settings,
            models: settings
                .models
                .iter()
                .map(|&model| {
                    let by_stage = Stage::ALL
                        .into_iter()
                        .map(|stage| (stage, settings.model(model, stage)))
                        .collect();
                    (model, by_stage)
                })
                .collect(),
            cases: prepared,
            selected,
            records,
        })
    }

    fn pending(
        &self,
        input_limit_bytes: impl Fn(GenerationModel, Stage) -> Option<u32>,
    ) -> EvalResult<PendingCalls<'_>> {
        let mut pending = PendingCalls::default();
        for (generation_model, by_stage) in &self.models {
            for key in &self.selected {
                let request = &self.cases[key].request;
                let model = &by_stage[&request.stage];
                let size = request_size_bytes(request);
                let limit =
                    input_limit_bytes(*generation_model, request.stage).map(|bytes| bytes as usize);
                for repeat in 1..=self.settings.repeats {
                    let path = key.path(&self.settings.output, &model.model_id, repeat);
                    if self.records.contains_key(&path) {
                        continue;
                    }
                    let limit =
                        limit.ok_or_else(|| format!("missing Generator for {}", model.model_id))?;
                    if size > limit {
                        *pending.skipped.entry((model, key)).or_default() += 1;
                    } else {
                        pending.jobs.push_back(Job {
                            case: key,
                            model,
                            repeat,
                            path,
                        });
                    }
                }
            }
        }
        if pending.jobs.len() > self.settings.max_calls {
            return Err(format!(
                "{} pending calls exceed {MAX_CALLS}={}",
                pending.jobs.len(),
                self.settings.max_calls
            )
            .into());
        }
        Ok(pending)
    }

    fn write_prompts(&self) -> EvalResult<()> {
        let stages = self
            .cases
            .values()
            .map(|prepared| prepared.case.stage)
            .collect();
        write_prompts(&self.settings.output, &stages)
    }

    fn list(&self) -> EvalResult<()> {
        let pending = self.pending(|model, stage| Some(model.input_limit_bytes(stage)))?;
        self.write_prompts()?;
        self.write_requests(&pending.jobs)?;
        println!(
            "Selected inputs: {}",
            self.selected
                .iter()
                .map(CaseKey::selector)
                .collect::<Vec<_>>()
                .join(", ")
        );
        for &model in &self.settings.models {
            println!(
                "{} reasoning effort: {}",
                model.model_id(),
                effort_label(|stage| self.settings.reasoning_effort(model, stage))
            );
        }
        self.summarize(&self.records, &pending.skipped, Some(&pending.jobs))
    }

    fn write_requests(&self, jobs: &VecDeque<Job<'_>>) -> EvalResult<()> {
        atomic_write(&self.settings.output.join("requests.jsonl"), |file| {
            for job in jobs {
                let prepared = &self.cases[job.case];
                serde_json::to_writer(
                    &mut *file,
                    &json!({
                        "case": {
                            "id": job.case.id,
                            "variant": job.case.variant,
                            "stage": prepared.request.stage.as_str(),
                        },
                        "model": job.model,
                        "repeat": job.repeat,
                        "promptFingerprint": prepared.prompt_fingerprint,
                        "inputSha256": prepared.input_sha256,
                        "input": prepared.request.input,
                    }),
                )?;
                file.write_all(b"\n")?;
            }
            Ok(())
        })
    }

    fn run(&self, generators: &[(GenerationModel, &dyn Generator)]) -> EvalResult<()> {
        let generators: BTreeMap<_, _> = generators
            .iter()
            .map(|(model, generator)| (model.model_id(), *generator))
            .collect();
        let PendingCalls { jobs, skipped } = self.pending(|model, stage| {
            generators
                .get(model.model_id())
                .map(|generator| generator.input_limit_bytes(stage))
        })?;
        self.write_prompts()?;
        let worker_count = self.settings.parallel.min(jobs.len());
        if worker_count == 0 {
            return self.summarize(&self.records, &skipped, None);
        }
        let jobs = Mutex::new(jobs);
        let db = TestDb::new();
        let cancel = Cancel::new();
        let result = thread::scope(|scope| {
            let workers: Vec<_> = (0..worker_count)
                .map(|_| {
                    scope.spawn(|| -> EvalResult<()> {
                        loop {
                            let job = jobs
                                .lock()
                                .expect("prompt evaluation queue lock")
                                .pop_front();
                            let Some(job) = job else { return Ok(()) };
                            record_call(
                                &job,
                                &self.cases[job.case],
                                generators[job.model.model_id.as_str()],
                                &db,
                                &cancel,
                            )?;
                        }
                    })
                })
                .collect();
            let mut result = Ok(());
            for worker in workers {
                if let Err(error) = worker.join().expect("prompt evaluation worker panicked") {
                    result = result.and(Err(error));
                }
            }
            result
        });
        let summary = load_records(self.settings)
            .and_then(|records| self.summarize(&records, &skipped, None));
        result.and(summary)
    }

    fn summarize(
        &self,
        records: &BTreeMap<PathBuf, RecordedCall>,
        skipped: &SkippedCalls<'_>,
        jobs: Option<&VecDeque<Job<'_>>>,
    ) -> EvalResult<()> {
        let mut rows = BTreeMap::<(&Model, &CaseKey), Counts>::new();
        let mut totals = BTreeMap::<&Model, ModelTotal>::new();
        for (_, by_stage) in &self.models {
            for key in &self.selected {
                let model = &by_stage[&self.cases[key].request.stage];
                let total = totals.entry(model).or_insert_with(|| {
                    ModelTotal::new(
                        model,
                        jobs.map(|jobs| jobs.iter().filter(|job| job.model == model).count()),
                    )
                });
                let skipped = skipped.get(&(model, key)).copied().unwrap_or_default();
                total.skipped += skipped;
                rows.insert(
                    (model, key),
                    Counts {
                        skipped,
                        ..Counts::default()
                    },
                );
            }
        }
        for record in records.values() {
            rows.entry((&record.model, &record.case.key))
                .or_default()
                .add(record);
            totals
                .entry(&record.model)
                .or_insert_with(|| ModelTotal::new(&record.model, jobs.map(|_| 0)))
                .add(record);
        }
        let summary = Summary {
            rows: rows
                .into_iter()
                .map(|((model, case), counts)| SummaryRow {
                    model,
                    case,
                    counts,
                })
                .collect(),
            models: totals.into_values().collect(),
            upcoming_calls: jobs.map(VecDeque::len),
        };
        write_json(&self.settings.output.join("summary.json"), &summary)?;
        summary.print();
        Ok(())
    }
}

fn record_call(
    job: &Job<'_>,
    prepared: &PreparedCase<'_>,
    generator: &dyn Generator,
    db: &TestDb,
    cancel: &Cancel,
) -> EvalResult<()> {
    // Case inputs are not split by the core and already fit this model, so
    // the request carries the model's own limit, as a prepared one would.
    let request = LlmRequest {
        input_limit_bytes: generator.input_limit_bytes(prepared.request.stage),
        ..prepared.request.clone()
    };
    let started_at = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    let start = Instant::now();
    let reply = generator.generate(&request, cancel);
    let duration_ms = start.elapsed().as_millis();
    let (outcome, usage, checks) = match reply {
        Ok(reply) => {
            let saveable = db.write(cancel, |writer| {
                accepts_response(writer, &prepared.input, &reply.text)
            })?;
            let expect = if saveable {
                let response: Value = serde_json::from_str(&reply.text)?;
                Some(check_expectations(
                    prepared.case.stage,
                    &prepared.case.expect,
                    &response,
                    &prepared.case.input,
                ))
            } else {
                None
            };
            let checks = Checks {
                saveable: Some(saveable),
                expect_passed: expect
                    .as_ref()
                    .map(|checks| checks.iter().all(|check| check.passed)),
                expect,
            };
            (
                json!({"status": "completed", "text": reply.text, "stopReason": reply.stop_reason}),
                reply.usage,
                checks,
            )
        }
        Err(error) => {
            let (kind, status) = match error.kind {
                ApiErrorKind::Cancelled => return Ok(()),
                ApiErrorKind::Authentication => ("authentication", None),
                ApiErrorKind::HttpStatus(status) => ("http_status", Some(status)),
                ApiErrorKind::Connection => ("connection", None),
                ApiErrorKind::Timeout => ("timeout", None),
                ApiErrorKind::InvalidResponse => ("invalid_response", None),
                ApiErrorKind::InputLimitMismatch => ("input_limit_mismatch", None),
            };
            (
                json!({"status": "failed", "kind": kind, "httpStatus": status}),
                error.usage,
                Checks::default(),
            )
        }
    };
    write_json(
        &job.path,
        &json!({
            "schemaVersion": 1,
            "case": {
                "id": job.case.id,
                "variant": job.case.variant,
                "stage": prepared.request.stage.as_str(),
                "description": prepared.case.description,
            },
            "model": job.model,
            "repeat": job.repeat,
            "promptFingerprint": prepared.prompt_fingerprint,
            "inputSha256": prepared.input_sha256,
            "input": prepared.request.input,
            "startedAt": started_at,
            "durationMs": duration_ms,
            "outcome": outcome,
            "usage": Usage::from(usage),
            "checks": checks,
            "review": prepared.case.review.0,
            "semanticStatus": "not_evaluated",
        }),
    )
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Counts {
    records: usize,
    skipped: usize,
    failed_calls: usize,
    unsaveable_responses: usize,
    expect_failed: usize,
    expect_not_evaluated: usize,
}

impl Counts {
    fn add(&mut self, record: &RecordedCall) {
        self.records += 1;
        self.failed_calls += usize::from(matches!(record.outcome, RecordedOutcome::Failed { .. }));
        self.unsaveable_responses += usize::from(record.checks.saveable == Some(false));
        self.expect_failed += usize::from(record.checks.expect_passed == Some(false));
        self.expect_not_evaluated += usize::from(record.checks.expect_passed.is_none());
    }
}

#[derive(Serialize)]
struct SummaryRow<'a> {
    #[serde(flatten)]
    model: &'a Model,
    #[serde(flatten)]
    case: &'a CaseKey,
    #[serde(flatten)]
    counts: Counts,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ModelTotal<'a> {
    #[serde(flatten)]
    model: &'a Model,
    calls: usize,
    skipped: usize,
    failures: BTreeMap<String, usize>,
    usage: Usage,
    #[serde(skip_serializing_if = "Option::is_none")]
    upcoming_calls: Option<usize>,
}

impl<'a> ModelTotal<'a> {
    fn new(model: &'a Model, upcoming_calls: Option<usize>) -> Self {
        Self {
            model,
            calls: 0,
            skipped: 0,
            failures: BTreeMap::new(),
            usage: Usage {
                input_tokens: Some(0),
                output_tokens: Some(0),
                cached_input_tokens: Some(0),
                reasoning_output_tokens: Some(0),
            },
            upcoming_calls,
        }
    }

    fn add(&mut self, record: &RecordedCall) {
        self.calls += 1;
        if let RecordedOutcome::Failed { kind } = &record.outcome {
            *self.failures.entry(kind.clone()).or_default() += 1;
        }
        self.usage.add(&record.usage);
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Summary<'a> {
    rows: Vec<SummaryRow<'a>>,
    models: Vec<ModelTotal<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    upcoming_calls: Option<usize>,
}

impl Summary<'_> {
    fn print(&self) {
        println!(
            "| Provider | Model | Input | Records | Skipped | Failed calls | Unsaveable | Expect failed | Expect not evaluated |"
        );
        println!("| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |");
        for row in &self.rows {
            let Counts {
                records,
                skipped,
                failed_calls,
                unsaveable_responses,
                expect_failed,
                expect_not_evaluated,
            } = row.counts;
            println!(
                "| {} | {} | {} | {records} | {skipped} | {failed_calls} | {unsaveable_responses} | {expect_failed} | {expect_not_evaluated} |",
                row.model.provider_id,
                row.model.model_id,
                row.case.selector()
            );
        }
        println!(
            "| Provider | Model | Reasoning effort | Calls | Skipped | Failures by kind | Input tokens | Output tokens | Cached input tokens | Reasoning output tokens | Upcoming calls |"
        );
        println!("| --- | --- | --- | ---: | ---: | --- | ---: | ---: | ---: | ---: | ---: |");
        let token =
            |value: Option<u64>| value.map_or_else(|| "null".to_owned(), |value| value.to_string());
        for total in &self.models {
            println!(
                "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
                total.model.provider_id,
                total.model.model_id,
                total.model.reasoning_effort.as_deref().unwrap_or("-"),
                total.calls,
                total.skipped,
                json!(total.failures),
                token(total.usage.input_tokens),
                token(total.usage.output_tokens),
                token(total.usage.cached_input_tokens),
                token(total.usage.reasoning_output_tokens),
                total
                    .upcoming_calls
                    .map_or_else(|| "-".to_owned(), |count| count.to_string()),
            );
        }
        if let Some(calls) = self.upcoming_calls {
            println!("Total upcoming calls: {calls}");
        }
    }
}

#[test]
#[ignore = "explicit developer invocation; record mode calls external LLMs"]
fn record() -> EvalResult<()> {
    let settings = Settings::read(env_value)?;
    let cases = all_cases()?;
    let evaluation = Evaluation::prepare(&settings, &cases)?;
    if settings.mode == Mode::List {
        return evaluation.list();
    }
    let generators = settings
        .models
        .iter()
        .map(|&model| {
            let generator = HttpGenerator::new(model, api_key(model, env_value)?);
            let generator = match settings.effort_override(model) {
                Some(effort) => generator.with_reasoning_effort_for_test(effort),
                None => generator,
            };
            Ok((model, generator))
        })
        .collect::<EvalResult<Vec<_>>>()?;
    let generators: Vec<(_, &dyn Generator)> = generators
        .iter()
        .map(|(model, generator)| (*model, generator as &dyn Generator))
        .collect();
    evaluation.run(&generators)
}

/// The effort most stages use, followed by the stages that differ, such as `medium (plan: xhigh)`.
fn effort_label(effort: impl Fn(Stage) -> Option<&'static str>) -> String {
    let efforts: Vec<_> = Stage::ALL
        .into_iter()
        .map(|stage| (stage, effort(stage)))
        .collect();
    let count = |effort| efforts.iter().filter(|(_, e)| *e == effort).count();
    let default = efforts
        .iter()
        .map(|&(_, effort)| effort)
        .max_by_key(|&effort| count(effort))
        .flatten();
    let exceptions: Vec<_> = efforts
        .iter()
        .filter(|&&(_, effort)| effort != default)
        .map(|&(stage, effort)| format!("{}: {}", stage.as_str(), effort.unwrap_or("-")))
        .collect();
    let default = default.unwrap_or("-");
    if exceptions.is_empty() {
        default.to_owned()
    } else {
        format!("{default} ({})", exceptions.join(", "))
    }
}

mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;
    use crate::api::{ApiError, Reply};
    use crate::llm::Built;
    use crate::llm::entity::judge::fixtures::{built, target};
    use crate::testing::TestMemory;
    use crate::time::bounds::timestamp;
    use crate::{LlmRejection, SaveLlmOutcome, ScopeId};

    use super::super::{Invalid, Published, Saved, claim as plan_claim, list, prepare, save};

    fn compare_with_save(
        db: &TestDb,
        scope: ScopeId,
        stage: Stage,
        valid: &Value,
        invalid: &[(Value, LlmRejection)],
        expected: SaveLlmOutcome,
    ) {
        let work = list(db, stage, &[scope], 10);
        assert_eq!(work.len(), 1, "{stage:?}");
        let prepared = prepare(db, stage, scope, work[0].target_key, 65_536);
        assert_eq!(prepared.request.as_ref().unwrap().stage, stage);
        let input = (stage != Stage::Entity).then(|| match built(db, &prepared) {
            Built::Plan(prepared) => CaseInput::Plan(prepared.input),
            Built::Contents(prepared) => CaseInput::Contents(prepared.input),
        });
        for (response, wanted) in invalid
            .iter()
            .map(|(response, reason)| (response, Invalid(*reason)))
            .chain([(valid, expected)])
        {
            let response = response.to_string();
            let before = db.query_i64("SELECT last_write_at FROM core_state");
            let accepted = db
                .write(&Cancel::new(), |writer| match &input {
                    Some(input) => accepts_response(writer, input, &response),
                    None => entity::accepts_prepared_response(writer, &prepared.ticket, &response),
                })
                .unwrap();
            assert_eq!(db.query_i64("SELECT last_write_at FROM core_state"), before);
            let saved = save(db, &prepared.ticket, &response);
            assert_eq!(saved, wanted, "{stage:?} {response}");
            assert_eq!(
                accepted,
                matches!(saved, Saved | Published),
                "{stage:?} {response}"
            );
        }
    }

    #[test]
    fn saveability_matches_save_llm_response_for_all_stages() {
        use LlmRejection::{ChoiceInvalid, DuplicateReference, TimeInvalid, UnknownReference};

        let db = TestDb::new();
        let scope = db.scope("prompt-eval-contract");
        let _ = db.memory_with(&TestMemory {
            saved_time_zone: "Asia/Tokyo",
            occurred_at: Some(timestamp("2032-06-09T15:30:00Z").unwrap()),
            ..TestMemory::new(
                scope,
                "Beacon started on 2032-06-10. Beacon is a monitoring service.",
            )
        });
        let mut first = plan_claim("c1", "Beacon started on 2032-06-10.", &["m1"]);
        first["validTime"] = json!({
            "from":{"kind":"relative","basisMemoryId":"m1","offsetDays":0},
            "to":{"kind":"unbounded"}
        });
        first["occurredTime"] =
            json!({"from":"2032-06-10","to":"2032-06-10T00:01:00","basisMemoryId":"m1"});
        let second = plan_claim("c2", "Beacon is a monitoring service.", &["m1"]);
        let mut wrong_time = first.clone();
        wrong_time["occurredTime"]["to"] = json!("2032-06-10T00:00:00");
        let mut wrong_offset = first.clone();
        wrong_offset["validTime"]["from"]["offsetDays"] = json!(100_000_000);
        compare_with_save(
            &db,
            scope,
            Stage::Plan,
            &json!({"claims":[first, second]}),
            &[
                (
                    json!({"claims":[plan_claim("c1", "unknown evidence", &["m2"])]}),
                    UnknownReference,
                ),
                (json!({"claims":[wrong_time]}), TimeInvalid),
                (json!({"claims":[wrong_offset]}), TimeInvalid),
            ],
            Saved,
        );
        let contents = json!({
            "topics":[{"id":"d1","title":"Beacon","category":"semantic","claimIds":["c1","c2"]}],
            "entities":[
                {"id":"e1","name":"Beacon","aliases":[],"description":null,"claimIds":["c1"],"targetClaimIds":[]},
                {"id":"e2","name":"Beacon","aliases":[],"description":"Monitoring service","claimIds":["c2"],"targetClaimIds":["c2"]}
            ]
        });
        let mut unknown_claim = contents.clone();
        unknown_claim["topics"][0]["claimIds"] = json!(["c99"]);
        let mut duplicate_claim = contents.clone();
        duplicate_claim["entities"][0]["claimIds"] = json!(["c1", "c1"]);
        compare_with_save(
            &db,
            scope,
            Stage::Contents,
            &contents,
            &[
                (unknown_claim, UnknownReference),
                (duplicate_claim, DuplicateReference),
            ],
            Published,
        );
        db.mark_judgment_vectors_failed(&target(1), scope);
        compare_with_save(
            &db,
            scope,
            Stage::Entity,
            &json!({"profileId":"p1","name":null}),
            &[
                (json!({"profileId":"p2","name":null}), UnknownReference),
                (json!({"profileId":null,"name":null}), ChoiceInvalid),
            ],
            Published,
        );
    }

    fn assert_reasons(checks: &[ExpectCheck], expected: &[(&str, &str)]) {
        let failed: Vec<_> = checks.iter().filter(|check| !check.passed).collect();
        assert_eq!(failed.len(), expected.len(), "{checks:?}");
        for (check, &(field, reason)) in failed.into_iter().zip(expected) {
            assert_eq!(check.field, field, "{checks:?}");
            let actual = check
                .reason
                .as_deref()
                .expect("failed expectation has a reason");
            assert!(actual.contains(reason), "expected {reason:?} in {actual:?}");
        }
    }

    #[test]
    fn plan_expectations_require_one_matching_claim_with_all_conditions() {
        let required = json!({
            "claims":[{"about":["青岬","金曜"],"memoryIds":["m1","m2"],
                "firstMemoryId":"m1","position":null,
                "validTime":{"from":{"kind":"unknown"}},
                "occurredTime":{"from":"2032-06-10","to":"2032-06-11","basisMemoryId":"m1"}}],
            "absent":[["青岬","黄岬"]]
        });
        let mut exact = plan_claim("c1", "青岬で金曜に作業", &["m1", "m2", "m3"]);
        exact["validTime"]["to"] = json!({"kind":"unbounded"});
        exact["occurredTime"] = required["claims"][0]["occurredTime"].clone();
        let other = plan_claim("c2", "青岬で金曜に報告", &["m2"]);
        let mut response = json!({"claims":[other, exact]});
        let check =
            |response: &Value| check_expectations(Stage::Plan, &required, response, &Value::Null);
        assert_reasons(&check(&response), &[]);
        for (field, actual, reason) in [
            (
                "memoryIds",
                json!(["m1", "m3"]),
                "memoryIds: missing IDs [\"m2\"]",
            ),
            (
                "memoryIds",
                json!(["m2", "m1"]),
                "firstMemoryId: expected \"m1\"",
            ),
            ("position", json!("planned"), "position: expected null"),
            (
                "validTime",
                json!({"from":{"kind":"unbounded"},"to":{"kind":"unknown"}}),
                "validTime.from: expected",
            ),
            ("occurredTime", Value::Null, "occurredTime: expected"),
        ] {
            let mut changed = response.clone();
            changed["claims"][1][field] = actual;
            assert_reasons(&check(&changed), &[("claims[0]", reason)]);
        }
        response["claims"][1]["text"] = json!("青岬と黄岬で作業");
        response["claims"][0]["text"] = json!("金曜に報告");
        assert_reasons(
            &check(&response),
            &[
                ("claims[0]", "no Claim text contains all the about strings"),
                (
                    "absent[0]",
                    "Claim \"c1\" contains all the forbidden strings",
                ),
            ],
        );
        let empty = json!({"claims":[]});
        assert_reasons(
            &check_expectations(Stage::Plan, &empty, &empty, &Value::Null),
            &[],
        );
        assert_reasons(
            &check_expectations(Stage::Plan, &empty, &response, &Value::Null),
            &[("claims", "expected zero Claims, got 2")],
        );
    }

    #[test]
    fn plan_expectations_assign_distinct_claims_even_when_candidates_overlap() {
        let required = json!({"claims":[
            {"about":["白樺"], "firstMemoryId":"m2", "memoryIds":["m2"]},
            {"about":["白樺"], "firstMemoryId":"m2", "memoryIds":["m2","m1"]},
        ]});
        let check =
            |response: &Value| check_expectations(Stage::Plan, &required, response, &Value::Null);
        let combined = plan_claim(
            "c1",
            "白樺の保管期間は90日と聞いた。田中の白樺の保管期間30日という説明を訂正する意図はない。",
            &["m2", "m1"],
        );
        assert_reasons(
            &check(&json!({"claims":[combined]})),
            &[(
                "claims[1]",
                "matching Claims already assigned to other requirements: [\"c1\"]",
            )],
        );

        let no_correction = plan_claim(
            "c1",
            "田中の白樺の保管期間30日という説明を訂正する意図はない。",
            &["m2", "m1"],
        );
        let heard = plan_claim("c2", "白樺の保管期間は90日と聞いた。", &["m2"]);
        assert_reasons(&check(&json!({"claims":[no_correction, heard]})), &[]);
    }

    #[test]
    fn plan_expectations_limit_matching_and_total_claims() {
        let expected = json!({"maxContaining":[{"about":["青岬","855組"],"max":1}], "maxClaims":2});
        let check = |response: &Value| {
            let checks = check_expectations(Stage::Plan, &expected, response, &Value::Null);
            assert_eq!(checks.len(), 2);
            checks
        };
        let decision = plan_claim("c1", "青岬では855組を検証して採用を決めた。", &["m1"]);
        let other = plan_claim("c2", "青岬の次回日程を決めた。", &["m1"]);
        let duplicate = plan_claim("c3", "855組が青岬での採用の根拠だった。", &["m1"]);
        assert_reasons(&check(&json!({"claims":[decision, other]})), &[]);
        assert_reasons(
            &check(&json!({"claims":[decision, other, duplicate]})),
            &[
                (
                    "maxContaining[0]",
                    r#"2 matching Claims exceed limit 1: ["c1","c3"]"#,
                ),
                ("maxClaims", r#"3 Claims exceed limit 2: ["c1","c2","c3"]"#),
            ],
        );
    }

    #[test]
    fn plan_expectations_compare_integral_relative_offsets_as_integers() {
        let boundary = json!({"kind":"relative","basisMemoryId":"m1","offsetDays":1});
        let expected = json!({
            "claims":[{"about":["青岬"],"validTime":{"from":boundary,"to":boundary}}]
        });
        let mut claim = plan_claim("c1", "青岬で作業", &["m1"]);
        let decimal = json!({"kind":"relative","basisMemoryId":"m1","offsetDays":1.0});
        claim["validTime"] = json!({"from":decimal,"to":decimal});
        let mut response = json!({"claims":[claim]});
        let check =
            |response: &Value| check_expectations(Stage::Plan, &expected, response, &Value::Null);
        let passed = check(&response);
        assert_eq!(passed.len(), 1);
        assert_reasons(&passed, &[]);
        response["claims"][0]["validTime"]["to"]["offsetDays"] = json!(1.5);
        assert_reasons(
            &check(&response),
            &[("claims[0]", "validTime.to: expected")],
        );
    }

    #[test]
    fn contents_expectations_check_entities_and_topics() {
        let expected = json!({
            "entities":[{"name":["北星","K2"],"claimIds":["c1","c9"],
                         "targetClaimIds":{"include":["c1"],"exclude":["c7"]}}],
            "topics":[{"claimIds":["c1","c9"],"category":"episodic"}]
        });
        let mut response = json!({
            "entities":[
                {"id":"e1","name":"北星K2のバックアップ","aliases":[],"claimIds":["c9"],"targetClaimIds":["c9"]},
                {"id":"e2","name":"北星K2","aliases":[],"claimIds":["c7","c1","c9"],"targetClaimIds":["c1","c9"]}
            ],
            "topics":[{"id":"d1","claimIds":["c9","c1"],"category":"episodic"}]
        });
        let check = |response: &Value| {
            check_expectations(Stage::Contents, &expected, response, &Value::Null)
        };
        let passed = check(&response);
        assert_eq!(passed.len(), 2);
        assert_reasons(&passed, &[]);
        response["entities"][1]["targetClaimIds"] = json!(["c7"]);
        response["topics"][0]["category"] = json!("semantic");
        let failed = check(&response);
        assert_reasons(
            &failed,
            &[
                (
                    "entities[0]",
                    "targetClaimIds.include: missing IDs [\"c1\"]",
                ),
                (
                    "topics[0]",
                    "category: expected \"episodic\", got \"semantic\"",
                ),
            ],
        );
        // The closest row can be the first one when tied. Remove it to expose the exclusion, too.
        response["entities"][0]["name"] = json!("別の装置");
        assert_reasons(
            &check(&response),
            &[
                (
                    "entities[0]",
                    "targetClaimIds.exclude: contains forbidden IDs [\"c7\"]",
                ),
                ("topics[0]", "category: expected"),
            ],
        );
        response["entities"][1]["claimIds"] = json!(["c1", "c7"]);
        assert_reasons(
            &check(&response),
            &[
                ("entities[0]", "claimIds: missing IDs [\"c9\"]"),
                ("topics[0]", "category: expected"),
            ],
        );
    }

    #[test]
    fn contents_alias_checks_use_exact_strings_on_one_row_and_scan_extra_entities() {
        let expected = json!({
            "entities":[
                {"name":["K2"],"nameOrAliasesInclude":["北星K2","K2"]},
                {"name":["白灯"],"aliasesInclude":["カモメ"],"aliasesExclude":["海鳥"]},
                {"name":["船"],"aliasesEmpty":true}
            ],
            "aliasCount":2, "absentAliases":["旧称"]
        });
        let check = |response: &Value| {
            check_expectations(Stage::Contents, &expected, response, &Value::Null)
        };
        let mut response = json!({"entities":[
            {"id":"e1","name":"北星K2","aliases":["K2"]},
            {"id":"e2","name":"白灯","aliases":["カモメ"]},
            {"id":"e3","name":"船","aliases":[]},
            {"id":"e4","name":"港","aliases":[]}
        ],"topics":[]});
        assert_reasons(&check(&response), &[]);
        response["entities"][0] = json!({"id":"e1","name":"K2","aliases":["北星K2"]});
        assert_reasons(&check(&response), &[]);
        response["entities"][0] = json!({"id":"e1","name":"北星K2","aliases":[]});
        response["entities"][1]["aliases"] = json!(["海鳥", "カモメ号"]);
        response["entities"][2]["aliases"] = json!(["カモメ"]);
        response["entities"][3]["aliases"] = json!(["旧称", "K2"]);
        assert_reasons(
            &check(&response),
            &[
                ("entities[0]", "nameOrAliasesInclude: missing"),
                ("entities[1]", "aliasesInclude: missing"),
                ("entities[2]", "aliasesEmpty: expected true"),
                ("aliasCount", "expected 2, got 5"),
                ("absentAliases[0]", "has forbidden alias"),
            ],
        );
        assert!(
            check(&response)[1]
                .reason
                .as_ref()
                .unwrap()
                .contains("aliasesExclude: forbidden")
        );
    }

    #[test]
    fn contents_expectations_reject_forbidden_entity_names() {
        let expected = json!({"absentEntities":[["855組","検証"]]});
        let check = |response: &Value| {
            let checks = check_expectations(Stage::Contents, &expected, response, &Value::Null);
            assert_eq!(checks.len(), 1);
            checks
        };
        let mut response = json!({"entities":[
            {"id":"e1","name":"855組"},{"id":"e2","name":"検証装置"}
        ],"topics":[]});
        assert_reasons(&check(&response), &[]);
        response["entities"][1]["name"] = json!("検証した855組");
        assert_reasons(
            &check(&response),
            &[("absentEntities[0]", r#"Entity "e2" name "検証した855組""#)],
        );
    }

    #[test]
    fn contents_entity_name_is_filters_rows_by_exact_name() {
        let expected = json!({
            "entities":[{"nameIs":["別の装置","薄凪"],"targetClaimIds":{"include":["c1"]}}]
        });
        let mut response = json!({
            "entities":[
                {"id":"e1","name":"薄凪の状態表示","aliases":[],"claimIds":["c1"],"targetClaimIds":["c1"]},
                {"id":"e2","name":" 薄凪 ","aliases":[],"claimIds":["c1"],"targetClaimIds":["c1"]}
            ],
            "topics":[]
        });
        let check = |response: &Value| {
            let checks = check_expectations(Stage::Contents, &expected, response, &Value::Null);
            assert_eq!(checks.len(), 1);
            checks
        };
        assert_reasons(
            &check(&response),
            &[("entities[0]", "no Entity name equals any nameIs string")],
        );

        response["entities"][1]["name"] = json!("薄凪");
        response["entities"][1]["targetClaimIds"] = json!([]);
        assert_reasons(
            &check(&response),
            &[(
                "entities[0]",
                "\"e2\": targetClaimIds.include: missing IDs [\"c1\"]",
            )],
        );

        response["entities"][1]["targetClaimIds"] = json!(["c1"]);
        assert_reasons(&check(&response), &[]);
    }

    #[test]
    fn entity_expectations_match_selected_profile_and_new_name() {
        let check = |expected: &Value, response: &Value| {
            check_expectations(Stage::Entity, expected, response, &Value::Null)
        };
        assert_reasons(
            &check(
                &json!({"profileId":"p2"}),
                &json!({"profileId":"p2","name":null}),
            ),
            &[],
        );
        let expected = json!({"profileId":null,"name":["北星K2","北星"]});
        assert_reasons(
            &check(&expected, &json!({"profileId":null,"name":"北星K2"})),
            &[],
        );
        assert_reasons(
            &check(&expected, &json!({"profileId":"p1","name":null})),
            &[
                ("profileId", "expected null, got \"p1\""),
                ("name", "null is not among"),
            ],
        );
    }

    struct Fake<F> {
        calls: AtomicUsize,
        input_limit_bytes: u32,
        reply: F,
    }

    impl<F> Fake<F>
    where
        F: Fn(usize, &LlmRequest) -> Result<Reply, ApiError> + Send + Sync,
    {
        fn new(reply: F) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                input_limit_bytes: 256 * 1024,
                reply,
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl<F> Generator for Fake<F>
    where
        F: Fn(usize, &LlmRequest) -> Result<Reply, ApiError> + Send + Sync,
    {
        fn provider_id(&self) -> &str {
            "fake-provider"
        }

        fn model_id(&self) -> &str {
            "fake-model"
        }

        fn input_limit_bytes(&self, _: Stage) -> u32 {
            self.input_limit_bytes
        }

        fn generator_id(&self, _: Stage) -> crate::GeneratorId {
            crate::GeneratorId::from_bytes([0; 32])
        }

        fn generate(&self, request: &LlmRequest, _: &Cancel) -> Result<Reply, ApiError> {
            // The same rule `HttpGenerator` enforces.
            if request.input_limit_bytes != self.input_limit_bytes(request.stage) {
                return Err(ApiError::new(ApiErrorKind::InputLimitMismatch));
            }
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            (self.reply)(call, request)
        }
    }

    fn settings(output: &Path, options: &[(&str, &str)]) -> EvalResult<Settings> {
        Settings::read(|name| {
            Ok(options
                .iter()
                .find(|(key, _)| name == *key)
                .map(|(_, value)| (*value).to_owned())
                .or_else(|| (name == OUTPUT).then(|| output.to_str().unwrap().to_owned())))
        })
    }

    fn reply(text: impl Into<String>) -> Reply {
        Reply {
            text: text.into(),
            usage: TokenUsage {
                input_tokens: Some(12),
                output_tokens: Some(0),
                cached_input_tokens: None,
                reasoning_output_tokens: Some(2),
            },
            stop_reason: None,
            generator_id: crate::GeneratorId::from_bytes([0; 32]),
        }
    }

    fn gpt(generator: &dyn Generator) -> [(GenerationModel, &dyn Generator); 1] {
        [(GenerationModel::Gpt6Luna, generator)]
    }

    fn record_path(output: &Path, filename: &str) -> PathBuf {
        output.join("gpt-6-luna").join(filename)
    }

    fn output(db: &TestDb) -> PathBuf {
        db.directory().join("prompt-eval")
    }

    #[test]
    fn writes_exact_request_response_usage_and_prompt_artifacts() {
        let db = TestDb::new();
        let output = output(&db);
        let settings = settings(
            &output,
            &[(MODELS_VAR, "gpt-6-luna"), (CASES, "plan-16/after")],
        )
        .unwrap();
        let cases = all_cases().unwrap();
        let case = cases
            .iter()
            .find(|case| case.id == "plan-16" && case.variant.as_deref() == Some("after"))
            .unwrap();
        let (_, request) = case.prepare().unwrap();
        // The generator gets the case request at its own input limit.
        let expected = LlmRequest {
            input_limit_bytes: 256 * 1024,
            ..request.clone()
        };
        let claims = json!({"claims":[plan_claim("c1", "北門は閉鎖中です", &["m1"])]});
        let text = format!("\n  {claims}  \n");
        let fake = Fake::new(|_, actual| {
            assert_eq!(actual.stage, Stage::Plan);
            assert_eq!(actual, &expected);
            Ok(Reply {
                stop_reason: Some("length".into()),
                ..reply(&text)
            })
        });
        Evaluation::prepare(&settings, &cases)
            .unwrap()
            .run(&gpt(&fake))
            .unwrap();
        assert_eq!(fake.calls(), 1);
        let path = record_path(&output, "plan-16.after.1.json");
        let record: Value = read_json(&path).unwrap();
        let started_at = record["startedAt"].as_str().unwrap();
        assert!(started_at.ends_with('Z'));
        assert!(timestamp(started_at).is_ok());
        assert!(record["durationMs"].is_u64());
        assert_eq!(
            record,
            json!({
                "schemaVersion":1,
                "case":{"id":"plan-16","variant":"after","stage":"plan","description":case.description},
                "model":{"providerId":"openai","modelId":"gpt-6-luna","reasoningEffort":"medium"},
                "repeat":1,
                "promptFingerprint":hex(prompt::for_stage(Stage::Plan).fingerprint()),
                "inputSha256":hex(sha256(request.input.as_bytes())),
                "input":request.input,
                "startedAt":started_at,
                "durationMs":record["durationMs"],
                "outcome":{"status":"completed","text":text,"stopReason":"length"},
                "usage":{"inputTokens":12,"outputTokens":0,"cachedInputTokens":null,"reasoningOutputTokens":2},
                "checks":{"saveable":true,"expect":[
                    {"field":"claims[0]","expected":case.expect["claims"][0],"passed":true,"reason":null},
                    {"field":"absent[0]","expected":["白波"],"passed":true,"reason":null}
                ],"expectPassed":true},
                "review":case.review.0,
                "semanticStatus":"not_evaluated",
            })
        );
        assert_eq!(
            fs::read_to_string(output.join("prompts/plan.txt")).unwrap(),
            request.instructions
        );
        assert_eq!(
            fs::read_to_string(output.join("prompts/plan.schema.json")).unwrap(),
            request.response_schema
        );
        assert_eq!(fs::read_dir(output.join("prompts")).unwrap().count(), 2);
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn resume_skips_existing_calls_and_rejects_either_hash_before_calling() {
        let db = TestDb::new();
        let output = output(&db);
        let mut settings =
            settings(&output, &[(MODELS_VAR, "gpt-6-luna"), (CASES, "plan-17")]).unwrap();
        let cases = all_cases().unwrap();
        let fake = Fake::new(|_, _| Ok(reply(r#"{"claims":[]}"#)));
        Evaluation::prepare(&settings, &cases)
            .unwrap()
            .run(&gpt(&fake))
            .unwrap();
        let path = record_path(&output, "plan-17.1.json");
        let original = fs::read(&path).unwrap();
        settings.max_calls = 0;
        Evaluation::prepare(&settings, &cases)
            .unwrap()
            .run(&gpt(&fake))
            .unwrap();
        assert_eq!(fake.calls(), 1);
        assert_eq!(fs::read(&path).unwrap(), original);
        settings.repeats = 2;
        settings.max_calls = 1;
        for field in ["promptFingerprint", "inputSha256"] {
            let mut changed: Value = serde_json::from_slice(&original).unwrap();
            changed[field] = json!("00");
            write_json(&path, &changed).unwrap();
            let error = Evaluation::prepare(&settings, &cases)
                .and_then(|evaluation| evaluation.run(&gpt(&fake)))
                .unwrap_err()
                .to_string();
            assert!(
                error.contains(path.to_str().unwrap()) && error.contains(field),
                "{error}"
            );
            assert_eq!(fake.calls(), 1, "{field}");
            assert!(!record_path(&output, "plan-17.2.json").exists());
        }
        fs::write(&path, original).unwrap();
        Evaluation::prepare(&settings, &cases)
            .unwrap()
            .run(&gpt(&fake))
            .unwrap();
        assert_eq!(fake.calls(), 2);
    }

    #[test]
    fn resume_rejects_a_different_reasoning_effort_before_calling() {
        let db = TestDb::new();
        let output = output(&db);
        let cases = all_cases().unwrap();
        let fake = Fake::new(|_, _| Ok(reply("{}")));
        let model = GenerationModel::ClaudeHaiku55;
        let generators = [(model, &fake as &dyn Generator)];
        let initial = settings(
            &output,
            &[
                (MODELS_VAR, model.model_id()),
                (CASES, "plan-17,contents-01"),
                (EFFORT, "xhigh"),
            ],
        )
        .unwrap();
        Evaluation::prepare(&initial, &cases)
            .unwrap()
            .run(&generators)
            .unwrap();
        let model_dir = output.join(model.model_id());
        let path = model_dir.join("contents-01.1.json");
        let record: Value = read_json(&path).unwrap();
        assert_eq!(record["model"]["reasoningEffort"], "xhigh");
        assert_eq!(fake.calls(), 2);

        let resumed = settings(
            &output,
            &[
                (MODELS_VAR, model.model_id()),
                (CASES, "plan-17,contents-01"),
                (REPEATS, "2"),
            ],
        )
        .unwrap();
        let error = Evaluation::prepare(&resumed, &cases)
            .and_then(|evaluation| evaluation.run(&generators))
            .unwrap_err()
            .to_string();
        assert!(error.contains(path.to_str().unwrap()), "{error}");
        assert!(error.contains("model.reasoningEffort"), "{error}");
        assert_eq!(fake.calls(), 2);
        assert!(!model_dir.join("plan-17.2.json").exists());
        assert!(!model_dir.join("contents-01.2.json").exists());
        assert_eq!(read_json::<Value>(&path).unwrap(), record);
    }

    #[test]
    fn records_reasoning_effort_with_only_anthropic_selected() {
        let db = TestDb::new();
        let output = output(&db);
        let cases = all_cases().unwrap();
        let model = GenerationModel::ClaudeHaiku55;
        for effort in [None, Some("high")] {
            let output = output.join(effort.unwrap_or("default"));
            let mut options = [
                (MODELS_VAR, model.model_id()),
                (CASES, "plan-17,contents-01"),
            ]
            .to_vec();
            if let Some(effort) = effort {
                options.push((EFFORT, effort));
            }
            let settings = settings(&output, &options).unwrap();
            let fake = Fake::new(|_, request| match request.stage {
                Stage::Plan => Ok(reply(r#"{"claims":[]}"#)),
                Stage::Contents => Ok(reply(r#"{"topics":[],"entities":[]}"#)),
                Stage::Entity => panic!("unexpected Entity request"),
            });
            let generators = [(model, &fake as &dyn Generator)];
            for _ in 0..2 {
                Evaluation::prepare(&settings, &cases)
                    .unwrap()
                    .run(&generators)
                    .unwrap();
                assert_eq!(fake.calls(), 2);
            }
            for (id, stage, default) in [
                ("plan-17", Stage::Plan, "xhigh"),
                ("contents-01", Stage::Contents, "medium"),
            ] {
                let path = output.join(model.model_id()).join(format!("{id}.1.json"));
                let record: Value = read_json(&path).unwrap();
                assert_eq!(record["case"]["stage"], stage.as_str());
                assert_eq!(
                    record["model"]["reasoningEffort"],
                    effort.unwrap_or(default)
                );
            }
        }
    }

    #[test]
    fn invalid_settings_and_call_limit_prevent_any_calls() {
        let db = TestDb::new();
        let output = output(&db);
        let cases = all_cases().unwrap();
        let fake = Fake::new(|_, _| Ok(reply(r#"{"claims":[]}"#)));
        for (name, value) in [
            (OUTPUT, ""),
            (MODE, "send"),
            (MODELS_VAR, "gpt-6-luna,other"),
            (MODELS_VAR, ""),
            (EFFORT, ""),
            (EFFORT, "minimal"),
            (REPEATS, "0"),
            (REPEATS, "11"),
            (PARALLEL, "0"),
            (PARALLEL, "9"),
            (MAX_CALLS, "-1"),
            (CASES, "plan-17,plan-16/missing"),
            (CASES, ""),
        ] {
            let error = settings(&output, &[(name, value)])
                .and_then(|settings| Evaluation::prepare(&settings, &cases)?.run(&gpt(&fake)))
                .unwrap_err()
                .to_string();
            assert!(error.contains(name), "{error}");
        }
        let settings = settings(
            &output,
            &[
                (MODELS_VAR, "gpt-6-luna"),
                (CASES, "plan-16"),
                (REPEATS, "2"),
                (MAX_CALLS, "3"),
            ],
        )
        .unwrap();
        let error = Evaluation::prepare(&settings, &cases)
            .unwrap()
            .run(&gpt(&fake))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(&format!("4 pending calls exceed {MAX_CALLS}=3")),
            "{error}"
        );
        assert_eq!(fake.calls(), 0);
        assert!(!output.exists());
    }

    #[test]
    fn key_errors_name_the_selected_environment_variable_without_echoing_values() {
        for (model, key) in [
            (GenerationModel::Gpt6Luna, "OPENAI_API_KEY"),
            (GenerationModel::ClaudeHaiku55, "ANTHROPIC_API_KEY"),
        ] {
            let missing = api_key(model, |name| {
                assert_eq!(name, key);
                Ok(None)
            })
            .unwrap_err()
            .to_string();
            assert!(missing.contains(key), "{missing}");
            let invalid = "example invalid secret";
            let error = api_key(model, |name| {
                assert_eq!(name, key);
                Ok(Some(invalid.to_owned()))
            })
            .unwrap_err()
            .to_string();
            assert!(error.contains(key) && !error.contains(invalid), "{error}");
        }
    }

    #[test]
    fn oversized_calls_are_skipped_per_model_before_applying_the_call_limit() {
        let db = TestDb::new();
        let output = output(&db);
        let settings = settings(
            &output,
            &[(CASES, "plan-17"), (REPEATS, "2"), (MAX_CALLS, "2")],
        )
        .unwrap();
        let cases = all_cases().unwrap();
        let evaluation = Evaluation::prepare(&settings, &cases).unwrap();
        let request = &evaluation.cases.values().next().unwrap().request;
        let size = u32::try_from(
            request.instructions.len() + request.input.len() + request.response_schema.len(),
        )
        .unwrap();
        let gpt = Fake {
            input_limit_bytes: size,
            ..Fake::new(|_, _| Ok(reply(r#"{"claims":[]}"#)))
        };
        let haiku = Fake {
            input_limit_bytes: size - 1,
            ..Fake::new(|_, _| panic!("oversized request was sent"))
        };
        let haiku_model = GenerationModel::ClaudeHaiku55;
        evaluation
            .run(&[(GenerationModel::Gpt6Luna, &gpt), (haiku_model, &haiku)])
            .unwrap();
        assert_eq!((gpt.calls(), haiku.calls()), (2, 0));
        assert_eq!(load_records(&settings).unwrap().len(), 2);
        assert!(!output.join(haiku_model.model_id()).exists());

        let summary: Value = read_json(&output.join("summary.json")).unwrap();
        assert_eq!(summary["rows"][0]["modelId"], haiku_model.model_id());
        assert_eq!(summary["rows"][0]["skipped"], 2);
        assert_eq!(summary["rows"][0]["records"], 0);
        assert_eq!(summary["models"][0]["skipped"], 2);
        assert_eq!(summary["models"][0]["calls"], 0);
        assert_eq!(summary["rows"][1]["skipped"], 0);
        assert_eq!(summary["models"][1]["skipped"], 0);
    }

    #[test]
    fn failed_unsaveable_and_unmatched_calls_are_counted_but_cancelled_calls_are_not() {
        let db = TestDb::new();
        let output = output(&db);
        let settings = settings(
            &output,
            &[
                (MODELS_VAR, "gpt-6-luna"),
                (CASES, "plan-17"),
                (REPEATS, "5"),
                (PARALLEL, "1"),
            ],
        )
        .unwrap();
        let cases = all_cases().unwrap();
        let fake = Fake::new(|call, _| match call {
            0 => Err(ApiError {
                kind: ApiErrorKind::HttpStatus(429),
                usage: TokenUsage {
                    input_tokens: Some(3),
                    ..TokenUsage::default()
                },
            }),
            1 => Ok(reply(r#"{"claims":[{}]}"#)),
            2 => Ok(reply(
                json!({"claims":[plan_claim("c1", "A claim", &["m1"])]}).to_string(),
            )),
            3 => Err(ApiErrorKind::Cancelled.into()),
            4 => Ok(reply(r#"{"claims":[]}"#)),
            _ => panic!("unexpected extra call {call}"),
        });
        Evaluation::prepare(&settings, &cases)
            .unwrap()
            .run(&gpt(&fake))
            .unwrap();
        assert_eq!(fake.calls(), 5);
        let stored = |repeat| {
            read_json::<Value>(&record_path(&output, &format!("plan-17.{repeat}.json"))).unwrap()
        };
        let failed = stored(1);
        assert_eq!(
            failed["outcome"],
            json!({"status":"failed","kind":"http_status","httpStatus":429})
        );
        assert_eq!(failed["usage"]["inputTokens"], 3);
        assert_eq!(
            failed["checks"],
            json!({"saveable":null,"expect":null,"expectPassed":null})
        );
        assert_eq!(
            stored(2)["checks"],
            json!({"saveable":false,"expect":null,"expectPassed":null})
        );
        assert_eq!(
            stored(2)["outcome"],
            json!({"status":"completed","text":r#"{"claims":[{}]}"#,"stopReason":null})
        );
        let unmatched = stored(3);
        assert_eq!(unmatched["checks"]["saveable"], true);
        assert_eq!(unmatched["checks"]["expectPassed"], false);
        assert_eq!(
            unmatched["checks"]["expect"][0]["reason"],
            "expected zero Claims, got 1"
        );
        assert!(!record_path(&output, "plan-17.4.json").exists());
        assert_eq!(stored(5)["checks"]["expectPassed"], true);
        let summary: Value = read_json(&output.join("summary.json")).unwrap();
        assert_eq!(
            summary,
            json!({
                "rows":[{"providerId":"openai","modelId":"gpt-6-luna","reasoningEffort":"medium","id":"plan-17","variant":null,
                    "records":4,"skipped":0,"failedCalls":1,"unsaveableResponses":1,"expectFailed":1,"expectNotEvaluated":2}],
                "models":[{"providerId":"openai","modelId":"gpt-6-luna","reasoningEffort":"medium","calls":4,"skipped":0,"failures":{"http_status":1},
                    "usage":{"inputTokens":39,"outputTokens":null,"cachedInputTokens":null,"reasoningOutputTokens":null}}]
            })
        );
        Evaluation::prepare(&settings, &cases)
            .unwrap()
            .list()
            .unwrap();
        let summary: Value = read_json(&output.join("summary.json")).unwrap();
        assert_eq!(summary["upcomingCalls"], 1);
        assert_eq!(summary["models"][0]["upcomingCalls"], 1);
    }

    #[test]
    fn parallel_calls_record_each_case_model_and_repeat_once() {
        let db = TestDb::new();
        let output = output(&db);
        let settings = settings(
            &output,
            &[
                (CASES, "plan-16/after,plan-17"),
                (REPEATS, "2"),
                (PARALLEL, "4"),
            ],
        )
        .unwrap();
        let cases = all_cases().unwrap();
        let (started, started_rx) = mpsc::channel::<mpsc::Sender<()>>();
        let timeout = Duration::from_secs(5);
        let generate = |_: usize, request: &LlmRequest| {
            let (proceed, proceed_rx) = mpsc::channel();
            started.send(proceed).expect("report the in-flight call");
            proceed_rx
                .recv_timeout(timeout)
                .expect("release the in-flight call");
            if request.input.contains("北門") {
                Ok(reply(
                    json!({"claims":[plan_claim("c1", "北門は閉鎖中です", &["m1"])]}).to_string(),
                ))
            } else {
                Ok(reply(r#"{"claims":[]}"#))
            }
        };
        let gpt = Fake::new(generate);
        let haiku = Fake::new(generate);
        let generators = [
            (GenerationModel::Gpt6Luna, &gpt as &dyn Generator),
            (GenerationModel::ClaudeHaiku55, &haiku as &dyn Generator),
        ];
        let evaluation = Evaluation::prepare(&settings, &cases).unwrap();
        thread::scope(|scope| {
            let worker = scope.spawn(|| evaluation.run(&generators));
            for _ in 0..2 {
                let in_flight: Vec<_> = (0..4)
                    .map(|_| {
                        started_rx
                            .recv_timeout(timeout)
                            .expect("four simultaneous calls")
                    })
                    .collect();
                for proceed in in_flight {
                    proceed.send(()).expect("release all four calls");
                }
            }
            worker.join().expect("evaluation did not panic").unwrap();
        });
        assert_eq!((gpt.calls(), haiku.calls()), (4, 4));
        let stored = load_records(&settings).unwrap();
        assert_eq!(stored.len(), 8);
        for record in stored.values() {
            assert_eq!(record.checks.saveable, Some(true));
            assert_eq!(record.checks.expect_passed, Some(true));
            assert!((1..=2).contains(&record.repeat));
        }
        for (key, prepared) in &evaluation.cases {
            for &(model, _) in &generators {
                for repeat in 1..=2 {
                    let record: Value =
                        read_json(&key.path(&output, model.model_id(), repeat)).unwrap();
                    assert_eq!(record["input"], prepared.request.input);
                    assert_eq!(record["case"]["id"], key.id);
                    assert_eq!(record["case"]["variant"], json!(key.variant));
                    assert_eq!(
                        record["model"],
                        json!(settings.model(model, prepared.request.stage))
                    );
                    assert_eq!(record["repeat"], repeat);
                    assert_eq!(
                        record["outcome"]["text"].as_str().unwrap().contains("北門"),
                        key.id == "plan-16"
                    );
                }
            }
        }
    }

    #[test]
    fn effort_label_names_the_common_effort_and_each_exception() {
        let db = TestDb::new();
        let output = output(&db);
        let defaults = settings(&output, &[]).unwrap();
        let label = |model| effort_label(|stage| defaults.reasoning_effort(model, stage));
        assert_eq!(label(GenerationModel::Gpt6Luna), "medium");
        assert_eq!(
            label(GenerationModel::ClaudeHaiku55),
            "medium (plan: xhigh)"
        );
        let overridden = settings(&output, &[(EFFORT, "max")]).unwrap();
        assert_eq!(
            effort_label(|stage| overridden.reasoning_effort(GenerationModel::ClaudeHaiku55, stage)),
            "max"
        );
        assert_eq!(effort_label(|_| None), "-");
    }

    #[test]
    fn list_selects_stage_item_and_variant_without_double_counting() {
        let db = TestDb::new();
        let output = output(&db);
        let cases = all_cases().unwrap();
        let defaults = settings(&output, &[]).unwrap();
        assert!(defaults.mode == Mode::List);
        for (model, efforts) in [
            (GenerationModel::Gpt6Luna, ["medium", "medium", "medium"]),
            (
                GenerationModel::ClaudeHaiku55,
                ["xhigh", "medium", "medium"],
            ),
        ] {
            for (stage, expected) in Stage::ALL.into_iter().zip(efforts) {
                assert_eq!(defaults.reasoning_effort(model, stage), Some(expected));
            }
        }
        assert_eq!(defaults.max_calls, 250);
        let evaluation = Evaluation::prepare(&defaults, &cases).unwrap();
        assert_eq!(evaluation.selected.len(), cases.len());
        let pending = evaluation
            .pending(|model, stage| Some(model.input_limit_bytes(stage)))
            .unwrap();
        assert_eq!(pending.jobs.len(), cases.len() * 2 - 9);

        let settings = settings(
            &output,
            &[
                (CASES, "plan, common, plan-16, plan-16/after"),
                (EFFORT, "max"),
            ],
        )
        .unwrap();
        let evaluation = Evaluation::prepare(&settings, &cases).unwrap();
        let selected = cases
            .iter()
            .filter(|case| case.stage == Stage::Plan || case.id.starts_with("common-"))
            .count();
        assert_eq!(evaluation.selected.len(), selected);
        let selected_pending = evaluation
            .pending(|model, stage| Some(model.input_limit_bytes(stage)))
            .unwrap();
        evaluation.list().unwrap();
        let requests = fs::read_to_string(output.join("requests.jsonl")).unwrap();
        let lines: Vec<Value> = requests
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), selected_pending.jobs.len());
        for (line, job) in lines.iter().zip(&selected_pending.jobs) {
            let prepared = &evaluation.cases[job.case];
            assert_eq!(line["case"]["id"], job.case.id);
            assert_eq!(line["case"]["variant"], json!(job.case.variant));
            assert_eq!(line["case"]["stage"], prepared.request.stage.as_str());
            assert_eq!(line["model"], json!(job.model));
            assert_eq!(line["repeat"], job.repeat);
            assert_eq!(line["promptFingerprint"], prepared.prompt_fingerprint);
            assert_eq!(line["inputSha256"], prepared.input_sha256);
            assert_eq!(line["input"], prepared.request.input);
            assert!(line.as_object().unwrap().keys().all(|key| {
                [
                    "case",
                    "model",
                    "repeat",
                    "promptFingerprint",
                    "inputSha256",
                    "input",
                ]
                .contains(&key.as_str())
            }));
        }
        let summary: Value = read_json(&output.join("summary.json")).unwrap();
        assert_eq!(summary["upcomingCalls"], 2 * selected - 9);
        assert_eq!(summary["models"][0]["upcomingCalls"], selected - 9);
        assert_eq!(summary["models"][1]["upcomingCalls"], selected);
        assert_eq!(summary["models"][0]["skipped"], 9);
        assert_eq!(summary["models"][1]["skipped"], 0);
        assert_eq!(summary["models"][0]["reasoningEffort"], "max");
        assert_eq!(summary["models"][1]["reasoningEffort"], "max");
        let rows = summary["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 2 * selected);
        assert!(rows.iter().all(|row| row["records"] == 0));
        let skipped: Vec<_> = rows.iter().filter(|row| row["skipped"] != 0).collect();
        let expected = [
            ("plan-26", "m"),
            ("plan-27", "m"),
            ("plan-27", "s"),
            ("plan-28", "m"),
            ("plan-28", "s"),
            ("plan-29", "m"),
            ("plan-29", "s"),
            ("plan-30", "m"),
            ("plan-30", "s"),
        ];
        assert_eq!(skipped.len(), expected.len());
        for (row, (id, variant)) in skipped.into_iter().zip(expected) {
            assert_eq!(row["modelId"], "claude-haiku-5-5");
            assert_eq!(row["id"], id);
            assert_eq!(row["variant"], variant);
            assert_eq!(row["skipped"], 1);
        }
    }
}
