use axum::{Router, response::IntoResponse, routing::any};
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

type Hits = Arc<Mutex<Vec<(String, Value)>>>;

async fn upstream(channel: &'static str, task_id: &'static str) -> (SocketAddr, Hits) {
    let hits = Hits::default();
    let recorded = hits.clone();
    let address = serve(Router::new().fallback(any(move |request: axum::extract::Request| {
        let hits = recorded.clone();
        async move {
            assert_eq!(request.headers()["authorization"], "Bearer task-key");
            let path = request.uri().path().to_owned();
            assert!(request.uri().query().is_none(), "task id must not inject a query");
            let bytes = axum::body::to_bytes(request.into_body(), 1024 * 1024).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            hits.lock().unwrap().push((path.clone(), body.clone()));
            if path.ends_with("/videos") {
                return axum::Json(json!({"id":task_id,"status":"queued","channel":channel})).into_response();
            }
            if path.ends_with("/submit/music") {
                return axum::Json(json!({"code":"success","data":task_id})).into_response();
            }
            if path.ends_with("/suno/fetch") {
                assert_eq!(body["ids"], json!([task_id]));
                return axum::Json(json!({"data":[{"task_id":task_id,"status":"SUCCESS","data":[{"id":task_id,"audio_url":"https://media.example/clip"}]}]})).into_response();
            }
            axum::Json(json!({"id":task_id,"status":"completed","channel":channel,"data":[{"id":task_id}]})).into_response()
        }
    }))).await;
    (address, hits)
}

struct Gateway {
    _directory: tempfile::TempDir,
    store: Store,
    pool: sqlx::SqlitePool,
    state: AppState,
    url: String,
    client: reqwest::Client,
    key: String,
    other: String,
}

