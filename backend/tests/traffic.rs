//! Application-layer traffic monitoring (`backend/src/traffic.rs` +
//! `traffic_rollup.rs`): the four byte directions are persisted per request /
//! attempt, windowed reads sum them exactly (rolled hours + raw edges), the
//! business rankings group by key and provider, the system scope is flushed
//! from the process meter, and the live rate reflects recent bytes.
use sepia_gateway::{
    Store,
    server::{AppState, app},
};
use serde_json::{Value, json};
use tokio::net::TcpListener;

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
    let path = directory.path().join("traffic.db");
    let store = Store::connect(&path).await.unwrap();
    let state = AppState::for_testing(store.clone()).await;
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

async fn sqlite_pool(path: &std::path::Path) -> sqlx::SqlitePool {
    let url = format!("sqlite://{}", path.display().to_string().replace('\\', "/"));
    sqlx::SqlitePool::connect(&url).await.unwrap()
}

/// A settled request with client bytes plus one attempt with upstream bytes,
/// backdated into a closed hour so the rollup walk aggregates it.
async fn seeded_request(
    pool: &sqlx::SqlitePool,
    id: &str,
    key: i64,
    provider: i64,
    created_at: chrono::DateTime<chrono::Utc>,
    client: (i64, i64),
    upstream: (i64, i64),
) {
    sqlx::query(
        "INSERT INTO requests (id, client_key_id, protocol, model, status, created_at, bytes_from_client, bytes_to_client) VALUES (?, ?, 'openai', 'm', 'success', ?, ?, ?)",
    )
    .bind(id)
    .bind(key)
    .bind(created_at.to_rfc3339())
    .bind(client.0)
    .bind(client.1)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO attempts (request_id, provider_id, model, status, created_at, bytes_to_upstream, bytes_from_upstream) VALUES (?, ?, 'm', 'success', ?, ?, ?)",
    )
    .bind(id)
    .bind(provider)
    .bind(created_at.to_rfc3339())
    .bind(upstream.0)
    .bind(upstream.1)
    .execute(pool)
    .await
    .unwrap();
}

