//! Observability durability: WAL journaling + attempts/requests indexes keep
//! console reads from starving inference writes, attempt/route write failures
//! never discard a successful upstream reply, and `body_retention_days`
//! actually prunes request history (attempts and bodies cascade).
use axum::{Router, routing::post};
use sepia_gateway::{
    KeyStore, NewProvider, NewRoute, ProviderProtocol, Store, UpsertClientKey,
    observability::{AuditFilters, RequestFilters},
    server::{AppState, app},
};
use serde_json::{Value, json};
use sqlx::{Row, sqlite::SqlitePool};
use std::net::SocketAddr;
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

fn chat_reply() -> Value {
    json!({"id":"chat_1","model":"upstream-model","choices":[{"index":0,"message":{"role":"assistant","content":"recovered"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":1}})
}

// `Store::pool` is crate-private, so tests open their own connection to the
// same WAL file (readers and writers coexist without blocking each other).
async fn external_pool(directory: &std::path::Path, db: &str) -> SqlitePool {
    SqlitePool::connect(&format!("sqlite://{}", directory.join(db).display()))
        .await
        .unwrap()
}

// Keep the TempDir alive in the caller while pooled connections use the files.
async fn seeded(db: &str, upstream: SocketAddr) -> (Store, String, tempfile::TempDir) {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join(db)).await.unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "relay".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}"),
                models: vec!["upstream-model".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "upstream-secret",
            &[],
            &keys,
        )
        .await
        .unwrap();
    store
        .create_route(NewRoute {
            slug: "chat".into(),
            name: "chat".into(),
            description: String::new(),
            patterns: vec!["chat".into()],
            provider_id: provider.id,
            model: "upstream-model".into(),
            is_default: true,
            list_members: true,
            candidates: vec![(provider.id, "upstream-model".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let key = store
        .create_client_key(UpsertClientKey {
            name: "test".into(),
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
        .plaintext;
    (store, key, directory)
}

async fn chat(address: SocketAddr, key: &str) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("http://{address}/v1/chat/completions"))
        .bearer_auth(key)
        .json(&json!({"model":"chat","messages":[{"role":"user","content":"Hello"}]}))
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn store_uses_wal_and_observability_indexes() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("wal.db"))
        .await
        .unwrap();
    let pool = external_pool(directory.path(), "wal.db").await;
    let journal: String = sqlx::query("PRAGMA journal_mode")
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
    assert_eq!(journal, "wal");
    let indexes: Vec<String> = sqlx::query(
        "SELECT name FROM sqlite_master WHERE type = 'index' AND name IN ('attempts_request', 'requests_window')",
    )
    .fetch_all(&pool)
    .await
    .unwrap()
    .into_iter()
    .map(|row| row.get(0))
    .collect();
    assert_eq!(indexes.len(), 2, "{indexes:?}");
    drop(store);
}

#[tokio::test]
async fn deleting_a_client_key_uses_the_audit_index_and_detaches_the_row() {
    use sqlx::{ConnectOptions, sqlite::SqliteConnectOptions};

    let mut db = SqliteConnectOptions::new()
        .in_memory(true)
        .foreign_keys(true)
        .connect()
        .await
        .unwrap();
    sepia_gateway::MIGRATIONS.run(&mut db).await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO client_keys (id, token_hash, name, models, token_limit, max_amount_micros, rpm, tpm)
         VALUES (1, '', 'test', '[]', 0, 0, 0, 0);
         INSERT INTO mcp_audit (client_key_id, key_name, tool, ok, created_at)
         VALUES (1, 'test', 'list', 1, CURRENT_TIMESTAMP);",
    )
    .execute(&mut db)
    .await
    .unwrap();

    let plan: Vec<String> = sqlx::query("EXPLAIN QUERY PLAN DELETE FROM client_keys WHERE id = ?")
        .bind(1)
        .fetch_all(&mut db)
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.get("detail"))
        .collect();
    assert!(
        !plan.iter().any(|s| s.contains("SCAN mcp_audit")),
        "{plan:?}"
    );
    assert!(
        plan.iter().any(|s| s.contains("mcp_audit_client_key")),
        "{plan:?}"
    );

    sqlx::query("DELETE FROM client_keys WHERE id = ?")
        .bind(1)
        .execute(&mut db)
        .await
        .unwrap();
    let key_id: Option<i64> = sqlx::query_scalar("SELECT client_key_id FROM mcp_audit")
        .fetch_one(&mut db)
        .await
        .unwrap();
    assert_eq!(key_id, None);
}

#[tokio::test]
async fn sqlite_search_finds_original_unicode_and_preserves_literal_patterns() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("search.db"))
        .await
        .unwrap();
    let pool = external_pool(directory.path(), "search.db").await;
    for (i, name) in ["ÉCHO", "écho", "Ascii中文", "É!%_", "É!xy"]
        .into_iter()
        .enumerate()
    {
        sqlx::query(
            "INSERT INTO requests (id, protocol, model, status, created_at)
             VALUES (?, 'openai', ?, 'success', '2026-01-01T00:00:00Z')",
        )
        .bind(i.to_string())
        .bind(name)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO mcp_audit (key_name, tool, ok, created_at)
             VALUES ('test', ?, 1, '2026-01-01T00:00:00Z')",
        )
        .bind(name)
        .execute(&pool)
        .await
        .unwrap();
    }

    for (term, count) in [
        ("écho", 1),
        ("aSCII", 1),
        ("中文", 1),
        ("!", 2),
        ("%", 1),
        ("_", 1),
        ("ÉCHO", 2), // The original spelling and the existing lowercase match.
        ("É!%_", 1), // The literal branch must exclude É!xy.
    ] {
        let requests = store
            .requests_page(
                1,
                10,
                RequestFilters {
                    search: Some(term),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let audit = store
            .mcp_audit_page(
                1,
                10,
                AuditFilters {
                    search: Some(term),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            (requests.items.len(), audit.items.len()),
            (count, count),
            "request and audit matches for {term:?}"
        );
    }
}

#[tokio::test]
async fn attempt_write_failure_never_discards_a_successful_reply() {
    let upstream = serve(Router::new().fallback(post(|| async { axum::Json(chat_reply()) }))).await;
    let (store, key, directory) = seeded("attempt-loss.db", upstream).await;
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    // Break only the attempt table: the request row, route attribution and
    // quota settlement still work, so the successful reply must survive.
    let pool = external_pool(directory.path(), "attempt-loss.db").await;
    sqlx::query("DROP TABLE attempts")
        .execute(&pool)
        .await
        .unwrap();
    let response = chat(address, &key).await;
    assert_eq!(response.status(), 200);
    let value: Value = response.json().await.unwrap();
    assert_eq!(value["choices"][0]["message"]["content"], "recovered");
    // The console list itself joins the attempt table, so read the request
    // row directly: it must carry the real success outcome and tokens.
    let row = sqlx::query("SELECT status, input_tokens, output_tokens FROM requests")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(row.get::<String, _>("status"), "success");
    assert_eq!(row.get::<i64, _>("input_tokens"), 2);
    assert_eq!(row.get::<i64, _>("output_tokens"), 1);
}

async fn seed_retention_rows(store: &Store, pool: &SqlitePool, endpoint: &str) -> (String, String) {
    let keys = KeyStore::testing();
    store
        .create_provider(
            NewProvider {
                name: "relay".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: endpoint.into(),
                models: vec!["m".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "secret",
            &[],
            &keys,
        )
        .await
        .unwrap();
    let key = store
        .create_client_key(UpsertClientKey {
            name: "test".into(),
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
    let old = store
        .begin_request(key.id, ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store
        .finish_request(&old, "success", 1, 1, 1)
        .await
        .unwrap();
    let fresh = store
        .begin_request(key.id, ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    sqlx::query("UPDATE requests SET created_at = ? WHERE id = ?")
        .bind((chrono::Utc::now() - chrono::Duration::days(40)).to_rfc3339())
        .bind(&old)
        .execute(pool)
        .await
        .unwrap();
    (old, fresh)
}

#[tokio::test]
async fn retention_skips_in_flight_realtime_sessions_until_completion() {
    use sepia_gateway::observability::{RealtimeCounters, RealtimeEvent};

    let db = "retention-realtime.db";
    let (store, _, directory) = seeded(db, ([127, 0, 0, 1], 8080).into()).await;
    let pool = external_pool(directory.path(), db).await;
    let (client_id, provider_id): (i64, i64) =
        sqlx::query_as("SELECT client_keys.id, providers.id FROM client_keys CROSS JOIN providers")
            .fetch_one(&pool)
            .await
            .unwrap();
    let request = store
        .begin_request(client_id, ProviderProtocol::OpenAI, "upstream-model")
        .await
        .unwrap();
    sqlx::query("UPDATE requests SET created_at = ? WHERE id = ?")
        .bind((chrono::Utc::now() - chrono::Duration::days(2)).to_rfc3339())
        .bind(&request)
        .execute(&pool)
        .await
        .unwrap();
    let session = "active";
    store
        .begin_realtime_session(
            session,
            &request,
            "websocket",
            "openai",
            "upstream-model",
            provider_id,
        )
        .await
        .unwrap();
    store.open_realtime_session(session).await.unwrap();
    let frame = |sequence| RealtimeEvent {
        session_id: session,
        sequence,
        direction: "client_to_upstream",
        frame_type: "text",
        event_type: None,
        byte_count: 2,
        payload_preview: None,
    };
    let counts = || async {
        sqlx::query_as::<_, (i64, i64, i64)>(
            "SELECT (SELECT COUNT(*) FROM requests), (SELECT COUNT(*) FROM realtime_sessions), (SELECT COUNT(*) FROM realtime_events)",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    store.record_realtime_event(frame(1)).await.unwrap();
    assert_eq!(counts().await, (1, 1, 1));
    let deleted = store.prune_requests(1).await.unwrap();
    assert_eq!(counts().await, (1, 1, 1));
    assert_eq!(deleted, 0);
    store.record_realtime_event(frame(2)).await.unwrap();
    store
        .finish_request(&request, "routing", 0, 0, 0)
        .await
        .unwrap();
    assert_eq!(store.prune_requests(1).await.unwrap(), 0);
    assert_eq!(counts().await, (1, 1, 2));

    store
        .finish_realtime_session(
            session,
            "closed",
            "normal",
            RealtimeCounters {
                client_to_upstream_frames: 2,
                upstream_to_client_frames: 0,
                client_to_upstream_bytes: 4,
                upstream_to_client_bytes: 0,
            },
        )
        .await
        .unwrap();
    store
        .finish_request(&request, "success", 0, 0, 1)
        .await
        .unwrap();
    assert_eq!(store.prune_requests(1).await.unwrap(), 0);
    assert_eq!(counts().await, (1, 1, 2));
    sqlx::query("UPDATE realtime_sessions SET ended_at = ? WHERE id = ?")
        .bind((chrono::Utc::now() - chrono::Duration::days(2)).to_rfc3339())
        .bind(session)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(store.prune_requests(1).await.unwrap(), 1);
    assert_eq!(counts().await, (0, 0, 0));
}

#[tokio::test]
async fn realtime_retention_prunes_expired_sessions_and_cascades_events() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("realtime-retention.db"))
        .await
        .unwrap();
    let pool = external_pool(directory.path(), "realtime-retention.db").await;
    let now = chrono::Utc::now();
    let old_created = (now - chrono::Duration::days(40)).to_rfc3339();
    let expired_ended = (now - chrono::Duration::days(31)).to_rfc3339();
    let recent_ended = (now - chrono::Duration::days(1)).to_rfc3339();
    sqlx::query(
        "INSERT INTO requests (id, protocol, model, status, created_at) VALUES
         ('expired-request', 'openai', 'm', 'success', ?),
         ('recent-request', 'openai', 'm', 'success', ?),
         ('active-request', 'openai', 'm', 'success', ?)",
    )
    .bind(&old_created)
    .bind(&old_created)
    .bind(&old_created)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO realtime_sessions
            (id, request_id, transport, protocol, model, status, started_at, ended_at)
         VALUES
            ('expired-session', 'expired-request', 'websocket', 'generic', 'm', 'success', ?, ?),
            ('recent-session', 'recent-request', 'websocket', 'generic', 'm', 'success', ?, ?),
            ('active-session', 'active-request', 'websocket', 'generic', 'm', 'open', ?, NULL)",
    )
    .bind(&old_created)
    .bind(&expired_ended)
    .bind(&old_created)
    .bind(&recent_ended)
    .bind(&old_created)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO realtime_events
            (session_id, sequence, direction, frame_type, payload_preview, created_at)
         VALUES
            ('expired-session', 1, 'client_to_upstream', 'text', 'expired preview', ?),
            ('recent-session', 1, 'client_to_upstream', 'text', 'recent preview', ?),
            ('active-session', 1, 'client_to_upstream', 'text', 'active preview', ?)",
    )
    .bind(&expired_ended)
    .bind(&recent_ended)
    .bind(&old_created)
    .execute(&pool)
    .await
    .unwrap();
    let counts = || async {
        sqlx::query_as::<_, (i64, i64, i64)>(
            "SELECT (SELECT COUNT(*) FROM requests),
                    (SELECT COUNT(*) FROM realtime_sessions),
                    (SELECT COUNT(*) FROM realtime_events)",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    let events = sepia_gateway::events::Events::new();

    store
        .set_setting("body_retention_days", &json!(0))
        .await
        .unwrap();
    assert_eq!(store.enforce_retention(&events).await.unwrap(), 0);
    assert_eq!(counts().await, (3, 3, 3));

    store
        .set_setting("body_retention_days", &json!(30))
        .await
        .unwrap();
    assert_eq!(store.enforce_retention(&events).await.unwrap(), 2);
    assert_eq!(counts().await, (2, 2, 2));
    let remaining: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT id, ended_at FROM realtime_sessions ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        remaining,
        vec![
            ("active-session".into(), None),
            ("recent-session".into(), Some(recent_ended)),
        ]
    );
    let previews: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT session_id, payload_preview FROM realtime_events ORDER BY session_id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        previews,
        vec![
            ("active-session".into(), Some("active preview".into())),
            ("recent-session".into(), Some("recent preview".into())),
        ]
    );
}

#[tokio::test]
async fn retention_keeps_the_rolled_hour_of_an_in_flight_request() {
    let directory = tempfile::tempdir().unwrap();
    let db = "retention-mixed.db";
    let store = Store::connect(&directory.path().join(db)).await.unwrap();
    let pool = external_pool(directory.path(), db).await;
    seed_retention_rows(&store, &pool, "http://127.0.0.1:9").await;
    // The completed and pending requests share an already aggregated hour.
    sqlx::query("UPDATE requests SET created_at = ?")
        .bind((chrono::Utc::now() - chrono::Duration::days(2)).to_rfc3339())
        .execute(&pool)
        .await
        .unwrap();
    while store.maintain_usage_rollup_step().await.unwrap() {}
    let totals = || async {
        sqlx::query_as::<_, (i64, i64, i64)>(
            "SELECT requests, in_flight, (SELECT COUNT(*) FROM usage_hourly_dirty) FROM usage_hourly WHERE dimension = 'total'",
        )
        .fetch_optional(&pool)
        .await
        .unwrap()
    };
    assert_eq!(totals().await, Some((2, 1, 1)));
    assert_eq!(store.prune_requests(1).await.unwrap(), 1);
    // The details prune keeps the statistics (issue #34): the settled row's
    // count stays in the rollup, and the hour keeps its dirty marker until
    // the in-flight request finishes.
    assert_eq!(totals().await, Some((2, 1, 1)));
}

#[tokio::test]
async fn retention_validation_and_pruning_cascade() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("retention.db"))
        .await
        .unwrap();
    let pool = external_pool(directory.path(), "retention.db").await;
    for invalid in [json!(-1), json!(3651), json!("7"), json!(1.5)] {
        assert!(
            store
                .set_setting("body_retention_days", &invalid)
                .await
                .is_err(),
            "accepted {invalid}"
        );
    }
    store
        .set_setting("body_retention_days", &json!(0))
        .await
        .unwrap();
    let (old, fresh) = seed_retention_rows(&store, &pool, "http://127.0.0.1:9").await;
    for request_id in [&old, &fresh] {
        store
            .record_attempt(sepia_gateway::observability::NewAttempt {
                request_id,
                provider_id: Some(1),
                provider_key_id: None,
                model: "m",
                protocol: None,
                status: "success",
                error: None,
                input_tokens: 1,
                output_tokens: 1,
                latency_ms: 1,
                bytes_to_upstream: 0,
                bytes_from_upstream: 0,
            })
            .await
            .unwrap();
        store.save_request_body(request_id, "{}").await.unwrap();
    }
    // Unset/0 keeps history forever.
    let events = sepia_gateway::events::Events::new();
    assert_eq!(store.prune_requests(0).await.unwrap(), 0);
    assert_eq!(store.enforce_retention(&events).await.unwrap(), 0);
    assert_eq!(store.requests().await.unwrap().len(), 2);
    // A real window removes only the aged row, cascading attempts and bodies.
    store
        .set_setting("body_retention_days", &json!(30))
        .await
        .unwrap();
    assert_eq!(store.enforce_retention(&events).await.unwrap(), 1);
    let requests = store.requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].id, fresh);
    assert!(store.attempts(&old).await.unwrap().is_empty());
    assert!(store.request_bodies(&old).await.unwrap().is_none());
    assert_eq!(store.attempts(&fresh).await.unwrap().len(), 1);
    assert!(store.request_bodies(&fresh).await.unwrap().is_some());
}

#[tokio::test]
async fn saving_retention_setting_prunes_immediately() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("retention-api.db"))
        .await
        .unwrap();
    let pool = external_pool(directory.path(), "retention-api.db").await;
    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state)).await;
    let client = reqwest::Client::new();
    let url = |path: &str| format!("http://{address}{path}");
    let bootstrap = client
        .post(url("/api/v1/auth/bootstrap"))
        .json(&json!({"username":"admin","password":"correct horse","token":"test"}))
        .send()
        .await
        .unwrap();
    assert_eq!(bootstrap.status(), 200);
    let login = client
        .post(url("/api/v1/auth/login"))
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
    let (old, _fresh) = seed_retention_rows(&store, &pool, "http://127.0.0.1:9").await;
    let saved = client
        .post(url("/api/v1/settings"))
        .header("cookie", &cookie)
        .json(&json!({"body_retention_days":30}))
        .send()
        .await
        .unwrap();
    assert_eq!(saved.status(), 200);
    // The sweep runs in a spawned task; poll briefly for its effect.
    let mut remaining = 2;
    for _ in 0..100 {
        remaining = store.requests().await.unwrap().len();
        if remaining == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(remaining, 1);
    assert!(store.attempts(&old).await.unwrap().is_empty());
    let rejected = client
        .post(url("/api/v1/settings"))
        .header("cookie", &cookie)
        .json(&json!({"body_retention_days":-1}))
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), 400);
}

