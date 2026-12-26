//! HTTP adapters for generation LLMs.

mod batch_http;
use std::time::Duration;

use serde_json::{Map, Value, json};
use url::Url;

use super::batch::BatchReply;
use super::transport::{self, Auth, Post};
use super::{ApiError, ApiErrorKind, ApiKey, Generator, Reply, TokenUsage, unless_cancelled};
use crate::hash::FieldHasher;
use crate::{Cancel, GeneratorId, LlmRequest, Stage};

const PROBE_INSTRUCTIONS: &str = r#"Return exactly the JSON object {"ok":true}."#;
const PROBE_INPUT: &str = "Return the JSON object now.";
const PROBE_SCHEMA: &str = r#"{"type":"object","properties":{"ok":{"type":"boolean","enum":[true]}},"required":["ok"],"additionalProperties":false}"#;

/// Raise when the request body, headers, or schema conversion change; the request-body tests pin them.
const REQUEST_REVISION: i64 = 1;

/// A model and endpoint supported by the built-in HTTP generator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum GenerationModel {
    /// GPT-6 Luna via `OpenAI` Chat Completions.
    Gpt6Luna,
    /// Claude Haiku 5.5 via the Anthropic Messages API.
    ClaudeHaiku55,
}

const ANTHROPIC_VERSION: &str = "2026-10-21";

impl GenerationModel {
    /// The Provider identifier to use in an LLM usage record.
    #[must_use]
    pub const fn provider_id(self) -> &'static str {
        self.spec().format.provider_id()
    }

    /// The model identifier to use in an LLM usage record.
    #[must_use]
    pub const fn model_id(self) -> &'static str {
        self.spec().model_id
    }

    /// The provider-specific base URL before the generation request path is
    /// appended (for example, `OpenAI` includes `/v1` while Anthropic does not).
    ///
    /// Intended for display and destination checks rather than uniform path
    /// concatenation; parse as a URL when comparing origins.
    #[must_use]
    pub const fn endpoint(self) -> &'static str {
        self.spec().endpoint
    }

    /// The per-request timeout for a single synchronous HTTP generation call,
    /// from sending the request through reading the response body.
    ///
    /// This does not apply to batch requests or to an entire [`crate::Core::run_llm_step`]
    /// invocation, which may issue a second confirmation call.
    #[must_use]
    pub const fn timeout(self) -> Duration {
        self.spec().timeout
    }

    /// The environment variable that usually holds the Provider's API key,
    /// such as `OPENAI_API_KEY`, for a caller whose settings name none.
    ///
    /// `core` does not look up API keys in the environment; the caller reads
    /// the variable and passes the key to [`HttpGenerator::new`] as an [`ApiKey`].
    #[must_use]
    pub const fn default_api_key_env(self) -> &'static str {
        self.spec().format.default_api_key_env()
    }

    pub(crate) const fn reasoning_effort(self, stage: Stage) -> Option<&'static str> {
        let efforts = &self.spec().reasoning_effort;
        match stage {
            Stage::Plan => efforts.plan,
            Stage::Contents => efforts.contents,
            Stage::Entity => efforts.entity,
        }
    }

    #[cfg(test)]
    pub(crate) fn sends_reasoning_effort(self) -> bool {
        Stage::ALL
            .into_iter()
            .any(|stage| self.reasoning_effort(stage).is_some())
    }

    pub(crate) const fn input_limit_bytes(self, stage: Stage) -> u32 {
        let spec = self.spec();
        match (stage, spec.plan_input_limit_bytes) {
            (Stage::Plan, Some(limit)) => limit,
            _ => spec.input_limit_bytes,
        }
    }

    const fn spec(self) -> &'static ModelSpec {
        match self {
            Self::Gpt6Luna => &GPT_6_LUNA,
            Self::ClaudeHaiku55 => &CLAUDE_HAIKU_55,
        }
    }
}

#[derive(Clone, Copy)]
enum RequestFormat {
    OpenAiChatCompletions,
    AnthropicMessages { max_tokens: u32 },
}

