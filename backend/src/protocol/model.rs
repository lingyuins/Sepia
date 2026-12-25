use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    #[default]
    OpenAI,
    Anthropic,
    Gemini,
    /// Inbound Responses requests are normalized by `crate::responses`.
    #[serde(rename = "openai-responses")]
    OpenAIResponses,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ContentBlock {
    Text(String),
    Image {
        url: Option<String>,
        data: Option<String>,
        media_type: String,
        file_id: Option<String>,
    },
    Audio {
        data: String,
        media_type: String,
    },
    File {
        url: Option<String>,
        data: Option<String>,
        media_type: Option<String>,
        filename: Option<String>,
        file_id: Option<String>,
    },
    ToolCall {
        id: String,
        name: String,
        arguments: String,
    },
    ToolResult {
        call_id: String,
        name: Option<String>,
        content: String,
        is_error: bool,
    },
    /// Opaque Anthropic thinking blocks are forwarded only to Anthropic peers.
    AnthropicThinking(Value),
    /// Plaintext reasoning from an OpenAI-compatible endpoint. Never answer text.
    OpenAIReasoning(String),
}
impl ContentBlock {
    pub fn text(value: impl Into<String>) -> Self {
        Self::Text(value.into())
    }
    pub fn as_text(&self) -> Option<&str> {
        if let Self::Text(text) = self {
            Some(text)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub role: Role,
    pub text: String,
    pub content: Vec<ContentBlock>,
    /// Opaque native Responses replay item (reasoning or an unknown item type).
    /// Kept separate from chat content; only the Responses encoder forwards it.
    pub responses_reasoning: Option<Value>,
}

impl Message {
    pub fn new(role: Role, text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            role,
            content: vec![ContentBlock::Text(text.clone())],
            text,
            responses_reasoning: None,
        }
    }
    pub fn with_content(role: Role, content: Vec<ContentBlock>) -> Self {
        let text = content
            .iter()
            .filter_map(ContentBlock::as_text)
            .collect::<String>();
        Self {
            role,
            text,
            content,
            responses_reasoning: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Tool {
    pub name: String,
    pub description: Option<String>,
    pub parameters: Value,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ToolChoice {
    #[default]
    Auto,
    None,
    Required,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ChatRequest {
    pub model: String,
    pub system: Option<String>,
    pub messages: Vec<Message>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub stop: Vec<String>,
    pub stream: bool,
    pub tools: Vec<Tool>,
    pub tool_choice: ToolChoice,
    pub allowed_tools: Vec<String>,
    pub passthrough: Map<String, Value>,
    /// Distinguishes native extensions from controls normalized for another wire format.
    pub source_protocol: Protocol,
}

/// Thinking budget mapped to an effort level. Gemini uses `-1` for its
/// dynamic budget; the positive thresholds are the ones the Octopus console
/// applies to Anthropic `budget_tokens`.
fn budget_level(budget: i64) -> Option<&'static str> {
    match budget {
        0 => Some("none"),
        -1 => Some("adaptive"),
        n if n < 0 => None,
        n if n <= 5000 => Some("low"),
        n if n <= 15000 => Some("medium"),
        _ => Some("high"),
    }
}

/// Normalises one wire thinking control to the level the request log shows:
/// a named effort (`none`, `minimal`, `low`, `medium`, `high`, `xhigh` …)
/// wins over a token budget; `default` and empty values mean "not set".
pub fn thinking_level(level: Option<&Value>, budget: Option<&Value>) -> Option<String> {
    if let Some(level) = level
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|level| !level.is_empty() && !level.eq_ignore_ascii_case("default"))
    {
        let level = level.to_ascii_lowercase();
        return (level.len() <= 16
            && level
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'))
        .then_some(level);
    }
    budget
        .and_then(Value::as_i64)
        .and_then(budget_level)
        .map(str::to_owned)
}

impl ChatRequest {
    /// The thinking level the client asked for, read from the passthrough
    /// controls of its own protocol: OpenAI `reasoning_effort`, Anthropic
    /// `thinking` (`budget_tokens` or `output_config.effort`), the vendor
    /// `thinking: {type}` / `enable_thinking` switches. `None` when the
    /// client sent no thinking control.
    pub fn reasoning_effort(&self) -> Option<String> {
        let control = |key: &str| self.passthrough.get(key);
        if let Some(level) = thinking_level(control("reasoning_effort"), None) {
            return Some(level);
        }
        let output_effort = || control("output_config").and_then(|config| config.get("effort"));
        match control("thinking").and_then(Value::as_object) {
            Some(thinking) => match thinking.get("type").and_then(Value::as_str) {
                Some("disabled") => Some("none".into()),
                Some("enabled") => thinking_level(
                    output_effort().or_else(|| thinking.get("effort")),
                    thinking.get("budget_tokens"),
                )
                .or_else(|| Some("high".into())),
                Some("adaptive") => {
                    thinking_level(output_effort().or_else(|| thinking.get("effort")), None)
                        .or_else(|| Some("adaptive".into()))
                }
                _ => None,
            },
            None => match control("enable_thinking").and_then(Value::as_bool) {
                Some(true) => Some("high".into()),
                Some(false) => Some("none".into()),
                None => None,
            },
        }
    }

    /// Keep provider extensions (including Anthropic's own metadata) while
    /// excluding OpenAI controls from Anthropic and Gemini request bodies.
    pub(super) fn non_openai_extensions(&self) -> impl Iterator<Item = (String, Value)> {
        let from_openai = matches!(
            self.source_protocol,
            Protocol::OpenAI | Protocol::OpenAIResponses
        );
        self.passthrough
            .iter()
            .filter(move |(key, _)| {
                !from_openai
                    || !matches!(
                        key.as_str(),
                        "reasoning"
                            | "reasoning_effort"
                            | "reasoning_summary"
                            | "max_tokens"
                            | "max_completion_tokens"
                            | "temperature"
                            | "top_p"
                            | "stop"
                            | "stream"
                            | "tools"
                            | "tool_choice"
                            | "parallel_tool_calls"
                            | "response_format"
                            | "stream_options"
                            | "seed"
                            | "logprobs"
                            | "top_logprobs"
                            | "presence_penalty"
                            | "frequency_penalty"
                            | "user"
                            | "prompt_cache_key"
                            | "prompt_cache_retention"
                            | "store"
                            | "metadata"
                            | "service_tier"
                            | "safety_identifier"
                    )
            })
            .map(|(key, value)| (key.clone(), value.clone()))
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FinishReason {
    #[default]
    Stop,
    Length,
    ToolUse,
    ContentFilter,
    Other,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ChatResponse {
    pub id: String,
    pub model: String,
    pub text: String,
    pub content: Vec<ContentBlock>,
    pub finish_reason: FinishReason,
    pub native_responses_output: Option<Vec<Value>>,
    pub native_incomplete_reason: Option<String>,
    /// Anthropic's matched stop sequence for a native `stop_sequence` finish.
    /// Normalized to `FinishReason::Stop`; only native Anthropic encoders
    /// re-emit the stop word and `stop_sequence` reason.
    pub native_stop_sequence: Option<String>,
    /// Prompt tokens under the normalized inclusive convention: counts
    /// cached reads AND cache writes for every protocol (the Anthropic
    /// decoder adds its exclusive parts in).
    pub input_tokens: u64,
    /// Generated output including reasoning/thinking tokens for every protocol.
    pub output_tokens: u64,
    pub cached_tokens: u64,
    /// Cache-creation tokens (Anthropic `cache_creation_input_tokens`),
    /// already included in `input_tokens`; billed at the cache-write price.
    /// Other protocols report zero.
    pub cache_write_tokens: u64,
    /// Reasoning detail already included in `output_tokens`, never an extra total.
    pub reasoning_tokens: u64,
}

impl ChatResponse {
    pub fn from_content(
        id: String,
        model: String,
        content: Vec<ContentBlock>,
        finish_reason: FinishReason,
        input_tokens: u64,
        output_tokens: u64,
    ) -> Self {
        let text = content.iter().filter_map(ContentBlock::as_text).collect();
        Self {
            id,
            model,
            text,
            content,
            finish_reason,
            native_responses_output: None,
            native_incomplete_reason: None,
            native_stop_sequence: None,
            input_tokens,
            output_tokens,
            cached_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    Start {
        id: String,
        model: String,
    },
    Delta(String),
    Content(ContentBlock),
    ToolCallStart {
        index: usize,
        id: String,
        name: String,
    },
    ToolCallDelta {
        index: usize,
        arguments: String,
    },
    ToolCallEnd {
        index: usize,
    },
    Usage {
        input_tokens: u64,
        output_tokens: u64,
        cached_tokens: u64,
        cache_write_tokens: u64,
        reasoning_tokens: u64,
    },
    Stop(FinishReason),
}

pub fn object(value: &Value) -> Result<&Map<String, Value>, String> {
    value
        .as_object()
        .ok_or_else(|| "request must be a JSON object".into())
}
pub fn text(value: Option<&Value>) -> Result<String, String> {
    value
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| "text content is required".into())
}
pub fn unsupported(condition: bool, name: &str) -> Result<(), String> {
    if condition {
        Err(format!("unsupported_feature: {name}"))
    } else {
        Ok(())
    }
}
pub fn unsupported_present(value: &Map<String, Value>, name: &str) -> Result<(), String> {
    unsupported(value.get(name).is_some_and(|field| !field.is_null()), name)
}
pub fn optional_bool(value: &Map<String, Value>, key: &str) -> Result<Option<bool>, String> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_bool()
            .map(Some)
            .ok_or_else(|| format!("{key} must be a boolean")),
    }
}
pub fn optional_u64(value: &Map<String, Value>, key: &str) -> Result<Option<u64>, String> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("{key} must be a positive integer")),
    }
}
pub fn optional_number(value: &Map<String, Value>, key: &str) -> Result<Option<f64>, String> {
    value
        .get(key)
        .filter(|v| !v.is_null())
        .map(|v| v.as_f64().ok_or_else(|| format!("{key} must be a number")))
        .transpose()
}
pub fn max_tokens(value: Option<&Value>) -> Result<Option<u32>, String> {
    value
        .filter(|v| !v.is_null())
        .map(|v| {
            v.as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| *n > 0)
                .ok_or_else(|| "max_tokens must be a positive integer".into())
        })
        .transpose()
}
pub fn stops(value: Option<&Value>) -> Result<Vec<String>, String> {
    match value {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::String(value)) => Ok(vec![value.clone()]),
        Some(Value::Array(values)) => values
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| "stop must contain strings".into())
            })
            .collect(),
        _ => Err("stop must be a string or string array".into()),
    }
}

