use reqwest::{Method, RequestBuilder};
use sepia_gateway::{
    Store,
    server::{AppState, app},
};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::net::TcpListener;

struct Gateway {
    store: Store,
    state: AppState,
    client: reqwest::Client,
    base: String,
    cookie: String,
    pool: sqlx::SqlitePool,
    _directory: tempfile::TempDir,
}

impl Gateway {
    async fn start() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("management-saves.db");
        let store = Store::connect(&path).await.unwrap();
        store
            .bootstrap("admin", "management-save-regression", "test", "test")
            .await
            .unwrap();
        let token = store.login_token("admin").await.unwrap();
        let state = AppState::for_testing(store.clone()).await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(
            axum::serve(
                listener,
                app(state.clone()).into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .into_future(),
        );
        let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", path.display()))
            .await
            .unwrap();
        Self {
            store,
            state,
            client: reqwest::Client::new(),
            base: format!("http://{address}"),
            cookie: format!("sepia_session={token}"),
            pool,
            _directory: directory,
        }
    }

    fn request(&self, method: Method, path: &str) -> RequestBuilder {
        self.client
            .request(method, format!("{}{path}", self.base))
            .header("cookie", &self.cookie)
    }

    async fn list(&self, path: &str) -> Value {
        self.request(Method::GET, path)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    async fn create_provider(&self) -> i64 {
        let result: Value = self
            .request(Method::POST, "/api/v1/providers")
            .json(&json!({
                "name":"provider", "protocol":"openai", "endpoint":"http://unused.test",
                "models":["m"], "secret":"upstream-secret"
            }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        result["id"].as_i64().unwrap()
    }
}

#[tokio::test]
async fn route_options_and_attempt_budget_roll_back_with_the_route() {
    let gateway = Gateway::start().await;
    let provider = gateway.create_provider().await;
    let mut route = json!({
        "slug":"atomic", "name":"original", "description":"", "patterns":["atomic"],
        "candidates":[[provider,"m"]], "strategy":"weighted", "weights":[7],
        "enabled":false, "max_attempts":4
    });
    sqlx::query("CREATE TRIGGER reject_route_options BEFORE UPDATE ON routes WHEN NEW.slug = 'atomic' BEGIN SELECT RAISE(FAIL, 'options rejected'); END")
        .execute(&gateway.pool).await.unwrap();
    let failed = gateway
        .request(Method::POST, "/api/v1/routes")
        .json(&route)
        .send()
        .await
        .unwrap();
    assert_eq!(failed.status(), 400);
    assert!(gateway.store.routes().await.unwrap().is_empty());
    let candidates: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM route_candidates")
        .fetch_one(&gateway.pool)
        .await
        .unwrap();
    assert_eq!(candidates, 0);
    sqlx::query("DROP TRIGGER reject_route_options")
        .execute(&gateway.pool)
        .await
        .unwrap();
    let created: Value = gateway
        .request(Method::POST, "/api/v1/routes")
        .json(&route)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created["id"].as_i64().unwrap();
    let path = format!("/api/v1/routes/{id}");
    let stored = gateway.store.route_by_id(id).await.unwrap().unwrap();
    assert!(!stored.enabled);
    assert_eq!(stored.strategy, "weighted");
    assert_eq!(stored.weights, vec![7]);
    assert_eq!(stored.max_attempts, Some(4));

    sqlx::query("CREATE TRIGGER reject_attempt_budget BEFORE UPDATE OF max_attempts ON routes WHEN NEW.max_attempts = 6 BEGIN SELECT RAISE(FAIL, 'budget rejected'); END")
        .execute(&gateway.pool).await.unwrap();
    route["name"] = json!("changed");
    route["enabled"] = json!(true);
    route["weights"] = json!([19]);
    route["max_attempts"] = json!(6);
    let before = gateway.list("/api/v1/routes").await;
    let failed = gateway
        .request(Method::PUT, &path)
        .json(&route)
        .send()
        .await
        .unwrap();
    assert_eq!(failed.status(), 400);
    assert_eq!(gateway.list("/api/v1/routes").await, before);
    sqlx::query("DROP TRIGGER reject_attempt_budget")
        .execute(&gateway.pool)
        .await
        .unwrap();
    gateway
        .request(Method::PUT, &path)
        .json(&route)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let stored = gateway.store.route_by_id(id).await.unwrap().unwrap();
    assert_eq!(stored.name, "changed");
    assert!(stored.enabled);
    assert_eq!(stored.weights, vec![19]);
    assert_eq!(stored.max_attempts, Some(6));

    route.as_object_mut().unwrap().remove("max_attempts");
    gateway
        .request(Method::PUT, &path)
        .json(&route)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(
        gateway
            .store
            .route_by_id(id)
            .await
            .unwrap()
            .unwrap()
            .max_attempts,
        Some(6)
    );
    route["max_attempts"] = Value::Null;
    gateway
        .request(Method::PUT, &path)
        .json(&route)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(
        gateway
            .store
            .route_by_id(id)
            .await
            .unwrap()
            .unwrap()
            .max_attempts,
        None
    );
    gateway
        .request(Method::POST, "/api/v1/keys")
        .json(&json!({"name":"auto-grant","models":["atomic"]}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    sqlx::query("CREATE TRIGGER reject_auto_grant BEFORE UPDATE OF models ON client_keys BEGIN SELECT RAISE(FAIL, 'grant rejected'); END")
        .execute(&gateway.pool).await.unwrap();
    let before_routes = gateway.list("/api/v1/routes").await;
    let before_keys = gateway.list("/api/v1/keys").await;
    route["slug"] = json!("next");
    route["patterns"] = json!(["next"]);
    let failed = gateway
        .request(Method::POST, "/api/v1/routes")
        .json(&route)
        .send()
        .await
        .unwrap();
    assert_eq!(failed.status(), 400);
    assert_eq!(gateway.list("/api/v1/routes").await, before_routes);
    assert_eq!(gateway.list("/api/v1/keys").await, before_keys);
}

#[tokio::test]
async fn provider_save_commits_addresses_and_all_key_changes_together() {
    let gateway = Gateway::start().await;
    let mut input = json!({
        "name":"unified-provider", "protocol":"openai", "endpoint":"http://first.test",
        "models":["m"], "secret":"", "mode":"unified", "enabled":false,
        "endpoints":[
            {"endpoint":"http://first.test", "secrets":["first-key","retained-key"]},
            {"endpoint":"http://second.test", "secrets":["second-key"]}
        ]
    });
    sqlx::query("CREATE TRIGGER reject_provider_key BEFORE INSERT ON provider_keys WHEN (SELECT COUNT(*) FROM provider_keys) > 0 BEGIN SELECT RAISE(FAIL, 'key rejected'); END")
        .execute(&gateway.pool).await.unwrap();
    let failed = gateway
        .request(Method::POST, "/api/v1/providers")
        .json(&input)
        .send()
        .await
        .unwrap();
    assert_eq!(failed.status(), 400);
    assert!(gateway.store.providers().await.unwrap().is_empty());
    for table in ["provider_models", "provider_endpoints", "provider_keys"] {
        let count: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
            .fetch_one(&gateway.pool)
            .await
            .unwrap();
        assert_eq!(count, 0, "failed creation left rows in {table}");
    }
    sqlx::query("DROP TRIGGER reject_provider_key")
        .execute(&gateway.pool)
        .await
        .unwrap();
    let created: Value = gateway
        .request(Method::POST, "/api/v1/providers")
        .json(&input)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created["key_count"], 3);
    let id = created["id"].as_i64().unwrap();
    let keys = gateway.store.provider_keys(id).await.unwrap();
    let removed = keys[0].id;
    let retained = keys[1].id;
    let endpoints = gateway.store.provider_endpoints(id).await.unwrap();
    input["name"] = json!("edited");
    input["enabled"] = json!(true);
    input["endpoints"] = json!([
        {"id":endpoints[0].id, "endpoint":"http://changed.test", "secrets":["new-key"]},
        {"id":endpoints[1].id, "endpoint":"http://second.test", "secrets":[]}
    ]);
    input["key_updates"] = json!([{"id":retained,"models":["m"]}]);
    input["removed_key_ids"] = json!([removed]);
    sqlx::query("CREATE TRIGGER reject_key_scope BEFORE UPDATE OF models ON provider_keys BEGIN SELECT RAISE(FAIL, 'scope rejected'); END")
        .execute(&gateway.pool).await.unwrap();
    let before = gateway.list("/api/v1/providers").await;
    let path = format!("/api/v1/providers/{id}");
    let failed = gateway
        .request(Method::PUT, &path)
        .json(&input)
        .send()
        .await
        .unwrap();
    assert_eq!(failed.status(), 400);
    assert_eq!(gateway.list("/api/v1/providers").await, before);
    sqlx::query("DROP TRIGGER reject_key_scope")
        .execute(&gateway.pool)
        .await
        .unwrap();

    let foreign_id = gateway.create_provider().await;
    let foreign_key = gateway.store.provider_keys(foreign_id).await.unwrap()[0].id;
    let before = gateway.list("/api/v1/providers").await;
    for (updates, removals) in [
        (json!([{"id":999999,"models":null}]), json!([removed])),
        (json!([{"id":foreign_key,"models":null}]), json!([removed])),
        (
            json!([{"id":retained,"models":null},{"id":retained,"models":["m"]}]),
            json!([removed]),
        ),
        (json!([{"id":retained,"models":null}]), json!([retained])),
        (json!([]), json!([removed, removed])),
    ] {
        let mut invalid = input.clone();
        invalid["key_updates"] = updates;
        invalid["removed_key_ids"] = removals;
        let failed = gateway
            .request(Method::PUT, &path)
            .json(&invalid)
            .send()
            .await
            .unwrap();
        assert_eq!(failed.status(), 400);
        assert_eq!(gateway.list("/api/v1/providers").await, before);
    }
    gateway
        .request(Method::PUT, &path)
        .json(&input)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let keys = gateway.store.provider_keys(id).await.unwrap();
    assert_eq!(keys.len(), 3);
    assert!(keys.iter().all(|key| key.id != removed));
    assert_eq!(
        keys.iter().find(|key| key.id == retained).unwrap().models,
        Some(vec!["m".into()])
    );
    assert_eq!(gateway.store.provider(id).await.unwrap().name, "edited");
    assert!(gateway.store.provider(id).await.unwrap().enabled);
    assert_eq!(
        gateway.store.provider_endpoints(id).await.unwrap()[0].endpoint,
        "http://changed.test"
    );

    input["mode"] = json!("single");
    input["endpoints"] =
        json!([{"id":endpoints[0].id,"endpoint":"http://changed.test","secrets":[]}]);
    input["removed_key_ids"] = json!([keys
        .iter()
        .find(|key| key.endpoint_id == Some(endpoints[1].id))
        .unwrap()
        .id]);
    input["key_updates"] = json!([{"id":retained,"models":null}]);
    gateway
        .request(Method::PUT, &path)
        .json(&input)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let keys = gateway.store.provider_keys(id).await.unwrap();
    assert_eq!(keys.len(), 2);
    assert_eq!(
        keys.iter().find(|key| key.id == retained).unwrap().models,
        None
    );
    assert_eq!(gateway.store.provider_endpoints(id).await.unwrap().len(), 1);
}

#[tokio::test]
async fn client_key_save_rolls_back_metadata_policy_and_enabled_state() {
    let gateway = Gateway::start().await;
    let mut input = json!({
        "name":"key", "models":["m"], "secret":"management-test-client-key",
        "enabled":false, "mcp_enabled":true, "mcp_write":true,
        "policy":{
            "ip_whitelist":["invalid-network"], "model_quotas":{},
            "allowed_groups":["official"], "excluded_providers":[], "model_groups":[]
        }
    });
    let failed = gateway
        .request(Method::POST, "/api/v1/keys")
        .json(&input)
        .send()
        .await
        .unwrap();
    assert_eq!(failed.status(), 400);
    assert!(gateway.store.client_keys().await.unwrap().is_empty());
    input["policy"]["ip_whitelist"] = json!(["10.0.0.0/8"]);
    let created: Value = gateway
        .request(Method::POST, "/api/v1/keys")
        .json(&input)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created.as_object().unwrap().len(), 1);
    let id = created["id"].as_i64().unwrap();
    let path = format!("/api/v1/keys/{id}");
    let key = &gateway.store.client_keys().await.unwrap()[0];
    assert!(!key.enabled);
    assert!(key.mcp_enabled && key.mcp_write);
    assert_eq!(
        gateway.store.client_policy(id).await.unwrap().ip_whitelist,
        vec!["10.0.0.0/8"]
    );
    let before = gateway.list("/api/v1/keys").await;
    input["name"] = json!("changed");
    input["enabled"] = json!(true);
    input["rpm"] = json!(12);
    input["policy"]["model_groups"] = json!([999999]);
    let failed = gateway
        .request(Method::PUT, &path)
        .json(&input)
        .send()
        .await
        .unwrap();
    assert_eq!(failed.status(), 400);
    assert_eq!(gateway.list("/api/v1/keys").await, before);
    input["policy"]["model_groups"] = json!([]);
    input["policy"]["ip_whitelist"] = json!(["127.0.0.1"]);
    sqlx::query("CREATE TRIGGER reject_key_enable BEFORE UPDATE OF enabled ON client_keys BEGIN SELECT RAISE(FAIL, 'enable rejected'); END")
        .execute(&gateway.pool).await.unwrap();
    let failed = gateway
        .request(Method::PUT, &path)
        .json(&input)
        .send()
        .await
        .unwrap();
    assert_eq!(failed.status(), 400);
    assert_eq!(gateway.list("/api/v1/keys").await, before);
    sqlx::query("DROP TRIGGER reject_key_enable")
        .execute(&gateway.pool)
        .await
        .unwrap();

    let mut omitted_options = input.clone();
    omitted_options["name"] = json!("key");
    omitted_options["rpm"] = json!(0);
    omitted_options.as_object_mut().unwrap().remove("enabled");
    omitted_options.as_object_mut().unwrap().remove("policy");
    omitted_options
        .as_object_mut()
        .unwrap()
        .remove("mcp_enabled");
    omitted_options.as_object_mut().unwrap().remove("mcp_write");
    gateway
        .request(Method::PUT, &path)
        .json(&omitted_options)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(gateway.list("/api/v1/keys").await, before);

    gateway
        .request(Method::PUT, &path)
        .json(&input)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let key = &gateway.store.client_keys().await.unwrap()[0];
    assert!(key.enabled);
    assert_eq!(key.name, "changed");
    assert_eq!(key.rpm, 12);
    assert_eq!(
        gateway.store.client_policy(id).await.unwrap().ip_whitelist,
        vec!["127.0.0.1"]
    );
    assert_eq!(
        gateway
            .store
            .copyable_client_key(id, &gateway.state.keys)
            .await
            .unwrap()
            .unwrap()
            .as_str(),
        "management-test-client-key"
    );
}

#[tokio::test]
async fn management_snapshot_failure_reports_committed_changes_and_publishes_events() {
    let gateway = Gateway::start().await;
    let provider = gateway.create_provider().await;
    let route = |slug: &str| {
        json!({
            "slug":slug,"name":slug,"description":"","patterns":[slug],"candidates":[[provider,"m"]]
        })
    };
    gateway
        .request(Method::POST, "/api/v1/routes")
        .json(&route("seed"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    gateway
        .request(Method::POST, "/api/v1/keys")
        .json(&json!({"name":"auto-grant","models":["seed"]}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    sqlx::query("DROP TABLE model_metadata")
        .execute(&gateway.pool)
        .await
        .unwrap();
    let mut events = gateway.state.events.subscribe();
    let failed = gateway
        .request(Method::POST, "/api/v1/routes")
        .json(&route("fresh"))
        .send()
        .await
        .unwrap();
    assert_eq!(failed.status(), 500);
    let body: Value = failed.json().await.unwrap();
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.starts_with("configuration saved; runtime snapshot refresh failed"));
    assert!(!message.contains("model_metadata") && !message.contains("no such table"));
    assert!(
        gateway
            .store
            .routes()
            .await
            .unwrap()
            .iter()
            .any(|route| route.slug == "fresh")
    );
    assert!(
        gateway.store.client_keys().await.unwrap()[0]
            .models
            .contains(&"fresh".to_string())
    );
    assert!(
        gateway
            .state
            .snapshots
            .get()
            .routes
            .iter()
            .all(|route| route.slug != "fresh")
    );
    let domains = tokio::time::timeout(Duration::from_secs(2), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(domains.contains(&"routes") && domains.contains(&"keys"));

    let failed = gateway
        .request(
            Method::POST,
            &format!("/api/v1/providers/{provider}/enabled"),
        )
        .json(&json!({"enabled":false}))
        .send()
        .await
        .unwrap();
    assert_eq!(failed.status(), 500);
    assert!(!gateway.store.provider(provider).await.unwrap().enabled);
    let domains = tokio::time::timeout(Duration::from_secs(2), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(domains.contains(&"providers") && domains.contains(&"routes"));
}

#[tokio::test]
async fn route_weight_validation_is_shared_and_omitted_weights_stay() {
    let gateway = Gateway::start().await;
    let provider = gateway.create_provider().await;
    let base_route = json!({
        "slug":"weighted", "name":"Weighted", "description":"", "patterns":["weighted"],
        "candidates":[[provider,"m"]], "strategy":"weighted", "weights":[7]
    });
    let mut mismatched = base_route.clone();
    mismatched["weights"] = json!([1, 2]);
    let failed = gateway
        .request(Method::POST, "/api/v1/routes")
        .json(&mismatched)
        .send()
        .await
        .unwrap();
    assert_eq!(failed.status(), 400);
    let mut empty_weights = base_route.clone();
    empty_weights["weights"] = json!([]);
    let failed = gateway
        .request(Method::POST, "/api/v1/routes")
        .json(&empty_weights)
        .send()
        .await
        .unwrap();
    assert_eq!(failed.status(), 400);
    let created: Value = gateway
        .request(Method::POST, "/api/v1/routes")
        .json(&base_route)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created["id"].as_i64().unwrap();
    let path = format!("/api/v1/routes/{id}");
    let updated = gateway
        .request(Method::PUT, &path)
        .json(&json!({
            "slug":"weighted", "name":"Renamed", "description":"", "patterns":["weighted"],
            "candidates":[[provider,"m"]], "enabled":true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(updated.status(), 200);
    let stored = gateway.store.route_by_id(id).await.unwrap().unwrap();
    assert_eq!(stored.name, "Renamed");
    assert_eq!(stored.weights, vec![7]);
    let before = gateway.list("/api/v1/routes").await;
    let failed = gateway
        .request(Method::PUT, &path)
        .json(&json!({
            "slug":"weighted", "name":"Should not save", "description":"",
            "patterns":["weighted"], "candidates":[[provider,"m"]],
            "strategy":"weighted", "weights":[1, 2], "enabled":true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(failed.status(), 400);
    assert_eq!(gateway.list("/api/v1/routes").await, before);
    let failed = gateway
        .request(Method::PUT, &path)
        .json(&json!({
            "slug":"weighted", "name":"Should not save", "description":"",
            "patterns":["weighted"], "candidates":[[provider,"m"]],
            "strategy":"weighted", "weights":[], "enabled":true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(failed.status(), 400);
    assert_eq!(gateway.list("/api/v1/routes").await, before);
}

#[tokio::test]
async fn route_creation_waits_for_an_inflight_attempt_writer_and_auto_grants_atomically() {
    let gateway = Gateway::start().await;
    let provider = gateway.create_provider().await;
    let first: Value = gateway
        .request(Method::POST, "/api/v1/routes")
        .json(&json!({
            "slug":"first", "name":"first", "description":"", "patterns":["first"],
            "candidates":[[provider,"m"]]
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let first_id = first["id"].as_i64().unwrap();
    gateway
        .request(Method::POST, "/api/v1/keys")
        .json(&json!({"name":"auto-grant","models":["first"]}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    sqlx::query("INSERT INTO requests (id, protocol, model, status, created_at) VALUES ('inflight-route-race', 'openai', 'm', 'success', '2026-12-18T00:00:00+00:00')")
        .execute(&gateway.pool)
        .await
        .unwrap();
    // Hold the SQLite write reservation while the route save starts. A
    // deferred save would read MAX(position) from its old snapshot, then fail
    // with SQLITE_BUSY_SNAPSHOT when this attempt writer commits before its
    // INSERT upgrades. BEGIN IMMEDIATE waits, then sees the committed state.
    let mut writer = gateway.pool.begin().await.unwrap();
    sqlx::query("INSERT INTO attempts (request_id, provider_id, model, status, created_at) VALUES ('inflight-route-race', ?, 'm', 'success', '2026-12-18T00:00:00+00:00')")
        .bind(provider)
        .execute(&mut *writer)
        .await
        .unwrap();
    let client = gateway.client.clone();
    let base = gateway.base.clone();
    let cookie = gateway.cookie.clone();
    let create = tokio::spawn(async move {
        client
            .post(format!("{base}/api/v1/routes"))
            .header("cookie", cookie)
            .json(&json!({
                "slug":"second", "name":"second", "description":"", "patterns":["second"],
                "candidates":[[provider,"m"]]
            }))
            .send()
            .await
            .unwrap()
    });
    tokio::time::sleep(Duration::from_millis(250)).await;
    writer.commit().await.unwrap();
    let response = create.await.unwrap();
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    let routes = gateway.store.routes().await.unwrap();
    assert_eq!(
        routes
            .iter()
            .map(|route| route.slug.as_str())
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
    assert_eq!(
        routes.iter().map(|route| route.id).collect::<Vec<_>>(),
        [first_id, routes[1].id]
    );
    let positions: Vec<i64> = sqlx::query_scalar("SELECT position FROM routes ORDER BY position")
        .fetch_all(&gateway.pool)
        .await
        .unwrap();
    assert_eq!(positions, [0, 1]);
    let keys = gateway.store.client_keys().await.unwrap();
    assert_eq!(keys[0].models, ["first", "second"]);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM attempts WHERE request_id = 'inflight-route-race'"
        )
        .fetch_one(&gateway.pool)
        .await
        .unwrap(),
        1
    );
}