impl RequestFormat {
    const fn provider_id(self) -> &'static str {
        match self {
            Self::OpenAiChatCompletions => "openai",
            Self::AnthropicMessages { .. } => "anthropic",
        }
    }

    const fn default_api_key_env(self) -> &'static str {
        match self {
            Self::OpenAiChatCompletions => "OPENAI_API_KEY",
            Self::AnthropicMessages { .. } => "ANTHROPIC_API_KEY",
        }
    }

    fn url(self, endpoint: &str) -> Url {
        let path = match self {
            Self::OpenAiChatCompletions => "/chat/completions",
            Self::AnthropicMessages { .. } => "/v1/messages",
        };
        Url::parse(&format!("{endpoint}{path}")).expect("generation endpoint must form a valid URL")
    }
}

/// The effort sent for each stage; `None` sends no effort field.
struct StageEfforts {
    plan: Option<&'static str>,
    contents: Option<&'static str>,
    entity: Option<&'static str>,
}

struct ModelSpec {
    format: RequestFormat,
    endpoint: &'static str,
    model_id: &'static str,
    reasoning_effort: StageEfforts,
    input_limit_bytes: u32,
    plan_input_limit_bytes: Option<u32>,
    response_limit_bytes: usize,
    timeout: Duration,
}

impl ModelSpec {
    fn generator_id(
        &self,
        effort: Option<&str>,
        input_limit_bytes: u32,
        request_revision: i64,
    ) -> GeneratorId {
        let max_tokens = match self.format {
            RequestFormat::OpenAiChatCompletions => None,
            RequestFormat::AnthropicMessages { max_tokens } => Some(i64::from(max_tokens)),
        };
        GeneratorId::from_bytes(
            FieldHasher::new("http-generator")
                .text(self.format.provider_id())
                .text(self.model_id)
                .optional(effort.map(str::as_bytes))
                .optional_int(max_tokens)
                .int(i64::from(input_limit_bytes))
                .int(request_revision)
                .finish(),
        )
    }
}

const GPT_6_LUNA: ModelSpec = ModelSpec {
    format: RequestFormat::OpenAiChatCompletions,
    endpoint: "https://api.openai.com/v1",
    model_id: "gpt-6-luna",
    reasoning_effort: StageEfforts {
        plan: Some("medium"),
        contents: Some("medium"),
        entity: Some("medium"),
    },
    input_limit_bytes: 256 * 1024,
    plan_input_limit_bytes: Some(128 * 1024),
    response_limit_bytes: 16 * 1024 * 1024,
    timeout: Duration::from_secs(600),
};

const CLAUDE_HAIKU_55: ModelSpec = ModelSpec {
    format: RequestFormat::AnthropicMessages {
        max_tokens: 128_000,
    },
    endpoint: "https://api.anthropic.com",
    model_id: "claude-haiku-5-5",
    reasoning_effort: StageEfforts {
        plan: Some("xhigh"),
        contents: Some("medium"),
        entity: Some("medium"),
    },
    input_limit_bytes: 48 * 1024,
    plan_input_limit_bytes: None,
    response_limit_bytes: 16 * 1024 * 1024,
    timeout: Duration::from_secs(600),
};

/// An HTTP [`Generator`] for the supported [`GenerationModel`] choices.
///
/// HTTP calls block the calling thread. On Tokio, call from
/// `tokio::task::spawn_blocking`.
///
/// Pass the model's reply text and generator ID to [`crate::Core::complete_llm_request`] for
/// validation. [`crate::Core::lease_llm_requests`] supplies a valid JSON schema.
/// A caller who builds an [`LlmRequest`] with malformed schema JSON gets
/// [`ApiErrorKind::InvalidResponse`].
///
/// For Anthropic structured output, this adapter removes unsupported schema
/// constraints before sending. [`crate::Core::complete_llm_request`] checks those
/// constraints when saving and rejects malformed JSON from truncated replies.
///
/// # Panics
/// HTTP calls panic when made directly from a Tokio runtime thread.
#[derive(Clone, Debug)]
pub struct HttpGenerator {
    model: GenerationModel,
    api_key: ApiKey,
    base: Url,
    url: Url,
    #[cfg(test)]
    reasoning_effort_override: Option<&'static str>,
}