async fn traffic(client: &reqwest::Client, base: &str, cookie: &str, scope: &str) -> Value {
    client
        .get(format!(
            "{base}/api/v1/traffic?period=24 hours&scope={scope}"
        ))
        .header("cookie", cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

#[tokio::test]
async fn business_window_sums_client_and_upstream_bytes_and_ranks_groups() {
    let (base, client, store, path, _directory, _server, state) = harness().await;
    let cookie = bootstrap_and_login(&client, &base).await;
    let pool = sqlite_pool(&path).await;
    for id in [11, 12] {
        sqlx::query("INSERT INTO client_keys (id, token_hash, name, models, token_limit, max_amount_micros, rpm, tpm) VALUES (?, ?, 'k', '[]', 0, 0, 0, 0)")
            .bind(id).bind(format!("hash-{id}")).execute(&pool).await.unwrap();
    }
    for (id, name) in [(21, "channel-a"), (22, "channel-b")] {
        sqlx::query(
            "INSERT INTO providers (id, name, protocol, endpoint) VALUES (?, ?, 'openai', '')",
        )
        .bind(id)
        .bind(name)
        .execute(&pool)
        .await
        .unwrap();
    }
    let hour = sepia_gateway::rollup::floor_hour(chrono::Utc::now()) - chrono::Duration::hours(2);
    // Two keys, two providers, distinct byte weights so the ranking order is
    // observable and the totals are the exact sum of every direction.
    seeded_request(&pool, "a", 11, 21, hour, (100, 200), (10, 20)).await;
    seeded_request(&pool, "b", 11, 22, hour, (300, 400), (30, 40)).await;
    seeded_request(&pool, "c", 12, 21, hour, (500, 600), (50, 60)).await;
    while store.maintain_traffic_rollup_step().await.unwrap() {}

    let value = traffic(&client, &base, &cookie, "business").await;
    assert_eq!(value["totals"]["from_client"], 900);
    assert_eq!(value["totals"]["to_client"], 1200);
    assert_eq!(value["totals"]["to_upstream"], 90);
    assert_eq!(value["totals"]["from_upstream"], 120);
    assert_eq!(value["scope"], "business");
    assert_eq!(value["window"]["bucket_seconds"], 3600);

    // Key ranking uses client bytes: key 12 (1100) before key 11 (1000).
    let keys = value["keys"].as_array().unwrap();
    assert_eq!(keys[0]["key_id"], 12);
    assert_eq!(keys[0]["bytes"], 1100);
    assert_eq!(keys[1]["key_id"], 11);
    assert_eq!(keys[1]["bytes"], 1000);
    // Provider ranking uses upstream bytes: provider 21 (30+... ) vs 22.
    let providers = value["providers"].as_array().unwrap();
    assert_eq!(providers[0]["provider_id"], 21);
    assert_eq!(providers[0]["bytes"], 30 + 110);
    assert_eq!(providers[1]["provider_id"], 22);
    assert_eq!(providers[1]["bytes"], 70);

    // The hourly series carries the same four directions on the bucket key.
    let series = value["series"].as_array().unwrap();
    assert!(!series.is_empty());
    let point = &series[0];
    assert_eq!(point["from_client"], 900);
    assert_eq!(point["to_client"], 1200);

    // System scope has no business rows and no rankings.
    let system = traffic(&client, &base, &cookie, "system").await;
    assert_eq!(system["totals"]["from_client"], 0);
    assert!(system["keys"].as_array().unwrap().is_empty());
    assert!(system["providers"].as_array().unwrap().is_empty());

    // The live meter records recent business bytes for the rate labels.
    state
        .traffic
        .record_business(sepia_gateway::traffic::Direction::FromClient, 5000);
    let live: Value = client
        .get(format!("{base}/api/v1/traffic/live"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(live["business"]["rates"]["from_client"].as_f64().unwrap() > 0.0);
    assert_eq!(live["business"]["totals"]["from_client"], 5000);
}

#[tokio::test]
async fn system_flush_accumulates_into_the_current_hour_and_reads_back() {
    let (base, client, store, path, _directory, _server, state) = harness().await;
    let cookie = bootstrap_and_login(&client, &base).await;
    // Record + flush synchronously (no in-flight console read can race the delta).
    state
        .traffic
        .record_system(sepia_gateway::traffic::Direction::FromClient, 1000);
    state
        .traffic
        .record_system(sepia_gateway::traffic::Direction::ToClient, 2000);
    let delta = state.traffic.take_system_delta();
    assert_eq!(delta[2], 0);
    assert_eq!(delta[3], 0);
    let base_in = delta[0] - 1000;
    let base_out = delta[1] - 2000;
    store.flush_system_traffic(delta).await.unwrap();
    // A second flush adds to the same hour rather than replacing it.
    state
        .traffic
        .record_system(sepia_gateway::traffic::Direction::FromClient, 500);
    store
        .flush_system_traffic(state.traffic.take_system_delta())
        .await
        .unwrap();

    let pool = sqlite_pool(&path).await;
    let stored: (i64, i64) = sqlx::query_as(
        "SELECT bytes_from_client, bytes_to_client FROM traffic_hourly WHERE dimension = 'system'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(stored.0 - base_in as i64, 1500);
    assert_eq!(stored.1 - base_out as i64, 2000);

    let value = traffic(&client, &base, &cookie, "system").await;
    assert!(value["totals"]["from_client"].as_i64().unwrap() >= 1500);
    assert!(value["totals"]["to_client"].as_i64().unwrap() >= 2000);
    assert_eq!(value["totals"]["from_upstream"], 0);
    // The flushed hour appears in the system series.
    assert!(!value["series"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn an_in_flight_hour_is_re_aggregated_once_the_request_settles() {
    let (base, client, store, path, _directory, _server, _state) = harness().await;
    let cookie = bootstrap_and_login(&client, &base).await;
    let pool = sqlite_pool(&path).await;
    sqlx::query("INSERT INTO client_keys (id, token_hash, name, models, token_limit, max_amount_micros, rpm, tpm) VALUES (11, '', 'k', '[]', 0, 0, 0, 0)")
        .execute(&pool).await.unwrap();
    let hour = sepia_gateway::rollup::floor_hour(chrono::Utc::now()) - chrono::Duration::hours(2);
    // A request still in flight inside a closed hour: its bytes are not final.
    sqlx::query(
        "INSERT INTO requests (id, client_key_id, protocol, model, status, created_at, bytes_from_client) VALUES ('open', 11, 'openai', 'm', 'pending', ?, 100)",
    )
    .bind(hour.to_rfc3339())
    .execute(&pool)
    .await
    .unwrap();
    while store.maintain_traffic_rollup_step().await.unwrap() {}
    let dirty: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM traffic_hourly_dirty WHERE hour = ?")
        .bind(sepia_gateway::rollup::hour_key(hour))
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(dirty, 1);

    // Settle it with real client bytes; the next read repairs the dirty hour.
    sqlx::query("UPDATE requests SET status = 'success', bytes_to_client = 900 WHERE id = 'open'")
        .execute(&pool)
        .await
        .unwrap();
    let value = traffic(&client, &base, &cookie, "business").await;
    assert_eq!(value["totals"]["from_client"], 100);
    assert_eq!(value["totals"]["to_client"], 900);
}
