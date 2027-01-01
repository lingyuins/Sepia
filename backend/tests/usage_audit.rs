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
    AppState,
) {
    harness_with(sepia_gateway::analytics_cache::AllTimeCache::disabled()).await
}

/// Same gateway as `harness()`, with the all-time cache the test chooses.
async fn harness_with(
    all_time_cache: sepia_gateway::analytics_cache::AllTimeCache,
) -> (
    String,
    reqwest::Client,
    Store,
    tempfile::TempDir,
    tokio::task::JoinHandle<std::io::Result<()>>,
    AppState,
) {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("usage-audit.db"))
        .await
        .unwrap();
    let state = AppState {
        store: store.clone(),
        all_time_cache,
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
        ai_concurrency: Default::default(),
        key_health: Default::default(),
        routing_stats: sepia_gateway::strategy::RoutingStats::shared(),
        proxies: sepia_gateway::proxy::ProxyRuntime::shared(),
        tunnels: sepia_gateway::tunnel::shared(),
        events: Default::default(),
        live: Default::default(),
        response_tasks: Default::default(),
        secure_cookie: false,
        trusted_proxy: false,
        metadata_source: sepia_gateway::metadata::DEFAULT_SOURCE.into(),
        litellm_source: String::new(),
        openrouter_source: String::new(),
        plugins: sepia_gateway::plugin::shared(
            sepia_gateway::plugin::PluginRuntime::new().unwrap(),
        ),
        ..AppState::for_testing(store.clone()).await
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let served = state.clone();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app(served).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
    });
    (
        format!("http://{address}"),
        reqwest::Client::new(),
        store,
        directory,
        server,
        state,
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
    let (base, client, store, _directory, _server, _state) = harness().await;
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
            protocol: None,
            status: "success",
            error: None,
            input_tokens: 100,
            output_tokens: 50,
            latency_ms: 10,
            bytes_to_upstream: 0,
            bytes_from_upstream: 0,
        })
        .await
        .unwrap();
    store
        .set_request_details(&request, 5, 40, 0, 7)
        .await
        .unwrap();
    store
        .finish_request_with_cost(&request, "success", 100, 50, Some(900), 20, 0, 0)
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
        "group_by must be key, route, provider, model, upstream_model or client"
    );
}