impl HttpGenerator {
    /// Uses the endpoint and limits fixed by `model`, with its Provider's API key.
    ///
    /// # Panics
    /// Panics if the built-in model endpoint is not a valid URL.
    #[must_use]
    pub fn new(model: GenerationModel, api_key: ApiKey) -> Self {
        let spec = model.spec();
        Self {
            model,
            api_key,
            base: Url::parse(spec.endpoint).expect("valid model endpoint"),
            url: spec.format.url(spec.endpoint),
            #[cfg(test)]
            reasoning_effort_override: None,
        }
    }

    #[cfg(test)]
    fn new_for_test(model: GenerationModel, api_key: ApiKey, endpoint: &str) -> Self {
        Self {
            base: Url::parse(endpoint).expect("valid test endpoint"),
            url: model.spec().format.url(endpoint),
            ..Self::new(model, api_key)
        }
    }

    #[cfg(test)]
    pub(crate) fn with_reasoning_effort_for_test(mut self, effort: &'static str) -> Self {
        assert!(
            self.model.sends_reasoning_effort(),
            "{} does not send reasoning_effort",
            self.model.model_id(),
        );
        self.reasoning_effort_override = Some(effort);
        self
    }

    /// The model selected for this generator.
    #[must_use]
    pub fn model(&self) -> GenerationModel {
        self.model
    }

    /// Provider identifier recorded with usage.
    #[must_use]
    pub fn provider_id(&self) -> &str {
        self.model.provider_id()
    }

    /// Model identifier recorded with usage.
    #[must_use]
    pub fn model_id(&self) -> &str {
        self.model.model_id()
    }

    /// Maximum input size in bytes for this stage.
    #[must_use]
    pub fn input_limit_bytes(&self, stage: Stage) -> u32 {
        self.model.input_limit_bytes(stage)
    }

    /// Identifier of the generation settings for this stage, shared by both delivery modes.
    #[must_use]
    pub fn generator_id(&self, stage: Stage) -> GeneratorId {
        self.model.spec().generator_id(
            self.reasoning_effort(stage),
            self.input_limit_bytes(stage),
            REQUEST_REVISION,
        )
    }

    /// Checks that the endpoint returns the requested JSON object.
    ///
    /// # Errors
    /// Propagates generation errors. A reply other than `{"ok":true}`
    /// yields [`ApiErrorKind::InvalidResponse`] with the reported token counts.
    pub fn probe(&self, cancel: &Cancel) -> Result<(), ApiError> {
        // Send the connection probe as a plan request, with the plan effort.
        let stage = Stage::Plan;
        let request = LlmRequest {
            stage,
            input_limit_bytes: self.input_limit_bytes(stage),
            instructions: PROBE_INSTRUCTIONS,
            input: PROBE_INPUT.to_owned(),
            response_schema: PROBE_SCHEMA,
        };
        let checked = self.generate(&request, cancel).and_then(|reply| {
            if serde_json::from_str::<Value>(&reply.text)
                .is_ok_and(|value| value == json!({"ok": true}))
            {
                Ok(())
            } else {
                Err(ApiError {
                    kind: ApiErrorKind::InvalidResponse,
                    usage: reply.usage,
                })
            }
        });
        unless_cancelled(cancel, checked)
    }

    /// Sends `request` once; [`Generator::generate`] applies the cancellation flag.
    fn send(&self, request: &LlmRequest, cancel: &Cancel) -> Result<Reply, ApiError> {
        let spec = self.model.spec();
        let schema = serde_json::from_str(request.response_schema)
            .map_err(|_| ApiErrorKind::InvalidResponse)?;
        let body = self.request_body(request, schema);

        let (auth, headers) = match spec.format {
            RequestFormat::OpenAiChatCompletions => (Auth::Bearer(&self.api_key), &[][..]),
            RequestFormat::AnthropicMessages { .. } => (
                Auth::XApiKey(&self.api_key),
                &[("anthropic-version", ANTHROPIC_VERSION)][..],
            ),
        };
        let bytes = transport::post_json(
            Post {
                url: &self.url,
                body,
                auth,
                headers,
                timeout: spec.timeout,
                limit: spec.response_limit_bytes,
            },
            cancel,
        )?;
        read_reply(spec.format, &bytes, self.generator_id(request.stage))
    }

