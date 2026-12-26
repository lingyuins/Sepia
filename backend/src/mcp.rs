//! MCP server: the management surface an MCP client reaches over `/mcp`.
//!
//! Authentication is the gateway's own client key, not the console session:
//! every HTTP request re-checks the global switch, the bearer credential and
//! the key's `mcp_enabled` grant, so a revoked or re-scoped key cannot ride an
//! open session. Write tools need the separate `mcp_write` grant and are
//! hidden from `tools/list` for read-only keys.
use std::{future::Future, net::SocketAddr, pin::Pin, sync::Arc};

use axum::{
    Router,
    extract::{ConnectInfo, Request},
    middleware::{self, Next},
    response::Response,
};
use rmcp::{
    ErrorData, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, InitializeResult, ListToolsResult,
        PaginatedRequestParams, ServerCapabilities, Tool,
    },
    service::{RequestContext, RoleServer},
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use serde_json::{Value, json};

use crate::{
    ClientKey, Store,
    server::{AppState, error},
};

/// The authenticated caller, attached to every MCP HTTP request.
#[derive(Debug, Clone)]
pub struct McpCaller {
    pub key: ClientKey,
    pub ip: std::net::IpAddr,
}

pub fn router(state: AppState) -> Router<AppState> {
    let service = StreamableHttpService::new(
        {
            let state = state.clone();
            move || Ok(McpServer::new(state.clone()))
        },
        Arc::new(LocalSessionManager::default()),
        // The MCP surface authenticates with a bearer key, never a cookie, so
        // DNS rebinding cannot borrow a browser's credentials. A Host allowlist
        // would reject every real deployment domain without adding protection.
        StreamableHttpServerConfig::default()
            .disable_allowed_hosts()
            .disable_allowed_origins(),
    );
    Router::new()
        .route_service("/mcp", service)
        .layer(middleware::from_fn_with_state(state, authorize))
}

async fn authorize(
    axum::extract::State(state): axum::extract::State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    mut request: Request,
    next: Next,
) -> Response {
    use axum::http::StatusCode;
    match state.store.mcp_server_enabled().await {
        Ok(true) => {}
        // Generic not-found: a disabled MCP surface must be indistinguishable
        // from a path that never existed, so the body cannot advertise it.
        Ok(false) => return error(StatusCode::NOT_FOUND, "not found"),
        Err(_) => return error(StatusCode::INTERNAL_SERVER_ERROR, "settings unavailable"),
    }
    let token = request
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|token| !token.is_empty());
    let Some(token) = token else {
        return error(StatusCode::UNAUTHORIZED, "missing API key");
    };
    let client = match state.store.authenticate_client(token).await {
        Ok(Some(client)) => client,
        Ok(None) => return error(StatusCode::UNAUTHORIZED, "invalid API key"),
        Err(_) => return error(StatusCode::INTERNAL_SERVER_ERROR, "key store unavailable"),
    };
    if !client.mcp_enabled {
        return error(StatusCode::FORBIDDEN, "this API key has no MCP access");
    }
    let ip = crate::client_ip::client_ip(request.headers(), peer.ip(), state.trusted_proxy);
    match state.store.client_policy(client.id).await {
        Ok(policy) if crate::Store::ip_allowed(&policy, ip) => {}
        Ok(_) => return error(StatusCode::FORBIDDEN, "client IP is not allowed"),
        Err(_) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "client policy unavailable",
            );
        }
    }
    request
        .extensions_mut()
        .insert(McpCaller { key: client, ip });
    next.run(request).await
}

/// One tool: its schema, its write grant and its handler.
struct McpTool {
    name: &'static str,
    write: bool,
    tool: Tool,
    handler: ToolHandler,
}

type ToolFuture = Pin<Box<dyn Future<Output = Result<Value, String>> + Send>>;
type ToolHandler = Box<dyn Fn(AppState, Args, McpCaller) -> ToolFuture + Send + Sync>;

pub struct McpServer {
    state: AppState,
    tools: Vec<McpTool>,
}

/// Tool arguments, with typed readers that name the offending field.
struct Args(Value);

impl Args {
    fn object(&self) -> Result<&serde_json::Map<String, Value>, String> {
        self.0
            .as_object()
            .ok_or_else(|| "arguments must be an object".to_string())
    }
    fn str(&self, key: &str) -> Result<&str, String> {
        self.object()?
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| format!("{key} is required"))
    }
    /// An optional string. Present-but-wrong types are errors; an empty
    /// string is a value, so callers that allow clearing (route descriptions)
    /// can tell it apart from an omitted field.
    fn optional_str(&self, key: &str) -> Result<Option<&str>, String> {
        match self.object()?.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(value)) => Ok(Some(value.as_str())),
            Some(_) => Err(format!("{key} must be a string")),
        }
    }
    /// An optional string that must not be blank when present; used for
    /// fields where an empty value is not a meaningful configuration.
    fn optional_non_empty_str(&self, key: &str) -> Result<Option<&str>, String> {
        match self.optional_str(key)? {
            Some(value) if !value.trim().is_empty() => Ok(Some(value)),
            Some(_) => Err(format!("{key} must not be empty")),
            None => Ok(None),
        }
    }
    fn i64(&self, key: &str) -> Result<i64, String> {
        self.object()?
            .get(key)
            .and_then(Value::as_i64)
            .ok_or_else(|| format!("{key} is required"))
    }
    fn optional_i64(&self, key: &str) -> Result<Option<i64>, String> {
        match self.0.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => value
                .as_i64()
                .map(Some)
                .ok_or_else(|| format!("{key} must be an integer")),
        }
    }
    /// Three-state optional integer: absent keeps the stored value, an explicit
    /// null clears it, an integer sets it.
    fn optional_nullable_i64(&self, key: &str) -> Result<Option<Option<i64>>, String> {
        match self.0.get(key) {
            None => Ok(None),
            Some(Value::Null) => Ok(Some(None)),
            Some(value) => value
                .as_i64()
                .map(|value| Some(Some(value)))
                .ok_or_else(|| format!("{key} must be an integer or null")),
        }
    }
    fn optional_object(
        &self,
        key: &str,
    ) -> Result<Option<&serde_json::Map<String, Value>>, String> {
        match self.0.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Object(map)) => Ok(Some(map)),
            Some(_) => Err(format!("{key} must be an object")),
        }
    }
    fn bool(&self, key: &str) -> Result<bool, String> {
        self.object()?
            .get(key)
            .and_then(Value::as_bool)
            .ok_or_else(|| format!("{key} is required"))
    }
    fn optional_bool(&self, key: &str) -> Result<Option<bool>, String> {
        match self.0.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => value
                .as_bool()
                .map(Some)
                .ok_or_else(|| format!("{key} must be a boolean")),
        }
    }
    fn strings(&self, key: &str) -> Result<Vec<String>, String> {
        let items = self
            .object()?
            .get(key)
            .and_then(Value::as_array)
            .ok_or_else(|| format!("{key} is required"))?;
        items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| format!("{key} must be an array of strings"))
            })
            .collect()
    }
    fn optional_strings(&self, key: &str) -> Result<Option<Vec<String>>, String> {
        match self.0.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(_) => self.strings(key).map(Some),
        }
    }
    fn optional_i64s(&self, key: &str) -> Result<Option<Vec<i64>>, String> {
        match self.0.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => value
                .as_array()
                .ok_or_else(|| format!("{key} must be an array of integers"))?
                .iter()
                .map(|item| {
                    item.as_i64()
                        .ok_or_else(|| format!("{key} must be an array of integers"))
                })
                .collect::<Result<Vec<_>, _>>()
                .map(Some),
        }
    }
    /// Candidate tuples: `[[provider_id, "model"], …]`, the management API shape.
    fn optional_candidates(&self, key: &str) -> Result<Option<Vec<(i64, String)>>, String> {
        let Some(value) = self.0.get(key) else {
            return Ok(None);
        };
        if value.is_null() {
            return Ok(None);
        }
        let items = value
            .as_array()
            .ok_or_else(|| format!("{key} must be an array of [provider_id, model] pairs"))?;
        items
            .iter()
            .map(|item| {
                let pair = item
                    .as_array()
                    .filter(|pair| pair.len() == 2)
                    .ok_or_else(|| {
                        format!("{key} must be an array of [provider_id, model] pairs")
                    })?;
                let provider_id = pair[0]
                    .as_i64()
                    .ok_or_else(|| format!("{key} provider_id must be an integer"))?;
                let model = pair[1]
                    .as_str()
                    .ok_or_else(|| format!("{key} model must be a string"))?;
                Ok((provider_id, model.to_string()))
            })
            .collect::<Result<Vec<_>, String>>()
            .map(Some)
    }
}

fn tool(
    name: &'static str,
    write: bool,
    description: &'static str,
    schema: Value,
    handler: ToolHandler,
) -> McpTool {
    let schema = schema
        .as_object()
        .cloned()
        .expect("tool schemas are JSON objects");
    McpTool {
        name,
        write,
        tool: Tool::new(name, description, schema),
        handler,
    }
}

/// Wraps a handler closure into the erased, owned-state future the registry
/// stores. Handlers receive an owned `AppState` clone, so the returned future
/// owns its state and carries no borrow of the server.
fn handler<F, Fut>(run: F) -> ToolHandler
where
    F: Fn(AppState, Args, McpCaller) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Value, String>> + Send + 'static,
{
    Box::new(move |server, args, caller| Box::pin(run(server, args, caller)))
}

impl McpServer {
    pub fn new(state: AppState) -> Self {
        Self {
            state,
            tools: definitions(),
        }
    }

    fn caller(&self, context: &RequestContext<RoleServer>) -> Option<McpCaller> {
        context
            .extensions
            .get::<axum::http::request::Parts>()
            .and_then(|parts| parts.extensions.get::<McpCaller>())
            .cloned()
    }