#[tokio::test]
async fn clear_requests_batches_and_keeps_concurrent_inserts_alive() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("clear-batch.db"))
        .await
        .unwrap();
    let key = store
        .create_client_key(UpsertClientKey {
            name: "clear".into(),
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
    // 250 rows span three batches (100 + 100 + 50), so the inter-batch pause
    // runs at least twice; bodies cascade with each deleted row.
    let mut ids = Vec::new();
    for _ in 0..250 {
        let id = store
            .begin_request(key.id, ProviderProtocol::OpenAI, "m")
            .await
            .unwrap();
        // The clear only removes finished rows (#424), so the seeded rows
        // are finished before the sweep can take them.
        store.finish_request(&id, "success", 1, 1, 1).await.unwrap();
        store.save_response_body(&id, "{}").await.unwrap();
        ids.push(id);
    }
    // The clear runs as a job: the DELETE only starts it and answers at
    // once, even while the batches and their pauses are still to run.
    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state)).await;
    let client = reqwest::Client::new();
    let url = |path: &str| format!("http://{address}{path}");
    let bootstrap = client
        .post(url("/api/v1/auth/bootstrap"))
        .json(&json!({"username":"admin","password":"correct horse","token":"test"}))
        .send()
        .await
        .unwrap();
    assert_eq!(bootstrap.status(), 200);
    let cookie = client
        .post(url("/api/v1/auth/login"))
        .json(&json!({"username":"admin","password":"correct horse"}))
        .send()
        .await
        .unwrap()
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    // Before any clear the job GET answers null.
    let none: Value = client
        .get(url("/api/v1/requests/clear"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(none, Value::Null);
    let started = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        client
            .delete(url("/api/v1/requests"))
            .header("cookie", &cookie)
            .send(),
    )
    .await
    .expect("the DELETE answers at once")
    .unwrap();
    assert_eq!(started.status(), 202);
    let started: Value = started.json().await.unwrap();
    assert_eq!(started["phase"], "deleting", "{started}");
    // The response body has drained, but the clear still owns its activity.
    let maintenance = store.maintenance();
    {
        let mut drain = std::pin::pin!(maintenance.enter(std::time::Duration::from_secs(1)));
        assert!(futures_util::poll!(&mut drain).is_pending());
    }
    // A second DELETE while the clear runs returns the running job.
    let again = client
        .delete(url("/api/v1/requests"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(again.status(), 202);
    let again: Value = again.json().await.unwrap();
    assert_eq!(again["started_at"], started["started_at"]);

    // Inference-style inserts while the clear runs must never starve; the
    // job's progress stays readable (the static `/requests/clear` segment
    // wins over the `/requests/{id}` route) until the job ended done. The
    // inserts stay pending — an in-flight request outlives the clear (#424).
    let mut inserted = Vec::new();
    let job = loop {
        let id = store
            .begin_request(key.id, ProviderProtocol::OpenAI, "m")
            .await
            .unwrap();
        inserted.push(id);
        let job: Value = client
            .get(url("/api/v1/requests/clear"))
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if job["phase"] == "done" {
            break job;
        }
        assert_eq!(job["phase"], "deleting", "{job}");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    };
    assert!(job["error"].is_null(), "{job}");
    maintenance
        .enter(std::time::Duration::from_secs(1))
        .await
        .unwrap();
    let remaining = store.requests().await.unwrap();
    // Every pre-existing finished row is gone; the rows inserted during the
    // clear were pending while it ran, so the clear left them all alone.
    for id in &ids {
        assert!(store.request_bodies(id).await.unwrap().is_none());
        assert!(remaining.iter().all(|record| &record.id != id));
    }
    assert!(remaining.iter().all(|record| inserted.contains(&record.id)));
    // The job counted exactly the seeded rows.
    assert_eq!(job["deleted_rows"].as_u64().unwrap(), 250);
}

#[tokio::test]
async fn clear_requests_keep_stats_keeps_the_statistics_and_the_open_hour() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("clear-keep.db"))
        .await
        .unwrap();
    let pool = external_pool(directory.path(), "clear-keep.db").await;
    let key = store
        .create_client_key(UpsertClientKey {
            name: "keep".into(),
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
    // 150 terminal rows in one closed hour two days back (two delete
    // batches) and one row in the open current hour.
    let old = (chrono::Utc::now() - chrono::Duration::days(2)).to_rfc3339();
    sqlx::query(
        "WITH RECURSIVE batch(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM batch WHERE n < 150)
         INSERT INTO requests (id, client_key_id, protocol, model, status, input_tokens, output_tokens, cost_micros, created_at)
         SELECT 'old-' || n, ?, 'openai', 'm', 'success', 10, 5, 7, ? FROM batch",
    )
    .bind(key.id)
    .bind(&old)
    .execute(&pool)
    .await
    .unwrap();
    let open = store
        .begin_request(key.id, ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store
        .finish_request(&open, "success", 1, 1, 1)
        .await
        .unwrap();
    while store.maintain_usage_rollup_step().await.unwrap() {}
    let before = store.analytics_for("all", None, None, None).await.unwrap();
    assert_eq!(before["requests"], 151);

    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state)).await;
    let client = reqwest::Client::new();
    let url = |path: &str| format!("http://{address}{path}");
    client
        .post(url("/api/v1/auth/bootstrap"))
        .json(&json!({"username":"admin","password":"correct horse","token":"test"}))
        .send()
        .await
        .unwrap();
    let cookie = client
        .post(url("/api/v1/auth/login"))
        .json(&json!({"username":"admin","password":"correct horse"}))
        .send()
        .await
        .unwrap()
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let started = client
        .delete(url("/api/v1/requests?keep_stats=1"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(started.status(), 202);
    let started: Value = started.json().await.unwrap();
    assert_eq!(started["keep_stats"], true, "{started}");
    let job = loop {
        let job: Value = client
            .get(url("/api/v1/requests/clear"))
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if job["phase"] == "done" {
            break job;
        }
        assert_eq!(job["phase"], "deleting", "{job}");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    };
    assert_eq!(job["keep_stats"], true);
    assert_eq!(job["deleted_rows"].as_u64().unwrap(), 150);
    // Only the open hour's detail survives the keep-stats clear.
    let remaining = store.requests().await.unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id, open);
    // The statistics survive: 150 rolled rows plus the open hour read raw.
    let after = store.analytics_for("all", None, None, None).await.unwrap();
    assert_eq!(after["requests"], 151, "{after}");
    assert_eq!(after["successful"], 151);
    assert_eq!(after["coverage"]["has_usage"], true);
    assert!(
        after["coverage"]["details_pruned_through"]
            .as_str()
            .is_some()
    );
    assert_eq!(
        after["coverage"]["first_request_at"],
        before["coverage"]["first_request_at"]
    );
    let usage = store
        .usage_for("all", "key", None, None, None)
        .await
        .unwrap();
    assert_eq!(usage["totals"]["requests"], 151);

    // The default clear then empties the statistics with the last detail.
    let cleared = client
        .delete(url("/api/v1/requests"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(cleared.status(), 202);
    let cleared: Value = cleared.json().await.unwrap();
    assert_eq!(cleared["keep_stats"], false, "{cleared}");
    loop {
        let job: Value = client
            .get(url("/api/v1/requests/clear"))
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if job["phase"] == "done" {
            break;
        }
        assert_eq!(job["phase"], "deleting", "{job}");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let after = store.analytics_for("all", None, None, None).await.unwrap();
    assert_eq!(after["requests"], 0, "{after}");
    assert_eq!(after["coverage"]["has_usage"], false);
    assert_eq!(after["coverage"]["details_pruned_through"], Value::Null);
}

#[tokio::test]
async fn startup_recovery_cancels_orphaned_inflight_rows_and_placeholders() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("orphan.db");
    let store = Store::connect(&path).await.unwrap();
    let key = store
        .create_client_key(UpsertClientKey {
            name: "orphan".into(),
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
    let pending = store
        .begin_request(key.id, ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    let routing = store
        .begin_request(key.id, ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store
        .finish_request(&routing, "routing", 0, 0, 0)
        .await
        .unwrap();
    store
        .begin_streaming_attempt(sepia_gateway::observability::NewAttempt {
            request_id: &routing,
            provider_id: None,
            provider_key_id: None,
            model: "m",
            protocol: None,
            status: "streaming",
            error: None,
            input_tokens: 0,
            output_tokens: 0,
            latency_ms: 12,
            bytes_to_upstream: 0,
            bytes_from_upstream: 0,
        })
        .await
        .unwrap();
    let done = store
        .begin_request(key.id, ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store
        .finish_request_with_cost(&done, "success", 1, 1, None, 5, 0, 0)
        .await
        .unwrap();
    // A fresh process opens the same database: the orphaned rows are
    // cancelled, the streaming placeholder concludes with them, and terminal
    // rows are untouched.
    let restarted = Store::connect(&path).await.unwrap();
    assert_eq!(restarted.recover_orphaned_requests().await.unwrap(), 2);
    let records = restarted.requests().await.unwrap();
    let status_of = |id: &str| {
        records
            .iter()
            .find(|record| record.id == id)
            .unwrap()
            .status
            .clone()
    };
    assert_eq!(status_of(&pending), "cancelled");
    assert_eq!(status_of(&routing), "cancelled");
    assert_eq!(status_of(&done), "success");
    let attempts = restarted.attempts(&routing).await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].status, "cancelled");
    // Idempotent: a second startup finds nothing to recover.
    assert_eq!(restarted.recover_orphaned_requests().await.unwrap(), 0);
}

async fn check_audit_retention_after_request_batch(new_days: u64) {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("audit-retention.db"))
        .await
        .unwrap();
    let pool = external_pool(directory.path(), "audit-retention.db").await;
    store
        .set_setting("body_retention_days", &json!(1))
        .await
        .unwrap();
    let old = (chrono::Utc::now() - chrono::Duration::days(2)).to_rfc3339();
    sqlx::query(
        "WITH RECURSIVE batch(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM batch WHERE n < 100)
         INSERT INTO requests (id, protocol, model, status, created_at)
         SELECT 'old-' || n, 'openai', 'm', 'success', ? FROM batch",
    )
    .bind(&old)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO mcp_audit (key_name, tool, ok, created_at) VALUES ('test', 'list', 1, ?)",
    )
    .bind(&old)
    .execute(&pool)
    .await
    .unwrap();
    // Commit the change with the last deletion, before the inter-batch pause.
    // This avoids racing the sweep's timer on a busy test host.
    sqlx::query(&format!(
        "CREATE TRIGGER change_retention AFTER DELETE ON requests
         WHEN NOT EXISTS (SELECT 1 FROM requests)
         BEGIN
             UPDATE workspace_settings SET value = '{new_days}' WHERE key = 'body_retention_days';
         END"
    ))
    .execute(&pool)
    .await
    .unwrap();

    let events = sepia_gateway::events::Events::new();
    let deleted = store.enforce_retention(&events).await.unwrap();
    assert_eq!(store.mcp_audit(1).await.unwrap().len(), 1);
    assert_eq!(deleted, 100);
    // An explicit cutoff still takes precedence outside a settings-driven sweep.
    assert_eq!(store.prune_mcp_audit(1, false).await.unwrap(), 1);
}

#[tokio::test]
async fn audit_retention_honors_longer_window_after_request_batch() {
    check_audit_retention_after_request_batch(30).await;
}

#[tokio::test]
async fn audit_retention_honors_keep_forever_after_request_batch() {
    check_audit_retention_after_request_batch(0).await;
}

#[tokio::test]
async fn startup_recovery_closes_orphaned_realtime_sessions_once() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("realtime-orphans.db"))
        .await
        .unwrap();
    let pool = external_pool(directory.path(), "realtime-orphans.db").await;
    // Two in-flight requests and 100 previously cancelled parents span two
    // batches of orphaned sessions. The last request finished normally.
    sqlx::query(
        "WITH RECURSIVE batch(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM batch WHERE n < 103)
         INSERT INTO requests (id, protocol, model, status, created_at)
         SELECT 'r' || n, 'openai', 'm',
                CASE n WHEN 1 THEN 'pending' WHEN 2 THEN 'routing'
                       WHEN 103 THEN 'success' ELSE 'cancelled' END,
                '2026-01-01T00:00:00Z' FROM batch",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO realtime_sessions
            (id, request_id, transport, protocol, model, status, started_at, ended_at, close_reason,
             client_to_upstream_frames, upstream_to_client_frames,
             client_to_upstream_bytes, upstream_to_client_bytes)
         SELECT 's' || id, id, 'websocket', protocol, model,
                CASE status WHEN 'pending' THEN 'connecting' WHEN 'success' THEN 'success' ELSE 'open' END,
                created_at, CASE WHEN status = 'success' THEN '2026-01-01T00:01:00Z' END,
                CASE WHEN status = 'success' THEN 'closed' END, 1, 2, 30, 40 FROM requests",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO realtime_events
            (session_id, sequence, direction, frame_type, byte_count, payload_preview, created_at)
         VALUES ('sr3', 1, 'client_to_upstream', 'text', 30, 'preview', '2026-01-01T00:00:01Z')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let sessions = || async {
        sqlx::query_as::<_, (String, String, Option<String>, Option<String>)>(
            "SELECT id, status, close_reason, ended_at FROM realtime_sessions ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap()
    };

    assert_eq!(store.recover_orphaned_requests().await.unwrap(), 2);
    let recovered = sessions().await;
    assert_eq!(recovered.len(), 103);
    for (id, status, reason, ended_at) in &recovered {
        if id == "sr103" {
            assert_eq!(status, "success");
            assert_eq!(reason.as_deref(), Some("closed"));
            assert_eq!(ended_at.as_deref(), Some("2026-01-01T00:01:00Z"));
        } else {
            assert_eq!(status, "cancelled", "{id}");
            assert_eq!(reason.as_deref(), Some("gateway_restart"));
            chrono::DateTime::parse_from_rfc3339(ended_at.as_deref().unwrap()).unwrap();
        }
    }
    assert_eq!(store.recover_orphaned_requests().await.unwrap(), 0);
    assert_eq!(sessions().await, recovered);
    let frame = sqlx::query_as::<_, (i64, i64, i64, i64, String)>(
        "SELECT client_to_upstream_frames, upstream_to_client_frames,
                client_to_upstream_bytes, upstream_to_client_bytes, payload_preview
         FROM realtime_sessions s JOIN realtime_events e ON e.session_id = s.id
         WHERE s.id = 'sr3' AND e.sequence = 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(frame, (1, 2, 30, 40, "preview".into()));
}

#[tokio::test]
async fn startup_recovery_closes_orphaned_realtime_sessions() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("orphaned-realtime.db");
    let store = Store::connect(&path).await.unwrap();
    let pool = external_pool(directory.path(), "orphaned-realtime.db").await;
    let key = store
        .create_client_key(UpsertClientKey {
            name: "realtime recovery".into(),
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
    let request = store
        .begin_request(key.id, ProviderProtocol::OpenAI, "realtime")
        .await
        .unwrap();
    sqlx::query("INSERT INTO realtime_sessions (id, request_id, transport, protocol, model, status, started_at) VALUES ('connecting-session', ?, 'websocket', 'generic', 'realtime', 'connecting', '2026-12-30T00:00:00Z'), ('open-session', ?, 'websocket', 'generic', 'realtime', 'open', '2026-12-30T00:00:00Z'), ('closed-session', ?, 'websocket', 'generic', 'realtime', 'success', '2026-12-30T00:00:00Z')")
        .bind(&request)
        .bind(&request)
        .bind(&request)
        .execute(&pool)
        .await
        .unwrap();

    let restarted = Store::connect(&path).await.unwrap();
    assert_eq!(
        restarted
            .recover_orphaned_realtime_sessions()
            .await
            .unwrap(),
        2
    );
    let rows =
        sqlx::query("SELECT id, status, close_reason, ended_at FROM realtime_sessions ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    let statuses: std::collections::HashMap<String, (String, Option<String>, Option<String>)> =
        rows.iter()
            .map(|row| {
                (
                    row.get("id"),
                    (
                        row.get("status"),
                        row.get("close_reason"),
                        row.get("ended_at"),
                    ),
                )
            })
            .collect();
    for id in ["connecting-session", "open-session"] {
        let (status, reason, ended_at) = statuses.get(id).unwrap();
        assert_eq!(status, "cancelled");
        assert_eq!(reason.as_deref(), Some("gateway_restart"));
        assert!(ended_at.is_some());
    }
    assert_eq!(statuses["closed-session"].0, "success");
    assert_eq!(
        restarted
            .recover_orphaned_realtime_sessions()
            .await
            .unwrap(),
        0
    );
}

/// A sweep re-reads the retention setting between batches (issue #27): after
/// the operator switches the history back to "keep forever", a running sweep
/// stops at its next batch instead of finishing the old cutoff's work.
#[tokio::test]
async fn retention_sweep_stops_when_retention_is_turned_off_mid_run() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("retention-stop.db"))
        .await
        .unwrap();
    let pool = external_pool(directory.path(), "retention-stop.db").await;
    store
        .set_setting("body_retention_days", &json!(30))
        .await
        .unwrap();
    // The rollup is already on the current dimension set: this test isolates
    // the retention behavior from the one-time dims-version upgrade, which
    // would otherwise clear the manually seeded kept_hour row mid-sweep.
    sqlx::query("INSERT INTO usage_rollup_meta (key, value) VALUES ('dims_version', '2')")
        .execute(&pool)
        .await
        .unwrap();
    let key = store
        .create_client_key(UpsertClientKey {
            name: "sweep".into(),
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
    const SEEDED: i64 = 350;
    for _ in 0..SEEDED {
        let request = store
            .begin_request(key.id, ProviderProtocol::OpenAI, "m")
            .await
            .unwrap();
        store
            .finish_request(&request, "success", 1, 1, 5)
            .await
            .unwrap();
    }
    sqlx::query("UPDATE requests SET created_at = '2020-01-01T00:00:00+00:00'")
        .execute(&pool)
        .await
        .unwrap();
    let count = || async {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM requests")
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let events = sepia_gateway::events::Events::new();
    let sweeper = store.clone();
    let sweep_events = events.clone();
    let sweep =
        tokio::spawn(async move { sweeper.enforce_retention(&sweep_events).await.unwrap() });
    // A rolled hour inside the retention window must survive a sweep that is
    // switched off: the rollup is pruned with the cutoff of the rows the
    // sweep actually deleted, never with the new setting's.
    let kept_hour = (chrono::Utc::now() - chrono::Duration::hours(1))
        .format("%Y-%m-%dT%H:00:00Z")
        .to_string();
    sqlx::query(
        "INSERT INTO usage_hourly (hour, dimension, group_value, requests) VALUES (?, 'total', '', 5)",
    )
    .bind(&kept_hour)
    .execute(&pool)
    .await
    .unwrap();
    // Let the first batch land, then turn retention off inside the pause
    // that follows it.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while count().await == SEEDED {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the sweep did not start"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    store
        .set_setting("body_retention_days", &json!(0))
        .await
        .unwrap();
    let deleted = sweep.await.unwrap();
    let left = count().await;
    assert!(
        left >= SEEDED - 300,
        "the sweep kept deleting after retention was turned off: {deleted} deleted, {left} left"
    );
    assert_eq!(left + deleted as i64, SEEDED);
    let rolled: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM usage_hourly WHERE hour = ?")
        .bind(&kept_hour)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rolled, 1, "the retained hour stayed in the rollup");
    // With the setting at 0 a further sweep removes nothing.
    assert_eq!(store.enforce_retention(&events).await.unwrap(), 0);
    assert_eq!(count().await, left);
}

#[tokio::test]
async fn clear_requests_keeps_in_flight_requests_and_their_cascades() {
    use sepia_gateway::observability::RealtimeCounters;

    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("clear-inflight.db"))
        .await
        .unwrap();
    let pool = external_pool(directory.path(), "clear-inflight.db").await;
    let key = store
        .create_client_key(UpsertClientKey {
            name: "clear".into(),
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
    // A finished row the clear takes, an in-flight row it must leave, and an
    // in-flight realtime session under the same request (#424).
    let finished = store
        .begin_request(key.id, ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store
        .finish_request(&finished, "success", 1, 1, 1)
        .await
        .unwrap();
    let in_flight = store
        .begin_request(key.id, ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    let (provider_id,): (i64,) = sqlx::query_as(
        "INSERT INTO providers (name,protocol,endpoint,enabled) VALUES ('p','openai','http://127.0.0.1:9/v1',1) RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let session = "active";
    store
        .begin_realtime_session(session, &in_flight, "websocket", "openai", "m", provider_id)
        .await
        .unwrap();
    store.open_realtime_session(session).await.unwrap();

    store.clear_requests(None, false).await.unwrap();

    let rows: Vec<(String, String)> = sqlx::query_as("SELECT id, status FROM requests ORDER BY id")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1, "only the in-flight row survives: {rows:?}");
    assert_eq!(rows[0].0, in_flight);
    assert_eq!(rows[0].1, "pending");
    let sessions: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM realtime_sessions WHERE ended_at IS NULL")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(sessions, 1, "the open realtime session stays");

    // The surviving request can still finish: its terminal state and usage
    // land after the clear instead of vanishing with a deleted row.
    store
        .finish_realtime_session(
            session,
            "closed",
            "normal",
            RealtimeCounters {
                client_to_upstream_frames: 1,
                upstream_to_client_frames: 0,
                client_to_upstream_bytes: 2,
                upstream_to_client_bytes: 0,
            },
        )
        .await
        .unwrap();
    store
        .finish_request(&in_flight, "success", 3, 4, 5)
        .await
        .unwrap();
    let row: (String, i64, i64) =
        sqlx::query_as("SELECT status, input_tokens, output_tokens FROM requests WHERE id = ?")
            .bind(&in_flight)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(row, ("success".into(), 3, 4));
    // A later clear takes the now-terminal row too.
    store.clear_requests(None, false).await.unwrap();
    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM requests")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, 0);

    // The details-only clear (keep_stats) skips in-flight rows the same way:
    // a long-running request that started in a closed hour stays too.
    let long_running = store
        .begin_request(key.id, ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    sqlx::query("UPDATE requests SET created_at = ? WHERE id = ?")
        .bind((chrono::Utc::now() - chrono::Duration::days(2)).to_rfc3339())
        .bind(&long_running)
        .execute(&pool)
        .await
        .unwrap();
    store.clear_requests(None, true).await.unwrap();
    let survived: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM requests WHERE id = ? AND status = 'pending'")
            .bind(&long_running)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(survived, 1);
}