#[tokio::test]
async fn audit_endpoint_lists_newest_first_and_rejects_a_bad_limit() {
    let (base, client, store, _directory, _server, _state) = harness().await;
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
async fn retained_logs_page_and_filter_before_limiting() {
    let (base, client, store, directory, _server, _state) = harness().await;
    bootstrap(&client, &base, "admin-password").await;
    let admin = login_cookie(&client, &base, "admin", "admin-password").await;
    let key = store.create_client_key(key_input("ops")).await.unwrap();
    let provider = seed_provider(&store, "all", &["served_%", "served-ab"]).await;
    let mut ids = Vec::new();
    for (model, tool, ok) in [("served_%", "all", false), ("served-ab", "read", true)] {
        ids.push(
            seed_success(
                &store,
                key.id,
                provider,
                "public",
                model,
                SeedUsage {
                    input: 1,
                    output: 2,
                    cost: 0,
                },
            )
            .await,
        );
        store
            .record_mcp_call(McpCall {
                client_key_id: Some(key.id),
                key_name: "ops",
                tool,
                write: false,
                ok,
                error: (!ok).then_some("failure_100%"),
                args_summary: "{}",
                client_ip: None,
            })
            .await
            .unwrap();
    }
    let pool = sqlx::sqlite::SqlitePool::connect(&format!(
        "sqlite://{}",
        directory.path().join("usage-audit.db").display()
    ))
    .await
    .unwrap();
    for table in ["requests", "mcp_audit"] {
        sqlx::query(&format!(
            "UPDATE {table} SET created_at = '2020-01-01T00:00:00.500+00:00'"
        ))
        .execute(&pool)
        .await
        .unwrap();
    }
    let first = ids[0].clone();
    ids.sort();
    for (path, id) in [("requests", json!(ids[0])), ("audit", json!(1))] {
        let url = format!("{base}/api/v1/{path}");
        let first_page: Value = get_as(&client, format!("{url}?page=1&page_size=1"), &admin)
            .await
            .json()
            .await
            .unwrap();
        // Both logs answer `has_more` from one row past the page instead of
        // an exact count (issues #24 and #56).
        assert_eq!(first_page["has_more"], true, "page 1 of 2 must report more");
        let page: Value = get_as(&client, format!("{url}?page=2&page_size=1&from=2020-01-01T01:00:00.500%2B01:00&to=2020-01-01T00:00:00.500Z"), &admin).await.json().await.unwrap();
        assert!(page["total"].is_null());
        assert_eq!(page["has_more"], false);
        assert_eq!(page["page"], 2);
        assert_eq!(page["page_size"], 1);
        assert_eq!(page["items"].as_array().unwrap().len(), 1);
        assert_eq!(page["items"][0]["id"], id);
        for filter in [
            "from=2020-01-01T00:00:00.501Z",
            "to=2020-01-01T00:00:00.499Z",
        ] {
            let empty: Value = get_as(&client, format!("{url}?{filter}"), &admin)
                .await
                .json()
                .await
                .unwrap();
            assert_eq!(empty["has_more"], false);
            assert_eq!(empty["items"], json!([]));
        }
        for bad in [
            "page=0",
            "page_size=101",
            "from=yesterday",
            "from=2020-01-02T00:00:00Z&to=2020-01-01T00:00:00Z",
        ] {
            assert_eq!(
                get_as(&client, format!("{url}?{bad}"), &admin)
                    .await
                    .status(),
                400
            );
        }
        let legacy: Value = get_as(&client, url, &admin).await.json().await.unwrap();
        assert!(legacy.is_array());
    }
    let requests: Value = get_as(
        &client,
        format!("{base}/api/v1/requests?search=SERVED_%25&provider=all&status=success"),
        &admin,
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(requests["items"].as_array().unwrap().len(), 1);
    assert_eq!(requests["items"][0]["id"], first);
    let detail: Value = get_as(&client, format!("{base}/api/v1/requests/{first}"), &admin)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(detail, requests["items"][0]);
    let audit: Value = get_as(
        &client,
        format!("{base}/api/v1/audit?only_failed=true&tool=all&search=100%25"),
        &admin,
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(audit["items"].as_array().unwrap().len(), 1);
    assert_eq!(audit["items"][0]["ok"], false);
    // The tool list is its own read: the paged rows no longer group the
    // whole table on every request (issue #56).
    let audit_tools: Value = get_as(&client, format!("{base}/api/v1/audit/tools"), &admin)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(audit_tools["tools"], json!(["all", "read"]));
    for bad in ["limit=10&page=2", "only_failed=invalid"] {
        assert_eq!(
            get_as(&client, format!("{base}/api/v1/audit?{bad}"), &admin)
                .await
                .status(),
            400
        );
    }
}

#[tokio::test]
async fn request_key_filter_is_exact_and_precedes_pagination() {
    let (base, client, store, directory, _server, _state) = harness().await;
    bootstrap(&client, &base, "admin-password").await;
    let admin = login_cookie(&client, &base, "admin", "admin-password").await;
    let selected = store.create_client_key(key_input("demo")).await.unwrap();
    let peer = store.create_client_key(key_input("demo")).await.unwrap();
    let pool = sqlx::sqlite::SqlitePool::connect(&format!(
        "sqlite://{}",
        directory.path().join("usage-audit.db").display()
    ))
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO requests (id, client_key_id, protocol, model, status, created_at) VALUES
         ('first', ?, 'openai', 'm1', 'success', '2020-01-01T00:00:00+00:00'),
         ('peer', ?, 'openai', 'm1', 'success', '2020-01-02T00:00:00+00:00'),
         ('second', ?, 'openai', 'm2', 'failed', '2020-01-03T00:00:00+00:00'),
         ('detached', NULL, 'openai', 'demo-model', 'success', '2020-01-04T00:00:00+00:00')",
    )
    .bind(selected.id)
    .bind(peer.id)
    .bind(selected.id)
    .execute(&pool)
    .await
    .unwrap();

    let key = format!("key_id={}", selected.id);
    for (query, page, more, expected) in [
        // The ordinary substring search still matches either key name or model.
        (
            "search=EmO".to_string(),
            1,
            false,
            vec!["detached", "second", "peer", "first"],
        ),
        (key.clone(), 1, false, vec!["second", "first"]),
        (
            format!("{key}&page_size=1&search=demo"),
            1,
            true,
            vec!["second"],
        ),
        (
            format!("{key}&page_size=1&page=2&search=demo"),
            2,
            false,
            vec!["first"],
        ),
        (format!("{key}&search=m1"), 1, false, vec!["first"]),
        (
            format!("{key}&status=success&from=2020-01-02T00:00:00Z"),
            1,
            false,
            vec![],
        ),
    ] {
        let result: Value = get_as(&client, format!("{base}/api/v1/requests?{query}"), &admin)
            .await
            .json()
            .await
            .unwrap();
        assert_eq!(result["page"], page, "{query}");
        assert_eq!(result["has_more"], more, "{query}");
        let ids: Vec<_> = result["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, expected, "{query}");
    }
}

#[tokio::test]
async fn viewer_role_reads_both_endpoints() {
    let (base, client, _store, _directory, _server, _state) = harness().await;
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
    let (base, client, store, _directory, _server, _state) = harness().await;
    bootstrap(&client, &base, "admin-password").await;
    let admin = login_cookie(&client, &base, "admin", "admin-password").await;
    let created = store.create_client_key(key_input("ttft")).await.unwrap();
    let ok = store
        .begin_request(created.id, ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store.set_request_details(&ok, 40, 0, 0, 0).await.unwrap();
    store
        .finish_request_with_cost(&ok, "success", 10, 5, Some(1), 100, 0, 0)
        .await
        .unwrap();
    let ok2 = store
        .begin_request(created.id, ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store.set_request_details(&ok2, 60, 0, 0, 0).await.unwrap();
    store
        .finish_request_with_cost(&ok2, "success", 10, 5, Some(1), 200, 0, 0)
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
        .finish_request_with_cost(&bad, "failed", 0, 0, None, 900, 0, 0)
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
    let empty = store
        .usage_for("24 hours", "route", None, None, None)
        .await
        .unwrap();
    assert!(empty["totals"]["avg_first_byte_ms"].is_null());
    assert!(empty["totals"]["last_active"].is_null());
}

#[tokio::test]
async fn usage_series_buckets_match_analytics_series_keys() {
    let (base, client, store, _directory, _server, _state) = harness().await;
    bootstrap(&client, &base, "admin-password").await;
    let admin = login_cookie(&client, &base, "admin", "admin-password").await;
    let created = store.create_client_key(key_input("series")).await.unwrap();
    for _ in 0..2 {
        let request = store
            .begin_request(created.id, ProviderProtocol::OpenAI, "m")
            .await
            .unwrap();
        store
            .finish_request_with_cost(&request, "success", 10, 5, Some(42), 25, 0, 0)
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
    let (base, client, store, directory, _server, _state) = harness().await;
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
        .finish_request_with_cost(&fresh, "success", 100, 60, Some(1), 20, 0, 0)
        .await
        .unwrap();
    let stale = store
        .begin_request(created.id, ProviderProtocol::OpenAI, "live-model")
        .await
        .unwrap();
    store
        .finish_request_with_cost(&stale, "success", 100, 60, Some(1), 20, 0, 0)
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
    assert_eq!(group["input_tokens"], 100);
    assert_eq!(group["cached_tokens"], 50);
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
    assert_eq!(wide["groups"][0]["input_tokens"], 200);
    assert_eq!(wide["groups"][0]["cached_tokens"], 50);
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
    let (base, client, store, _directory, _server, _state) = harness().await;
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
                protocol: None,
                status: "success",
                error: None,
                input_tokens: 10,
                output_tokens: 5,
                latency_ms: 10,
                bytes_to_upstream: 0,
                bytes_from_upstream: 0,
            })
            .await
            .unwrap();
        store
            .finish_request_with_cost(&request, "success", 10, 5, Some(1), 10, 0, 0)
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
    let (base, client, store, _directory, _server, _state) = harness().await;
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

/// One finished success's token/cost measures for `seed_success`.
struct SeedUsage {
    input: u64,
    output: u64,
    cost: i64,
}
/// Seeds one finished success with a serving attempt, so aggregates resolve
/// the upstream model/provider the same way production rows do.
async fn seed_success(
    store: &Store,
    key_id: i64,
    provider_id: i64,
    requested: &str,
    served: &str,
    usage: SeedUsage,
) -> String {
    let SeedUsage {
        input,
        output,
        cost,
    } = usage;
    let request = store
        .begin_request(key_id, ProviderProtocol::OpenAI, requested)
        .await
        .unwrap();
    store
        .record_attempt(NewAttempt {
            request_id: &request,
            provider_id: Some(provider_id),
            provider_key_id: None,
            model: served,
            protocol: None,
            status: "success",
            error: None,
            input_tokens: input,
            output_tokens: output,
            latency_ms: 20,
            bytes_to_upstream: 0,
            bytes_from_upstream: 0,
        })
        .await
        .unwrap();
    store
        .finish_request_with_cost(
            &request,
            "success",
            input,
            output,
            (cost > 0).then_some(cost),
            20,
            0,
            0,
        )
        .await
        .unwrap();
    request
}

async fn seed_provider(store: &Store, name: &str, models: &[&str]) -> i64 {
    store
        .create_provider(
            sepia_gateway::NewProvider {
                name: name.into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: "http://127.0.0.1:9/v1".into(),
                models: models.iter().map(|model| model.to_string()).collect(),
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
        .id
}

#[tokio::test]
async fn calendar_and_custom_windows_share_bounds_across_the_period_endpoints() {
    let (base, client, store, _directory, _server, _state) = harness().await;
    bootstrap(&client, &base, "admin-password").await;
    let admin = login_cookie(&client, &base, "admin", "admin-password").await;
    let key = store.create_client_key(key_input("windows")).await.unwrap();
    let provider = seed_provider(&store, "windows", &["m"]).await;
    seed_success(
        &store,
        key.id,
        provider,
        "m",
        "m",
        SeedUsage {
            input: 10,
            output: 5,
            cost: 42,
        },
    )
    .await;
    for period in [
        "today",
        "yesterday",
        "this week",
        "last week",
        "this month",
        "last month",
    ] {
        let analytics: Value = get_as(
            &client,
            format!("{base}/api/v1/analytics?period={period}"),
            &admin,
        )
        .await
        .json()
        .await
        .unwrap();
        let usage: Value = get_as(
            &client,
            format!("{base}/api/v1/usage?period={period}&group_by=key"),
            &admin,
        )
        .await
        .json()
        .await
        .unwrap();
        let series: Value = get_as(
            &client,
            format!("{base}/api/v1/usage/series?period={period}&group_by=key"),
            &admin,
        )
        .await
        .json()
        .await
        .unwrap();
        let window = &analytics["window"];
        assert!(window["from"].is_string(), "{period}: {window:?}");
        assert!(window["to"].is_string(), "{period}: {window:?}");
        // Open calendar periods echo `to = ceil(now)` per request: a whole
        // second may elapse between the three reads, so only the stable
        // fields compare exactly; closed segments compare the whole echo.
        let open = period == "today" || period == "this week" || period == "this month";
        for (label, other) in [("usage", &usage["window"]), ("series", &series["window"])] {
            assert_eq!(
                other["from"], window["from"],
                "{period} {label} window from"
            );
            assert_eq!(
                other["bucket_seconds"], window["bucket_seconds"],
                "{period} {label} bucket width"
            );
            if open {
                assert!(other["to"].is_string(), "{period} {label}: {other:?}");
            } else {
                assert_eq!(other, window, "{period} {label} window");
            }
        }
        // `today` holds the fresh row; closed past segments do not.
        if period == "today" {
            assert_eq!(analytics["requests"], 1);
            assert!(analytics["previous_totals"].is_object());
        }
        if period == "yesterday" || period == "last week" || period == "last month" {
            assert_eq!(analytics["requests"], 0);
        }
    }
    // Custom range: both ends inclusive to the second, echoed verbatim, and
    // the preceding equal-length span drives previous_totals.
    // `+` in a query string decodes to a space: offsets must be percent-encoded.
    let from = "2020-01-01T00:00:00+00:00";
    let to = "2020-01-02T00:00:00+00:00";
    let custom_response = get_as(
        &client,
        format!(
            "{base}/api/v1/analytics?period=custom&from=2020-01-01T00:00:00%2B00:00&to=2020-01-02T00:00:00%2B00:00"
        ),
        &admin,
    )
    .await;
    assert_eq!(custom_response.status(), 200);
    let custom: Value = custom_response.json().await.unwrap();
    assert_eq!(custom["window"]["from"], from);
    assert_eq!(custom["window"]["to"], to);
    // A span of exactly 24 hours stays hourly (≤ 24h rule).
    assert_eq!(custom["window"]["bucket_seconds"], 3600);
    assert_eq!(custom["requests"], 0);
    assert!(custom["previous_totals"].is_object());
    // Bad ranges are 400 on every period endpoint.
    for query in [
        "period=custom",
        "period=custom&from=nope&to=2020-01-02T00:00:00Z",
        "period=custom&from=2020-01-02T00:00:00Z&to=2020-01-01T00:00:00Z",
        "period=custom&from=2020-01-01T00:00:00Z&to=2021-01-02T00:00:00Z",
        "period=7 days&from=2020-01-01T00:00:00Z&to=2020-01-02T00:00:00Z",
    ] {
        for endpoint in ["analytics", "usage", "usage/series", "keys/usage"] {
            let response =
                get_as(&client, format!("{base}/api/v1/{endpoint}?{query}"), &admin).await;
            assert_eq!(response.status(), 400, "{endpoint}?{query}");
        }
    }
}

#[tokio::test]
async fn upstream_model_grouping_and_key_filter_scope_every_aggregate() {
    let (base, client, store, _directory, _server, _state) = harness().await;
    bootstrap(&client, &base, "admin-password").await;
    let admin = login_cookie(&client, &base, "admin", "admin-password").await;
    let alice = store.create_client_key(key_input("alice")).await.unwrap();
    let bob = store.create_client_key(key_input("bob")).await.unwrap();
    let provider = seed_provider(&store, "scoped", &["served-name"]).await;
    // The client asked for `alias`; the serving attempt used `served-name`
    // (rewriting/failover outcome). The two dimensions must stay separate.
    seed_success(
        &store,
        alice.id,
        provider,
        "alias",
        "served-name",
        SeedUsage {
            input: 100,
            output: 50,
            cost: 900,
        },
    )
    .await;
    seed_success(
        &store,
        bob.id,
        provider,
        "other",
        "other",
        SeedUsage {
            input: 10,
            output: 5,
            cost: 42,
        },
    )
    .await;
    let cancelled = store
        .begin_request(alice.id, ProviderProtocol::OpenAI, "alias")
        .await
        .unwrap();
    store
        .finish_request(&cancelled, "cancelled", 0, 0, 10)
        .await
        .unwrap();

    let upstream: Value = get_as(
        &client,
        format!("{base}/api/v1/usage?period=all&group_by=upstream_model"),
        &admin,
    )
    .await
    .json()
    .await
    .unwrap();
    let groups = upstream["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 2, "{groups:?}");
    let served = groups
        .iter()
        .find(|row| row["upstream_model"] == "served-name")
        .unwrap();
    assert_eq!(served["requests"], 1);
    assert_eq!(served["cost_micros"], 900);
    assert!(
        groups.iter().all(|row| row["upstream_model"] != "alias"),
        "the requested alias leaked into the upstream dimension: {groups:?}"
    );
    let by_model: Value = get_as(
        &client,
        format!("{base}/api/v1/usage?period=all&group_by=model"),
        &admin,
    )
    .await
    .json()
    .await
    .unwrap();
    assert!(
        by_model["groups"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["model"] == "alias")
    );
    let upstream_series: Value = get_as(
        &client,
        format!("{base}/api/v1/usage/series?period=all&group_by=upstream_model"),
        &admin,
    )
    .await
    .json()
    .await
    .unwrap();
    assert!(
        upstream_series["series"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["upstream_model"] == "served-name")
    );

    // key_id scopes analytics (cancelled INCLUDED, like unfiltered totals),
    // usage and usage/series consistently.
    let analytics: Value = get_as(
        &client,
        format!("{base}/api/v1/analytics?period=all&key_id={}", alice.id),
        &admin,
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(analytics["requests"], 2);
    assert_eq!(analytics["successful"], 1);
    assert_eq!(analytics["cost_micros"], 900);
    assert_eq!(analytics["by_model"].as_array().unwrap().len(), 1);
    assert_eq!(analytics["by_provider"][0]["requests"], 1);
    assert_eq!(analytics["by_provider_series"][0]["attempts"], 1);
    let usage: Value = get_as(
        &client,
        format!(
            "{base}/api/v1/usage?period=all&group_by=upstream_model&key_id={}",
            alice.id
        ),
        &admin,
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(usage["totals"]["requests"], 1);
    let series: Value = get_as(
        &client,
        format!(
            "{base}/api/v1/usage/series?period=all&group_by=key&key_id={}",
            alice.id
        ),
        &admin,
    )
    .await
    .json()
    .await
    .unwrap();
    let rows = series["series"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["client_key_id"], alice.id);
    assert_eq!(rows[0]["requests"], 1);
    // Unknown key = 404, malformed = 400, on every filtered endpoint.
    for endpoint in ["analytics", "usage", "usage/series"] {
        let missing = get_as(
            &client,
            format!("{base}/api/v1/{endpoint}?key_id=999999"),
            &admin,
        )
        .await;
        assert_eq!(missing.status(), 404, "{endpoint}");
        let malformed = get_as(
            &client,
            format!("{base}/api/v1/{endpoint}?key_id=abc"),
            &admin,
        )
        .await;
        assert_eq!(malformed.status(), 400, "{endpoint}");
    }
}

#[tokio::test]
async fn key_usage_rows_nest_their_called_models() {
    let (base, client, store, _directory, _server, _state) = harness().await;
    bootstrap(&client, &base, "admin-password").await;
    let admin = login_cookie(&client, &base, "admin", "admin-password").await;
    let key = store.create_client_key(key_input("receipt")).await.unwrap();
    let provider = seed_provider(&store, "receipt", &["served-a", "served-b"]).await;
    seed_success(
        &store,
        key.id,
        provider,
        "model-a",
        "served-a",
        SeedUsage {
            input: 100,
            output: 50,
            cost: 900,
        },
    )
    .await;
    seed_success(
        &store,
        key.id,
        provider,
        "model-a",
        "served-a",
        SeedUsage {
            input: 10,
            output: 5,
            cost: 90,
        },
    )
    .await;
    seed_success(
        &store,
        key.id,
        provider,
        "model-b",
        "served-b",
        SeedUsage {
            input: 7,
            output: 3,
            cost: 11,
        },
    )
    .await;
    let usage: Value = get_as(
        &client,
        format!("{base}/api/v1/usage?period=all&group_by=key"),
        &admin,
    )
    .await
    .json()
    .await
    .unwrap();
    let groups = usage["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 1);
    let models = groups[0]["models"].as_array().unwrap();
    assert_eq!(models.len(), 2, "{models:?}");
    assert_eq!(models[0]["model"], "model-a");
    assert_eq!(models[0]["requests"], 2);
    assert_eq!(models[0]["input_tokens"], 110);
    assert_eq!(models[0]["output_tokens"], 55);
    assert_eq!(models[0]["cost_micros"], 990);
    assert_eq!(models[1]["model"], "model-b");
    assert_eq!(models[1]["cost_micros"], 11);
}

#[tokio::test]
async fn analytics_reports_pricing_coverage_and_gateway_wide_coverage() {
    let (base, client, store, _directory, _server, _state) = harness().await;
    bootstrap(&client, &base, "admin-password").await;
    let admin = login_cookie(&client, &base, "admin", "admin-password").await;
    let empty: Value = get_as(
        &client,
        format!("{base}/api/v1/analytics?period=all"),
        &admin,
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(empty["coverage"]["has_usage"], false);
    assert!(empty["coverage"]["first_request_at"].is_null());
    assert!(empty["coverage"]["latest_request_at"].is_null());

    let key = store.create_client_key(key_input("pricing")).await.unwrap();
    let priced = seed_provider(&store, "priced", &["m"]).await;
    let unpriced = seed_provider(&store, "unpriced", &["m"]).await;
    store
        .set_model_price(priced, "m", 1_000_000, 2_000_000, 0, 0)
        .await
        .unwrap();
    let priced_request = seed_success(
        &store,
        key.id,
        priced,
        "m",
        "m",
        SeedUsage {
            input: 100,
            output: 50,
            cost: 200,
        },
    )
    .await;
    seed_success(
        &store,
        key.id,
        unpriced,
        "m",
        "m",
        SeedUsage {
            input: 100,
            output: 50,
            cost: 0,
        },
    )
    .await;
    let failed = store
        .begin_request(key.id, ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store
        .finish_request(&failed, "failed", 0, 0, 10)
        .await
        .unwrap();
    let analytics: Value = get_as(
        &client,
        format!("{base}/api/v1/analytics?period=all"),
        &admin,
    )
    .await
    .json()
    .await
    .unwrap();
    // One served-by-priced-channel request, one unpriced channel, one failed
    // request with no serving attempt. Zero cost alone never means unpriced.
    assert_eq!(analytics["priced_requests"], 1);
    assert_eq!(analytics["unpriced_requests"], 2);
    assert!(
        analytics["previous_totals"].is_null(),
        "period=all has no previous window"
    );
    assert_eq!(analytics["coverage"]["has_usage"], true);
    assert!(analytics["coverage"]["first_request_at"].is_string());
    assert!(analytics["coverage"]["latest_request_at"].is_string());
    // Coverage is gateway-wide: a key filter never narrows it.
    let filtered: Value = get_as(
        &client,
        format!("{base}/api/v1/analytics?period=all&key_id={}", key.id),
        &admin,
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(filtered["coverage"], analytics["coverage"]);
    assert_eq!(filtered["priced_requests"], 1);
    store.delete_provider(priced).await.unwrap();
    assert_eq!(
        store.analytics_for("all", None, None, None).await.unwrap()["priced_requests"],
        1
    );
    store
        .set_model_price(unpriced, "m", 1, 1, 0, 0)
        .await
        .unwrap();
    let rounded = store
        .begin_request(key.id, ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store
        .finish_request_with_cost(&rounded, "success", 1, 0, Some(0), 1, 0, 0)
        .await
        .unwrap();
    let updated = store.analytics_for("all", None, None, None).await.unwrap();
    assert_eq!(updated["priced_requests"], 2);
    assert_eq!(updated["unpriced_requests"], 2);
    assert_eq!(updated["cost_micros"], 200);
    assert_eq!(
        store
            .request_record(&priced_request)
            .await
            .unwrap()
            .unwrap()
            .cost_micros,
        200
    );
    let stale_price = client.post(format!("{base}/api/v1/models/pricing"))
        .header("cookie", &admin)
        .json(&json!({"provider_id":priced,"model":"m","input_price_micros":1,"output_price_micros":1}))
        .send().await.unwrap();
    assert_eq!(stale_price.status(), 400);
}

#[tokio::test]
async fn usage_routing_lists_attempt_chains_and_cooldowns() {
    let (base, client, store, directory, _server, harness_state) = harness().await;
    bootstrap(&client, &base, "admin-password").await;
    let admin = login_cookie(&client, &base, "admin", "admin-password").await;
    let key = store.create_client_key(key_input("routing")).await.unwrap();
    let first = seed_provider(&store, "first", &["m"]).await;
    let second = seed_provider(&store, "second", &["m"]).await;
    // One request that failed over: two hops, the second one served.
    let request = store
        .begin_request(key.id, ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store.set_request_route(&request, "m").await.unwrap();
    for (provider_id, status, error) in [
        (first, "retry", Some("upstream HTTP 503 (chat)")),
        (second, "success", None),
    ] {
        store
            .record_attempt(NewAttempt {
                request_id: &request,
                provider_id: Some(provider_id),
                provider_key_id: Some(provider_id * 10),
                model: "m",
                protocol: None,
                status,
                error,
                input_tokens: 10,
                output_tokens: 5,
                latency_ms: 30,
                bytes_to_upstream: 0,
                bytes_from_upstream: 0,
            })
            .await
            .unwrap();
    }
    store
        .finish_request_with_cost(&request, "success", 10, 5, Some(42), 60, 0, 0)
        .await
        .unwrap();
    store
        .set_request_user_agent(&request, "claude-cli/2.1.0 (external, cli)")
        .await
        .unwrap();
    // A stale request whose END time falls outside the window.
    let stale = store
        .begin_request(key.id, ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store
        .finish_request_with_cost(&stale, "success", 1, 1, Some(1), 10, 0, 0)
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
    sqlx::query("UPDATE requests SET created_at = strftime('%Y-%m-%dT%H:%M:%S+00:00', 'now', '-120 seconds') WHERE id = ?")
        .bind(&stale)
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    // Seed live cooldowns into the SAME AppState the harness server runs, so
    // the session cookie stays valid; a second app() would have its own
    // session store and answer 401.
    harness_state.key_health.lock().await.cooldowns.insert(
        first * 10,
        chrono::Utc::now() + chrono::Duration::seconds(60),
    );
    harness_state
        .key_health
        .lock()
        .await
        .cooldowns
        .insert(-1, chrono::Utc::now() - chrono::Duration::seconds(60));
    let routing_response = get_as(
        &client,
        format!("{base}/api/v1/usage/routing?window=60"),
        &admin,
    )
    .await;
    assert_eq!(routing_response.status(), 200);
    let routing: Value = routing_response.json().await.unwrap();
    assert_eq!(routing["window_seconds"], 60);
    let records = routing["records"].as_array().unwrap();
    assert_eq!(records.len(), 1, "{records:?}");
    let record = &records[0];
    assert_eq!(record["request_id"], request);
    assert_eq!(record["client_key_id"], key.id);
    assert_eq!(record["key_name"], "routing");
    assert_eq!(record["route"], "m");
    assert_eq!(record["status"], "success");
    assert_eq!(record["user_agent"], "claude-cli/2.1.0 (external, cli)");
    let attempts = record["attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0]["provider_id"], first);
    assert_eq!(attempts[0]["provider_key_id"], first * 10);
    assert_eq!(attempts[0]["status"], "retry");
    assert_eq!(attempts[0]["error"], "upstream HTTP 503 (chat)");
    assert_eq!(attempts[1]["provider_id"], second);
    assert_eq!(attempts[1]["status"], "success");
    assert!(attempts[1]["error"].is_null());
    let cooldowns = routing["cooldowns"].as_array().unwrap();
    assert_eq!(cooldowns.len(), 1, "expired cooldown leaked: {cooldowns:?}");
    assert_eq!(cooldowns[0]["provider_key_id"], first * 10);
    assert!(cooldowns[0]["until"].is_string());
    for bad in ["0", "3601", "abc"] {
        let response = get_as(
            &client,
            format!("{base}/api/v1/usage/routing?window={bad}"),
            &admin,
        )
        .await;
        assert_eq!(response.status(), 400, "window={bad}");
    }
}

#[tokio::test]
async fn subsecond_custom_bounds_keep_their_span_and_fractional_rows() {
    let (base, client, store, directory, _server, _state) = harness().await;
    bootstrap(&client, &base, "admin-password").await;
    let admin = login_cookie(&client, &base, "admin", "admin-password").await;
    let key = store
        .create_client_key(key_input("subsecond"))
        .await
        .unwrap();
    let provider = seed_provider(&store, "subsecond", &["m"]).await;
    let request = seed_success(
        &store,
        key.id,
        provider,
        "m",
        "m",
        SeedUsage {
            input: 10,
            output: 5,
            cost: 42,
        },
    )
    .await;
    // A fractional RFC3339 row inside a sub-second span: the floored lower
    // bound keeps it, the ceil'd upper bound keeps it, and the window never
    // collapses to from == to.
    let pool = sqlx::sqlite::SqlitePool::connect(&format!(
        "sqlite://{}",
        directory.path().join("usage-audit.db").display()
    ))
    .await
    .unwrap();
    sqlx::query("UPDATE requests SET created_at = '2020-01-01T00:00:00.500+00:00' WHERE id = ?")
        .bind(&request)
        .execute(&pool)
        .await
        .unwrap();
    let response = get_as(
        &client,
        format!(
            "{base}/api/v1/analytics?period=custom&from=2020-01-01T00:00:00.200Z&to=2020-01-01T00:00:00.800Z"
        ),
        &admin,
    )
    .await;
    assert_eq!(response.status(), 200);
    let analytics: Value = response.json().await.unwrap();
    assert_eq!(analytics["window"]["from"], "2020-01-01T00:00:00+00:00");
    assert_eq!(analytics["window"]["to"], "2020-01-01T00:00:01+00:00");
    assert_eq!(analytics["requests"], 1);
}

#[tokio::test]
async fn inflight_zero_latency_never_drags_the_terminal_mean() {
    let (base, client, store, _directory, _server, _state) = harness().await;
    bootstrap(&client, &base, "admin-password").await;
    let admin = login_cookie(&client, &base, "admin", "admin-password").await;
    let key = store.create_client_key(key_input("latency")).await.unwrap();
    let provider = seed_provider(&store, "latency", &["m"]).await;
    seed_success(
        &store,
        key.id,
        provider,
        "m",
        "m",
        SeedUsage {
            input: 10,
            output: 5,
            cost: 42,
        },
    )
    .await;
    // An in-flight row: `mark_routing` writes latency 0. It counts as an
    // arrival but its placeholder zero must not enter any latency mean.
    let inflight = store
        .begin_request(key.id, ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store.set_request_route(&inflight, "m").await.unwrap();
    store
        .finish_request(&inflight, "routing", 0, 0, 0)
        .await
        .unwrap();
    let analytics: Value = get_as(
        &client,
        format!("{base}/api/v1/analytics?period=all"),
        &admin,
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(analytics["requests"], 2);
    assert_eq!(analytics["latency_ms"], 20.0);
    assert_eq!(analytics["successful_latency_ms"], 20.0);
    assert_eq!(analytics["series"][0]["latency_ms"], 20.0);
}

#[tokio::test]
async fn deleted_provider_keeps_its_usage_without_counting_diagnostics() {
    let (base, client, store, _directory, _server, _state) = harness().await;
    bootstrap(&client, &base, "admin-password").await;
    let admin = login_cookie(&client, &base, "admin", "admin-password").await;
    let key = store
        .create_client_key(key_input("deleted-provider"))
        .await
        .unwrap();
    let provider = seed_provider(&store, "gone", &["m"]).await;
    // One billed success served by the channel that will be deleted.
    seed_success(
        &store,
        key.id,
        provider,
        "m",
        "m",
        SeedUsage {
            input: 100,
            output: 50,
            cost: 200,
        },
    )
    .await;
    // A real failed attempt followed by the request-level budget diagnostic:
    // after deletion both rows have a NULL provider_id, but only the real
    // attempt may enter the deleted-channel aggregate.
    let budgeted = store
        .begin_request(key.id, ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store
        .record_attempt(NewAttempt {
            request_id: &budgeted,
            provider_id: Some(provider),
            provider_key_id: Some(1),
            model: "m",
            protocol: None,
            status: "retry",
            error: Some("upstream HTTP 500 (chat)"),
            input_tokens: 0,
            output_tokens: 0,
            latency_ms: 25,
            bytes_to_upstream: 0,
            bytes_from_upstream: 0,
        })
        .await
        .unwrap();
    store
        .record_attempt(NewAttempt {
            request_id: &budgeted,
            provider_id: None,
            provider_key_id: None,
            model: "m",
            protocol: None,
            status: "failed",
            error: Some(
                "attempt budget exhausted: 1 of 1 attempts used; 1 candidate(s) were not tried",
            ),
            input_tokens: 0,
            output_tokens: 0,
            latency_ms: 0,
            bytes_to_upstream: 0,
            bytes_from_upstream: 0,
        })
        .await
        .unwrap();
    store
        .finish_request(&budgeted, "failed", 0, 0, 25)
        .await
        .unwrap();
    // Diagnostic-only, unrouted and never-attempted rows must not become a
    // deleted-channel group or inflate its aggregates.
    let diagnostic = store
        .begin_request(key.id, ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store
        .record_attempt(NewAttempt {
            request_id: &diagnostic,
            provider_id: None,
            provider_key_id: None,
            model: "m",
            protocol: None,
            status: "failed",
            error: Some(
                "attempt budget exhausted: 0 of 0 attempts used; 1 candidate(s) were not tried",
            ),
            input_tokens: 0,
            output_tokens: 0,
            latency_ms: 0,
            bytes_to_upstream: 0,
            bytes_from_upstream: 0,
        })
        .await
        .unwrap();
    store
        .finish_request(&diagnostic, "failed", 0, 0, 0)
        .await
        .unwrap();
    let unrouted = store
        .begin_request(key.id, ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store
        .finish_request(&unrouted, "no_route", 0, 0, 1)
        .await
        .unwrap();
    let unattempted = store
        .begin_request(key.id, ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store
        .finish_request_with_cost(&unattempted, "success", 1, 1, Some(0), 1, 0, 0)
        .await
        .unwrap();

    let provider_before: Value = get_as(
        &client,
        format!("{base}/api/v1/usage?period=all&group_by=provider"),
        &admin,
    )
    .await
    .json()
    .await
    .unwrap();
    let before_groups = provider_before["groups"].as_array().unwrap();
    assert_eq!(before_groups.len(), 1, "{provider_before}");
    assert_eq!(before_groups[0]["provider_id"], provider);
    assert_eq!(before_groups[0]["provider"], "gone");
    assert_eq!(before_groups[0]["requests"], 1);
    assert_eq!(before_groups[0]["cost_micros"], 200);
    let series_before: Value = get_as(
        &client,
        format!("{base}/api/v1/usage/series?period=all&group_by=provider"),
        &admin,
    )
    .await
    .json()
    .await
    .unwrap();
    let before_rows = series_before["series"].as_array().unwrap();
    assert!(!before_rows.is_empty(), "{series_before}");
    assert!(
        before_rows
            .iter()
            .all(|row| row["provider_id"] == provider && row["provider"] == "gone"),
        "{series_before}"
    );
    let analytics_before: Value = get_as(
        &client,
        format!("{base}/api/v1/analytics?period=all"),
        &admin,
    )
    .await
    .json()
    .await
    .unwrap();
    let before_health = analytics_before["by_provider"].as_array().unwrap();
    assert_eq!(before_health.len(), 1, "{analytics_before}");
    assert_eq!(before_health[0]["provider_id"], provider);
    assert_eq!(before_health[0]["attempts"], 2);
    assert_eq!(before_health[0]["requests"], 2);
    assert_eq!(before_health[0]["successful_attempts"], 1);
    assert_eq!(before_health[0]["successful_requests"], 1);
    let model_before: Value = get_as(
        &client,
        format!("{base}/api/v1/usage?period=all&group_by=model"),
        &admin,
    )
    .await
    .json()
    .await
    .unwrap();
    let key_before: Value = get_as(
        &client,
        format!("{base}/api/v1/usage?period=all&group_by=key"),
        &admin,
    )
    .await
    .json()
    .await
    .unwrap();

    assert!(store.delete_provider(provider).await.unwrap());

    let provider_after: Value = get_as(
        &client,
        format!("{base}/api/v1/usage?period=all&group_by=provider"),
        &admin,
    )
    .await
    .json()
    .await
    .unwrap();
    let after_groups = provider_after["groups"].as_array().unwrap();
    assert_eq!(after_groups.len(), 1, "{provider_after}");
    assert!(after_groups[0]["provider_id"].is_null(), "{provider_after}");
    assert_eq!(after_groups[0]["provider"], "(deleted provider)");
    for field in [
        "requests",
        "successful",
        "input_tokens",
        "output_tokens",
        "cached_tokens",
        "reasoning_tokens",
        "cost_micros",
    ] {
        assert_eq!(
            after_groups[0][field], before_groups[0][field],
            "deleted provider lost {field}: {provider_after}"
        );
    }
    assert_eq!(provider_after["totals"], provider_before["totals"]);
    let series_after: Value = get_as(
        &client,
        format!("{base}/api/v1/usage/series?period=all&group_by=provider"),
        &admin,
    )
    .await
    .json()
    .await
    .unwrap();
    let after_rows = series_after["series"].as_array().unwrap();
    assert!(!after_rows.is_empty(), "{series_after}");
    assert!(
        after_rows
            .iter()
            .all(|row| row["provider_id"].is_null() && row["provider"] == "(deleted provider)"),
        "{series_after}"
    );
    for field in ["requests", "input_tokens", "output_tokens", "cost_micros"] {
        let sum = |rows: &[Value]| {
            rows.iter()
                .map(|row| row[field].as_i64().unwrap())
                .sum::<i64>()
        };
        assert_eq!(
            sum(after_rows),
            sum(before_rows),
            "deleted provider series lost {field}: {series_after}"
        );
    }
    let analytics_after: Value = get_as(
        &client,
        format!("{base}/api/v1/analytics?period=all"),
        &admin,
    )
    .await
    .json()
    .await
    .unwrap();
    let health = analytics_after["by_provider"].as_array().unwrap();
    assert_eq!(
        health.len(),
        1,
        "diagnostics created a provider row: {analytics_after}"
    );
    assert!(health[0]["provider_id"].is_null(), "{analytics_after}");
    assert_eq!(health[0]["attempts"], 2, "only real channel attempts count");
    assert_eq!(health[0]["requests"], 2);
    assert_eq!(health[0]["successful_attempts"], 1);
    assert_eq!(health[0]["successful_requests"], 1);
    let health_series = analytics_after["by_provider_series"].as_array().unwrap();
    assert!(!health_series.is_empty(), "{analytics_after}");
    assert!(
        health_series
            .iter()
            .all(|point| point["provider_id"].is_null()),
        "{analytics_after}"
    );
    assert_eq!(
        health_series
            .iter()
            .map(|point| point["attempts"].as_i64().unwrap())
            .sum::<i64>(),
        2
    );
    assert_eq!(
        health_series
            .iter()
            .map(|point| point["successful_attempts"].as_i64().unwrap())
            .sum::<i64>(),
        1
    );

    // Model and key dimensions keep the same usage across the deletion.
    let model_after: Value = get_as(
        &client,
        format!("{base}/api/v1/usage?period=all&group_by=model"),
        &admin,
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(model_after, model_before);
    let key_after: Value = get_as(
        &client,
        format!("{base}/api/v1/usage?period=all&group_by=key"),
        &admin,
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(key_after, key_before);
}

#[tokio::test]
async fn thinking_level_is_recorded_per_request_and_exposed_on_the_log() {
    let (base, client, store, _directory, _server, _state) = harness().await;
    bootstrap(&client, &base, "admin-password").await;
    let admin = login_cookie(&client, &base, "admin", "admin-password").await;
    let created = store
        .create_client_key(key_input("thinking"))
        .await
        .unwrap();
    let key = &created.plaintext;
    // No route exists, so each request ends as no_route; the thinking control
    // of the request itself is still recorded.
    // OpenAI effort.
    client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(key)
        .json(&json!({"model":"missing","reasoning_effort":"high","messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    // Anthropic budget -> level.
    client
        .post(format!("{base}/v1/messages"))
        .header("x-api-key", key)
        .header("anthropic-version", "2023-06-01")
        .json(&json!({"model":"missing","max_tokens":64,"thinking":{"type":"enabled","budget_tokens":2048},"messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    // Gemini thinking level.
    client
        .post(format!("{base}/v1beta/models/missing:generateContent"))
        .header("x-goog-api-key", key)
        .json(&json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}],"generationConfig":{"thinkingConfig":{"thinkingLevel":"LOW"}}}))
        .send()
        .await
        .unwrap();
    // Persistent reasoning carries no `reasoning.effort`; it is its own level.
    client
        .post(format!("{base}/v1/responses"))
        .bearer_auth(key)
        .json(&json!({
            "model":"missing",
            "input":"hi",
            "reasoning":{"experimental":{"persistent":{"deadline":"24h"}}},
            "tools":[{"type":"clock"}]
        }))
        .send()
        .await
        .unwrap();
    // No thinking control -> nothing recorded.
    client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(key)
        .json(&json!({"model":"missing","messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    let rows: Vec<Value> = get_as(&client, format!("{base}/api/v1/requests"), &admin)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(rows.len(), 5);
    let levels: Vec<Option<&str>> = rows
        .iter()
        .map(|row| row["reasoning_effort"].as_str())
        .collect();
    assert_eq!(
        levels.iter().filter(|level| **level == Some("low")).count(),
        2
    );
    assert!(levels.contains(&Some("high")));
    assert!(levels.contains(&Some("persistent")));
    assert!(levels.contains(&None));
}

#[tokio::test]
async fn analytics_fields_select_sections_and_reject_unknown_names() {
    let (base, client, store, _directory, _server, _state) = harness().await;
    bootstrap(&client, &base, "admin-password").await;
    let admin = login_cookie(&client, &base, "admin", "admin-password").await;
    let created = store.create_client_key(key_input("ops")).await.unwrap();
    let provider = seed_provider(&store, "fields-provider", &["demo-model"]).await;
    seed_success(
        &store,
        created.id,
        provider,
        "demo-model",
        "demo-model",
        SeedUsage {
            input: 10,
            output: 5,
            cost: 0,
        },
    )
    .await;

    let lean = get_as(
        &client,
        format!("{base}/api/v1/analytics?period=all&fields=totals,coverage"),
        &admin,
    )
    .await;
    assert_eq!(lean.status(), 200);
    let lean: Value = lean.json().await.unwrap();
    assert_eq!(lean["requests"], 1);
    assert!(lean["coverage"]["has_usage"].as_bool().unwrap());
    assert_eq!(lean["window"]["bucket_seconds"], 86400);
    for absent in [
        "series",
        "by_model",
        "by_provider",
        "by_provider_series",
        "by_route",
        "previous_totals",
    ] {
        assert!(lean.get(absent).is_none(), "{absent} must not be computed");
    }

    let bad = get_as(
        &client,
        format!("{base}/api/v1/analytics?period=all&fields=totals,bogus"),
        &admin,
    )
    .await;
    assert_eq!(bad.status(), 400);

    let series_only = get_as(
        &client,
        format!("{base}/api/v1/analytics?period=all&fields=series"),
        &admin,
    )
    .await;
    let series_only: Value = series_only.json().await.unwrap();
    assert!(series_only.get("requests").is_none());
    assert!(series_only["series"].is_array());
}

#[tokio::test]
async fn activity_calendar_covers_the_monday_first_year_only() {
    use chrono::Datelike;
    let (base, client, store, directory, _server, _state) = harness().await;
    bootstrap(&client, &base, "admin-password").await;
    let admin = login_cookie(&client, &base, "admin", "admin-password").await;
    let created = store.create_client_key(key_input("ops")).await.unwrap();
    let provider = seed_provider(&store, "calendar-provider", &["demo-model"]).await;
    seed_success(
        &store,
        created.id,
        provider,
        "demo-model",
        "demo-model",
        SeedUsage {
            input: 3,
            output: 2,
            cost: 0,
        },
    )
    .await;
    let now = chrono::Utc::now();
    let monday =
        now.date_naive() - chrono::Duration::days(i64::from(now.weekday().num_days_from_monday()));
    let start = monday - chrono::Duration::days(52 * 7);
    let outside = start - chrono::Duration::days(7);
    let old = seed_success(
        &store,
        created.id,
        provider,
        "demo-model",
        "demo-model",
        SeedUsage {
            input: 1,
            output: 1,
            cost: 0,
        },
    )
    .await;
    // Backdate in the SAME RFC3339 shape `begin_request` writes.
    let pool = sqlx::sqlite::SqlitePool::connect(&format!(
        "sqlite://{}",
        directory.path().join("usage-audit.db").display()
    ))
    .await
    .unwrap();
    sqlx::query("UPDATE requests SET created_at = ? WHERE id = ?")
        .bind(format!("{}T12:00:00+00:00", outside.format("%Y-%m-%d")))
        .bind(&old)
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;

    let response = get_as(&client, format!("{base}/api/v1/analytics/activity"), &admin).await;
    assert_eq!(response.status(), 200);
    let calendar: Value = response.json().await.unwrap();
    assert_eq!(
        calendar["window"]["from"],
        format!("{}T00:00:00+00:00", start.format("%Y-%m-%d")).as_str()
    );
    assert_eq!(calendar["window"]["bucket_seconds"], 86400);
    let series = calendar["series"].as_array().unwrap();
    let inside = series
        .iter()
        .map(|row| row["requests"].as_i64().unwrap())
        .sum::<i64>();
    assert_eq!(inside, 1, "only today's request lies in the calendar");
    let outside_day = outside.format("%Y-%m-%d").to_string();
    assert!(
        !series
            .iter()
            .any(|row| row["time"].as_str().unwrap().starts_with(&outside_day))
    );
}

#[tokio::test]
async fn all_time_queries_validate_parameters_before_using_the_cache() {
    let (base, client, _store, _directory, _server, _state) =
        harness_with(Default::default()).await;
    bootstrap(&client, &base, "admin-password").await;
    let admin = login_cookie(&client, &base, "admin", "admin-password").await;
    for path in ["usage", "usage/series"] {
        let url = format!("{base}/api/v1/{path}?period=all&group_by=unknown");
        for _ in 0..2 {
            assert_eq!(
                get_as(&client, url.clone(), &admin).await.status(),
                400,
                "{path}"
            );
        }
    }
    for path in ["usage", "usage/series", "analytics"] {
        let url = format!("{base}/api/v1/{path}?period=all");
        assert_eq!(get_as(&client, url.clone(), &admin).await.status(), 200);
        // Bounds are invalid for 'all' and are absent from the warm cache key.
        for bound in ["from", "to"] {
            let bad = format!("{url}&{bound}=2025-01-20T10:20:00Z");
            assert_eq!(
                get_as(&client, bad, &admin).await.status(),
                400,
                "{path} {bound}"
            );
        }
    }
}

#[tokio::test]
async fn all_time_reads_are_cached_for_the_ttl_while_windowed_reads_stay_exact() {
    let (base, client, store, _directory, _server, _state) = harness_with(
        sepia_gateway::analytics_cache::AllTimeCache::shared(std::time::Duration::from_millis(300)),
    )
    .await;
    bootstrap(&client, &base, "admin-password").await;
    let admin = login_cookie(&client, &base, "admin", "admin-password").await;
    let created = store.create_client_key(key_input("ops")).await.unwrap();
    let provider = seed_provider(&store, "cache-provider", &["demo-model"]).await;
    let seed = || {
        seed_success(
            &store,
            created.id,
            provider,
            "demo-model",
            "demo-model",
            SeedUsage {
                input: 1,
                output: 1,
                cost: 0,
            },
        )
    };
    seed().await;
    let count =
        |value: &Value, pointer: &str| value.pointer(pointer).and_then(Value::as_i64).unwrap();

    let first = get_as(
        &client,
        format!("{base}/api/v1/analytics?period=all"),
        &admin,
    )
    .await;
    assert_eq!(count(&first.json::<Value>().await.unwrap(), "/requests"), 1);
    let usage_first = get_as(
        &client,
        format!("{base}/api/v1/usage?period=all&group_by=key"),
        &admin,
    )
    .await;
    assert_eq!(
        usage_first.json::<Value>().await.unwrap()["totals"]["requests"],
        1
    );
    let series_first = get_as(
        &client,
        format!("{base}/api/v1/usage/series?period=all&group_by=key"),
        &admin,
    )
    .await;
    assert_eq!(
        series_first.json::<Value>().await.unwrap()["series"][0]["requests"],
        1
    );

    // A new request lands; the all-time reads still answer from the cache.
    seed().await;
    let cached = get_as(
        &client,
        format!("{base}/api/v1/analytics?period=all"),
        &admin,
    )
    .await;
    assert_eq!(
        count(&cached.json::<Value>().await.unwrap(), "/requests"),
        1
    );
    let usage_cached = get_as(
        &client,
        format!("{base}/api/v1/usage?period=all&group_by=key"),
        &admin,
    )
    .await;
    assert_eq!(
        usage_cached.json::<Value>().await.unwrap()["totals"]["requests"],
        1
    );
    let series_cached = get_as(
        &client,
        format!("{base}/api/v1/usage/series?period=all&group_by=key"),
        &admin,
    )
    .await;
    assert_eq!(
        series_cached.json::<Value>().await.unwrap()["series"][0]["requests"],
        1
    );

    // A bounded window is never cached: it sees the new row at once.
    let windowed = get_as(
        &client,
        format!("{base}/api/v1/analytics?period=24%20hours"),
        &admin,
    )
    .await;
    assert_eq!(
        count(&windowed.json::<Value>().await.unwrap(), "/requests"),
        2
    );

    // After the TTL the next reader recomputes.
    tokio::time::sleep(std::time::Duration::from_millis(450)).await;
    let refreshed = get_as(
        &client,
        format!("{base}/api/v1/analytics?period=all"),
        &admin,
    )
    .await;
    assert_eq!(
        count(&refreshed.json::<Value>().await.unwrap(), "/requests"),
        2
    );
    let usage_refreshed = get_as(
        &client,
        format!("{base}/api/v1/usage?period=all&group_by=key"),
        &admin,
    )
    .await;
    assert_eq!(
        usage_refreshed.json::<Value>().await.unwrap()["totals"]["requests"],
        2
    );
}

/// `provider` matches only the provider that finally served a request;
/// `provider_attempted=1` also matches requests that tried the provider and
/// failed there, which is how a failing channel is located (issue #25).
#[tokio::test]
async fn request_provider_filter_can_include_attempted_providers() {
    let (base, client, store, _directory, _server, _state) = harness().await;
    bootstrap(&client, &base, "admin-password").await;
    let admin = login_cookie(&client, &base, "admin", "admin-password").await;
    let key = store.create_client_key(key_input("ops")).await.unwrap();
    let alpha = seed_provider(&store, "alpha", &["m"]).await;
    let beta = seed_provider(&store, "beta", &["m"]).await;
    let mut ids = Vec::new();
    // alpha failed with no fallback; alpha failed and beta served; alpha served.
    for (tried, served) in [
        (Some(alpha), None),
        (Some(alpha), Some(beta)),
        (Some(alpha), Some(alpha)),
    ] {
        let request = store
            .begin_request(key.id, ProviderProtocol::OpenAI, "m")
            .await
            .unwrap();
        if let Some(tried) = tried {
            store
                .record_attempt(NewAttempt {
                    request_id: &request,
                    provider_id: Some(tried),
                    provider_key_id: None,
                    model: "m",
                    protocol: None,
                    status: "retry",
                    error: Some("upstream HTTP 500 (chat)"),
                    input_tokens: 0,
                    output_tokens: 0,
                    latency_ms: 3,
                    bytes_to_upstream: 0,
                    bytes_from_upstream: 0,
                })
                .await
                .unwrap();
        }
        match served {
            None => store
                .finish_request(&request, "failed", 0, 0, 3)
                .await
                .unwrap(),
            Some(provider) => {
                store
                    .record_attempt(NewAttempt {
                        request_id: &request,
                        provider_id: Some(provider),
                        provider_key_id: None,
                        model: "m",
                        protocol: None,
                        status: "success",
                        error: None,
                        input_tokens: 1,
                        output_tokens: 1,
                        latency_ms: 9,
                        bytes_to_upstream: 0,
                        bytes_from_upstream: 0,
                    })
                    .await
                    .unwrap();
                store
                    .finish_request_with_cost(&request, "success", 1, 1, None, 9, 0, 0)
                    .await
                    .unwrap();
            }
        }
        ids.push(request);
    }
    for (query, expected) in [
        ("provider=alpha", vec![ids[2].as_str()]),
        (
            "provider=alpha&provider_attempted=1",
            vec![ids[0].as_str(), ids[1].as_str(), ids[2].as_str()],
        ),
        ("provider=beta&provider_attempted=1", vec![ids[1].as_str()]),
        (
            "provider=alpha&provider_attempted=1&status=failed",
            vec![ids[0].as_str()],
        ),
        ("provider=alpha&status=failed", vec![]),
    ] {
        let page: Value = get_as(
            &client,
            format!("{base}/api/v1/requests?page=1&page_size=25&{query}"),
            &admin,
        )
        .await
        .json()
        .await
        .unwrap();
        let mut got: Vec<&str> = page["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].as_str().unwrap())
            .collect();
        got.sort();
        let mut expected = expected;
        expected.sort();
        assert_eq!(got, expected, "{query}");
    }
}

/// Key names are not unique (issue #26): `key_id` selects exactly one key's
/// requests even when another key shares its name, stacks with the other
/// filters, and rejects malformed or unknown ids like the analytics scope.
#[tokio::test]
async fn request_key_filter_separates_same_named_keys() {
    let (base, client, store, _directory, _server, _state) = harness().await;
    bootstrap(&client, &base, "admin-password").await;
    let admin = login_cookie(&client, &base, "admin", "admin-password").await;
    let first = store.create_client_key(key_input("ops")).await.unwrap();
    let second = store.create_client_key(key_input("ops")).await.unwrap();
    let first_success = store
        .begin_request(first.id, ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store
        .finish_request(&first_success, "success", 1, 1, 5)
        .await
        .unwrap();
    let first_failed = store
        .begin_request(first.id, ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store
        .finish_request(&first_failed, "failed", 0, 0, 5)
        .await
        .unwrap();
    let second_success = store
        .begin_request(second.id, ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store
        .finish_request(&second_success, "success", 1, 1, 5)
        .await
        .unwrap();
    // `key_id` alone enters the paginated branch; no page parameters needed.
    for (query, expected) in [
        (
            format!("key_id={}", first.id),
            vec![first_success.as_str(), first_failed.as_str()],
        ),
        (
            format!("key_id={}", second.id),
            vec![second_success.as_str()],
        ),
        (
            format!("key_id={}&status=failed", first.id),
            vec![first_failed.as_str()],
        ),
        (
            format!("key_id={}&status=success", first.id),
            vec![first_success.as_str()],
        ),
        // The name search matches BOTH same-named keys; the id filter wins.
        (
            format!("key_id={}&search=ops", second.id),
            vec![second_success.as_str()],
        ),
    ] {
        let page: Value = get_as(&client, format!("{base}/api/v1/requests?{query}"), &admin)
            .await
            .json()
            .await
            .unwrap();
        let mut got: Vec<&str> = page["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].as_str().unwrap())
            .collect();
        got.sort();
        let mut expected = expected;
        expected.sort();
        assert_eq!(got, expected, "{query}");
    }
    let malformed = get_as(
        &client,
        format!("{base}/api/v1/requests?key_id=abc"),
        &admin,
    )
    .await;
    assert_eq!(malformed.status(), 400);
    assert_eq!(
        malformed.json::<Value>().await.unwrap()["error"]["message"],
        "key_id must be an integer"
    );
    let missing = get_as(
        &client,
        format!("{base}/api/v1/requests?key_id=999999"),
        &admin,
    )
    .await;
    assert_eq!(missing.status(), 404);
    assert_eq!(
        missing.json::<Value>().await.unwrap()["error"]["message"],
        "client key not found"
    );
}
