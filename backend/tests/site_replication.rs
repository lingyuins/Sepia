//! Primary / replica site roles (`backend/src/replication.rs`): a replica
//! mirrors its primary's configuration — channels with their upstream
//! secrets, routes, client keys and workspace settings — re-encrypted under
//! its own master key, refuses configuration writes of its own, detects
//! changes and can be promoted back to a primary.

use axum::{Router, response::IntoResponse, routing::any};
use sepia_gateway::{
    KeyStore,
    server::{AppState, app},
    store::Store,
};
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::{Notify, watch};

const PASSWORD: &str = "correct horse";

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

/// Chat upstream that only serves `gpt-a` to the single key `gpt-key`.
async fn chat_upstream() -> SocketAddr {
    let handler = any(|request: axum::extract::Request| async move {
        let path = request.uri().path().to_string();
        let secret = request
            .headers()
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string();
        let _ = axum::body::to_bytes(request.into_body(), 1024 * 1024)
            .await
            .unwrap();
        if secret != "Bearer gpt-key" {
            return axum::http::StatusCode::UNAUTHORIZED.into_response();
        }
        if path.ends_with("/models") {
            return axum::Json(json!({"data":[{"id":"gpt-a"}]})).into_response();
        }
        axum::Json(json!({"id":"chat_1","model":"gpt-a","choices":[{"index":0,"message":{"role":"assistant","content":"mirror pong"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":1}}))
            .into_response()
    });
    serve(Router::new().fallback(handler)).await
}

struct Gateway {
    address: SocketAddr,
    store: Store,
    state: AppState,
    cookie: String,
    /// Keeps the database directory alive for as long as the gateway runs:
    /// dropping it deletes the SQLite file while a new pool connection or a
    /// snapshot refresh still needs to open it (Linux CI unlinks it at once).
    _directory: tempfile::TempDir,
}

impl Gateway {
    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.address)
    }
    async fn request(&self, method: reqwest::Method, path: &str, body: Value) -> (u16, Value) {
        let response = reqwest::Client::new()
            .request(method.clone(), self.url(path))
            .header("cookie", &self.cookie)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        let text = response.text().await.unwrap_or_default();
        let value = serde_json::from_str(&text).unwrap_or(Value::Null);
        (status, value)
    }
    async fn get(&self, path: &str) -> Value {
        self.request(reqwest::Method::GET, path, Value::Null)
            .await
            .1
    }
    /// Starts the manual sync and returns its job snapshot.
    async fn sync_now(&self) -> (u16, Value) {
        self.request(reqwest::Method::POST, "/api/v1/site/sync", Value::Null)
            .await
    }
    /// Follows the manual sync job until it ended; returns the final snapshot.
    async fn follow_sync(&self) -> Value {
        loop {
            let job = self.get("/api/v1/site/sync").await;
            assert_ne!(job, Value::Null, "a sync job must exist");
            if matches!(job["phase"].as_str(), Some("done" | "failed")) {
                return job;
            }
            assert!(
                job["result"].is_null(),
                "no result before the job ends: {job}"
            );
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }
}

/// A stand-in primary: every request is forwarded to `primary`, but the
/// snapshot route is held once `holding` is on, until the test releases it.
/// `arrived` tells the test the held request has reached the stand-in.
async fn held_snapshot_primary(
    primary: SocketAddr,
    holding: watch::Receiver<bool>,
    arrived: Arc<Notify>,
) -> SocketAddr {
    let handler = any(move |request: axum::extract::Request| {
        let primary = primary.to_string();
        let holding = holding.clone();
        let arrived = arrived.clone();
        async move {
            let path = request.uri().path().to_string();
            let (parts, body) = request.into_parts();
            let bytes = axum::body::to_bytes(body, 16 * 1024 * 1024).await.unwrap();
            let method = reqwest::Method::from_bytes(parts.method.as_str().as_bytes()).unwrap();
            let mut forwarded = reqwest::Client::new()
                .request(method, format!("http://{primary}{path}"))
                .body(bytes);
            for (name, value) in parts.headers.iter() {
                if name != reqwest::header::HOST {
                    forwarded = forwarded.header(name, value);
                }
            }
            if path.ends_with("/replica/snapshot") && *holding.borrow() {
                arrived.notify_one();
                let mut holding = holding;
                while *holding.borrow() {
                    if holding.changed().await.is_err() {
                        break;
                    }
                }
            }
            let response = forwarded.send().await.unwrap();
            let status = axum::http::StatusCode::from_u16(response.status().as_u16()).unwrap();
            let headers = response.headers().clone();
            let bytes = response.bytes().await.unwrap();
            let mut answer = axum::response::Response::builder().status(status);
            for (name, value) in headers.iter() {
                if name != reqwest::header::CONTENT_LENGTH
                    && name != reqwest::header::TRANSFER_ENCODING
                {
                    answer = answer.header(name, value);
                }
            }
            answer.body(axum::body::Body::from(bytes)).unwrap()
        }
    });
    serve(Router::new().fallback(handler)).await
}

/// A gateway initialized with the given role and signed in as administrator.
async fn gateway(name: &str, role: Option<&str>, master: [u8; 32]) -> Gateway {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("site.db"))
        .await
        .unwrap();
    let mut state = AppState::for_testing(store.clone()).await;
    state.keys = KeyStore::from_backup_master(master);
    let address = serve(app(state.clone())).await;
    let client = reqwest::Client::new();
    let mut bootstrap =
        json!({"username":"admin","password":PASSWORD,"token":state.bootstrap_token});
    if let Some(role) = role {
        bootstrap["site_role"] = json!(role);
    }
    let response = client
        .post(format!("http://{address}/api/v1/auth/bootstrap"))
        .json(&bootstrap)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "bootstrap of {name}");
    let login = client
        .post(format!("http://{address}/api/v1/auth/login"))
        .json(&json!({"username":"admin","password":PASSWORD}))
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), 200, "login of {name}");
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
    Gateway {
        address,
        store,
        state,
        cookie,
        _directory: directory,
    }
}

async fn create_provider(gateway: &Gateway, name: &str, endpoint: &str) -> i64 {
    let (status, body) = gateway
        .request(
            reqwest::Method::POST,
            "/api/v1/providers",
            json!({"name":name,"protocol":"openai","endpoint":endpoint,"models":["gpt-a"],"secret":"gpt-key","group_id":"official","enabled":true}),
        )
        .await;
    assert_eq!(status, 200, "provider {name}: {body}");
    body["id"].as_i64().unwrap()
}

async fn issue_pairing(gateway: &Gateway, name: &str) -> (i64, String) {
    let (status, body) = gateway
        .request(
            reqwest::Method::POST,
            "/api/v1/site/pairings",
            json!({"name":name}),
        )
        .await;
    assert_eq!(status, 201, "pairing: {body}");
    (
        body["id"].as_i64().unwrap(),
        body["token"].as_str().unwrap().to_string(),
    )
}

async fn pair(replica: &Gateway, primary: &Gateway, token: &str, confirm: bool) -> Value {
    let (status, body) = replica
        .request(
            reqwest::Method::POST,
            "/api/v1/site/pair",
            json!({"primary_url":format!("http://{}", primary.address),"token":token,"confirm":confirm}),
        )
        .await;
    assert_eq!(status, 200, "pair: {body}");
    body
}

#[tokio::test]
async fn replica_mirrors_primary_configuration_and_serves_with_its_own_key() {
    let upstream = chat_upstream().await;
    let primary = gateway("primary", None, [1; 32]).await;
    let replica = gateway("replica", Some("replica"), [2; 32]).await;

    // The chosen role is visible before and after pairing; the session
    // carries it so the console can mark the site read-only.
    assert_eq!(replica.get("/api/v1/site").await["role"], "replica");
    assert_eq!(primary.get("/api/v1/site").await["role"], "primary");
    let session: Value = reqwest::Client::new()
        .get(replica.url("/api/v1/auth/session"))
        .header("cookie", &replica.cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(session["site_role"], "replica");

    let provider_id = create_provider(&primary, "mirror", &format!("http://{upstream}")).await;
    let (status, route) = primary
        .request(
            reqwest::Method::POST,
            "/api/v1/routes",
            json!({"slug":"mirror-route","name":"Mirror","description":"","patterns":["mirror-route"],"candidates":[[provider_id,"gpt-a"]]}),
        )
        .await;
    assert_eq!(status, 200, "route: {route}");
    let (status, key) = primary
        .request(
            reqwest::Method::POST,
            "/api/v1/keys",
            json!({"name":"client","models":["*"],"token_limit":0,"max_amount_micros":0,"rpm":0,"tpm":0,"secret":"client-mirror-secret"}),
        )
        .await;
    assert_eq!(status, 200, "key: {key}");
    let (status, _) = primary
        .request(
            reqwest::Method::POST,
            "/api/v1/settings",
            json!({"max_attempts":5,"workspace_name":"Primary Site"}),
        )
        .await;
    assert_eq!(status, 200, "settings");
    let (_, token) = issue_pairing(&primary, "office").await;

    // A site-local setting stays the replica's own.
    let (status, _) = replica
        .request(
            reqwest::Method::POST,
            "/api/v1/settings",
            json!({"workspace_name":"Replica Site","max_attempts":1}),
        )
        .await;
    assert_eq!(status, 200, "replica settings");

    let paired = pair(&replica, &primary, &token, false).await;
    assert_eq!(paired["status"], "paired", "{paired}");
    let link = &paired["link"];
    assert_eq!(link["primary_name"], "Primary Site");
    assert!(link["sync_error"].is_null(), "{link}");
    assert!(link["last_sync_version"].as_i64().unwrap() >= 1);

    // Each side shows the other's state: the primary sees the replica's
    // build and applied configuration version (reported on every request)
    // and counts it online; the replica saw the primary answer and knows
    // the build it runs.
    let primary_site = primary.get("/api/v1/site").await;
    let pairing = &primary_site["pairings"][0];
    assert_eq!(pairing["name"], "office");
    assert_eq!(pairing["online"], true, "{pairing}");
    assert_eq!(
        pairing["replica_version"],
        sepia_gateway::self_update::CURRENT_VERSION
    );
    assert_eq!(
        pairing["sync_version"], primary_site["config_version"],
        "{pairing}"
    );
    assert!(!pairing["last_seen_at"].is_null());
    assert_eq!(pairing["behind"], false, "{pairing}");
    assert_eq!(pairing["outdated"], false, "{pairing}");
    assert_eq!(primary_site["replicas"]["total"], 1);
    assert_eq!(primary_site["replicas"]["online"], 1);
    assert_eq!(primary_site["replicas"]["behind"], 0);
    let replica_site = replica.get("/api/v1/site").await;
    let seen = &replica_site["link"];
    assert_eq!(seen["contact_state"], "online", "{seen}");
    assert!(!seen["last_contact_at"].is_null(), "{seen}");
    assert_eq!(
        seen["primary_version"],
        sepia_gateway::self_update::CURRENT_VERSION
    );
    assert!(seen["last_sync_error"].is_null(), "{seen}");

    // The configuration landed on the replica.
    let providers = replica.store.providers().await.unwrap();
    assert_eq!(providers.len(), 1);
    assert_eq!(providers[0].name, "mirror");
    assert!(
        replica
            .store
            .routes()
            .await
            .unwrap()
            .iter()
            .any(|route| route.slug == "mirror-route")
    );
    let keys = replica.store.client_keys().await.unwrap();
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0].name, "client");
    let settings = replica.store.settings().await.unwrap();
    assert_eq!(
        settings["max_attempts"],
        json!(5),
        "mirrored settings follow the primary"
    );
    assert_eq!(
        settings["workspace_name"],
        json!("Replica Site"),
        "site-local settings stay"
    );

    // The replica holds a DIFFERENT master key than the primary (see
    // `gateway`), so serving the request below proves the upstream secret was
    // re-encrypted under the replica's own key — the primary's ciphertext
    // would not decrypt here.

    // The replica serves inference with the mirrored client key and channel.
    let response = reqwest::Client::new()
        .post(replica.url("/v1/chat/completions"))
        .header("authorization", "Bearer client-mirror-secret")
        .json(&json!({"model":"mirror-route","messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "mirror pong");

    // A replica refuses configuration writes; its own accounts stay editable.
    let (status, body) = replica
        .request(
            reqwest::Method::POST,
            "/api/v1/providers",
            json!({"name":"local","protocol":"openai","endpoint":"http://127.0.0.1:1","models":["m"],"secret":"x"}),
        )
        .await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"], "replica_readonly");
    let (status, body) = replica
        .request(reqwest::Method::POST, "/api/v1/routes", json!({"slug":"x"}))
        .await;
    assert_eq!(status, 409, "{body}");
    let (status, _) = replica
        .request(
            reqwest::Method::POST,
            "/api/v1/users",
            json!({"username":"viewer","password":PASSWORD,"role":"viewer"}),
        )
        .await;
    assert_eq!(status, 200, "console accounts stay local to the replica");

    // A change on the primary is picked up without a forced sync.
    let (status, _) = primary
        .request(
            reqwest::Method::POST,
            &format!("/api/v1/providers/{provider_id}/enabled"),
            json!({"enabled":false}),
        )
        .await;
    assert_eq!(status, 200, "provider toggle");
    let applied = sepia_gateway::replication::sync_once(&replica.state, false, None)
        .await
        .unwrap()
        .expect("the version changed");
    assert!(applied.rows >= 1);
    assert!(!replica.store.providers().await.unwrap()[0].enabled);
    // Nothing else changed: the next check finds nothing to do.
    assert!(
        sepia_gateway::replication::sync_once(&replica.state, false, None)
            .await
            .unwrap()
            .is_none()
    );

    // Promotion keeps the mirrored configuration and reopens writes.
    let (status, body) = replica
        .request(reqwest::Method::PUT, "/api/v1/site", Value::Null)
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["role"], "primary");
    assert_eq!(replica.get("/api/v1/site").await["role"], "primary");
    assert!(create_provider(&replica, "after-promotion", "http://127.0.0.1:1").await > 0);
}

#[tokio::test]
async fn a_primary_with_far_more_channels_confirms_before_it_becomes_a_replica() {
    let small = gateway("small", None, [3; 32]).await;
    let large = gateway("large", None, [4; 32]).await;
    create_provider(&small, "only", "http://127.0.0.1:1").await;
    for index in 0..4 {
        create_provider(&large, &format!("channel-{index}"), "http://127.0.0.1:1").await;
    }
    let (_, large_pairing) = issue_pairing(&large, "will be revoked").await;
    let (_, small_pairing) = issue_pairing(&small, "large").await;

    let asked = pair(&large, &small, &small_pairing, false).await;
    assert_eq!(asked["status"], "confirm", "{asked}");
    let comparison = &asked["comparison"];
    assert_eq!(comparison["local_providers"], 4);
    assert_eq!(comparison["primary_providers"], 1);
    // Nothing changed yet: the gateway is still a primary with its pairing.
    let state = large.get("/api/v1/site").await;
    assert_eq!(state["role"], "primary");
    assert_eq!(state["pairings"].as_array().unwrap().len(), 1);

    let paired = pair(&large, &small, &small_pairing, true).await;
    assert_eq!(paired["status"], "paired", "{paired}");
    let state = large.get("/api/v1/site").await;
    assert_eq!(state["role"], "replica");
    assert!(
        state["pairings"].as_array().unwrap().is_empty(),
        "a replica never issues pairings"
    );
    assert!(
        large.store.pairings().await.unwrap().is_empty(),
        "the pairings it issued were revoked"
    );
    assert_eq!(
        large.store.providers().await.unwrap().len(),
        1,
        "the primary's configuration replaced the local one"
    );
    assert!(
        small
            .store
            .pairings()
            .await
            .unwrap()
            .iter()
            .any(|pairing| pairing.name == "large"),
        "the primary keeps the pairing it issued"
    );
    assert!(!large_pairing.is_empty());

    // The large gateway can no longer serve as a source.
    let refused = reqwest::Client::new()
        .get(large.url("/api/v1/replica/manifest"))
        .header("authorization", format!("Bearer {large_pairing}"))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 409);
}

#[tokio::test]
async fn a_revoked_pairing_stops_updates_while_the_replica_keeps_serving() {
    let upstream = chat_upstream().await;
    let primary = gateway("primary", None, [5; 32]).await;
    let replica = gateway("replica", Some("replica"), [6; 32]).await;
    create_provider(&primary, "mirror", &format!("http://{upstream}")).await;
    let (pairing_id, token) = issue_pairing(&primary, "office").await;
    pair(&replica, &primary, &token, false).await;

    // Only the hash of the token is stored, and the wrong token is refused.
    let wrong = reqwest::Client::new()
        .get(primary.url("/api/v1/replica/manifest"))
        .header("authorization", "Bearer sepia_replica_wrong")
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), 401);
    let manifest: Value = reqwest::Client::new()
        .get(primary.url("/api/v1/replica/manifest"))
        .header("authorization", format!("Bearer {token}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(manifest["pairing_id"], pairing_id);
    assert!(manifest["counts"]["providers"].as_i64().unwrap() >= 1);

    let (status, _) = primary
        .request(
            reqwest::Method::DELETE,
            &format!("/api/v1/site/pairings/{pairing_id}"),
            Value::Null,
        )
        .await;
    assert_eq!(status, 204);
    let (status, started) = replica.sync_now().await;
    assert_eq!(status, 202, "{started}");
    let synced = replica.follow_sync().await;
    assert_eq!(synced["phase"], "failed", "{synced}");
    let synced = &synced["result"];
    assert_eq!(synced["ok"], false, "{synced}");
    assert_eq!(synced["link"]["last_sync_error"], "token_rejected");
    assert_eq!(
        replica.store.providers().await.unwrap().len(),
        1,
        "the last configuration stays"
    );
    let pairings = primary.get("/api/v1/site").await["pairings"]
        .as_array()
        .unwrap()
        .clone();
    assert!(pairings.is_empty());
}

#[tokio::test]
async fn sync_removes_what_the_primary_deleted_and_keeps_the_replicas_history() {
    let upstream = chat_upstream().await;
    let primary = gateway("primary", None, [9; 32]).await;
    let replica = gateway("replica", Some("replica"), [10; 32]).await;
    let provider_id = create_provider(&primary, "mirror", &format!("http://{upstream}")).await;
    let (status, route) = primary
        .request(
            reqwest::Method::POST,
            "/api/v1/routes",
            json!({"slug":"mirror-route","name":"Mirror","description":"","patterns":["mirror-route"],"candidates":[[provider_id,"gpt-a"]]}),
        )
        .await;
    assert_eq!(status, 200, "route: {route}");
    let (status, key) = primary
        .request(
            reqwest::Method::POST,
            "/api/v1/keys",
            json!({"name":"client","models":["*"],"token_limit":0,"max_amount_micros":0,"rpm":0,"tpm":0,"secret":"client-mirror-secret"}),
        )
        .await;
    assert_eq!(status, 200, "key: {key}");
    let key_id = key["id"].as_i64().unwrap();
    let (_, token) = issue_pairing(&primary, "office").await;
    pair(&replica, &primary, &token, false).await;

    // The replica records its own history against the mirrored rows.
    let response = reqwest::Client::new()
        .post(replica.url("/v1/chat/completions"))
        .header("authorization", "Bearer client-mirror-secret")
        .json(&json!({"model":"mirror-route","messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let requests = replica.store.requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let request_id = requests[0].id.clone();
    let attempts = replica.store.attempts(&request_id).await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].provider_id, Some(provider_id));

    // The primary removes the client key and the channel.
    let (status, body) = primary
        .request(
            reqwest::Method::DELETE,
            &format!("/api/v1/keys/{key_id}"),
            Value::Null,
        )
        .await;
    assert_eq!(status, 200, "key delete: {body}");
    let (status, body) = primary
        .request(
            reqwest::Method::DELETE,
            &format!("/api/v1/providers/{provider_id}"),
            Value::Null,
        )
        .await;
    assert_eq!(status, 200, "provider delete: {body}");
    assert!(
        primary.store.routes().await.unwrap().is_empty(),
        "the emptied route went with its candidate"
    );

    let applied = sepia_gateway::replication::sync_once(&replica.state, false, None)
        .await
        .unwrap()
        .expect("the version changed");
    assert!(applied.rows >= 3, "{applied:?}");
    assert!(replica.store.client_keys().await.unwrap().is_empty());
    assert!(replica.store.providers().await.unwrap().is_empty());
    assert!(replica.store.routes().await.unwrap().is_empty());

    // The replica's own history survives, detached from the rows that left.
    let requests = replica.store.requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let attempts = replica.store.attempts(&request_id).await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].provider_id, None);
}