    fn reasoning_effort(&self, stage: Stage) -> Option<&'static str> {
        let effort = self.model.reasoning_effort(stage);
        #[cfg(test)]
        let effort = self.reasoning_effort_override.or(effort);
        effort
    }

    fn request_body(&self, request: &LlmRequest, schema: Value) -> String {
        let spec = self.model.spec();
        let effort = self.reasoning_effort(request.stage);
        match spec.format {
            RequestFormat::OpenAiChatCompletions => {
                let mut body = json!({
                    "model": spec.model_id,
                    "messages": [
                        {"role": "system", "content": request.instructions},
                        {"role": "user", "content": request.input},
                    ],
                    "stream": false,
                    "response_format": {
                        "type": "json_schema",
                        "json_schema": {"name": "generation_response", "strict": true, "schema": schema},
                    },
                });
                if let Some(effort) = effort {
                    body["reasoning_effort"] = json!(effort);
                }
                body.to_string()
            }
            RequestFormat::AnthropicMessages { max_tokens } => {
                anthropic_request_body(spec.model_id, max_tokens, request, schema, effort)
            }
        }
    }
}

impl Generator for HttpGenerator {
    fn provider_id(&self) -> &str {
        self.provider_id()
    }

    fn model_id(&self) -> &str {
        self.model_id()
    }

    fn input_limit_bytes(&self, stage: Stage) -> u32 {
        self.input_limit_bytes(stage)
    }

    fn generator_id(&self, stage: Stage) -> GeneratorId {
        self.generator_id(stage)
    }

    fn generate(&self, request: &LlmRequest, cancel: &Cancel) -> Result<Reply, ApiError> {
        unless_cancelled(cancel, Ok(()))?;
        if request.input_limit_bytes != self.input_limit_bytes(request.stage) {
            return Err(ApiError::new(ApiErrorKind::InputLimitMismatch));
        }
        unless_cancelled(cancel, self.send(request, cancel))
    }
}

/// Builds the ordered Messages API request and filters the schema keywords its
/// structured output does not accept. The omitted constraints remain checked
/// by `Core::complete_llm_request` when it saves the response.
fn anthropic_request_body(
    model: &str,
    max_tokens: u32,
    request: &LlmRequest,
    schema: Value,
    effort: Option<&str>,
) -> String {
    let mut body = json!({
        "model": model,
        "max_tokens": max_tokens,
        "system": [{
            "type": "text",
            "text": request.instructions,
            "cache_control": {"type": "ephemeral"},
        }],
        "messages": [{"role": "user", "content": request.input}],
        "thinking": {"type": "adaptive"},
        "output_config": {"format": {"type": "json_schema", "schema": anthropic_schema(schema)}},
    });
    if let Some(effort) = effort {
        body["output_config"]["effort"] = json!(effort);
    }
    body.to_string()
}

/// Removes Anthropic structured-output-unsupported schema constraints.
/// `properties`, `patternProperties`, `$defs`, and `definitions` contain
/// schemas keyed by names, so their keys are preserved while their values are
/// processed. Schema-valued fields are processed recursively; data-valued
/// fields (`const`, `enum`, `default`, and `examples`) are left as-is.
/// Constraints removed here are checked by `Core::complete_llm_request` when the
/// response is saved.
fn anthropic_schema(schema: Value) -> Value {
    let Value::Object(object) = schema else {
        return schema;
    };

    let mut filtered = Map::new();
    for (key, mut value) in object {
        if matches!(
            key.as_str(),
            "minLength"
                | "maxLength"
                | "minimum"
                | "maximum"
                | "exclusiveMinimum"
                | "exclusiveMaximum"
                | "multipleOf"
                | "maxItems"
        ) {
            continue;
        }
        if key == "minItems" && value.as_u64().is_some_and(|count| count >= 2) {
            continue;
        }

        if matches!(
            key.as_str(),
            "properties" | "patternProperties" | "$defs" | "definitions"
        ) {
            if let Value::Object(schemas) = &mut value {
                for child in schemas.values_mut() {
                    *child = anthropic_schema(std::mem::take(child));
                }
            }
        } else if !matches!(key.as_str(), "const" | "enum" | "default" | "examples") {
            value = match value {
                Value::Array(values) => {
                    Value::Array(values.into_iter().map(anthropic_schema).collect())
                }
                value => anthropic_schema(value),
            };
        }

        filtered.insert(key, value);
    }
    Value::Object(filtered)
}

