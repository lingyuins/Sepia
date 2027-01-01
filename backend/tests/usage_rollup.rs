//! The hourly usage rollup (`backend/src/rollup.rs`): windowed aggregates are
//! read from the rollup, a closed hour that still held an in-flight request is
//! re-aggregated once that request finishes, a details retention prune keeps
//! the statistics (issue #34), `stats_retention_days` trims them independently,
//! and a full clear empties the rollup with the requests.
use chrono::DurationRound;
use sepia_gateway::{
    KeyStore, NewProvider, ProviderProtocol, Store, UpsertClientKey,
    server::{AppState, app},
};
use serde_json::{Value, json};
use tokio::net::TcpListener;

/// The SQLite file behind the gateway, opened with a second pool so the test
/// can write request rows the gateway's own API never writes (backdated,
/// still in flight inside an already closed hour).
async fn sqlite_pool(path: &std::path::Path) -> sqlx::SqlitePool {
    let url = format!("sqlite://{}", path.display().to_string().replace('\\', "/"));
    sqlx::SqlitePool::connect(&url).await.unwrap()
}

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

/// The gateway's SQLite file lives inside a `TempDir` that the caller must
/// keep alive for as long as the database is read: dropping it deletes the
/// directory, and on Unix the unlink succeeds even while the pools hold the
/// file open.
async fn harness() -> (
    String,
    reqwest::Client,
    Store,
    std::path::PathBuf,
    tempfile::TempDir,
    tokio::task::JoinHandle<std::io::Result<()>>,
    AppState,
) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("usage-rollup.db");
    let store = Store::connect(&path).await.unwrap();
    let state = AppState {
        store: store.clone(),
        all_time_cache: sepia_gateway::analytics_cache::AllTimeCache::disabled(),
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
        path,
        directory,
        server,
        state,
    )
}