    async fn dispatch(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        // RMCP owns the session task independently of its HTTP response stream.
        // Hold activity through the tool and audit writes, not idle SSE lifetime.
        let Some(_activity) = self.state.maintenance().try_activity() else {
            return Ok(CallToolResult::structured_error(
                json!({"error": "database maintenance in progress"}),
            )
            .into());
        };
        let name = request.name.to_string();
        let entry = self.tools.iter().find(|entry| entry.name == name);
        let arguments = Value::Object(request.arguments.unwrap_or_default());
        let summary = args_summary(&arguments);
        let Some(caller) = self.caller(&context) else {
            return Ok(CallToolResult::structured_error(
                json!({"error": "unauthenticated MCP request"}),
            )
            .into());
        };
        let write = entry.is_some_and(|entry| entry.write);
        let outcome = match entry {
            // An unknown tool is a protocol error, but the attempt is still
            // audited: probing tool names must leave a trace.
            None => Err("tool not found".to_string()),
            Some(entry) if entry.write && !caller.key.mcp_write => Err(
                "this API key is read-only for MCP; enable the MCP write grant to change configuration".to_string(),
            ),
            Some(entry) => {
                (entry.handler)(self.state.clone(), Args(arguments), caller.clone()).await
            }
        };
        let caller_ip = caller.ip.to_string();
        // Auditing is best-effort: a failed audit write must not hide a real
        // tool outcome, but it is logged so the gap is visible.
        if let Err(message) = self
            .state
            .store
            .record_mcp_call(crate::observability::McpCall {
                client_key_id: Some(caller.key.id),
                key_name: &caller.key.name,
                tool: &name,
                write,
                ok: outcome.is_ok(),
                error: outcome.as_ref().err().map(String::as_str),
                args_summary: &summary,
                client_ip: Some(caller_ip.as_str()),
            })
            .await
        {
            eprintln!("mcp audit write failed: {message}");
        }
        if entry.is_none() {
            return Err(ErrorData::invalid_params("tool not found", None));
        }
        Ok(match outcome {
            Ok(value) => CallToolResult::structured(value),
            Err(message) => CallToolResult::structured_error(json!({ "error": message })),
        }
        .into())
    }
}

impl ServerHandler for McpServer {
    fn get_info(&self) -> InitializeResult {
        InitializeResult::new(ServerCapabilities::builder().enable_tools().build())
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.tools
            .iter()
            .find(|entry| entry.name == name)
            .map(|entry| entry.tool.clone())
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let writable = self
            .caller(&context)
            .map(|caller| caller.key.mcp_write)
            .unwrap_or(false);
        Ok(ListToolsResult::with_all_items(
            self.tools
                .iter()
                .filter(|entry| !entry.write || writable)
                .map(|entry| entry.tool.clone())
                .collect(),
        ))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        self.dispatch(request, context).await
    }
}

fn schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}

fn string(description: &str) -> Value {
    json!({"type": "string", "description": description})
}

fn integer(description: &str) -> Value {
    json!({"type": "integer", "description": description})
}

fn boolean(description: &str) -> Value {
    json!({"type": "boolean", "description": description})
}

fn strings(description: &str) -> Value {
    json!({"type": "array", "items": {"type": "string"}, "description": description})
}

/// Candidate pairs are positional `[provider_id, model]` arrays. Strict
/// upstream validators reject tuple-form `items` (an array of schemas), so the
/// pair shape is expressed as one inner array schema with fixed length.
fn candidate_pairs(description: &str) -> Value {
    json!({
        "type": "array",
        "items": {
            "type": "array",
            "items": {"anyOf": [{"type": "integer"}, {"type": "string"}]},
            "minItems": 2,
            "maxItems": 2,
            "description": "Exactly [integer provider id, string model]"
        },
        "description": description
    })
}

/// Period schema shared by every window-scoped read tool: the console's
/// sliding + calendar windows plus `custom` with explicit ISO 8601 bounds.
fn period_properties(default: &str) -> Value {
    json!({
        "period": {"type": "string", "enum": ["24 hours", "7 days", "30 days", "90 days", "today", "yesterday", "this week", "last week", "this month", "last month", "all", "custom"], "description": format!("Time window; defaults to {default}. Weeks start Monday; calendar windows are UTC")},
        "from": string("Custom window start, ISO 8601 (period=custom only)"),
        "to": string("Custom window end, ISO 8601, exclusive; span ≤ 366 days (period=custom only)")
    })
}

/// Merges extra properties into the shared period schema.
fn period_schema(default: &str, extra: Value) -> Value {
    let mut properties = period_properties(default);
    if let (Some(base), Some(extra)) = (properties.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            base.insert(key.clone(), value.clone());
        }
    }
    schema(properties, &[])
}

/// Reads the shared window arguments. Bounds validation lives in the store's
/// `period_window` contract, the same one the console endpoints use.
fn window_args(
    args: &Args,
    default: &str,
) -> Result<(String, Option<String>, Option<String>), String> {
    // An empty window/bound is treated like an omitted one; a non-string
    // value is still rejected by `optional_str`.
    Ok((
        args.optional_str("period")?
            .filter(|value| !value.is_empty())
            .unwrap_or(default)
            .to_string(),
        args.optional_str("from")?
            .filter(|value| !value.is_empty())
            .map(str::to_string),
        args.optional_str("to")?
            .filter(|value| !value.is_empty())
            .map(str::to_string),
    ))
}

/// Live-lane window argument: 1–3600 seconds, default 60 (the console's
/// routing map pulse). Present-but-invalid is an error, never a silent clamp.
fn live_window(args: &Args) -> Result<i64, String> {
    match args.optional_i64("window")? {
        Some(window) if (1..=3600).contains(&window) => Ok(window),
        Some(_) => Err("window must be an integer between 1 and 3600 seconds".into()),
        None => Ok(60),
    }
}

fn provider_json(provider: &crate::Provider, mode: &str) -> Value {
    json!({
        "id": provider.id,
        "name": provider.name,
        "protocol": provider.protocol.as_str(),
        "endpoint": provider.endpoint,
        "mode": mode,
        "models": provider.models,
        "key_count": provider.key_count,
        "group_id": provider.group_id,
        "enabled": provider.enabled,
        "plugin_id": provider.plugin_id,
        "proxy_pool_id": provider.proxy_pool_id,
    })
}

fn route_json(route: &crate::Route) -> Value {
    json!({
        "id": route.id,
        "slug": route.slug,
        "name": route.name,
        "description": route.description,
        "patterns": route.patterns,
        "is_default": route.is_default,
        "list_members": route.list_members,
        "enabled": route.enabled,
        "candidates": route.candidates.iter().map(|(provider_id, model)| json!([provider_id, model])).collect::<Vec<_>>(),
        "strategy": route.strategy,
        "weights": route.weights,
        "max_attempts": route.max_attempts,
        "headers": crate::rewrite::redacted_headers(&route.rewrite.headers),
        "param_replace": route.rewrite.param_replace,
        "prompt_replace": route.rewrite.prompt_replace,
        "param_defaults": route.rewrite.param_defaults,
    })
}

fn parse_protocol(value: &str) -> Result<crate::ProviderProtocol, String> {
    crate::ProviderProtocol::parse(value)
}

/// The optional `rewrite` argument of the provider and route update tools.
/// Each list is optional so an omitted one keeps its stored rules.
#[derive(serde::Deserialize)]
struct RewritePatch {
    #[serde(default)]
    headers: Option<Vec<crate::rewrite::HeaderRule>>,
    #[serde(default)]
    param_replace: Option<Vec<crate::rewrite::ParamReplaceRule>>,
    #[serde(default)]
    prompt_replace: Option<Vec<crate::rewrite::PromptReplaceRule>>,
    #[serde(default)]
    param_defaults: Option<Vec<crate::rewrite::ParamDefaultRule>>,
}

fn rewrite_schema(description: &str) -> Value {
    let rule = |properties: Value, required: &[&str]| {
        json!({
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false
        })
    };
    json!({
        "type": "object",
        "properties": {
            "headers": {
                "type": "array",
                "items": rule(json!({
                    "name": string("Header name; sensitive headers such as authorization, cookie, host and x-api-key are rejected"),
                    "value": string("Header value")
                }), &["name", "value"]),
                "description": "Static outbound headers"
            },
            "param_replace": {
                "type": "array",
                "items": rule(json!({
                    "field": string("Top-level body field, mainly model"),
                    "pattern": string("Rust regex; no lookaround or backreferences"),
                    "replacement": string("Replacement text; $1 inserts a capture")
                }), &["field", "pattern", "replacement"]),
                "description": "Regex rewrites of existing top-level string body fields"
            },
            "prompt_replace": {
                "type": "array",
                "items": rule(json!({
                    "pattern": string("Rust regex; no lookaround or backreferences"),
                    "replacement": string("Replacement text; $1 inserts a capture")
                }), &["pattern", "replacement"]),
                "description": "Regex rewrites of system-prompt text only"
            },
            "param_defaults": {
                "type": "array",
                "items": rule(json!({
                    "field": string("Top-level body field"),
                    "value": {"description": "JSON value inserted only when the field is absent"}
                }), &["field", "value"]),
                "description": "Only-if-absent body field defaults"
            }
        },
        "additionalProperties": false,
        "description": description
    })
}

/// Merges the optional `rewrite` argument over the stored rules: a list
/// present in the argument replaces the stored one, an omitted list is kept.
/// Reads expose header values as `[redacted]`, so an unchanged redacted value
/// sent back keeps its stored secret instead of overwriting it.
fn rewrite_patch(
    args: &Args,
    stored: &crate::rewrite::RewriteConfig,
) -> Result<crate::rewrite::RewriteConfig, String> {
    let Some(fields) = args.optional_object("rewrite")? else {
        return Ok(stored.clone());
    };
    let patch: RewritePatch = serde_json::from_value(Value::Object(fields.clone())).map_err(|_| {
        "rewrite must hold arrays of rule objects: headers {name, value}, param_replace {field, pattern, replacement}, prompt_replace {pattern, replacement}, param_defaults {field, value}".to_string()
    })?;
    let mut rewrite = stored.clone();
    if let Some(headers) = patch.headers {
        rewrite.headers = headers;
    }
    if let Some(param_replace) = patch.param_replace {
        rewrite.param_replace = param_replace;
    }
    if let Some(prompt_replace) = patch.prompt_replace {
        rewrite.prompt_replace = prompt_replace;
    }
    if let Some(param_defaults) = patch.param_defaults {
        rewrite.param_defaults = param_defaults;
    }
    crate::rewrite::restore_redacted_headers(&mut rewrite.headers, &stored.headers);
    crate::rewrite::validate(&rewrite)?;
    Ok(rewrite)
}