pub fn data_url(value: &str) -> Option<(String, String)> {
    let (metadata, data) = value.strip_prefix("data:")?.split_once(',')?;
    Some((metadata.split(';').next()?.to_string(), data.to_string()))
}
pub fn media_url(url: Option<String>, data: Option<String>, media_type: &str) -> String {
    url.or_else(|| data.map(|data| format!("data:{media_type};base64,{data}")))
        .unwrap_or_default()
}
pub fn base64_source(data: String, media_type: String) -> Value {
    json!({"type":"base64","data":data,"media_type":media_type})
}
const MAX_DATABASE_TOKEN: u64 = i64::MAX as u64;

fn token_member(value: &Value, key: &str) -> Result<u64, String> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(0),
        Some(token) => token
            .as_u64()
            .ok_or_else(|| format!("usage field '{key}' must be a non-negative integer")),
    }
}

pub fn usage_token(value: &Value, key: &str) -> Result<u64, String> {
    token_member(value, key)
}

fn token_pointer(value: &Value, pointer: &str, label: &str) -> Result<Option<u64>, String> {
    match value.pointer(pointer) {
        None => Ok(None),
        Some(Value::Null) => Ok(None),
        Some(token) => token
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("usage field '{label}' must be a non-negative integer")),
    }
}

fn first_token(value: &Value, pointers: &[(&str, &str)]) -> Result<u64, String> {
    for (pointer, label) in pointers {
        if let Some(token) = token_pointer(value, pointer, label)? {
            return Ok(token);
        }
    }
    Ok(0)
}

