//! Local privacy protection over the inference HTTP surface: placeholders
//! reach the upstream, replies are restored for JSON and SSE, block and warn
//! behaviour, the request record, redacted body logging and the dry run.
use axum::{
    Router,
    body::Body,
    extract::State,
    response::{IntoResponse, Response},
    routing::any,
};
use sepia_gateway::{
    KeyStore, NewProvider, NewRoute, ProviderProtocol, Store, UpsertClientKey,
    rewrite::RewriteConfig,
    server::{AppState, app},
};
use serde_json::{Value, json};
use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
};
use tokio::net::TcpListener;

type Captured = Arc<Mutex<Vec<Value>>>;

async fn serve(router: Router) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .into_future(),
    );
    address
}

/// OpenAI-compatible upstream that records each request body and answers
/// with the last user message, so a placeholder the gateway sent comes
/// straight back. A streamed reply cuts that text in half between frames,
/// which lands inside a placeholder.
async fn upstream_handler(
    State(captured): State<Captured>,
    request: axum::extract::Request,
) -> Response {
    let body = axum::body::to_bytes(request.into_body(), 4 * 1024 * 1024)
        .await
        .unwrap();
    let value: Value = serde_json::from_slice(&body).unwrap();
    captured.lock().unwrap().push(value.clone());
    let mut last_user = value["messages"]
        .as_array()
        .and_then(|messages| messages.iter().rfind(|message| message["role"] == "user"))
        .and_then(|message| message["content"].as_str())
        .unwrap_or("")
        .to_owned();
    // A "login:" request makes the model call the login tool with the
    // placeholders it was given, in the order the user message carried
    // them (website, then password). A replayed tool call is
    // answered with plain text.
    let replayed = value["messages"].as_array().is_some_and(|messages| {
        messages
            .iter()
            .any(|message| !message["tool_calls"].is_null())
    });
    if replayed {
        // The client executed the tool; the model answers in plain text.
        last_user = "logged in".to_owned();
    }
    if last_user.starts_with("login:") {
        let placeholders = placeholders_of(&last_user);
        assert_eq!(placeholders.len(), 2, "upstream saw {last_user}");
        let arguments = format!(
            "{{\"website\":\"{}\",\"account\":\"alice\",\"password\":\"{}\"}}",
            placeholders[0], placeholders[1]
        );
        return tool_call_reply(&value, &arguments);
    }
    if value["stream"].as_bool() == Some(true) {
        let middle = last_user
            .char_indices()
            .nth(last_user.chars().count() / 2)
            .map_or(last_user.len(), |(index, _)| index);
        let (head, tail) = last_user.split_at(middle);
        let frame = |delta: &str, finish: Option<&str>| {
            format!(
                "data: {}\n\n",
                json!({"id":"chat_s","model":value["model"],"choices":[{"index":0,"delta":{"content":delta},"finish_reason":finish}],"usage":{"prompt_tokens":5,"completion_tokens":5}})
            )
        };
        let frames = format!(
            "{}{}{}data: [DONE]\n\n",
            frame(head, None),
            frame(tail, None),
            frame("", Some("stop")),
        );
        return Response::builder()
            .header("content-type", "text/event-stream")
            .body(Body::from(frames))
            .unwrap();
    }
    axum::Json(json!({
        "id":"chat_1","model":value["model"],
        "choices":[{"index":0,"message":{"role":"assistant","content":last_user},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":5,"completion_tokens":5}
    }))
    .into_response()
}

/// `<kind_hex>` tokens of a text, in order.
fn placeholders_of(text: &str) -> Vec<String> {
    text.split('<')
        .skip(1)
        .filter_map(|rest| {
            let (token, _) = rest.split_once('>')?;
            let hex = token.rsplit_once('_')?.1;
            (hex.len() == 16 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
                .then(|| format!("<{token}>"))
        })
        .collect()
}

/// A `login` tool call whose arguments quote the given JSON. The streamed
/// form splits the arguments across three frames, cutting through the
/// middle of both placeholders.
fn tool_call_reply(request: &Value, arguments: &str) -> Response {
    let call = json!({"index":0,"id":"call_1","type":"function","function":{"name":"login","arguments":arguments}});
    if request["stream"].as_bool() != Some(true) {
        return axum::Json(json!({
            "id":"chat_t","model":request["model"],
            "choices":[{"index":0,"message":{"role":"assistant","content":null,"tool_calls":[call]},"finish_reason":"tool_calls"}],
            "usage":{"prompt_tokens":5,"completion_tokens":5}
        }))
        .into_response();
    }
    let cuts = [
        arguments.find('<').unwrap() + 6,
        arguments.rfind('<').unwrap() + 9,
    ];
    let parts = [
        &arguments[..cuts[0]],
        &arguments[cuts[0]..cuts[1]],
        &arguments[cuts[1]..],
    ];
    let frame = |delta: Value, finish: Option<&str>| {
        format!(
            "data: {}\n\n",
            json!({"id":"chat_t","model":request["model"],"choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
        )
    };
    let frames = format!(
        "{}{}{}{}{}data: [DONE]\n\n",
        frame(
            json!({"role":"assistant","tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"login","arguments":""}}]}),
            None
        ),
        frame(
            json!({"tool_calls":[{"index":0,"function":{"arguments":parts[0]}}]}),
            None
        ),
        frame(
            json!({"tool_calls":[{"index":0,"function":{"arguments":parts[1]}}]}),
            None
        ),
        frame(
            json!({"tool_calls":[{"index":0,"function":{"arguments":parts[2]}}]}),
            None
        ),
        frame(json!({}), Some("tool_calls")),
    );
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from(frames))
        .unwrap()
}

async fn upstream() -> (SocketAddr, Captured) {
    let captured: Captured = Arc::default();
    let address = serve(
        Router::new()
            .fallback(any(upstream_handler))
            .with_state(captured.clone()),
    )
    .await;
    (address, captured)
}

struct Gateway {
    address: SocketAddr,
    client: reqwest::Client,
    cookie: String,
    key: String,
    store: Store,
    // Keep the TempDir alive: dropping it deletes the SQLite files while
    // pooled connections still reference them.
    _directory: tempfile::TempDir,
}

/// A gateway with one OpenAI provider and the given workspace settings.
async fn gateway(upstream: SocketAddr, settings: &[(&str, Value)]) -> Gateway {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("privacy.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "pv".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}/v1"),
                models: vec!["pv-model".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: RewriteConfig::default(),
            },
            "upstream-key",
            &[],
            &keys,
        )
        .await
        .unwrap();
    store
        .create_route(NewRoute {
            slug: "pv-model".into(),
            name: "pv-model".into(),
            description: String::new(),
            patterns: vec!["pv-model".into()],
            provider_id: provider.id,
            model: "pv-model".into(),
            is_default: false,
            list_members: false,
            candidates: vec![(provider.id, "pv-model".into())],
            rewrite: RewriteConfig::default(),
        })
        .await
        .unwrap();
    let entries: std::collections::HashMap<String, Value> = settings
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect();
    store.set_settings_batch(&entries).await.unwrap();
    let key = store
        .create_client_key(UpsertClientKey {
            name: "pv".into(),
            models: vec!["pv-model".into()],
            token_limit: 0,
            max_amount_micros: 0,
            rpm: 0,
            tpm: 0,
            expires_at: None,
            secret: None,
        })
        .await
        .unwrap()
        .plaintext;
    let state = AppState::for_testing(store.clone()).await;
    let bootstrap_token = state.bootstrap_token.clone();
    let address = serve(app(state)).await;
    let client = reqwest::Client::new();
    client
        .post(format!("http://{address}/api/v1/auth/bootstrap"))
        .json(&json!({"username":"admin","password":"correct horse","token":bootstrap_token}))
        .send()
        .await
        .unwrap();
    let login = client
        .post(format!("http://{address}/api/v1/auth/login"))
        .json(&json!({"username":"admin","password":"correct horse"}))
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), 200);
    let cookie = login
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    Gateway {
        address,
        client,
        cookie,
        key,
        store,
        _directory: directory,
    }
}

/// Sends one chat request; returns the status, privacy warning header and
/// the raw body (JSON text or SSE frames).
async fn chat(gateway: &Gateway, text: &str, stream: bool) -> (u16, String, String) {
    let response = gateway
        .client
        .post(format!("http://{}/v1/chat/completions", gateway.address))
        .bearer_auth(&gateway.key)
        .json(&json!({"model":"pv-model","stream":stream,"messages":[{"role":"user","content":text}]}))
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    let header = response
        .headers()
        .get("x-sepia-privacy-warning")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned();
    (status, header, response.text().await.unwrap())
}

/// Assistant text of a chat reply, for a JSON body or an SSE body.
fn reply_text(body: &str) -> String {
    if body.starts_with('{') {
        return json_text(body);
    }
    body.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|data| *data != "[DONE]")
        .map(|data| {
            serde_json::from_str::<Value>(data).unwrap()["choices"][0]["delta"]["content"]
                .as_str()
                .unwrap_or("")
                .to_owned()
        })
        .collect()
}

fn json_text(body: &str) -> String {
    serde_json::from_str::<Value>(body).unwrap()["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or("")
        .to_owned()
}

fn user_text(upstream_body: &Value) -> &str {
    upstream_body["messages"][0]["content"].as_str().unwrap()
}

const PRIVATE: &str = "contact Jane.Doe@Example.com about order 7";

#[tokio::test]
async fn redacted_placeholders_reach_the_upstream_and_json_and_sse_replies_are_restored() {
    let (upstream, captured) = upstream().await;
    let gateway = gateway(upstream, &[("privacy_enabled", json!(true))]).await;

    let (status, header, body) = chat(&gateway, PRIVATE, false).await;
    assert_eq!(status, 200);
    assert_eq!(header, "");
    assert_eq!(reply_text(&body), PRIVATE, "the reply is restored");
    let sent = user_text(&captured.lock().unwrap()[0]).to_owned();
    assert!(sent.contains("<email_"), "placeholder upstream: {sent}");
    assert!(!sent.contains("Jane"), "plaintext upstream: {sent}");

    let (status, _, body) = chat(&gateway, PRIVATE, true).await;
    assert_eq!(status, 200);
    // Two text frames plus the terminal frame: the reply really streamed.
    assert!(
        body.lines()
            .filter(|line| line.starts_with("data: {"))
            .count()
            >= 3,
        "streamed frames: {body}"
    );
    assert_eq!(
        reply_text(&body),
        PRIVATE,
        "a placeholder split across frames is restored"
    );

    // The record names the category and count; it never keeps the value.
    let records = gateway.store.requests().await.unwrap();
    let record = records
        .iter()
        .find(|record| record.status == "success")
        .unwrap();
    assert_eq!(
        record.privacy,
        Some(json!({"decision":"redact","findings":{"email":1}}))
    );
}

#[tokio::test]
async fn block_rejects_before_any_upstream_call_and_warn_only_reports() {
    let (upstream, captured) = upstream().await;
    let gateway = gateway(
        upstream,
        &[
            ("privacy_enabled", json!(true)),
            ("privacy_action", json!("block")),
        ],
    )
    .await;
    let (status, header, body) = chat(&gateway, PRIVATE, false).await;
    assert_eq!(status, 400);
    assert_eq!(header, "");
    let message = json_text_error(&body);
    assert_eq!(message, "request blocked by the privacy policy: email (1)");
    assert!(
        captured.lock().unwrap().is_empty(),
        "a blocked request never reaches a provider"
    );
    let record = &gateway.store.requests().await.unwrap()[0];
    assert_eq!(record.status, "denied");
    assert_eq!(
        record.privacy,
        Some(json!({"decision":"block","findings":{"email":1}}))
    );

    gateway.set_setting("privacy_action", json!("warn")).await;
    let (status, header, body) = chat(&gateway, PRIVATE, true).await;
    assert_eq!(status, 200);
    assert_eq!(header, "emailx1");
    // Nothing was redacted, so there is nothing to restore either.
    assert_eq!(reply_text(&body), PRIVATE);
    assert_eq!(
        user_text(&captured.lock().unwrap()[0]),
        PRIVATE,
        "warn forwards the request unchanged"
    );
}

#[tokio::test]
async fn protection_off_by_default_and_switchable_off_leaves_requests_untouched() {
    let (upstream, captured) = upstream().await;
    let gateway = gateway(upstream, &[]).await;
    let (status, header, body) = chat(&gateway, PRIVATE, false).await;
    assert_eq!(status, 200);
    assert_eq!(header, "");
    assert_eq!(reply_text(&body), PRIVATE);
    assert_eq!(user_text(&captured.lock().unwrap()[0]), PRIVATE);
    assert!(gateway.store.requests().await.unwrap()[0].privacy.is_none());

    gateway.set_setting("privacy_enabled", json!(true)).await;
    let (_, _, body) = chat(&gateway, PRIVATE, false).await;
    assert_eq!(reply_text(&body), PRIVATE, "restored reply: {body}");
    assert!(!body.contains("<email_"));
    assert!(user_text(&captured.lock().unwrap()[1]).contains("<email_"));

    gateway.set_setting("privacy_enabled", json!(false)).await;
    let (_, header, body) = chat(&gateway, PRIVATE, false).await;
    assert_eq!(header, "");
    assert_eq!(reply_text(&body), PRIVATE);
    assert_eq!(
        user_text(&captured.lock().unwrap()[2]),
        PRIVATE,
        "switching protection off restores plain forwarding"
    );
}

#[tokio::test]
async fn logged_request_body_is_redacted_while_protection_redacts() {
    let (upstream, _) = upstream().await;
    let gateway = gateway(
        upstream,
        &[
            ("privacy_enabled", json!(true)),
            ("log_bodies", json!(true)),
        ],
    )
    .await;
    chat(&gateway, PRIVATE, false).await;
    let record = &gateway.store.requests().await.unwrap()[0];
    let (request_body, response_body) = gateway
        .store
        .request_bodies(&record.id)
        .await
        .unwrap()
        .unwrap();
    let response_body = response_body.unwrap_or_default();
    assert!(request_body.contains("<email_"), "{request_body}");
    assert!(
        !request_body.contains("Jane"),
        "plaintext logged: {request_body}"
    );
    // The logged reply is what the client received.
    assert!(
        response_body.contains("Jane.Doe@Example.com"),
        "{response_body}"
    );

    gateway.set_setting("privacy_enabled", json!(false)).await;
    chat(&gateway, PRIVATE, false).await;
    let record = &gateway.store.requests().await.unwrap()[0];
    let (request_body, _) = gateway
        .store
        .request_bodies(&record.id)
        .await
        .unwrap()
        .unwrap();
    assert!(request_body.contains("Jane"), "{request_body}");
}

#[tokio::test]
async fn dry_run_previews_draft_settings_without_saving_them() {
    let (upstream, _) = upstream().await;
    let gateway = gateway(upstream, &[]).await;
    let url = format!("http://{}/api/v1/privacy/dry-run", gateway.address);
    let anonymous = reqwest::Client::new()
        .post(&url)
        .json(&json!({"text": PRIVATE}))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), 401);

    let response = gateway
        .client
        .post(&url)
        .header("cookie", &gateway.cookie)
        .json(&json!({"text": PRIVATE}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body, json!({"enabled": false, "findings": []}));

    let response = gateway
        .client
        .post(&url)
        .header("cookie", &gateway.cookie)
        .json(&json!({"text": PRIVATE, "settings": {"privacy_enabled": true, "privacy_action": "block"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["enabled"], true);
    assert_eq!(body["action"], "block");
    let finding = &body["findings"][0];
    assert_eq!(finding["kind"], "email");
    assert_eq!(finding["start"], 8);
    assert_eq!(finding["end"], 28);
    assert!(
        finding["placeholder"]
            .as_str()
            .unwrap()
            .starts_with("<email_")
    );

    let invalid = gateway
        .client
        .post(&url)
        .header("cookie", &gateway.cookie)
        .json(&json!({"text": PRIVATE, "settings": {"privacy_action": "delete"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), 400);

    // The dry run changed nothing: the policy is still off.
    assert!(
        !gateway
            .store
            .settings()
            .await
            .unwrap()
            .contains_key("privacy_enabled")
    );
    let (_, header, body) = chat(&gateway, PRIVATE, false).await;
    assert_eq!(header, "");
    assert!(!body.contains("<email_"));
}

const LOGIN_PROMPT: &str = "login: 登录 https://example.com/login，账号 alice，密码是 Tr0ub4dor&3";

/// Sends `messages` and returns the raw reply body.
async fn send(gateway: &Gateway, messages: &Value, stream: bool) -> String {
    let response = gateway
        .client
        .post(format!("http://{}/v1/chat/completions", gateway.address))
        .bearer_auth(&gateway.key)
        .json(&json!({"model":"pv-model","stream":stream,"messages":messages}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response.text().await.unwrap()
}

/// The arguments of the reply's one tool call, from a JSON body or from the
/// argument deltas of an SSE body.
fn tool_arguments(body: &str, stream: bool) -> String {
    if !stream {
        return serde_json::from_str::<Value>(body).unwrap()["choices"][0]["message"]["tool_calls"]
            [0]["function"]["arguments"]
            .as_str()
            .unwrap()
            .to_owned();
    }
    body.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|data| *data != "[DONE]")
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .filter_map(|frame| {
            frame["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"]
                .as_str()
                .map(str::to_owned)
        })
        .collect()
}

/// The website-login scenario: the user names a site, an account and a
/// password; the model's tool call must reach the client with the
/// real values while the upstream only ever sees placeholders — across a
/// streamed call, and again on the next turn when the client replays the
/// call it received.
#[tokio::test]
async fn tool_call_arguments_carry_the_real_login_values() {
    let (upstream, captured) = upstream().await;
    let gateway = gateway(upstream, &[("privacy_enabled", json!(true))]).await;
    for stream in [false, true] {
        let before = captured.lock().unwrap().len();
        let mut messages = vec![json!({"role":"user","content":LOGIN_PROMPT})];
        let body = send(&gateway, &json!(messages), stream).await;
        let arguments = tool_arguments(&body, stream);
        let arguments: Value = serde_json::from_str(&arguments)
            .unwrap_or_else(|error| panic!("{stream} {error}: {body}"));
        assert_eq!(
            arguments["website"], "https://example.com/login",
            "{stream}"
        );
        assert_eq!(arguments["account"], "alice", "{stream}");
        assert_eq!(arguments["password"], "Tr0ub4dor&3", "{stream}");

        // The upstream saw the site and the password as placeholders and
        // the account as it was typed.
        let sent = {
            let captured = captured.lock().unwrap();
            let content = captured[before]["messages"][0]["content"]
                .as_str()
                .unwrap()
                .to_owned();
            let placeholders = placeholders_of(&content);
            assert_eq!(placeholders.len(), 2, "{stream} {content}");
            let expected = LOGIN_PROMPT
                .replacen("https://example.com/login", &placeholders[0], 1)
                .replacen("Tr0ub4dor&3", &placeholders[1], 1);
            assert_eq!(content, expected, "{stream}");
            content
        };
        assert!(!sent.contains("example.com/login"), "{stream} {sent}");
        assert!(!sent.contains("Tr0ub4dor&3"), "{stream} {sent}");

        // The client executed the tool and replays the call it received.
        messages.push(json!({"role":"assistant","content":null,"tool_calls":[{"id":"call_1","type":"function","function":{"name":"login","arguments":arguments.to_string()}}]}));
        messages
            .push(json!({"role":"tool","tool_call_id":"call_1","content":"logged in as alice"}));
        let body = send(&gateway, &json!(messages), false).await;
        assert_eq!(json_text(&body), "logged in", "{stream}");
        let replayed = {
            let captured = captured.lock().unwrap();
            let request = &captured[captured.len() - 1];
            assert!(
                request["messages"][0]["content"]
                    .as_str()
                    .unwrap()
                    .contains("<url_"),
                "{stream}"
            );
            request["messages"][1]["tool_calls"][0]["function"]["arguments"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        assert!(
            replayed.contains("<common_secret_") && !replayed.contains("Tr0ub4dor&3"),
            "{stream} {replayed}"
        );
        assert!(
            replayed.contains("<url_") && !replayed.contains("example.com"),
            "{stream} {replayed}"
        );
    }
}

fn json_text_error(body: &str) -> String {
    serde_json::from_str::<Value>(body).unwrap()["error"]["message"]
        .as_str()
        .unwrap_or("")
        .to_owned()
}

impl Gateway {
    /// Saves one workspace setting through the management API, which also
    /// refreshes the running gateway's snapshot.
    async fn set_setting(&self, key: &str, value: Value) {
        let response = self
            .client
            .post(format!("http://{}/api/v1/settings", self.address))
            .header("cookie", &self.cookie)
            .json(&json!({key: value}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "save {key}");
    }
}
