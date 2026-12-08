use axum::{Router, body::Body, http::Request, response::IntoResponse, routing::post};
use sepia_gateway::{
    KeyStore, NewProvider, NewRoute, ProviderProtocol, Store, UpsertClientKey,
    server::{AppState, app},
};
use serde_json::{Value, json};
use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
};
use tokio::net::TcpListener;
use tower::ServiceExt;

async fn serve(router: Router) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(axum::serve(listener, router).into_future());
    address
}

fn static_guest(output: Value) -> Vec<u8> {
    let output = output.to_string();
    wat::parse_str(format!(
        "(module (memory (export \"memory\") 2) (data (i32.const 0) {output:?}) (func (export \"handle\") (param i32 i32) (result i64) i64.const {}))",
        output.len()
    )).unwrap()
}

// This legacy provider consumes ONLY payload.request, never a new body field.
// It forwards the shared request through real host HTTP and returns that reply.
fn forwarding_guest(url: &str) -> Vec<u8> {
    fn finder(name: &str) -> String {
        let token = format!("\"{name}\":");
        let matches = token
            .bytes()
            .enumerate()
            .map(|(offset, byte)| {
                format!("(i32.eq (i32.load8_u offset={offset} (local.get $p)) (i32.const {byte}))")
            })
            .reduce(|left, right| format!("(i32.and {left} {right})"))
            .unwrap();
        format!(
            r#"(func ${name} (param $p i32) (param $n i32) (result i32)
            (local $end i32)
            (local.set $end (i32.add (local.get $p) (local.get $n)))
            (loop $scan
                (if {matches} (then (return (i32.add (local.get $p) (i32.const {length})))))
                (local.set $p (i32.add (local.get $p) (i32.const 1)))
                (br_if $scan (i32.lt_u (local.get $p) (local.get $end))))
            unreachable)"#,
            length = token.len()
        )
    }
    // Keep the open body slot at the end, independently of JSON map ordering.
    let prefix = format!(
        "{{\"capability\":\"http.request\",\"payload\":{{\"url\":{},\"method\":\"POST\",\"headers\":{{\"content-type\":\"application/json\"}},\"body\":",
        json!(url)
    );
    let escaped: String = prefix.bytes().map(|byte| format!("\\{byte:02x}")).collect();
    wat::parse_str(format!(r#"(module
        (import "env" "host_call" (func $host (param i32 i32) (result i64)))
        (memory (export "memory") 4)
        (data (i32.const 16384) "{escaped}")
        {request_finder}
        {result_finder}
        (func $end (param $p i32) (result i32)
            (local $depth i32) (local $quoted i32) (local $escaped i32) (local $c i32)
            (loop $scan
                (local.set $c (i32.load8_u (local.get $p)))
                local.get $quoted
                if
                    local.get $escaped
                    if
                        (local.set $escaped (i32.const 0))
                    else
                        (i32.eq (local.get $c) (i32.const 92))
                        if
                            (local.set $escaped (i32.const 1))
                        else
                            (i32.eq (local.get $c) (i32.const 34))
                            if (local.set $quoted (i32.const 0)) end
                        end
                    end
                    (local.set $p (i32.add (local.get $p) (i32.const 1)))
                    br $scan
                end
                (i32.eq (local.get $c) (i32.const 34))
                if (local.set $quoted (i32.const 1)) end
                (i32.eq (local.get $c) (i32.const 123))
                if (local.set $depth (i32.add (local.get $depth) (i32.const 1))) end
                (i32.eq (local.get $c) (i32.const 125))
                if
                    (local.set $depth (i32.sub (local.get $depth) (i32.const 1)))
                    (i32.eqz (local.get $depth))
                    if (return (i32.add (local.get $p) (i32.const 1))) end
                end
                (local.set $p (i32.add (local.get $p) (i32.const 1)))
                (br $scan))
            unreachable)
        (func (export "handle") (param $p i32) (param $n i32) (result i64)
            (local $start i32) (local $length i32) (local $reply i64)
            (local.set $start (call $request (local.get $p) (local.get $n)))
            (local.set $length (i32.sub (call $end (local.get $start)) (local.get $start)))
            (memory.copy (i32.const {offset}) (local.get $start) (local.get $length))
            (i32.store8 (i32.add (i32.const {offset}) (local.get $length)) (i32.const 125))
            (i32.store8 (i32.add (i32.const {next}) (local.get $length)) (i32.const 125))
            (local.set $reply (call $host (i32.const 16384) (i32.add (local.get $length) (i32.const {length}))))
            (local.set $start (call $result
                (i32.wrap_i64 (i64.shr_u (local.get $reply) (i64.const 32)))
                (i32.wrap_i64 (local.get $reply))))
            (i64.or (i64.shl (i64.extend_i32_u (local.get $start)) (i64.const 32))
                (i64.extend_i32_u (i32.sub (call $end (local.get $start)) (local.get $start))))))"#,
        request_finder=finder("request"), result_finder=finder("result"),
        offset=16384+prefix.len(), next=16385+prefix.len(), length=prefix.len()+2,
    )).unwrap()
}