async fn bootstrap_and_login(client: &reqwest::Client, base: &str) -> String {
    let response = client
        .post(format!("{base}/api/v1/auth/bootstrap"))
        .json(&json!({"username":"admin","password":"admin-password","token":"test"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let response = client
        .post(format!("{base}/api/v1/auth/login"))
        .json(&json!({"username":"admin","password":"admin-password"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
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

/// A request row written directly with an arbitrary `created_at`, so the
/// test can place rows in hours that are already closed.
async fn backdated(
    pool: &sqlx::SqlitePool,
    id: &str,
    key: i64,
    status: &str,
    created_at: chrono::DateTime<chrono::Utc>,
) {
    sqlx::query(
        "INSERT INTO requests (id, client_key_id, protocol, model, status, input_tokens, output_tokens, cost_micros, latency_ms, created_at, route, priced) VALUES (?, ?, 'openai', 'm', ?, 10, 5, 7, 30, ?, 'm', 1)",
    )
    .bind(id)
    .bind(key)
    .bind(status)
    .bind(created_at.to_rfc3339())
    .execute(pool)
    .await
    .unwrap();
}

/// The serving attempt's upstream model, as `SERVED_MODEL` resolves it.
async fn served_model(pool: &sqlx::SqlitePool, id: &str) -> Option<String> {
    sqlx::query_scalar::<_, Option<String>>(
        "SELECT model FROM attempts WHERE request_id = ? AND status IN ('success', 'streaming') ORDER BY id DESC LIMIT 1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
    .flatten()
}

async fn analytics(client: &reqwest::Client, base: &str, cookie: &str) -> Value {
    client
        .get(format!("{base}/api/v1/analytics?period=all"))
        .header("cookie", cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

#[tokio::test]
async fn closed_hours_follow_the_requests_that_were_still_in_flight_inside_them() {
    let (base, client, store, path, _directory, _server, _state) = harness().await;
    let cookie = bootstrap_and_login(&client, &base).await;
    let key = store.create_client_key(key_input("rollup")).await.unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "rollup-provider".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: "http://127.0.0.1:9/v1".into(),
                models: vec!["m".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "upstream-secret",
            &[],
            &KeyStore::testing(),
        )
        .await
        .unwrap();
    // A finished request two hours back (a closed hour) and one that is still
    // in flight there.
    let pool = sqlite_pool(&path).await;
    let two_hours_ago = chrono::Utc::now() - chrono::Duration::hours(2);
    backdated(&pool, "finished", key.id, "success", two_hours_ago).await;
    sqlx::query("INSERT INTO attempts (request_id, provider_id, model, status, latency_ms, created_at) VALUES ('finished', ?, 'm', 'success', 30, ?)")
        .bind(provider.id)
        .bind(two_hours_ago.to_rfc3339())
        .execute(&pool)
        .await
        .unwrap();
    backdated(&pool, "inflight", key.id, "pending", two_hours_ago).await;
    // The background pass rolls the closed hours the read left to it; the
    // one holding the in-flight request is remembered for re-aggregation.
    while store.maintain_usage_rollup_step().await.unwrap() {}

    let first = analytics(&client, &base, &cookie).await;
    assert_eq!(first["requests"], 2, "{first}");
    assert_eq!(first["in_flight"], 1);
    assert_eq!(first["successful"], 1);
    assert_eq!(first["series"][0]["requests"], 2);
    assert_eq!(first["by_provider"][0]["attempts"], 1);

    // The in-flight request finishes an hour later: the closed hour it lives
    // in is re-aggregated by the next read.
    sqlx::query("UPDATE requests SET status = 'success' WHERE id = 'inflight'")
        .execute(&pool)
        .await
        .unwrap();
    let dirty: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM usage_hourly_dirty")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        dirty, 1,
        "the hour with the in-flight request is remembered"
    );
    let second = analytics(&client, &base, &cookie).await;
    assert_eq!(second["in_flight"], 0, "{second}");
    assert_eq!(second["successful"], 2);
    assert_eq!(second["requests"], 2);
    let usage = client
        .get(format!(
            "{base}/api/v1/usage?period=24%20hours&group_by=key"
        ))
        .header("cookie", cookie)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(usage["totals"]["requests"], 2, "{usage}");
    assert_eq!(usage["groups"][0]["successful"], 2);
}

#[tokio::test]
async fn custom_analytics_keeps_partial_hours_inside_each_window() {
    use chrono::{TimeZone, Utc};

    let (base, client, store, path, _directory, _server, _state) = harness().await;
    let cookie = bootstrap_and_login(&client, &base).await;
    let key = store.create_client_key(key_input("custom")).await.unwrap();
    let pool = sqlite_pool(&path).await;
    for minute in [5, 15, 25] {
        let at = Utc.with_ymd_and_hms(2025, 1, 20, 10, minute, 0).unwrap();
        backdated(&pool, &format!("r{minute}"), key.id, "success", at).await;
    }

    let scope = format!("&key_id={}", key.id);
    for (from, to, filter, expected) in [
        ("10:20", "10:30", "", (1, 1, 1)),
        ("10:20", "10:30", scope.as_str(), (1, 1, 1)),
        ("10:20", "11:00", "", (1, 2, 1)),
        ("10:20", "11:05", "", (1, 2, 1)),
        // The shared boundary belongs to the current window, and 'to' is excluded.
        ("10:15", "10:25", "", (1, 1, 1)),
    ] {
        let window = format!("from=2025-01-20T{from}:00Z&to=2025-01-20T{to}:00Z{filter}");
        let response = client
            .get(format!("{base}/api/v1/analytics?period=custom&{window}"))
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{window}");
        let body: Value = response.json().await.unwrap();
        let current = body["requests"].as_i64().unwrap();
        let previous = body["previous_totals"]["requests"].as_i64().unwrap();
        let series: i64 = body["series"]
            .as_array()
            .unwrap()
            .iter()
            .map(|point| point["requests"].as_i64().unwrap())
            .sum();
        assert_eq!((current, previous, series), expected, "{window}");
    }
}

#[tokio::test]
async fn dirty_hour_exposes_settled_cost_while_another_request_is_in_flight() {
    use chrono::{Duration, DurationRound, Utc};

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("in-flight.db");
    let store = Store::connect(&path).await.unwrap();
    let pool = sqlite_pool(&path).await;
    let key = store.create_client_key(key_input("client")).await.unwrap();
    let hour = Utc::now().duration_trunc(Duration::hours(1)).unwrap() - Duration::hours(2);
    for id in ["finished", "pending"] {
        store
            .begin_request_with_id(id, key.id, ProviderProtocol::OpenAI, "m")
            .await
            .unwrap();
    }
    sqlx::query("UPDATE requests SET created_at = ?")
        .bind((hour + Duration::minutes(5)).to_rfc3339())
        .execute(&pool)
        .await
        .unwrap();
    while store.maintain_usage_rollup_step().await.unwrap() {}
    store
        .finish_request_with_cost("finished", "success", 1, 1, Some(37), 10, 0, 0)
        .await
        .unwrap();

    let from = hour.to_rfc3339();
    let to = (hour + Duration::hours(1)).to_rfc3339();
    let totals = store
        .analytics_for("custom", Some(&from), Some(&to), None)
        .await
        .unwrap();
    assert_eq!(totals["successful"], 1);
    assert_eq!(totals["in_flight"], 1);
    assert_eq!(totals["cost_micros"], 37);
    let usage = store
        .usage_for("custom", "key", Some(&from), Some(&to), None)
        .await
        .unwrap();
    assert_eq!(usage["groups"][0]["client_key_id"], key.id);
    assert_eq!(usage["groups"][0]["cost_micros"], 37);
}

async fn check_dirty_hours_beyond_limit(settle_all: bool) {
    use chrono::{Duration, DurationRound, Utc};

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("many-dirty.db");
    let store = Store::connect(&path).await.unwrap();
    let pool = sqlite_pool(&path).await;
    let key = store.create_client_key(key_input("client")).await.unwrap();
    let end = Utc::now().duration_trunc(Duration::hours(1)).unwrap() - Duration::hours(1);
    let first = end - Duration::hours(65);
    for i in 0..65 {
        let at = first + Duration::hours(i) + Duration::minutes(5);
        backdated(&pool, &i.to_string(), key.id, "pending", at).await;
    }
    while store.maintain_usage_rollup_step().await.unwrap() {}
    let dirty = || async {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM usage_hourly_dirty")
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    assert_eq!(dirty().await, 65);
    store
        .finish_request_with_cost("64", "success", 1, 1, Some(37), 10, 0, 0)
        .await
        .unwrap();

    if settle_all {
        sqlx::query(
            "UPDATE requests SET status = 'success', cost_micros = 1 WHERE status = 'pending'",
        )
        .execute(&pool)
        .await
        .unwrap();
    }
    let to = end.to_rfc3339();
    let wide = store
        .usage_for(
            "custom",
            "model",
            Some(&first.to_rfc3339()),
            Some(&to),
            None,
        )
        .await
        .unwrap();
    let earlier = if settle_all { 64 } else { 0 };
    assert_eq!(wide["totals"]["requests"], earlier + 1);
    assert_eq!(wide["totals"]["cost_micros"], earlier + 37);
    assert_eq!(dirty().await, 65 - earlier);
    // Only the requested hour should compete for the repair budget.
    let from = (end - Duration::hours(1)).to_rfc3339();
    let last = store
        .usage_for("custom", "model", Some(&from), Some(&to), None)
        .await
        .unwrap();
    assert_eq!(last["totals"]["requests"], 1);
    assert_eq!(last["totals"]["cost_micros"], 37);
    assert_eq!(dirty().await, 64 - earlier);
}

#[tokio::test]
async fn dirty_hour_after_sixty_four_in_flight_hours_is_visible_and_repaired_in_its_own_window() {
    check_dirty_hours_beyond_limit(false).await;
}

#[tokio::test]
async fn dirty_hour_beyond_the_repair_limit_counts_even_if_all_requests_settled() {
    check_dirty_hours_beyond_limit(true).await;
}

#[tokio::test]
async fn rolled_windows_return_the_same_numbers_as_the_raw_request_rows() {
    use sqlx::Row;
    use std::collections::{BTreeMap, BTreeSet, HashMap};

    let (base, client, store, path, _directory, _server, _state) = harness().await;
    let cookie = bootstrap_and_login(&client, &base).await;
    let mut keys = Vec::new();
    for name in ["k-one", "k-two", "k-three"] {
        keys.push(store.create_client_key(key_input(name)).await.unwrap().id);
    }
    let mut providers = Vec::new();
    for name in ["p-one", "p-two"] {
        providers.push(
            store
                .create_provider(
                    NewProvider {
                        name: name.into(),
                        protocol: ProviderProtocol::OpenAI,
                        endpoint: "http://127.0.0.1:9/v1".into(),
                        models: vec!["m0".into(), "m1".into()],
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
                .id,
        );
    }
    let pool = sqlite_pool(&path).await;
    let yesterday = chrono::Utc::now()
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc()
        - chrono::Duration::days(2);
    let from = (yesterday - chrono::Duration::hours(3))
        .format("%Y-%m-%dT%H:%M:%S+00:00")
        .to_string();
    // Ends inside the current day: the window has partial hours/days at both
    // ends and whole days in the middle.
    let to_time = chrono::Utc::now() - chrono::Duration::hours(1);
    let to = to_time.format("%Y-%m-%dT%H:%M:%S+00:00").to_string();
    // Rows across three days, including legacy empty-model rows resolved by
    // their serving attempt, failovers, cancelled rows and an in-flight row.
    let statuses = [
        "success",
        "success",
        "failed",
        "cancelled",
        "pending",
        "success",
    ];
    let mut seq = 0usize;
    for day in 0..3i64 {
        for hour in [0i64, 3, 7, 12, 15, 19, 23] {
            for _variant in 0..2usize {
                seq += 1;
                let created =
                    yesterday + chrono::Duration::days(day) + chrono::Duration::hours(hour);
                let status = statuses[seq % statuses.len()];
                let key = keys[seq % keys.len()];
                let legacy = seq.is_multiple_of(7);
                let model = ["m0", "m1", "m2"][seq % 3];
                let id = format!("r-{seq}");
                sqlx::query(
                    "INSERT INTO requests (id, client_key_id, protocol, model, status, input_tokens, output_tokens, cost_micros, latency_ms, created_at, route, priced, first_byte_ms) VALUES (?, ?, 'openai', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(&id)
                .bind(key)
                .bind(if legacy { "" } else { model })
                .bind(status)
                .bind(100 + seq as i64)
                .bind(10 + seq as i64)
                .bind(500 + (seq as i64 * 13))
                .bind(50 + seq as i64)
                .bind(created.to_rfc3339())
                .bind(if seq.is_multiple_of(4) { "r2" } else { "r1" })
                .bind(if seq.is_multiple_of(5) { 0i64 } else { 1i64 })
                .bind(if status == "success" { Some(20 + seq as i64) } else { None })
                .execute(&pool)
                .await
                .unwrap();
                if status == "no_route" {
                    continue;
                }
                let provider = providers[seq % providers.len()];
                let attempt_status = if status == "success" {
                    if seq.is_multiple_of(3) {
                        "retry"
                    } else {
                        "success"
                    }
                } else {
                    "failed"
                };
                sqlx::query(
                    "INSERT INTO attempts (request_id, provider_id, model, status, error, latency_ms, created_at) VALUES (?, ?, ?, ?, ?, 15, ?)",
                )
                .bind(&id)
                .bind(provider)
                .bind(model)
                .bind(attempt_status)
                .bind(if attempt_status == "success" { None } else { Some("upstream HTTP 500 (chat)") })
                .bind(created.to_rfc3339())
                .execute(&pool)
                .await
                .unwrap();
                if status == "success" && attempt_status != "success" {
                    // A failover leg on the other provider succeeds.
                    sqlx::query(
                        "INSERT INTO attempts (request_id, provider_id, model, status, latency_ms, created_at) VALUES (?, ?, ?, 'success', 25, ?)",
                    )
                    .bind(&id)
                    .bind(providers[(seq + 1) % providers.len()])
                    .bind(model)
                    .bind((created + chrono::Duration::seconds(1)).to_rfc3339())
                    .execute(&pool)
                    .await
                    .unwrap();
                }
            }
        }
    }
    // Roll every closed hour the way the background task does.
    while store.maintain_usage_rollup_step().await.unwrap() {}
    let rolled_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM usage_hourly")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(rolled_rows > 0);

    // Expected values, folded in Rust from the raw rows.
    struct Raw {
        id: String,
        status: String,
        model: String,
        key: Option<i64>,
        route: Option<String>,
        input: i64,
        output: i64,
        cost: i64,
        latency: i64,
        priced: bool,
        created: String,
    }
    let rows: Vec<Raw> = sqlx::query(
        "SELECT id, status, model, client_key_id, route, input_tokens, output_tokens, cost_micros, latency_ms, priced, created_at FROM requests WHERE created_at >= ? AND created_at < ?",
    )
    .bind(&from)
    .bind(&to)
    .fetch_all(&pool)
    .await
    .unwrap()
    .into_iter()
    .map(|row| Raw {
        id: row.get("id"),
        status: row.get("status"),
        model: row.get("model"),
        key: row.get("client_key_id"),
        route: row.get("route"),
        input: row.get("input_tokens"),
        output: row.get("output_tokens"),
        cost: row.get("cost_micros"),
        latency: row.get("latency_ms"),
        priced: row.get::<Option<i64>, _>("priced").unwrap_or(0) == 1,
        created: row.get("created_at"),
    })
        .collect();

    let window = format!(
        "period=custom&from={}&to={}",
        from.replace(':', "%3A").replace('+', "%2B"),
        to.replace(':', "%3A").replace('+', "%2B")
    );
    let read = |path: String, cookie: String| {
        let client = client.clone();
        let base = base.clone();
        async move {
            client
                .get(format!("{base}{path}"))
                .header("cookie", cookie)
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        }
    };
    let analytics = read(format!("/api/v1/analytics?{window}"), cookie.clone()).await;
    assert_eq!(
        analytics["requests"].as_i64().unwrap() as usize,
        rows.len(),
        "{analytics}"
    );
    assert_eq!(
        analytics["successful"].as_i64().unwrap() as usize,
        rows.iter().filter(|row| row.status == "success").count()
    );
    assert_eq!(
        analytics["in_flight"].as_i64().unwrap() as usize,
        rows.iter().filter(|row| row.status == "pending").count()
    );
    assert_eq!(
        analytics["input_tokens"].as_i64().unwrap(),
        rows.iter().map(|row| row.input).sum::<i64>()
    );
    assert_eq!(
        analytics["output_tokens"].as_i64().unwrap(),
        rows.iter().map(|row| row.output).sum::<i64>()
    );
    // Route section: every non-empty route, all statuses.
    let mut routes: BTreeMap<String, i64> = BTreeMap::new();
    for row in &rows {
        if let Some(route) = &row.route {
            *routes.entry(route.clone()).or_default() += 1;
        }
    }
    let wire_routes: BTreeMap<String, i64> = analytics["by_route"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            (
                entry["route"].as_str().unwrap().to_string(),
                entry["requests"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(wire_routes, routes, "route counts match");
    // Mean terminal latency: sums and counts over terminal rows.
    let terminal: Vec<&Raw> = rows
        .iter()
        .filter(|row| row.status != "pending" && row.status != "routing")
        .collect();
    let mean_latency =
        terminal.iter().map(|row| row.latency).sum::<i64>() as f64 / terminal.len() as f64;
    assert!(
        (analytics["latency_ms"].as_f64().unwrap() - mean_latency).abs() < 1e-9,
        "latency mean {mean_latency} vs {analytics}"
    );
    assert_eq!(
        analytics["cost_micros"].as_i64().unwrap(),
        rows.iter().map(|row| row.cost).sum::<i64>()
    );
    assert_eq!(
        analytics["priced_requests"].as_i64().unwrap() as usize,
        rows.iter()
            .filter(|row| row.status == "success" && row.priced)
            .count()
    );
    // Daily series bucket counts.
    let mut series: BTreeMap<String, i64> = BTreeMap::new();
    for row in &rows {
        let day = format!("{}T00:00:00Z", &row.created[..10]);
        *series.entry(day).or_default() += 1;
    }
    let wire_series: Vec<(String, i64)> = analytics["series"]
        .as_array()
        .unwrap()
        .iter()
        .map(|point| {
            (
                point["time"].as_str().unwrap().to_string(),
                point["requests"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        wire_series,
        series.into_iter().collect::<Vec<_>>(),
        "daily series buckets match"
    );
    // Model dimension (serving attempt resolves legacy rows).
    let models = read(
        format!("/api/v1/usage?{window}&group_by=model"),
        cookie.clone(),
    )
    .await;
    let mut expected_models: BTreeMap<String, i64> = BTreeMap::new();
    for row in &rows {
        if row.status != "success" {
            continue;
        }
        let name = if row.model.is_empty() {
            match served_model(&pool, &row.id).await {
                Some(name) => name,
                None => continue,
            }
        } else {
            row.model.clone()
        };
        *expected_models.entry(name).or_default() += 1;
    }
    let mut wire_models: BTreeMap<String, i64> = BTreeMap::new();
    for group in models["groups"].as_array().unwrap() {
        wire_models.insert(
            group["model"].as_str().unwrap().to_string(),
            group["requests"].as_i64().unwrap(),
        );
    }
    assert_eq!(wire_models, expected_models, "model groups match");
    assert_eq!(
        models["totals"]["requests"].as_i64().unwrap() as usize,
        expected_models.values().sum::<i64>() as usize
    );
    let series_models = read(
        format!("/api/v1/usage/series?{window}&group_by=model"),
        cookie.clone(),
    )
    .await;
    let mut expected_series_models: BTreeMap<(String, String), i64> = BTreeMap::new();
    for row in &rows {
        if row.status != "success" {
            continue;
        }
        let name = if row.model.is_empty() {
            match served_model(&pool, &row.id).await {
                Some(name) => name,
                None => continue,
            }
        } else {
            row.model.clone()
        };
        let day = format!("{}T00:00:00Z", &row.created[..10]);
        *expected_series_models.entry((day, name)).or_default() += 1;
    }
    let wire_series_models: BTreeMap<(String, String), i64> = series_models["series"]
        .as_array()
        .unwrap()
        .iter()
        .map(|point| {
            (
                (
                    point["time"].as_str().unwrap().to_string(),
                    point["model"].as_str().unwrap().to_string(),
                ),
                point["requests"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        wire_series_models, expected_series_models,
        "model series match"
    );

    // Key dimension.
    let keys_usage = read(
        format!("/api/v1/usage?{window}&group_by=key"),
        cookie.clone(),
    )
    .await;
    let mut expected_keys: HashMap<i64, i64> = HashMap::new();
    for row in &rows {
        if row.status != "cancelled" && row.status != "pending" {
            *expected_keys.entry(row.key.unwrap()).or_default() += 1;
        }
    }
    for group in keys_usage["groups"].as_array().unwrap() {
        let id = group["client_key_id"].as_i64().unwrap();
        assert_eq!(
            group["requests"].as_i64().unwrap(),
            expected_keys.get(&id).copied().unwrap_or(0),
            "key {id} requests"
        );
    }

    // Provider attempt counts (distinct requests per provider).
    let attempts = sqlx::query(
        "SELECT a.provider_id, a.request_id, a.status FROM attempts a JOIN requests r ON r.id = a.request_id WHERE r.created_at >= ? AND r.created_at < ? AND r.status NOT IN ('cancelled', 'pending', 'routing')",
    )
    .bind(&from)
    .bind(&to)
    .fetch_all(&pool)
    .await
    .unwrap();
    let mut by_provider: BTreeMap<i64, (i64, BTreeSet<String>, BTreeSet<String>)> = BTreeMap::new();
    for attempt in &attempts {
        let provider: i64 = attempt.get("provider_id");
        let entry = by_provider.entry(provider).or_default();
        entry.0 += 1;
        let id: String = attempt.get("request_id");
        entry.1.insert(id.clone());
        if attempt.get::<String, _>("status") == "success" {
            entry.2.insert(id);
        }
    }
    let by_provider_wire = analytics["by_provider"].as_array().unwrap();
    assert_eq!(
        by_provider_wire.len(),
        by_provider.len(),
        "{by_provider_wire:?}"
    );
    for row in by_provider_wire {
        let provider = row["provider_id"].as_i64().unwrap();
        let expected = &by_provider[&provider];
        assert_eq!(row["attempts"].as_i64().unwrap(), expected.0);
        assert_eq!(row["requests"].as_i64().unwrap(), expected.1.len() as i64);
        assert_eq!(
            row["successful_requests"].as_i64().unwrap(),
            expected.2.len() as i64
        );
    }
}

async fn retention_fixture(
    path: &std::path::Path,
    seeded: i64,
    previous_hour: bool,
    days: u64,
) -> (Store, sqlx::SqlitePool, chrono::DateTime<chrono::Utc>) {
    let store = Store::connect(path).await.unwrap();
    let pool = sqlite_pool(path).await;
    let key = store
        .create_client_key(key_input("retention"))
        .await
        .unwrap();
    store
        .set_setting("body_retention_days", &json!(1))
        .await
        .unwrap();
    let hour = (chrono::Utc::now() - chrono::Duration::days(2))
        .duration_trunc(chrono::Duration::hours(1))
        .unwrap();
    for id in 0..seeded {
        backdated(
            &pool,
            &id.to_string(),
            key.id,
            "success",
            if previous_hour && id == seeded - 1 {
                hour - chrono::Duration::minutes(2)
            } else {
                hour + chrono::Duration::minutes(2)
            },
        )
        .await;
    }
    while store.maintain_usage_rollup_step().await.unwrap() {}
    let rolled: i64 = sqlx::query_scalar(
        "SELECT SUM(requests) FROM usage_hourly WHERE dimension = 'model' AND group_value = 'm'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(rolled, seeded);

    // Make the new setting visible with the first batch's commit, without
    // racing the sweep's short pause between batches.
    sqlx::query(&format!(
        "CREATE TRIGGER relax_retention AFTER DELETE ON requests BEGIN
            UPDATE workspace_settings SET value = '{days}' WHERE key = 'body_retention_days' AND value = '1';
         END"
    )).execute(&pool).await.unwrap();
    (store, pool, hour)
}

/// The raw rows and the model-dimension read of one window. After a details
/// prune they differ on purpose: the rows are gone, the statistics stay.
async fn assert_rolled_requests(
    store: &Store,
    pool: &sqlx::SqlitePool,
    hour: chrono::DateTime<chrono::Utc>,
    hours: i64,
    expected_raw: i64,
    expected_rolled: i64,
) {
    let from = hour.to_rfc3339();
    let to = (hour + chrono::Duration::hours(hours)).to_rfc3339();
    let raw: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM requests WHERE created_at >= ? AND created_at < ?",
    )
    .bind(&from)
    .bind(&to)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(raw, expected_raw);
    let usage = store
        .usage_for("custom", "model", Some(&from), Some(&to), None)
        .await
        .unwrap();
    assert_eq!(usage["totals"]["requests"], expected_rolled);
    if expected_rolled > 0 {
        assert_eq!(usage["groups"][0]["requests"], expected_rolled);
    } else {
        assert!(usage["groups"].as_array().unwrap().is_empty());
    }
}

async fn check_relaxed_retention(seeded: i64, days: u64) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("retention.db");
    let (store, pool, hour) = retention_fixture(&path, seeded, false, days).await;
    let events = sepia_gateway::events::Events::new();
    assert_eq!(store.enforce_retention(&events).await.unwrap(), 100);
    // The relaxed window keeps the newer details; the statistics of the
    // pruned batch stay in the rollup either way (issue #34).
    assert_rolled_requests(&store, &pool, hour, 1, seeded - 100, seeded).await;
}

#[tokio::test]
async fn unchanged_retention_removes_all_batches() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("retention.db");
    let (store, pool, hour) = retention_fixture(&path, 251, false, 1).await;
    let events = sepia_gateway::events::Events::new();
    assert_eq!(store.enforce_retention(&events).await.unwrap(), 251);
    // Every detail went; the rolled statistics of the hour survive.
    assert_rolled_requests(&store, &pool, hour, 1, 0, 251).await;
}

#[tokio::test]
async fn failed_delete_batch_rolls_back_the_request_batch() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("retention.db");
    let (store, pool, hour) = retention_fixture(&path, 101, false, 0).await;
    sqlx::query(
        "CREATE TRIGGER fail_delete BEFORE DELETE ON requests BEGIN
            SELECT RAISE(ABORT, 'delete failed');
         END",
    )
    .execute(&pool)
    .await
    .unwrap();
    let error = store.prune_requests(1).await.unwrap_err();
    assert!(error.contains("delete failed"));
    // Nothing went: the details and their statistics are both intact, and no
    // prune disclosure was recorded.
    assert_rolled_requests(&store, &pool, hour, 1, 101, 101).await;
    let disclosed: Option<String> = sqlx::query_scalar(
        "SELECT value FROM usage_rollup_meta WHERE key = 'details_pruned_through'",
    )
    .fetch_optional(&pool)
    .await
    .unwrap();
    assert_eq!(disclosed, None);
}

// Poll the sweep only until the trigger's change is visible on another
// connection. The caller can then drop or resume it without racing a timer.
async fn first_batch_committed(pool: &sqlx::SqlitePool) {
    loop {
        let days: String = sqlx::query_scalar(
            "SELECT value FROM workspace_settings WHERE key = 'body_retention_days'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        if days == "0" {
            return;
        }
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn interrupted_prune_recovers_on_first_read_after_restart() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("retention.db");
    let (store, pool, hour) = retention_fixture(&path, 101, false, 0).await;
    let events = sepia_gateway::events::Events::new();
    tokio::select! {
        result = store.enforce_retention(&events) => panic!("sweep ended early: {result:?}"),
        () = first_batch_committed(&pool) => {}
    }
    drop(store);
    pool.close().await;
    let store = Store::connect(&path).await.unwrap();
    let pool = sqlite_pool(&path).await;
    assert_eq!(store.enforce_retention(&events).await.unwrap(), 0);
    while store.maintain_usage_rollup_step().await.unwrap() {}
    // The interrupted batch's details are gone; its statistics survived.
    assert_rolled_requests(&store, &pool, hour, 1, 1, 101).await;
}

#[tokio::test]
async fn late_history_does_not_hide_the_partially_deleted_hour() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("retention.db");
    let (store, pool, hour) = retention_fixture(&path, 101, true, 0).await;
    let events = sepia_gateway::events::Events::new();
    let sweep = store.enforce_retention(&events);
    tokio::pin!(sweep);
    tokio::select! {
        result = &mut sweep => panic!("sweep ended early: {result:?}"),
        () = first_batch_committed(&pool) => {}
    }
    let previous = hour - chrono::Duration::hours(1);
    // The prune no longer marks its hours dirty: the rollup already covers
    // them and is their source of truth now (issue #34).
    let dirty: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM usage_hourly_dirty")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(dirty, 0);
    // A late replica write and its dirty marker commit together before pruning.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO requests (id, client_key_id, protocol, model, status, created_at)
         SELECT 'late', client_key_id, protocol, model, status, ? FROM requests",
    )
    .bind(previous.to_rfc3339())
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query("INSERT OR IGNORE INTO usage_hourly_dirty (hour) VALUES (?)")
        .bind(previous.format("%Y-%m-%dT%H:00:00Z").to_string())
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(sweep.await.unwrap(), 100);
    // The pruned hour keeps its rolled statistics; the late history's own
    // hour is re-aggregated from the raw rows its dirty marker names.
    assert_rolled_requests(&store, &pool, hour, 1, 1, 100).await;
    assert_rolled_requests(&store, &pool, previous, 1, 1, 1).await;
    assert_rolled_requests(&store, &pool, previous, 2, 2, 101).await;
}

#[tokio::test]
async fn relaxed_retention_preserves_a_partial_hour_after_extending_to_thirty_days() {
    check_relaxed_retention(101, 30).await;
}

#[tokio::test]
async fn relaxed_retention_preserves_a_partial_hour_after_switching_to_forever() {
    check_relaxed_retention(350, 0).await;
}

#[tokio::test]
async fn retention_keeps_the_rollup_and_a_full_clear_empties_it() {
    let (base, client, store, path, _directory, _server, _state) = harness().await;
    let cookie = bootstrap_and_login(&client, &base).await;
    let key = store
        .create_client_key(key_input("retention"))
        .await
        .unwrap();
    let pool = sqlite_pool(&path).await;
    let three_days_ago = chrono::Utc::now() - chrono::Duration::days(3);
    backdated(&pool, "old", key.id, "success", three_days_ago).await;
    backdated(
        &pool,
        "older",
        key.id,
        "success",
        three_days_ago + chrono::Duration::hours(2),
    )
    .await;
    let first = analytics(&client, &base, &cookie).await;
    assert_eq!(first["requests"], 2);
    let first_at = first["coverage"]["first_request_at"].clone();
    assert_eq!(first["coverage"]["has_usage"], true);
    assert_eq!(first["coverage"]["details_pruned_through"], Value::Null);
    while store.maintain_usage_rollup_step().await.unwrap() {}
    let rolled: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM usage_hourly")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(rolled > 0);

    // Retention removes the old DETAILS; the statistics survive (issue #34),
    // the coverage keeps its frozen start and discloses the prune.
    assert_eq!(store.prune_requests(1).await.unwrap(), 2);
    assert!(store.requests().await.unwrap().is_empty());
    let after_prune = analytics(&client, &base, &cookie).await;
    assert_eq!(after_prune["requests"], 2, "{after_prune}");
    assert_eq!(after_prune["successful"], 2);
    assert_eq!(after_prune["coverage"]["first_request_at"], first_at);
    assert_eq!(after_prune["coverage"]["has_usage"], true);
    assert!(
        after_prune["coverage"]["details_pruned_through"]
            .as_str()
            .is_some(),
        "{after_prune}"
    );
    let rolled_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM usage_hourly")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rolled_after, rolled, "the pruned hours stay rolled");

    // A full clear empties the rollup with the requests and resets the
    // disclosures; only the dimension version stays.
    backdated(&pool, "fresh", key.id, "success", chrono::Utc::now()).await;
    assert_eq!(analytics(&client, &base, &cookie).await["requests"], 3);
    store.clear_requests(None, false).await.unwrap();
    let cleared = analytics(&client, &base, &cookie).await;
    assert_eq!(cleared["requests"], 0, "{cleared}");
    assert_eq!(cleared["coverage"]["has_usage"], false);
    assert_eq!(cleared["coverage"]["first_request_at"], Value::Null);
    assert_eq!(cleared["coverage"]["details_pruned_through"], Value::Null);
    let rolled: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM usage_hourly")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rolled, 0);
    let meta: Vec<String> = sqlx::query_scalar("SELECT key FROM usage_rollup_meta ORDER BY key")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(meta, vec!["dims_version".to_string()]);
}

/// Seeds a multi-day history with every status shape the dimensions filter:
/// cancelled and failed rows, legacy empty-model rows resolved by their
/// serving attempt, failover legs, two routes, two agents and two keys.
async fn prune_fixture(
    pool: &sqlx::SqlitePool,
    keys: &[i64],
    providers: &[i64],
) -> chrono::DateTime<chrono::Utc> {
    let start = (chrono::Utc::now() - chrono::Duration::days(3))
        .duration_trunc(chrono::Duration::hours(1))
        .unwrap();
    let statuses = ["success", "failed", "cancelled", "no_route"];
    let agents = ["agent-a", "agent-b", ""];
    let mut seq = 0usize;
    for day in 0..2i64 {
        for hour in [1i64, 5, 11, 17, 23] {
            for variant in 0..3usize {
                seq += 1;
                let created = start
                    + chrono::Duration::days(day)
                    + chrono::Duration::hours(hour)
                    + chrono::Duration::minutes(variant as i64 * 7);
                let status = statuses[seq % statuses.len()];
                let key = keys[seq % keys.len()];
                let legacy = seq.is_multiple_of(5);
                let model = ["m0", "m1"][seq % 2];
                let id = format!("p-{seq}");
                let agent = agents[seq % agents.len()];
                sqlx::query(
                    "INSERT INTO requests (id, client_key_id, protocol, model, status, input_tokens, output_tokens, cost_micros, latency_ms, created_at, route, priced, first_byte_ms, user_agent) VALUES (?, ?, 'openai', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(&id)
                .bind(key)
                .bind(if legacy { "" } else { model })
                .bind(status)
                .bind(100 + seq as i64)
                .bind(10 + seq as i64)
                .bind(500 + seq as i64 * 13)
                .bind(50 + seq as i64)
                .bind(created.to_rfc3339())
                .bind(if seq.is_multiple_of(2) { "r1" } else { "r2" })
                .bind(if seq.is_multiple_of(4) { 0i64 } else { 1i64 })
                .bind(if status == "success" { Some(20 + seq as i64) } else { None })
                .bind(if agent.is_empty() { None } else { Some(agent) })
                .execute(pool)
                .await
                .unwrap();
                if status == "no_route" {
                    continue;
                }
                let provider = providers[seq % providers.len()];
                let attempt_status = if status == "success" && seq.is_multiple_of(3) {
                    "retry"
                } else if status == "success" {
                    "success"
                } else {
                    "failed"
                };
                sqlx::query(
                    "INSERT INTO attempts (request_id, provider_id, model, status, latency_ms, created_at) VALUES (?, ?, ?, ?, 15, ?)",
                )
                .bind(&id)
                .bind(provider)
                .bind(model)
                .bind(attempt_status)
                .bind(created.to_rfc3339())
                .execute(pool)
                .await
                .unwrap();
                if attempt_status == "retry" {
                    sqlx::query(
                        "INSERT INTO attempts (request_id, provider_id, model, status, latency_ms, created_at) VALUES (?, ?, ?, 'success', 25, ?)",
                    )
                    .bind(&id)
                    .bind(providers[(seq + 1) % providers.len()])
                    .bind(model)
                    .bind(created.to_rfc3339())
                    .execute(pool)
                    .await
                    .unwrap();
                }
            }
        }
    }
    start
}

async fn read_json(client: &reqwest::Client, base: &str, cookie: &str, path: &str) -> Value {
    client
        .get(format!("{base}{path}"))
        .header("cookie", cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

#[tokio::test]
async fn a_details_prune_keeps_every_dimension_statistics_exact() {
    let (base, client, store, path, _directory, _server, _state) = harness().await;
    let cookie = bootstrap_and_login(&client, &base).await;
    let mut keys = Vec::new();
    for name in ["prune-a", "prune-b"] {
        keys.push(store.create_client_key(key_input(name)).await.unwrap().id);
    }
    let mut providers = Vec::new();
    for name in ["prune-p1", "prune-p2"] {
        providers.push(
            store
                .create_provider(
                    NewProvider {
                        name: name.into(),
                        protocol: ProviderProtocol::OpenAI,
                        endpoint: "http://127.0.0.1:9/v1".into(),
                        models: vec!["m0".into(), "m1".into()],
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
                .id,
        );
    }
    let pool = sqlite_pool(&path).await;
    let start = prune_fixture(&pool, &keys, &providers).await;
    while store.maintain_usage_rollup_step().await.unwrap() {}

    // The statistics before the prune, read through the rollup.
    let stats_paths = [
        "/api/v1/analytics?period=all",
        "/api/v1/usage?period=all&group_by=key",
        "/api/v1/usage?period=all&group_by=model",
        "/api/v1/usage?period=all&group_by=upstream_model",
        "/api/v1/usage?period=all&group_by=provider",
        "/api/v1/usage?period=all&group_by=client",
        "/api/v1/usage?period=all&group_by=route",
        "/api/v1/usage/series?period=all&group_by=key",
        "/api/v1/usage/series?period=all&group_by=client",
        "/api/v1/usage/series?period=all&group_by=route",
    ];
    let mut before = Vec::new();
    for path in stats_paths {
        before.push(read_json(&client, &base, &cookie, path).await);
    }
    let key_scope = format!("/api/v1/analytics?period=all&key_id={}", keys[0]);
    let key_usage = format!("/api/v1/usage?period=all&group_by=key&key_id={}", keys[0]);
    let key_series = format!(
        "/api/v1/usage/series?period=all&group_by=key&key_id={}",
        keys[0]
    );
    let key_before = read_json(&client, &base, &cookie, &key_scope).await;
    let key_usage_before = read_json(&client, &base, &cookie, &key_usage).await;
    let key_series_before = read_json(&client, &base, &cookie, &key_series).await;
    assert!(key_before["requests"].as_i64().unwrap() > 0);
    assert!(
        !key_before["by_model"].as_array().unwrap().is_empty(),
        "the key has a model breakdown before the prune"
    );

    // Prune every detail (all rows are older than a day, all terminal).
    let deleted = store.prune_requests(1).await.unwrap();
    assert!(deleted > 0);
    let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM requests")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(remaining, 0);

    // Every unscoped statistic is byte-for-byte the pre-prune answer. Two
    // sections are raw and change on purpose: the analytics coverage gains
    // the prune disclosure, and the key rows' nested model breakdowns empty.
    for (path, expected) in stats_paths.iter().zip(&before) {
        let mut after = read_json(&client, &base, &cookie, path).await;
        let mut expected = expected.clone();
        if path.contains("/analytics") {
            let after_coverage = after["coverage"].clone();
            let expected_coverage = expected["coverage"].clone();
            assert_eq!(
                after_coverage["first_request_at"],
                expected_coverage["first_request_at"]
            );
            assert_eq!(after_coverage["has_usage"], true);
            assert!(after_coverage["details_pruned_through"].as_str().is_some());
            assert_eq!(expected_coverage["details_pruned_through"], Value::Null);
            after.as_object_mut().unwrap().remove("coverage");
            expected.as_object_mut().unwrap().remove("coverage");
        }
        if *path == "/api/v1/usage?period=all&group_by=key" {
            let after_groups = after["groups"].as_array_mut().unwrap();
            let expected_groups = expected["groups"].as_array_mut().unwrap();
            assert_eq!(after_groups.len(), expected_groups.len());
            for (after_group, expected_group) in
                after_groups.iter_mut().zip(expected_groups.iter_mut())
            {
                let after_models = after_group["models"].clone();
                let expected_models = expected_group["models"].clone();
                assert!(!expected_models.as_array().unwrap().is_empty());
                assert!(after_models.as_array().unwrap().is_empty());
                after_group.as_object_mut().unwrap().remove("models");
                expected_group.as_object_mut().unwrap().remove("models");
            }
        }
        assert_eq!(after, expected, "{path}");
    }
    // The key-scoped totals/series survive; the raw breakdowns read empty.
    let key_after = read_json(&client, &base, &cookie, &key_scope).await;
    for field in [
        "requests",
        "successful",
        "failed",
        "cancelled",
        "input_tokens",
        "output_tokens",
        "cost_micros",
        "series",
    ] {
        assert_eq!(key_after[field], key_before[field], "key {field}");
    }
    assert!(key_after["by_model"].as_array().unwrap().is_empty());
    assert!(key_after["by_provider"].as_array().unwrap().is_empty());
    assert!(key_after["by_route"].as_array().unwrap().is_empty());
    let key_usage_after = read_json(&client, &base, &cookie, &key_usage).await;
    assert_eq!(key_usage_after["totals"], key_usage_before["totals"]);
    assert_eq!(
        key_usage_after["groups"][0]["requests"],
        key_usage_before["groups"][0]["requests"]
    );
    assert!(
        key_usage_after["groups"][0]["models"]
            .as_array()
            .unwrap()
            .is_empty(),
        "the nested model breakdown is raw and reads empty after the prune"
    );
    let key_series_after = read_json(&client, &base, &cookie, &key_series).await;
    assert_eq!(key_series_after["series"], key_series_before["series"]);

    // Coverage keeps its frozen start (the fixture's first row sits one hour
    // into the first day) and discloses the prune.
    let coverage = &key_after["coverage"];
    assert_eq!(coverage["has_usage"], true);
    assert_eq!(
        coverage["first_request_at"].as_str().unwrap(),
        (start + chrono::Duration::hours(1)).to_rfc3339()
    );
    assert!(coverage["details_pruned_through"].as_str().is_some());

    // A second prune freezes nothing new: a row that arrives later inside the
    // window is rolled, pruned and counted, but the frozen start and the
    // disclosure watermark stay.
    let newer = chrono::Utc::now() - chrono::Duration::days(2);
    backdated(&pool, "late-row", keys[0], "success", newer).await;
    sqlx::query("INSERT OR IGNORE INTO usage_hourly_dirty (hour) VALUES (?)")
        .bind(newer.format("%Y-%m-%dT%H:00:00Z").to_string())
        .execute(&pool)
        .await
        .unwrap();
    let before_second = read_json(&client, &base, &cookie, "/api/v1/analytics?period=all").await;
    assert_eq!(
        before_second["requests"].as_i64().unwrap(),
        before[0]["requests"].as_i64().unwrap() + 1
    );
    assert_eq!(store.prune_requests(1).await.unwrap(), 1);
    let after_second = read_json(&client, &base, &cookie, "/api/v1/analytics?period=all").await;
    assert_eq!(after_second["requests"], before_second["requests"]);
    assert_eq!(
        after_second["coverage"]["first_request_at"],
        before_second["coverage"]["first_request_at"]
    );
    assert_eq!(
        after_second["coverage"]["details_pruned_through"],
        before_second["coverage"]["details_pruned_through"]
    );
}

#[tokio::test]
async fn stats_retention_trims_the_rollup_while_the_details_stay() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("stats-retention.db");
    let store = Store::connect(&path).await.unwrap();
    let pool = sqlite_pool(&path).await;
    let key = store
        .create_client_key(key_input("stats"))
        .await
        .unwrap()
        .id;
    let now = chrono::Utc::now();
    for (id, age) in [("s1", 3i64), ("s2", 2), ("s3", 2)] {
        backdated(&pool, id, key, "success", now - chrono::Duration::days(age)).await;
    }
    store
        .set_setting("stats_retention_days", &json!(1))
        .await
        .unwrap();
    while store.maintain_usage_rollup_step().await.unwrap() {}
    let events = sepia_gateway::events::Events::new();
    // No details prune (body retention unset), only the statistics trim.
    assert_eq!(store.enforce_retention(&events).await.unwrap(), 0);
    let details: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM requests")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(details, 3, "the details outlive the statistics");
    let floor = (now - chrono::Duration::days(1))
        .duration_trunc(chrono::Duration::hours(1))
        .unwrap();
    let floor_key = floor.format("%Y-%m-%dT%H:00:00Z").to_string();
    let below: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM usage_hourly WHERE hour < ?")
        .bind(&floor_key)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(below, 0, "the rolled statistics below the floor went");
    // Reads stay exact: below the advanced watermark the raw rows serve.
    let usage = store
        .usage_for("all", "model", None, None, None)
        .await
        .unwrap();
    assert_eq!(usage["totals"]["requests"], 3);
    let history: String =
        sqlx::query_scalar("SELECT value FROM usage_rollup_meta WHERE key = 'history_through'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(history, floor_key);
    // The background walk never re-rolls the trimmed hours.
    while store.maintain_usage_rollup_step().await.unwrap() {}
    let below: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM usage_hourly WHERE hour < ?")
        .bind(&floor_key)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(below, 0, "the walk respects the stats floor");
    let usage = store
        .usage_for("all", "model", None, None, None)
        .await
        .unwrap();
    assert_eq!(usage["totals"]["requests"], 3);
}

#[tokio::test]
async fn the_new_dimensions_match_their_raw_definitions() {
    use std::collections::BTreeMap;

    let (base, client, store, path, _directory, _server, _state) = harness().await;
    let cookie = bootstrap_and_login(&client, &base).await;
    let mut keys = Vec::new();
    for name in ["dim-a", "dim-b"] {
        keys.push(store.create_client_key(key_input(name)).await.unwrap().id);
    }
    let mut providers = Vec::new();
    for name in ["dim-p1", "dim-p2"] {
        providers.push(
            store
                .create_provider(
                    NewProvider {
                        name: name.into(),
                        protocol: ProviderProtocol::OpenAI,
                        endpoint: "http://127.0.0.1:9/v1".into(),
                        models: vec!["m0".into(), "m1".into()],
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
                .id,
        );
    }
    let pool = sqlite_pool(&path).await;
    prune_fixture(&pool, &keys, &providers).await;
    while store.maintain_usage_rollup_step().await.unwrap() {}
    for dimension in ["client", "route_usage", "key_all"] {
        let rolled: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM usage_hourly WHERE dimension = ?")
                .bind(dimension)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(rolled > 0, "{dimension} is rolled");
    }

    // client: non-cancelled terminal requests grouped by the raw agent.
    let rows: Vec<(Option<String>, String)> = sqlx::query_as(
        "SELECT user_agent, status FROM requests WHERE status != 'cancelled' AND status NOT IN ('pending', 'routing')",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let mut expected_clients: BTreeMap<String, i64> = BTreeMap::new();
    for (agent, _) in &rows {
        *expected_clients
            .entry(agent.clone().unwrap_or_default())
            .or_default() += 1;
    }
    let wire = read_json(
        &client,
        &base,
        &cookie,
        "/api/v1/usage?period=all&group_by=client",
    )
    .await;
    let wire_clients: BTreeMap<String, i64> = wire["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|group| {
            (
                group["client"].as_str().unwrap().to_string(),
                group["requests"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(wire_clients, expected_clients);
    assert_eq!(
        wire["totals"]["requests"].as_i64().unwrap() as usize,
        rows.len()
    );

    // route: non-cancelled terminal requests with a non-empty route.
    let mut expected_routes: BTreeMap<String, i64> = BTreeMap::new();
    let route_rows: Vec<(String,)> = sqlx::query_as(
        "SELECT route FROM requests WHERE route IS NOT NULL AND route != '' AND status != 'cancelled' AND status NOT IN ('pending', 'routing')",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    for (route,) in &route_rows {
        *expected_routes.entry(route.clone()).or_default() += 1;
    }
    let wire = read_json(
        &client,
        &base,
        &cookie,
        "/api/v1/usage?period=all&group_by=route",
    )
    .await;
    let wire_routes: BTreeMap<String, i64> = wire["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|group| {
            (
                group["route"].as_str().unwrap().to_string(),
                group["requests"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(wire_routes, expected_routes);

    // key_all: the key-scoped analytics totals count EVERY status.
    for key in &keys {
        let (requests, cancelled): (i64, i64) = sqlx::query_as(
            "SELECT COUNT(*), COALESCE(SUM(CASE WHEN status = 'cancelled' THEN 1 ELSE 0 END), 0) FROM requests WHERE client_key_id = ?",
        )
        .bind(key)
        .fetch_one(&pool)
        .await
        .unwrap();
        let wire = read_json(
            &client,
            &base,
            &cookie,
            &format!("/api/v1/analytics?period=all&key_id={key}"),
        )
        .await;
        assert_eq!(wire["requests"].as_i64().unwrap(), requests, "key {key}");
        assert_eq!(wire["cancelled"].as_i64().unwrap(), cancelled);
        if *key == keys[0] {
            assert!(cancelled > 0, "the fixture counts cancelled rows");
        }
    }
}

#[tokio::test]
async fn a_dims_version_upgrade_resets_the_rollup_and_rewalks_the_history() {
    let (base, client, store, path, _directory, _server, _state) = harness().await;
    let cookie = bootstrap_and_login(&client, &base).await;
    let key = store
        .create_client_key(key_input("upgrade"))
        .await
        .unwrap()
        .id;
    let pool = sqlite_pool(&path).await;
    let two_days_ago = chrono::Utc::now() - chrono::Duration::days(2);
    backdated(&pool, "u1", key, "success", two_days_ago).await;
    backdated(
        &pool,
        "u2",
        key,
        "success",
        two_days_ago + chrono::Duration::hours(3),
    )
    .await;
    sqlx::query("UPDATE requests SET user_agent = 'agent-x' WHERE id = 'u1'")
        .execute(&pool)
        .await
        .unwrap();
    while store.maintain_usage_rollup_step().await.unwrap() {}
    let version: String =
        sqlx::query_scalar("SELECT value FROM usage_rollup_meta WHERE key = 'dims_version'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(version, "2");

    // The state an older build leaves: rows without the new dimensions and
    // an older version stamp.
    sqlx::query("DELETE FROM usage_hourly WHERE dimension IN ('client', 'route_usage', 'key_all')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE usage_rollup_meta SET value = '1' WHERE key = 'dims_version'")
        .execute(&pool)
        .await
        .unwrap();

    // The first read resets the rollup once and answers exactly from raw.
    let totals = analytics(&client, &base, &cookie).await;
    assert_eq!(totals["requests"], 2, "{totals}");
    let version: String =
        sqlx::query_scalar("SELECT value FROM usage_rollup_meta WHERE key = 'dims_version'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(version, "2");
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM usage_hourly")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 0, "the upgrade cleared the stale rows");

    // The background walk rebuilds every dimension.
    while store.maintain_usage_rollup_step().await.unwrap() {}
    let clients: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM usage_hourly WHERE dimension = 'client'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(clients > 0, "the new dimensions are rolled again");
    let totals = analytics(&client, &base, &cookie).await;
    assert_eq!(totals["requests"], 2, "{totals}");
    let wire = read_json(
        &client,
        &base,
        &cookie,
        "/api/v1/usage?period=all&group_by=client",
    )
    .await;
    assert_eq!(wire["totals"]["requests"], 2);
}

#[tokio::test]
async fn the_history_walk_rolls_one_hour_per_step() {
    use chrono::{DateTime, Duration, DurationRound, Utc};

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("walk.db");
    let store = Store::connect(&path).await.unwrap();
    let pool = sqlite_pool(&path).await;
    let key = store.create_client_key(key_input("walk")).await.unwrap();
    let now = Utc::now().duration_trunc(Duration::hours(1)).unwrap();
    for hours_back in 1..=3 {
        backdated(
            &pool,
            &hours_back.to_string(),
            key.id,
            "success",
            now - Duration::hours(hours_back) + Duration::minutes(5),
        )
        .await;
    }
    let hour_key = |hour: DateTime<Utc>| hour.format("%Y-%m-%dT%H:00:00Z").to_string();
    let parse = |key: &str| {
        DateTime::parse_from_rfc3339(key)
            .unwrap()
            .with_timezone(&Utc)
    };
    let mut walked: Vec<DateTime<Utc>> = Vec::new();
    let mut previous_rolled: Option<DateTime<Utc>> = None;
    while store.maintain_usage_rollup_step().await.unwrap() {
        let (history, rolled): (String, String) = sqlx::query_as(
            "SELECT (SELECT value FROM usage_rollup_meta WHERE key = 'history_through'),
                    (SELECT value FROM usage_rollup_meta WHERE key = 'rolled_through')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let (history, rolled) = (parse(&history), parse(&rolled));
        if previous_rolled.is_some_and(|before| rolled > before) {
            // The clock crossed an hour boundary during the test: the step
            // was a forward one and left the walk where it was.
            previous_rolled = Some(rolled);
            continue;
        }
        previous_rolled = Some(rolled);
        // The walk starts where the forward watermark is first written, and
        // each hour is walked from the one the step before rolled.
        let upper = walked.last().copied().unwrap_or(rolled);
        assert_eq!(
            upper - history,
            Duration::hours(1),
            "one hour per step: {walked:?} then {history}"
        );
        let below: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM usage_hourly WHERE hour < ?")
            .bind(hour_key(history))
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(below, 0, "a step never rolls past its hour");
        walked.push(history);
    }
    assert_eq!(
        walked.last().copied(),
        Some(now - Duration::hours(3)),
        "the walk ends at the first request's hour"
    );
    let hours: Vec<(String, i64)> = sqlx::query_as(
        "SELECT hour, requests FROM usage_hourly WHERE dimension = 'total' AND requests > 0 ORDER BY hour",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        hours,
        (1..=3)
            .rev()
            .map(|back| (hour_key(now - Duration::hours(back)), 1))
            .collect::<Vec<(String, i64)>>(),
        "each closed hour is rolled once, with its request"
    );
}

#[tokio::test]
async fn backfill_commits_one_hour_and_its_watermark_per_step() {
    use chrono::{DateTime, Duration, DurationRound, Utc};

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("backfill.db");
    let mut store = Store::connect(&path).await.unwrap();
    let pool = sqlite_pool(&path).await;
    let key = store
        .create_client_key(key_input("backfill"))
        .await
        .unwrap();
    let end = Utc::now().duration_trunc(Duration::hours(1)).unwrap();
    let first = end - Duration::hours(4);
    let mut expected_hours = Vec::new();
    for i in 0..4 {
        let hour = first + Duration::hours(i);
        expected_hours.push(hour.format("%Y-%m-%dT%H:00:00Z").to_string());
        backdated(
            &pool,
            &i.to_string(),
            key.id,
            "success",
            hour + Duration::minutes(5),
        )
        .await;
    }
    let from = first.to_rfc3339();
    let to = end.to_rfc3339();
    let raw = store
        .usage_for("custom", "model", Some(&from), Some(&to), None)
        .await
        .unwrap();
    assert_eq!(raw["totals"]["requests"], 4);
    assert_eq!(raw["totals"]["cost_micros"], 28);

    // Fail the last write of the first step. Both watermarks and all the
    // dimensions must roll back together before the next attempt.
    sqlx::query(
        "CREATE TRIGGER interrupt_walk BEFORE INSERT ON usage_rollup_meta
                 WHEN NEW.key = 'rolled_through' BEGIN SELECT RAISE(ABORT, 'interrupt walk'); END",
    )
    .execute(&pool)
    .await
    .unwrap();
    let error = store.maintain_usage_rollup_step().await.unwrap_err();
    assert!(error.contains("interrupt walk"));
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM usage_rollup_meta), (SELECT COUNT(*) FROM usage_hourly)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    // The dimension-version upgrade committed before the interrupted walk
    // step; the step's own rows and watermarks rolled back together.
    assert_eq!(counts, (1, 0));
    sqlx::query("DROP TRIGGER interrupt_walk")
        .execute(&pool)
        .await
        .unwrap();

    let mut previous = None;
    while store.maintain_usage_rollup_step().await.unwrap() {
        let (history, rolled): (String, String) = sqlx::query_as(
            "SELECT (SELECT value FROM usage_rollup_meta WHERE key = 'history_through'),
                    (SELECT value FROM usage_rollup_meta WHERE key = 'rolled_through')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let history = history.parse::<DateTime<Utc>>().unwrap();
        let rolled = rolled.parse::<DateTime<Utc>>().unwrap();
        let (last_history, last_rolled) = previous.unwrap_or((rolled, rolled));
        if rolled > last_rolled {
            // A clock-hour boundary during the test triggers a forward step.
            assert_eq!(history, last_history);
        } else {
            assert_eq!(rolled, last_rolled);
            assert_eq!((last_history - history).num_seconds(), 3600);
        }
        assert!(history >= first);
        if previous.is_none() {
            assert!(rolled >= end);
            drop(store);
            store = Store::connect(&path).await.unwrap();
        }
        previous = Some((history, rolled));
    }
    assert_eq!(previous.unwrap().0, first);
    let hours: Vec<String> =
        sqlx::query_scalar("SELECT hour FROM usage_hourly WHERE dimension = 'total' ORDER BY hour")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(hours, expected_hours);
    let rolled = store
        .usage_for("custom", "model", Some(&from), Some(&to), None)
        .await
        .unwrap();
    assert_eq!(rolled, raw);
}

/// Hours that closed after the history walk's watermark are rolled forward
/// by the background pass and by reads, and a read never takes an hour it
/// has not rolled for rolled. The forward watermark used to stay unwritten,
/// so every hour closed after the walk started was read from an empty
/// rollup.
#[tokio::test]
async fn hours_closed_after_the_history_watermark_are_rolled_before_a_read_trusts_them() {
    let (base, client, store, path, _directory, _server, _state) = harness().await;
    let cookie = bootstrap_and_login(&client, &base).await;
    let key = store.create_client_key(key_input("forward")).await.unwrap();
    let pool = sqlite_pool(&path).await;
    let now = chrono::Utc::now();
    let hour = |time: chrono::DateTime<chrono::Utc>| time.format("%Y-%m-%dT%H:00:00Z").to_string();
    let history = now - chrono::Duration::days(3);
    backdated(&pool, "history", key.id, "success", history).await;
    // The state the previous build leaves behind: the history walk wrote its
    // watermark, the forward one was never written.
    sqlx::query("INSERT INTO usage_rollup_meta (key, value) VALUES ('history_through', ?)")
        .bind(hour(history))
        .execute(&pool)
        .await
        .unwrap();
    // Closed hours above that watermark.
    backdated(
        &pool,
        "recent-1",
        key.id,
        "success",
        now - chrono::Duration::hours(3),
    )
    .await;
    backdated(
        &pool,
        "recent-2",
        key.id,
        "success",
        now - chrono::Duration::hours(2),
    )
    .await;

    // Before the background pass has looked at them the read is still exact.
    let totals = analytics(&client, &base, &cookie).await;
    assert_eq!(totals["requests"], 3, "{totals}");

    // The background pass rolls the hours above the history watermark and
    // records how far it got.
    while store.maintain_usage_rollup_step().await.unwrap() {}
    let rolled_through: String =
        sqlx::query_scalar("SELECT value FROM usage_rollup_meta WHERE key = 'rolled_through'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(rolled_through, hour(now));
    let rolled: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM usage_hourly WHERE dimension = 'total' AND hour >= ?",
    )
    .bind(hour(history))
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        rolled, 3,
        "the watermark hour and the hours above it are rolled"
    );
    let totals = analytics(&client, &base, &cookie).await;
    assert_eq!(totals["requests"], 3, "{totals}");
}

#[tokio::test]
async fn the_key_panel_reads_only_its_own_key_like_the_unfiltered_read() {
    let (base, client, store, path, _directory, _server, _state) = harness().await;
    let cookie = bootstrap_and_login(&client, &base).await;
    let mut keys = Vec::new();
    for name in ["panel-a", "panel-b", "panel-c"] {
        keys.push(store.create_client_key(key_input(name)).await.unwrap().id);
    }
    let key_b = keys[1];
    let pool = sqlite_pool(&path).await;
    let now = chrono::Utc::now();
    // Every key has rows in several closed hours and in the current one,
    // with a cancelled row, an in-flight row and a legacy row whose stored
    // model is empty.
    let statuses = [
        "success",
        "success",
        "failed",
        "cancelled",
        "pending",
        "success",
    ];
    let mut seq = 0usize;
    for (hours_ago, minute) in [(9, 5), (6, 40), (4, 30), (2, 59), (0, 1)] {
        let created = now - chrono::Duration::minutes(hours_ago * 60 + minute);
        for (index, key) in keys.iter().enumerate() {
            seq += 1;
            let status = statuses[(seq + index) % statuses.len()];
            sqlx::query(
               "INSERT INTO requests (id, client_key_id, protocol, model, status, input_tokens, output_tokens, cost_micros, latency_ms, first_byte_ms, created_at, route, priced) VALUES (?, ?, 'openai', ?, ?, ?, ?, ?, ?, ?, ?, 'r1', 1)",
           )
           .bind(format!("panel-{seq}"))
           .bind(key)
           .bind(if seq.is_multiple_of(7) { "" } else { "m" })
           .bind(status)
           .bind(100 + seq as i64)
           .bind(10 + seq as i64)
           .bind(500 + seq as i64 * 13)
           .bind(50 + seq as i64)
            .bind(if status == "success" { Some(20 + seq as i64) } else { None })
            .bind(created.to_rfc3339())
            .execute(&pool)
           .await
           .unwrap();
        }
    }

    // What the key's own raw rows add up to, under the key dimension's filter.
    let (requests, successful, input, output, cost): (i64, i64, i64, i64, i64) =
       sqlx::query_as(
           "SELECT COUNT(*), COALESCE(SUM(CASE WHEN status = 'success' THEN 1 ELSE 0 END), 0), COALESCE(SUM(input_tokens), 0), COALESCE(SUM(output_tokens), 0), COALESCE(SUM(cost_micros), 0) FROM requests WHERE client_key_id = ? AND status != 'cancelled' AND status NOT IN ('pending', 'routing')",
       )
       .bind(key_b)
       .fetch_one(&pool)
       .await
       .unwrap();
    let all_requests: i64 = sqlx::query_scalar(
       "SELECT COUNT(*) FROM requests WHERE status != 'cancelled' AND status NOT IN ('pending', 'routing')",
   )
   .fetch_one(&pool)
   .await
   .unwrap();
    assert!(
        all_requests > requests,
        "the other keys have traffic of their own"
    );

    // The unfiltered `key` grouping: the panel's row must be that read's row
    // for the key, whichever part of the history the rollup covers.
    macro_rules! check {
        () => {{
            let usage = client
                .get(format!("{base}/api/v1/usage?period=all&group_by=key"))
                .header("cookie", &cookie)
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap();
            let row = usage["groups"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["client_key_id"].as_i64() == Some(key_b))
                .unwrap_or_else(|| panic!("the key has a row: {usage}"));
            let panel = store.key_panel_usage(key_b).await.unwrap();
            for measure in [
                "requests",
                "successful",
                "input_tokens",
                "output_tokens",
                "cost_micros",
                "avg_first_byte_ms",
                "last_active",
            ] {
                assert_eq!(panel[measure], row[measure], "{measure}: {panel} vs {row}");
            }
            assert_eq!(panel["requests"], requests, "{panel}");
            assert_eq!(panel["successful"], successful, "{panel}");
            assert_eq!(panel["input_tokens"], input, "{panel}");
            assert_eq!(panel["output_tokens"], output, "{panel}");
            assert_eq!(panel["cost_micros"], cost, "{panel}");
        }};
    }
    // Right after the upgrade nothing is rolled: the whole history is read raw.
    check!();
    // The background task has rolled every closed hour: the panel reads the
    // rollup for them and the current hour raw.
    while store.maintain_usage_rollup_step().await.unwrap() {}
    let rolled: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM usage_hourly WHERE dimension = 'key'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(rolled > 0, "the closed hours are in the rollup");
    check!();

    // A key without traffic answers zeros, not another key's figures.
    let idle = store
        .create_client_key(key_input("panel-idle"))
        .await
        .unwrap()
        .id;
    let panel = store.key_panel_usage(idle).await.unwrap();
    assert_eq!(panel["requests"], 0, "{panel}");
    assert_eq!(panel["last_active"], Value::Null, "{panel}");
}
