//! Integration coverage for the read-only `usage` and `audit` admin endpoints.
//! Both are plain GETs: every authenticated role may read them, and the bodies
//! are the store's own shapes passed through untouched.
use sepia_gateway::{
    KeyStore, NewProvider, ProviderProtocol, Store, UpsertClientKey,
    observability::{McpCall, NewAttempt},
    server::{AppState, app},
};
use serde_json::{Value, json};
use tokio::net::TcpListener;

fn key_input(name: &str) -> UpsertClientKey {
    UpsertClientKey {
        name: name.into(),
        models: vec!["*".into()],
        token_limit: 0,
        max_amount_micros: 0,
        rpm: 0,
        tpm: 0,
        expires_at: None,
        secret: None,
    }
}

async fn harness() -> (
    String,
    reqwest::Client,
    Store,
    tempfile::TempDir,
    tokio::task::JoinHandle<std::io::Result<()>>,
) {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("usage-audit.db"))
        .await
        .unwrap();
    let state = AppState {
        store: store.clone(),
        keys: KeyStore::testing(),
        http: std::sync::Arc::new(std::sync::Mutex::new((10, reqwest::Client::new()))),
        bootstrap_token: "test".into(),
        data_directory: directory.path().to_path_buf(),
        frontend_directory: "frontend/dist".into(),
        snapshots: std::sync::Arc::new(
            sepia_gateway::snapshot::Snapshots::load(&store)
                .await
                .unwrap(),
        ),
        key_health: Default::default(),
        routing_stats: sepia_gateway::strategy::RoutingStats::shared(),
        proxies: sepia_gateway::proxy::ProxyRuntime::shared(),
        tunnels: sepia_gateway::tunnel::shared(),
        events: Default::default(),
        secure_cookie: false,
        trusted_proxy: false,
        metadata_source: sepia_gateway::metadata::DEFAULT_SOURCE.into(),
        litellm_source: String::new(),
        openrouter_source: String::new(),
        plugins: sepia_gateway::plugin::shared(
            sepia_gateway::plugin::PluginRuntime::new().unwrap(),
        ),
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
    });
    (
        format!("http://{address}"),
        reqwest::Client::new(),
        store,
        directory,
        server,
    )
}