impl Gateway {
    async fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tasks.db");
        let store = Store::connect(&path).await.unwrap();
        let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", path.display()))
            .await
            .unwrap();
        let key = Self::key(&store).await;
        let other = Self::key(&store).await;
        let state = AppState::for_testing(store.clone()).await;
        let address = serve(app(state.clone())).await;
        Self {
            _directory: directory,
            store,
            pool,
            state,
            url: format!("http://{address}"),
            client: reqwest::Client::new(),
            key,
            other,
        }
    }

    async fn key(store: &Store) -> String {
        store
            .create_client_key(UpsertClientKey {
                name: "tasks".into(),
                models: vec!["*".into()],
                token_limit: 0,
                max_amount_micros: 0,
                rpm: 0,
                tpm: 0,
                expires_at: None,
                secret: None,
            })
            .await
            .unwrap()
            .plaintext
    }

    async fn provider(&self, upstream: SocketAddr, model: &str) -> i64 {
        let provider = self
            .store
            .create_provider(
                NewProvider {
                    name: model.into(),
                    protocol: ProviderProtocol::OpenAI,
                    endpoint: format!("http://{upstream}/v1"),
                    models: vec![model.into()],
                    plugin_id: None,
                    mode: "single".into(),
                    rewrite: Default::default(),
                },
                "task-key",
                &[],
                &KeyStore::testing(),
            )
            .await
            .unwrap();
        self.store
            .create_route(NewRoute {
                slug: model.into(),
                name: model.into(),
                description: String::new(),
                patterns: vec![model.into()],
                provider_id: provider.id,
                model: model.into(),
                is_default: false,
                list_members: false,
                candidates: vec![(provider.id, model.into())],
                rewrite: Default::default(),
            })
            .await
            .unwrap();
        self.state.snapshots.refresh(&self.store).await.unwrap();
        provider.id
    }

    async fn submit(&self, path: &str, model: &str) -> Value {
        let response = self
            .client
            .post(format!("{}{path}", self.url))
            .bearer_auth(&self.key)
            .json(&json!({"model":model,"prompt":"a task"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        response.json().await.unwrap()
    }

    async fn poll(&self, id: &str, key: &str) -> reqwest::Response {
        self.client
            .get(format!("{}/v1/videos/{id}", self.url))
            .bearer_auth(key)
            .send()
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn colliding_upstream_ids_are_distinct_and_poll_their_original_channels() {
    let gateway = Gateway::new().await;
    let (first, first_hits) = upstream("first", "task-1").await;
    let (second, second_hits) = upstream("second", "task-1").await;
    gateway.provider(first, "video-a").await;
    gateway.provider(second, "video-b").await;
    let a = gateway.submit("/v1/videos", "video-a").await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let b = gateway.submit("/v1/videos", "video-b").await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(a, b, "independent upstream task counters must never alias");
    for (id, channel) in [(&a, "first"), (&b, "second")] {
        let response = gateway.poll(id, &gateway.key).await;
        assert_eq!(response.status(), 200);
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["id"], *id);
        assert_eq!(
            body["data"][0]["id"], "task-1",
            "video media IDs are not task identities"
        );
        assert_eq!(body["channel"], channel);
        assert_eq!(gateway.poll(id, &gateway.other).await.status(), 404);
    }
    for hits in [first_hits, second_hits] {
        assert_eq!(
            hits.lock()
                .unwrap()
                .iter()
                .map(|hit| hit.0.as_str())
                .collect::<Vec<_>>(),
            vec!["/v1/videos", "/v1/videos/task-1"]
        );
    }
}

#[tokio::test]
async fn task_poll_keeps_the_endpoint_snapshot_after_address_edits() {
    let gateway = Gateway::new().await;
    let (original, original_hits) = upstream("original", "task-1").await;
    let (edited, edited_hits) = upstream("edited", "task-1").await;
    let provider = gateway.provider(original, "video-a").await;
    let id = gateway.submit("/v1/videos", "video-a").await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    gateway
        .store
        .sync_provider_endpoints(provider, &[format!("http://{edited}/v1")])
        .await
        .unwrap();
    gateway
        .state
        .snapshots
        .refresh(&gateway.store)
        .await
        .unwrap();
    let response = gateway.poll(&id, &gateway.key).await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap()["channel"],
        "original"
    );
    assert_eq!(original_hits.lock().unwrap()[1].0, "/v1/videos/task-1");
    assert!(edited_hits.lock().unwrap().is_empty());
}

#[tokio::test]
async fn suno_batch_maps_only_task_ids_and_checks_kind_owner_and_channel() {
    let gateway = Gateway::new().await;
    let (suno, hits) = upstream("suno", "task-1").await;
    let (video, _) = upstream("video", "task-1").await;
    gateway.provider(suno, "suno_music").await;
    gateway.provider(video, "video-a").await;
    let song = gateway.submit("/suno/submit/music", "suno_music").await["data"]
        .as_str()
        .unwrap()
        .to_owned();
    let video = gateway.submit("/v1/videos", "video-a").await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let response = gateway
        .client
        .post(format!("{}/suno/submit/music", gateway.url))
        .bearer_auth(&gateway.other)
        .json(&json!({"prompt":"another owner's task"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let foreign = response.json::<Value>().await.unwrap()["data"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(song, foreign);
    let response = gateway
        .client
        .post(format!("{}/suno/fetch", gateway.url))
        .bearer_auth(&gateway.key)
        .json(&json!({"ids":[song]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["data"][0]["task_id"], song);
    assert_eq!(
        body["data"][0]["data"][0]["id"], "task-1",
        "media clip IDs are not task IDs"
    );
    for (key, ids, status) in [
        (&gateway.other, json!([song]), 404),
        (&gateway.key, json!([song, "missing"]), 404),
        (&gateway.key, json!([song, foreign]), 404),
        (&gateway.key, json!([video]), 404),
    ] {
        let response = gateway
            .client
            .post(format!("{}/suno/fetch", gateway.url))
            .bearer_auth(key)
            .json(&json!({"ids":ids}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), status);
    }
    sqlx::query("INSERT INTO auxiliary_tasks (task_id, client_key_id, provider_id, provider_key_id, kind, model, created_at) SELECT 'other-channel', client_key_id, provider_id, NULL, kind, model, created_at FROM auxiliary_tasks WHERE task_id = ?")
        .bind(&song).execute(&gateway.pool).await.unwrap();
    let response = gateway
        .client
        .post(format!("{}/suno/fetch", gateway.url))
        .bearer_auth(&gateway.key)
        .json(&json!({"ids":[song,"other-channel"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    assert_eq!(
        hits.lock().unwrap().len(),
        3,
        "denied batches never reach upstream"
    );
}

#[tokio::test]
async fn legacy_task_without_upstream_identity_still_polls() {
    let gateway = Gateway::new().await;
    let (address, hits) = upstream("legacy", "task-1").await;
    let provider = gateway.provider(address, "video-a").await;
    let owner = gateway
        .store
        .authenticate_client(&gateway.key)
        .await
        .unwrap()
        .unwrap();
    let key_id: i64 = sqlx::query_scalar("SELECT id FROM provider_keys WHERE provider_id = ?")
        .bind(provider)
        .fetch_one(&gateway.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO auxiliary_tasks (task_id, client_key_id, provider_id, provider_key_id, kind, model, created_at) VALUES ('task-1', ?, ?, ?, 'video', 'video-a', '2026-12-01T00:00:00Z')")
        .bind(owner.id).bind(provider).bind(key_id).execute(&gateway.pool).await.unwrap();
    let response = gateway.poll("task-1", &gateway.key).await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.json::<Value>().await.unwrap()["id"], "task-1");
    assert_eq!(hits.lock().unwrap()[0].0, "/v1/videos/task-1");
}

#[tokio::test]
async fn reserved_upstream_task_ids_remain_one_encoded_path_segment() {
    let gateway = Gateway::new().await;
    let (address, hits) = upstream("encoded", "../admin?x=1#fragment/%2e%2e\\other").await;
    gateway.provider(address, "video-a").await;
    let id = gateway.submit("/v1/videos", "video-a").await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let response = gateway.poll(&id, &gateway.key).await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.json::<Value>().await.unwrap()["id"], id);
    assert_eq!(
        hits.lock().unwrap()[1].0,
        "/v1/videos/..%2Fadmin%3Fx=1%23fragment%2F%252e%252e%5Cother"
    );
}

#[tokio::test]
async fn task_binding_write_failure_is_not_a_successful_submit() {
    let gateway = Gateway::new().await;
    let (address, hits) = upstream("write-failure", "task-1").await;
    gateway.provider(address, "video-a").await;
    sqlx::query("CREATE TRIGGER reject_task BEFORE INSERT ON auxiliary_tasks BEGIN SELECT RAISE(FAIL, 'task binding unavailable'); END").execute(&gateway.pool).await.unwrap();
    let response = gateway
        .client
        .post(format!("{}/v1/videos", gateway.url))
        .bearer_auth(&gateway.key)
        .json(&json!({"model":"video-a"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 500);
    assert!(
        response
            .text()
            .await
            .unwrap()
            .contains("upstream task may already exist")
    );
    assert_eq!(
        hits.lock().unwrap().len(),
        1,
        "must not retry a created upstream task"
    );
    let row = gateway.store.requests().await.unwrap().remove(0);
    assert_eq!(row.status, "failed");
    let attempts = gateway.store.attempts(&row.id).await.unwrap();
    assert_eq!(attempts[0].status, "failed");
    assert!(attempts[0].error.as_deref().unwrap().contains("binding"));
}

#[tokio::test]
async fn invalid_async_task_identifier_charges_usage_but_records_failure() {
    let gateway = Gateway::new().await;
    let address = serve(Router::new().fallback(any(|| async {
        axum::Json(json!({"id":"..", "usage":{"prompt_tokens":14,"completion_tokens":7}}))
    })))
    .await;
    gateway.provider(address, "video-a").await;
    let response = gateway
        .client
        .post(format!("{}/v1/videos", gateway.url))
        .bearer_auth(&gateway.key)
        .json(&json!({"model":"video-a"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 502);
    let row = gateway.store.requests().await.unwrap().remove(0);
    assert_eq!(row.status, "failed");
    assert_eq!((row.input_tokens, row.output_tokens), (14, 7));
    assert_eq!(gateway.store.attempts(&row.id).await.unwrap().len(), 1);
}

#[tokio::test]
async fn suno_batch_maps_multiple_source_ids_without_touching_clips() {
    let gateway = Gateway::new().await;
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = calls.clone();
    let address = serve(
        Router::new().fallback(any(move |request: axum::extract::Request| {
            let count = count.clone();
            async move {
                if request.uri().path() == "/suno/submit/music" {
                    let id = if count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                        "task-1"
                    } else {
                        "task-2"
                    };
                    return axum::Json(json!({"data": {"task_id":id}}));
                }
                assert_eq!(request.uri().path(), "/suno/fetch");
                let bytes = axum::body::to_bytes(request.into_body(), 1024)
                    .await
                    .unwrap();
                let body: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(body["ids"], json!(["task-2", "task-1"]));
                axum::Json(json!({"data":[
                    {"task_id":"task-1","data":[{"id":"task-1"}]},
                    {"task_id":"task-2","data":[{"id":"task-2"}]}
                ]}))
            }
        })),
    )
    .await;
    gateway.provider(address, "suno_music").await;
    let first = gateway.submit("/suno/submit/music", "suno_music").await["data"]["task_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let second = gateway.submit("/suno/submit/music", "suno_music").await["data"]["task_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let response = gateway
        .client
        .post(format!("{}/suno/fetch", gateway.url))
        .bearer_auth(&gateway.key)
        .json(&json!({"ids":[second, first]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["data"][0]["task_id"], first);
    assert_eq!(body["data"][1]["task_id"], second);
    assert_eq!(body["data"][0]["data"][0]["id"], "task-1");
    assert_eq!(body["data"][1]["data"][0]["id"], "task-2");
}

#[tokio::test]
async fn suno_tasks_from_different_endpoint_snapshots_cannot_share_a_batch() {
    let gateway = Gateway::new().await;
    let (original, original_hits) = upstream("original", "task-1").await;
    let (edited, edited_hits) = upstream("edited", "task-1").await;
    let provider = gateway.provider(original, "suno_music").await;
    let first = gateway.submit("/suno/submit/music", "suno_music").await["data"]
        .as_str()
        .unwrap()
        .to_owned();
    gateway
        .store
        .sync_provider_endpoints(provider, &[format!("http://{edited}/v1")])
        .await
        .unwrap();
    gateway
        .state
        .snapshots
        .refresh(&gateway.store)
        .await
        .unwrap();
    let second = gateway.submit("/suno/submit/music", "suno_music").await["data"]
        .as_str()
        .unwrap()
        .to_owned();
    let response = gateway
        .client
        .post(format!("{}/suno/fetch", gateway.url))
        .bearer_auth(&gateway.key)
        .json(&json!({"ids":[first, second]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    assert_eq!(original_hits.lock().unwrap().len(), 1);
    assert_eq!(edited_hits.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn dot_segment_upstream_ids_are_rejected_without_retrying_submission() {
    for task_id in [".", ".."] {
        let gateway = Gateway::new().await;
        let (address, hits) = upstream("invalid", task_id).await;
        gateway.provider(address, "video-a").await;
        let response = gateway
            .client
            .post(format!("{}/v1/videos", gateway.url))
            .bearer_auth(&gateway.key)
            .json(&json!({"model":"video-a"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 502);
        assert!(
            response
                .text()
                .await
                .unwrap()
                .contains("upstream task may already exist")
        );
        assert_eq!(hits.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn deleted_submitting_key_never_rebinds_a_task_to_another_key() {
    let gateway = Gateway::new().await;
    let (address, hits) = upstream("deleted-key", "task-1").await;
    let provider = gateway.provider(address, "video-a").await;
    let id = gateway.submit("/v1/videos", "video-a").await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    sqlx::query("DELETE FROM provider_keys WHERE provider_id = ?")
        .bind(provider)
        .execute(&gateway.pool)
        .await
        .unwrap();
    gateway
        .store
        .add_provider_key(provider, "another-key", None, None, &KeyStore::testing())
        .await
        .unwrap();
    let response = gateway.poll(&id, &gateway.key).await;
    assert_eq!(response.status(), 503);
    assert_eq!(hits.lock().unwrap().len(), 1);
}