/// Validate the token values that will eventually be written to signed
/// database columns and used by signed quota arithmetic.
pub fn validate_usage(
    input_tokens: u64,
    output_tokens: u64,
    cached_tokens: u64,
    cache_write_tokens: u64,
    reasoning_tokens: u64,
) -> Result<(), String> {
    if [
        input_tokens,
        output_tokens,
        cached_tokens,
        cache_write_tokens,
        reasoning_tokens,
    ]
    .into_iter()
    .any(|token| token > MAX_DATABASE_TOKEN)
    {
        return Err("upstream usage exceeds the gateway token limit".into());
    }
    let total = input_tokens
        .checked_add(output_tokens)
        .ok_or("upstream usage total exceeds the gateway token limit")?;
    if total > MAX_DATABASE_TOKEN {
        return Err("upstream usage total exceeds the gateway token limit".into());
    }
    let cache_total = cached_tokens
        .checked_add(cache_write_tokens)
        .ok_or("upstream cache usage exceeds the gateway token limit")?;
    if cache_total > MAX_DATABASE_TOKEN {
        return Err("upstream cache usage exceeds the gateway token limit".into());
    }
    Ok(())
}

pub fn usage(value: &Map<String, Value>, input: &str, output: &str) -> Result<(u64, u64), String> {
    let Some(usage) = value.get("usage").or_else(|| value.get("usageMetadata")) else {
        return Ok((0, 0));
    };
    if usage.is_null() {
        return Ok((0, 0));
    }
    if !usage.is_object() {
        return Err("usage must be a JSON object".into());
    }
    let input_tokens = token_member(usage, input)?;
    let output_tokens = token_member(usage, output)?;
    validate_usage(input_tokens, output_tokens, 0, 0, 0)?;
    Ok((input_tokens, output_tokens))
}
/// Cached-input / cache-creation / reasoning-output token detail. Vendors
/// nest these under different keys; missing detail means zero, never an
/// invented value. Returns `(cached, cache_write, reasoning)`.
pub fn usage_details(value: &Value) -> Result<(u64, u64, u64), String> {
    if value.is_null() {
        return Ok((0, 0, 0));
    }
    if !value.is_object() {
        return Err("usage must be a JSON object".into());
    }
    let cached = first_token(
        value,
        &[
            ("/prompt_tokens_details/cached_tokens", "cached_tokens"),
            ("/input_tokens_details/cached_tokens", "cached_tokens"),
            ("/cache_read_input_tokens", "cache_read_input_tokens"),
            ("/cachedContentTokenCount", "cachedContentTokenCount"),
        ],
    )?;
    let cache_write = token_pointer(
        value,
        "/cache_creation_input_tokens",
        "cache_creation_input_tokens",
    )?
    .unwrap_or(0);
    let reasoning = first_token(
        value,
        &[
            (
                "/completion_tokens_details/reasoning_tokens",
                "reasoning_tokens",
            ),
            (
                "/output_tokens_details/reasoning_tokens",
                "reasoning_tokens",
            ),
            ("/thoughtsTokenCount", "thoughtsTokenCount"),
        ],
    )?;
    validate_usage(0, 0, cached, cache_write, reasoning)?;
    Ok((cached, cache_write, reasoning))
}
pub fn finish(reason: Option<&str>) -> FinishReason {
    match reason {
        Some("stop" | "end_turn" | "STOP" | "stop_sequence") | None => FinishReason::Stop,
        Some("length" | "max_tokens" | "MAX_TOKENS") => FinishReason::Length,
        Some("tool_calls" | "tool_use" | "function_call") => FinishReason::ToolUse,
        Some("content_filter" | "SAFETY" | "PROHIBITED_CONTENT" | "RECITATION" | "refusal") => {
            FinishReason::ContentFilter
        }
        _ => FinishReason::Other,
    }
}

