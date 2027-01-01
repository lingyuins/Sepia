use axum::{Json, Router, routing::post};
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

async fn setup() -> (
    SocketAddr,
    Store,
    String,
    Arc<Mutex<Vec<Value>>>,
    tempfile::TempDir,
) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let capture = calls.clone();
    let upstream = serve(Router::new().route("/v1/chat/completions", post(move |Json(body): Json<Value>| {
        capture.lock().unwrap().push(body);
        async { Json(json!({"id":"upstream","model":"served-model","choices":[{"index":0,"message":{"role":"assistant","content":"answer"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":1}})) }
    }))).await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("history.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "history".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}"),
                models: vec!["served-model".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "upstream",
            &[],
            &KeyStore::testing(),
        )
        .await
        .unwrap();
    store
        .create_route(NewRoute {
            slug: "chat".into(),
            name: "Chat".into(),
            description: String::new(),
            patterns: vec!["chat".into()],
            provider_id: provider.id,
            model: "served-model".into(),
            is_default: true,
            list_members: true,
            candidates: vec![],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let key = store
        .create_client_key(UpsertClientKey {
            name: "history".into(),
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
    (address, store, key, calls, directory)
}

#[tokio::test]
async fn previous_response_inherits_the_actual_decoded_and_saved_model() {
    let (address, store, key, calls, _directory) = setup().await;
    let client = reqwest::Client::new();
    let url = format!("http://{address}/v1/responses");
    let first = client
        .post(&url)
        .bearer_auth(&key)
        .json(&json!({"model":"chat","input":"first"}))
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), 200);
    let first: Value = first.json().await.unwrap();
    let second = client
        .post(&url)
        .bearer_auth(&key)
        .json(&json!({"previous_response_id":first["id"],"input":"second"}))
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), 200, "{}", second.text().await.unwrap());
    let second: Value = second.json().await.unwrap();
    assert_eq!(second["status"], "completed");
    assert_eq!(second["model"], "served-model");
    let stored = store
        .response(
            1,
            second["id"]
                .as_str()
                .unwrap()
                .strip_prefix("resp_")
                .unwrap(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.request_json["model"], "chat");
    let third = client
        .post(&url)
        .bearer_auth(&key)
        .json(&json!({"previous_response_id":second["id"],"model":"chat","input":"third"}))
        .send()
        .await
        .unwrap();
    assert_eq!(third.status(), 200);
    for invalid in [Value::Null, json!(123), json!("")] {
        let rejected = client
            .post(&url)
            .bearer_auth(&key)
            .json(&json!({"previous_response_id":second["id"],"model":invalid,"input":"rejected"}))
            .send()
            .await
            .unwrap();
        assert_eq!(rejected.status(), 400);
    }
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert!(calls.iter().all(|body| body["model"] == "served-model"));
    assert_eq!(calls[1]["messages"].as_array().unwrap().len(), 3);
    assert_eq!(calls[2]["messages"].as_array().unwrap().len(), 5);
}

#[tokio::test]
async fn conversation_pages_report_real_cursors_and_remaining_items() {
    let (address, _store, key, _calls, _directory) = setup().await;
    let client = reqwest::Client::new();
    let root = format!("http://{address}/v1/conversations");
    let response = client
        .post(&root)
        .bearer_auth(&key)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let conversation: Value = response.json().await.unwrap();
    let url = format!("{root}/{}/items", conversation["id"].as_str().unwrap());
    let items: Vec<_> = (0..101).map(|index| json!({"id":format!("item-{index}"),"type":"message","role":"user","content":"test"})).collect();
    for chunk in items.chunks(20) {
        assert_eq!(
            client
                .post(&url)
                .bearer_auth(&key)
                .json(&json!({"items":chunk}))
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
    }
    for order in ["asc", "desc"] {
        for limit in [1, 20, 100] {
            let mut after = None;
            let mut received = Vec::new();
            loop {
                let mut request = client
                    .get(&url)
                    .bearer_auth(&key)
                    .query(&[("order", order.to_string()), ("limit", limit.to_string())]);
                if let Some(after) = &after {
                    request = request.query(&[("after", after)]);
                }
                let response = request.send().await.unwrap();
                assert_eq!(response.status(), 200);
                let page: Value = response.json().await.unwrap();
                let data = page["data"].as_array().unwrap();
                assert!(!data.is_empty());
                assert_eq!(data.len(), (101 - received.len()).min(limit));
                assert_eq!(page["first_id"], data.first().unwrap()["id"]);
                assert_eq!(page["last_id"], data.last().unwrap()["id"]);
                received.extend(
                    data.iter()
                        .map(|item| item["id"].as_str().unwrap().to_string()),
                );
                assert_eq!(
                    page["has_more"],
                    received.len() < 101,
                    "{order} limit={limit}"
                );
                after = page["last_id"].as_str().map(str::to_owned);
                if !page["has_more"].as_bool().unwrap() {
                    break;
                }
            }
            let mut expected: Vec<_> = (0..101).map(|index| format!("item-{index}")).collect();
            if order == "desc" {
                expected.reverse();
            }
            assert_eq!(received, expected);
            let empty = client
                .get(&url)
                .bearer_auth(&key)
                .query(&[("order", order), ("after", after.as_deref().unwrap())])
                .send()
                .await
                .unwrap();
            assert_eq!(empty.status(), 200);
            let empty: Value = empty.json().await.unwrap();
            assert_eq!(empty["data"], json!([]));
            assert_eq!(empty["has_more"], false);
            assert!(empty["first_id"].is_null());
            assert!(empty["last_id"].is_null());
        }
    }
}

#[tokio::test]
async fn response_input_items_paginate_without_ids_and_with_duplicate_ids() {
    let (address, _store, key, _calls, _directory) = setup().await;
    let client = reqwest::Client::new();
    let idless: Vec<Value> = (0..7)
        .map(|index| json!({"type":"message","role":"user","content":format!("no-id-{index}")}))
        .collect();
    let duplicated: Vec<Value> = (0..7)
        .map(|index| {
            json!({"type":"message","id":"same-id","role":"user","content":format!("dup-{index}")})
        })
        .collect();
    let unique: Vec<Value> = (0..7)
        .map(|index| {
            json!({"type":"message","id":format!("item-{index}"),"role":"user","content":format!("unique-{index}")})
        })
        .collect();
    for (label, input, unique_ids) in [
        ("idless", idless, false),
        ("duplicated", duplicated, false),
        ("unique", unique, true),
    ] {
        let response = client
            .post(format!("http://{address}/v1/responses"))
            .bearer_auth(&key)
            .json(&json!({"model":"chat","input":input}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{label}");
        let response: Value = response.json().await.unwrap();
        let id = response["id"].as_str().unwrap();
        for order in ["asc", "desc"] {
            let mut after: Option<String> = None;
            let mut received: Vec<Value> = Vec::new();
            let mut pages = 0;
            loop {
                pages += 1;
                assert!(pages <= input.len() + 1, "{label} {order} did not advance");
                let mut params = vec![("order", order.to_string()), ("limit", "2".into())];
                if let Some(after) = &after {
                    params.push(("after", after.clone()));
                }
                let page: Value = client
                    .get(format!("http://{address}/v1/responses/{id}/input_items"))
                    .bearer_auth(&key)
                    .query(&params)
                    .send()
                    .await
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                let data = page["data"].as_array().unwrap().clone();
                assert!(!data.is_empty(), "{label} {order}");
                if unique_ids {
                    assert_eq!(page["first_id"], data.first().unwrap()["id"]);
                    assert_eq!(page["last_id"], data.last().unwrap()["id"]);
                } else {
                    assert!(
                        page["first_id"]
                            .as_str()
                            .is_some_and(|cursor| !cursor.is_empty()),
                        "{label} {order} first cursor"
                    );
                    assert!(
                        page["last_id"]
                            .as_str()
                            .is_some_and(|cursor| !cursor.is_empty()),
                        "{label} {order} last cursor"
                    );
                }
                received.extend(data);
                assert_eq!(
                    page["has_more"],
                    received.len() < input.len(),
                    "{label} {order}"
                );
                after = page["last_id"].as_str().map(str::to_owned);
                if !page["has_more"].as_bool().unwrap() {
                    break;
                }
            }
            let expected: Vec<Value> = if order == "asc" {
                input.clone()
            } else {
                input.iter().rev().cloned().collect()
            };
            assert_eq!(received, expected, "{label} {order}");
            let after = after.expect("a cursor after the last page");
            let empty: Value = client
                .get(format!("http://{address}/v1/responses/{id}/input_items"))
                .bearer_auth(&key)
                .query(&[("order", order), ("after", after.as_str())])
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(empty["data"], json!([]), "{label} {order}");
            assert_eq!(empty["has_more"], false, "{label} {order}");
            assert!(empty["first_id"].is_null(), "{label} {order}");
            assert!(empty["last_id"].is_null(), "{label} {order}");
        }
    }
}

#[tokio::test]
async fn retrying_a_deleted_tail_id_preserves_the_new_idless_item() {
    let (address, _store, key, _calls, _directory) = setup().await;
    let client = reqwest::Client::new();
    let root = format!("http://{address}/v1/conversations");
    let message =
        |content: &str| json!({"items":[{"type":"message","role":"user","content":content}]});
    let conversation: Value = client
        .post(&root)
        .bearer_auth(&key)
        .json(&message("old"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let url = format!("{root}/{}/items", conversation["id"].as_str().unwrap());
    let list = async || {
        let page: Value = client
            .get(&url)
            .bearer_auth(&key)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(page["data"].as_array().unwrap().len(), 1);
        page["data"][0].clone()
    };
    let old = list().await;
    assert_eq!(old["content"], "old");
    let old_url = format!("{url}/{}", old["id"].as_str().unwrap());
    let delete_old = || client.delete(&old_url).bearer_auth(&key).send();
    let deleted = delete_old().await.unwrap();
    assert_eq!(deleted.status(), 200);
    assert_eq!(deleted.json::<Value>().await.unwrap(), old);

    let appended = client
        .post(&url)
        .bearer_auth(&key)
        .json(&message("new"))
        .send()
        .await
        .unwrap();
    assert_eq!(appended.status(), 200);
    let new = list().await;
    assert_eq!(delete_old().await.unwrap().status(), 404);
    assert_eq!(new["content"], "new");
    assert_ne!(new["id"], old["id"]);
    assert_eq!(list().await, new);
}

#[tokio::test]
async fn create_conversation_rejects_malformed_items_without_creating_a_conversation() {
    let (address, _store, key, _calls, _directory) = setup().await;
    let client = reqwest::Client::new();
    let root = format!("http://{address}/v1/conversations");
    for items in [
        json!({"type":"message","role":"user","content":"ignored"}),
        json!([null]),
    ] {
        let response = client
            .post(&root)
            .bearer_auth(&key)
            .json(&json!({"items":items}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400);
    }
    let empty = client
        .post(&root)
        .bearer_auth(&key)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(empty.status(), 200);
}

#[tokio::test]
async fn append_conversation_returns_saved_items_and_distinguishes_errors() {
    let (address, _store, key, _calls, directory) = setup().await;
    let client = reqwest::Client::new();
    let root = format!("http://{address}/v1/conversations");
    let conversation: Value = client
        .post(&root)
        .bearer_auth(&key)
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let url = format!("{root}/{}/items", conversation["id"].as_str().unwrap());
    let item = json!({"type":"message","role":"user","content":"hello"});
    let append = |url: &str, items: Value| {
        client
            .post(url)
            .bearer_auth(&key)
            .json(&json!({"items": items}))
    };
    let appended: Value = append(&url, json!([item]))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        appended["data"][0]["id"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
    );
    assert_eq!(
        append(&url, json!([item, null]))
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    assert_eq!(
        append(&format!("{root}/conv_missing/items"), json!([item]))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );

    let pool = sqlx::SqlitePool::connect(&format!(
        "sqlite://{}",
        directory.path().join("history.db").display()
    ))
    .await
    .unwrap();
    sqlx::query("CREATE TRIGGER fail_append BEFORE INSERT ON conversation_items WHEN NEW.position = 2 BEGIN SELECT RAISE(ABORT, 'internal test error'); END")
        .execute(&pool).await.unwrap();
    let failed = append(&url, json!([item, item])).send().await.unwrap();
    assert_eq!(failed.status(), 500);
    let body: Value = failed.json().await.unwrap();
    assert_eq!(body["error"]["message"], "conversation state unavailable");
    let listed: Value = client
        .get(&url)
        .bearer_auth(&key)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listed["data"], appended["data"]);
}

#[tokio::test]
async fn duplicate_conversation_item_ids_paginate_uniquely_and_delete_only_one_row() {
    let (address, _store, key, _calls, _directory) = setup().await;
    let client = reqwest::Client::new();
    let items = vec![
        json!({"id":"duplicate","type":"message","role":"user","content":"first"}),
        json!({"id":"duplicate","type":"message","role":"user","content":"second"}),
    ];
    let created = client
        .post(format!("http://{address}/v1/conversations"))
        .bearer_auth(&key)
        .json(&json!({"items": items}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 200, "{}", created.text().await.unwrap());
    let conversation: Value = created.json().await.unwrap();
    let id = conversation["id"].as_str().unwrap();
    let url = format!("http://{address}/v1/conversations/{id}/items");
    let mut public_ids = std::collections::HashSet::new();
    for (order, expected) in [
        ("asc", vec!["first".to_string(), "second".to_string()]),
        ("desc", vec!["second".to_string(), "first".to_string()]),
    ] {
        let mut after: Option<String> = None;
        let mut contents: Vec<String> = Vec::new();
        let mut ids: Vec<String> = Vec::new();
        for _ in 0..2 {
            let mut request = client
                .get(&url)
                .bearer_auth(&key)
                .query(&[("order", order), ("limit", "1")]);
            if let Some(after) = &after {
                request = request.query(&[("after", after)]);
            }
            let page: Value = request.send().await.unwrap().json().await.unwrap();
            let data = page["data"].as_array().unwrap();
            assert_eq!(data.len(), 1, "{order}");
            let item_id = data[0]["id"].as_str().unwrap();
            assert_ne!(item_id, "duplicate", "{order} public id must be unique");
            assert_eq!(page["first_id"], data[0]["id"], "{order}");
            assert_eq!(page["last_id"], data[0]["id"], "{order}");
            contents.push(data[0]["content"].as_str().unwrap().to_string());
            ids.push(item_id.to_string());
            public_ids.insert(item_id.to_string());
            if ids.len() == 1 {
                assert_eq!(page["has_more"], true, "{order}");
                after = Some(item_id.to_string());
            } else {
                assert_eq!(page["has_more"], false, "{order}");
            }
        }
        assert_eq!(contents, expected, "{order}");
        assert_ne!(ids[0], ids[1], "{order}");
    }
    assert_eq!(public_ids.len(), 2);

    let ambiguous_page = client
        .get(&url)
        .bearer_auth(&key)
        .query(&[("after", "duplicate")])
        .send()
        .await
        .unwrap();
    assert_eq!(ambiguous_page.status(), 400);
    let ambiguous_delete = client
        .delete(format!("{url}/duplicate"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(ambiguous_delete.status(), 400);
    let all: Value = client
        .get(&url)
        .bearer_auth(&key)
        .query(&[("order", "asc"), ("limit", "10")])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(all["data"].as_array().unwrap().len(), 2);

    let target = all["data"][0].clone();
    let target_id = target["id"].as_str().unwrap();
    let survivor_id = all["data"][1]["id"].as_str().unwrap().to_string();
    let removed: Value = client
        .delete(format!("{url}/{target_id}"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(removed["id"], target["id"]);
    assert_eq!(removed["content"], "first");
    let remaining: Value = client
        .get(&url)
        .bearer_auth(&key)
        .query(&[("order", "asc")])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let remaining = remaining["data"].as_array().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0]["content"], "second");
    // A cursor saved before the deletion must keep resolving instead of
    // turning into a 400 (#555), in both orders.
    for order in ["asc", "desc"] {
        let paged: Value = client
            .get(&url)
            .bearer_auth(&key)
            .query(&[("order", order), ("after", survivor_id.as_str())])
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(paged["data"], json!([]), "{order} after the survivor");
        assert_eq!(paged["has_more"], false, "{order}");
    }
    // The survivor may now answer under its raw stored id; that id must also
    // delete cleanly.
    let raw_id = remaining[0]["id"].as_str().unwrap();
    let removed_survivor: Value = client
        .delete(format!("{url}/{raw_id}"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(removed_survivor["content"], "second");
}

#[tokio::test]
async fn deleting_a_duplicate_keeps_cursors_when_another_row_uses_a_suffixed_id() {
    // dup, dup_3, dup: the middle row's explicit id collides with the
    // disambiguated namespace of the duplicated id, so the third row's
    // pre-delete cursor carries an extra suffix. A cursor saved before the
    // delete must keep resolving after the first row goes away (#555, PR
    // review: explicit ids must not share a namespace with disambiguated
    // ones).
    let (address, _store, key, _calls, _directory) = setup().await;
    let client = reqwest::Client::new();
    let items = vec![
        json!({"id":"dup","type":"message","role":"user","content":"first"}),
        json!({"id":"dup_3","type":"message","role":"user","content":"second"}),
        json!({"id":"dup","type":"message","role":"user","content":"third"}),
    ];
    let created = client
        .post(format!("http://{address}/v1/conversations"))
        .bearer_auth(&key)
        .json(&json!({"items": items}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 200, "{}", created.text().await.unwrap());
    let conversation: Value = created.json().await.unwrap();
    let id = conversation["id"].as_str().unwrap();
    let url = format!("http://{address}/v1/conversations/{id}/items");
    let all: Value = client
        .get(&url)
        .bearer_auth(&key)
        .query(&[("order", "asc"), ("limit", "10")])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let data = all["data"].as_array().unwrap();
    assert_eq!(data.len(), 3);
    let third_id = data[2]["id"].as_str().unwrap().to_string();
    let removed: Value = client
        .delete(format!("{url}/{}", data[0]["id"].as_str().unwrap()))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(removed["content"], "first");
    // The survivors now answer under their raw ids.
    let remaining: Value = client
        .get(&url)
        .bearer_auth(&key)
        .query(&[("order", "asc")])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let remaining = remaining["data"].as_array().unwrap();
    assert_eq!(remaining.len(), 2);
    assert_eq!(remaining[0]["content"], "second");
    assert_eq!(remaining[1]["content"], "third");
    // The cursor saved for the third row before the delete must still
    // resolve in both orders (#555).
    for (order, expected) in [("asc", json!([])), ("desc", json!([remaining[0].clone()]))] {
        let paged: Value = client
            .get(&url)
            .bearer_auth(&key)
            .query(&[("order", order), ("after", third_id.as_str())])
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(paged["data"], expected, "{order} after the third row");
        assert_eq!(paged["has_more"], false, "{order}");
    }
}