/// Value shape of one workspace setting `set_settings` may write. The store's
/// `validate_setting` owns the range contract; the kind only checks the JSON
/// type so a value such as the string "false" is rejected before it is stored.
#[derive(Clone, Copy)]
enum SettingKind {
    Integer,
    Boolean,
    Text,
    Codes,
    Enum(&'static [&'static str]),
    /// An array of strings whose values the store validates (privacy kinds
    /// and allowlist entries).
    Strings,
    /// Custom privacy detection rules; the privacy module owns the shape.
    PrivacyRule,
}

impl SettingKind {
    fn matches(self, value: &Value) -> bool {
        match self {
            Self::Integer => value.is_u64(),
            Self::Boolean => value.is_boolean(),
            Self::Text => value.is_string(),
            Self::Codes => value
                .as_array()
                .is_some_and(|codes| codes.iter().all(Value::is_u64)),
            Self::Enum(values) => value.as_str().is_some_and(|value| values.contains(&value)),
            Self::Strings => value
                .as_array()
                .is_some_and(|items| items.iter().all(Value::is_string)),
            Self::PrivacyRule => {
                crate::privacy::validate_setting("privacy_custom_rules", value).is_ok()
            }
        }
    }

    fn expected(self) -> &'static str {
        match self {
            Self::Integer => "an integer",
            Self::Boolean => "a boolean",
            Self::Text => "a string",
            Self::Codes => "an array of integers",
            Self::Enum(_) => "one of the listed values",
            Self::Strings => "an array of strings",
            Self::PrivacyRule => "an array of {kind, pattern} rules with valid regex patterns",
        }
    }

    fn schema(self, description: &str) -> Value {
        match self {
            Self::Enum(values) => {
                json!({"type": "string", "enum": values, "description": description})
            }
            Self::Codes => {
                json!({"type": "array", "items": {"type": "integer"}, "description": description})
            }
            Self::Strings => {
                json!({"type": "array", "items": {"type": "string"}, "description": description})
            }
            Self::PrivacyRule => {
                json!({
                    "type": "array",
                    "description": description,
                    "items": {
                        "type": "object",
                        "properties": {
                            "kind": string("Detection category the match counts as"),
                            "pattern": string("Rust regular expression; a capture group named value limits the replaced span"),
                        },
                        "required": ["kind", "pattern"],
                    }
                })
            }
            Self::Integer => integer(description),
            Self::Boolean => boolean(description),
            Self::Text => string(description),
        }
    }
}

/// Every setting `set_settings` accepts, with its value shape. The store's
/// allow-list is wider; settings missing here stay console-only.
const WRITABLE_SETTINGS: &[(&str, SettingKind, &str)] = &[
    (
        "connect_timeout_seconds",
        SettingKind::Integer,
        "Outbound connection timeout, 1-60 seconds",
    ),
    (
        "first_byte_timeout_seconds",
        SettingKind::Integer,
        "Wait for upstream response headers, 1-600 seconds",
    ),
    (
        "stream_idle_timeout_seconds",
        SettingKind::Integer,
        "Longest gap between upstream stream chunks, 1-600 seconds",
    ),
    (
        "max_attempts",
        SettingKind::Integer,
        "Failover attempt budget per request, 0-64; 0 retries every candidate in rounds until one succeeds",
    ),
    (
        "retry_after_cap_seconds",
        SettingKind::Integer,
        "Longest upstream Retry-After wait honored, 1-60 seconds",
    ),
    (
        "provider_monitor_interval_seconds",
        SettingKind::Integer,
        "Seconds between provider availability checks, 5-86400",
    ),
    (
        "provider_monitor_timeout_seconds",
        SettingKind::Integer,
        "Per-check probe timeout, 1-120 seconds",
    ),
    (
        "provider_monitor_failure_threshold",
        SettingKind::Integer,
        "Consecutive failed checks before a provider is marked offline, 1-10",
    ),
    (
        "provider_monitor_recovery_threshold",
        SettingKind::Integer,
        "Consecutive successful checks before it is marked online again, 1-10",
    ),
    (
        "provider_monitor_exempt_status_codes",
        SettingKind::Codes,
        "Upstream HTTP status codes that count as reachable rather than failed, 100-599",
    ),
    (
        "log_bodies",
        SettingKind::Boolean,
        "Record client request and response bodies of new requests",
    ),
    (
        "body_retention_days",
        SettingKind::Integer,
        "Days to keep request history and captured bodies, 0-3650; 0 keeps them forever",
    ),
    (
        "retry_empty_stream",
        SettingKind::Boolean,
        "Try the next candidate when a stream ends before any usable output",
    ),
    (
        "anthropic_fake_stream",
        SettingKind::Boolean,
        "Send Anthropic streaming requests upstream as non-streaming and re-emit the reply as a stream",
    ),
    (
        "normalize_text_tool_calls",
        SettingKind::Boolean,
        "Parse tool calls an upstream emitted as plain text inside a stream",
    ),
    (
        "ai_pool_enabled",
        SettingKind::Boolean,
        "Enable the AI service pool",
    ),
    (
        "proxy_pool_enabled",
        SettingKind::Boolean,
        "Master switch for outbound proxy pools",
    ),
    (
        "privacy_enabled",
        SettingKind::Boolean,
        "Master switch for local privacy protection of chat requests (off by default)",
    ),
    (
        "privacy_action",
        SettingKind::Enum(&["warn", "block", "redact"]),
        "What a request with sensitive content gets: a warning header and record, a rejection, or placeholders restored in the reply",
    ),
    (
        "privacy_restore",
        SettingKind::Boolean,
        "Replace request placeholders with their original values in the reply",
    ),
    (
        "privacy_kinds",
        SettingKind::Strings,
        "Enabled detection categories: email, phone, cn_mobile, id_card, account, payment_card, ip_address, url, common_secret; an empty array enables every category",
    ),
    (
        "privacy_allowlist",
        SettingKind::Strings,
        "Values never redacted: exact literals, host names covering their addresses and URLs, or CIDR blocks",
    ),
    (
        "privacy_custom_rules",
        SettingKind::PrivacyRule,
        "Additional detection rules: [{kind, pattern}] with a Rust regex; a group named value limits the match to that group",
    ),
    (
        "workspace_name",
        SettingKind::Text,
        "Workspace name shown in the console",
    ),
    (
        "gateway_deployment",
        SettingKind::Enum(&["local", "cloud"]),
        "Deployment shown for the gateway address",
    ),
    (
        "gateway_protocol",
        SettingKind::Enum(&["http", "https"]),
        "Protocol of the gateway address shown in the console",
    ),
    (
        "gateway_host",
        SettingKind::Text,
        "Host of the gateway address shown in the console",
    ),
    (
        "gateway_port",
        SettingKind::Text,
        "Port of the gateway address shown in the console",
    ),
];

/// Why `set_settings` refuses a store-recognized setting, when it does.
fn console_only_setting(key: &str) -> Option<&'static str> {
    match key {
        "sing_box_path" => {
            Some("it names a local executable the gateway spawns; change it in the console")
        }
        "mcp_server_enabled" => Some(
            "disabling the MCP server through MCP would lock every MCP client out; change it in the console",
        ),
        "require_totp_for_key_copy" => Some("it guards console key copy; change it in the console"),
        key if crate::normalize::is_normalize_key(key) => Some("use the set_normalize_rules tool"),
        _ => None,
    }
}