pub fn openai_finish(reason: FinishReason) -> &'static str {
    match reason {
        FinishReason::Stop => "stop",
        FinishReason::Length => "length",
        FinishReason::ToolUse => "tool_calls",
        FinishReason::ContentFilter => "content_filter",
        FinishReason::Other => "error",
    }
}
pub fn anthropic_finish(reason: FinishReason) -> &'static str {
    match reason {
        FinishReason::Stop => "end_turn",
        FinishReason::Length => "max_tokens",
        FinishReason::ToolUse => "tool_use",
        FinishReason::ContentFilter => "refusal",
        FinishReason::Other => "refusal",
    }
}
pub fn gemini_finish(reason: FinishReason) -> &'static str {
    match reason {
        FinishReason::Stop | FinishReason::ToolUse => "STOP",
        FinishReason::Length => "MAX_TOKENS",
        FinishReason::ContentFilter => "SAFETY",
        FinishReason::Other => "OTHER",
    }
}
pub fn openai_role(role: Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}
pub fn anthropic_role(role: Role) -> &'static str {
    if role == Role::Assistant {
        "assistant"
    } else {
        "user"
    }
}
pub fn gemini_role(role: Role) -> &'static str {
    if role == Role::Assistant {
        "model"
    } else {
        "user"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_rejects_values_that_cannot_fit_signed_database_columns() {
        let value = json!({
            "usage": {
                "prompt_tokens": u64::MAX,
                "completion_tokens": 1
            }
        });
        assert!(
            usage(
                value.as_object().unwrap(),
                "prompt_tokens",
                "completion_tokens"
            )
            .is_err()
        );
    }

    #[test]
    fn usage_rejects_a_signed_total_overflow() {
        let value = json!({
            "usage": {
                "prompt_tokens": i64::MAX as u64,
                "completion_tokens": 1
            }
        });
        assert!(
            usage(
                value.as_object().unwrap(),
                "prompt_tokens",
                "completion_tokens"
            )
            .is_err()
        );
    }

    fn request_with(passthrough: Value) -> ChatRequest {
        ChatRequest {
            passthrough: passthrough.as_object().unwrap().clone(),
            ..ChatRequest::default()
        }
    }

    #[test]
    fn thinking_level_prefers_a_named_effort_and_maps_budgets() {
        assert_eq!(
            thinking_level(Some(&json!(" High ")), None).as_deref(),
            Some("high")
        );
        assert_eq!(
            thinking_level(Some(&json!("default")), Some(&json!(4096))).as_deref(),
            Some("low")
        );
        assert_eq!(thinking_level(Some(&json!("")), None), None);
        // A value that is not a level word is dropped rather than logged.
        assert_eq!(thinking_level(Some(&json!("high; drop table")), None), None);
        for (budget, level) in [
            (0, "none"),
            (-1, "adaptive"),
            (5000, "low"),
            (5001, "medium"),
            (15000, "medium"),
            (15001, "high"),
        ] {
            assert_eq!(
                thinking_level(None, Some(&json!(budget))).as_deref(),
                Some(level),
                "budget {budget}"
            );
        }
        assert_eq!(thinking_level(None, Some(&json!(-2))), None);
    }

    #[test]
    fn reasoning_effort_reads_each_protocol_thinking_control() {
        // OpenAI Chat Completions and the Responses bridge both carry
        // `reasoning_effort`.
        assert_eq!(
            request_with(json!({"reasoning_effort": "xhigh"}))
                .reasoning_effort()
                .as_deref(),
            Some("xhigh")
        );
        assert_eq!(
            request_with(json!({"reasoning_effort": "none"}))
                .reasoning_effort()
                .as_deref(),
            Some("none")
        );
        // Anthropic budgets map to a level; an explicit effort wins over them.
        assert_eq!(
            request_with(json!({"thinking": {"type": "enabled", "budget_tokens": 8192}}))
                .reasoning_effort()
                .as_deref(),
            Some("medium")
        );
        assert_eq!(
            request_with(json!({
                "thinking": {"type": "enabled", "budget_tokens": 8192},
                "output_config": {"effort": "low"}
            }))
            .reasoning_effort()
            .as_deref(),
            Some("low")
        );
        assert_eq!(
            request_with(json!({"thinking": {"type": "adaptive"}}))
                .reasoning_effort()
                .as_deref(),
            Some("adaptive")
        );
        assert_eq!(
            request_with(json!({"thinking": {"type": "disabled"}}))
                .reasoning_effort()
                .as_deref(),
            Some("none")
        );
        // Vendor switches without a budget.
        assert_eq!(
            request_with(json!({"thinking": {"type": "enabled"}}))
                .reasoning_effort()
                .as_deref(),
            Some("high")
        );
        assert_eq!(
            request_with(json!({"enable_thinking": false}))
                .reasoning_effort()
                .as_deref(),
            Some("none")
        );
        assert_eq!(request_with(json!({"model": "m"})).reasoning_effort(), None);
    }
}