fn read_reply(
    format: RequestFormat,
    bytes: &[u8],
    generator_id: GeneratorId,
) -> Result<Reply, ApiError> {
    let text = std::str::from_utf8(bytes).map_err(|_| ApiErrorKind::InvalidResponse)?;
    let envelope: Value = serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(text))
        .map_err(|_| ApiErrorKind::InvalidResponse)?;
    let reply = read_reply_value(format, &envelope)?;
    Ok(Reply {
        text: reply.text,
        usage: reply.usage,
        stop_reason: reply.stop_reason,
        generator_id,
    })
}

fn read_reply_value(format: RequestFormat, envelope: &Value) -> Result<BatchReply, ApiError> {
    if !envelope.is_object() {
        return Err(ApiErrorKind::InvalidResponse.into());
    }

    let usage = reply_usage(format, envelope);
    let invalid = ApiError {
        kind: ApiErrorKind::InvalidResponse,
        usage,
    };
    if !envelope["error"].is_null() {
        return Err(invalid);
    }
    if matches!(format, RequestFormat::AnthropicMessages { .. }) {
        return read_anthropic_reply(envelope, usage);
    }
    let choice = &envelope["choices"][0];
    let text = choice["message"]["content"].as_str().ok_or(invalid)?;
    Ok(BatchReply {
        text: text.to_owned(),
        usage,
        stop_reason: choice["finish_reason"].as_str().map(str::to_owned),
    })
}

fn read_anthropic_reply(envelope: &Value, usage: TokenUsage) -> Result<BatchReply, ApiError> {
    let invalid = || ApiError {
        kind: ApiErrorKind::InvalidResponse,
        usage,
    };
    let Some(content) = envelope.get("content").and_then(Value::as_array) else {
        return Err(invalid());
    };

    let mut text = String::new();
    let mut found_text = false;
    for block in content {
        if block.get("type").and_then(Value::as_str) == Some("text") {
            let Some(part) = block.get("text").and_then(Value::as_str) else {
                return Err(invalid());
            };
            found_text = true;
            text.push_str(part);
        }
    }
    if !found_text {
        return Err(invalid());
    }

    Ok(BatchReply {
        text,
        usage,
        stop_reason: envelope["stop_reason"].as_str().map(str::to_owned),
    })
}

fn reply_usage(format: RequestFormat, envelope: &Value) -> TokenUsage {
    if matches!(format, RequestFormat::AnthropicMessages { .. }) {
        return anthropic_usage(envelope);
    }
    let counts = &envelope["usage"];
    TokenUsage {
        input_tokens: token_count(&counts["prompt_tokens"]),
        output_tokens: token_count(&counts["completion_tokens"]),
        cached_input_tokens: token_count(&counts["prompt_tokens_details"]["cached_tokens"]),
        reasoning_output_tokens: token_count(
            &counts["completion_tokens_details"]["reasoning_tokens"],
        ),
    }
}

fn anthropic_usage(envelope: &Value) -> TokenUsage {
    let usage = &envelope["usage"];
    let input_tokens = token_count(&usage["input_tokens"]).and_then(|input| {
        let cache_creation =
            token_count_or_zero_when_missing(usage, "cache_creation_input_tokens")?;
        let cache_read = token_count_or_zero_when_missing(usage, "cache_read_input_tokens")?;
        input
            .checked_add(cache_creation)?
            .checked_add(cache_read)
            .filter(|&total| total <= i64::MAX as u64)
    });

    TokenUsage {
        input_tokens,
        output_tokens: token_count(&usage["output_tokens"]),
        cached_input_tokens: token_count(&usage["cache_read_input_tokens"]),
        reasoning_output_tokens: token_count(&usage["output_tokens_details"]["thinking_tokens"]),
    }
}

/// A cache counter for the input total: missing and `null` count as zero.
fn token_count_or_zero_when_missing(object: &Value, key: &str) -> Option<u64> {
    match object.get(key) {
        None | Some(Value::Null) => Some(0),
        Some(value) => token_count(value),
    }
}

fn token_count(value: &Value) -> Option<u64> {
    value.as_u64().filter(|&count| count <= i64::MAX as u64)
}

#[cfg(test)]
mod tests;
