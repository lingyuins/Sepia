use axum::{Json, Router, routing::post};
use sepia_gateway::{
    KeyStore, NewProvider, NewRoute, ProviderProtocol, Store, UpsertClientKey,
    server::{AppState, app},
};
use serde_json::{Value, json};
use std::{net::SocketAddr, time::Duration};
use tokio::net::TcpListener;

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
async fn gateway(upstream: Router) -> (SocketAddr, Store, String, tempfile::TempDir) {
    let upstream = serve(upstream).await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("responses.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "Upstream".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}"),
                models: vec!["upstream-model".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "upstream-secret",
            &[],
            &KeyStore::testing(),
        )
        .await
        .unwrap()
        .id;
    store
        .create_route(NewRoute {
            slug: "chat".into(),
            name: "Chat".into(),
            description: String::new(),
            patterns: vec!["chat".into()],
            provider_id: provider,
            model: "upstream-model".into(),
            is_default: true,
            list_members: true,
            candidates: vec![],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let key = store
        .create_client_key(UpsertClientKey {
            name: "responses".into(),
            models: vec!["chat".into()],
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
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    (address, store, key, directory)
}
fn reply(text: &str) -> Json<Value> {
    Json(
        json!({"id":"chat_1","model":"upstream-model","choices":[{"index":0,"message":{"role":"assistant","content":text},"finish_reason":"stop"}],"usage":{"prompt_tokens":4,"completion_tokens":2}}),
    )
}

#[tokio::test]
async fn previous_response_replays_ordered_tool_history() {
    let upstream = Router::new().route("/v1/chat/completions", post(|Json(body): Json<Value>| async move {
        if body["messages"].as_array().unwrap().len() == 1 {
            Json(json!({"id":"chat_1","model":"upstream-model","choices":[{"index":0,"message":{"role":"assistant","content":null,"tool_calls":[{"id":"call_weather","type":"function","function":{"name":"weather","arguments":"{\"city\":\"Paris\"}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":4,"completion_tokens":2}}))
        } else {
            assert!(body["messages"].as_array().unwrap().iter().any(|message| message["tool_calls"][0]["id"] == "call_weather"));
            assert!(body["messages"].as_array().unwrap().iter().any(|message| message["role"] == "tool" && message["tool_call_id"] == "call_weather" && message["content"] == "sunny"));
            reply("It is sunny")
        }
    }));
    let (address, store, key, _directory) = gateway(upstream).await;
    let client = reqwest::Client::new();
    let first = client
        .post(format!("http://{address}/v1/responses"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","input":"Weather?"}))
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), 200);
    let first: Value = first.json().await.unwrap();
    assert_eq!(first["output"][0]["type"], "function_call");
    assert_eq!(first["output"][0]["call_id"], "call_weather");
    let stored = store
        .response(
            1,
            first["id"].as_str().unwrap().strip_prefix("resp_").unwrap(),
        )
        .await
        .unwrap();
    assert!(
        stored.is_some(),
        "response was not persisted: {first}; stored={stored:?}"
    );
    let second = client.post(format!("http://{address}/v1/responses")).bearer_auth(&key).json(&json!({"model":"chat","previous_response_id":first["id"],"input":[{"type":"function_call_output","call_id":"call_weather","output":"sunny"}]})).send().await.unwrap();
    assert_eq!(second.status(), 200, "{}", second.text().await.unwrap());
    let second: Value = second.json().await.unwrap();
    assert_eq!(second["output"][0]["content"][0]["text"], "It is sunny");
}

#[tokio::test]
async fn background_response_is_polled_and_terminal_cancel_is_a_noop() {
    let upstream = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            reply("Background done")
        }),
    );
    let (address, _, key, _directory) = gateway(upstream).await;
    let client = reqwest::Client::new();
    let created = client
        .post(format!("http://{address}/v1/responses"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","input":"Work","background":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 200);
    let created: Value = created.json().await.unwrap();
    assert!(matches!(
        created["status"].as_str(),
        Some("queued" | "in_progress")
    ));
    let id = created["id"].as_str().unwrap();
    let mut completed = None;
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(30)).await;
        let current: Value = client
            .get(format!("http://{address}/v1/responses/{id}"))
            .bearer_auth(&key)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if current["status"] == "completed" {
            completed = Some(current);
            break;
        }
    }
    assert_eq!(
        completed.unwrap()["output"][0]["content"][0]["text"],
        "Background done"
    );
    let cancelled = client
        .post(format!("http://{address}/v1/responses/{id}/cancel"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(cancelled.status(), 200);
    // Cancelling a terminal response is a no-op that returns the real outcome.
    assert_eq!(
        cancelled.json::<Value>().await.unwrap()["status"],
        "completed"
    );
    let replay = client
        .get(format!("http://{address}/v1/responses/{id}?stream=true"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let events = response_events(&replay);
    assert_eq!(events[0]["response"]["id"], id);
    assert_eq!(events.last().unwrap()["type"], "response.completed");
    assert_eq!(
        events.last().unwrap()["response"]["output"][0]["content"][0]["text"],
        "Background done"
    );
}

#[tokio::test]
async fn running_background_response_can_be_cancelled() {
    let upstream = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            tokio::time::sleep(Duration::from_secs(10)).await;
            reply("too late")
        }),
    );
    let (address, store, key, _directory) = gateway(upstream).await;
    let client = reqwest::Client::new();
    let created: Value = client
        .post(format!("http://{address}/v1/responses"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","input":"Work","background":true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created["id"].as_str().unwrap();
    let internal_id = id.strip_prefix("resp_").unwrap();
    for _ in 0..50 {
        let current = store.response(1, internal_id).await.unwrap().unwrap();
        if current.status == "in_progress" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        store
            .response(1, internal_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        "in_progress"
    );
    let cancelled = client
        .post(format!("http://{address}/v1/responses/{id}/cancel"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(cancelled.status(), 200);
    assert_eq!(
        cancelled.json::<Value>().await.unwrap()["status"],
        "cancelled"
    );
    tokio::time::sleep(Duration::from_millis(550)).await;
    let current: Value = client
        .get(format!("http://{address}/v1/responses/{id}"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(current["status"], "cancelled");
    assert_ne!(current["output"][0]["content"][0]["text"], "too late");
}

#[tokio::test]
async fn background_upstream_failure_reaches_failed_state() {
    let upstream = Router::new().route(
        "/v1/chat/completions",
        post(|| async { axum::http::StatusCode::BAD_GATEWAY }),
    );
    let (address, _, key, _directory) = gateway(upstream).await;
    let client = reqwest::Client::new();
    let created: Value = client
        .post(format!("http://{address}/v1/responses"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","input":"Work","background":true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created["id"].as_str().unwrap();
    for _ in 0..30 {
        tokio::time::sleep(Duration::from_millis(30)).await;
        let current: Value = client
            .get(format!("http://{address}/v1/responses/{id}"))
            .bearer_auth(&key)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if current["status"] == "failed" {
            return;
        }
    }
    panic!("background response did not reach failed state");
}

#[tokio::test]
async fn cancelling_a_terminal_response_preserves_its_outcome() {
    let upstream = Router::new().route("/v1/chat/completions", post(|| async { reply("done") }));
    let (address, store, key, _directory) = gateway(upstream).await;
    let client = reqwest::Client::new();
    let created: Value = client
        .post(format!("http://{address}/v1/responses"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","input":"Work","background":true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created["id"].as_str().unwrap();
    let internal_id = id.strip_prefix("resp_").unwrap();
    let mut completed = false;
    for _ in 0..50 {
        let current = store.response(1, internal_id).await.unwrap().unwrap();
        if current.status == "completed" {
            completed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(completed, "background response never completed");
    let cancelled = client
        .post(format!("http://{address}/v1/responses/{id}/cancel"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(cancelled.status(), 200);
    let cancelled: Value = cancelled.json().await.unwrap();
    assert_eq!(cancelled["status"], "completed");
    assert_eq!(cancelled["output"][0]["content"][0]["text"], "done");
    let current: Value = client
        .get(format!("http://{address}/v1/responses/{id}"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(current["status"], "completed");
    assert_eq!(current["output"][0]["content"][0]["text"], "done");
    let stored = store.response(1, internal_id).await.unwrap().unwrap();
    assert_eq!(stored.status, "completed");
    assert!(!stored.cancel_requested);
}

#[tokio::test]
async fn cancel_storage_failure_returns_500_instead_of_a_stale_status() {
    // An injected UPDATE failure must surface as 500, never a 200 carrying
    // the stale queued/in_progress status the client would mistake for truth.
    let upstream = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            tokio::time::sleep(Duration::from_secs(10)).await;
            reply("late")
        }),
    );
    let (address, store, key, directory) = gateway(upstream).await;
    let pool = sqlx::sqlite::SqlitePool::connect(&format!(
        "sqlite://{}",
        directory.path().join("responses.db").display()
    ))
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER fail_cancel BEFORE UPDATE OF cancel_requested ON api_responses BEGIN SELECT RAISE(ABORT, 'injected storage failure'); END",
    )
    .execute(&pool)
    .await
    .unwrap();
    let client = reqwest::Client::new();
    let created: Value = client
        .post(format!("http://{address}/v1/responses"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","input":"Work","background":true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created["id"].as_str().unwrap();
    let failed = client
        .post(format!("http://{address}/v1/responses/{id}/cancel"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(failed.status(), 500);
    assert_eq!(
        failed.json::<Value>().await.unwrap()["error"]["message"],
        "response state unavailable"
    );
    let stored = store
        .response(1, id.strip_prefix("resp_").unwrap())
        .await
        .unwrap()
        .unwrap();
    assert!(!stored.cancel_requested);
    assert_ne!(stored.status, "cancelled");
    sqlx::query("DROP TRIGGER fail_cancel")
        .execute(&pool)
        .await
        .unwrap();
    let cancelled = client
        .post(format!("http://{address}/v1/responses/{id}/cancel"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(cancelled.status(), 200);
    assert_eq!(
        cancelled.json::<Value>().await.unwrap()["status"],
        "cancelled"
    );
}

#[tokio::test]
async fn unstored_response_cannot_be_retrieved() {
    let (address, _, key, _directory) =
        gateway(Router::new().route("/v1/chat/completions", post(|| async { reply("private") })))
            .await;
    let client = reqwest::Client::new();
    let created: Value = client
        .post(format!("http://{address}/v1/responses"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","input":"Private","store":false}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created["store"], false);
    assert_eq!(created["output"][0]["content"][0]["text"], "private");
    let response = client
        .get(format!(
            "http://{address}/v1/responses/{}",
            created["id"].as_str().unwrap()
        ))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 404);
}

#[tokio::test]
async fn conversation_items_are_scoped_and_paginated() {
    let (address, store, key, _directory) =
        gateway(Router::new().route("/v1/chat/completions", post(|| async { reply("ok") }))).await;
    let client = reqwest::Client::new();
    let created = client.post(format!("http://{address}/v1/conversations")).bearer_auth(&key).json(&json!({"metadata":{"topic":"test"},"items":[{"type":"message","role":"user","content":[{"type":"input_text","text":"Hello"}]}]})).send().await.unwrap();
    assert_eq!(created.status(), 200, "{}", created.text().await.unwrap());
    let conversation: Value = created.json().await.unwrap();
    let id = conversation["id"].as_str().unwrap();
    let listed = client
        .get(format!(
            "http://{address}/v1/conversations/{id}/items?limit=1&order=asc"
        ))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(listed.status(), 200);
    let items: Value = listed.json().await.unwrap();
    assert_eq!(items["data"].as_array().unwrap().len(), 1);
    let other = store
        .create_client_key(UpsertClientKey {
            name: "other".into(),
            models: vec!["chat".into()],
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
    let denied = client
        .get(format!("http://{address}/v1/conversations/{id}"))
        .bearer_auth(other)
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 404);
}

/// Cancellation must be monotonic in SQL: after cancel_requested is set,
/// stale worker progress/failure/completion writes cannot overwrite it.
#[tokio::test]
async fn cancelled_response_status_survives_stale_worker_writes() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("cancel-monotonic.db"))
        .await
        .unwrap();
    let key = store
        .create_client_key(UpsertClientKey {
            name: "cancel".into(),
            models: vec!["*".into()],
            token_limit: 0,
            max_amount_micros: 0,
            rpm: 0,
            tpm: 0,
            expires_at: None,
            secret: None,
        })
        .await
        .unwrap();
    let conversation = store
        .create_conversation(key.id, &json!({}), &[])
        .await
        .unwrap();
    let conversation = conversation["id"].as_str().unwrap();
    store
        .create_response(
            key.id,
            "resp-x",
            "chat",
            true,
            Some(conversation),
            None,
            &json!({"model":"chat"}),
            &[json!({"role":"user","content":"current"})],
        )
        .await
        .unwrap();
    assert!(
        store
            .request_response_cancel(key.id, "resp-x")
            .await
            .unwrap()
    );
    // Stale background-worker progress write.
    store
        .response_status(key.id, "resp-x", "in_progress")
        .await
        .unwrap();
    store
        .update_response_json(
            key.id,
            "resp-x",
            "in_progress",
            &json!({"status":"in_progress"}),
        )
        .await
        .unwrap();
    // Stale final failure / success writes from the relay.
    store
        .response_status(key.id, "resp-x", "failed")
        .await
        .unwrap();
    store
        .update_response(
            key.id,
            "resp-x",
            "failed",
            &json!({"status":"failed"}),
            &[],
            &[],
        )
        .await
        .unwrap();
    store
        .update_response(
            key.id,
            "resp-x",
            "completed",
            &json!({"status":"completed"}),
            &[],
            &[],
        )
        .await
        .unwrap();
    let stored = store.response(key.id, "resp-x").await.unwrap().unwrap();
    assert_eq!(stored.status, "cancelled");
    // The cancel endpoint's own 'cancelled' write still lands.
    store
        .update_response(
            key.id,
            "resp-x",
            "cancelled",
            &json!({"status":"cancelled"}),
            &[],
            &[],
        )
        .await
        .unwrap();
    let stored = store.response(key.id, "resp-x").await.unwrap().unwrap();
    assert_eq!(stored.status, "cancelled");
    assert_eq!(stored.response_json.unwrap()["status"], "cancelled");
    assert!(
        store
            .conversation_items(key.id, conversation, 100, false, None)
            .await
            .unwrap()
            .unwrap()
            .is_empty()
    );
    store
        .create_response(
            key.id,
            "winner",
            "chat",
            true,
            Some(conversation),
            None,
            &json!({"model":"chat"}),
            &[json!({"role":"user","content":"current"})],
        )
        .await
        .unwrap();
    let output = [
        json!({"id":"msg-winner","type":"message","role":"assistant","content":[{"type":"output_text","text":"result"}]}),
    ];
    assert!(
        store
            .update_response(
                key.id,
                "winner",
                "completed",
                &json!({"status":"completed","output":output}),
                &output,
                &[]
            )
            .await
            .unwrap()
    );
    assert!(
        !store
            .request_response_cancel(key.id, "winner")
            .await
            .unwrap()
    );
    let history = store
        .conversation_items(key.id, conversation, 100, false, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0]["content"], "current");
    assert_eq!(history[1], output[0]);
}

#[tokio::test]
async fn history_keeps_the_current_string_input() {
    let upstream = Router::new().route(
        "/v1/chat/completions",
        post(|Json(body): Json<Value>| async move {
            let last = body["messages"].as_array().unwrap().last().unwrap();
            reply(last["content"].as_str().unwrap())
        }),
    );
    let (address, _, key, _directory) = gateway(upstream).await;
    let client = reqwest::Client::new();
    let first: Value = client
        .post(format!("http://{address}/v1/responses"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","input":"old"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let next: Value = client
        .post(format!("http://{address}/v1/responses"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","previous_response_id":first["id"],"input":"new"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(next["output"][0]["content"][0]["text"], "new");
    let conversation: Value = client
        .post(format!("http://{address}/v1/conversations"))
        .bearer_auth(&key)
        .json(&json!({"items":[{"role":"user","content":"old"}]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let next: Value = client
        .post(format!("http://{address}/v1/responses"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","conversation":conversation["id"],"input":"new"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(next["output"][0]["content"][0]["text"], "new");
}

#[tokio::test]
async fn conversation_only_appends_the_current_turn_for_json_and_streams() {
    let upstream = Router::new().route(
        "/v1/chat/completions",
        post(|Json(body): Json<Value>| async move {
            if body["stream"] == true {
                axum::response::Response::builder().header("content-type", "text/event-stream")
                    .body(axum::body::Body::from("data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n")).unwrap()
            } else {
                axum::response::IntoResponse::into_response(reply("ok"))
            }
        }),
    );
    let (address, store, key, _directory) = gateway(upstream).await;
    for stream in [false, true] {
        let conversation = store
            .create_conversation(1, &json!({}), &[json!({"role":"user","content":"seed"})])
            .await
            .unwrap();
        for input in ["first", "second"] {
            let result = reqwest::Client::new()
                .post(format!("http://{address}/v1/responses"))
                .bearer_auth(&key)
                .json(&json!({"model":"chat","conversation":conversation["id"],"input":[{"role":"user","content":input}],"stream":stream}))
                .send()
                .await
                .unwrap();
            assert_eq!(result.status(), 200);
            result.text().await.unwrap();
        }
        let items = store
            .conversation_items(1, conversation["id"].as_str().unwrap(), 100, false, None)
            .await
            .unwrap()
            .unwrap();
        let users = items
            .iter()
            .filter(|item| item["role"] == "user")
            .map(|item| item["content"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(users, ["seed", "first", "second"], "stream={stream}");
        assert_eq!(items.len(), 5, "stream={stream}");
    }
}

#[tokio::test]
async fn idless_conversation_items_have_stable_cursors_and_generation_finishes() {
    let (address, store, key, _directory) =
        gateway(Router::new().route("/v1/chat/completions", post(|| async { reply("ok") }))).await;
    let inputs = (0..101)
        .map(|index| json!({"role":"user","content":index.to_string()}))
        .collect::<Vec<_>>();
    let conversation = store
        .create_conversation(1, &json!({}), &inputs[..20])
        .await
        .unwrap();
    let id = conversation["id"].as_str().unwrap();
    store
        .append_conversation_items(1, id, &inputs[20..])
        .await
        .unwrap();
    let first = store
        .conversation_items(1, id, 100, false, None)
        .await
        .unwrap()
        .unwrap();
    let cursor = first[99]["id"]
        .as_str()
        .expect("server assigns stable item IDs");
    let tail = store
        .conversation_items(1, id, 100, false, Some(cursor))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tail.len(), 1);
    assert_eq!(tail[0]["content"], "100");
    let client = reqwest::Client::new();
    let request = client
        .post(format!("http://{address}/v1/responses"))
        .bearer_auth(key)
        .json(&json!({"model":"chat","conversation":id,"input":"next"}))
        .send();
    let response = tokio::time::timeout(Duration::from_secs(5), request)
        .await
        .expect("conversation pagination must advance")
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["status"], "completed");
}

#[tokio::test]
async fn duplicate_explicit_conversation_ids_do_not_stall_response_history_pages() {
    let upstream = Router::new().route(
        "/v1/chat/completions",
        post(|Json(body): Json<Value>| async move {
            let messages = body["messages"].as_array().unwrap();
            assert_eq!(messages.len(), 121);
            assert_eq!(messages[0]["content"], "item-0");
            assert_eq!(messages[119]["content"], "item-119");
            assert_eq!(messages[120]["content"], "latest");
            reply("ok")
        }),
    );
    let (address, store, key, _directory) = gateway(upstream).await;
    let items = (0..120)
        .map(|index| json!({"id":"duplicate","role":"user","content":format!("item-{index}")}))
        .collect::<Vec<_>>();
    let conversation = store
        .create_conversation(1, &json!({}), &items[..20])
        .await
        .unwrap();
    let id = conversation["id"].as_str().unwrap();
    store
        .append_conversation_items(1, id, &items[20..])
        .await
        .unwrap();

    let response = tokio::time::timeout(
        Duration::from_secs(3),
        reqwest::Client::new()
            .post(format!("http://{address}/v1/responses"))
            .bearer_auth(key)
            .json(&json!({"model":"chat","conversation":id,"input":"latest"}))
            .send(),
    )
    .await
    .expect("duplicate IDs must not prevent the history cursor from advancing")
    .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap()["status"],
        "completed"
    );
}

#[tokio::test]
async fn duplicate_conversation_item_ids_resolve_to_one_public_position() {
    let (_address, store, _key, _directory) =
        gateway(Router::new().route("/v1/chat/completions", post(|| async { reply("ok") }))).await;
    let conversation = store
        .create_conversation(
            1,
            &json!({}),
            &[
                json!({"id":"duplicate","type":"message","role":"user","content":"first"}),
                json!({"id":"duplicate","type":"message","role":"user","content":"second"}),
            ],
        )
        .await
        .unwrap();
    let id = conversation["id"].as_str().unwrap();
    let newest = store
        .conversation_items(1, id, 1, true, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(newest.len(), 1);
    assert_eq!(newest[0]["content"], "second");
    let newest_id = newest[0]["id"].as_str().unwrap();
    assert_ne!(newest_id, "duplicate");
    let older = store
        .conversation_items(1, id, 1, true, Some(newest_id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(older.len(), 1);
    assert_eq!(older[0]["content"], "first");
    assert_ne!(older[0]["id"].as_str().unwrap(), newest_id);
    assert!(
        store
            .conversation_items(1, id, 10, false, Some("duplicate"))
            .await
            .is_err()
    );
    assert!(
        store
            .delete_conversation_item(1, id, "duplicate")
            .await
            .is_err()
    );
    let removed = store
        .delete_conversation_item(1, id, older[0]["id"].as_str().unwrap())
        .await
        .unwrap()
        .expect("a unique public id deletes exactly one row");
    assert_eq!(removed["content"], "first");
    let remaining = store
        .conversation_items(1, id, 10, false, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0]["content"], "second");
}

#[tokio::test]
async fn third_previous_response_retains_ancestors_but_lists_only_current_input() {
    let (address, _store, key, _directory) = gateway(Router::new().route(
        "/v1/chat/completions",
        post(|Json(body): Json<Value>| async move { Json(json!({"id":"up","model":"chat","choices":[{"message":{"role":"assistant","content":body["messages"].to_string()},"finish_reason":"stop"}]})) }),
    )).await;
    let client = reqwest::Client::new();
    let mut previous = Value::Null;
    for turn in ["first constraint", "second request", "third request"] {
        let response: Value = client.post(format!("http://{address}/v1/responses")).bearer_auth(&key).json(&json!({"model":"chat","input":[{"role":"user","content":turn}],"previous_response_id":previous})).send().await.unwrap().json().await.unwrap();
        let text = response["output"][0]["content"][0]["text"]
            .as_str()
            .unwrap();
        let messages: Vec<Value> = serde_json::from_str(text).unwrap();
        assert_eq!(messages[0]["content"], "first constraint");
        assert_eq!(messages.last().unwrap()["content"], turn);
        previous = response["id"].clone();
        let items: Value = client
            .get(format!(
                "http://{address}/v1/responses/{}/input_items",
                previous.as_str().unwrap()
            ))
            .bearer_auth(&key)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(items["data"].as_array().unwrap().len(), 1);
    }
}

fn response_events(body: &str) -> Vec<Value> {
    body.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|data| serde_json::from_str(data).unwrap())
        .collect()
}

#[tokio::test]
async fn response_replay_preserves_complete_stream_and_exclusive_cursor() {
    for failed in [false, true] {
        let upstream = Router::new().route("/v1/chat/completions", post(move || async move {
            let mut frames = String::from("data: {\"choices\":[{\"delta\":{\"content\":\"hello\"},\"finish_reason\":null}]}\n\n");
            frames.push_str("data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_a\",\"function\":{\"name\":\"weather\",\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}\n\n");
            if !failed {
                frames.push_str("data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":2}}\n\n");
            }
            axum::response::Response::builder().header("content-type", "text/event-stream").body(axum::body::Body::from(frames)).unwrap()
        }));
        let (address, _store, key, _directory) = gateway(upstream).await;
        let client = reqwest::Client::new();
        let body = client
            .post(format!("http://{address}/v1/responses"))
            .bearer_auth(&key)
            .json(&json!({"model":"chat","input":"go","stream":true}))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let events = response_events(&body);
        let id = events[0]["response"]["id"].as_str().unwrap();
        assert_eq!(events[0]["type"], "response.created");
        assert!(
            events
                .iter()
                .any(|event| event["type"] == "response.output_text.delta")
        );
        assert!(
            events
                .iter()
                .any(|event| event["type"] == "response.function_call_arguments.delta")
        );
        assert_eq!(
            events.last().unwrap()["type"],
            if failed {
                "response.failed"
            } else {
                "response.completed"
            }
        );
        if failed {
            assert!(events.last().unwrap()["response"]["error"].is_object());
        }
        for (sequence, event) in events.iter().enumerate() {
            assert_eq!(event["sequence_number"], sequence);
        }
        let replay = client
            .get(format!("http://{address}/v1/responses/{id}?stream=true"))
            .bearer_auth(&key)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(response_events(&replay), events);
        let replay = client
            .get(format!(
                "http://{address}/v1/responses/{id}?stream=true&starting_after=3"
            ))
            .bearer_auth(&key)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(response_events(&replay), events[4..]);
    }
}

#[tokio::test]
async fn dropped_foreground_response_stream_reaches_failed_terminal_state() {
    let upstream = Router::new().route("/v1/chat/completions", post(|| async {
        let stream = async_stream::stream! {
            yield Ok::<_, std::convert::Infallible>("data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n");
            std::future::pending::<()>().await;
        };
        axum::response::Response::builder().header("content-type", "text/event-stream").body(axum::body::Body::from_stream(stream)).unwrap()
    }));
    let (address, store, key, _directory) = gateway(upstream).await;
    let mut response = reqwest::Client::new()
        .post(format!("http://{address}/v1/responses"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","input":"go","stream":true}))
        .send()
        .await
        .unwrap();
    let initial = response.chunk().await.unwrap().unwrap();
    let events = response_events(std::str::from_utf8(&initial).unwrap());
    let id = events[0]["response"]["id"]
        .as_str()
        .unwrap()
        .strip_prefix("resp_")
        .unwrap();
    drop(response);
    let final_response = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let stored = store.response(1, id).await.unwrap().unwrap();
            if stored.status == "failed" {
                break stored;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("published response must not remain queued/in_progress after disconnect");
    assert!(final_response.output_items.is_empty());
    let saved: Value = reqwest::Client::new()
        .get(format!("http://{address}/v1/responses/resp_{id}"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(saved["status"], "failed");
    assert!(saved["error"].is_object());
}

#[tokio::test]
async fn exhausted_stream_admission_fails_the_persisted_response_before_returning() {
    let upstream = Router::new().fallback(post(|| async {
        ([("content-type", "text/event-stream")], ": connected\n\n")
    }));
    let (address, store, key, _directory) = gateway(upstream).await;
    let client = reqwest::Client::new();
    let response = client
        .post(format!("http://{address}/v1/responses"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","input":"empty","stream":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 503);
    let requests = store.requests().await.unwrap();
    let id = &requests[0].id;
    assert_eq!(requests[0].status, "failed");
    let attempts = store.attempts(id).await.unwrap();
    assert_eq!(attempts.len(), 2);
    assert!(attempts.iter().all(|attempt| {
        attempt
            .error
            .as_deref()
            .is_some_and(|error| error.contains("ended without text"))
    }));
    let stored = store.response(1, id).await.unwrap().unwrap();
    assert_eq!(stored.status, "failed");
    let saved: Value = client
        .get(format!("http://{address}/v1/responses/resp_{id}"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(saved["status"], "failed");
    assert_eq!(saved["model"], "chat");
    assert_eq!(saved["error"]["code"], "server_error");
}

#[tokio::test]
async fn cancelling_background_response_closes_upstream_body_and_releases_request() {
    struct Closed(tokio::sync::mpsc::UnboundedSender<()>);
    impl Drop for Closed {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }
    let (closed_tx, mut closed_rx) = tokio::sync::mpsc::unbounded_channel();
    let started = std::sync::Arc::new(tokio::sync::Notify::new());
    let upstream_started = started.clone();
    let upstream = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let closed = Closed(closed_tx.clone());
            let started = upstream_started.clone();
            async move {
                let stream = async_stream::stream! {
                    let _closed = closed;
                    started.notify_one();
                    yield Ok::<_, std::convert::Infallible>("{\"choices\":[");
                    std::future::pending::<()>().await;
                };
                axum::response::Response::builder()
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from_stream(stream))
                    .unwrap()
            }
        }),
    );
    let (address, store, key, _directory) = gateway(upstream).await;
    let client = reqwest::Client::new();
    let created: Value = client
        .post(format!("http://{address}/v1/responses"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","input":"go","background":true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    let id = created["id"].as_str().unwrap();
    let cancelled: Value = client
        .post(format!("http://{address}/v1/responses/{id}/cancel"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cancelled["status"], "cancelled");
    tokio::time::timeout(Duration::from_secs(2), closed_rx.recv())
        .await
        .expect("cancel must drop the active upstream connection")
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let requests = store.requests().await.unwrap();
            if requests.iter().any(|request| {
                request.id == id.strip_prefix("resp_").unwrap() && request.status == "cancelled"
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("cancel releases request and quota guard");
    let saved = store
        .response(1, id.strip_prefix("resp_").unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved.status, "cancelled");
    assert!(saved.output_items.is_empty());
}

#[tokio::test]
async fn failed_conversation_commit_never_publishes_response_success() {
    let (address, store, key, directory) = gateway(Router::new().route("/v1/chat/completions", post(|Json(body): Json<Value>| async move {
        if body["stream"] == true {
            axum::response::Response::builder().header("content-type", "text/event-stream").body(axum::body::Body::from("data: {\"choices\":[{\"delta\":{\"content\":\"generated\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":2}}\n\n")).unwrap()
        } else { axum::response::IntoResponse::into_response(reply("generated")) }
    }))).await;
    let conversation = store.create_conversation(1, &json!({}), &[]).await.unwrap();
    let pool = sqlx::sqlite::SqlitePool::connect(&format!(
        "sqlite://{}",
        directory.path().join("responses.db").display()
    ))
    .await
    .unwrap();
    sqlx::query(
        "UPDATE provider_models SET input_price_micros=1000000,output_price_micros=2000000",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("CREATE TRIGGER fail_append BEFORE INSERT ON conversation_items BEGIN SELECT RAISE(ABORT, 'injected append failure'); END").execute(&pool).await.unwrap();
    let client = reqwest::Client::new();
    for stream in [false, true] {
        let response = client.post(format!("http://{address}/v1/responses")).bearer_auth(&key)
            .json(&json!({"model":"chat","conversation":conversation["id"],"input":"go","stream":stream})).send().await.unwrap();
        let events = if stream {
            assert_eq!(response.status(), 200);
            let events = response_events(&response.text().await.unwrap());
            assert_eq!(events.last().unwrap()["type"], "response.failed");
            Some(events)
        } else {
            assert_eq!(response.status(), 500);
            None
        };
        let requests = store.requests().await.unwrap();
        let request = requests
            .iter()
            .find(|request| {
                events.as_ref().is_none_or(|events| {
                    events[0]["response"]["id"] == format!("resp_{}", request.id)
                })
            })
            .unwrap();
        assert_eq!(request.status, "failed");
        assert_eq!(request.input_tokens, 4);
        assert_eq!(request.output_tokens, 2);
        assert_eq!(
            request.cost_micros, 8,
            "generated usage remains billable despite persistence failure"
        );
        let saved = store.response(1, &request.id).await.unwrap().unwrap();
        assert_eq!(saved.status, "failed");
        assert!(saved.output_items.is_empty());
        if let Some(events) = events {
            assert_eq!(saved.stream_events, events);
            assert_eq!(
                saved.response_json.unwrap(),
                events.last().unwrap()["response"]
            );
        }
        assert!(
            store
                .conversation_items(1, conversation["id"].as_str().unwrap(), 100, false, None)
                .await
                .unwrap()
                .unwrap()
                .is_empty()
        );
    }
}

#[tokio::test]
async fn reasoning_input_survives_native_replay_and_chat_fallback_for_json_and_sse() {
    use axum::response::IntoResponse;
    use std::sync::{Arc, Mutex};
    for native in [true, false] {
        for stream in [false, true] {
            let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
            let captured = seen.clone();
            let upstream = Router::new().route(
                if native { "/v1/responses" } else { "/v1/chat/completions" },
                post(move |Json(body): Json<Value>| {
                    let captured = captured.clone();
                    async move {
                        let streaming = body["stream"] == true;
                        captured.lock().unwrap().push(body);
                        let response = if native {
                            json!({"id":"resp_upstream","status":"completed","model":"upstream-model","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"sunny"}]}],"usage":{"input_tokens":4,"output_tokens":2}})
                        } else {
                            reply("sunny").0
                        };
                        if !streaming {
                            return Json(response).into_response();
                        }
                        let frames = if native {
                            format!("data: {{\"type\":\"response.output_text.delta\",\"delta\":\"sunny\"}}\n\ndata: {}\n\n", json!({"type":"response.completed","response":response}))
                        } else {
                            "data: {\"choices\":[{\"delta\":{\"content\":\"sunny\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":2}}\n\ndata: [DONE]\n\n".to_string()
                        };
                        ([("content-type", "text/event-stream")], frames).into_response()
                    }
                }),
            );
            let (address, store, key, _directory) = gateway(upstream).await;
            let client = reqwest::Client::new();
            let reasoning = json!({"id":"rs_replay","type":"reasoning","summary":[{"type":"summary_text","text":"private summary"}],"encrypted_content":"opaque-state"});
            let input = json!([
                {"role":"user","content":"Weather?"},
                reasoning,
                {"type":"function_call","call_id":"call_weather","name":"weather","arguments":"{}"},
                {"type":"function_call_output","call_id":"call_weather","output":"sunny"},
                {"role":"user","content":"Continue"}
            ]);
            let response = client
                .post(format!("http://{address}/v1/responses"))
                .bearer_auth(&key)
                .json(&json!({"model":"chat","input":input,"stream":stream}))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
            let response: Value = if stream {
                let events = response_events(&response.text().await.unwrap());
                assert_eq!(events.last().unwrap()["type"], "response.completed");
                events.last().unwrap()["response"].clone()
            } else {
                response.json().await.unwrap()
            };
            assert_eq!(response["output"][0]["content"][0]["text"], "sunny");
            let id = response["id"].as_str().unwrap();
            let items: Value = client
                .get(format!(
                    "http://{address}/v1/responses/{id}/input_items?order=asc"
                ))
                .bearer_auth(&key)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(items["data"], input);
            let next = client
                .post(format!("http://{address}/v1/responses"))
                .bearer_auth(&key)
                .json(&json!({"previous_response_id":id,"input":"Next"}))
                .send()
                .await
                .unwrap();
            assert_eq!(next.status(), 200, "{}", next.text().await.unwrap());
            assert_eq!(
                next.json::<Value>().await.unwrap()["output"][0]["content"][0]["text"],
                "sunny"
            );
            assert_eq!(store.requests().await.unwrap().len(), 2);
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 2);
            for body in seen.iter() {
                if native {
                    assert_eq!(body["input"][1], reasoning);
                    assert_eq!(body["input"][2]["call_id"], "call_weather");
                    assert_eq!(body["input"][3]["output"], "sunny");
                } else {
                    assert!(!body.to_string().contains("private summary"));
                    assert!(!body.to_string().contains("opaque-state"));
                    assert_eq!(body["messages"][1]["tool_calls"][0]["id"], "call_weather");
                    assert_eq!(body["messages"][2]["tool_call_id"], "call_weather");
                    assert_eq!(body["messages"][2]["content"], "sunny");
                }
            }
        }
    }
}

#[tokio::test]
async fn previous_response_requires_completed_status_even_with_json_body() {
    let upstream = Router::new().route(
        "/v1/chat/completions",
        post(|| async { reply("continued") }),
    );
    let (address, store, key, _directory) = gateway(upstream).await;
    let request = json!({"model":"chat","input":[{"role":"user","content":"first"}]});
    let input = vec![
        json!({"type":"message","role":"user","content":[{"type":"input_text","text":"first"}]}),
    ];
    store
        .create_response(
            1,
            "queued-orphan",
            "chat",
            true,
            None,
            None,
            &request,
            &input,
        )
        .await
        .unwrap();
    store
        .create_response(1, "inflight", "chat", true, None, None, &request, &input)
        .await
        .unwrap();
    store
        .update_response_json(
            1,
            "inflight",
            "in_progress",
            &json!({"id":"resp_inflight","object":"response","status":"in_progress","output":[]}),
        )
        .await
        .unwrap();
    store
        .create_response(1, "failed-json", "chat", true, None, None, &request, &input)
        .await
        .unwrap();
    assert!(
        store
            .update_response(
                1,
                "failed-json",
                "failed",
                &json!({"id":"resp_failed-json","status":"failed","error":{"code":"server_error","message":"failed"}}),
                &[],
                &[],
            )
            .await
            .unwrap()
    );
    store
        .create_response(
            1,
            "cancelled-json",
            "chat",
            true,
            None,
            None,
            &request,
            &input,
        )
        .await
        .unwrap();
    store
        .update_response_json(
            1,
            "cancelled-json",
            "in_progress",
            &json!({"id":"resp_cancelled-json","status":"in_progress","output":[]}),
        )
        .await
        .unwrap();
    assert!(
        store
            .request_response_cancel(1, "cancelled-json")
            .await
            .unwrap()
    );
    store
        .create_response(
            1,
            "incomplete-json",
            "chat",
            true,
            None,
            None,
            &request,
            &input,
        )
        .await
        .unwrap();
    assert!(
        store
            .update_response(
                1,
                "incomplete-json",
                "incomplete",
                &json!({"id":"resp_incomplete-json","status":"incomplete"}),
                &[],
                &[],
            )
            .await
            .unwrap()
    );
    let client = reqwest::Client::new();
    for id in [
        "resp_queued-orphan",
        "resp_inflight",
        "resp_failed-json",
        "resp_cancelled-json",
        "resp_incomplete-json",
    ] {
        let rejected = client
            .post(format!("http://{address}/v1/responses"))
            .bearer_auth(&key)
            .json(&json!({"model":"chat","previous_response_id":id,"input":"next"}))
            .send()
            .await
            .unwrap();
        assert_eq!(rejected.status(), 400, "{id}");
        assert_eq!(
            rejected.json::<Value>().await.unwrap()["error"]["message"],
            "previous response is not complete",
            "{id}"
        );
    }
    let completed_output = vec![
        json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"prior"}]}),
    ];
    store
        .create_response(
            1,
            "completed-ok",
            "chat",
            false,
            None,
            None,
            &request,
            &input,
        )
        .await
        .unwrap();
    assert!(
        store
            .update_response(
                1,
                "completed-ok",
                "completed",
                &json!({"id":"resp_completed-ok","object":"response","status":"completed","output":completed_output}),
                &completed_output,
                &[],
            )
            .await
            .unwrap()
    );
    let accepted = client
        .post(format!("http://{address}/v1/responses"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","previous_response_id":"resp_completed-ok","input":"next"}))
        .send()
        .await
        .unwrap();
    assert_eq!(accepted.status(), 200);
    let accepted: Value = accepted.json().await.unwrap();
    assert_eq!(accepted["status"], "completed");
    assert_eq!(accepted["output"][0]["content"][0]["text"], "continued");
}

#[tokio::test]
async fn startup_recovery_fails_orphaned_responses_and_preserves_terminals() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("orphan-responses.db");
    let store = Store::connect(&path).await.unwrap();
    let key = store
        .create_client_key(UpsertClientKey {
            name: "orphan-responses".into(),
            models: vec!["chat".into()],
            token_limit: 0,
            max_amount_micros: 0,
            rpm: 0,
            tpm: 0,
            expires_at: None,
            secret: None,
        })
        .await
        .unwrap();
    let key_id = key.id;
    let request = json!({"model":"chat","store":true});
    let input =
        vec![json!({"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]})];
    for id in [
        "queued-orphan",
        "running-orphan",
        "cancelled-kept",
        "completed-kept",
        "failed-kept",
    ] {
        store
            .create_response(key_id, id, "chat", true, None, None, &request, &input)
            .await
            .unwrap();
    }
    store
        .update_response_json(
            key_id,
            "running-orphan",
            "in_progress",
            &json!({"id":"resp_running-orphan","object":"response","status":"in_progress","output":[],"model":"chat"}),
        )
        .await
        .unwrap();
    store
        .update_response_json(
            key_id,
            "cancelled-kept",
            "in_progress",
            &json!({"id":"resp_cancelled-kept","object":"response","status":"in_progress","output":[],"model":"chat"}),
        )
        .await
        .unwrap();
    assert!(
        store
            .request_response_cancel(key_id, "cancelled-kept")
            .await
            .unwrap()
    );
    let completed_output = vec![
        json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]}),
    ];
    assert!(
        store
            .update_response(
                key_id,
                "completed-kept",
                "completed",
                &json!({"id":"resp_completed-kept","object":"response","status":"completed","output":completed_output}),
                &completed_output,
                &[],
            )
            .await
            .unwrap()
    );
    assert!(
        store
            .update_response(
                key_id,
                "failed-kept",
                "failed",
                &json!({"id":"resp_failed-kept","object":"response","status":"failed","error":{"code":"server_error","message":"previous failure"}}),
                &[],
                &[],
            )
            .await
            .unwrap()
    );
    drop(store);
    let restarted = Store::connect(&path).await.unwrap();
    assert_eq!(restarted.recover_orphaned_responses().await.unwrap(), 2);
    for id in ["queued-orphan", "running-orphan"] {
        let stored = restarted.response(key_id, id).await.unwrap().unwrap();
        assert_eq!(stored.status, "failed", "{id}");
        let body = stored.response_json.expect("persisted failed body");
        assert_eq!(body["status"], "failed", "{id}");
        assert_eq!(body["error"]["code"], "server_error", "{id}");
        assert!(body["error"]["message"].is_string(), "{id}");
        assert!(!stored.cancel_requested, "{id}");
        assert!(stored.output_items.is_empty(), "{id}");
    }
    let cancelled = restarted
        .response(key_id, "cancelled-kept")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cancelled.status, "cancelled");
    assert!(cancelled.cancel_requested);
    assert_eq!(
        cancelled.response_json.as_ref().unwrap()["status"],
        "cancelled"
    );
    let completed = restarted
        .response(key_id, "completed-kept")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(completed.status, "completed");
    assert_eq!(
        completed.response_json.as_ref().unwrap()["output"],
        json!(completed_output)
    );
    let failed = restarted
        .response(key_id, "failed-kept")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(failed.status, "failed");
    assert_eq!(
        failed.response_json.as_ref().unwrap()["error"]["message"],
        "previous failure"
    );
    assert_eq!(restarted.recover_orphaned_responses().await.unwrap(), 0);
}
