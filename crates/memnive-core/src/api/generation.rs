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
pub enum GenerationModel {
    /// GPT-6 Luna via OpenAI Chat Completions.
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
            Stage::Claim => efforts.claim,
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
    claim: Option<&'static str>,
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
        claim: Some("medium"),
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
        claim: Some("medium"),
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
        self.model.provider_id()
    }

    fn model_id(&self) -> &str {
        self.model.model_id()
    }

    fn input_limit_bytes(&self, stage: Stage) -> u32 {
        self.model.input_limit_bytes(stage)
    }

    fn generator_id(&self, stage: Stage) -> GeneratorId {
        self.model.spec().generator_id(
            self.reasoning_effort(stage),
            self.input_limit_bytes(stage),
            REQUEST_REVISION,
        )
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
    if matches!(format, RequestFormat::AnthropicMessages { .. }) {
        return read_anthropic_reply(envelope, usage);
    }
    let choice = &envelope["choices"][0];
    let text = choice["message"]["content"].as_str().ok_or(ApiError {
        kind: ApiErrorKind::InvalidResponse,
        usage,
    })?;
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
mod tests {
    use super::super::test_server::{Canned, TestServer};
    use super::*;
    use crate::testing::TestDb;
    use crate::{LlmInputRequest, LlmWorkQuery, TargetKey};

    const TEST_GENERATOR: GeneratorId = GeneratorId::from_bytes([0; 32]);
    const TEST_API_KEY: &str = "test-credential";
    const SCHEMA: &str = r#"{"type":"object","properties":{}}"#;
    const OPENAI_REQUEST_BODY: &str = concat!(
        r#"{"model":"gpt-6-luna","messages":[{"role":"system","content":"Rules"},{"role":"user","content":"Data"}],"stream":false,"#,
        r#""response_format":{"type":"json_schema","json_schema":{"name":"generation_response","strict":true,"schema":{"type":"object","properties":{}}}},"reasoning_effort":"medium"}"#,
    );
    const OPENAI_REPLY: &str = concat!(
        r#"{"choices":[{"message":{"content":" \tmodel output\n "},"finish_reason":"length"},"#,
        r#"{"message":{"content":"second choice"},"finish_reason":"stop"}],"usage":{"prompt_tokens":9223372036854775807,"#,
        r#""completion_tokens":7,"prompt_tokens_details":{"cached_tokens":3},"#,
        r#""completion_tokens_details":{"reasoning_tokens":2}}}"#,
    );
    const ANTHROPIC_REPLY: &str = concat!(
        r#"{"content":[{"type":"thinking","thinking":"hidden"},"#,
        r#"{"type":"text","text":"{\"claims\":"},{"type":"redacted_thinking"},"#,
        r#"{"type":"text","text":"[]}"}],"stop_reason":"end_turn","usage":{"#,
        r#""input_tokens":2227,"cache_creation_input_tokens":12,"#,
        r#""cache_read_input_tokens":4,"output_tokens":10,"#,
        r#""output_tokens_details":{"thinking_tokens":3}}}"#,
    );

    fn request(generator: &HttpGenerator, stage: Stage) -> LlmRequest {
        LlmRequest {
            stage,
            input_limit_bytes: generator.input_limit_bytes(stage),
            instructions: "Rules",
            input: "Data".to_owned(),
            response_schema: SCHEMA,
        }
    }

    fn generator(model: GenerationModel, server: &TestServer) -> HttpGenerator {
        let endpoint = match model {
            GenerationModel::Gpt6Luna => format!("{}/v1", server.url()),
            GenerationModel::ClaudeHaiku55 => server.url().to_owned(),
        };
        HttpGenerator::new_for_test(model, ApiKey::new(TEST_API_KEY).unwrap(), &endpoint)
    }

    #[test]
    fn generator_id_uses_stage_settings_and_ignores_endpoint_and_key() {
        let key = ApiKey::new(TEST_API_KEY).unwrap();
        let openai = HttpGenerator::new(GenerationModel::Gpt6Luna, key.clone());
        let anthropic = HttpGenerator::new(GenerationModel::ClaudeHaiku55, key.clone());
        let plan = openai.generator_id(Stage::Plan);
        let expected = |provider, model, effort: &str, max_tokens, input_limit| {
            GeneratorId::from_bytes(
                FieldHasher::new("http-generator")
                    .text(provider)
                    .text(model)
                    .optional(Some(effort.as_bytes()))
                    .optional_int(max_tokens)
                    .int(input_limit)
                    .int(REQUEST_REVISION)
                    .finish(),
            )
        };
        assert_eq!(
            plan,
            expected("openai", "gpt-6-luna", "medium", None, 128 * 1024)
        );
        assert_eq!(
            anthropic.generator_id(Stage::Plan),
            expected(
                "anthropic",
                "claude-haiku-5-5",
                "xhigh",
                Some(128_000),
                48 * 1024
            )
        );
        // Only the input limit changes across these OpenAI stages.
        assert_ne!(plan, openai.generator_id(Stage::Contents));
        // Only the effort changes across these Anthropic stages.
        assert_ne!(
            anthropic.generator_id(Stage::Plan),
            anthropic.generator_id(Stage::Contents)
        );
        let overridden = openai.clone().with_reasoning_effort_for_test("xhigh");
        assert_eq!(
            overridden.generator_id(Stage::Plan),
            expected("openai", "gpt-6-luna", "xhigh", None, 128 * 1024)
        );
        assert_ne!(plan, overridden.generator_id(Stage::Plan));
        let other_endpoint =
            HttpGenerator::new_for_test(openai.model(), key, "https://proxy.example/v1");
        let other_key = HttpGenerator::new(openai.model(), ApiKey::new("other-key").unwrap());
        assert_eq!(plan, other_endpoint.generator_id(Stage::Plan));
        assert_eq!(plan, other_key.generator_id(Stage::Plan));
    }

    #[test]
    fn generator_id_changes_with_model_max_tokens_and_request_revision() {
        let id =
            |spec: &ModelSpec, revision| spec.generator_id(Some("medium"), 48 * 1024, revision);
        let original = id(&CLAUDE_HAIKU_55, REQUEST_REVISION);
        let new_model = ModelSpec {
            model_id: "alternate-model",
            ..CLAUDE_HAIKU_55
        };
        let new_max_tokens = ModelSpec {
            format: RequestFormat::AnthropicMessages { max_tokens: 64_000 },
            ..CLAUDE_HAIKU_55
        };
        assert_ne!(original, id(&new_model, REQUEST_REVISION));
        assert_ne!(original, id(&new_max_tokens, REQUEST_REVISION));
        assert_ne!(original, id(&CLAUDE_HAIKU_55, REQUEST_REVISION + 1));
    }

    #[test]
    fn generate_returns_the_generator_id_for_the_request_stage() {
        for (model, body) in [
            (GenerationModel::Gpt6Luna, OPENAI_REPLY),
            (GenerationModel::ClaudeHaiku55, ANTHROPIC_REPLY),
        ] {
            let server = TestServer::start(vec![Canned::json(200, body)]);
            let generator = generator(model, &server);
            let request = request(&generator, Stage::Contents);
            let reply = generator.generate(&request, &Cancel::new()).unwrap();
            assert_eq!(reply.generator_id, generator.generator_id(request.stage));
            assert_ne!(reply.generator_id, generator.generator_id(Stage::Plan));
        }
    }

    #[test]
    fn supported_models_use_the_fixed_urls_and_usage_ids() {
        for (model, url, provider_id, model_id, api_key_env, plan_limit, other_limit, efforts) in [
            (
                GenerationModel::Gpt6Luna,
                "https://api.openai.com/v1/chat/completions",
                "openai",
                "gpt-6-luna",
                "OPENAI_API_KEY",
                128 * 1024,
                256 * 1024,
                ["medium", "medium", "medium", "medium"],
            ),
            (
                GenerationModel::ClaudeHaiku55,
                "https://api.anthropic.com/v1/messages",
                "anthropic",
                "claude-haiku-5-5",
                "ANTHROPIC_API_KEY",
                48 * 1024,
                48 * 1024,
                ["xhigh", "medium", "medium", "medium"],
            ),
        ] {
            let generator = HttpGenerator::new(model, ApiKey::new(TEST_API_KEY).unwrap());
            assert_eq!(generator.url.as_str(), url);
            assert_eq!(generator.model(), model);
            assert_eq!(generator.provider_id(), provider_id);
            assert_eq!(generator.model_id(), model_id);
            assert_eq!(model.default_api_key_env(), api_key_env);
            for ((stage, limit), effort) in [
                (Stage::Plan, plan_limit),
                (Stage::Contents, other_limit),
                (Stage::Entity, other_limit),
                (Stage::Claim, other_limit),
            ]
            .into_iter()
            .zip(efforts)
            {
                assert_eq!(
                    generator.input_limit_bytes(stage),
                    limit,
                    "{model_id} {stage:?}"
                );
                assert_eq!(
                    model.reasoning_effort(stage),
                    Some(effort),
                    "{model_id} {stage:?}"
                );
            }
        }
    }

    #[test]
    fn request_bodies_use_model_effort_or_test_override() {
        let body = |generator: &HttpGenerator, stage| -> Value {
            let request = request(generator, stage);
            let schema = serde_json::from_str(request.response_schema).unwrap();
            serde_json::from_str(&generator.request_body(&request, schema)).unwrap()
        };
        let key = ApiKey::new(TEST_API_KEY).unwrap();
        let openai = HttpGenerator::new(GenerationModel::Gpt6Luna, key.clone());
        let openai_body = body(&openai, Stage::Plan);
        assert_eq!(openai_body.to_string(), OPENAI_REQUEST_BODY);
        for field in [
            "temperature",
            "top_p",
            "seed",
            "verbosity",
            "max_completion_tokens",
        ] {
            assert!(openai_body.get(field).is_none(), "unexpected {field}");
        }
        let anthropic = HttpGenerator::new(GenerationModel::ClaudeHaiku55, key);
        let anthropic_body = body(&anthropic, Stage::Plan);
        assert_eq!(anthropic_body["max_tokens"], 128_000);
        assert_eq!(anthropic_body["thinking"], json!({"type": "adaptive"}));
        assert_eq!(anthropic_body["output_config"]["effort"], "xhigh");
        assert_eq!(
            anthropic_body["system"],
            json!([{"type": "text", "text": "Rules", "cache_control": {"type": "ephemeral"}}]),
        );
        for field in [
            "temperature",
            "top_p",
            "top_k",
            "effort",
            "reasoning_effort",
        ] {
            assert!(anthropic_body.get(field).is_none(), "unexpected {field}");
        }
        let openai_override = openai.clone().with_reasoning_effort_for_test("xhigh");
        let anthropic_override = anthropic.clone().with_reasoning_effort_for_test("high");
        for (stage, haiku_effort) in [
            (Stage::Plan, "xhigh"),
            (Stage::Contents, "medium"),
            (Stage::Entity, "medium"),
            (Stage::Claim, "medium"),
        ] {
            assert_eq!(
                body(&openai, stage)["reasoning_effort"],
                "medium",
                "{stage:?}"
            );
            assert_eq!(
                body(&anthropic, stage)["output_config"]["effort"],
                haiku_effort,
                "{stage:?}",
            );
            assert_eq!(
                body(&openai_override, stage)["reasoning_effort"],
                "xhigh",
                "{stage:?}"
            );
            assert_eq!(
                body(&anthropic_override, stage)["output_config"]["effort"],
                "high",
                "{stage:?}",
            );
        }
    }

    #[test]
    fn reads_provider_stop_reasons_verbatim() {
        for (format, response, reason) in [
            (GPT_6_LUNA.format, OPENAI_REPLY, "length"),
            (CLAUDE_HAIKU_55.format, ANTHROPIC_REPLY, "end_turn"),
        ] {
            let reply = read_reply(format, response.as_bytes(), TEST_GENERATOR).unwrap();
            assert_eq!(reply.stop_reason.as_deref(), Some(reason));
        }
    }

    #[test]
    fn missing_and_non_string_stop_reasons_are_none() {
        for (format, response) in [
            (
                GPT_6_LUNA.format,
                r#"{"choices":[{"message":{"content":"ok"}},{"finish_reason":"stop"}]}"#,
            ),
            (
                GPT_6_LUNA.format,
                r#"{"choices":[{"message":{"content":"ok"},"finish_reason":7}]}"#,
            ),
            (
                CLAUDE_HAIKU_55.format,
                r#"{"content":[{"type":"text","text":"ok"}]}"#,
            ),
            (
                CLAUDE_HAIKU_55.format,
                r#"{"content":[{"type":"text","text":"ok"}],"stop_reason":null}"#,
            ),
        ] {
            let reply = read_reply(format, response.as_bytes(), TEST_GENERATOR).unwrap();
            assert_eq!(reply.stop_reason, None, "{response}");
        }
    }

    #[test]
    fn openai_sends_chat_completions_and_reads_the_reply() {
        let server = TestServer::start(vec![Canned::json(200, OPENAI_REPLY)]);
        let openai = generator(GenerationModel::Gpt6Luna, &server);
        let cancel = Cancel::new();
        let request = request(&openai, Stage::Plan);
        let openai_reply = openai.generate(&request, &cancel).unwrap();
        assert_eq!(openai_reply.text, " \tmodel output\n ");
        assert_eq!(
            openai_reply.usage,
            TokenUsage {
                input_tokens: Some(i64::MAX as u64),
                output_tokens: Some(7),
                cached_input_tokens: Some(3),
                reasoning_output_tokens: Some(2),
            },
        );
        let sent = server.requests();
        assert_eq!(sent.len(), 1);
        let openai_body: Value = serde_json::from_str(&sent[0].body).unwrap();
        assert_eq!(sent[0].method, "POST");
        assert_eq!(sent[0].path, "/v1/chat/completions");
        let expected_authorization = format!("Bearer {TEST_API_KEY}");
        assert_eq!(
            sent[0].header("authorization"),
            Some(expected_authorization.as_str()),
        );
        assert!(!format!("{openai:?}").contains(TEST_API_KEY));
        assert_eq!(openai_body.to_string(), OPENAI_REQUEST_BODY);
    }

    #[test]
    fn anthropic_sends_ordered_messages_with_headers() {
        let server = TestServer::start(vec![Canned::json(200, ANTHROPIC_REPLY)]);
        let anthropic = generator(GenerationModel::ClaudeHaiku55, &server);
        anthropic
            .generate(&request(&anthropic, Stage::Plan), &Cancel::new())
            .unwrap();

        let sent = server.requests();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].method, "POST");
        assert_eq!(sent[0].path, "/v1/messages");
        assert_eq!(sent[0].header("x-api-key"), Some(TEST_API_KEY));
        assert_eq!(sent[0].header("anthropic-version"), Some("2026-10-21"));
        assert!(sent[0].header("authorization").is_none());

        let body: Value = serde_json::from_str(&sent[0].body).unwrap();
        assert_eq!(body["model"], "claude-haiku-5-5");
        assert_eq!(body["max_tokens"], 128_000);
        assert_eq!(
            body["system"],
            json!([{"type": "text", "text": "Rules", "cache_control": {"type": "ephemeral"}}]),
        );
        assert_eq!(
            body["messages"],
            json!([{"role": "user", "content": "Data"}])
        );
        assert_eq!(body["thinking"], json!({"type": "adaptive"}));
        assert_eq!(body["output_config"]["format"]["type"], "json_schema");
        assert_eq!(body["output_config"]["effort"], "xhigh");
        assert_eq!(
            body["output_config"]["format"]["schema"],
            serde_json::from_str::<Value>(SCHEMA).unwrap(),
        );
        assert!(body.get("temperature").is_none());
        assert!(body.get("stream").is_none());
        let ordered_fields = [
            "\"model\":",
            "\"max_tokens\":",
            "\"system\":",
            "\"messages\":",
            "\"thinking\":",
            "\"output_config\":",
            "\"format\":",
            "\"type\":\"json_schema\"",
            "\"schema\":",
            "\"effort\":",
        ];
        let positions: Vec<_> = ordered_fields
            .iter()
            .map(|field| sent[0].body.find(field).unwrap())
            .collect();
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(!format!("{anthropic:?}").contains(TEST_API_KEY));
    }

    #[test]
    fn anthropic_schema_filters_nested_constraints_and_preserves_schema_names_and_data() {
        let schema = json!({
            "type": "object",
            "minItems": 1,
            "maxLength": 9,
            "properties": {
                "maximum": {
                    "type": "array",
                    "minItems": 2,
                    "maxItems": 8,
                    "items": {"type": "string", "minLength": 3}
                },
                "literal": {
                    "minItems": 0,
                    "const": {"minimum": 1, "maxItems": 2},
                    "enum": [{"maximum": 3}],
                    "default": {"exclusiveMinimum": 0},
                    "examples": [{"multipleOf": 2}]
                }
            },
            "allOf": [{
                "minimum": 0,
                "exclusiveMinimum": 1,
                "exclusiveMaximum": 10,
                "items": {"maxLength": 4}
            }],
            "definitions": {
                "maximum": {"type": "number", "maximum": 7, "minItems": 2}
            },
            "$defs": {"nested": {"minItems": 0, "multipleOf": 3}},
            "patternProperties": {"^x": {"maxItems": 1, "minimum": 2}}
        });

        let filtered = anthropic_schema(schema);
        assert_eq!(filtered["minItems"], 1);
        assert!(filtered.get("maxLength").is_none());
        assert_eq!(filtered["properties"]["maximum"]["type"], "array");
        assert!(filtered["properties"]["maximum"].get("minItems").is_none());
        assert!(filtered["properties"]["maximum"].get("maxItems").is_none());
        assert!(
            filtered["properties"]["maximum"]["items"]
                .get("minLength")
                .is_none()
        );
        assert_eq!(filtered["properties"]["literal"]["minItems"], 0);
        assert_eq!(
            filtered["properties"]["literal"]["const"],
            json!({"minimum": 1, "maxItems": 2}),
        );
        assert_eq!(
            filtered["properties"]["literal"]["enum"],
            json!([{"maximum": 3}]),
        );
        assert_eq!(
            filtered["properties"]["literal"]["default"],
            json!({"exclusiveMinimum": 0}),
        );
        assert_eq!(
            filtered["properties"]["literal"]["examples"],
            json!([{"multipleOf": 2}]),
        );
        assert!(filtered["allOf"][0].get("minimum").is_none());
        assert!(filtered["allOf"][0].get("exclusiveMinimum").is_none());
        assert!(filtered["allOf"][0]["items"].get("maxLength").is_none());
        assert!(filtered["definitions"]["maximum"].get("maximum").is_none());
        assert!(filtered["definitions"]["maximum"].get("minItems").is_none());
        assert_eq!(filtered["$defs"]["nested"]["minItems"], 0);
        assert!(
            filtered["patternProperties"]["^x"]
                .get("maxItems")
                .is_none()
        );
    }

    #[test]
    fn anthropic_content_joins_text_and_reports_cached_and_thinking_tokens() {
        let server = TestServer::start(vec![Canned::json(200, ANTHROPIC_REPLY)]);
        let generator = generator(GenerationModel::ClaudeHaiku55, &server);
        let reply = generator
            .generate(&request(&generator, Stage::Plan), &Cancel::new())
            .unwrap();
        assert_eq!(reply.text, r#"{"claims":[]}"#);
        assert_eq!(
            reply.usage,
            TokenUsage {
                input_tokens: Some(2243),
                output_tokens: Some(10),
                cached_input_tokens: Some(4),
                reasoning_output_tokens: Some(3),
            },
        );
    }

    #[test]
    fn anthropic_rejects_invalid_content_with_reported_usage() {
        let usage = r#""usage":{"input_tokens":5,"cache_read_input_tokens":1,"cache_creation_input_tokens":3,"output_tokens":7,"output_tokens_details":{"thinking_tokens":2}}"#;
        let server = TestServer::start(
            [
                r#""content":{}"#,
                r#""content":[{"type":"thinking","thinking":"hidden"}]"#,
                r#""content":[{"type":"text","text":4}]"#,
            ]
            .map(|content| Canned::json(200, &format!("{{{content},{usage}}}")))
            .to_vec(),
        );
        let generator = generator(GenerationModel::ClaudeHaiku55, &server);
        for _ in 0..3 {
            let error = generator
                .generate(&request(&generator, Stage::Plan), &Cancel::new())
                .unwrap_err();
            assert_eq!(
                error,
                ApiError {
                    kind: ApiErrorKind::InvalidResponse,
                    usage: TokenUsage {
                        input_tokens: Some(9),
                        output_tokens: Some(7),
                        cached_input_tokens: Some(1),
                        reasoning_output_tokens: Some(2),
                    },
                },
            );
        }
    }

    #[test]
    fn anthropic_null_cache_counts_are_zero_and_the_total_stays_in_range() {
        let usage = |usage: Value| {
            let response = json!({"content": [{"type": "text", "text": "ok"}], "usage": usage});
            read_reply(
                GenerationModel::ClaudeHaiku55.spec().format,
                response.to_string().as_bytes(),
                TEST_GENERATOR,
            )
            .unwrap()
            .usage
        };
        let nulls = usage(json!({
            "input_tokens": 5,
            "cache_creation_input_tokens": null,
            "cache_read_input_tokens": 2,
            "output_tokens": 1,
        }));
        assert_eq!(nulls.input_tokens, Some(7));
        assert_eq!(nulls.cached_input_tokens, Some(2));
        let unread = usage(json!({"input_tokens": 5, "cache_read_input_tokens": null}));
        assert_eq!(unread.input_tokens, Some(5));
        assert_eq!(unread.cached_input_tokens, None);
        let over = usage(json!({"input_tokens": i64::MAX, "cache_read_input_tokens": 1}));
        assert_eq!(over.input_tokens, None);
        assert_eq!(over.cached_input_tokens, Some(1));
    }

    #[test]
    fn anthropic_missing_cache_counts_are_zero_and_thinking_tokens_are_read() {
        let response = json!({
            "content": [{"type": "text", "text": "ok"}],
            "usage": {
                "input_tokens": 5,
                "output_tokens": 7,
                "output_tokens_details": {"thinking_tokens": 2}
            }
        });
        let reply = read_reply(
            GenerationModel::ClaudeHaiku55.spec().format,
            response.to_string().as_bytes(),
            TEST_GENERATOR,
        )
        .unwrap();
        assert_eq!(reply.text, "ok");
        assert_eq!(
            reply.usage,
            TokenUsage {
                input_tokens: Some(5),
                output_tokens: Some(7),
                cached_input_tokens: None,
                reasoning_output_tokens: Some(2),
            },
        );
    }

    #[test]
    fn sends_input_at_the_limit_even_when_json_escaping_expands_it() {
        let server = TestServer::start(vec![Canned::json(200, OPENAI_REPLY)]);
        let generator = generator(GenerationModel::Gpt6Luna, &server);
        let input_limit_bytes = generator.input_limit_bytes(Stage::Plan);
        let limit = input_limit_bytes as usize;
        let instructions = "指示";
        let input_bytes = limit - instructions.len() - SCHEMA.len();
        let mut input = "\n\"".repeat(input_bytes.div_ceil(2));
        input.truncate(input_bytes);
        let request = LlmRequest {
            stage: Stage::Plan,
            input_limit_bytes,
            instructions,
            input,
            response_schema: SCHEMA,
        };
        assert_eq!(
            request.instructions.len() + request.input.len() + request.response_schema.len(),
            limit,
        );

        generator.generate(&request, &Cancel::new()).unwrap();
        let sent = server.requests();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].body.len() > limit);
        let body: Value = serde_json::from_str(&sent[0].body).unwrap();
        assert_eq!(body["messages"][1]["content"], request.input);
    }

    #[test]
    fn malformed_schema_is_rejected_before_sending() {
        let server = TestServer::start(vec![Canned::json(200, OPENAI_REPLY)]);
        let generator = generator(GenerationModel::Gpt6Luna, &server);
        let request = LlmRequest {
            response_schema: "{",
            ..request(&generator, Stage::Plan)
        };
        assert_eq!(
            generator.generate(&request, &Cancel::new()).unwrap_err(),
            ApiError::new(ApiErrorKind::InvalidResponse),
        );
        assert!(server.requests().is_empty());
    }

    #[test]
    fn mismatched_input_limits_are_rejected_before_sending() {
        let server = TestServer::start(vec![Canned::json(200, OPENAI_REPLY)]);
        let generator = generator(GenerationModel::Gpt6Luna, &server);
        let cancel = Cancel::new();
        for (stage, other_stage) in [
            (Stage::Plan, Stage::Contents),
            (Stage::Contents, Stage::Plan),
        ] {
            let request = LlmRequest {
                input_limit_bytes: generator.input_limit_bytes(other_stage),
                ..request(&generator, stage)
            };
            assert_eq!(
                generator.generate(&request, &cancel).unwrap_err(),
                ApiError::new(ApiErrorKind::InputLimitMismatch),
                "{stage:?}"
            );
        }
        assert!(server.requests().is_empty());
    }

    #[test]
    fn sends_a_core_request_prepared_with_the_stage_limit() {
        let server = TestServer::start(vec![Canned::json(200, OPENAI_REPLY)]);
        let generator = generator(GenerationModel::Gpt6Luna, &server);
        let db = TestDb::new();
        let scope_id = db.scope("project");
        let input_id = db.memory(scope_id, "Example Memory");
        let query = LlmWorkQuery::Plan;
        let stage = query.stage();
        let cancel = Cancel::new();
        let input = LlmInputRequest {
            query,
            scope_id,
            target_key: TargetKey::of_group(input_id.into()),
            input_limit_bytes: generator.input_limit_bytes(stage),
        };
        let prepared = db.prepare_llm_input(&input, &cancel).unwrap().unwrap();
        let request = prepared.request.unwrap();
        let reply = generator.generate(&request, &cancel).unwrap();
        assert_eq!(reply.generator_id, generator.generator_id(stage));
        assert_eq!(server.requests().len(), 1);
    }

    #[test]
    fn a_raised_flag_cancels_without_sending_or_returning_usage() {
        let server = TestServer::start(vec![Canned::json(200, OPENAI_REPLY)]);
        let generator = generator(GenerationModel::Gpt6Luna, &server);
        let cancel = Cancel::new();
        cancel.cancel();
        assert_eq!(
            generator
                .generate(&request(&generator, Stage::Plan), &cancel)
                .unwrap_err(),
            ApiError::new(ApiErrorKind::Cancelled),
        );
        assert_eq!(
            generator.probe(&cancel).unwrap_err(),
            ApiError::new(ApiErrorKind::Cancelled),
        );
        assert!(server.requests().is_empty());
    }

    #[test]
    fn cancellation_precedes_limit_check_and_limit_check_precedes_schema() {
        let generator = HttpGenerator::new(
            GenerationModel::Gpt6Luna,
            ApiKey::new(TEST_API_KEY).unwrap(),
        );
        let cancel = Cancel::new();
        cancel.cancel();
        let request = LlmRequest {
            input_limit_bytes: generator.input_limit_bytes(Stage::Contents),
            response_schema: "{",
            ..request(&generator, Stage::Plan)
        };
        assert_eq!(
            generator.generate(&request, &cancel).unwrap_err(),
            ApiError::new(ApiErrorKind::Cancelled),
        );
        assert_eq!(
            generator.generate(&request, &Cancel::new()).unwrap_err(),
            ApiError::new(ApiErrorKind::InputLimitMismatch),
        );
    }

    #[test]
    fn token_counts_require_nonnegative_i64_integers() {
        for text in [
            "-1",
            "0.5",
            "2.0",
            "\"3\"",
            "9223372036854775808",
            "null",
            "{}",
        ] {
            let value = serde_json::from_str(text).unwrap();
            assert_eq!(token_count(&value), None, "accepted {text}");
        }
    }

    #[test]
    fn missing_or_non_string_content_keeps_reported_usage() {
        let server = TestServer::start(vec![
            Canned::json(200, r#"{"choices":[],"usage":{"prompt_tokens":10}}"#),
            Canned::json(
                200,
                r#"{"choices":[{"message":{"content":{}}}],"usage":{"prompt_tokens":10}}"#,
            ),
        ]);
        let cancel = Cancel::new();
        let generator = generator(GenerationModel::Gpt6Luna, &server);
        let request = request(&generator, Stage::Plan);
        for _ in 0..2 {
            assert_eq!(
                generator.generate(&request, &cancel).unwrap_err(),
                ApiError {
                    kind: ApiErrorKind::InvalidResponse,
                    usage: TokenUsage {
                        input_tokens: Some(10),
                        ..TokenUsage::default()
                    },
                },
            );
        }
    }

    #[test]
    fn accepts_a_bom_and_rejects_invalid_response_envelopes() {
        let mut invalid_utf8 = Canned::json(200, "");
        invalid_utf8.body = b"{\"choices\":[{\"message\":{\"content\":\"\xff\"}}]}".to_vec();
        let server = TestServer::start(vec![
            Canned::json(
                200,
                "\u{feff}{\"choices\":[{\"message\":{\"content\":\"ok\"}}]}",
            ),
            invalid_utf8,
            Canned::json(200, "not JSON"),
            Canned::json(200, r#"[{"choices":[{"message":{"content":"ok"}}]}]"#),
        ]);
        let generator = generator(GenerationModel::Gpt6Luna, &server);
        let cancel = Cancel::new();
        let request = request(&generator, Stage::Plan);
        assert_eq!(
            generator.generate(&request, &cancel).unwrap(),
            Reply {
                text: "ok".to_owned(),
                usage: TokenUsage::default(),
                stop_reason: None,
                generator_id: generator.generator_id(request.stage),
            },
        );
        for _ in 0..3 {
            assert_eq!(
                generator.generate(&request, &cancel).unwrap_err(),
                ApiError::new(ApiErrorKind::InvalidResponse),
            );
        }
    }

    #[test]
    fn probe_checks_the_reply_and_preserves_errors() {
        let server = TestServer::start(vec![
            Canned::json(
                200,
                r#"{"choices":[{"message":{"content":" {\"ok\":true} \n"}}]}"#,
            ),
            Canned::json(
                200,
                r#"{"choices":[{"message":{"content":"{\"ok\":true,\"extra\":0}"}}],"usage":{"completion_tokens":8}}"#,
            ),
            Canned::json(
                200,
                r#"{"choices":[{"message":{"content":"not JSON"}}],"usage":{"completion_tokens":8}}"#,
            ),
            Canned::json(403, "{}"),
        ]);
        let generator = generator(GenerationModel::Gpt6Luna, &server);
        let cancel = Cancel::new();
        generator.probe(&cancel).unwrap();
        for _ in 0..2 {
            assert_eq!(
                generator.probe(&cancel).unwrap_err(),
                ApiError {
                    kind: ApiErrorKind::InvalidResponse,
                    usage: TokenUsage {
                        output_tokens: Some(8),
                        ..TokenUsage::default()
                    },
                },
            );
        }
        assert_eq!(
            generator.probe(&cancel).unwrap_err(),
            ApiError::new(ApiErrorKind::Authentication),
        );

        let sent = server.requests();
        let body: Value = serde_json::from_str(&sent[0].body).unwrap();
        assert_eq!(
            body["messages"],
            json!([
                {"role": "system", "content": r#"Return exactly the JSON object {"ok":true}."#},
                {"role": "user", "content": "Return the JSON object now."},
            ]),
        );
        assert_eq!(
            body["response_format"]["json_schema"]["schema"],
            json!({
                "type": "object",
                "properties": {"ok": {"type": "boolean", "enum": [true]}},
                "required": ["ok"],
                "additionalProperties": false,
            }),
        );
    }
}