async fn install(
    state: &AppState,
    id: &str,
    event: &str,
    permissions: &[&str],
    wasm: Vec<u8>,
    origin: &str,
) {
    let manifest = serde_json::from_value(json!({
        "id":id,"name":id,"version":"1.0.0","events":[event],"permissions":permissions,
        "http_origins":[origin],"timeout_ms":2000,"memory_mib":16,
    }))
    .unwrap();
    state
        .store
        .insert_plugin(
            &sepia_gateway::store::PluginRecord {
                id: id.into(),
                name: id.into(),
                version: "1.0.0".into(),
                enabled: true,
                status: "enabled".into(),
                manifest,
                config: json!({}),
                wasm,
                ui_bundle: json!({}),
                sha256: String::new(),
                installed_at: String::new(),
                updated_at: String::new(),
            },
            false,
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn upstream_hook_body_reaches_legacy_provider_request_without_bypassing_model_scope() {
    let hits = Arc::new(Mutex::new(Vec::<Value>::new()));
    let received = hits.clone();
    let upstream = serve(Router::new().fallback(post(move |axum::Json(body): axum::Json<Value>| {
        let received = received.clone();
        async move {
            received.lock().unwrap().push(body);
            axum::Json(json!({"id":"real-upstream","choices":[{"index":0,"message":{"role":"assistant","content":"real reply"},"finish_reason":"stop"}]})).into_response()
        }
    }))).await;
    let origin = format!("http://{upstream}");
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("plugin-body.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "legacy".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: "plugin://legacy".into(),
                models: vec!["a-model".into()],
                plugin_id: Some("legacy".into()),
                mode: "single".into(),
                rewrite: sepia_gateway::rewrite::RewriteConfig {
                    param_replace: vec![sepia_gateway::rewrite::ParamReplaceRule {
                        field: "model".into(),
                        pattern: "a".into(),
                        replacement: "aa".into(),
                    }],
                    param_defaults: vec![sepia_gateway::rewrite::ParamDefaultRule {
                        field: "temperature".into(),
                        value: json!(0.3),
                    }],
                    ..Default::default()
                },
            },
            "secret",
            &[],
            &KeyStore::testing(),
        )
        .await
        .unwrap();
    let provider_key = store.provider_keys(provider.id).await.unwrap().remove(0);
    store
        .set_provider_key_models(provider.id, provider_key.id, Some(&["a-model".into()]))
        .await
        .unwrap();
    store
        .create_route(NewRoute {
            slug: "chat".into(),
            name: "chat".into(),
            description: String::new(),
            patterns: vec!["chat".into()],
            provider_id: provider.id,
            model: "a-model".into(),
            is_default: true,
            list_members: false,
            candidates: vec![],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let key = store
        .create_client_key(UpsertClientKey {
            name: "scoped".into(),
            models: vec!["a-model".into()],
            token_limit: 0,
            max_amount_micros: 0,
            rpm: 0,
            tpm: 0,
            expires_at: None,
            secret: None,
        })
        .await
        .unwrap();
    let state = AppState::for_testing(store).await;
    install(
        &state,
        "legacy",
        "provider.fetch",
        &["provider", "http"],
        forwarding_guest(&origin),
        &origin,
    )
    .await;
    install(&state,"body-hook","relay.request.before_upstream",&["relay:write"],static_guest(json!({"body":{
        "model":"hook-model","messages":[{"role":"user","content":"hook {text}"}],"max_tokens":37,"temperature":0.3,"custom_string":"hook-value"
    }})),&origin).await;
    state
        .plugins
        .write()
        .await
        .reload(&state.store)
        .await
        .unwrap();
    let mut request = Request::builder().method("POST").uri("/v1/chat/completions")
        .header("authorization",format!("Bearer {}",key.plaintext)).header("content-type","application/json")
        .body(Body::from(json!({"model":"chat","max_tokens":17,"messages":[{"role":"user","content":"original"}],"custom_string":"original"}).to_string())).unwrap();
    request.extensions_mut().insert(axum::extract::ConnectInfo(
        "127.0.0.1:1234".parse::<SocketAddr>().unwrap(),
    ));
    let response = app(state.clone()).oneshot(request).await.unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(status.as_u16(), 200, "{}", String::from_utf8_lossy(&body));
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "real reply");
    {
        let hits = hits.lock().unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["max_tokens"], 37);
        assert_eq!(hits[0]["model"], "hook-model");
        assert_eq!(hits[0]["messages"][0]["text"], "hook {text}");
        assert_eq!(hits[0]["temperature"], 0.3);
        assert_eq!(hits[0]["passthrough"]["custom_string"], "hook-value");
    }
    let request = state.store.requests().await.unwrap().remove(0);
    assert_eq!(request.status, "success");
    assert_eq!(request.requested_model, "chat");
    let attempt = state.store.attempts(&request.id).await.unwrap().remove(0);
    assert_eq!(attempt.model, "a-model");
    assert_eq!(attempt.provider_key_id, Some(provider_key.id));
}
