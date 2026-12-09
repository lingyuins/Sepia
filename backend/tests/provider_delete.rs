use reqwest::Client;
use sepia_gateway::{
    Store,
    server::{AppState, app},
};
use serde_json::{Value, json};
use tokio::net::TcpListener;

async fn login(client: &Client, base: &str, username: &str) -> String {
    let response = client
        .post(format!("{base}/api/v1/auth/login"))
        .json(&json!({"username":username,"password":"test-password"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn permanent_provider_delete_cleans_configuration_and_preserves_history() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("delete.db");
    let store = Store::connect(&path).await.unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let snapshots = state.snapshots.clone();
    let events = state.events.clone();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(
        axum::serve(
            listener,
            app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .into_future(),
    );
    let client = Client::new();
    let bootstrap = client
        .post(format!("{base}/api/v1/auth/bootstrap"))
        .json(&json!({"username":"admin","password":"test-password","token":"test"}))
        .send()
        .await
        .unwrap();
    assert_eq!(bootstrap.status(), 200);
    let admin = login(&client, &base, "admin").await;
    for role in ["editor", "viewer"] {
        let created = client
            .post(format!("{base}/api/v1/users"))
            .header("cookie", &admin)
            .json(&json!({"username":role,"password":"test-password","role":role}))
            .send()
            .await
            .unwrap();
        assert_eq!(created.status(), 200);
    }
    let mut ids = Vec::new();
    for name in ["Delete me", "Keep me"] {
        let response = client
            .post(format!("{base}/api/v1/providers"))
            .header("cookie", &admin)
            .json(&json!({"name":name,"protocol":"openai","mode":"unified","endpoint":"http://127.0.0.1:9","secret":"first",
            "models":["m"],"endpoints":[
                {"endpoint":"http://127.0.0.1:9","secrets":["first"]},
                {"endpoint":"http://127.0.0.1:10","secrets":["second"]}
            ]}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        ids.push(
            response.json::<Value>().await.unwrap()["id"]
                .as_i64()
                .unwrap(),
        );
    }
    let (deleted, kept) = (ids[0], ids[1]);
    for (slug, candidates) in [
        ("mixed", json!([[deleted, "m"], [kept, "m"]])),
        ("only-deleted", json!([[deleted, "m"]])),
        ("unrelated", json!([[kept, "m"]])),
    ] {
        let response = client
            .post(format!("{base}/api/v1/routes"))
            .header("cookie", &admin)
            .json(&json!({"slug":slug,"name":slug,"description":"","patterns":[slug],"candidates":candidates}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
    }
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!("sqlite://{}", path.display()))
        .await
        .unwrap();
    sqlx::query("INSERT INTO routes (slug, patterns, position) VALUES ('already-empty', '[]', 99)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO requests (id, protocol, model, status, input_tokens, output_tokens, cost_micros, created_at) VALUES ('history', 'openai', 'm', 'success', 12, 7, 123, '2026-12-09T00:00:00+00:00')")
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO attempts (request_id, provider_id, model, status, input_tokens, output_tokens, latency_ms, created_at) VALUES ('history', ?, 'm', 'success', 12, 7, 42, '2026-12-09T00:00:00+00:00')")
        .bind(deleted).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO request_bodies (request_id, request_body, response_body, created_at) VALUES ('history', 'request', 'response', '2026-12-09T00:00:00+00:00')")
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO client_keys (id, token_hash, name, models, token_limit, max_amount_micros, rpm, tpm) VALUES (99, 'task-key-hash', 'task key', '[\"m\"]', 0, 0, 0, 0)")
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO auxiliary_tasks (task_id, client_key_id, provider_id, kind, model, created_at) VALUES ('video-task', 99, ?, 'video', 'm', '2026-12-09T00:00:00+00:00')")
        .bind(deleted).execute(&pool).await.unwrap();
    let endpoint = format!("{base}/api/v1/providers/{deleted}");
    assert_eq!(client.delete(&endpoint).send().await.unwrap().status(), 401);
    let viewer = login(&client, &base, "viewer").await;
    assert_eq!(
        client
            .delete(&endpoint)
            .header("cookie", &viewer)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert!(store.provider(deleted).await.is_ok());

    // Failure at the final delete must roll back the earlier candidate and
    // history updates, not leave a half-deleted channel.
    sqlx::query("CREATE TRIGGER reject_provider_delete BEFORE DELETE ON providers BEGIN SELECT RAISE(ABORT, 'blocked'); END")
        .execute(&pool).await.unwrap();
    let failed = client
        .delete(&endpoint)
        .header("cookie", &admin)
        .send()
        .await
        .unwrap();
    assert_eq!(failed.status(), 500);
    assert_eq!(
        store
            .routes()
            .await
            .unwrap()
            .iter()
            .find(|r| r.slug == "mixed")
            .unwrap()
            .candidates
            .len(),
        2
    );
    assert!(
        store
            .routes()
            .await
            .unwrap()
            .iter()
            .any(|r| r.slug == "only-deleted")
    );
    assert_eq!(
        store.attempts("history").await.unwrap()[0].provider_id,
        Some(deleted)
    );
    sqlx::query("DROP TRIGGER reject_provider_delete")
        .execute(&pool)
        .await
        .unwrap();

    let mut receiver = events.subscribe();
    let editor = login(&client, &base, "editor").await;
    let response = client
        .delete(&endpoint)
        .header("cookie", &editor)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let domains = tokio::time::timeout(std::time::Duration::from_secs(1), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(domains, ["providers", "routes"]);
    assert!(store.provider(deleted).await.is_err());
    assert!(store.provider(kept).await.is_ok());
    for table in [
        "provider_keys",
        "provider_models",
        "provider_endpoints",
        "route_candidates",
        "auxiliary_tasks",
    ] {
        let count: i64 = sqlx::query_scalar(&format!(
            "SELECT COUNT(*) FROM {table} WHERE provider_id = ?"
        ))
        .bind(deleted)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 0, "{table} still refers to the removed provider");
    }
    let routes = store.routes().await.unwrap();
    assert_eq!(routes.len(), 3);
    assert_eq!(
        routes
            .iter()
            .find(|r| r.slug == "mixed")
            .unwrap()
            .candidates,
        [(kept, "m".into())]
    );
    assert!(routes.iter().any(|r| r.slug == "already-empty"));
    assert!(routes.iter().any(|r| r.slug == "unrelated"));
    let snapshot = snapshots.get();
    assert!(!snapshot.providers.iter().any(|p| p.id == deleted));
    assert!(!snapshot.routes.iter().any(|r| r.slug == "only-deleted"));
    assert_eq!(
        snapshot
            .routes
            .iter()
            .find(|r| r.slug == "mixed")
            .unwrap()
            .candidates,
        [(kept, "m".into())]
    );
    let history = store.requests().await.unwrap();
    assert_eq!(
        (
            history[0].input_tokens,
            history[0].output_tokens,
            history[0].cost_micros
        ),
        (12, 7, 123)
    );
    let attempts = store.attempts("history").await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].provider_id, None);
    assert_eq!(attempts[0].model, "m");
    assert_eq!(
        store.request_bodies("history").await.unwrap(),
        Some(("request".into(), Some("response".into())))
    );
    assert_eq!(
        client
            .delete(&endpoint)
            .header("cookie", &admin)
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    let response = client
        .delete(format!("{base}/api/v1/providers/{kept}"))
        .header("cookie", &admin)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(store.providers().await.unwrap().is_empty());
    assert_eq!(
        store.routes().await.unwrap().len(),
        1,
        "only the unrelated empty route survives"
    );
    server.abort();
    pool.close().await;
}