/// The management tools. Read tools need the key's MCP grant; write tools
/// additionally need `mcp_write` (checked in `dispatch`, hidden in `tools/list`).
/// Read surfaces mirror what the console can display; upstream key material,
/// client-key plaintexts and plugin secrets are never exposed.
fn definitions() -> Vec<McpTool> {
    vec![
        tool(
            "list_providers",
            false,
            "List configured providers with protocol, address, channel mode, group, enabled state, model list, upstream key count, proxy-pool binding, rewrite rules, address list (unified channels) and per-key model scopes. Never returns key material.",
            schema(json!({}), &[]),
            handler(|state, _args, _caller| async move {
                let providers = state.store.providers().await?;
                let mut rows = Vec::new();
                for provider in &providers {
                    let mode = state.store.provider_mode(provider.id).await?;
                    let keys = state.store.provider_keys(provider.id).await?;
                    let endpoints = state.store.provider_endpoints(provider.id).await?;
                    let mut row = provider_json(provider, &mode);
                    row["proxy_pool_id"] = json!(provider.proxy_pool_id);
                    row["headers"] =
                        json!(crate::rewrite::redacted_headers(&provider.rewrite.headers));
                    row["param_replace"] = json!(provider.rewrite.param_replace);
                    row["prompt_replace"] = json!(provider.rewrite.prompt_replace);
                    row["param_defaults"] = json!(provider.rewrite.param_defaults);
                    row["keys"] = json!(keys.iter().map(|key| json!({"id": key.id, "models": key.models, "endpoint_id": key.endpoint_id})).collect::<Vec<_>>());
                    row["endpoints"] = json!(
                        endpoints
                            .iter()
                            .map(
                                |endpoint| json!({"id": endpoint.id, "endpoint": endpoint.endpoint})
                            )
                            .collect::<Vec<_>>()
                    );
                    rows.push(row);
                }
                Ok(json!({"providers": rows}))
            }),
        ),
        tool(
            "list_routes",
            false,
            "List smart routes with ordered candidates ([provider_id, model]), strategy, weights, match patterns and enabled state.",
            schema(json!({}), &[]),
            handler(|state, _args, _caller| async move {
                let routes = state.store.routes().await?;
                Ok(json!({"routes": routes.iter().map(route_json).collect::<Vec<_>>()}))
            }),
        ),
        tool(
            "get_usage",
            false,
            "Token and cost usage over a window, grouped by key, route, provider, model, upstream_model (the served name after rewriting/failover) or client (raw User-Agent). Counts each request once; provider/model/upstream_model groups count successful requests only. Grouping is by identity, so two keys sharing a name stay separate rows (key rows carry client_key_id and a nested called-model breakdown, provider rows provider_id; the name is display-only). key_id scopes every measure to one client key. Global view: includes traffic from every key.",
            period_schema(
                "7 days",
                json!({
                    "group_by": {"type": "string", "enum": ["key", "route", "provider", "model", "upstream_model", "client"], "description": "Grouping dimension; defaults to route"},
                    "key_id": integer("Scope every measure to this client key id; unknown ids are an error")
                }),
            ),
            handler(|state, args, _caller| async move {
                let (period, from, to) = window_args(&args, "7 days")?;
                let group_by = args.optional_non_empty_str("group_by")?.unwrap_or("route");
                let key_id = args.optional_i64("key_id")?;
                if let Some(id) = key_id {
                    crate::admin::require_key_scope(&state, id).await?;
                }
                state
                    .store
                    .usage_for(&period, group_by, from.as_deref(), to.as_deref(), key_id)
                    .await
            }),
        ),
        tool(
            "list_requests",
            false,
            "Recent inference requests (newest 200), optionally filtered by client key name, route slug or status. Statuses are the stored values: success, failed, cancelled, pending (accepted, not yet routed), routing (in flight), no_route (no route matched), denied (key not authorized for the model), quota_denied, invalid (undecodable request). Global view: includes other keys' traffic and client IPs.",
            schema(
                json!({
                    "client_name": string("Filter by client key name"),
                    "route": string("Filter by route slug"),
                    "status": {"type": "string", "enum": ["success", "failed", "cancelled", "pending", "routing", "no_route", "denied", "quota_denied", "invalid"], "description": "Filter by stored request status"},
                    "limit": integer("Maximum rows, 1-200; defaults to 50")
                }),
                &[],
            ),
            handler(|state, args, _caller| async move {
                let records = state.store.requests().await?;
                // Empty filter strings mean "no filter"; wrong types are errors.
                let key = args
                    .optional_str("client_name")?
                    .filter(|value| !value.is_empty());
                let route = args
                    .optional_str("route")?
                    .filter(|value| !value.is_empty());
                let status = args
                    .optional_str("status")?
                    .filter(|value| !value.is_empty());
                let limit = args.optional_i64("limit")?.unwrap_or(50).clamp(1, 200) as usize;
                let rows = records
                    .iter()
                    .filter(|record| key.is_none_or(|name| record.key.as_deref() == Some(name)))
                    .filter(|record| route.is_none_or(|slug| record.route.as_deref() == Some(slug)))
                    .filter(|record| status.is_none_or(|value| record.status == value))
                    .take(limit)
                    .collect::<Vec<_>>();
                Ok(json!({"requests": rows, "window": 200}))
            }),
        ),
        tool(
            "list_audit",
            false,
            "MCP call audit log: which key called which tool, when, with what masked arguments and outcome. Global view across every MCP-enabled key.",
            schema(
                json!({"limit": integer("Maximum rows, 1-1000; defaults to 50")}),
                &[],
            ),
            handler(|state, args, _caller| async move {
                let limit = match args.optional_i64("limit")? {
                    Some(limit) if (1..=1000).contains(&limit) => limit,
                    Some(_) => return Err("limit must be between 1 and 1000".into()),
                    None => 50,
                };
                let rows = state.store.mcp_audit(limit).await?;
                Ok(json!({"audit": rows}))
            }),
        ),
        tool(
            "get_analytics",
            false,
            "Window aggregates behind the console Overview and Trends: totals (requests, success, tokens, cost, latency, priced/unpriced request counts), the preceding comparison window (previous_totals, null for all), bucketed series, per-model success counts, per-provider attempt/request health, per-provider series and per-route performance, plus gateway-wide coverage. key_id scopes every aggregate to one client key (cancelled requests stay counted, like the console totals).",
            period_schema(
                "30 days",
                json!({"key_id": integer("Scope every aggregate to this client key id; unknown ids are an error")}),
            ),
            handler(|state, args, _caller| async move {
                let (period, from, to) = window_args(&args, "30 days")?;
                let key_id = args.optional_i64("key_id")?;
                if let Some(id) = key_id {
                    crate::admin::require_key_scope(&state, id).await?;
                }
                state
                    .store
                    .analytics_for(&period, from.as_deref(), to.as_deref(), key_id)
                    .await
            }),
        ),
        tool(
            "get_usage_series",
            false,
            "Per-dimension time series on the same bucket keys as get_analytics.series (hourly for spans ≤ 24 hours, daily otherwise; empty buckets omitted). Rows carry requests, input/output/cached/reasoning tokens and cost_micros per group per bucket. key_id scopes every row to one client key.",
            period_schema(
                "30 days",
                json!({
                    "group_by": {"type": "string", "enum": ["key", "route", "provider", "model", "upstream_model", "client"], "description": "Grouping dimension; defaults to key"},
                    "key_id": integer("Scope every row to this client key id; unknown ids are an error")
                }),
            ),
            handler(|state, args, _caller| async move {
                let (period, from, to) = window_args(&args, "30 days")?;
                let group_by = args.optional_non_empty_str("group_by")?.unwrap_or("key");
                let key_id = args.optional_i64("key_id")?;
                if let Some(id) = key_id {
                    crate::admin::require_key_scope(&state, id).await?;
                }
                state
                    .store
                    .usage_series(&period, group_by, from.as_deref(), to.as_deref(), key_id)
                    .await
            }),
        ),
        tool(
            "get_live_usage",
            false,
            "Live pulse over the last window seconds: per client-key/model aggregates (requests, tokens, output tokens per second, cache hit rate) read straight from request rows. Cancelled requests excluded. This is what the Overview routing map polls.",
            schema(
                json!({"window": integer("Window in seconds, 1-3600; defaults to 60")}),
                &[],
            ),
            handler(|state, args, _caller| async move {
                let window = live_window(&args)?;
                state.store.usage_live(window).await
            }),
        ),
        tool(
            "get_live_routing",
            false,
            "Live routing map: every request whose END time falls in the last window seconds, each with its full ordered attempt chain (provider, upstream key id, per-hop status/error/latency), plus the upstream-key cooldowns currently in effect. Cancelled requests excluded.",
            schema(
                json!({"window": integer("Window in seconds, 1-3600; defaults to 60")}),
                &[],
            ),
            handler(|state, args, _caller| async move {
                let window = live_window(&args)?;
                crate::admin::routing_records_value(&state, window).await
            }),
        ),
        tool(
            "get_key_usage",
            false,
            "Per-key quota meters behind the console key rows and the Overview quota card: period usage (requests, successful, tokens, cost) plus the live counters limits are checked against — all-time token_limit_used, today's amount_used_today_micros and the current minute's rpm_used/tpm_used. Zero-filled for every existing key.",
            period_schema("30 days", json!({})),
            handler(|state, args, _caller| async move {
                let (period, from, to) = window_args(&args, "30 days")?;
                let keys = state
                    .store
                    .client_key_usage(&period, from.as_deref(), to.as_deref())
                    .await?;
                Ok(json!({"keys": keys}))
            }),
        ),
        tool(
            "list_client_keys",
            false,
            "Client API keys with metadata, limits, expiry, enabled state, MCP grants, the masked token hint and policy (model scope, model groups, IP whitelist, per-model quotas, allowed groups, excluded providers). Includes disabled keys. Never returns key material: token_hint is an irreversible display mask, not the plaintext.",
            schema(json!({}), &[]),
            handler(|state, _args, _caller| async move {
                let keys = crate::admin::client_keys_value(&state).await?;
                Ok(json!({"keys": keys}))
            }),
        ),
        tool(
            "get_model_catalog",
            false,
            "Model Plaza catalog: every provider model with its base-model family, synced reference metadata (display name, context length, modalities, capabilities, reference prices in nanos/token) and per-channel rows (provider, group, protocol, enabled, scoped key count, configured prices in USD micros per million tokens, owning enabled routes). Reference prices are labeled reference; configured prices are what billing uses.",
            schema(json!({}), &[]),
            handler(|state, _args, _caller| async move {
                crate::admin::model_catalog_value(&state).await
            }),
        ),
        tool(
            "list_channel_errors",
            false,
            "Search retained channel errors across the gateway, newest attempt first. Includes retries even if the request succeeded. status describes the attempt, request_status the request. Transport errors have null http_status. No request bodies are returned. Use request_id with get_request_attempts to inspect one request.",
            schema(
                json!({
                    "provider_id": integer("Filter by channel id from list_providers"),
                    "provider": string("Filter by current provider name"),
                    "model": string("Filter by upstream model id"),
                    "http_status": integer("Filter by a recorded upstream HTTP status from 100 to 599"),
                    "before_id": integer("Use next_before_id with the same filters to fetch older attempts"),
                    "limit": integer("Maximum rows, 1-100; defaults to 20")
                }),
                &[],
            ),
            handler(|state, args, _caller| async move {
                state
                    .store
                    .channel_errors(crate::attempts::ChannelErrorFilter {
                        provider_id: args.optional_i64("provider_id")?,
                        provider: args.optional_non_empty_str("provider")?,
                        model: args.optional_non_empty_str("model")?,
                        http_status: args.optional_i64("http_status")?,
                        before_id: args.optional_i64("before_id")?,
                        limit: args.optional_i64("limit")?,
                    })
                    .await
            }),
        ),
        tool(
            "get_request_attempts",
            false,
            "Ordered attempt chain of one request with provider id, upstream key id, model, status, error, tokens, latency and time. Unknown ids return an empty chain. The optional full log adds the request record and saved bodies (null when unavailable).",
            schema(
                json!({
                    "request_id": string("Request id from list_requests or list_channel_errors"),
                    "include_full_log": boolean("Also fetch request metadata and recorded request and response bodies. May contain private conversations, up to 1 MiB per body. Defaults to false.")
                }),
                &["request_id"],
            ),
            handler(|state, args, _caller| async move {
                let id = args.str("request_id")?;
                let include_full_log = args.optional_bool("include_full_log")?.unwrap_or(false);
                let attempts = state.store.attempts(id).await?;
                let mut result = json!({"request_id": id, "attempts": attempts});
                if include_full_log {
                    result["request"] = json!(state.store.request_record(id).await?);
                    result["bodies"] = match state.store.request_bodies(id).await? {
                        Some((request, response)) => json!({
                            "request_body": request,
                            "response_body": response,
                        }),
                        None => Value::Null,
                    };
                }
                Ok(result)
            }),
        ),
        tool(
            "get_request_bodies",
            false,
            "The recorded raw inbound request body and reconstructed client-protocol response body of one request, when body logging was enabled at relay time. Error when no bodies were recorded (logging off, or the retention window removed them). Bodies may contain conversation content and are capped at 1 MiB each.",
            schema(
                json!({"request_id": string("Request id from list_requests (has_body=true)")}),
                &["request_id"],
            ),
            handler(|state, args, _caller| async move {
                let id = args.str("request_id")?;
                match state.store.request_bodies(id).await? {
                    Some((request_body, response_body)) => Ok(json!({
                        "request_id": id,
                        "request_body": request_body,
                        "response_body": response_body,
                    })),
                    None => Err("no bodies recorded for this request".into()),
                }
            }),
        ),
        tool(
            "list_groups",
            false,
            "Both grouping surfaces the console edits: channel groups (provider organization) and model groups (client-key authorization scopes). The model-group list starts with the built-in virtual group id -1 (every enabled route slug plus its candidate models, recomputed live); it can never be edited or deleted.",
            schema(json!({}), &[]),
            handler(|state, _args, _caller| async move {
                let channel_groups = state.store.channel_groups().await?;
                let model_groups = state.store.model_groups().await?;
                Ok(json!({"channel_groups": channel_groups, "model_groups": model_groups}))
            }),
        ),
        tool(
            "list_plugins",
            false,
            "Installed WASM plugins: id, name, version, enabled state, runtime status, manifest events/permissions/priority, config schema and current config, sandboxed-UI presence, package SHA256 and timestamps. Never exposes wasm bytes, UI assets or plugin secrets.",
            schema(json!({}), &[]),
            handler(|state, _args, _caller| async move {
                let plugins = crate::admin::plugin_list_value(&state, false).await?;
                Ok(json!({"plugins": plugins}))
            }),
        ),
        tool(
            "get_settings",
            false,
            "Gateway workspace settings as stored (the server-side fields the Settings page shows): runtime retry/timeout budgets, body logging and retention, workspace name and gateway address, normalization rules, AI-pool/proxy/MCP switches. Browser-local preferences (language, theme, layout) are not gateway state and never appear here.",
            schema(json!({}), &[]),
            handler(|state, _args, _caller| async move {
                let settings = state.store.settings().await?;
                Ok(json!({"settings": settings}))
            }),
        ),
        tool(
            "list_proxy_pools",
            false,
            "Outbound proxy pools with their entries, passive per-entry health (consecutive failures, cooldown, last error/latency) and subscription feeds (masked URL only — the full URL embeds account tokens and never leaves the gateway). Entry credentials are presence-only (has_secret); tunnel entries show their loopback SOCKS inlet port. Includes the sing-box sidecar status.",
            schema(json!({}), &[]),
            handler(|state, _args, _caller| async move {
                let pools = state.store.proxy_pools().await?;
                let mut rows = Vec::new();
                for pool in pools {
                    let entries = state.store.proxy_entries(pool.id).await?;
                    let health = state.store.proxy_health(pool.id).await?;
                    let subscriptions = state.store.proxy_subscriptions(pool.id).await?;
                    rows.push(json!({
                        "pool": pool,
                        "entries": entries,
                        "health": health,
                        "subscriptions": subscriptions,
                    }));
                }
                Ok(json!({"pools": rows, "tunnel": state.tunnels.status()}))
            }),
        ),
        tool(
            "list_live_requests",
            false,
            "Streaming requests in flight right now (process memory, cleared when each stream ends or disconnects): per request the output characters accumulated so far and any token usage the upstream reported mid-stream. OpenAI-style upstreams report usage only at the end, so tokens often stay 0 while characters grow. Empty when nothing is running.",
            schema(json!({}), &[]),
            handler(|state, _args, _caller| async move {
                Ok(json!({"requests": state.live.snapshot()}))
            }),
        ),
        tool(
            "get_provider_monitor_history",
            false,
            "Recent availability checks of every provider whose monitor is enabled, oldest first, at most limit checks per provider.",
            schema(
                json!({"limit": integer("Checks per provider, 1-128; defaults to 24")}),
                &[],
            ),
            handler(|state, args, _caller| async move {
                let limit = args.optional_i64("limit")?.unwrap_or(24);
                Ok(json!({"checks": state.store.provider_monitor_history(limit).await?}))
            }),
        ),
        tool(
            "get_fingerprint_history",
            false,
            "Stored model fingerprint tests of one provider model, newest first (up to 20): decision, predicted model, probability in basis points, error and time. Input errors are not tests and never appear here.",
            schema(
                json!({
                    "id": integer("Provider id"),
                    "model": string("Model id served by that provider")
                }),
                &["id", "model"],
            ),
            handler(|state, args, _caller| async move {
                let id = args.i64("id")?;
                let model = args.str("model")?.trim();
                state.store.provider(id).await?;
                Ok(json!({"runs": state.store.fingerprint_runs(id, model).await?}))
            }),
        ),
        tool(
            "check_update",
            false,
            "Compare the running version with the latest GitHub release: latest version, release notes, publish time, whether an update is available and whether this platform has a package. Reads the release feed only; nothing is downloaded, staged or applied.",
            schema(json!({}), &[]),
            handler(|state, _args, _caller| async move {
                crate::self_update::check_update_value(&state).await
            }),
        ),
        tool(
            "create_provider",
            true,
            "Create a single-address provider without upstream keys (add keys in the console before it can serve inference). Models are required and non-empty.",
            schema(
                json!({
                    "name": string("Provider display name"),
                    "protocol": {"type": "string", "enum": ["openai", "openai-chat-first", "openai-responses", "openai-chat-only", "openai-responses-only", "anthropic", "gemini"], "description": "Upstream protocol and OpenAI endpoint policy"},
                    "endpoint": string("HTTP(S) base URL, e.g. https://api.example.com/v1"),
                    "models": strings("Model ids this provider serves"),
                    "group_id": string("Channel group id; defaults to official"),
                    "enabled": boolean("Defaults to true")
                }),
                &["name", "protocol", "endpoint", "models"],
            ),
            handler(|state, args, _caller| async move {
                let models = args.strings("models")?;
                if models.is_empty() {
                    return Err("models must not be empty".into());
                }
                let enabled = args.optional_bool("enabled")?.unwrap_or(true);
                let provider = state
                    .store
                    .create_provider_without_keys_with_options(
                        crate::NewProvider {
                            name: args.str("name")?.to_string(),
                            protocol: parse_protocol(args.str("protocol")?)?,
                            endpoint: args.str("endpoint")?.to_string(),
                            models,
                            plugin_id: None,
                            mode: "single".into(),
                            rewrite: Default::default(),
                        },
                        enabled,
                        args.optional_non_empty_str("group_id")?
                            .unwrap_or("official"),
                    )
                    .await?;
                publish(&state, &["providers", "routes"]).await?;
                let provider = state.store.provider(provider.id).await?;
                Ok(provider_json(&provider, "single"))
            }),
        ),
        tool(
            "update_provider",
            true,
            "Partially update a provider: only the fields you pass change. Keys, plugin binding, channel mode and enabled state stay as stored; unified-channel addresses must be edited in the console.",
            schema(
                json!({
                    "id": integer("Provider id"),
                    "name": string("New display name"),
                    "endpoint": string("New HTTP(S) base URL (single-address providers only)"),
                    "models": strings("Replacement model list; prunes route candidates that no longer exist"),
                    "group_id": string("New channel group id"),
                    "protocol": {"type": "string", "enum": ["openai", "openai-chat-first", "openai-responses", "openai-chat-only", "openai-responses-only", "anthropic", "gemini"], "description": "New upstream protocol and OpenAI endpoint policy"},
                    "proxy_pool_id": {"type": ["integer", "null"], "description": "Outbound proxy pool to bind; null connects directly; omit to keep the stored binding"},
                    "rewrite": rewrite_schema("Replaces the stored rewrite rules list by list: a list present here replaces the stored one (an empty array clears it), an omitted list is kept. Header values read back as [redacted] keep their stored value when sent unchanged."),
                    "monitor": {
                        "type": "object",
                        "properties": {
                            "enabled": boolean("Run periodic availability checks for this provider"),
                            "interval_seconds": integer("Seconds between checks, 5-86400"),
                            "timeout_seconds": integer("Per-check timeout, 1-120 seconds"),
                            "failure_threshold": integer("Consecutive failed checks before it is marked offline, 1-10"),
                            "recovery_threshold": integer("Consecutive successful checks before it is marked online again, 1-10")
                        },
                        "required": ["enabled"],
                        "additionalProperties": false,
                        "description": "Availability monitor settings; omitted numbers keep the stored ones"
                    },
                    "auto_sync_models": boolean("Enable or disable the hourly automatic model catalog sync")
                }),
                &["id"],
            ),
            handler(|state, args, _caller| async move {
                let id = args.i64("id")?;
                let models = args.optional_strings("models")?;
                let existing = state.store.provider(id).await?;
                // Every field is parsed and validated before the first write,
                // so a rejected rule or monitor range never leaves a
                // half-applied edit.
                let rewrite = rewrite_patch(&args, &existing.rewrite)?;
                let monitor = match args.optional_object("monitor")? {
                    Some(fields) => {
                        let fields = Args(Value::Object(fields.clone()));
                        let current = state.store.provider_monitor(id).await?;
                        let interval_seconds = fields
                            .optional_i64("interval_seconds")?
                            .unwrap_or(current.interval_seconds);
                        let timeout_seconds = fields
                            .optional_i64("timeout_seconds")?
                            .unwrap_or(current.timeout_seconds);
                        let failure_threshold = fields
                            .optional_i64("failure_threshold")?
                            .unwrap_or(current.failure_threshold);
                        let recovery_threshold = fields
                            .optional_i64("recovery_threshold")?
                            .unwrap_or(current.recovery_threshold);
                        Store::validate_provider_monitor_policy(
                            interval_seconds,
                            timeout_seconds,
                            failure_threshold,
                            recovery_threshold,
                        )?;
                        Some((
                            fields.bool("enabled")?,
                            interval_seconds,
                            timeout_seconds,
                            failure_threshold,
                            recovery_threshold,
                        ))
                    }
                    None => None,
                };
                let auto_sync_models = args.optional_bool("auto_sync_models")?;
                let provider = state
                    .store
                    .patch_provider(
                        id,
                        crate::updates::ProviderPatch {
                            name: args.optional_non_empty_str("name")?,
                            endpoint: args.optional_non_empty_str("endpoint")?,
                            models: models.as_deref(),
                            group: args.optional_non_empty_str("group_id")?,
                            protocol: args
                                .optional_non_empty_str("protocol")?
                                .map(parse_protocol)
                                .transpose()?,
                            proxy_pool_id: args.optional_nullable_i64("proxy_pool_id")?,
                            rewrite: Some(&rewrite),
                        },
                    )
                    .await?;
                if let Some((
                    enabled,
                    interval_seconds,
                    timeout_seconds,
                    failure_threshold,
                    recovery_threshold,
                )) = monitor
                {
                    state
                        .store
                        .update_provider_monitor(
                            id,
                            enabled,
                            interval_seconds,
                            timeout_seconds,
                            failure_threshold,
                            recovery_threshold,
                        )
                        .await?;
                }
                if let Some(enabled) = auto_sync_models {
                    state.store.set_provider_model_sync(id, enabled).await?;
                }
                publish(&state, &["providers", "routes"]).await?;
                let mode = state.store.provider_mode(id).await?;
                Ok(provider_json(&provider, &mode))
            }),
        ),
        tool(
            "create_route",
            true,
            "Create a smart route. Candidates are [provider_id, model] pairs in preference order; patterns default to the slug. Keys that already selected every route are auto-granted the new slug.",
            schema(
                json!({
                    "slug": string("Route id clients request, e.g. gpt-4o-mini"),
                    "name": string("Display name; defaults to the slug"),
                    "description": string("Optional description"),
                    "candidates": candidate_pairs("[provider_id, model] pairs in preference order; each pair is [integer provider id, string model]"),
                    "patterns": strings("Glob patterns. Omit for [slug] or pass [] to prevent model sync from adding candidates."),
                    "strategy": {"type": "string", "enum": ["conversation-sticky", "priority", "weighted", "round-robin", "random", "p2c", "least-used", "cost-optimized", "latency", "context-fit", "sticky"], "description": "Candidate ordering; defaults to conversation-sticky"},
                    "weights": {"type": "array", "items": {"type": "integer"}, "description": "Per-candidate weights 1-100 (weighted strategy); must match candidates"},
                    "max_attempts": {"type": "integer", "description": "Attempt budget 1-64; 0 = retry all candidates in rounds until one succeeds; omit to use the gateway setting"},
                    "list_members": boolean("List member models in /v1/models; defaults to false"),
                    "enabled": boolean("Defaults to true")
                }),
                &["slug", "candidates"],
            ),
            handler(|state, args, _caller| async move {
                let slug = args.str("slug")?.to_string();
                let candidates = args
                    .optional_candidates("candidates")?
                    .filter(|candidates| !candidates.is_empty())
                    .ok_or("at least one candidate required")?;
                let strategy = args
                    .optional_non_empty_str("strategy")?
                    .unwrap_or(crate::strategy::DEFAULT_STRATEGY);
                if crate::strategy::Strategy::parse(strategy).is_none() {
                    return Err(format!("unknown route strategy: {strategy}"));
                }
                let weights = args.optional_i64s("weights")?.unwrap_or_default();
                if !weights.is_empty() && weights.len() != candidates.len() {
                    return Err("weights must match candidates".into());
                }
                // Validate before any write so a rejected budget never leaves
                // a half-created route behind.
                let max_attempts = args.optional_i64("max_attempts")?;
                if let Some(value) = max_attempts
                    && !(0..=64).contains(&value)
                {
                    return Err(
                        "max_attempts must be an integer between 0 and 64 (0 = unlimited)".into(),
                    );
                }
                let patterns = args
                    .optional_strings("patterns")?
                    .unwrap_or_else(|| vec![slug.clone()]);
                let enabled = args.optional_bool("enabled")?.unwrap_or(true);
                let (provider_id, model) = candidates[0].clone();
                let name = args
                    .optional_non_empty_str("name")?
                    .unwrap_or(&slug)
                    .to_string();
                let description = args.optional_str("description")?.unwrap_or("").to_string();
                let (route, updated_keys) = state
                    .store
                    .create_route_with_options(
                        crate::NewRoute {
                            slug: slug.clone(),
                            name,
                            description,
                            patterns,
                            provider_id,
                            model,
                            is_default: false,
                            list_members: args.optional_bool("list_members")?.unwrap_or(false),
                            candidates,
                            rewrite: Default::default(),
                        },
                        crate::store::RouteCreateOptions {
                            enabled,
                            strategy,
                            weights: &weights,
                            max_attempts,
                        },
                    )
                    .await?;
                let refreshed = publish(&state, &["routes"]).await;
                if updated_keys > 0 {
                    // The key scopes are already committed; publish them even
                    // when the snapshot refresh failed.
                    state.events.publish(&["keys"]);
                }
                refreshed?;
                let route = state
                    .store
                    .route_by_id(route.id)
                    .await?
                    .ok_or("route not saved")?;
                Ok(route_json(&route))
            }),
        ),
        tool(
            "update_route",
            true,
            "Partially update a route: only the fields you pass change. Enabled state stays as stored.",
            schema(
                json!({
                    "id": integer("Route id"),
                    "slug": string("New route id"),
                    "name": string("New display name"),
                    "description": string("New description"),
                    "patterns": strings("Replacement glob patterns. Pass [] to clear patterns and prevent model sync from adding candidates."),
                    "candidates": candidate_pairs("Replacement [provider_id, model] pairs; each pair is [integer provider id, string model]"),
                    "strategy": {"type": "string", "enum": ["conversation-sticky", "priority", "weighted", "round-robin", "random", "p2c", "least-used", "cost-optimized", "latency", "context-fit", "sticky"]},
                    "weights": {"type": "array", "items": {"type": "integer"}, "description": "Per-candidate weights 1-100; must match the resulting candidates"},
                    "max_attempts": {"type": ["integer", "null"], "description": "Attempt budget 1-64; 0 = retry all candidates in rounds until one succeeds; null clears the override (inherit the gateway setting); omit to keep"},
                    "is_default": boolean("Serve this route when no other route matches; omit to keep"),
                    "list_members": boolean("List the candidate models in /v1/models; omit to keep"),
                    "rewrite": rewrite_schema("Replaces the stored rewrite rules list by list: a list present here replaces the stored one (an empty array clears it), an omitted list is kept. Header values read back as [redacted] keep their stored value when sent unchanged.")
                }),
                &["id"],
            ),
            handler(|state, args, _caller| async move {
                let id = args.i64("id")?;
                let existing = state
                    .store
                    .route_by_id(id)
                    .await?
                    .ok_or("route not found")?;
                let rewrite = rewrite_patch(&args, &existing.rewrite)?;
                let candidates = args
                    .optional_candidates("candidates")?
                    .unwrap_or_else(|| existing.candidates.clone());
                let weights = args.optional_i64s("weights")?;
                if let Some(weights) = weights.as_deref()
                    && weights.len() != candidates.len()
                {
                    return Err("weights must match candidates".into());
                }
                let max_attempts = if args.object()?.contains_key("max_attempts") {
                    let value = args.optional_i64("max_attempts")?;
                    if let Some(value) = value
                        && !(0..=64).contains(&value)
                    {
                        return Err(
                            "max_attempts must be an integer between 0 and 64 (0 = unlimited)"
                                .into(),
                        );
                    }
                    Some(value)
                } else {
                    None
                };
                let patterns = args
                    .optional_strings("patterns")?
                    .unwrap_or_else(|| existing.patterns.clone());
                let slug = args
                    .optional_non_empty_str("slug")?
                    .unwrap_or(&existing.slug);
                let name = args
                    .optional_non_empty_str("name")?
                    .unwrap_or(&existing.name);
                // An empty description is a real value here: it clears the text.
                let description = args
                    .optional_str("description")?
                    .unwrap_or(&existing.description);
                let strategy = args.optional_non_empty_str("strategy")?;
                state
                    .store
                    .update_route_with_max_attempts(
                        id,
                        crate::updates::RouteUpdate {
                            slug,
                            name,
                            description,
                            patterns: &patterns,
                            is_default: args
                                .optional_bool("is_default")?
                                .unwrap_or(existing.is_default),
                            list_members: args
                                .optional_bool("list_members")?
                                .unwrap_or(existing.list_members),
                            enabled: existing.enabled,
                            candidates: &candidates,
                            strategy,
                            weights: weights.as_deref(),
                            rewrite: &rewrite,
                        },
                        max_attempts,
                    )
                    .await?;
                publish(&state, &["routes"]).await?;
                let route = state
                    .store
                    .route_by_id(id)
                    .await?
                    .ok_or("route not found")?;
                Ok(route_json(&route))
            }),
        ),
        tool(
            "delete_route",
            true,
            "Delete one route and its candidates. Request history keeps the recorded slug.",
            schema(json!({"id": integer("Route id")}), &["id"]),
            handler(|state, args, _caller| async move {
                let id = args.i64("id")?;
                let route = state
                    .store
                    .route_by_id(id)
                    .await?
                    .ok_or("route not found")?;
                state.store.delete_route(id).await?;
                publish(&state, &["routes"]).await?;
                Ok(json!({"deleted": route.slug}))
            }),
        ),
        tool(
            "set_provider_enabled",
            true,
            "Enable or disable a provider. Disabled providers are skipped by routing and reported unavailable in route tests.",
            schema(
                json!({"id": integer("Provider id"), "enabled": boolean("Target state")}),
                &["id", "enabled"],
            ),
            handler(|state, args, _caller| async move {
                let id = args.i64("id")?;
                let enabled = args.bool("enabled")?;
                state.store.provider(id).await?;
                state.store.set_provider_enabled(id, enabled).await?;
                publish(&state, &["providers", "routes"]).await?;
                Ok(json!({"id": id, "enabled": enabled}))
            }),
        ),
        tool(
            "set_route_enabled",
            true,
            "Enable or disable a route. Disabled routes are not matched by inference and not listed in /v1/models.",
            schema(
                json!({"id": integer("Route id"), "enabled": boolean("Target state")}),
                &["id", "enabled"],
            ),
            handler(|state, args, _caller| async move {
                let id = args.i64("id")?;
                let enabled = args.bool("enabled")?;
                state
                    .store
                    .route_by_id(id)
                    .await?
                    .ok_or("route not found")?;
                state.store.set_route_enabled(id, enabled).await?;
                publish(&state, &["routes"]).await?;
                Ok(json!({"id": id, "enabled": enabled}))
            }),
        ),
        tool(
            "set_model_price",
            true,
            "Set a channel's configured prices in USD micros per million tokens. Input and output must be positive; cache_read_price_micros / cache_write_price_micros 0 means unset (billed at the input price).",
            schema(
                json!({
                    "provider_id": integer("Provider id"),
                    "model": string("Model id served by that provider"),
                    "input_price_micros": integer("USD micros per million input tokens"),
                    "output_price_micros": integer("USD micros per million output tokens"),
                    "cache_read_price_micros": integer("USD micros per million cached input tokens; 0 = unset"),
                    "cache_write_price_micros": integer("USD micros per million cache-creation input tokens; 0 = unset")
                }),
                &[
                    "provider_id",
                    "model",
                    "input_price_micros",
                    "output_price_micros",
                ],
            ),
            handler(|state, args, _caller| async move {
                let provider_id = args.i64("provider_id")?;
                let model = args.str("model")?;
                let provider = state.store.provider(provider_id).await?;
                if !provider.models.iter().any(|stored| stored == model) {
                    return Err(format!(
                        "provider {} does not serve model {model}",
                        provider.name
                    ));
                }
                let cache = args.optional_i64("cache_read_price_micros")?.unwrap_or(0);
                let cache_write = args.optional_i64("cache_write_price_micros")?.unwrap_or(0);
                state
                    .store
                    .set_model_price(
                        provider_id,
                        model,
                        args.i64("input_price_micros")?,
                        args.i64("output_price_micros")?,
                        cache,
                        cache_write,
                    )
                    .await?;
                publish(&state, &["providers", "routes"]).await?;
                Ok(
                    json!({"provider_id": provider_id, "model": model, "cache_read_price_micros": cache, "cache_write_price_micros": cache_write}),
                )
            }),
        ),
        tool(
            "test_route",
            true,
            "Send one real minimal inference ping per route candidate through the same legs and rewriting as inference. Costs a small amount of upstream usage; writes no request log.",
            schema(json!({"id": integer("Route id")}), &["id"]),
            handler(|state, args, _caller| async move {
                let id = args.i64("id")?;
                let route = state
                    .store
                    .route_by_id(id)
                    .await?
                    .ok_or("route not found")?;
                let providers = state.store.providers().await?;
                let mut results = Vec::new();
                for (provider_id, model) in &route.candidates {
                    let Some(provider) = providers
                        .iter()
                        .find(|provider| provider.id == *provider_id)
                    else {
                        results.push(json!({"provider_id": provider_id, "provider": null, "model": model, "enabled": false, "result": {"ok": false, "error": "provider not found"}}));
                        continue;
                    };
                    if !provider.enabled {
                        results.push(json!({"provider_id": provider.id, "provider": provider.name, "model": model, "enabled": false, "result": {"ok": false, "error": "provider disabled"}}));
                        continue;
                    }
                    let outcome = match crate::probe::probe_route_candidate(
                        &state,
                        provider,
                        model,
                        &route.rewrite,
                    )
                    .await
                    {
                        Ok(outcome) => outcome,
                        Err(message) => {
                            results.push(json!({"provider_id": provider.id, "provider": provider.name, "model": model, "enabled": true, "result": {"ok": false, "error": message}}));
                            continue;
                        }
                    };
                    results.push(json!({"provider_id": provider.id, "provider": provider.name, "model": model, "enabled": true, "result": outcome.to_json()}));
                }
                Ok(json!({"route": route.slug, "candidates": results}))
            }),
        ),
        tool(
            "set_normalize_rules",
            true,
            "Replace model-name normalization rules for display grouping, AI route-generation families and reference price lookup. Sync and newly added models can use normalized names to fill unset prices. Routing and request logs use original model IDs. Rules strip a router prefix after the last '/', strip functional suffixes repeatedly and apply explicit variant→canonical mappings. Empty or omitted lists use the builtins. Validation rejects protected tokens like -mini, context sizes, invalid regex and unstable or conflicting mappings. Regex rules use the Rust engine.",
            schema(
                json!({
                    "router_prefixes": strings("Router prefixes, e.g. dmxapi-; literal rules must end with a separator (- / . : _ ] )), regex rules contain metacharacters. Empty array = builtin list"),
                    "functional_suffixes": strings("Functional suffixes, e.g. -cc or -\\d{8}; must not contain protected model tokens. Empty array = builtin list"),
                    "explicit_mappings": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "variant": string("Variant model name"),
                                "canonical": string("Canonical base model name")
                            },
                            "required": ["variant", "canonical"],
                            "additionalProperties": false
                        },
                        "description": "Objects {variant, canonical}: variant model name → canonical base name; canonical must be stable under the rules"
                    }
                }),
                &[],
            ),
            handler(|state, args, _caller| async move {
                let prefixes = args
                    .optional_strings("router_prefixes")?
                    .unwrap_or_default();
                let suffixes = args
                    .optional_strings("functional_suffixes")?
                    .unwrap_or_default();
                let mappings = match args.object()?.get("explicit_mappings") {
                    None | Some(Value::Null) => Vec::new(),
                    Some(Value::Array(items)) => {
                        let mut mappings = Vec::new();
                        for item in items {
                            let variant = item.get("variant").and_then(Value::as_str).ok_or(
                                "explicit_mappings entries need variant and canonical strings",
                            )?;
                            let canonical = item.get("canonical").and_then(Value::as_str).ok_or(
                                "explicit_mappings entries need variant and canonical strings",
                            )?;
                            mappings.push((variant.to_string(), canonical.to_string()));
                        }
                        mappings
                    }
                    Some(_) => return Err("explicit_mappings must be an array of objects".into()),
                };
                let rules = crate::normalize::NormalizeRules {
                    router_prefixes: prefixes,
                    functional_suffixes: suffixes,
                    explicit_mappings: mappings,
                };
                // Validate the whole FINAL set once, then write all three keys
                // in one transaction: a legal replacement whose single-key
                // intermediate states are invalid must not be re-checked
                // against half-updated stored rules.
                crate::normalize::validate(&rules)?;
                let mut entries = std::collections::HashMap::new();
                entries.insert(
                    crate::normalize::PREFIXES_KEY.to_string(),
                    json!(rules.router_prefixes),
                );
                entries.insert(
                    crate::normalize::SUFFIXES_KEY.to_string(),
                    json!(rules.functional_suffixes),
                );
                entries.insert(
                    crate::normalize::MAPPINGS_KEY.to_string(),
                    json!(rules
                        .explicit_mappings
                        .iter()
                        .map(|(variant, canonical)| json!({"variant": variant, "canonical": canonical}))
                        .collect::<Vec<_>>()),
                );
                state.store.set_settings_batch(&entries).await?;
                publish(&state, &["settings"]).await?;
                Ok(json!({
                    "router_prefixes": rules.router_prefixes,
                    "functional_suffixes": rules.functional_suffixes,
                    "explicit_mappings": rules.explicit_mappings.iter().map(|(variant, canonical)| json!({"variant": variant, "canonical": canonical})).collect::<Vec<_>>(),
                }))
            }),
        ),
        tool(
            "set_settings",
            true,
            "Change gateway workspace settings. Pass only the settings to change; every other setting keeps its stored value and the whole change is validated before anything is written. Normalization rules use set_normalize_rules; the MCP server switch, the key-copy TOTP requirement and the sidecar executable path stay console-only.",
            schema(
                Value::Object(
                    WRITABLE_SETTINGS
                        .iter()
                        .map(|(key, kind, description)| (key.to_string(), kind.schema(description)))
                        .collect(),
                ),
                &[],
            ),
            handler(|state, args, _caller| async move {
                let mut entries = std::collections::HashMap::new();
                for (key, value) in args.object()? {
                    if let Some(reason) = console_only_setting(key) {
                        return Err(format!("{key} cannot be changed through MCP: {reason}"));
                    }
                    let Some((_, kind, _)) =
                        WRITABLE_SETTINGS.iter().find(|(name, _, _)| name == key)
                    else {
                        return Err(format!("unsupported workspace setting {key}"));
                    };
                    if !kind.matches(value) {
                        return Err(format!("{key} must be {}", kind.expected()));
                    }
                    entries.insert(key.clone(), value.clone());
                }
                if entries.is_empty() {
                    return Err("pass at least one setting to change".into());
                }
                state.store.set_settings_batch(&entries).await?;
                let retention_changed = entries.contains_key("body_retention_days");
                publish(&state, &["settings"]).await?;
                // A shorter retention window applies now, not at the next
                // hourly sweep, exactly like a console save.
                if retention_changed {
                    crate::admin::apply_retention_now(&state);
                }
                let mut updated: Vec<&String> = entries.keys().collect();
                updated.sort();
                Ok(json!({"updated": updated}))
            }),
        ),
        tool(
            "sync_provider_models",
            true,
            "Discover one provider's current model catalog from its saved keys and merge it, like the console's manual model sync: new models are added, stale models and their route candidates removed, and every route's match patterns reconciled with the new catalog. The catalog is the union of the keys that answer; keys that fail discovery (for example a revoked key) are skipped and listed in key_errors. The sync aborts without changes only when no key answers or the result is empty.",
            schema(json!({"id": integer("Provider id")}), &["id"]),
            handler(|state, args, _caller| async move {
                let id = args.i64("id")?;
                state.store.provider(id).await?;
                // The sync refreshes the runtime snapshot and publishes
                // providers+routes itself, on success and on a refresh failure.
                let result = crate::model_sync::sync_provider(&state, id).await?;
                serde_json::to_value(result).map_err(|e| e.to_string())
            }),
        ),
        tool(
            "test_provider",
            true,
            "Catalog discovery for one saved provider: lists the models its upstream key can see, like the console's key test. Uses stored configuration only and writes nothing; key material is never returned.",
            schema(
                json!({
                    "id": integer("Provider id"),
                    "key_id": integer("Saved upstream key id; defaults to the first key of the first address")
                }),
                &["id"],
            ),
            handler(|state, args, _caller| async move {
                let id = args.i64("id")?;
                let provider = state.store.provider(id).await?;
                let input =
                    crate::admin::ProviderTestInput::for_saved_key(args.optional_i64("key_id")?);
                let models = crate::admin::test_provider_value(&state, provider, input)
                    .await
                    .map_err(|(_, message)| message)?;
                Ok(json!({"provider_id": id, "models": models}))
            }),
        ),
        tool(
            "probe_provider",
            true,
            "Real minimal inference ping through one saved provider key, like the console's inference test: one small non-streaming request through the same legs and rewriting as inference (small upstream cost, no request-log record). Reports ok, latency, the endpoint leg used, any error, the reply and the effective model. Independent of test_provider: a key can list models while chat requests fail.",
            schema(
                json!({
                    "id": integer("Provider id"),
                    "key_id": integer("Saved upstream key id; defaults to the first key of the first address"),
                    "model": string("Model to probe; defaults to the provider's first model")
                }),
                &["id"],
            ),
            handler(|state, args, _caller| async move {
                let id = args.i64("id")?;
                let provider = state.store.provider(id).await?;
                let model = args.optional_non_empty_str("model")?.map(str::to_string);
                let input = crate::admin::ProviderProbeInput::for_saved_key(
                    model,
                    args.optional_i64("key_id")?,
                );
                let (model, outcome) = crate::admin::probe_provider_value(&state, provider, input)
                    .await
                    .map_err(|(_, message)| message)?;
                Ok(json!({"provider_id": id, "model": model, "result": outcome.to_json()}))
            }),
        ),
        tool(
            "fingerprint_model",
            true,
            "Identify which model a provider really serves: sends three diagnostic prompts to one provider model through its saved key and scores them offline against the reference detector (small upstream cost, no request-log record). Reports a decision (scored / partial / unscorable / not_model) with ranked candidates and probabilities. Every attempted test is stored in the provider's fingerprint history, failures included; get_fingerprint_history reads it back.",
            schema(
                json!({
                    "id": integer("Provider id"),
                    "model": string("Model id served by that provider")
                }),
                &["id", "model"],
            ),
            handler(|state, args, _caller| async move {
                let id = args.i64("id")?;
                let model = args.str("model")?.trim();
                crate::admin::fingerprint_provider_value(&state, id, model)
                    .await
                    .map_err(|(_, message)| message)
            }),
        ),
        tool(
            "sync_model_metadata",
            true,
            "Fetch model metadata (display names, context lengths, reference prices) from the configured sources and fill UNSET channel prices; configured prices are never overwritten. Same as the console's sync button: every source is best-effort and the result lists a warning per source that failed.",
            schema(json!({}), &[]),
            handler(|state, _args, _caller| async move {
                // The shared sync refreshes the runtime snapshot and, when
                // that refresh fails, publishes providers+routes itself. A
                // successful sync publishes here: unlike the console, an
                // MCP call has no mutation middleware to do it.
                let synced = crate::admin::sync_model_metadata_value(&state).await;
                if synced.is_ok() {
                    state.events.publish(&["providers", "routes"]);
                }
                synced.map_err(|(_, message)| message)
            }),
        ),
        tool(
            "upsert_channel_group",
            true,
            "Create a channel group, or rename and re-describe one whose id already exists. Group ids cannot be built-in (official, free, team) and names must be unique.",
            schema(
                json!({
                    "id": string("Group id, e.g. budget"),
                    "name": string("Display name"),
                    "description": string("Optional description; an existing description is kept when omitted on an update")
                }),
                &["id", "name"],
            ),
            handler(|state, args, _caller| async move {
                let id = args.str("id")?;
                // The built-in guard lives in the callers, not `set_group`:
                // the store also seeds built-in rows for older databases.
                if crate::policy::is_builtin_channel_group(id.trim()) {
                    return Err("built-in channel group cannot be modified".into());
                }
                let description = match args.optional_str("description")? {
                    Some(description) => description.trim().to_string(),
                    None => state
                        .store
                        .channel_groups()
                        .await?
                        .into_iter()
                        .find(|group| group.id == id.trim())
                        .map(|group| group.description)
                        .unwrap_or_default(),
                };
                state
                    .store
                    .set_group(id, args.str("name")?, &description)
                    .await?;
                publish(&state, &["groups"]).await?;
                let group = state
                    .store
                    .channel_groups()
                    .await?
                    .into_iter()
                    .find(|group| group.id == id.trim())
                    .ok_or("channel group not saved")?;
                Ok(json!({"id": group.id, "name": group.name, "description": group.description}))
            }),
        ),
        tool(
            "delete_channel_group",
            true,
            "Delete a custom channel group. Rejected while a provider or a client-key policy still references it; built-in groups cannot be deleted.",
            schema(json!({"id": string("Group id")}), &["id"]),
            handler(|state, args, _caller| async move {
                let id = args.str("id")?;
                state.store.delete_channel_group(id).await?;
                publish(&state, &["groups"]).await?;
                Ok(json!({"deleted": id}))
            }),
        ),
        tool(
            "create_model_group",
            true,
            "Create a model group: a named set of model ids that client keys can be granted as one unit.",
            schema(
                json!({
                    "name": string("Group name"),
                    "description": string("Optional description"),
                    "members": strings("Model ids in the group")
                }),
                &["name", "members"],
            ),
            handler(|state, args, _caller| async move {
                let group = state
                    .store
                    .create_model_group(
                        args.str("name")?,
                        args.optional_str("description")?.unwrap_or(""),
                        &args.strings("members")?,
                    )
                    .await?;
                publish(&state, &["modelGroups"]).await?;
                serde_json::to_value(&group).map_err(|e| e.to_string())
            }),
        ),
        tool(
            "update_model_group",
            true,
            "Replace a model group's name, description and full member list. The built-in all-routes group (id -1) cannot be edited.",
            schema(
                json!({
                    "id": integer("Model group id"),
                    "name": string("New group name"),
                    "description": string("New description; omit to keep the stored one"),
                    "members": strings("Replacement member list")
                }),
                &["id", "name", "members"],
            ),
            handler(|state, args, _caller| async move {
                let id = args.i64("id")?;
                let description = match args.optional_str("description")? {
                    Some(description) => description.to_string(),
                    None => {
                        state
                            .store
                            .model_groups()
                            .await?
                            .into_iter()
                            .find(|group| group.id == id)
                            .ok_or("model group not found")?
                            .description
                    }
                };
                let group = state
                    .store
                    .update_model_group(
                        id,
                        args.str("name")?,
                        &description,
                        &args.strings("members")?,
                    )
                    .await?;
                publish(&state, &["modelGroups"]).await?;
                serde_json::to_value(&group).map_err(|e| e.to_string())
            }),
        ),
        tool(
            "delete_model_group",
            true,
            "Delete a model group. Rejected while a client-key policy still references it; the built-in all-routes group (id -1) cannot be deleted.",
            schema(json!({"id": integer("Model group id")}), &["id"]),
            handler(|state, args, _caller| async move {
                let id = args.i64("id")?;
                state.store.delete_model_group(id).await?;
                publish(&state, &["modelGroups"]).await?;
                Ok(json!({"deleted": id}))
            }),
        ),
    ]
}