#[tokio::test]
async fn requests_served_by_the_replica_are_backfilled_with_their_quota() {
    let upstream = chat_upstream().await;
    let primary = gateway("primary", None, [11; 32]).await;
    let replica = gateway("replica", Some("replica"), [12; 32]).await;
    let provider_id = create_provider(&primary, "mirror", &format!("http://{upstream}")).await;
    let (status, route) = primary
        .request(
            reqwest::Method::POST,
            "/api/v1/routes",
            json!({"slug":"mirror-route","name":"Mirror","description":"","patterns":["mirror-route"],"candidates":[[provider_id,"gpt-a"]]}),
        )
        .await;
    assert_eq!(status, 200, "route: {route}");
    let (status, key) = primary
        .request(
            reqwest::Method::POST,
            "/api/v1/keys",
            json!({"name":"client","models":["*"],"token_limit":0,"max_amount_micros":0,"rpm":0,"tpm":0,"secret":"client-mirror-secret"}),
        )
        .await;
    assert_eq!(status, 200, "key: {key}");
    let (_, token) = issue_pairing(&primary, "office").await;
    pair(&replica, &primary, &token, false).await;

    // A request still running when the replica reports holds the cursor.
    let keys = replica.store.client_keys().await.unwrap();
    let in_flight = replica
        .store
        .begin_request(
            keys[0].id,
            sepia_gateway::store::ProviderProtocol::OpenAI,
            "mirror-route",
        )
        .await
        .unwrap();
    let response = reqwest::Client::new()
        .post(replica.url("/v1/chat/completions"))
        .header("authorization", "Bearer client-mirror-secret")
        .json(&json!({"model":"mirror-route","messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    // The newest 200 rows include the one still running; only the finished
    // one may leave.
    let served = replica.store.requests().await.unwrap();
    assert_eq!(served.len(), 2);
    let served_id = served
        .iter()
        .find(|request| request.status == "success")
        .expect("the served request")
        .id
        .clone();
    let link = replica
        .store
        .replica_link(&replica.state.keys)
        .await
        .unwrap()
        .unwrap()
        .0;

    let pending = replica
        .store
        .backfill_batch(&link.backfill_through.clone().unwrap_or_default(), 200)
        .await
        .unwrap()
        .map(|(batch, _)| {
            batch
                .requests
                .iter()
                .map(|request| (request.id.clone(), request.status.clone()))
                .collect::<Vec<_>>()
        })
        .expect("the finished request is waiting");
    assert_eq!(pending.len(), 1);
    assert_eq!(
        pending[0].0, served_id,
        "the running request is not offered yet"
    );
    let (link, token) = replica
        .store
        .replica_link(&replica.state.keys)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(backfill(&replica.state, &link, &token).await, 1);
    let mut on_primary = primary.store.requests().await.unwrap();
    assert_eq!(on_primary.len(), 1);
    assert_eq!(on_primary[0].id, served_id);
    assert!(
        !on_primary.iter().any(|request| request.id == in_flight),
        "the running request waits"
    );
    assert_eq!(on_primary[0].origin_site, "office");
    let link = replica
        .store
        .replica_link(&replica.state.keys)
        .await
        .unwrap()
        .unwrap()
        .0;
    assert_eq!(
        link.backfill_count, 1,
        "the running request is not uploaded yet"
    );

    // The running request ends (a cancelled orphan here) and follows.
    replica.store.recover_orphaned_requests().await.unwrap();
    let (link, token) = replica
        .store
        .replica_link(&replica.state.keys)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(backfill(&replica.state, &link, &token).await, 1);
    on_primary = primary.store.requests().await.unwrap();
    assert_eq!(on_primary.len(), 2);
    assert!(
        on_primary
            .iter()
            .all(|request| request.origin_site == "office")
    );
    let attempts = primary.store.attempts(&served_id).await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].provider_id, Some(provider_id));
    assert_eq!(
        attempts[0].protocol.as_deref(),
        Some("openai"),
        "the backfill carries the serving leg's protocol (issue #537)"
    );

    // The quota the replica charged now counts on the primary's key.
    let usage = primary.get("/api/v1/keys/usage?period=30 days").await;
    let row = usage["keys"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["key_id"] == key["id"])
        .unwrap();
    assert_eq!(row["token_limit_used"], 3, "2 prompt + 1 completion token");

    // Uploading the same history again changes nothing.
    let (link, token) = replica
        .store
        .replica_link(&replica.state.keys)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(backfill(&replica.state, &link, &token).await, 0);
    let again = reqwest::Client::new()
        .post(primary.url("/api/v1/replica/requests"))
        .header("authorization", format!("Bearer {token}"))
        .json(&json!({"requests": [], "attempts": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(again.status(), 200);
    let usage = primary.get("/api/v1/keys/usage?period=30 days").await;
    let row = usage["keys"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["key_id"] == key["id"])
        .unwrap();
    assert_eq!(row["token_limit_used"], 3);
    assert_eq!(primary.store.requests().await.unwrap().len(), 2);
}

/// A primary with one route and one client key, and a replica paired to it.
async fn linked_pair(label: &str) -> (Gateway, Gateway, Value) {
    let upstream = chat_upstream().await;
    let primary = gateway("primary", None, [31; 32]).await;
    let replica = gateway("replica", Some("replica"), [32; 32]).await;
    let provider_id = create_provider(&primary, label, &format!("http://{upstream}")).await;
    let (status, route) = primary
        .request(
            reqwest::Method::POST,
            "/api/v1/routes",
            json!({"slug":"mirror-route","name":"Mirror","description":"","patterns":["mirror-route"],"candidates":[[provider_id,"gpt-a"]]}),
        )
        .await;
    assert_eq!(status, 200, "route: {route}");
    let (status, key) = primary
        .request(
            reqwest::Method::POST,
            "/api/v1/keys",
            json!({"name":"client","models":["*"],"token_limit":0,"max_amount_micros":0,"rpm":0,"tpm":0,"secret":"client-mirror-secret"}),
        )
        .await;
    assert_eq!(status, 200, "key: {key}");
    let (_, token) = issue_pairing(&primary, "office").await;
    pair(&replica, &primary, &token, false).await;
    (primary, replica, key)
}

#[tokio::test]
async fn a_successful_backfill_notifies_requests_and_analytics_once() {
    let (primary, replica, _) = linked_pair("backfill-events").await;
    let mut events = primary.state.events.subscribe();
    let client = reqwest::Client::new();
    let url = primary.url("/api/v1/replica/requests");
    let (link, token) = replica
        .store
        .replica_link(&replica.state.keys)
        .await
        .unwrap()
        .unwrap();

    let key_id = replica.store.client_keys().await.unwrap()[0].id;
    let request_id = replica
        .store
        .begin_request(
            key_id,
            sepia_gateway::store::ProviderProtocol::OpenAI,
            "mirror-route",
        )
        .await
        .unwrap();
    replica
        .store
        .record_attempt(sepia_gateway::observability::NewAttempt {
            request_id: &request_id,
            provider_id: None,
            provider_key_id: None,
            model: "gpt-a",
            protocol: None,
            status: "success",
            error: None,
            input_tokens: 2,
            output_tokens: 1,
            latency_ms: 5,
            bytes_to_upstream: 0,
            bytes_from_upstream: 0,
        })
        .await
        .unwrap();
    replica
        .store
        .finish_request(&request_id, "success", 2, 1, 5)
        .await
        .unwrap();
    let (batch, _) = replica
        .store
        .backfill_batch(&link.backfill_through.clone().unwrap_or_default(), 200)
        .await
        .unwrap()
        .expect("the finished request is waiting for backfill");
    let batch = serde_json::to_value(batch).unwrap();

    // Invalid pairing credentials must not notify consoles.
    let rejected = client.post(&url).json(&batch).send().await.unwrap();
    assert_eq!(rejected.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert!(matches!(
        events.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));

    // A storage failure rolls back the transaction and leaves the event stream
    // untouched; retrying the same batch after recovery should notify once.
    let db = sqlx::SqlitePool::connect(&format!(
        "sqlite://{}",
        primary._directory.path().join("site.db").display()
    ))
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER reject_replica_backfill BEFORE INSERT ON attempts \
         BEGIN SELECT RAISE(ABORT, 'injected'); END",
    )
    .execute(&db)
    .await
    .unwrap();
    let failed = client
        .post(&url)
        .header("authorization", format!("Bearer {token}"))
        .json(&batch)
        .send()
        .await
        .unwrap();
    assert_eq!(failed.status(), reqwest::StatusCode::INTERNAL_SERVER_ERROR);
    assert!(primary.store.requests().await.unwrap().is_empty());
    assert!(matches!(
        events.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));
    sqlx::query("DROP TRIGGER reject_replica_backfill")
        .execute(&db)
        .await
        .unwrap();
    db.close().await;

    let accepted = client
        .post(&url)
        .header("authorization", format!("Bearer {token}"))
        .json(&batch)
        .send()
        .await
        .unwrap();
    assert_eq!(accepted.status(), reqwest::StatusCode::OK);
    let result: Value = accepted.json().await.unwrap();
    assert_eq!(result["stored"], 1);
    assert_eq!(result["known"], 0);

    let domains = events
        .try_recv()
        .expect("stored backfill must notify consoles");
    assert_eq!(
        domains.as_slice(),
        sepia_gateway::events::REQUESTS_CHANGED,
        "requests and analytics refresh together"
    );
    let stored = primary.store.requests().await.unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].id, request_id);
    assert!(matches!(
        events.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));

    // Replayed batches only report known rows and must not trigger another refresh.
    let duplicate = client
        .post(&url)
        .header("authorization", format!("Bearer {token}"))
        .json(&batch)
        .send()
        .await
        .unwrap();
    assert_eq!(duplicate.status(), reqwest::StatusCode::OK);
    let result: Value = duplicate.json().await.unwrap();
    assert_eq!(result["stored"], 0);
    assert_eq!(result["known"], 1);
    assert!(matches!(
        events.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn a_price_only_update_notifies_the_console_and_replicates_without_force() {
    let (primary, replica, _) = linked_pair("price-only").await;
    let provider_id = primary.store.providers().await.unwrap()[0].id;
    let mut events = primary.state.events.subscribe();
    let version = primary.store.config_version().await.unwrap();
    let initial = primary.store.synced_counts().await.unwrap();
    let pricing = |model: &str| {
        json!({
            "provider_id": provider_id,
            "model": model,
            "input_price_micros": 123,
            "output_price_micros": 456
        })
    };
    let path = "/api/v1/models/pricing";
    let (status, _) = primary
        .request(reqwest::Method::POST, path, pricing("missing"))
        .await;
    assert_eq!(status, 400);
    assert_eq!(primary.store.config_version().await.unwrap(), version);
    assert!(matches!(
        events.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));

    // Change only prices; the second edit commits but its subsequent local
    // snapshot refresh fails. Restore the table before pulling the manifest.
    let db = sqlx::SqlitePool::connect(&format!(
        "sqlite://{}",
        primary._directory.path().join("site.db").display()
    ))
    .await
    .unwrap();
    for (price, expected_status) in [(123, 200), (321, 500)] {
        let before = primary.store.config_version().await.unwrap();
        let mut body = pricing("gpt-a");
        body["input_price_micros"] = json!(price);
        if expected_status == 500 {
            sqlx::query("ALTER TABLE model_metadata RENAME TO held_metadata")
                .execute(&db)
                .await
                .unwrap();
        }
        let (status, result) = primary.request(reqwest::Method::POST, path, body).await;
        if expected_status == 500 {
            sqlx::query("ALTER TABLE held_metadata RENAME TO model_metadata")
                .execute(&db)
                .await
                .unwrap();
            assert!(
                result["error"]["message"]
                    .as_str()
                    .unwrap()
                    .starts_with("configuration saved; runtime snapshot refresh failed")
            );
        }
        assert_eq!(status, expected_status, "{result}");
        assert_eq!(primary.store.synced_counts().await.unwrap(), initial);
        assert_eq!(primary.store.config_version().await.unwrap(), before + 1);
        let domains = events.try_recv().unwrap();
        assert!(domains.contains(&"providers") && domains.contains(&"routes"));
        assert!(events.is_empty(), "one refresh per committed price change");
        sepia_gateway::replication::sync_once(&replica.state, false, None)
            .await
            .unwrap()
            .expect("a price-only change must invalidate the replica manifest");
        assert_eq!(
            replica
                .state
                .snapshots
                .get()
                .prices
                .get(&(provider_id, "gpt-a".into())),
            Some(&(price, 456))
        );
        assert!(
            sepia_gateway::replication::sync_once(&replica.state, false, None)
                .await
                .unwrap()
                .is_none()
        );
    }
}

/// A request that runs long does not hold back the finished requests behind
/// it: the upload cursor keeps moving and the running request is uploaded
/// once it ends.
#[tokio::test]
async fn a_running_request_does_not_hold_back_the_requests_behind_it() {
    let (primary, replica, _key) = linked_pair("running").await;
    let key_id = replica.store.client_keys().await.unwrap()[0].id;
    let running = replica
        .store
        .begin_request(
            key_id,
            sepia_gateway::store::ProviderProtocol::OpenAI,
            "mirror-route",
        )
        .await
        .unwrap();
    // More finished requests than one batch holds.
    for _ in 0..250 {
        let request = replica
            .store
            .begin_request(
                key_id,
                sepia_gateway::store::ProviderProtocol::OpenAI,
                "mirror-route",
            )
            .await
            .unwrap();
        replica
            .store
            .finish_request(&request, "success", 1, 1, 5)
            .await
            .unwrap();
    }
    // One cycle takes at least the first batch; requests that share their
    // creation time with the batch's last row are remembered and go with
    // the next one.
    let (link, token) = replica
        .store
        .replica_link(&replica.state.keys)
        .await
        .unwrap()
        .unwrap();
    let first = backfill(&replica.state, &link, &token).await;
    assert!(
        (200..=250).contains(&first),
        "the first cycle moves past the running request: {first}"
    );
    let taken = || async {
        replica
            .store
            .replica_link(&replica.state.keys)
            .await
            .unwrap()
            .unwrap()
            .0
            .backfill_count
    };
    assert_eq!(taken().await, first as i64);
    let (link, token) = replica
        .store
        .replica_link(&replica.state.keys)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(backfill(&replica.state, &link, &token).await, 250 - first);
    assert_eq!(taken().await, 250);
    let uploaded = primary.store.requests().await.unwrap();
    assert!(
        uploaded.iter().all(|request| request.id != running),
        "the running request is not uploaded yet"
    );
    // The running request ends and follows.
    replica
        .store
        .finish_request(&running, "cancelled", 0, 0, 0)
        .await
        .unwrap();
    let (link, token) = replica
        .store
        .replica_link(&replica.state.keys)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(backfill(&replica.state, &link, &token).await, 1);
    assert_eq!(taken().await, 251);
}

/// Every finished request is uploaded whatever the replica recorded for it:
/// a refusal the realtime path writes as `quota` used to make the primary
/// reject the whole batch, which stopped the upload and, with it, the
/// configuration sync. A request that failed before it reached an upstream
/// attempt never reserved quota on the replica, so the primary's rate
/// counters do not count it.
#[tokio::test]
async fn a_refused_request_does_not_stop_the_upload_and_only_attempted_failures_count() {
    let (primary, replica, key) = linked_pair("refused").await;
    let key_id = replica.store.client_keys().await.unwrap()[0].id;
    let provider_id = replica
        .store
        .providers()
        .await
        .unwrap()
        .iter()
        .find(|provider| provider.name == "refused")
        .expect("the mirrored channel")
        .id;
    let begin = || {
        replica.store.begin_request(
            key_id,
            sepia_gateway::store::ProviderProtocol::OpenAI,
            "mirror-route",
        )
    };
    let refused = begin().await.unwrap();
    replica
        .store
        .finish_request(&refused, "quota", 0, 0, 0)
        .await
        .unwrap();
    let unattempted = begin().await.unwrap();
    replica
        .store
        .finish_request(&unattempted, "failed", 0, 0, 0)
        .await
        .unwrap();
    let attempted = begin().await.unwrap();
    replica
        .store
        .record_attempt(sepia_gateway::observability::NewAttempt {
            request_id: &attempted,
            provider_id: Some(provider_id),
            provider_key_id: None,
            model: "gpt-a",
            protocol: None,
            status: "failed",
            error: Some("upstream HTTP 503 Service Unavailable (chat)"),
            input_tokens: 0,
            output_tokens: 0,
            latency_ms: 10,
            bytes_to_upstream: 0,
            bytes_from_upstream: 0,
        })
        .await
        .unwrap();
    replica
        .store
        .finish_request(&attempted, "failed", 0, 0, 0)
        .await
        .unwrap();
    let (link, token) = replica
        .store
        .replica_link(&replica.state.keys)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(backfill(&replica.state, &link, &token).await, 3);
    let uploaded = primary.store.requests().await.unwrap();
    assert_eq!(uploaded.len(), 3);
    assert!(
        uploaded
            .iter()
            .any(|request| request.id == refused && request.status == "quota"),
        "{uploaded:?}"
    );
    // Only the failure that reached an upstream attempt reserved quota.
    let usage = primary.get("/api/v1/keys/usage?period=30 days").await;
    let row = usage["keys"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["key_id"] == key["id"])
        .unwrap();
    assert_eq!(row["rpm_used"], 1, "{row}");
    // The cycle goes on: a later request is uploaded behind them.
    let later = begin().await.unwrap();
    replica
        .store
        .finish_request(&later, "success", 2, 1, 5)
        .await
        .unwrap();
    let (link, token) = replica
        .store
        .replica_link(&replica.state.keys)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(backfill(&replica.state, &link, &token).await, 1);
    assert_eq!(primary.store.requests().await.unwrap().len(), 4);
}

async fn backfill(
    state: &AppState,
    link: &sepia_gateway::replication::ReplicaLink,
    token: &str,
) -> u64 {
    sepia_gateway::replication::backfill_requests(state, link, token)
        .await
        .expect("the primary accepts the batch")
}

#[tokio::test]
async fn bootstrap_rejects_an_unknown_role_and_an_invalid_pairing_address() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("site.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state.clone())).await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/api/v1/auth/bootstrap"))
        .json(&json!({"username":"admin","password":PASSWORD,"token":state.bootstrap_token,"site_role":"secondary"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    assert!(!store.initialized().await.unwrap());

    let primary = gateway("primary", None, [7; 32]).await;
    let replica = gateway("replica", Some("replica"), [8; 32]).await;
    for bad in [
        "ftp://example.com",
        "https://user:pass@example.com",
        "example.com",
    ] {
        let (status, body) = replica
            .request(
                reqwest::Method::POST,
                "/api/v1/site/pair",
                json!({"primary_url":bad,"token":"sepia_replica_x"}),
            )
            .await;
        assert_eq!(status, 400, "{bad}: {body}");
        assert_eq!(body["error"]["code"], "invalid_primary_url");
    }
    let (status, body) = replica
        .request(
            reqwest::Method::POST,
            "/api/v1/site/pair",
            json!({"primary_url":format!("http://{}", primary.address),"token":"sepia_replica_unknown"}),
        )
        .await;
    assert_eq!(status, 502, "{body}");
    assert_eq!(body["error"]["code"], "token_rejected");
    assert_eq!(replica.get("/api/v1/site").await["role"], "replica");
    assert!(replica.get("/api/v1/site").await["link"].is_null());
}

/// A request with more attempts than one upload may hold used to stop the
/// replica's upload for good (issue #38): the primary refused the batch and
/// the replica re-sent it unchanged, which also stopped the configuration
/// sync. The oversized request now goes alone with only its newest
/// attempts, and the requests around it still arrive.
#[tokio::test]
async fn a_request_with_more_attempts_than_one_batch_is_cut_down_and_uploaded() {
    let (primary, replica, _key) = linked_pair("heavy").await;
    let key_id = replica.store.client_keys().await.unwrap()[0].id;
    let mut requests = Vec::new();
    for _ in 0..3 {
        let request = replica
            .store
            .begin_request(
                key_id,
                sepia_gateway::store::ProviderProtocol::OpenAI,
                "mirror-route",
            )
            .await
            .unwrap();
        replica
            .store
            .finish_request(&request, "success", 1, 1, 5)
            .await
            .unwrap();
        requests.push(request);
    }
    let heavy = requests[1].clone();
    // Recording thousands of attempts one statement at a time would take
    // minutes; one recursive insert writes them all.
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!(
            "sqlite://{}",
            replica._directory.path().join("site.db").display()
        ))
        .await
        .unwrap();
    let inserted = sqlx::query(
        "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 6000) \
         INSERT INTO attempts (request_id, model, status, created_at) \
         SELECT ?, 'gpt-a', 'retry', '2026-01-01T00:00:00+00:00' FROM n",
    )
    .bind(&heavy)
    .execute(&pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(inserted, 6000);
    pool.close().await;

    let mut uploaded = 0;
    for _ in 0..4 {
        let (link, token) = replica
            .store
            .replica_link(&replica.state.keys)
            .await
            .unwrap()
            .unwrap();
        uploaded += backfill(&replica.state, &link, &token).await;
    }
    assert_eq!(uploaded, 3, "every request is uploaded in the end");
    let stored = primary.store.requests().await.unwrap();
    assert_eq!(stored.len(), 3);
    let attempts = primary.store.attempts(&heavy).await.unwrap();
    assert_eq!(
        attempts.len(),
        sepia_gateway::replication::BACKFILL_MAX_ATTEMPTS,
        "only the attempts one batch may hold arrive"
    );
    let (link, token) = replica
        .store
        .replica_link(&replica.state.keys)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(link.backfill_count, 3);
    assert_eq!(backfill(&replica.state, &link, &token).await, 0);
}

#[tokio::test]
async fn manual_sync_runs_as_a_job_with_phases() {
    let upstream = chat_upstream().await;
    let primary = gateway("primary", None, [11; 32]).await;
    let replica = gateway("replica", Some("replica"), [12; 32]).await;
    create_provider(&primary, "mirror", &format!("http://{upstream}")).await;
    let (_, token) = issue_pairing(&primary, "office").await;
    // The replica's primary is the stand-in, so the test can hold its
    // snapshot route while the sync runs. The pairing's own first sync runs
    // unheld.
    let (holding, held) = watch::channel(false);
    let arrived = Arc::new(Notify::new());
    let stand_in = held_snapshot_primary(primary.address, held, arrived.clone()).await;
    let (status, _) = replica
        .request(
            reqwest::Method::POST,
            "/api/v1/site/pair",
            json!({"primary_url":format!("http://{stand_in}"),"token":token,"confirm":false}),
        )
        .await;
    assert_eq!(status, 200);

    // No manual sync has run yet.
    assert_eq!(replica.get("/api/v1/site/sync").await, Value::Null);

    holding.send_replace(true);
    let (status, started) = tokio::time::timeout(Duration::from_secs(1), replica.sync_now())
        .await
        .expect("the POST answers while the snapshot is held");
    assert_eq!(status, 202, "{started}");
    assert_eq!(started["phase"], "backfill");
    assert!(started["result"].is_null() && started["error"].is_null());
    // The snapshot request reached the stand-in and is held there: the job
    // is in its snapshot stage and a second POST joins it.
    tokio::time::timeout(Duration::from_secs(5), arrived.notified())
        .await
        .expect("the sync asks for the snapshot");
    let job = replica.get("/api/v1/site/sync").await;
    assert_eq!(job["phase"], "snapshot", "{job}");
    assert_eq!(job["started_at"], started["started_at"]);
    let (status, again) = replica.sync_now().await;
    assert_eq!(status, 202, "{again}");
    assert_eq!(again["started_at"], started["started_at"]);
    assert_eq!(again["phase"], "snapshot");

    holding.send_replace(false);
    let job = replica.follow_sync().await;
    assert_eq!(job["phase"], "done", "{job}");
    assert!(job["error"].is_null());
    assert_eq!(job["result"]["ok"], true, "{job}");
    assert_eq!(job["result"]["role"], "replica");
    // The result is the site value: the link, and the pairings an
    // administrator reads (none: a replica is never a source).
    assert_eq!(
        job["result"]["link"]["primary_url"],
        format!("http://{stand_in}")
    );
    assert!(job["result"]["pairings"].is_array(), "{job}");
    assert_eq!(replica.store.providers().await.unwrap().len(), 1);
    assert_eq!(job["started_at"], started["started_at"]);

    // A sync that fails ends failed with the stored error code, and the
    // result still carries the link the console translates.
    let pairings = primary.get("/api/v1/site").await["pairings"]
        .as_array()
        .unwrap()
        .clone();
    let (status, _) = primary
        .request(
            reqwest::Method::DELETE,
            &format!("/api/v1/site/pairings/{}", pairings[0]["id"]),
            Value::Null,
        )
        .await;
    assert_eq!(status, 204);
    let (status, started) = replica.sync_now().await;
    assert_eq!(status, 202, "{started}");
    let job = replica.follow_sync().await;
    assert_eq!(job["phase"], "failed", "{job}");
    assert_eq!(job["error"], "token_rejected");
    assert_eq!(job["result"]["ok"], false, "{job}");
    assert_eq!(job["result"]["link"]["last_sync_error"], "token_rejected");
    assert_eq!(
        replica.store.providers().await.unwrap().len(),
        1,
        "the last configuration stays"
    );
}

#[tokio::test]
async fn promotion_waits_for_a_sync_in_flight_so_its_snapshot_cannot_undo_later_saves() {
    let upstream = chat_upstream().await;
    let primary = gateway("primary", None, [11; 32]).await;
    let replica = gateway("replica", Some("replica"), [12; 32]).await;
    create_provider(&primary, "mirror", &format!("http://{upstream}")).await;
    let (_, token) = issue_pairing(&primary, "office").await;
    let (holding, held) = watch::channel(false);
    let arrived = Arc::new(Notify::new());
    let stand_in = held_snapshot_primary(primary.address, held, arrived.clone()).await;
    let (status, _) = replica
        .request(
            reqwest::Method::POST,
            "/api/v1/site/pair",
            json!({"primary_url":format!("http://{stand_in}"),"token":token,"confirm":false}),
        )
        .await;
    assert_eq!(status, 200);

    // A manual sync is in its snapshot stage, held at the stand-in, when
    // the administrator promotes the replica.
    holding.send_replace(true);
    let (status, _) = replica.sync_now().await;
    assert_eq!(status, 202);
    tokio::time::timeout(Duration::from_secs(5), arrived.notified())
        .await
        .expect("the sync asks for the snapshot");
    let (address, cookie) = (replica.address, replica.cookie.clone());
    let promotion = tokio::spawn(async move {
        let response = reqwest::Client::new()
            .request(
                reqwest::Method::PUT,
                format!("http://{address}/api/v1/site"),
            )
            .header("cookie", cookie)
            .send()
            .await
            .unwrap();
        (
            response.status().as_u16(),
            response.json::<Value>().await.unwrap(),
        )
    });

    // The promotion does not answer while the cycle is in flight: the
    // snapshot it is downloading still describes the replica's configuration.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !promotion.is_finished(),
        "the promotion answered while the snapshot was still held"
    );
    assert_eq!(
        replica.store.site_role().await,
        sepia_gateway::replication::SiteRole::Replica
    );

    // Released, the cycle applies its snapshot to the replica, then the
    // promotion goes through.
    holding.send_replace(false);
    let (status, body) = tokio::time::timeout(Duration::from_secs(10), promotion)
        .await
        .expect("the promotion ends with the sync cycle")
        .unwrap();
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["role"], "primary", "{body}");
    assert_eq!(
        replica.store.site_role().await,
        sepia_gateway::replication::SiteRole::Primary
    );
    assert_eq!(replica.store.providers().await.unwrap().len(), 1);

    // What the promoted site saves is its own: nothing mirrors a snapshot
    // over it afterwards.
    let own = create_provider(&replica, "own", &format!("http://{upstream}")).await;
    let (status, body) = replica.sync_now().await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"]["code"], "not_a_replica", "{body}");
    assert!(
        replica.store.provider(own).await.is_ok(),
        "the provider saved after the promotion is gone"
    );
    assert_eq!(replica.store.providers().await.unwrap().len(), 2);
}