async fn bootstrap(client: &reqwest::Client, base: &str, password: &str) {
    let response = client
        .post(format!("{base}/api/v1/auth/bootstrap"))
        .json(&json!({"username":"admin","password":password,"token":"test"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
}

async fn login_cookie(
    client: &reqwest::Client,
    base: &str,
    username: &str,
    password: &str,
) -> String {
    let response = client
        .post(format!("{base}/api/v1/auth/login"))
        .json(&json!({"username":username,"password":password}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "login failed for {username}");
    response
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string()
}

async fn get_as(client: &reqwest::Client, url: String, cookie: &str) -> reqwest::Response {
    client
        .get(url)
        .header("cookie", cookie)
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn usage_endpoint_passes_the_store_shape_through() {
    let (base, client, store, _directory, _server) = harness().await;
    bootstrap(&client, &base, "admin-password").await;
    let admin = login_cookie(&client, &base, "admin", "admin-password").await;

    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "usage-provider".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: "http://127.0.0.1:9/v1".into(),
                models: vec!["demo-model".into()],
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
    let created = store.create_client_key(key_input("ops")).await.unwrap();
    let request = store
        .begin_request(created.id, ProviderProtocol::OpenAI, "demo-model")
        .await
        .unwrap();
    store
        .set_request_route(&request, "demo-route")
        .await
        .unwrap();
    store
        .record_attempt(NewAttempt {
            request_id: &request,
            provider_id: Some(provider.id),
            provider_key_id: None,
            model: "demo-model",
            status: "success",
            error: None,
            input_tokens: 100,
            output_tokens: 50,
            latency_ms: 10,
        })
        .await
        .unwrap();
    store
        .set_request_details(&request, 5, 40, 0, 7)
        .await
        .unwrap();
    store
        .finish_request_with_cost(&request, "success", 100, 50, 900, 20)
        .await
        .unwrap();

    let by_key = get_as(
        &client,
        format!("{base}/api/v1/usage?period=all&group_by=key"),
        &admin,
    )
    .await;
    assert_eq!(by_key.status(), 200);
    let by_key: Value = by_key.json().await.unwrap();
    assert_eq!(by_key["period"], "all");
    assert_eq!(by_key["group_by"], "key");
    assert!(by_key["totals"]["requests"].as_i64().unwrap() >= 1);
    let groups = by_key["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 1, "unexpected key groups: {groups:?}");
    let group = &groups[0];
    assert_eq!(group["key"], "ops");
    assert_eq!(group["client_key_id"], created.id);
    for field in [
        "requests",
        "successful",
        "input_tokens",
        "output_tokens",
        "cached_tokens",
        "reasoning_tokens",
        "cost_micros",
    ] {
        assert!(
            group[field].is_i64(),
            "group.{field} is not an integer: {group:?}"
        );
    }
    assert_eq!(group["input_tokens"], 100);
    assert_eq!(group["output_tokens"], 50);
    assert_eq!(group["cached_tokens"], 40);
    assert_eq!(group["reasoning_tokens"], 7);
    assert_eq!(group["cost_micros"], 900);

    let by_model = get_as(
        &client,
        format!("{base}/api/v1/usage?period=all&group_by=model"),
        &admin,
    )
    .await;
    assert_eq!(by_model.status(), 200);
    let by_model: Value = by_model.json().await.unwrap();
    assert_eq!(by_model["group_by"], "model");
    assert_eq!(by_model["groups"][0]["model"], "demo-model");

    let by_route = get_as(
        &client,
        format!("{base}/api/v1/usage?period=all&group_by=route"),
        &admin,
    )
    .await;
    assert_eq!(by_route.status(), 200);
    let by_route: Value = by_route.json().await.unwrap();
    assert_eq!(by_route["group_by"], "route");
    assert_eq!(by_route["groups"][0]["route"], "demo-route");

    let by_provider = get_as(
        &client,
        format!("{base}/api/v1/usage?period=all&group_by=provider"),
        &admin,
    )
    .await;
    assert_eq!(by_provider.status(), 200);
    let by_provider: Value = by_provider.json().await.unwrap();
    assert_eq!(by_provider["group_by"], "provider");
    assert_eq!(by_provider["groups"][0]["provider_id"], provider.id);

    let bad_period = get_as(&client, format!("{base}/api/v1/usage?period=bogus"), &admin).await;
    assert_eq!(bad_period.status(), 400);
    let body: Value = bad_period.json().await.unwrap();
    assert_eq!(body["error"]["message"], "unsupported analytics period");

    let bad_group = get_as(
        &client,
        format!("{base}/api/v1/usage?group_by=bogus"),
        &admin,
    )
    .await;
    assert_eq!(bad_group.status(), 400);
    let body: Value = bad_group.json().await.unwrap();
    assert_eq!(
        body["error"]["message"],
        "group_by must be key, route, provider, model or client"
    );
}

#[tokio::test]
async fn audit_endpoint_lists_newest_first_and_rejects_a_bad_limit() {
    let (base, client, store, _directory, _server) = harness().await;
    bootstrap(&client, &base, "admin-password").await;
    let admin = login_cookie(&client, &base, "admin", "admin-password").await;

    store
        .record_mcp_call(McpCall {
            client_key_id: None,
            key_name: "ops",
            tool: "list_providers",
            write: false,
            ok: true,
            error: None,
            args_summary: "{}",
            client_ip: Some("127.0.0.1"),
        })
        .await
        .unwrap();
    store
        .record_mcp_call(McpCall {
            client_key_id: None,
            key_name: "ops",
            tool: "set_provider",
            write: true,
            ok: true,
            error: None,
            args_summary: "{\"id\":1}",
            client_ip: Some("10.0.0.9"),
        })
        .await
        .unwrap();

    let response = client
        .get(format!("{base}/api/v1/audit?limit=10"))
        .header("cookie", &admin)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let rows: Value = response.json().await.unwrap();
    let rows = rows.as_array().unwrap();
    assert!(rows.len() >= 2, "audit rows missing: {rows:?}");
    assert_eq!(
        rows[0]["tool"], "set_provider",
        "not newest-first: {rows:?}"
    );
    assert_eq!(rows[1]["tool"], "list_providers");
    let row = &rows[0];
    assert_eq!(row["key_name"], "ops");
    assert_eq!(row["write"], true);
    assert_eq!(row["ok"], true);
    assert_eq!(row["client_ip"], "10.0.0.9");
    assert!(row["created_at"].is_string());
    assert_eq!(row["args_summary"], "{\"id\":1}");
    assert!(row.get("id").is_some());

    let bad = client
        .get(format!("{base}/api/v1/audit?limit=abc"))
        .header("cookie", &admin)
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 400);
    let body: Value = bad.json().await.unwrap();
    assert_eq!(body["error"]["message"], "limit must be an integer");
    // Out-of-range limits are rejected too: SQLite would read LIMIT -1 as
    // "no limit" and dump the whole audit table.
    for bad_limit in ["0", "-1", "1001"] {
        let response = client
            .get(format!("{base}/api/v1/audit?limit={bad_limit}"))
            .header("cookie", &admin)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400, "limit={bad_limit}");
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["error"]["message"], "limit must be between 1 and 1000");
    }
}

#[tokio::test]
async fn viewer_role_reads_both_endpoints() {
    let (base, client, _store, _directory, _server) = harness().await;
    bootstrap(&client, &base, "admin-password").await;
    let admin = login_cookie(&client, &base, "admin", "admin-password").await;
    let created = client
        .post(format!("{base}/api/v1/users"))
        .header("cookie", &admin)
        .json(&json!({"username":"viewer","password":"viewer-password","role":"viewer"}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 200);
    let viewer = login_cookie(&client, &base, "viewer", "viewer-password").await;

    for path in ["/api/v1/usage", "/api/v1/audit"] {
        let response = client
            .get(format!("{base}{path}"))
            .header("cookie", &viewer)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "viewer denied {path}");
    }
}

#[tokio::test]
async fn usage_for_reports_ttft_and_last_active() {
    let (base, client, store, _directory, _server) = harness().await;
    bootstrap(&client, &base, "admin-password").await;
    let admin = login_cookie(&client, &base, "admin", "admin-password").await;
    let created = store.create_client_key(key_input("ttft")).await.unwrap();
    let ok = store
        .begin_request(created.id, ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store.set_request_details(&ok, 40, 0, 0, 0).await.unwrap();
    store
        .finish_request_with_cost(&ok, "success", 10, 5, 1, 100)
        .await
        .unwrap();
    let ok2 = store
        .begin_request(created.id, ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store.set_request_details(&ok2, 60, 0, 0, 0).await.unwrap();
    store
        .finish_request_with_cost(&ok2, "success", 10, 5, 1, 200)
        .await
        .unwrap();
    // A failed request carries a first-byte value too; it must not drag the
    // success-only TTFT average down.
    let bad = store
        .begin_request(created.id, ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store.set_request_details(&bad, 5, 0, 0, 0).await.unwrap();
    store
        .finish_request_with_cost(&bad, "failed", 0, 0, 0, 900)
        .await
        .unwrap();
    let body: Value = get_as(
        &client,
        format!("{base}/api/v1/usage?period=all&group_by=key"),
        &admin,
    )
    .await
    .json()
    .await
    .unwrap();
    let group = &body["groups"][0];
    assert_eq!(group["avg_first_byte_ms"], 50.0);
    let last_active = group["last_active"].as_str().unwrap();
    assert!(!last_active.is_empty());
    assert_eq!(body["totals"]["avg_first_byte_ms"], 50.0);
    assert_eq!(body["totals"]["last_active"], last_active);
    // A window with no rows reports null, never a fabricated zero.
    let empty = store.usage_for("24 hours", "route").await.unwrap();
    assert!(empty["totals"]["avg_first_byte_ms"].is_null());
    assert!(empty["totals"]["last_active"].is_null());
}

#[tokio::test]
async fn usage_series_buckets_match_analytics_series_keys() {
    let (base, client, store, _directory, _server) = harness().await;
    bootstrap(&client, &base, "admin-password").await;
    let admin = login_cookie(&client, &base, "admin", "admin-password").await;
    let created = store.create_client_key(key_input("series")).await.unwrap();
    for _ in 0..2 {
        let request = store
            .begin_request(created.id, ProviderProtocol::OpenAI, "m")
            .await
            .unwrap();
        store
            .finish_request_with_cost(&request, "success", 10, 5, 42, 25)
            .await
            .unwrap();
    }
    for (period, suffix) in [("24 hours", ":00:00Z"), ("7 days", "T00:00:00Z")] {
        let analytics: Value = get_as(
            &client,
            format!("{base}/api/v1/analytics?period={period}"),
            &admin,
        )
        .await
        .json()
        .await
        .unwrap();
        let buckets: std::collections::HashSet<String> = analytics["series"]
            .as_array()
            .unwrap()
            .iter()
            .map(|point| point["time"].as_str().unwrap().to_string())
            .collect();
        let series: Value = get_as(
            &client,
            format!("{base}/api/v1/usage/series?period={period}&group_by=key"),
            &admin,
        )
        .await
        .json()
        .await
        .unwrap();
        assert_eq!(series["period"], period);
        assert_eq!(series["group_by"], "key");
        let rows = series["series"].as_array().unwrap();
        assert!(!rows.is_empty());
        let mut requests = 0;
        for row in rows {
            let time = row["time"].as_str().unwrap();
            assert!(time.ends_with(suffix), "bucket {time}");
            assert!(
                buckets.contains(time),
                "bucket {time} not in analytics series"
            );
            assert_eq!(row["client_key_id"], created.id);
            assert_eq!(row["key"], "series");
            requests += row["requests"].as_i64().unwrap();
        }
        assert_eq!(requests, 2);
    }
    // Identity grouping: provider/model dimensions reuse the serving attempt.
    let by_model: Value = get_as(
        &client,
        format!("{base}/api/v1/usage/series?period=all&group_by=model"),
        &admin,
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(by_model["series"][0]["model"], "m");
    let bad = get_as(
        &client,
        format!("{base}/api/v1/usage/series?group_by=bogus"),
        &admin,
    )
    .await;
    assert_eq!(bad.status(), 400);
}

#[tokio::test]
async fn live_usage_window_is_bounded_to_the_requested_seconds() {
    let (base, client, store, directory, _server) = harness().await;
    bootstrap(&client, &base, "admin-password").await;
    let admin = login_cookie(&client, &base, "admin", "admin-password").await;
    let created = store.create_client_key(key_input("live")).await.unwrap();
    let fresh = store
        .begin_request(created.id, ProviderProtocol::OpenAI, "live-model")
        .await
        .unwrap();
    store
        .set_request_details(&fresh, 5, 50, 0, 0)
        .await
        .unwrap();
    store
        .finish_request_with_cost(&fresh, "success", 100, 60, 1, 20)
        .await
        .unwrap();
    let stale = store
        .begin_request(created.id, ProviderProtocol::OpenAI, "live-model")
        .await
        .unwrap();
    store
        .finish_request_with_cost(&stale, "success", 100, 60, 1, 20)
        .await
        .unwrap();
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!(
            "sqlite://{}",
            directory.path().join("usage-audit.db").display()
        ))
        .await
        .unwrap();
    // Backdate in the SAME RFC3339 shape `begin_request` writes: a
    // space-separated datetime() value would be excluded by ANY cutoff and
    // mask the production format skew this test exists to catch.
    sqlx::query("UPDATE requests SET created_at = strftime('%Y-%m-%dT%H:%M:%S+00:00', 'now', '-120 seconds') WHERE id = ?")
        .bind(&stale)
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    let body: Value = get_as(
        &client,
        format!("{base}/api/v1/usage/live?window=60"),
        &admin,
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(body["window_seconds"], 60);
    let groups = body["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 1);
    let group = &groups[0];
    assert_eq!(group["key_id"], created.id);
    assert_eq!(group["model"], "live-model");
    assert_eq!(group["requests"], 1);
    assert_eq!(group["tokens"], 160);
    assert_eq!(group["tps"], 1.0);
    assert_eq!(group["cache_rate"], 0.5);
    // A wider window admits the older request.
    let wide: Value = get_as(
        &client,
        format!("{base}/api/v1/usage/live?window=300"),
        &admin,
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(wide["groups"][0]["requests"], 2);
    for bad in ["0", "-5", "3601", "abc"] {
        let response = get_as(
            &client,
            format!("{base}/api/v1/usage/live?window={bad}"),
            &admin,
        )
        .await;
        assert_eq!(response.status(), 400, "window={bad}");
    }
}

#[tokio::test]
async fn live_usage_merges_empty_stored_models_with_the_resolved_model() {
    let (base, client, store, _directory, _server) = harness().await;
    bootstrap(&client, &base, "admin-password").await;
    let admin = login_cookie(&client, &base, "admin", "admin-password").await;
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "live-provider".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: "http://127.0.0.1:9/v1".into(),
                models: vec!["resolved-x".into()],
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
    let created = store.create_client_key(key_input("merge")).await.unwrap();
    // One row stores the model verbatim; the other left it empty (decode
    // failed before set_request_model) and resolves through its attempt.
    // GROUP BY must use the COALESCE expression, not the bare `model` alias
    // (SQLite resolves that to the source column and splits the group).
    for stored_model in ["resolved-x", ""] {
        let request = store
            .begin_request(created.id, ProviderProtocol::OpenAI, stored_model)
            .await
            .unwrap();
        store
            .record_attempt(NewAttempt {
                request_id: &request,
                provider_id: Some(provider.id),
                provider_key_id: None,
                model: "resolved-x",
                status: "success",
                error: None,
                input_tokens: 10,
                output_tokens: 5,
                latency_ms: 10,
            })
            .await
            .unwrap();
        store
            .finish_request_with_cost(&request, "success", 10, 5, 1, 10)
            .await
            .unwrap();
    }
    let body: Value = get_as(
        &client,
        format!("{base}/api/v1/usage/live?window=60"),
        &admin,
    )
    .await
    .json()
    .await
    .unwrap();
    let groups = body["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 1, "split groups: {groups:?}");
    assert_eq!(groups[0]["model"], "resolved-x");
    assert_eq!(groups[0]["requests"], 2);
    assert_eq!(groups[0]["tokens"], 30);
}

#[tokio::test]
async fn user_agent_is_recorded_and_grouped_without_leaking_raw_headers() {
    let (base, client, store, _directory, _server) = harness().await;
    bootstrap(&client, &base, "admin-password").await;
    let admin = login_cookie(&client, &base, "admin", "admin-password").await;
    let created = store.create_client_key(key_input("ua")).await.unwrap();
    // Drive a real inference request with a User-Agent plus sensitive headers
    // through the gateway; no route exists, so it terminates as no_route but
    // the request row (and its UA) is still recorded.
    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(&created.plaintext)
        .header("user-agent", "opencode/1.2.3")
        .header("cookie", "session=super-secret")
        .header("authorization", "Bearer super-secret")
        .json(&json!({"model":"missing","messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 404);
    let records = store.requests().await.unwrap();
    assert_eq!(records.len(), 1);
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!(
            "sqlite://{}",
            _directory.path().join("usage-audit.db").display()
        ))
        .await
        .unwrap();
    let stored: Option<String> = sqlx::query_scalar("SELECT user_agent FROM requests WHERE id = ?")
        .bind(&records[0].id)
        .fetch_one(&pool)
        .await
        .unwrap();
    pool.close().await;
    assert_eq!(stored.as_deref(), Some("opencode/1.2.3"));
    assert!(!stored.unwrap().contains("super-secret"));
    // The client dimension groups by the recorded User-Agent.
    let body: Value = get_as(
        &client,
        format!("{base}/api/v1/usage?period=all&group_by=client"),
        &admin,
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(body["group_by"], "client");
    let group = &body["groups"][0];
    assert_eq!(group["client"], "opencode/1.2.3");
    assert_eq!(group["requests"], 1);
    // Long User-Agents are capped at 256 bytes on a UTF-8 boundary.
    let long = "é".repeat(300);
    let capped = store
        .begin_request(created.id, ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store.set_request_user_agent(&capped, &long).await.unwrap();
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!(
            "sqlite://{}",
            _directory.path().join("usage-audit.db").display()
        ))
        .await
        .unwrap();
    let stored: String = sqlx::query_scalar("SELECT user_agent FROM requests WHERE id = ?")
        .bind(&capped)
        .fetch_one(&pool)
        .await
        .unwrap();
    pool.close().await;
    assert!(stored.len() <= 256);
    assert!(long.starts_with(&stored));
}