/// Masked, bounded argument summary stored with every audit row.
pub fn args_summary(arguments: &Value) -> String {
    let mut masked = arguments.clone();
    mask_secrets(&mut masked);
    let text = masked.to_string();
    const LIMIT: usize = 1024;
    if text.len() <= LIMIT {
        return text;
    }
    let mut end = LIMIT;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

fn mask_secrets(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, entry) in map.iter_mut() {
                let lowered = key.to_ascii_lowercase();
                if ["secret", "token", "key", "password", "authorization"]
                    .iter()
                    .any(|needle| lowered.contains(needle))
                {
                    *entry = json!("***");
                } else if lowered == "headers" {
                    // A rewrite header keeps its secret in `value`, under a
                    // name the rule above never matches; reads redact it, so
                    // the audit row must not become the way to read it back.
                    mask_header_values(entry);
                } else {
                    mask_secrets(entry);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(mask_secrets),
        _ => {}
    }
}

/// Replaces the `value` of every rewrite header rule with the mask.
fn mask_header_values(headers: &mut Value) {
    let Value::Array(rules) = headers else {
        return;
    };
    for rule in rules {
        if let Value::Object(rule) = rule
            && rule.contains_key("value")
        {
            rule.insert("value".into(), json!("***"));
        }
    }
}

/// Every mutating tool refreshes the runtime snapshot and publishes the same
/// live-refresh domains the console's management API uses, so an open console
/// reflects MCP edits without polling.
///
/// The write itself has already committed when this runs. A snapshot failure
/// is therefore reported to the caller as a saved-but-not-runtime-applied
/// error, while the domain hints are still published so consoles refresh from
/// the persisted state. The underlying error is logged, never returned: store
/// errors can carry configuration values that must not cross the MCP boundary.
pub async fn publish(state: &AppState, domains: &[&'static str]) -> Result<(), String> {
    let refreshed = state.snapshots.refresh(&state.store).await;
    state.events.publish(domains);
    refreshed.map_err(|message| {
        eprintln!("mcp: runtime snapshot refresh failed: {message}");
        "configuration saved; runtime snapshot refresh failed; the gateway is still serving the previous runtime snapshot, so retry the change or restart the gateway".to_string()
    })
}
