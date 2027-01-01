use sepia_gateway::{Store, UpsertClientKey};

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

#[tokio::test]
async fn mcp_flags_round_trip_and_survive_metadata_edits() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("mcp-flags.db"))
        .await
        .unwrap();
    let created = store
        .create_client_key_with_mcp(key_input("ops"), Some(true), Some(true))
        .await
        .unwrap();
    let key = store
        .authenticate_client(&created.plaintext)
        .await
        .unwrap()
        .expect("key authenticates");
    assert!(key.mcp_enabled);
    assert!(key.mcp_write);

    // A metadata-only edit (no MCP fields on the wire) must not clear the flags.
    store
        .update_client_key(created.id, key_input("ops-renamed"))
        .await
        .unwrap();
    let key = store
        .authenticate_client(&created.plaintext)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(key.name, "ops-renamed");
    assert!(key.mcp_enabled, "metadata edit cleared mcp_enabled");
    assert!(key.mcp_write, "metadata edit cleared mcp_write");

    // Explicitly turning access off drops write with it (write depends on read).
    store
        .set_client_key_mcp(created.id, Some(false), None)
        .await
        .unwrap();
    let key = store
        .authenticate_client(&created.plaintext)
        .await
        .unwrap()
        .unwrap();
    assert!(!key.mcp_enabled);
    assert!(!key.mcp_write);

    // Write without access is rejected, on create and on update alike.
    assert!(
        store
            .create_client_key_with_mcp(key_input("bad"), None, Some(true))
            .await
            .is_err()
    );
    assert!(
        store
            .set_client_key_mcp(created.id, Some(false), Some(true))
            .await
            .is_err()
    );
    // The rejected grant must not have touched the stored flags.
    let key = store
        .authenticate_client(&created.plaintext)
        .await
        .unwrap()
        .unwrap();
    assert!(!key.mcp_enabled);
    assert!(!key.mcp_write);
}

#[tokio::test]
async fn keys_created_before_the_mcp_migration_have_no_mcp_access() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("legacy.db");
    let store = Store::connect(&path).await.unwrap();
    drop(store);
    // Rewind migration 0023 and drop its columns, leaving a pre-MCP row behind;
    // reconnecting must re-apply the migration with both flags defaulting off.
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!("sqlite://{}", path.display()))
        .await
        .unwrap();
    sqlx::query("INSERT INTO client_keys (token_hash, name, models, token_limit, max_amount_micros, rpm, tpm) VALUES ('legacy-hash', 'legacy', '[\"*\"]', 0, 0, 0, 0)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version = 23")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE client_keys DROP COLUMN mcp_enabled")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE client_keys DROP COLUMN mcp_write")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    let store = Store::connect(&path).await.unwrap();
    let keys = store.client_keys().await.unwrap();
    let legacy = keys.iter().find(|key| key.name == "legacy").unwrap();
    assert!(!legacy.mcp_enabled);
    assert!(!legacy.mcp_write);
}

#[tokio::test]
async fn mcp_server_enabled_setting_round_trips_and_defaults_on() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("mcp-setting.db"))
        .await
        .unwrap();
    assert!(store.mcp_server_enabled().await.unwrap(), "default is on");
    store
        .set_setting("mcp_server_enabled", &serde_json::json!(false))
        .await
        .unwrap();
    assert!(!store.mcp_server_enabled().await.unwrap());
    assert!(
        store
            .set_setting("mcp_server_enabled", &serde_json::json!("yes"))
            .await
            .is_err(),
        "non-boolean value must be rejected"
    );
}

#[test]
fn mcp_audit_masks_privacy_and_rewrite_values_before_truncating() {
    use serde_json::json;
    let args = json!({
        "id": 7,
        "nested": [{"access_token":"fixture-token", "PaSsWoRd":"fixture-password"}],
        "privacy_allowlist": ["fixture-allow"],
        "privacy_custom_rules": [{"kind":"account", "pattern":"fixture-pattern"}],
        "rewrite": {
            "headers": [{"name":"x-demo", "value":"fixture-header"}],
            "param_defaults": [{"field":"meta", "value":{"nested":["fixture-".repeat(200)]}}],
            "param_replace": [{"field":"model", "pattern":"fixture-match", "replacement":"fixture-param"}],
            "prompt_replace": [{"pattern":"fixture-prompt", "replacement":"fixture-text"}]
        }
    });
    let summary = sepia_gateway::mcp::args_summary(&args);
    assert!(!summary.contains("fixture-"));
    let masked: serde_json::Value = serde_json::from_str(&summary).unwrap();
    assert_eq!(masked["id"], 7);
    assert_eq!(masked["nested"][0]["access_token"], "***");
    assert_eq!(masked["nested"][0]["PaSsWoRd"], "***");
    assert_eq!(masked["privacy_allowlist"], "***");
    assert_eq!(masked["privacy_custom_rules"], "***");
    assert_eq!(masked["rewrite"]["headers"][0]["name"], "x-demo");
    assert_eq!(masked["rewrite"]["headers"][0]["value"], "***");
    for name in ["param_defaults", "param_replace", "prompt_replace"] {
        assert_eq!(masked["rewrite"][name], "***");
    }
    // Rejected inputs are audited too, even when the rule shape is invalid.
    for args in [
        json!({"rewrite":"fixture-invalid"}),
        json!({"rewrite":{"headers":{"value":"fixture-header"}}}),
        json!({"headers":[{"name":"x-demo", "value":"x", "extra":{"token":"fixture-token"}}]}),
        json!({"nested":[{"PRIVACY_ALLOWLIST":"fixture-literal", "rewrite":{"Param_Replace":"fixture-invalid"}}]}),
    ] {
        assert!(!sepia_gateway::mcp::args_summary(&args).contains("fixture-"));
    }
}

#[tokio::test]
async fn mcp_audit_records_and_prunes_with_retention() {
    use sepia_gateway::observability::McpCall;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("mcp-audit.db");
    let store = Store::connect(&path).await.unwrap();
    let created = store
        .create_client_key_with_mcp(key_input("ops"), Some(true), Some(true))
        .await
        .unwrap();
    let key = store
        .authenticate_client(&created.plaintext)
        .await
        .unwrap()
        .unwrap();
    let old = McpCall {
        client_key_id: Some(key.id),
        key_name: &key.name,
        tool: "list_providers",
        write: false,
        ok: true,
        error: None,
        args_summary: "{}",
        client_ip: Some("10.0.0.1"),
    };
    store.record_mcp_call(old).await.unwrap();
    store
        .record_mcp_call(McpCall {
            tool: "create_route",
            write: true,
            ok: false,
            error: Some("route slug already exists"),
            args_summary: "{\"slug\":\"demo\"}",
            ..old
        })
        .await
        .unwrap();
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!("sqlite://{}", path.display()))
        .await
        .unwrap();
    sqlx::query("UPDATE mcp_audit SET created_at = '2020-01-01T00:00:00+00:00' WHERE tool = 'list_providers'")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;

    let rows = store.mcp_audit(50).await.unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].tool, "create_route", "newest first");
    assert!(rows[0].write);
    assert!(!rows[0].ok);
    assert_eq!(rows[0].error.as_deref(), Some("route slug already exists"));
    assert_eq!(rows[0].key_name, "ops");
    assert_eq!(rows[0].client_ip.as_deref(), Some("10.0.0.1"));
    assert_eq!(rows[1].tool, "list_providers");

    // Retention 0/unset keeps the audit forever, like request history.
    let events = sepia_gateway::events::Events::new();
    assert_eq!(store.prune_mcp_audit(0, false).await.unwrap(), 0);
    assert_eq!(store.enforce_retention(&events).await.unwrap(), 0);
    store
        .set_setting("body_retention_days", &serde_json::json!(1))
        .await
        .unwrap();
    store.enforce_retention(&events).await.unwrap();
    let rows = store.mcp_audit(50).await.unwrap();
    assert_eq!(rows.len(), 1, "aged audit row survived the sweep");
    assert_eq!(rows[0].tool, "create_route");

    // A hard-deleted key detaches the audit row but keeps its snapshotted name.
    store.delete_client_key(key.id).await.unwrap();
    let rows = store.mcp_audit(50).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].client_key_id, None);
    assert_eq!(rows[0].key_name, "ops");
}

#[tokio::test]
async fn mcp_provider_create_has_no_phantom_key_and_partial_update_preserves_config() {
    use sepia_gateway::updates::ProviderPatch;
    use sepia_gateway::{KeyStore, NewProvider, ProviderProtocol};
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("mcp-provider.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider_without_keys(NewProvider {
            name: "relay".into(),
            protocol: ProviderProtocol::OpenAI,
            endpoint: "http://127.0.0.1:9/v1/".into(),
            models: vec!["m".into(), "n".into()],
            plugin_id: None,
            mode: "single".into(),
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    assert_eq!(
        provider.key_count, 0,
        "an empty secret became a phantom key"
    );
    assert!(provider.enabled);
    assert_eq!(provider.endpoint, "http://127.0.0.1:9/v1");
    // A keyless provider cannot serve inference until the console adds a key.
    assert!(
        store
            .upstream_key_for_attempt(
                provider.id,
                None,
                "m",
                0,
                &Default::default(),
                &KeyStore::testing(),
            )
            .await
            .unwrap()
            .is_none()
    );
    // Unified channels need a key per address: that semantics lives in the console.
    assert!(
        store
            .create_provider_without_keys(NewProvider {
                name: "unified".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: "http://127.0.0.1:9/v1".into(),
                models: vec!["m".into()],
                plugin_id: None,
                mode: "unified".into(),
                rewrite: Default::default(),
            })
            .await
            .is_err()
    );
    assert!(
        store
            .create_provider_without_keys(NewProvider {
                name: "empty".into(),
                models: vec![],
                protocol: ProviderProtocol::OpenAI,
                endpoint: "http://127.0.0.1:9/v1".into(),
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            })
            .await
            .is_err()
    );

    // A configured provider: renaming through a partial patch must not erase
    // the plugin binding, rewrite rules, protocol or enabled state.
    let configured = store
        .create_provider(
            NewProvider {
                name: "configured".into(),
                protocol: ProviderProtocol::Anthropic,
                endpoint: "http://127.0.0.1:9".into(),
                models: vec!["m".into(), "n".into()],
                plugin_id: Some("echo".into()),
                mode: "single".into(),
                rewrite: sepia_gateway::rewrite::RewriteConfig {
                    param_defaults: vec![sepia_gateway::rewrite::ParamDefaultRule {
                        field: "temperature".into(),
                        value: serde_json::json!(0.2),
                    }],
                    ..Default::default()
                },
            },
            "secret",
            &[],
            &KeyStore::testing(),
        )
        .await
        .unwrap();
    store
        .set_provider_enabled(configured.id, false)
        .await
        .unwrap();
    store
        .patch_provider(
            configured.id,
            ProviderPatch {
                name: Some("renamed"),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let after = store.provider(configured.id).await.unwrap();
    assert_eq!(after.name, "renamed");
    assert_eq!(after.plugin_id.as_deref(), Some("echo"));
    assert_eq!(after.protocol, ProviderProtocol::Anthropic);
    assert!(
        !after.enabled,
        "partial update re-enabled a disabled provider"
    );
    assert_eq!(after.rewrite.param_defaults.len(), 1);
    assert_eq!(after.models, vec!["m".to_string(), "n".to_string()]);
    assert_eq!(after.key_count, 1);

    // An address edit must reach the row inference reads, not just providers.endpoint.
    store
        .patch_provider(
            provider.id,
            ProviderPatch {
                endpoint: Some("http://127.0.0.1:10/v1/"),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let endpoints = store.provider_endpoints(provider.id).await.unwrap();
    assert_eq!(endpoints.len(), 1);
    assert_eq!(endpoints[0].endpoint, "http://127.0.0.1:10/v1");
    assert_eq!(
        store.provider(provider.id).await.unwrap().endpoint,
        "http://127.0.0.1:10/v1"
    );

    // Removing a model prunes its route candidates and the route left empty.
    let route = store
        .create_route(sepia_gateway::NewRoute {
            slug: "demo".into(),
            name: "Demo".into(),
            description: String::new(),
            patterns: vec!["demo".into()],
            provider_id: provider.id,
            model: "n".into(),
            is_default: false,
            list_members: false,
            candidates: vec![(provider.id, "n".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    store
        .patch_provider(
            provider.id,
            ProviderPatch {
                models: Some(&["m".to_string()][..]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(
        store.route_by_id(route.id).await.unwrap().is_none(),
        "the route left without candidates survived"
    );
}

#[tokio::test]
async fn usage_groups_attribute_tokens_once_per_request() {
    use sepia_gateway::observability::NewAttempt;
    use sepia_gateway::{KeyStore, NewProvider, ProviderProtocol};
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("mcp-usage.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let mut providers = Vec::new();
    for name in ["first", "second"] {
        providers.push(
            store
                .create_provider(
                    NewProvider {
                        name: name.into(),
                        protocol: ProviderProtocol::OpenAI,
                        endpoint: "http://127.0.0.1:9/v1".into(),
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
                .unwrap(),
        );
    }
    let client = store
        .create_client_key_with_mcp(key_input("ops"), Some(true), None)
        .await
        .unwrap();
    let other = store.create_client_key(key_input("plain")).await.unwrap();

    // A retried request: the failed leg carries tokens too, but only the
    // successful provider may be billed for the request's totals.
    let retried = store
        .begin_request(client.id, ProviderProtocol::OpenAI, "")
        .await
        .unwrap();
    store.set_request_route(&retried, "demo").await.unwrap();
    for (index, status) in [(0, "retry"), (1, "success")] {
        store
            .record_attempt(NewAttempt {
                request_id: &retried,
                provider_id: Some(providers[index].id),
                provider_key_id: None,
                model: "resolved",
                protocol: None,
                status,
                error: if status == "retry" {
                    Some("boom")
                } else {
                    None
                },
                input_tokens: 100,
                output_tokens: 100,
                latency_ms: 10,
                bytes_to_upstream: 0,
                bytes_from_upstream: 0,
            })
            .await
            .unwrap();
    }
    store
        .set_request_details(&retried, 5, 40, 0, 7)
        .await
        .unwrap();
    store
        .finish_request_with_cost(&retried, "success", 100, 50, Some(900), 20, 0, 0)
        .await
        .unwrap();
    // A failed request contributes request counts, never tokens or cost.
    let failed = store
        .begin_request(other.id, ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store.set_request_route(&failed, "demo").await.unwrap();
    store
        .finish_request_with_cost(&failed, "failed", 0, 0, None, 5, 0, 0)
        .await
        .unwrap();
    // A cancelled request is excluded from every usage group.
    let cancelled = store
        .begin_request(other.id, ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store
        .finish_request_with_cost(&cancelled, "cancelled", 0, 0, None, 0, 0, 0)
        .await
        .unwrap();

    let usage = store
        .usage_for("all", "provider", None, None, None)
        .await
        .unwrap();
    let groups = usage["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 1, "the failed leg was billed too: {groups:?}");
    assert_eq!(groups[0]["provider"], "second");
    assert_eq!(groups[0]["provider_id"], providers[1].id);
    assert_eq!(groups[0]["requests"], 1);
    assert_eq!(groups[0]["input_tokens"], 100);
    assert_eq!(groups[0]["output_tokens"], 50);
    assert_eq!(groups[0]["cost_micros"], 900);
    assert_eq!(usage["totals"]["requests"], 1);
    assert_eq!(usage["totals"]["cached_tokens"], 40);
    assert_eq!(usage["totals"]["reasoning_tokens"], 7);

    let by_model = store
        .usage_for("all", "model", None, None, None)
        .await
        .unwrap();
    let groups = by_model["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0]["model"], "resolved");
    assert_eq!(groups[0]["input_tokens"], 100);

    let by_key = store
        .usage_for("all", "key", None, None, None)
        .await
        .unwrap();
    let groups = by_key["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 2, "cancelled rows leaked into by_key");
    let ops = groups.iter().find(|row| row["key"] == "ops").unwrap();
    assert_eq!(ops["requests"], 1);
    assert_eq!(ops["successful"], 1);
    assert_eq!(ops["cost_micros"], 900);
    let plain = groups.iter().find(|row| row["key"] == "plain").unwrap();
    assert_eq!(plain["requests"], 1);
    assert_eq!(plain["successful"], 0);
    assert_eq!(plain["input_tokens"], 0);
    assert_eq!(by_key["totals"]["requests"], 2);
    assert_eq!(ops["client_key_id"], client.id);
    assert_eq!(plain["client_key_id"], other.id);

    // Key names are not unique: two keys sharing a name are two billing
    // subjects, so their traffic must never collapse into one row.
    let twin = store.create_client_key(key_input("ops")).await.unwrap();
    assert_ne!(twin.id, client.id);
    let twin_request = store
        .begin_request(twin.id, ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store
        .finish_request_with_cost(&twin_request, "success", 7, 3, Some(11), 4, 0, 0)
        .await
        .unwrap();
    let split = store
        .usage_for("all", "key", None, None, None)
        .await
        .unwrap();
    let groups = split["groups"].as_array().unwrap();
    let named_ops: Vec<_> = groups.iter().filter(|row| row["key"] == "ops").collect();
    assert_eq!(
        named_ops.len(),
        2,
        "same-named keys were merged: {groups:?}"
    );
    let original = named_ops
        .iter()
        .find(|row| row["client_key_id"] == client.id)
        .unwrap();
    assert_eq!(original["cost_micros"], 900);
    assert_eq!(original["input_tokens"], 100);
    let duplicate = named_ops
        .iter()
        .find(|row| row["client_key_id"] == twin.id)
        .unwrap();
    assert_eq!(duplicate["cost_micros"], 11);
    assert_eq!(duplicate["input_tokens"], 7);
    assert_eq!(split["totals"]["cost_micros"], 911);

    // The twin request carries no route, so route totals stay unchanged.
    let by_route = store
        .usage_for("all", "route", None, None, None)
        .await
        .unwrap();
    let groups = by_route["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0]["route"], "demo");
    assert_eq!(groups[0]["requests"], 2);
    assert_eq!(groups[0]["successful"], 1);
    assert_eq!(groups[0]["output_tokens"], 50);

    // Every group dimension answers the same shape for a windowed period.
    for group in ["key", "route", "provider", "model"] {
        let windowed = store
            .usage_for("7 days", group, None, None, None)
            .await
            .unwrap();
        assert!(windowed["totals"].is_object());
        assert!(windowed["groups"].is_array());
        assert_eq!(windowed["period"], "7 days");
        assert_eq!(windowed["group_by"], group);
    }
    assert!(
        store
            .usage_for("1 hour", "key", None, None, None)
            .await
            .is_err()
    );
    assert!(
        store
            .usage_for("all", "protocol", None, None, None)
            .await
            .is_err()
    );
}

// --- MCP HTTP surface -------------------------------------------------------

struct McpGateway {
    address: std::net::SocketAddr,
    store: Store,
    events: sepia_gateway::events::Events,
    snapshots: std::sync::Arc<sepia_gateway::snapshot::Snapshots>,
    client: reqwest::Client,
    session: String,
    // Keep the TempDir alive for the whole test: pooled SQLite connections
    // reopen the database files lazily, so dropping it at the end of start()
    // deletes the files under the running gateway (code 14 on fast runners).
    _directory: tempfile::TempDir,
}

impl McpGateway {
    async fn start() -> Self {
        Self::start_with_metadata_source(None).await
    }

    /// `source` replaces the primary metadata source, so a catalog sync can
    /// succeed without the network.
    async fn start_with_metadata_source(source: Option<String>) -> Self {
        Self::start_with(
            source,
            sepia_gateway::analytics_cache::AllTimeCache::disabled(),
        )
        .await
    }

    async fn start_with(
        source: Option<String>,
        cache: sepia_gateway::analytics_cache::AllTimeCache,
    ) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("mcp-http.db"))
            .await
            .unwrap();
        let mut state = sepia_gateway::server::AppState::for_testing(store.clone()).await;
        state.all_time_cache = cache;
        if let Some(source) = source {
            state.metadata_source = source;
        }
        let events = state.events.clone();
        let snapshots = state.snapshots.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(
            axum::serve(
                listener,
                sepia_gateway::server::app(state)
                    .into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .into_future(),
        );
        Self {
            address,
            store,
            events,
            snapshots,
            client: reqwest::Client::new(),
            session: String::new(),
            _directory: directory,
        }
    }

    /// One JSON-RPC POST to /mcp. Returns (status, parsed payloads): SSE `data:`
    /// frames on success, the plain JSON error body on a rejected request.
    async fn post(&self, token: &str, body: serde_json::Value) -> (u16, Vec<serde_json::Value>) {
        let mut request = self
            .client
            .post(format!("http://{}/mcp", self.address))
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", "2025-06-18")
            .json(&body);
        if !token.is_empty() {
            request = request.bearer_auth(token);
        }
        if !self.session.is_empty() {
            request = request.header("mcp-session-id", &self.session);
        }
        let response = request.send().await.unwrap();
        let status = response.status().as_u16();
        let text = response.text().await.unwrap();
        let messages = if text.contains("data:") {
            text.lines()
                .filter_map(|line| line.strip_prefix("data:"))
                .filter_map(|payload| serde_json::from_str(payload.trim()).ok())
                .collect()
        } else {
            serde_json::from_str(&text).into_iter().collect()
        };
        (status, messages)
    }

    async fn handshake(&mut self, token: &str) {
        let request = self
            .client
            .post(format!("http://{}/mcp", self.address))
            .bearer_auth(token)
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", "2025-06-18")
            .json(&serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": {"name": "test", "version": "1"}
                }
            }));
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), 200, "initialize failed");
        self.session = response
            .headers()
            .get("mcp-session-id")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        assert!(!self.session.is_empty(), "no session id issued");
        let _ = response.text().await.unwrap();
        let (status, _) = self
            .post(
                token,
                serde_json::json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            )
            .await;
        assert_eq!(status, 202, "initialized notification rejected");
    }

    async fn call(&self, token: &str, tool: &str, args: serde_json::Value) -> serde_json::Value {
        let (status, messages) = self
            .post(
                token,
                serde_json::json!({
                    "jsonrpc": "2.0", "id": 9, "method": "tools/call",
                    "params": {"name": tool, "arguments": args}
                }),
            )
            .await;
        assert_eq!(status, 200, "tool call rejected: {messages:?}");
        messages
            .iter()
            .find(|message| message.get("id").is_some())
            .cloned()
            .unwrap_or_else(|| panic!("no response for {tool}: {messages:?}"))
    }

    async fn tools(&self, token: &str) -> Vec<String> {
        let (status, messages) = self
            .post(
                token,
                serde_json::json!({"jsonrpc":"2.0","id":8,"method":"tools/list"}),
            )
            .await;
        assert_eq!(status, 200);
        messages
            .iter()
            .find_map(|message| message["result"]["tools"].as_array())
            .map(|tools| {
                tools
                    .iter()
                    .map(|tool| tool["name"].as_str().unwrap().to_string())
                    .collect()
            })
            .unwrap_or_default()
    }
}

fn tool_payload(response: &serde_json::Value) -> serde_json::Value {
    response["result"]["structuredContent"].clone()
}

#[tokio::test]
async fn mcp_http_requires_the_key_grant_and_the_global_switch() {
    let mut gateway = McpGateway::start().await;
    let plain = gateway
        .store
        .create_client_key(key_input("plain"))
        .await
        .unwrap();
    let reader = gateway
        .store
        .create_client_key_with_mcp(key_input("reader"), Some(true), None)
        .await
        .unwrap();

    let (status, _) = gateway
        .post(
            "",
            serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
        )
        .await;
    assert_eq!(status, 401, "missing bearer accepted");
    let (status, _) = gateway
        .post(
            "sk-sepia-nope",
            serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
        )
        .await;
    assert_eq!(status, 401, "unknown key accepted");
    let (status, _) = gateway
        .post(
            &plain.plaintext,
            serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
        )
        .await;
    assert_eq!(status, 403, "a key without the MCP grant was let in");

    gateway.handshake(&reader.plaintext).await;
    assert!(
        gateway
            .tools(&reader.plaintext)
            .await
            .contains(&"list_providers".to_string())
    );

    // The global switch turns the endpoint off for every key, including a live session.
    gateway
        .store
        .set_setting("mcp_server_enabled", &serde_json::json!(false))
        .await
        .unwrap();
    let (status, messages) = gateway
        .post(
            &reader.plaintext,
            serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        )
        .await;
    assert_eq!(status, 404, "disabled MCP server still answered");
    assert_eq!(
        messages[0]["error"]["message"], "not found",
        "the disabled endpoint advertised itself: {messages:?}"
    );
    gateway
        .store
        .set_setting("mcp_server_enabled", &serde_json::json!(true))
        .await
        .unwrap();
    let (status, _) = gateway
        .post(
            &reader.plaintext,
            serde_json::json!({"jsonrpc":"2.0","id":3,"method":"tools/list"}),
        )
        .await;
    assert_eq!(status, 200, "re-enabling did not restore the session");
}

#[tokio::test]
async fn mcp_http_honours_the_key_ip_whitelist() {
    let gateway = McpGateway::start().await;
    let key = gateway
        .store
        .create_client_key_with_mcp(key_input("locked"), Some(true), Some(true))
        .await
        .unwrap();
    gateway
        .store
        .set_client_policy(
            key.id,
            &sepia_gateway::policy::ClientPolicy {
                ip_whitelist: vec!["10.0.0.0/8".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let call = serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/list"});
    let (status, body) = gateway.post(&key.plaintext, call.clone()).await;
    assert_eq!(status, 401, "IP whitelist was not applied to MCP");
    // Refused exactly as an unknown key is: the answer does not say the key
    // exists.
    let (unknown_status, unknown_body) = gateway.post("sk-unknown", call).await;
    assert_eq!((status, body), (unknown_status, unknown_body));
}

#[tokio::test]
async fn mcp_audit_persists_only_masked_config_even_for_validation_errors() {
    use serde_json::json;
    let mut gateway = McpGateway::start().await;
    let writer = gateway
        .store
        .create_client_key_with_mcp(key_input("writer"), Some(true), Some(true))
        .await
        .unwrap();
    gateway.handshake(&writer.plaintext).await;
    let saved = gateway
        .call(
            &writer.plaintext,
            "set_settings",
            json!({
                "privacy_allowlist":["fixture-allow"],
                "privacy_custom_rules":[{"kind":"account", "pattern":"fixture-pattern"}]
            }),
        )
        .await;
    assert_eq!(saved["result"]["isError"], false);
    let rejected = gateway
        .call(
            &writer.plaintext,
            "set_settings",
            json!({"privacy_allowlist":["fixture-invalid/cidr"]}),
        )
        .await;
    assert_eq!(rejected["result"]["isError"], true);
    let provider = gateway
        .store
        .create_provider_without_keys(sepia_gateway::NewProvider {
            name: "demo".into(),
            protocol: sepia_gateway::ProviderProtocol::OpenAI,
            endpoint: "http://127.0.0.1:9/v1".into(),
            models: vec!["m".into()],
            plugin_id: None,
            mode: "single".into(),
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let rewritten = gateway
        .call(
            &writer.plaintext,
            "update_provider",
            json!({"id":provider.id, "rewrite": {
                "param_defaults":[{"field":"meta", "value":{"nested":"fixture-default"}}],
                "param_replace":[{"field":"model", "pattern":"m", "replacement":"fixture-param"}],
                "prompt_replace":[{"pattern":"fixture-match", "replacement":"fixture-prompt"}]
            }}),
        )
        .await;
    assert_eq!(rewritten["result"]["isError"], false);
    let bad_rule = gateway
        .call(
            &writer.plaintext,
            "update_provider",
            json!({"id":provider.id, "rewrite": {
                "prompt_replace":[{"pattern":"fixture-regex(", "replacement":"fixture-replacement"}]
            }}),
        )
        .await;
    assert_eq!(bad_rule["result"]["isError"], true);
    let reader = gateway
        .store
        .create_client_key_with_mcp(key_input("reader"), Some(true), None)
        .await
        .unwrap();
    gateway.handshake(&reader.plaintext).await;
    let denied = gateway
        .call(
            &reader.plaintext,
            "set_settings",
            json!({"privacy_allowlist":["fixture-denied"]}),
        )
        .await;
    assert_eq!(denied["result"]["isError"], true);
    let db = sqlx::SqlitePool::connect(&format!(
        "sqlite://{}",
        gateway._directory.path().join("mcp-http.db").display()
    ))
    .await
    .unwrap();
    let rows: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT args_summary, error FROM mcp_audit ORDER BY id")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(rows.len(), 5);
    assert!(rows[0].1.is_none());
    assert!(rows[1].1.as_ref().unwrap().contains("invalid CIDR"));
    assert!(rows[2].1.is_none());
    assert!(rows[3].1.is_some());
    assert!(rows[4].1.as_ref().unwrap().contains("read-only"));
    assert!(rows[0].0.contains("privacy_allowlist"));
    assert!(rows[2].0.contains("param_defaults"));
    assert!(!rejected.to_string().contains("fixture-"));
    assert!(!bad_rule.to_string().contains("fixture-"));
    for (summary, error) in rows {
        assert!(!summary.contains("fixture-"));
        assert!(!error.unwrap_or_default().contains("fixture-"));
    }
    let audit = gateway
        .call(&reader.plaintext, "list_audit", json!({}))
        .await;
    assert_eq!(tool_payload(&audit)["audit"].as_array().unwrap().len(), 5);
    assert!(!audit.to_string().contains("fixture-"));
    let listed = gateway
        .call(&reader.plaintext, "list_providers", json!({}))
        .await;
    assert_eq!(tool_payload(&listed)["providers"][0]["id"], provider.id);
    assert!(!listed.to_string().contains("fixture-"));
}

#[tokio::test]
async fn mcp_audit_remasks_historical_summaries_including_truncated_rows() {
    use serde_json::json;
    let mut gateway = McpGateway::start().await;
    let reader = gateway
        .store
        .create_client_key_with_mcp(key_input("reader"), Some(true), None)
        .await
        .unwrap();
    for (tool, summary, error) in [
        (
            "set_settings",
            r#"{"privacy_allowlist":["fixture-history"],"max_attempts":3}"#,
            "invalid CIDR in privacy_allowlist: fixture-invalid/cidr",
        ),
        (
            "update_route",
            r#"{"rewrite":{"prompt_replace":[{"pattern":"fixture-truncated…"#,
            "prompt pattern: invalid regex: regex parse error:\n    fixture-regex(",
        ),
    ] {
        gateway
            .store
            .record_mcp_call(sepia_gateway::observability::McpCall {
                client_key_id: None,
                key_name: "writer",
                tool,
                write: true,
                ok: false,
                error: Some(error),
                args_summary: summary,
                client_ip: None,
            })
            .await
            .unwrap();
    }
    gateway.handshake(&reader.plaintext).await;
    let response = gateway
        .call(&reader.plaintext, "list_audit", json!({}))
        .await;
    let payload = tool_payload(&response);
    let rows = payload["audit"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["tool"], "update_route");
    assert!(!response.to_string().contains("fixture-"));
    let summary: serde_json::Value =
        serde_json::from_str(rows[1]["args_summary"].as_str().unwrap()).unwrap();
    assert_eq!(summary["max_attempts"], 3);
    assert_eq!(summary["privacy_allowlist"], "***");
    let page = gateway
        .store
        .mcp_audit_page(1, 10, Default::default())
        .await
        .unwrap();
    assert_eq!(page.items.len(), 3);
    assert!(!serde_json::to_string(&page).unwrap().contains("fixture-"));
}

#[tokio::test]
async fn mcp_projection_limits_settings_for_both_grants() {
    use serde_json::json;
    let mut gateway = McpGateway::start().await;
    for (key, value) in [
        ("max_attempts", json!(3)),
        ("sing_box_path", json!("fixture-executable")),
        ("require_totp_for_key_copy", json!(true)),
        ("mcp_server_enabled", json!(true)),
        ("inbound_max_connections", json!(128)),
        ("privacy_allowlist", json!(["fixture-allow"])),
        (
            "privacy_custom_rules",
            json!([{"kind":"account", "pattern":"fixture-pattern"}]),
        ),
    ] {
        gateway.store.set_setting(key, &value).await.unwrap();
    }
    for (name, write) in [("reader", false), ("writer", true)] {
        let key = gateway
            .store
            .create_client_key_with_mcp(key_input(name), Some(true), Some(write))
            .await
            .unwrap();
        gateway.handshake(&key.plaintext).await;
        let response = gateway
            .call(&key.plaintext, "get_settings", json!({}))
            .await;
        let settings = &tool_payload(&response)["settings"];
        assert_eq!(settings["max_attempts"], 3);
        for field in [
            "sing_box_path",
            "require_totp_for_key_copy",
            "mcp_server_enabled",
            "inbound_max_connections",
            "privacy_allowlist",
            "privacy_custom_rules",
        ] {
            assert!(settings.get(field).is_none(), "{name} saw {field}");
        }
        assert!(!response.to_string().contains("fixture-"));
    }
}

#[tokio::test]
async fn mcp_projection_keeps_key_and_pool_inventory_without_other_keys_policies_or_nodes() {
    use serde_json::json;
    let mut gateway = McpGateway::start().await;
    let other = gateway
        .store
        .create_client_key(key_input("other"))
        .await
        .unwrap();
    gateway
        .store
        .set_client_policy(
            other.id,
            &sepia_gateway::policy::ClientPolicy {
                ip_whitelist: vec!["192.0.2.0/24".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let pool = gateway
        .store
        .create_proxy_pool("egress", 3, 60)
        .await
        .unwrap();
    for (name, write) in [("reader", false), ("writer", true)] {
        let key = gateway
            .store
            .create_client_key_with_mcp(key_input(name), Some(true), Some(write))
            .await
            .unwrap();
        gateway.handshake(&key.plaintext).await;
        let response = gateway
            .call(&key.plaintext, "list_client_keys", json!({}))
            .await;
        let payload = tool_payload(&response);
        let keys = payload["keys"].as_array().unwrap();
        let row = keys.iter().find(|row| row["id"] == other.id).unwrap();
        assert_eq!(row["name"], "other");
        assert_eq!(
            row,
            &json!({"id": other.id, "name": "other", "enabled": true})
        );
        assert!(row.get("ip_whitelist").is_none());
        assert!(row.get("token_hint").is_none());
        assert!(row.get("models").is_none());
        assert!(!response.to_string().contains("192.0.2.0/24"));
        let response = gateway
            .call(&key.plaintext, "list_proxy_pools", json!({}))
            .await;
        let payload = tool_payload(&response);
        let row = &payload["pools"][0];
        assert_eq!(row["pool"]["id"], pool.id);
        for field in ["entries", "health", "subscriptions"] {
            assert!(row.get(field).is_none());
        }
        assert!(payload["tunnel"].get("binary_path").is_none());
        assert!(payload["tunnel"].get("error").is_none());
    }
}

#[tokio::test]
async fn mcp_projection_reports_plugin_presence_without_values() {
    use serde_json::json;
    let mut gateway = McpGateway::start().await;
    let plugin = sepia_gateway::store::PluginRecord {
        id: "demo".into(),
        name: "Demo".into(),
        version: "1.0.0".into(),
        enabled: false,
        status: "disabled".into(),
        manifest: serde_json::from_value(json!({
            "id":"demo", "name":"Demo", "version":"1.0.0",
            "http_origins":["https://fixture-origin.invalid"],
            "config_schema":{"properties":{"mode":{"type":"string", "default":"fixture-default"}}}
        }))
        .unwrap(),
        config: json!({}),
        wasm: vec![],
        ui_bundle: json!({}),
        sha256: "demo".into(),
        installed_at: "2026-01-01T00:00:00Z".into(),
        updated_at: "2026-01-01T00:00:00Z".into(),
    };
    gateway.store.insert_plugin(&plugin, false).await.unwrap();
    for (name, write) in [("reader", false), ("writer", true)] {
        let key = gateway
            .store
            .create_client_key_with_mcp(key_input(name), Some(true), Some(write))
            .await
            .unwrap();
        gateway.handshake(&key.plaintext).await;
        for (present, config) in [(true, json!({"mode":"fixture-value"})), (false, json!({}))] {
            gateway
                .store
                .set_plugin_config("demo", &config)
                .await
                .unwrap();
            let response = gateway
                .call(&key.plaintext, "list_plugins", json!({}))
                .await;
            let row = &tool_payload(&response)["plugins"][0];
            assert_eq!(row["config_present"], present);
            assert_eq!(row["config"], json!({}));
            assert_eq!(row["config_schema"]["properties"]["mode"]["type"], "string");
            assert!(row.get("http_origins").is_none());
            assert!(!response.to_string().contains("fixture-"));
            assert_eq!(row["config_redacted"], true);
        }
    }
}

#[tokio::test]
async fn mcp_http_read_only_keys_never_see_or_run_write_tools() {
    let mut gateway = McpGateway::start().await;
    let reader = gateway
        .store
        .create_client_key_with_mcp(key_input("reader"), Some(true), None)
        .await
        .unwrap();
    let writer = gateway
        .store
        .create_client_key_with_mcp(key_input("writer"), Some(true), Some(true))
        .await
        .unwrap();
    gateway.handshake(&reader.plaintext).await;

    let read_tools = gateway.tools(&reader.plaintext).await;
    assert_eq!(
        read_tools.len(),
        23,
        "read-only key saw write tools: {read_tools:?}"
    );
    assert!(read_tools.contains(&"get_usage".to_string()));
    assert!(read_tools.contains(&"list_channel_errors".to_string()));
    assert!(!read_tools.contains(&"create_route".to_string()));

    // Calling a hidden write tool directly still fails, as a tool-level error.
    let response = gateway
        .call(
            &reader.plaintext,
            "set_route_enabled",
            serde_json::json!({"id": 1, "enabled": false}),
        )
        .await;
    assert_eq!(response["result"]["isError"], true);
    assert!(
        tool_payload(&response)["error"]
            .as_str()
            .unwrap()
            .contains("read-only")
    );

    let write_tools = gateway.tools(&writer.plaintext).await;
    assert_eq!(write_tools.len(), 44, "writer lost tools: {write_tools:?}");
}

#[tokio::test]
async fn mcp_http_write_tools_update_the_gateway_and_audit_every_call() {
    let mut gateway = McpGateway::start().await;
    let writer = gateway
        .store
        .create_client_key_with_mcp(key_input("writer"), Some(true), Some(true))
        .await
        .unwrap();
    gateway.handshake(&writer.plaintext).await;

    let created = gateway
        .call(
            &writer.plaintext,
            "create_provider",
            serde_json::json!({
                "name": "relay", "protocol": "openai",
                "endpoint": "http://127.0.0.1:9/v1", "models": ["m"]
            }),
        )
        .await;
    assert_eq!(created["result"]["isError"], false, "{created:?}");
    let provider_id = tool_payload(&created)["id"].as_i64().unwrap();
    assert_eq!(tool_payload(&created)["key_count"], 0);

    let route = gateway
        .call(
            &writer.plaintext,
            "create_route",
            serde_json::json!({
                "slug": "demo", "candidates": [[provider_id, "m"]], "strategy": "weighted",
                "weights": [7], "max_attempts": 0, "patterns": []
            }),
        )
        .await;
    assert_eq!(route["result"]["isError"], false, "{route:?}");
    let route_id = tool_payload(&route)["id"].as_i64().unwrap();
    assert_eq!(tool_payload(&route)["strategy"], "weighted");
    assert_eq!(tool_payload(&route)["weights"], serde_json::json!([7]));
    assert_eq!(tool_payload(&route)["patterns"], serde_json::json!([]));
    assert_eq!(tool_payload(&route)["max_attempts"], serde_json::json!(0));

    // A partial update must not reset fields the tool does not expose.
    let renamed = gateway
        .call(
            &writer.plaintext,
            "update_route",
            serde_json::json!({"id": route_id, "name": "Demo route"}),
        )
        .await;
    assert_eq!(tool_payload(&renamed)["name"], "Demo route");
    assert_eq!(tool_payload(&renamed)["patterns"], serde_json::json!([]));
    assert_eq!(tool_payload(&renamed)["strategy"], "weighted");
    assert_eq!(tool_payload(&renamed)["max_attempts"], serde_json::json!(0));

    // max_attempts null clears the override; omitting it preserves the stored value.
    let cleared = gateway
        .call(
            &writer.plaintext,
            "update_route",
            serde_json::json!({"id": route_id, "max_attempts": serde_json::Value::Null}),
        )
        .await;
    assert_eq!(cleared["result"]["isError"], false, "{cleared:?}");
    assert_eq!(
        tool_payload(&cleared)["max_attempts"],
        serde_json::Value::Null
    );
    let bounded = gateway
        .call(
            &writer.plaintext,
            "update_route",
            serde_json::json!({"id": route_id, "max_attempts": 5}),
        )
        .await;
    assert_eq!(tool_payload(&bounded)["max_attempts"], serde_json::json!(5));
    let kept = gateway
        .call(
            &writer.plaintext,
            "update_route",
            serde_json::json!({"id": route_id, "name": "Demo route"}),
        )
        .await;
    assert_eq!(tool_payload(&kept)["max_attempts"], serde_json::json!(5));
    assert_eq!(tool_payload(&renamed)["enabled"], true);

    let version = gateway.store.config_version().await.unwrap();
    // Unknown channel prices are a tool error, not a silent success.
    let priced = gateway
        .call(
            &writer.plaintext,
            "set_model_price",
            serde_json::json!({"provider_id": provider_id, "model": "ghost", "input_price_micros": 1000, "output_price_micros": 2000}),
        )
        .await;
    assert_eq!(priced["result"]["isError"], true);
    assert_eq!(gateway.store.config_version().await.unwrap(), version);
    let priced = gateway
        .call(
            &writer.plaintext,
            "set_model_price",
            serde_json::json!({"provider_id": provider_id, "model": "m", "input_price_micros": 1000, "output_price_micros": 2000}),
        )
        .await;
    assert_eq!(priced["result"]["isError"], false, "{priced:?}");
    assert_eq!(gateway.store.config_version().await.unwrap(), version + 1);

    let usage = gateway
        .call(
            &writer.plaintext,
            "get_usage",
            serde_json::json!({"period": "all", "group_by": "route"}),
        )
        .await;
    assert_eq!(tool_payload(&usage)["group_by"], "route");

    let deleted = gateway
        .call(
            &writer.plaintext,
            "delete_route",
            serde_json::json!({"id": route_id}),
        )
        .await;
    assert_eq!(tool_payload(&deleted)["deleted"], "demo");
    assert!(gateway.store.route_by_id(route_id).await.unwrap().is_none());

    // Every call is audited with the calling key, and secrets never land in the summary.
    let audit = gateway.store.mcp_audit(100).await.unwrap();
    assert!(audit.len() >= 7, "calls were not audited: {}", audit.len());
    assert!(audit.iter().all(|row| row.key_name == "writer"));
    assert!(audit.iter().any(|row| row.tool == "delete_route" && row.ok));
    assert!(
        audit
            .iter()
            .any(|row| row.tool == "set_model_price" && !row.ok)
    );
    assert!(
        audit
            .iter()
            .all(|row| !row.args_summary.contains("sk-sepia")),
        "a key leaked into the audit summary"
    );
    let listed = gateway
        .call(
            &writer.plaintext,
            "list_audit",
            serde_json::json!({"limit": 5}),
        )
        .await;
    assert_eq!(tool_payload(&listed)["audit"].as_array().unwrap().len(), 5);
}

#[tokio::test]
async fn mcp_route_writes_refuse_candidates_the_provider_does_not_serve() {
    let mut gateway = McpGateway::start().await;
    let writer = gateway
        .store
        .create_client_key_with_mcp(key_input("writer"), Some(true), Some(true))
        .await
        .unwrap();
    gateway.handshake(&writer.plaintext).await;
    let created = gateway
        .call(
            &writer.plaintext,
            "create_provider",
            serde_json::json!({
                "name": "relay", "protocol": "openai",
                "endpoint": "http://127.0.0.1:9/v1", "models": ["m"]
            }),
        )
        .await;
    let provider_id = tool_payload(&created)["id"].as_i64().unwrap();

    // A model the provider does not serve, and a provider that does not
    // exist, are tool errors that store no route.
    for candidates in [
        serde_json::json!([[provider_id, "ghost"]]),
        serde_json::json!([[999_999, "m"]]),
    ] {
        let refused = gateway
            .call(
                &writer.plaintext,
                "create_route",
                serde_json::json!({"slug": "demo", "candidates": candidates}),
            )
            .await;
        assert_eq!(refused["result"]["isError"], true, "{refused:?}");
        assert!(
            gateway
                .store
                .routes()
                .await
                .unwrap()
                .iter()
                .all(|route| route.slug != "demo")
        );
    }
    let route = gateway
        .call(
            &writer.plaintext,
            "create_route",
            serde_json::json!({"slug": "demo", "candidates": [[provider_id, "m"]]}),
        )
        .await;
    assert_eq!(route["result"]["isError"], false, "{route:?}");
    let route_id = tool_payload(&route)["id"].as_i64().unwrap();

    // A replacement list is checked the same way and leaves the route as it
    // was; an edit that keeps the stored candidates is not held to them.
    let refused = gateway
        .call(
            &writer.plaintext,
            "update_route",
            serde_json::json!({"id": route_id, "candidates": [[provider_id, "ghost"]]}),
        )
        .await;
    assert_eq!(refused["result"]["isError"], true, "{refused:?}");
    let renamed = gateway
        .call(
            &writer.plaintext,
            "update_route",
            serde_json::json!({"id": route_id, "name": "Demo route"}),
        )
        .await;
    assert_eq!(renamed["result"]["isError"], false, "{renamed:?}");
    assert_eq!(tool_payload(&renamed)["name"], "Demo route");
    assert_eq!(
        tool_payload(&renamed)["candidates"],
        serde_json::json!([[provider_id, "m"]])
    );
}

#[tokio::test]
async fn mcp_http_rejects_a_revoked_key_on_the_next_request() {
    let mut gateway = McpGateway::start().await;
    let writer = gateway
        .store
        .create_client_key_with_mcp(key_input("writer"), Some(true), Some(true))
        .await
        .unwrap();
    gateway.handshake(&writer.plaintext).await;
    assert!(!gateway.tools(&writer.plaintext).await.is_empty());
    // Disabling the key must take effect immediately, even inside a live session.
    gateway
        .store
        .set_client_key_enabled(writer.id, false)
        .await
        .unwrap();
    let (status, _) = gateway
        .post(
            &writer.plaintext,
            serde_json::json!({"jsonrpc":"2.0","id":4,"method":"tools/list"}),
        )
        .await;
    assert_eq!(status, 401, "a disabled key kept its MCP session");
    // Revoking only the MCP grant keeps inference working but closes MCP.
    gateway
        .store
        .set_client_key_enabled(writer.id, true)
        .await
        .unwrap();
    gateway
        .store
        .set_client_key_mcp(writer.id, Some(false), None)
        .await
        .unwrap();
    let (status, _) = gateway
        .post(
            &writer.plaintext,
            serde_json::json!({"jsonrpc":"2.0","id":5,"method":"tools/list"}),
        )
        .await;
    assert_eq!(
        status, 403,
        "revoking the MCP grant did not close the session"
    );
}

#[tokio::test]
async fn mcp_http_audits_unknown_tools_and_keeps_the_client_filter_readable() {
    let mut gateway = McpGateway::start().await;
    let reader = gateway
        .store
        .create_client_key_with_mcp(key_input("reader"), Some(true), None)
        .await
        .unwrap();
    let other = gateway
        .store
        .create_client_key(key_input("other"))
        .await
        .unwrap();
    gateway.handshake(&reader.plaintext).await;

    // One success from each key, plus a pre-relay rejection, so both the
    // client-name filter and the stored-status filter have something to select.
    for key in [&reader, &other] {
        let request = gateway
            .store
            .begin_request(key.id, sepia_gateway::ProviderProtocol::OpenAI, "m")
            .await
            .unwrap();
        gateway
            .store
            .finish_request_with_cost(&request, "success", 10, 5, None, 3, 0, 0)
            .await
            .unwrap();
    }
    let denied = gateway
        .store
        .begin_request(other.id, sepia_gateway::ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    gateway
        .store
        .finish_request_with_cost(&denied, "denied", 0, 0, None, 0, 0, 0)
        .await
        .unwrap();
    let filtered = gateway
        .call(
            &reader.plaintext,
            "list_requests",
            serde_json::json!({"client_name": "other", "status": "success"}),
        )
        .await;
    let rows = tool_payload(&filtered)["requests"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(rows.len(), 1, "client_name filter did not select: {rows:?}");
    assert_eq!(rows[0]["key"], "other");

    // Pre-relay rejections are real stored statuses, not just success/failed.
    let rejected = gateway
        .call(
            &reader.plaintext,
            "list_requests",
            serde_json::json!({"status": "denied"}),
        )
        .await;
    let rejected = tool_payload(&rejected)["requests"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(
        rejected.len(),
        1,
        "denied status filter missed: {rejected:?}"
    );
    assert_eq!(rejected[0]["status"], "denied");

    // Probing an unknown tool is a protocol error, but it must leave a trace.
    let unknown = gateway
        .call(&reader.plaintext, "no_such_tool", serde_json::json!({}))
        .await;
    assert_eq!(unknown["error"]["message"], "tool not found");

    let audit = gateway.store.mcp_audit(20).await.unwrap();
    let probe = audit
        .iter()
        .find(|row| row.tool == "no_such_tool")
        .expect("unknown-tool attempt was not audited");
    assert!(!probe.ok);
    assert_eq!(probe.key_name, "reader");
    let listed = audit
        .iter()
        .find(|row| row.tool == "list_requests" && row.args_summary.contains("client_name"))
        .expect("the client-name filtered call was not audited");
    assert!(
        listed.args_summary.contains("other"),
        "the client-name filter was masked away: {}",
        listed.args_summary
    );
}

/// DashScope-style strict validators (qwen4-max / kimi-k3.1-pro) reject the
/// whole request when any tool schema uses tuple-form `items` (an array of
/// per-position schemas). Every advertised schema must stay plain-object:
/// arrays declare one object `items` schema, objects declare `properties`, and
/// strict validators also need the candidate pair shape spelled out.
#[tokio::test]
async fn mcp_tool_schemas_stay_plain_and_fully_described() {
    let mut gateway = McpGateway::start().await;
    let writer = gateway
        .store
        .create_client_key_with_mcp(key_input("writer"), Some(true), Some(true))
        .await
        .unwrap();
    gateway.handshake(&writer.plaintext).await;
    let (status, messages) = gateway
        .post(
            &writer.plaintext,
            serde_json::json!({"jsonrpc":"2.0","id":8,"method":"tools/list"}),
        )
        .await;
    assert_eq!(status, 200);
    let tools = messages
        .iter()
        .find_map(|message| message["result"]["tools"].as_array())
        .expect("no tools listed");
    assert_eq!(tools.len(), 44);
    let plugins = tools.iter().find(|t| t["name"] == "list_plugins").unwrap();
    let description = plugins["description"].as_str().unwrap();
    assert!(!description.contains("current config"));
    assert!(description.contains("config_present"));
    assert!(description.contains("config_redacted"));
    fn check(value: &serde_json::Value, path: &str, tool: &str) {
        match value {
            serde_json::Value::Object(map) => {
                if map.get("type").and_then(serde_json::Value::as_str) == Some("array") {
                    assert!(
                        map.get("items").is_some_and(serde_json::Value::is_object),
                        "{tool}: array at {path} lacks one object items schema: {value}"
                    );
                }
                if map.get("type").and_then(serde_json::Value::as_str) == Some("object") {
                    assert!(
                        map.get("properties")
                            .is_some_and(serde_json::Value::is_object),
                        "{tool}: object at {path} lacks properties: {value}"
                    );
                }
                for (key, child) in map {
                    if key == "items" {
                        assert!(
                            child.is_object(),
                            "{tool}: tuple-form items at {path} breaks strict upstream validators: {child}"
                        );
                    }
                    check(child, &format!("{path}.{key}"), tool);
                }
            }
            serde_json::Value::Array(items) => {
                for (index, child) in items.iter().enumerate() {
                    check(child, &format!("{path}[{index}]"), tool);
                }
            }
            _ => {}
        }
    }
    for tool in tools {
        let name = tool["name"].as_str().unwrap();
        check(&tool["inputSchema"], name, name);
    }
    let analytics = tools
        .iter()
        .find(|tool| tool["name"] == "get_analytics")
        .unwrap();
    assert_eq!(
        analytics["inputSchema"]["properties"]["fields"]["type"],
        "string"
    );
    let update_route = tools
        .iter()
        .find(|tool| tool["name"] == "update_route")
        .unwrap();
    let budget = &update_route["inputSchema"]["properties"]["max_attempts"];
    assert_eq!(budget["type"], serde_json::json!(["integer", "null"]));

    // Both route tools describe the positional candidate pair without tuple
    // `items`: an inner array with two anyOf slots and a fixed length.
    for tool_name in ["create_route", "update_route"] {
        let pair = &tools.iter().find(|tool| tool["name"] == tool_name).unwrap()["inputSchema"]["properties"]
            ["candidates"]["items"];
        assert_eq!(pair["type"], "array", "{tool_name}: pair is not an array");
        assert_eq!(pair["minItems"], 2, "{tool_name}: pair length not declared");
        assert_eq!(pair["maxItems"], 2, "{tool_name}: pair length not declared");
        let slots = pair["items"]["anyOf"].as_array().unwrap();
        assert!(
            slots
                .iter()
                .any(|slot| slot["type"] == serde_json::json!("integer")),
            "{tool_name}: candidate provider_id slot is not an integer: {pair}"
        );
        assert!(
            slots
                .iter()
                .any(|slot| slot["type"] == serde_json::json!("string")),
            "{tool_name}: candidate model slot is not a string: {pair}"
        );
    }
    let mappings = &tools
        .iter()
        .find(|tool| tool["name"] == "set_normalize_rules")
        .unwrap()["inputSchema"]["properties"]["explicit_mappings"]["items"];
    assert_eq!(
        mappings["required"],
        serde_json::json!(["variant", "canonical"]),
        "explicit mappings do not declare their required fields: {mappings}"
    );
    assert!(mappings["properties"]["variant"].is_object());
    assert!(mappings["properties"]["canonical"].is_object());
}

#[tokio::test]
async fn mcp_invalid_create_flags_leave_no_configuration() {
    let mut gateway = McpGateway::start().await;
    let writer = gateway
        .store
        .create_client_key_with_mcp(key_input("writer"), Some(true), Some(true))
        .await
        .unwrap();
    gateway.handshake(&writer.plaintext).await;
    let rejected = gateway
        .call(
            &writer.plaintext,
            "create_provider",
            serde_json::json!({"name":"rejected","protocol":"openai","endpoint":"http://127.0.0.1:9","models":["m"],"enabled":"false"}),
        )
        .await;
    assert_eq!(rejected["result"]["isError"], true);
    assert!(gateway.store.providers().await.unwrap().is_empty());
    let created = gateway
        .call(
            &writer.plaintext,
            "create_provider",
            serde_json::json!({"name":"valid","protocol":"openai","endpoint":"http://127.0.0.1:9","models":["m"]}),
        )
        .await;
    let provider = tool_payload(&created)["id"].as_i64().unwrap();
    let rejected = gateway
        .call(
            &writer.plaintext,
            "create_route",
            serde_json::json!({"slug":"rejected","candidates":[[provider,"m"]],"enabled":"false"}),
        )
        .await;
    assert_eq!(rejected["result"]["isError"], true);
    assert!(gateway.store.routes().await.unwrap().is_empty());
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!(
            "sqlite://{}",
            gateway._directory.path().join("mcp-http.db").display()
        ))
        .await
        .unwrap();
    sqlx::query("CREATE TRIGGER reject_route_options BEFORE UPDATE ON routes WHEN NEW.slug = 'atomic' BEGIN SELECT RAISE(ABORT, 'rejected options'); END")
        .execute(&pool).await.unwrap();
    let rejected = gateway
        .call(
            &writer.plaintext,
            "create_route",
            serde_json::json!({"slug":"atomic","candidates":[[provider,"m"]],"enabled":false}),
        )
        .await;
    assert_eq!(rejected["result"]["isError"], true);
    assert!(gateway.store.routes().await.unwrap().is_empty());
    pool.close().await;
}

#[tokio::test]
async fn mcp_write_arguments_are_typed_and_partial_updates_preserve_state() {
    let mut gateway = McpGateway::start().await;
    let writer = gateway
        .store
        .create_client_key_with_mcp(key_input("writer"), Some(true), Some(true))
        .await
        .unwrap();
    gateway.handshake(&writer.plaintext).await;
    let created = gateway
        .call(
            &writer.plaintext,
            "create_provider",
            serde_json::json!({
                "name":"typed", "protocol":"openai",
                "endpoint":"http://127.0.0.1:9/v1", "models":["m"]
            }),
        )
        .await;
    let provider_id = tool_payload(&created)["id"].as_i64().unwrap();
    let route = gateway
        .call(
            &writer.plaintext,
            "create_route",
            serde_json::json!({
                "slug":"boundary", "name":"Boundary", "description":"seed",
                "candidates":[[provider_id,"m"]], "strategy":"weighted", "weights":[3]
            }),
        )
        .await;
    assert_eq!(route["result"]["isError"], false, "{route:?}");
    let route_id = tool_payload(&route)["id"].as_i64().unwrap();

    // A candidate pair of the wrong shape is rejected before any write.
    let rejected = gateway
        .call(
            &writer.plaintext,
            "create_route",
            serde_json::json!({"slug":"bad-pair","candidates":[[provider_id,"m","extra"]]}),
        )
        .await;
    assert_eq!(rejected["result"]["isError"], true, "{rejected:?}");
    assert!(
        gateway
            .store
            .routes()
            .await
            .unwrap()
            .iter()
            .all(|route| route.slug != "bad-pair"),
        "an invalid candidate pair created a route"
    );

    // Wrong types on optional strings are errors, never silently ignored.
    for args in [
        serde_json::json!({"id":route_id,"name":123}),
        serde_json::json!({"id":route_id,"description":42}),
        serde_json::json!({"id":route_id,"candidates":[[provider_id,7]]}),
    ] {
        let rejected = gateway.call(&writer.plaintext, "update_route", args).await;
        assert_eq!(rejected["result"]["isError"], true, "{rejected:?}");
    }
    let unchanged = gateway.store.route_by_id(route_id).await.unwrap().unwrap();
    assert_eq!(unchanged.name, "Boundary");
    assert_eq!(unchanged.description, "seed");

    // Empty slug/name/endpoint are invalid values, not defaults.
    let rejected = gateway
        .call(
            &writer.plaintext,
            "update_route",
            serde_json::json!({"id":route_id,"slug":""}),
        )
        .await;
    assert_eq!(rejected["result"]["isError"], true);
    assert!(
        tool_payload(&rejected)["error"]
            .as_str()
            .unwrap()
            .contains("slug must not be empty")
    );
    let rejected = gateway
        .call(
            &writer.plaintext,
            "update_route",
            serde_json::json!({"id":route_id,"name":""}),
        )
        .await;
    assert_eq!(rejected["result"]["isError"], true);
    let rejected = gateway
        .call(
            &writer.plaintext,
            "update_provider",
            serde_json::json!({"id":provider_id,"endpoint":""}),
        )
        .await;
    assert_eq!(rejected["result"]["isError"], true);
    let provider = gateway.store.provider(provider_id).await.unwrap();
    assert_eq!(provider.endpoint, "http://127.0.0.1:9/v1");
    let rejected = gateway
        .call(
            &writer.plaintext,
            "update_provider",
            serde_json::json!({"id":provider_id,"name":42}),
        )
        .await;
    assert_eq!(rejected["result"]["isError"], true);
    assert_eq!(
        gateway.store.provider(provider_id).await.unwrap().name,
        "typed"
    );

    // An empty description is a value: it clears the stored text.
    let cleared = gateway
        .call(
            &writer.plaintext,
            "update_route",
            serde_json::json!({"id":route_id,"description":""}),
        )
        .await;
    assert_eq!(cleared["result"]["isError"], false, "{cleared:?}");
    assert_eq!(tool_payload(&cleared)["description"], "");
    assert_eq!(tool_payload(&cleared)["name"], "Boundary");
    assert_eq!(
        tool_payload(&cleared)["patterns"],
        serde_json::json!(["boundary"])
    );
    assert_eq!(tool_payload(&cleared)["strategy"], "weighted");
    assert_eq!(
        tool_payload(&cleared)["candidates"],
        serde_json::json!([[provider_id, "m"]])
    );

    // A normal partial update keeps every field it does not mention.
    let renamed = gateway
        .call(
            &writer.plaintext,
            "update_route",
            serde_json::json!({"id":route_id,"name":"Renamed"}),
        )
        .await;
    let renamed = tool_payload(&renamed);
    assert_eq!(renamed["name"], "Renamed");
    assert_eq!(renamed["description"], "");
    assert_eq!(renamed["strategy"], "weighted");
    assert_eq!(renamed["weights"], serde_json::json!([3]));
    assert_eq!(renamed["patterns"], serde_json::json!(["boundary"]));
}

#[tokio::test]
async fn empty_route_weights_are_checked_against_effective_candidates() {
    let mut gateway = McpGateway::start().await;
    let writer = gateway
        .store
        .create_client_key_with_mcp(key_input("writer"), Some(true), Some(true))
        .await
        .unwrap();
    gateway.handshake(&writer.plaintext).await;
    let provider = gateway
        .call(
            &writer.plaintext,
            "create_provider",
            serde_json::json!({
                "name":"weights", "protocol":"openai",
                "endpoint":"http://127.0.0.1:9/v1", "models":["m"]
            }),
        )
        .await;
    let provider_id = tool_payload(&provider)["id"].as_i64().unwrap();
    let route = gateway
        .call(
            &writer.plaintext,
            "create_route",
            serde_json::json!({
                "slug":"http-weights", "name":"HTTP original", "description":"seed",
                "candidates":[[provider_id,"m"]], "strategy":"weighted", "weights":[7]
            }),
        )
        .await;
    assert_eq!(route["result"]["isError"], false, "{route:?}");
    let route_id = tool_payload(&route)["id"].as_i64().unwrap();

    gateway
        .store
        .create_user(
            "route-admin",
            "route-admin-pass",
            sepia_gateway::store::UserRole::Admin,
        )
        .await
        .unwrap();
    let cookie = format!(
        "sepia_session={}",
        gateway.store.login_token("route-admin").await.unwrap()
    );
    let route_url = format!("http://{}/api/v1/routes/{route_id}", gateway.address);

    // HTTP management rejects an explicit empty weight list for a non-empty
    // replacement candidate list before changing any route fields.
    let rejected = gateway
        .client
        .put(&route_url)
        .header("cookie", &cookie)
        .json(&serde_json::json!({
            "slug":"http-weights", "name":"HTTP must not commit", "description":"changed",
            "patterns":["http-weights"], "candidates":[[provider_id,"m"]],
            "strategy":"weighted", "weights":[], "is_default":false,
            "list_members":false, "enabled":true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), reqwest::StatusCode::BAD_REQUEST);
    let unchanged = gateway.store.route_by_id(route_id).await.unwrap().unwrap();
    assert_eq!(unchanged.name, "HTTP original");
    assert_eq!(unchanged.description, "seed");
    assert_eq!(unchanged.weights, vec![7]);

    // Omitting weights preserves the stored weight on the HTTP route endpoint.
    let updated = gateway
        .client
        .put(&route_url)
        .header("cookie", &cookie)
        .json(&serde_json::json!({
            "slug":"http-weights", "name":"HTTP renamed", "description":"seed",
            "patterns":["http-weights"], "candidates":[[provider_id,"m"]],
            "strategy":"weighted", "is_default":false,
            "list_members":false, "enabled":true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(updated.status(), reqwest::StatusCode::OK);
    let updated = gateway.store.route_by_id(route_id).await.unwrap().unwrap();
    assert_eq!(updated.name, "HTTP renamed");
    assert_eq!(updated.weights, vec![7]);

    // An explicitly empty candidate and weight list is a valid empty route.
    let cleared = gateway
        .client
        .put(&route_url)
        .header("cookie", &cookie)
        .json(&serde_json::json!({
            "slug":"http-weights", "name":"HTTP empty", "description":"",
            "patterns":[], "candidates":[], "strategy":"weighted", "weights":[],
            "is_default":false, "list_members":false, "enabled":true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(cleared.status(), reqwest::StatusCode::OK);
    let emptied = gateway.store.route_by_id(route_id).await.unwrap().unwrap();
    assert!(emptied.candidates.is_empty());
    assert!(emptied.weights.is_empty());

    // Exercise the MCP parser and partial-update path separately: omission of
    // candidates means the stored candidates are the effective list, so [] is
    // rejected atomically instead of being treated as an omitted field.
    let route = gateway
        .call(
            &writer.plaintext,
            "create_route",
            serde_json::json!({
                "slug":"mcp-weights", "name":"MCP original", "description":"seed",
                "candidates":[[provider_id,"m"]], "strategy":"weighted", "weights":[11]
            }),
        )
        .await;
    assert_eq!(route["result"]["isError"], false, "{route:?}");
    let mcp_route_id = tool_payload(&route)["id"].as_i64().unwrap();
    let rejected = gateway
        .call(
            &writer.plaintext,
            "update_route",
            serde_json::json!({"id":mcp_route_id,"name":"MCP must not commit","weights":[]}),
        )
        .await;
    assert_eq!(rejected["result"]["isError"], true, "{rejected:?}");
    let unchanged = gateway
        .store
        .route_by_id(mcp_route_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(unchanged.name, "MCP original");
    assert_eq!(unchanged.weights, vec![11]);

    let updated = gateway
        .call(
            &writer.plaintext,
            "update_route",
            serde_json::json!({"id":mcp_route_id,"name":"MCP renamed"}),
        )
        .await;
    assert_eq!(updated["result"]["isError"], false, "{updated:?}");
    assert_eq!(tool_payload(&updated)["weights"], serde_json::json!([11]));
    let cleared = gateway
        .call(
            &writer.plaintext,
            "update_route",
            serde_json::json!({"id":mcp_route_id,"candidates":[],"weights":[]}),
        )
        .await;
    assert_eq!(cleared["result"]["isError"], false, "{cleared:?}");
    assert_eq!(tool_payload(&cleared)["candidates"], serde_json::json!([]));
    assert_eq!(tool_payload(&cleared)["weights"], serde_json::json!([]));
}

#[tokio::test]
async fn mcp_sync_model_metadata_publishes_the_console_refresh_domains() {
    let catalog = serde_json::json!({
        "openai": {"models": {
            "gpt-x": {"id": "gpt-x", "name": "GPT-X", "last_updated": "2026-01-01",
                "limit": {"context": 128000},
                "cost": {"input": 2.5, "output": 10, "cache_read": 0.25}}
        }}
    });
    let mock = {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(
            axum::serve(
                listener,
                axum::Router::new().route(
                    "/models",
                    axum::routing::get(move || {
                        let catalog = catalog.clone();
                        async move { axum::Json(catalog) }
                    }),
                ),
            )
            .into_future(),
        );
        address
    };
    let mut gateway =
        McpGateway::start_with_metadata_source(Some(format!("http://{mock}/models"))).await;
    let writer = gateway
        .store
        .create_client_key_with_mcp(key_input("writer"), Some(true), Some(true))
        .await
        .unwrap();
    gateway.handshake(&writer.plaintext).await;
    let mut refreshes = gateway.events.subscribe();
    let version = gateway.store.config_version().await.unwrap();

    let synced = gateway
        .call(
            &writer.plaintext,
            "sync_model_metadata",
            serde_json::json!({}),
        )
        .await;
    assert_eq!(synced["result"]["isError"], false, "{synced:?}");
    // MCP bypasses the console's mutation middleware, so the tool itself
    // must tell open consoles that prices and contexts changed.
    let published = refreshes
        .try_recv()
        .expect("a successful sync must publish a refresh");
    assert_eq!(published, vec!["providers", "routes"]);
    assert!(refreshes.is_empty(), "catalog sync must publish only once");
    assert_eq!(gateway.store.config_version().await.unwrap(), version + 1);
}

#[tokio::test]
async fn mcp_publish_preserves_the_empty_full_refresh_hint() {
    let gateway = McpGateway::start().await;
    let state = sepia_gateway::server::AppState::for_testing(gateway.store.clone()).await;
    let mut refreshes = state.events.subscribe();
    sepia_gateway::mcp::publish(&state, &[]).await.unwrap();
    assert!(refreshes.try_recv().unwrap().is_empty());
    assert!(refreshes.is_empty());
}

#[tokio::test]
async fn mcp_extended_tools_share_the_console_contracts() {
    let mut gateway = McpGateway::start().await;
    let reader = gateway
        .store
        .create_client_key_with_mcp(key_input("reader"), Some(true), None)
        .await
        .unwrap();
    let writer = gateway
        .store
        .create_client_key_with_mcp(key_input("writer"), Some(true), Some(true))
        .await
        .unwrap();

    // The later read tools are public to readers; the later write tools are not.
    gateway.handshake(&reader.plaintext).await;
    let read_tools = gateway.tools(&reader.plaintext).await;
    assert_eq!(
        read_tools.len(),
        23,
        "read-only key saw write tools: {read_tools:?}"
    );
    for tool in [
        "list_live_requests",
        "get_provider_monitor_history",
        "check_update",
    ] {
        assert!(
            read_tools.contains(&tool.to_string()),
            "{tool} is not a read tool"
        );
    }
    assert!(!read_tools.contains(&"set_settings".to_string()));
    gateway.handshake(&writer.plaintext).await;
    let write_tools = gateway.tools(&writer.plaintext).await;
    assert_eq!(write_tools.len(), 44, "writer lost tools: {write_tools:?}");

    let created = gateway
        .call(
            &writer.plaintext,
            "create_provider",
            serde_json::json!({"name":"extended","protocol":"openai","endpoint":"http://127.0.0.1:9/v1","models":["m"]}),
        )
        .await;
    assert_eq!(created["result"]["isError"], false, "{created:?}");
    let id = tool_payload(&created)["id"].as_i64().unwrap();
    let pool = gateway
        .store
        .create_proxy_pool("egress", 3, 60)
        .await
        .unwrap();

    // Every invalid field is rejected before the first write.
    for (args, needle) in [
        (
            serde_json::json!({"id": id, "proxy_pool_id": 9999, "name": "never"}),
            "proxy pool not found",
        ),
        (
            serde_json::json!({"id": id, "protocol": "grpc"}),
            "unknown provider protocol",
        ),
        (
            serde_json::json!({"id": id, "proxy_pool_id": "1"}),
            "must be an integer or null",
        ),
        (
            serde_json::json!({"id": id, "monitor": {"enabled": true, "interval_seconds": 1}}),
            "monitor interval",
        ),
        (
            serde_json::json!({"id": id, "rewrite": {"headers": [{"name": "authorization", "value": "x"}]}}),
            "",
        ),
    ] {
        let rejected = gateway
            .call(&writer.plaintext, "update_provider", args)
            .await;
        assert_eq!(rejected["result"]["isError"], true, "{rejected:?}");
        if !needle.is_empty() {
            assert!(
                tool_payload(&rejected)["error"]
                    .as_str()
                    .unwrap()
                    .contains(needle),
                "{rejected:?}"
            );
        }
    }
    let untouched = gateway.store.provider(id).await.unwrap();
    assert_eq!(untouched.name, "extended");
    assert_eq!(untouched.proxy_pool_id, None);
    assert!(untouched.rewrite.headers.is_empty());
    assert!(!gateway.store.provider_monitor(id).await.unwrap().enabled);

    // One call changes the protocol, proxy binding, rewrite rules, monitor
    // and automatic model sync together.
    let updated = gateway
        .call(
            &writer.plaintext,
            "update_provider",
            serde_json::json!({
                "id": id, "protocol": "anthropic", "proxy_pool_id": pool.id,
                "rewrite": {
                    "headers": [{"name": "x-tenant", "value": "acme"}],
                    "param_defaults": [{"field": "temperature", "value": 0.2}]
                },
                "monitor": {"enabled": true, "interval_seconds": 30},
                "auto_sync_models": true
            }),
        )
        .await;
    assert_eq!(updated["result"]["isError"], false, "{updated:?}");
    // Reads redact header values, so the audit row of the write must not
    // become the way to read one back.
    let audit = gateway.store.mcp_audit(100).await.unwrap();
    let call = audit
        .iter()
        .find(|row| row.tool == "update_provider" && row.ok)
        .expect("the successful update is audited");
    assert!(
        call.args_summary.contains("\"value\":\"***\""),
        "{}",
        call.args_summary
    );
    assert!(
        !call.args_summary.contains("acme"),
        "the audit row carries a header value: {}",
        call.args_summary
    );
    assert_eq!(tool_payload(&updated)["protocol"], "anthropic");
    assert_eq!(tool_payload(&updated)["proxy_pool_id"], pool.id);
    let provider = gateway.store.provider(id).await.unwrap();
    assert_eq!(
        provider.protocol,
        sepia_gateway::ProviderProtocol::Anthropic
    );
    assert_eq!(provider.proxy_pool_id, Some(pool.id));
    assert_eq!(provider.rewrite.headers[0].value, "acme");
    assert_eq!(provider.rewrite.param_defaults.len(), 1);
    let monitor = gateway.store.provider_monitor(id).await.unwrap();
    assert!(monitor.enabled);
    assert_eq!(monitor.interval_seconds, 30);
    assert!(gateway.store.provider_model_sync_state(id).await.unwrap().0);

    // Echoing a redacted read back keeps the stored header secret, and an
    // omitted rule list is kept; only an explicit empty list clears.
    let listed = gateway
        .call(&writer.plaintext, "list_providers", serde_json::json!({}))
        .await;
    let row = tool_payload(&listed)["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id)
        .unwrap()
        .clone();
    assert_eq!(row["headers"][0]["value"], "[redacted]");
    assert_eq!(row["param_defaults"], serde_json::Value::Null);
    assert_eq!(
        row["rewrite_redacted"],
        serde_json::json!(["param_defaults"])
    );
    let echoed = gateway
        .call(
            &writer.plaintext,
            "update_provider",
            serde_json::json!({"id": id, "rewrite": {"headers": row["headers"]}}),
        )
        .await;
    assert_eq!(echoed["result"]["isError"], false, "{echoed:?}");
    let cleared = gateway
        .call(
            &writer.plaintext,
            "update_provider",
            serde_json::json!({"id": id, "rewrite": {"headers": []}}),
        )
        .await;
    assert_eq!(cleared["result"]["isError"], false, "{cleared:?}");
    let provider = gateway.store.provider(id).await.unwrap();
    assert!(provider.rewrite.headers.is_empty());
    assert_eq!(provider.rewrite.param_defaults.len(), 1);

    // A plain partial update still keeps the new fields; null detaches the pool.
    let renamed = gateway
        .call(
            &writer.plaintext,
            "update_provider",
            serde_json::json!({"id": id, "name": "renamed", "proxy_pool_id": serde_json::Value::Null}),
        )
        .await;
    assert_eq!(tool_payload(&renamed)["name"], "renamed");
    assert_eq!(
        tool_payload(&renamed)["proxy_pool_id"],
        serde_json::Value::Null
    );
    let provider = gateway.store.provider(id).await.unwrap();
    assert_eq!(
        provider.protocol,
        sepia_gateway::ProviderProtocol::Anthropic
    );
    assert_eq!(provider.proxy_pool_id, None);

    // Keyless providers report the console's own failure, never a key.
    for tool in ["test_provider", "probe_provider"] {
        let tested = gateway
            .call(&writer.plaintext, tool, serde_json::json!({"id": id}))
            .await;
        assert_eq!(tested["result"]["isError"], true, "{tested:?}");
        assert!(
            tool_payload(&tested)["error"]
                .as_str()
                .unwrap()
                .contains("provider has no enabled key"),
            "{tested:?}"
        );
    }

    // A fingerprint test of a model the provider does not serve is an input
    // error, not a test: it is rejected before the reference bank loads and
    // never becomes history. (An attempted test needs the reference bank and
    // a key; `probes.rs` covers it with a local bank.)
    let rejected = gateway
        .call(
            &writer.plaintext,
            "fingerprint_model",
            serde_json::json!({"id": id, "model": "ghost"}),
        )
        .await;
    assert!(
        tool_payload(&rejected)["error"]
            .as_str()
            .unwrap()
            .contains("provider does not serve this model"),
        "{rejected:?}"
    );
    let history = gateway
        .call(
            &writer.plaintext,
            "get_fingerprint_history",
            serde_json::json!({"id": id, "model": "m"}),
        )
        .await;
    let history = tool_payload(&history);
    assert_eq!(history["runs"], serde_json::json!([]), "{history:?}");

    // Route flags and route rewrite rules follow the same partial-update rule.
    let route = gateway
        .call(
            &writer.plaintext,
            "create_route",
            serde_json::json!({"slug": "flags", "candidates": [[id, "m"]]}),
        )
        .await;
    let route_id = tool_payload(&route)["id"].as_i64().unwrap();
    let flagged = gateway
        .call(
            &writer.plaintext,
            "update_route",
            serde_json::json!({
                "id": route_id, "is_default": true, "list_members": true,
                "rewrite": {"prompt_replace": [{"pattern": "acme", "replacement": "globex"}]}
            }),
        )
        .await;
    assert_eq!(flagged["result"]["isError"], false, "{flagged:?}");
    assert_eq!(tool_payload(&flagged)["is_default"], true);
    assert_eq!(tool_payload(&flagged)["list_members"], true);
    assert_eq!(
        tool_payload(&flagged)["prompt_replace"][0]["replacement"],
        "globex"
    );
    let listed = gateway
        .call(&writer.plaintext, "list_routes", serde_json::json!({}))
        .await;
    let listed = tool_payload(&listed);
    assert_eq!(listed["routes"][0]["id"], route_id);
    assert_eq!(
        listed["routes"][0]["prompt_replace"],
        serde_json::Value::Null
    );
    let changed = gateway
        .call(
            &writer.plaintext,
            "update_route",
            serde_json::json!({"id": route_id, "description": "demo", "rewrite": {
                "prompt_replace": listed["routes"][0]["prompt_replace"],
                "param_defaults":[{"field":"demo", "value":"updated"}],
                "headers":[{"name":"x-demo", "value":"fixture-header"}]
            }}),
        )
        .await;
    assert_eq!(changed["result"]["isError"], false);
    assert!(!changed.to_string().contains("globex"));
    assert!(!changed.to_string().contains("fixture-"));
    assert_eq!(tool_payload(&changed)["headers"][0]["value"], "[redacted]");
    let cleared = gateway
        .call(
            &writer.plaintext,
            "update_route",
            serde_json::json!({"id":route_id, "rewrite":{"headers":[], "param_defaults":[]}}),
        )
        .await;
    assert_eq!(cleared["result"]["isError"], false);
    assert!(!cleared.to_string().contains("globex"));
    let audit = gateway.store.mcp_audit(20).await.unwrap();
    assert!(audit.iter().all(|row| !row.args_summary.contains("globex")));
    let rejected = gateway
        .call(
            &writer.plaintext,
            "update_route",
            serde_json::json!({"id": route_id, "is_default": false, "rewrite": {"headers": [{"name": "cookie", "value": "1"}]}}),
        )
        .await;
    assert_eq!(rejected["result"]["isError"], true, "{rejected:?}");
    let route = gateway.store.route_by_id(route_id).await.unwrap().unwrap();
    assert!(route.is_default);
    assert!(route.rewrite.headers.is_empty());
    assert_eq!(route.rewrite.prompt_replace.len(), 1);

    // Settings: a mixed batch is validated whole, then written together.
    let settings = gateway
        .call(
            &writer.plaintext,
            "set_settings",
            serde_json::json!({"max_attempts": 0, "log_bodies": true, "body_retention_days": 30, "stats_retention_days": 90}),
        )
        .await;
    assert_eq!(settings["result"]["isError"], false, "{settings:?}");
    assert_eq!(
        tool_payload(&settings)["updated"],
        serde_json::json!([
            "body_retention_days",
            "log_bodies",
            "max_attempts",
            "stats_retention_days"
        ])
    );
    let stored = gateway.store.settings().await.unwrap();
    assert_eq!(stored["max_attempts"], 0);
    assert_eq!(stored["log_bodies"], true);
    assert_eq!(stored["stats_retention_days"], 90);
    // A stats-retention save applies immediately, like a console save: an
    // aged rolled hour is trimmed by the sweep the save spawns.
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!(
            "sqlite://{}",
            gateway._directory.path().join("mcp-http.db").display()
        ))
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO requests (id, protocol, model, status, created_at) VALUES ('mcp-old', 'openai', 'm', 'success', ?)",
    )
    .bind((chrono::Utc::now() - chrono::Duration::days(3)).to_rfc3339())
    .execute(&pool)
    .await
    .unwrap();
    while gateway.store.maintain_usage_rollup_step().await.unwrap() {}
    let rolled: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM usage_hourly")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(rolled > 0, "the aged hour is rolled before the save");
    let saved = gateway
        .call(
            &writer.plaintext,
            "set_settings",
            serde_json::json!({"stats_retention_days": 1}),
        )
        .await;
    assert_eq!(saved["result"]["isError"], false, "{saved:?}");
    let floor = (chrono::Utc::now() - chrono::Duration::days(1))
        .format("%Y-%m-%dT%H:00:00Z")
        .to_string();
    let mut trimmed = false;
    for _ in 0..200 {
        let below: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM usage_hourly WHERE hour < ?")
            .bind(&floor)
            .fetch_one(&pool)
            .await
            .unwrap();
        if below == 0 {
            trimmed = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(trimmed, "the spawned sweep trimmed the aged statistics");
    for (args, needle) in [
        (serde_json::json!({"max_attempts": 65}), "max_attempts"),
        (
            serde_json::json!({"log_bodies": "yes"}),
            "log_bodies must be a boolean",
        ),
        (
            serde_json::json!({"sing_box_path": "/tmp/sing-box"}),
            "cannot be changed through MCP",
        ),
        (
            serde_json::json!({"mcp_server_enabled": false}),
            "cannot be changed through MCP",
        ),
        (
            serde_json::json!({"model_normalize_router_prefixes": []}),
            "set_normalize_rules",
        ),
        (
            serde_json::json!({"not_a_setting": 1}),
            "unsupported workspace setting",
        ),
        (
            serde_json::json!({"stats_retention_days": 3651}),
            "stats_retention_days must be an integer between 0 and 3650",
        ),
        (
            serde_json::json!({"stats_retention_days": "90"}),
            "stats_retention_days must be an integer",
        ),
        (serde_json::json!({}), "pass at least one setting"),
    ] {
        let rejected = gateway
            .call(&writer.plaintext, "set_settings", args.clone())
            .await;
        assert_eq!(rejected["result"]["isError"], true, "{args:?}");
        let error = tool_payload(&rejected)["error"].to_string();
        assert!(error.contains(needle), "{args:?} -> {error}");
    }
    let stored = gateway.store.settings().await.unwrap();
    assert_eq!(stored["max_attempts"], 0);
    assert!(!stored.contains_key("sing_box_path"));

    // Privacy protection: a valid batch is written whole; an unknown action
    // or category, a bad CIDR or a broken regex is rejected before any write.
    let privacy = gateway
        .call(
            &writer.plaintext,
            "set_settings",
            serde_json::json!({
                "privacy_enabled": true,
                "privacy_action": "block",
                "privacy_kinds": ["email", "cn_mobile"],
                "privacy_allowlist": ["example.com", "10.0.0.0/8"],
                "privacy_custom_rules": [{"kind": "account", "pattern": r"(?i)ticket\s*#(?P<value>\d{6,})"}]
            }),
        )
        .await;
    assert_eq!(privacy["result"]["isError"], false, "{privacy:?}");
    for (args, needle) in [
        (
            serde_json::json!({"privacy_action": "delete"}),
            "one of the listed values",
        ),
        (
            serde_json::json!({"privacy_kinds": ["passport"]}),
            "unknown category",
        ),
        (
            serde_json::json!({"privacy_allowlist": ["10.0.0.0/99"]}),
            "invalid CIDR",
        ),
        (
            serde_json::json!({"privacy_custom_rules": [{"kind": "account", "pattern": "("}]}),
            "valid regex patterns",
        ),
    ] {
        let rejected = gateway
            .call(&writer.plaintext, "set_settings", args.clone())
            .await;
        assert_eq!(rejected["result"]["isError"], true, "{args:?}");
        let error = tool_payload(&rejected)["error"].to_string();
        assert!(error.contains(needle), "{args:?} -> {error}");
    }
    let stored = gateway.store.settings().await.unwrap();
    assert_eq!(stored["privacy_action"], "block");
    assert_eq!(
        stored["privacy_kinds"],
        serde_json::json!(["email", "cn_mobile"])
    );

    // Channel groups: built-ins are closed, references block deletion.
    let group = gateway
        .call(
            &writer.plaintext,
            "upsert_channel_group",
            serde_json::json!({"id": "budget", "name": "Budget", "description": "cheap channels"}),
        )
        .await;
    assert_eq!(tool_payload(&group)["description"], "cheap channels");
    let renamed = gateway
        .call(
            &writer.plaintext,
            "upsert_channel_group",
            serde_json::json!({"id": "budget", "name": "Budget channels"}),
        )
        .await;
    assert_eq!(tool_payload(&renamed)["name"], "Budget channels");
    assert_eq!(tool_payload(&renamed)["description"], "cheap channels");
    let rejected = gateway
        .call(
            &writer.plaintext,
            "upsert_channel_group",
            serde_json::json!({"id": "official", "name": "Renamed"}),
        )
        .await;
    assert_eq!(rejected["result"]["isError"], true);
    gateway
        .call(
            &writer.plaintext,
            "update_provider",
            serde_json::json!({"id": id, "group_id": "budget"}),
        )
        .await;
    assert_eq!(gateway.store.provider(id).await.unwrap().group_id, "budget");
    let referenced = gateway
        .call(
            &writer.plaintext,
            "delete_channel_group",
            serde_json::json!({"id": "budget"}),
        )
        .await;
    assert!(
        tool_payload(&referenced)["error"]
            .as_str()
            .unwrap()
            .contains("referenced by a provider"),
        "{referenced:?}"
    );
    gateway
        .call(
            &writer.plaintext,
            "update_provider",
            serde_json::json!({"id": id, "group_id": "official"}),
        )
        .await;
    let deleted = gateway
        .call(
            &writer.plaintext,
            "delete_channel_group",
            serde_json::json!({"id": "budget"}),
        )
        .await;
    assert_eq!(tool_payload(&deleted)["deleted"], "budget");
    assert!(
        gateway
            .store
            .channel_groups()
            .await
            .unwrap()
            .iter()
            .all(|group| group.id != "budget")
    );

    // Model groups: full replacement on update, the built-in group is closed.
    let group = gateway
        .call(
            &writer.plaintext,
            "create_model_group",
            serde_json::json!({"name": "cheap", "description": "cheap set", "members": ["a", "b"]}),
        )
        .await;
    let group_id = tool_payload(&group)["id"].as_i64().unwrap();
    let updated = gateway
        .call(
            &writer.plaintext,
            "update_model_group",
            serde_json::json!({"id": group_id, "name": "cheap models", "members": ["a"]}),
        )
        .await;
    assert_eq!(tool_payload(&updated)["members"], serde_json::json!(["a"]));
    assert_eq!(tool_payload(&updated)["description"], "cheap set");
    let rejected = gateway
        .call(
            &writer.plaintext,
            "update_model_group",
            serde_json::json!({"id": -1, "name": "all", "members": []}),
        )
        .await;
    assert_eq!(rejected["result"]["isError"], true);
    let deleted = gateway
        .call(
            &writer.plaintext,
            "delete_model_group",
            serde_json::json!({"id": group_id}),
        )
        .await;
    assert_eq!(tool_payload(&deleted)["deleted"], group_id);
    let rejected = gateway
        .call(
            &writer.plaintext,
            "delete_model_group",
            serde_json::json!({"id": group_id}),
        )
        .await;
    assert_eq!(rejected["result"]["isError"], true);

    // The new reads answer the console shapes.
    let live = gateway
        .call(
            &writer.plaintext,
            "list_live_requests",
            serde_json::json!({}),
        )
        .await;
    assert_eq!(tool_payload(&live)["requests"], serde_json::json!([]));
    let history = gateway
        .call(
            &writer.plaintext,
            "get_provider_monitor_history",
            serde_json::json!({"limit": 5}),
        )
        .await;
    assert_eq!(
        tool_payload(&history)["checks"],
        serde_json::json!([]),
        "a monitor that has never run reported a check"
    );
    let rejected = gateway
        .call(
            &writer.plaintext,
            "get_provider_monitor_history",
            serde_json::json!({"limit": 0}),
        )
        .await;
    assert_eq!(rejected["result"]["isError"], true);

    // Every call above was audited under the calling key.
    let audit = gateway.store.mcp_audit(200).await.unwrap();
    assert!(audit.iter().all(|row| row.key_name == "writer"));
    for tool in [
        "set_settings",
        "upsert_channel_group",
        "create_model_group",
        "delete_model_group",
        "list_live_requests",
    ] {
        assert!(
            audit.iter().any(|row| row.tool == tool && row.ok),
            "{tool} was not audited"
        );
    }
}

#[tokio::test]
async fn mcp_group_renames_keep_concurrent_descriptions_unless_explicitly_cleared() {
    use serde_json::json;
    let mut gateway = McpGateway::start().await;
    let writer = gateway
        .store
        .create_client_key_with_mcp(key_input("writer"), Some(true), Some(true))
        .await
        .unwrap();
    gateway.handshake(&writer.plaintext).await;
    let created = gateway
        .call(
            &writer.plaintext,
            "upsert_channel_group",
            json!({"id":"budget", "name":"Budget"}),
        )
        .await;
    assert_eq!(tool_payload(&created)["description"], "");
    let model = gateway
        .store
        .create_model_group("Models", "old", &[])
        .await
        .unwrap();
    let db = sqlx::SqlitePool::connect(&format!(
        "sqlite://{}",
        gateway._directory.path().join("mcp-http.db").display()
    ))
    .await
    .unwrap();
    let mut saved = Vec::new();
    for (tool, mut args, edit, read) in [
        (
            "upsert_channel_group",
            json!({"id":"budget", "name":"Renamed"}),
            sqlx::query("UPDATE channel_groups SET description = 'latest' WHERE id = ?")
                .bind("budget"),
            "SELECT description FROM channel_groups WHERE name = 'Renamed'",
        ),
        (
            "update_model_group",
            json!({"id":model.id, "name":"Renamed", "members":["m"]}),
            sqlx::query("UPDATE model_groups SET description = 'latest' WHERE id = ?")
                .bind(model.id),
            "SELECT description FROM model_groups WHERE name = 'Renamed'",
        ),
    ] {
        // WAL readers still see the old description while the other writer
        // holds the reservation. The rename must use the value at write time.
        let mut tx = db.begin().await.unwrap();
        assert_eq!(edit.execute(&mut *tx).await.unwrap().rows_affected(), 1);
        let rename = gateway.call(&writer.plaintext, tool, args.clone());
        tokio::pin!(rename);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(250), &mut rename)
                .await
                .is_err()
        );
        tx.commit().await.unwrap();
        let renamed = tool_payload(&rename.await);
        assert_eq!(renamed["name"], "Renamed");
        let stored: String = sqlx::query_scalar(read).fetch_one(&db).await.unwrap();
        assert_eq!(renamed["description"], stored);
        saved.push(stored);

        args["description"] = json!("");
        let cleared = gateway.call(&writer.plaintext, tool, args).await;
        assert_eq!(tool_payload(&cleared)["description"], "");
        let stored: String = sqlx::query_scalar(read).fetch_one(&db).await.unwrap();
        assert_eq!(stored, "");
    }
    assert_eq!(saved, ["latest", "latest"]);
}

#[tokio::test]
async fn mcp_update_provider_rolls_back_on_late_storage_errors() {
    use serde_json::json;
    let mut gateway = McpGateway::start().await;
    let writer = gateway
        .store
        .create_client_key_with_mcp(key_input("writer"), Some(true), Some(true))
        .await
        .unwrap();
    gateway.handshake(&writer.plaintext).await;
    let created = gateway
        .call(
            &writer.plaintext,
            "create_provider",
            json!({"name":"original", "protocol":"openai", "endpoint":"http://127.0.0.1:9", "models":["m"]}),
        )
        .await;
    let id = tool_payload(&created)["id"].as_i64().unwrap();
    let route = gateway
        .call(
            &writer.plaintext,
            "create_route",
            json!({"slug":"original", "candidates":[[id,"m"]]}),
        )
        .await;
    let route_id = tool_payload(&route)["id"].as_i64().unwrap();
    let db = sqlx::SqlitePool::connect(&format!(
        "sqlite://{}",
        gateway._directory.path().join("mcp-http.db").display()
    ))
    .await
    .unwrap();
    let version = gateway.store.config_version().await.unwrap();
    let mut events = gateway.events.subscribe();
    let before = gateway.snapshots.get();
    let edit = json!({
        "id":id, "name":"renamed", "models":["n"], "endpoint":"http://127.0.0.1:9/v1",
        "rewrite":{"param_defaults":[{"field":"temperature", "value":0.2}]},
        "monitor":{"enabled":true}, "auto_sync_models":true
    });
    // Abort a real statement after the provider row, endpoint and route
    // pruning have run; the last failure must also undo the monitor write.
    // A different pooled connection may still have the first name cached.
    for table in ["provider_monitor", "provider_model_sync"] {
        let trigger = format!("reject_edit_{table}");
        sqlx::query(&format!("CREATE TRIGGER {trigger} BEFORE INSERT ON {table} BEGIN SELECT RAISE(ABORT, 'edit blocked'); END"))
            .execute(&db).await.unwrap();
        let rejected = gateway
            .call(&writer.plaintext, "update_provider", edit.clone())
            .await;
        assert_eq!(rejected["result"]["isError"], true);
        assert!(
            tool_payload(&rejected)["error"]
                .as_str()
                .unwrap()
                .contains("edit blocked")
        );
        let stored = gateway.store.provider(id).await.unwrap();
        assert_eq!(stored.name, "original");
        assert_eq!(stored.models, ["m"]);
        assert_eq!(stored.endpoint, "http://127.0.0.1:9");
        assert_eq!(
            gateway.store.provider_endpoints(id).await.unwrap()[0].endpoint,
            stored.endpoint
        );
        let route = gateway.store.route_by_id(route_id).await.unwrap().unwrap();
        assert_eq!(route.candidates, [(id, "m".to_string())]);
        assert!(stored.rewrite.param_defaults.is_empty());
        assert!(!gateway.store.provider_monitor(id).await.unwrap().enabled);
        assert!(!gateway.store.provider_model_sync_state(id).await.unwrap().0);
        assert_eq!(gateway.store.config_version().await.unwrap(), version);
        assert!(events.is_empty());
        assert!(std::sync::Arc::ptr_eq(&before, &gateway.snapshots.get()));
        sqlx::query(&format!("DROP TRIGGER {trigger}"))
            .execute(&db)
            .await
            .unwrap();
    }

    let committed = gateway
        .call(&writer.plaintext, "update_provider", edit)
        .await;
    assert_eq!(committed["result"]["isError"], false);
    assert_eq!(tool_payload(&committed)["name"], "renamed");
    let stored = gateway.store.provider(id).await.unwrap();
    assert_eq!(stored.name, "renamed");
    assert_eq!(stored.models, ["n"]);
    assert_eq!(stored.endpoint, "http://127.0.0.1:9/v1");
    assert_eq!(
        gateway.store.provider_endpoints(id).await.unwrap()[0].endpoint,
        stored.endpoint
    );
    assert!(gateway.store.route_by_id(route_id).await.unwrap().is_none());
    assert_eq!(stored.rewrite.param_defaults[0].value, json!(0.2));
    assert!(gateway.store.provider_monitor(id).await.unwrap().enabled);
    assert!(gateway.store.provider_model_sync_state(id).await.unwrap().0);
    assert_eq!(gateway.store.config_version().await.unwrap(), version + 1);
    assert_eq!(events.try_recv().unwrap(), ["providers", "routes"]);
    assert!(events.is_empty());
    let after = gateway.snapshots.get();
    assert_eq!(after.providers[0].name, "renamed");
    assert!(after.provider_monitors[&id].enabled);
    assert!(after.routes.is_empty());
}

#[tokio::test]
async fn mcp_write_reports_snapshot_failure_without_losing_persistence_or_events() {
    let mut gateway = McpGateway::start().await;
    let writer = gateway
        .store
        .create_client_key_with_mcp(key_input("writer"), Some(true), Some(true))
        .await
        .unwrap();
    gateway.handshake(&writer.plaintext).await;
    let created = gateway
        .call(
            &writer.plaintext,
            "create_provider",
            serde_json::json!({
                "name":"snapshot", "protocol":"openai",
                "endpoint":"http://127.0.0.1:9/v1", "models":["m"]
            }),
        )
        .await;
    let provider_id = tool_payload(&created)["id"].as_i64().unwrap();
    let seeded = gateway
        .call(
            &writer.plaintext,
            "create_route",
            serde_json::json!({"slug":"seed","candidates":[[provider_id,"m"]]}),
        )
        .await;
    let route_id = tool_payload(&seeded)["id"].as_i64().unwrap();
    // A key whose model scope already covers the existing route is exactly the
    // population create_route auto-grants, so its keys event must survive.
    gateway
        .store
        .create_client_key(UpsertClientKey {
            name: "auto-granted".into(),
            models: vec!["seed".into()],
            token_limit: 0,
            max_amount_micros: 0,
            rpm: 0,
            tpm: 0,
            expires_at: None,
            secret: None,
        })
        .await
        .unwrap();
    // Fail only the snapshot rebuild: the snapshot reads model_metadata, which
    // neither authentication nor route/key writes touch. The real HTTP calls
    // still authorize and commit; the failure appears only after the write.
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!(
            "sqlite://{}",
            gateway._directory.path().join("mcp-http.db").display()
        ))
        .await
        .unwrap();
    sqlx::query("DROP TABLE model_metadata")
        .execute(&pool)
        .await
        .unwrap();
    let mut events = gateway.events.subscribe();

    let version = gateway.store.config_version().await.unwrap();
    // set_route_enabled commits, then reports the snapshot failure as a tool
    // error and still announces the persisted routes change.
    let failed = gateway
        .call(
            &writer.plaintext,
            "set_route_enabled",
            serde_json::json!({"id":route_id,"enabled":false}),
        )
        .await;
    assert_eq!(failed["result"]["isError"], true, "{failed:?}");
    assert_eq!(gateway.store.config_version().await.unwrap(), version + 1);
    let failed_payload = tool_payload(&failed);
    let message = failed_payload["error"].as_str().unwrap();
    assert!(
        message.starts_with("configuration saved; runtime snapshot refresh failed"),
        "snapshot failure was not reported explicitly: {message}"
    );
    assert!(
        !message.contains("model_metadata") && !message.contains("no such table"),
        "the snapshot error leaked store details: {message}"
    );
    assert!(
        !gateway
            .store
            .route_by_id(route_id)
            .await
            .unwrap()
            .unwrap()
            .enabled,
        "the rejected call did not keep its committed write"
    );
    let announced = tokio::time::timeout(std::time::Duration::from_secs(2), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        announced.contains(&"routes"),
        "routes event was lost: {announced:?}"
    );
    // Re-enable directly: the auto-grant candidates are the enabled routes.
    gateway
        .store
        .set_route_enabled(route_id, true)
        .await
        .unwrap();

    // create_route must retain the keys event even though publish fails after
    // the auto-grant already committed.
    let failed = gateway
        .call(
            &writer.plaintext,
            "create_route",
            serde_json::json!({"slug":"fresh","candidates":[[provider_id,"m"]]}),
        )
        .await;
    assert_eq!(failed["result"]["isError"], true, "{failed:?}");
    assert!(
        gateway
            .store
            .routes()
            .await
            .unwrap()
            .iter()
            .any(|route| route.slug == "fresh"),
        "the committed route was rolled back by a snapshot failure"
    );
    let auto = gateway.store.client_keys().await.unwrap();
    assert!(
        auto.iter()
            .find(|key| key.name == "auto-granted")
            .unwrap()
            .models
            .contains(&"fresh".to_string()),
        "auto-grant did not commit before the snapshot refresh"
    );
    let mut saw_keys = false;
    let mut saw_routes = false;
    loop {
        let Ok(Ok(domains)) =
            tokio::time::timeout(std::time::Duration::from_millis(400), events.recv()).await
        else {
            break;
        };
        saw_keys |= domains.contains(&"keys");
        saw_routes |= domains.contains(&"routes");
        if saw_keys && saw_routes {
            break;
        }
    }
    assert!(
        saw_keys,
        "create_route lost the keys event when the snapshot refresh failed"
    );
    assert!(
        saw_routes,
        "create_route lost the routes event when the snapshot refresh failed"
    );
    pool.close().await;
}

#[tokio::test]
async fn mcp_channel_errors_find_recovered_attempts_and_drill_into_retained_logs() {
    use sepia_gateway::{NewProvider, ProviderProtocol, observability::NewAttempt};
    use serde_json::json;

    let mut gateway = McpGateway::start().await;
    let reader = gateway
        .store
        .create_client_key_with_mcp(key_input("reader"), Some(true), None)
        .await
        .unwrap();
    let token = &reader.plaintext;
    gateway.handshake(token).await;
    let store = &gateway.store;
    let mut providers = Vec::new();
    for name in ["first", "fallback"] {
        let provider = store
            .create_provider_without_keys(NewProvider {
                name: name.into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: "http://127.0.0.1:9/v1".into(),
                models: vec!["upstream".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            })
            .await
            .unwrap();
        providers.push(provider.id);
    }
    let recovered = store
        .begin_request(reader.id, ProviderProtocol::OpenAI, "public-model")
        .await
        .unwrap();
    store
        .set_request_route(&recovered, "route-a")
        .await
        .unwrap();
    let failed = store
        .begin_request(reader.id, ProviderProtocol::OpenAI, "other")
        .await
        .unwrap();
    let overload = "upstream HTTP 429 Too Many Requests (chat)\nSlow down";
    for (request_id, provider_id, status, error) in [
        (&recovered, Some(providers[0]), "retry", Some(overload)),
        (&recovered, Some(providers[1]), "success", None),
        (
            &failed,
            Some(providers[1]),
            "retry",
            Some("upstream timed out"),
        ),
        (
            &failed,
            Some(providers[0]),
            "failed",
            Some("upstream HTTP 529 <unknown status code> (responses)\nHTTP 429 in message"),
        ),
        (&failed, None, "failed", Some("attempt budget exhausted")),
    ] {
        store
            .record_attempt(NewAttempt {
                request_id,
                provider_id,
                provider_key_id: None,
                model: "upstream",
                protocol: None,
                status,
                error,
                input_tokens: 0,
                output_tokens: 0,
                latency_ms: 37,
                bytes_to_upstream: 0,
                bytes_from_upstream: 0,
            })
            .await
            .unwrap();
    }
    store
        .finish_request_with_cost(&recovered, "success", 10, 5, Some(25), 74, 0, 0)
        .await
        .unwrap();
    store
        .finish_request_with_cost(&failed, "failed", 0, 0, None, 74, 0, 0)
        .await
        .unwrap();
    store
        .save_request_body(&recovered, "private prompt")
        .await
        .unwrap();
    store
        .save_response_body(&recovered, "private reply")
        .await
        .unwrap();
    for _ in 0..200 {
        store
            .begin_request(reader.id, ProviderProtocol::OpenAI, "newer")
            .await
            .unwrap();
    }
    assert!(
        store
            .requests()
            .await
            .unwrap()
            .iter()
            .all(|row| row.id != recovered)
    );

    let first = gateway
        .call(token, "list_channel_errors", json!({"limit": 2}))
        .await;
    let first = tool_payload(&first);
    assert_eq!(first["errors"].as_array().unwrap().len(), 2);
    assert_eq!(first["errors"][0]["http_status"], 529);
    assert_eq!(first["errors"][0]["request_status"], "failed");
    assert_eq!(first["errors"][1]["http_status"], serde_json::Value::Null);
    assert_eq!(first["errors"][1]["error"], "upstream timed out");
    assert_eq!(first["next_before_id"], first["errors"][1]["attempt_id"]);
    let older = gateway
        .call(
            token,
            "list_channel_errors",
            json!({"before_id":first["next_before_id"],"limit":2}),
        )
        .await;
    let older = tool_payload(&older);
    assert_eq!(older["errors"].as_array().unwrap().len(), 1);
    assert!(older["next_before_id"].is_null());
    let row = &older["errors"][0];
    assert_eq!(row["request_id"], recovered);
    assert_eq!(row["requested_model"], "public-model");
    assert_eq!(row["model"], "upstream");
    assert_eq!(row["route"], "route-a");
    assert_eq!(row["provider"], "first");
    assert_eq!(row["provider_id"], providers[0]);
    assert_eq!(row["status"], "retry");
    assert_eq!(row["request_status"], "success");
    assert_eq!(row["http_status"], 429);
    assert_eq!(row["error"], overload);
    assert_eq!(row["has_body"], true);
    assert!(!older.to_string().contains("private"));
    let filtered = gateway.call(token, "list_channel_errors", json!({
        "provider_id": providers[0], "provider": "first", "model": "upstream", "http_status": 429, "limit": 1
    })).await;
    assert_eq!(tool_payload(&filtered), older);
    for filter in [
        json!({"provider": "fallback", "http_status": 429}),
        json!({"provider_id": providers[1], "http_status": 429}),
        json!({"model": "public-model"}),
    ] {
        let result = gateway.call(token, "list_channel_errors", filter).await;
        assert_eq!(tool_payload(&result)["errors"], json!([]));
    }
    for invalid in [
        json!({"provider": " "}),
        json!({"provider_id": 0}),
        json!({"model": 9}),
        json!({"http_status": "429"}),
        json!({"http_status": 600}),
        json!({"before_id": -1}),
        json!({"limit": 101}),
    ] {
        let result = gateway.call(token, "list_channel_errors", invalid).await;
        assert_eq!(result["result"]["isError"], true);
    }
    let chain = gateway
        .call(
            token,
            "get_request_attempts",
            json!({"request_id":recovered}),
        )
        .await;
    let chain = tool_payload(&chain);
    assert!(chain.get("bodies").is_none() && chain.get("request").is_none());
    let full = gateway
        .call(
            token,
            "get_request_attempts",
            json!({"request_id":recovered,"include_full_log":true}),
        )
        .await;
    let full = tool_payload(&full);
    assert_eq!(full["attempts"], chain["attempts"]);
    assert_eq!(full["attempts"][0]["error"], overload);
    assert_eq!(full["attempts"][1]["status"], "success");
    assert_eq!(full["request"]["provider"], "fallback");
    assert_eq!(full["request"]["errors"], json!([]));
    assert_eq!(full["bodies"]["request_body"], "private prompt");
    assert_eq!(full["bodies"]["response_body"], "private reply");
    let unlogged = gateway
        .call(
            token,
            "get_request_attempts",
            json!({"request_id":failed,"include_full_log":true}),
        )
        .await;
    let unlogged = tool_payload(&unlogged);
    assert_eq!(unlogged["request"]["status"], "failed");
    assert_eq!(unlogged["attempts"][2]["error"], "attempt budget exhausted");
    assert_eq!(unlogged.get("bodies"), Some(&serde_json::Value::Null));
    let invalid = gateway
        .call(
            token,
            "get_request_attempts",
            json!({"request_id":recovered,"include_full_log":"true"}),
        )
        .await;
    assert_eq!(invalid["result"]["isError"], true);
    let audit = store.mcp_audit(50).await.unwrap();
    assert!(
        audit
            .iter()
            .any(|row| row.tool == "list_channel_errors" && row.ok && !row.write)
    );
    assert!(
        audit
            .iter()
            .all(|row| !row.args_summary.contains("private"))
    );
}

#[tokio::test]
async fn mcp_all_time_reads_share_the_console_cache_and_keep_unrolled_hours() {
    use chrono::{Duration, DurationRound, Utc};
    use serde_json::{Value, json};

    let mut gateway = McpGateway::start_with(None, Default::default()).await;
    let store = gateway.store.clone();
    let reader = store
        .create_client_key_with_mcp(key_input("reader"), Some(true), None)
        .await
        .unwrap();
    let other = store.create_client_key(key_input("other")).await.unwrap();
    gateway.handshake(&reader.plaintext).await;
    store
        .create_user(
            "viewer",
            "viewer-test-pass",
            sepia_gateway::store::UserRole::Viewer,
        )
        .await
        .unwrap();
    let cookie = format!(
        "sepia_session={}",
        store.login_token("viewer").await.unwrap()
    );
    let console = async |path: &str| {
        gateway
            .client
            .get(format!("http://{}/api/v1/{path}", gateway.address))
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    };
    let call = async |tool: &str, args: Value| {
        let response = gateway.call(&reader.plaintext, tool, args).await;
        assert_eq!(response["result"]["isError"], false, "{tool}");
        tool_payload(&response)
    };
    let db = sqlx::SqlitePool::connect(&format!(
        "sqlite://{}",
        gateway._directory.path().join("mcp-http.db").display()
    ))
    .await
    .unwrap();
    let hour = Utc::now().duration_trunc(Duration::hours(1)).unwrap();
    let seed = async |id: &str, key: i64, at: chrono::DateTime<Utc>| {
        sqlx::query("INSERT INTO requests (id, client_key_id, protocol, model, route, status, created_at) VALUES (?, ?, 'openai', 'demo', 'demo', 'success', ?)")
            .bind(id)
            .bind(key)
            .bind(at.to_rfc3339())
            .execute(&db)
            .await
            .unwrap();
    };
    seed("history", other.id, hour - Duration::hours(48)).await;
    seed("closed", other.id, hour - Duration::hours(1)).await;
    seed("current", reader.id, hour).await;
    assert!(store.maintain_usage_rollup_step().await.unwrap());
    let rolled: i64 =
        sqlx::query_scalar("SELECT SUM(requests) FROM usage_hourly WHERE dimension = 'total'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(rolled, 1);

    // Warm usage and series from MCP, analytics from the console. Each must
    // count the unrolled history and open hour as well as the rolled hour.
    let all = json!({"period":"all"});
    let usage = call("get_usage", all.clone()).await;
    let series = call("get_usage_series", all.clone()).await;
    let analytics = console("analytics?period=all").await;
    let series_count = |value: &Value| {
        value["series"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["requests"].as_i64().unwrap())
            .sum::<i64>()
    };
    assert_eq!(usage["totals"]["requests"], 3);
    assert_eq!(series_count(&series), 3);
    assert_eq!(analytics["requests"], 3);
    // Cache warm-up may have crossed an hour boundary and rolled the old hour.
    seed("new", reader.id, Utc::now()).await;
    let counts = async |args: Value| {
        let usage = call("get_usage", args.clone()).await;
        let series = call("get_usage_series", args.clone()).await;
        let analytics = call("get_analytics", args).await;
        [
            usage["totals"]["requests"].as_i64().unwrap(),
            series_count(&series),
            analytics["requests"].as_i64().unwrap(),
        ]
    };
    assert_eq!(counts(all).await, [3; 3]);
    assert_eq!(console("usage?period=all&group_by=route").await, usage);
    assert_eq!(console("usage/series?period=all").await, series);
    assert_eq!(counts(json!({"period":"7 days"})).await, [4; 3]);
    let scoped = json!({"period":"all", "key_id":other.id});
    assert_eq!(counts(scoped.clone()).await, [2; 3]);
    let grouped = call("get_usage", json!({"period":"all", "group_by":"key"})).await;
    assert_eq!(grouped["totals"]["requests"], 4);
    assert_eq!(grouped["group_by"], "key");
    for id in [other.id, reader.id] {
        assert!(
            grouped["groups"]
                .as_array()
                .unwrap()
                .iter()
                .any(|group| { group["client_key_id"] == id && group["requests"] == 2 })
        );
    }
    let routes = call(
        "get_usage_series",
        json!({"period":"all", "group_by":"route"}),
    )
    .await;
    assert_eq!(series_count(&routes), 4);
    assert_eq!(routes["group_by"], "route");
    for tool in ["get_usage", "get_usage_series"] {
        let response = gateway
            .call(
                &reader.plaintext,
                tool,
                json!({"period":"all", "group_by":"invalid"}),
            )
            .await;
        assert_eq!(response["result"]["isError"], true, "{tool}");
    }

    // Neither the cached unscoped result nor a cached key filter bypasses validation.
    store.delete_client_key(other.id).await.unwrap();
    for tool in ["get_usage", "get_usage_series", "get_analytics"] {
        for args in [
            scoped.clone(),
            json!({"period":"all", "from":"2025-01-01T00:00:00Z"}),
            json!({"period":"all", "to":"2025-01-02T00:00:00Z"}),
            json!({"period":"all", "key_id":"bad"}),
        ] {
            let response = gateway.call(&reader.plaintext, tool, args).await;
            assert_eq!(response["result"]["isError"], true, "{tool}");
        }
    }
}

#[tokio::test]
async fn mcp_all_time_analytics_selects_and_validates_sections() {
    use serde_json::json;

    let mut gateway = McpGateway::start_with(None, Default::default()).await;
    let reader = gateway
        .store
        .create_client_key_with_mcp(key_input("reader"), Some(true), None)
        .await
        .unwrap();
    gateway.handshake(&reader.plaintext).await;
    let read = |args| gateway.call(&reader.plaintext, "get_analytics", args);
    let full = tool_payload(&read(json!({"period":"all"})).await);
    assert!(full["series"].is_array());
    let lean = tool_payload(&read(json!({"period":"all", "fields":"totals,coverage"})).await);
    assert_eq!(lean["requests"], 0);
    assert!(lean["coverage"].is_object());
    assert!(lean.get("series").is_none());
    for fields in [
        json!("totals,unknown"),
        json!(""),
        json!("totals,"),
        json!(["series"]),
    ] {
        let bad = read(json!({"period":"all", "fields":fields})).await;
        assert_eq!(bad["result"]["isError"], true);
    }
    let request = gateway
        .store
        .begin_request(reader.id, sepia_gateway::ProviderProtocol::OpenAI, "demo")
        .await
        .unwrap();
    gateway
        .store
        .finish_request(&request, "success", 1, 1, 10)
        .await
        .unwrap();
    let reordered = read(json!({"period":"all", "fields":"coverage, totals,totals"})).await;
    assert_eq!(tool_payload(&reordered), lean);
    let totals = read(json!({"period":"all", "fields":"totals"})).await;
    assert_eq!(tool_payload(&totals)["requests"], 1);
    assert!(tool_payload(&totals).get("coverage").is_none());
    let recent = read(json!({"period":"7 days", "fields":"totals,coverage"})).await;
    assert_eq!(tool_payload(&recent)["requests"], 1);
    assert!(tool_payload(&recent).get("series").is_none());

    // A warm cache is not an authorization: the next request must still pass the grant check.
    gateway
        .store
        .set_client_key_mcp(reader.id, Some(false), None)
        .await
        .unwrap();
    let (status, _) = gateway
        .post(
            &reader.plaintext,
            json!({
                "jsonrpc":"2.0", "id":10, "method":"tools/call",
                "params":{"name":"get_analytics", "arguments":{"period":"all"}}
            }),
        )
        .await;
    assert_eq!(status, 403);
}

#[tokio::test]
async fn mcp_read_tools_expose_the_console_surfaces() {
    let mut gateway = McpGateway::start().await;
    let reader = gateway
        .store
        .create_client_key_with_mcp(key_input("reader"), Some(true), None)
        .await
        .unwrap();
    gateway.handshake(&reader.plaintext).await;

    // One provider + route + priced model, mirroring the console's Plaza row.
    let provider = gateway
        .store
        .create_provider_without_keys(sepia_gateway::NewProvider {
            name: "relay".into(),
            protocol: sepia_gateway::ProviderProtocol::OpenAI,
            endpoint: "http://127.0.0.1:9/v1".into(),
            models: vec!["m".into()],
            plugin_id: None,
            mode: "single".into(),
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    gateway
        .store
        .set_model_price(provider.id, "m", 1000, 2000, 0, 0)
        .await
        .unwrap();
    let route = gateway
        .store
        .create_route(sepia_gateway::NewRoute {
            slug: "demo".into(),
            name: "Demo".into(),
            description: String::new(),
            patterns: vec!["demo".into()],
            provider_id: provider.id,
            model: "m".into(),
            is_default: false,
            list_members: false,
            candidates: vec![(provider.id, "m".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();

    // One finished request with an attempt chain and recorded bodies.
    let request_id = gateway
        .store
        .begin_request(reader.id, sepia_gateway::ProviderProtocol::OpenAI, "demo")
        .await
        .unwrap();
    gateway
        .store
        .record_attempt(sepia_gateway::observability::NewAttempt {
            request_id: &request_id,
            provider_id: Some(provider.id),
            provider_key_id: None,
            model: "m",
            protocol: None,
            status: "success",
            error: None,
            input_tokens: 10,
            output_tokens: 5,
            latency_ms: 42,
            bytes_to_upstream: 0,
            bytes_from_upstream: 0,
        })
        .await
        .unwrap();
    gateway
        .store
        .set_request_route(&request_id, "demo")
        .await
        .unwrap();
    gateway
        .store
        .finish_request_with_cost(&request_id, "success", 10, 5, Some(25), 42, 0, 0)
        .await
        .unwrap();
    gateway
        .store
        .save_request_body(&request_id, "{\"prompt\":\"hi\"}")
        .await
        .unwrap();
    gateway
        .store
        .save_response_body(&request_id, "{\"reply\":\"hello\"}")
        .await
        .unwrap();

    // Analytics: totals, comparison window echo, per-route performance.
    let analytics = gateway
        .call(
            &reader.plaintext,
            "get_analytics",
            serde_json::json!({"period": "today", "key_id": reader.id}),
        )
        .await;
    assert_eq!(analytics["result"]["isError"], false, "{analytics:?}");
    let payload = tool_payload(&analytics);
    assert_eq!(payload["requests"], 1);
    assert_eq!(payload["successful"], 1);
    assert!(payload["previous_totals"].is_object());
    assert!(payload["window"]["bucket_seconds"].is_number());
    assert_eq!(payload["by_route"][0]["route"], "demo");
    assert!(payload["coverage"]["has_usage"].as_bool().unwrap());

    // Custom bounds share the console's window contract; bad bounds error.
    let custom = gateway
        .call(
            &reader.plaintext,
            "get_usage",
            serde_json::json!({
                "period": "custom",
                "from": "2020-01-01T00:00:00+00:00",
                "to": "2020-01-02T00:00:00+00:00",
                "group_by": "upstream_model"
            }),
        )
        .await;
    assert_eq!(custom["result"]["isError"], false, "{custom:?}");
    assert_eq!(tool_payload(&custom)["group_by"], "upstream_model");
    assert!(
        tool_payload(&custom)["groups"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let bad_bounds = gateway
        .call(
            &reader.plaintext,
            "get_usage",
            serde_json::json!({"period": "7 days", "from": "2020-01-01T00:00:00+00:00"}),
        )
        .await;
    assert_eq!(bad_bounds["result"]["isError"], true);
    // An unknown key scope is an error, never a silent zero-traffic read.
    let bad_key = gateway
        .call(
            &reader.plaintext,
            "get_analytics",
            serde_json::json!({"key_id": 99999}),
        )
        .await;
    assert_eq!(bad_key["result"]["isError"], true);
    assert!(
        tool_payload(&bad_key)["error"]
            .as_str()
            .unwrap()
            .contains("client key not found")
    );

    // Dimension series on the analytics bucket keys.
    let series = gateway
        .call(
            &reader.plaintext,
            "get_usage_series",
            serde_json::json!({"period": "today", "group_by": "route"}),
        )
        .await;
    assert_eq!(series["result"]["isError"], false, "{series:?}");
    let series = tool_payload(&series);
    assert_eq!(series["series"][0]["route"], "demo");
    assert_eq!(series["series"][0]["requests"], 1);

    // Live lanes: the finished request lands in both, keyed by its route.
    let live = gateway
        .call(
            &reader.plaintext,
            "get_live_usage",
            serde_json::json!({"window": 60}),
        )
        .await;
    assert_eq!(live["result"]["isError"], false, "{live:?}");
    assert_eq!(tool_payload(&live)["window_seconds"], 60);
    let routing = gateway
        .call(&reader.plaintext, "get_live_routing", serde_json::json!({}))
        .await;
    assert_eq!(routing["result"]["isError"], false, "{routing:?}");
    let routing = tool_payload(&routing);
    let record = routing["records"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["request_id"] == request_id)
        .expect("finished request missing from the live routing window");
    assert_eq!(record["route"], "demo");
    assert_eq!(record["attempts"][0]["provider_id"], provider.id);
    assert!(routing["cooldowns"].is_array());
    let bad_window = gateway
        .call(
            &reader.plaintext,
            "get_live_usage",
            serde_json::json!({"window": 0}),
        )
        .await;
    assert_eq!(bad_window["result"]["isError"], true);

    // Key list + quota meters: masked hint only, never the plaintext.
    let keys = gateway
        .call(&reader.plaintext, "list_client_keys", serde_json::json!({}))
        .await;
    assert_eq!(keys["result"]["isError"], false, "{keys:?}");
    let keys = tool_payload(&keys);
    let row = keys["keys"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == reader.id)
        .unwrap();
    assert_eq!(row["mcp_enabled"], true);
    assert!(row.get("ip_whitelist").is_some());
    let serialized = serde_json::to_string(&keys).unwrap();
    assert!(
        !serialized.contains(&reader.plaintext),
        "client-key plaintext leaked through list_client_keys"
    );
    let usage = gateway
        .call(
            &reader.plaintext,
            "get_key_usage",
            serde_json::json!({"period": "today"}),
        )
        .await;
    assert_eq!(usage["result"]["isError"], false, "{usage:?}");
    let usage = tool_payload(&usage);
    let meter = usage["keys"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["key_id"] == reader.id)
        .unwrap();
    assert_eq!(meter["requests"], 1);
    assert!(meter.get("rpm_used").is_some());

    let unrelated = gateway
        .store
        .create_provider_without_keys(sepia_gateway::NewProvider {
            name: "unrelated".into(),
            protocol: sepia_gateway::ProviderProtocol::OpenAI,
            endpoint: "http://127.0.0.1:9/v1".into(),
            models: vec!["m".into()],
            plugin_id: None,
            mode: "single".into(),
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    // Plaza catalog: configured prices and the owning route on the channel.
    let catalog = gateway
        .call(
            &reader.plaintext,
            "get_model_catalog",
            serde_json::json!({}),
        )
        .await;
    assert_eq!(catalog["result"]["isError"], false, "{catalog:?}");
    let catalog = tool_payload(&catalog);
    let entry = catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["model"] == "m")
        .unwrap();
    let channel = &entry["channels"][0];
    assert_eq!(channel["provider_id"], provider.id);
    assert_eq!(channel["input_price_micros"], 1000);
    assert_eq!(channel["routes"][0]["slug"], "demo");
    let other = entry["channels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|channel| channel["provider_id"] == unrelated.id)
        .unwrap();
    assert_eq!(other["routes"], serde_json::json!([]));
    gateway
        .store
        .bootstrap("admin", "catalog-pass", "test", "test")
        .await
        .unwrap();
    let (session, _) = gateway.store.login("admin", "catalog-pass").await.unwrap();
    let http_catalog: serde_json::Value = gateway
        .client
        .get(format!("http://{}/api/v1/models/catalog", gateway.address))
        .header("cookie", format!("sepia_session={session}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(http_catalog, catalog);

    // Request drill-down: attempt chain and recorded bodies.
    let attempts = gateway
        .call(
            &reader.plaintext,
            "get_request_attempts",
            serde_json::json!({"request_id": request_id}),
        )
        .await;
    assert_eq!(attempts["result"]["isError"], false, "{attempts:?}");
    let attempts = tool_payload(&attempts);
    assert_eq!(attempts["attempts"][0]["model"], "m");
    assert_eq!(attempts["attempts"][0]["status"], "success");
    let bodies = gateway
        .call(
            &reader.plaintext,
            "get_request_bodies",
            serde_json::json!({"request_id": request_id}),
        )
        .await;
    assert_eq!(bodies["result"]["isError"], false, "{bodies:?}");
    let bodies = tool_payload(&bodies);
    assert_eq!(bodies["request_body"], "{\"prompt\":\"hi\"}");
    assert_eq!(bodies["response_body"], "{\"reply\":\"hello\"}");
    let missing = gateway
        .call(
            &reader.plaintext,
            "get_request_bodies",
            serde_json::json!({"request_id": "no-such-request"}),
        )
        .await;
    assert_eq!(missing["result"]["isError"], true);

    // Groups: the built-in all-routes group is first and carries the slug.
    let groups = gateway
        .call(&reader.plaintext, "list_groups", serde_json::json!({}))
        .await;
    assert_eq!(groups["result"]["isError"], false, "{groups:?}");
    let groups = tool_payload(&groups);
    assert_eq!(groups["model_groups"][0]["id"], -1);
    assert!(
        groups["model_groups"][0]["members"]
            .as_array()
            .unwrap()
            .iter()
            .any(|member| member == "demo")
    );
    assert!(groups["channel_groups"].is_array());

    // Settings, plugins and proxy pools answer with the console projections.
    let settings = gateway
        .call(&reader.plaintext, "get_settings", serde_json::json!({}))
        .await;
    assert_eq!(settings["result"]["isError"], false, "{settings:?}");
    assert!(tool_payload(&settings)["settings"].is_object());
    let plugins = gateway
        .call(&reader.plaintext, "list_plugins", serde_json::json!({}))
        .await;
    assert_eq!(plugins["result"]["isError"], false, "{plugins:?}");
    assert!(tool_payload(&plugins)["plugins"].is_array());
    let pools = gateway
        .call(&reader.plaintext, "list_proxy_pools", serde_json::json!({}))
        .await;
    assert_eq!(pools["result"]["isError"], false, "{pools:?}");
    let pools = tool_payload(&pools);
    assert!(pools["pools"].is_array());
    assert!(pools["tunnel"]["state"].is_string());
    assert!(pools["tunnel"]["ready"].is_number());

    // list_providers now carries the console's address/key-scope detail.
    let providers = gateway
        .call(&reader.plaintext, "list_providers", serde_json::json!({}))
        .await;
    let providers = tool_payload(&providers);
    let row = &providers["providers"][0];
    assert_eq!(row["mode"], "single");
    assert!(row["endpoints"].is_array());
    assert!(row["keys"].is_array());
    assert!(row.get("param_defaults").is_some());
    let routes = gateway
        .call(&reader.plaintext, "list_routes", serde_json::json!({}))
        .await;
    let routes = tool_payload(&routes);
    assert!(routes["routes"][0].get("headers").is_some());
    assert_eq!(routes["routes"][0]["id"], route.id);

    // The audit limit ceiling matches the console endpoint (1-1000).
    let over = gateway
        .call(
            &reader.plaintext,
            "list_audit",
            serde_json::json!({"limit": 1001}),
        )
        .await;
    assert_eq!(over["result"]["isError"], true);
}

#[tokio::test]
async fn mcp_set_normalize_rules_validates_the_whole_set_before_writing() {
    let mut gateway = McpGateway::start().await;
    let writer = gateway
        .store
        .create_client_key_with_mcp(key_input("writer"), Some(true), Some(true))
        .await
        .unwrap();
    let reader = gateway
        .store
        .create_client_key_with_mcp(key_input("reader"), Some(true), None)
        .await
        .unwrap();
    gateway.handshake(&writer.plaintext).await;

    // A protected-token suffix is rejected and NOTHING is written — the
    // prefix list in the same call must not land either.
    let rejected = gateway
        .call(
            &writer.plaintext,
            "set_normalize_rules",
            serde_json::json!({
                "router_prefixes": ["myrouter-"],
                "functional_suffixes": ["-mini"],
                "explicit_mappings": []
            }),
        )
        .await;
    assert_eq!(rejected["result"]["isError"], true, "{rejected:?}");
    assert!(
        tool_payload(&rejected)["error"]
            .as_str()
            .unwrap()
            .contains("protected")
    );
    let settings = gateway.store.settings().await.unwrap();
    assert!(
        !settings.contains_key("model_normalize_router_prefixes"),
        "a rejected rule set wrote the prefix list"
    );

    // A valid full replacement round-trips through get_settings.
    let applied = gateway
        .call(
            &writer.plaintext,
            "set_normalize_rules",
            serde_json::json!({
                "router_prefixes": ["myrouter-", "\\[[^\\]]+\\]-?"],
                "functional_suffixes": ["-cc", "-\\d{8}"],
                "explicit_mappings": [{"variant": "kimi-k2.5-cc", "canonical": "kimi-k2.5"}]
            }),
        )
        .await;
    assert_eq!(applied["result"]["isError"], false, "{applied:?}");
    let read = gateway
        .call(&writer.plaintext, "get_settings", serde_json::json!({}))
        .await;
    let settings = tool_payload(&read)["settings"].clone();
    assert_eq!(
        settings["model_normalize_router_prefixes"],
        serde_json::json!(["myrouter-", "\\[[^\\]]+\\]-?"])
    );
    assert_eq!(
        settings["model_normalize_functional_suffixes"],
        serde_json::json!(["-cc", "-\\d{8}"])
    );
    assert_eq!(
        settings["model_normalize_explicit_mappings"],
        serde_json::json!([{"variant": "kimi-k2.5-cc", "canonical": "kimi-k2.5"}])
    );

    // The storage boundary enforces the same contract for the console API:
    // a direct set_setting with a conflicting mapping set fails too.
    assert!(
        gateway
            .store
            .set_setting(
                "model_normalize_explicit_mappings",
                &serde_json::json!([
                    {"variant": "claude-opus-4-6", "canonical": "claude-opus-4.6"},
                    {"variant": "claude.opus.4.6", "canonical": "opus-4.6"}
                ]),
            )
            .await
            .is_err()
    );
    // Empty lists reset to builtins (stored as [], the runtime falls back).
    let cleared = gateway
        .call(
            &writer.plaintext,
            "set_normalize_rules",
            serde_json::json!({}),
        )
        .await;
    assert_eq!(cleared["result"]["isError"], false, "{cleared:?}");
    let settings = gateway.store.settings().await.unwrap();
    assert_eq!(
        settings["model_normalize_router_prefixes"],
        serde_json::json!([])
    );

    // Read-only keys never see or run the write tool; the attempt is audited.
    assert!(
        !gateway
            .tools(&reader.plaintext)
            .await
            .contains(&"set_normalize_rules".to_string())
    );
    let denied = gateway
        .call(
            &reader.plaintext,
            "set_normalize_rules",
            serde_json::json!({"functional_suffixes": ["-cc"]}),
        )
        .await;
    assert_eq!(denied["result"]["isError"], true);
    let audit = gateway.store.mcp_audit(100).await.unwrap();
    assert!(
        audit
            .iter()
            .any(|row| row.tool == "set_normalize_rules" && row.write && !row.ok)
    );
}

/// `set_settings` manages the console theme shared by every browser of the
/// gateway like any other workspace setting, under the store's own contract.
#[tokio::test]
async fn mcp_set_settings_writes_and_validates_the_shared_theme() {
    let mut gateway = McpGateway::start().await;
    let writer = gateway
        .store
        .create_client_key_with_mcp(key_input("writer"), Some(true), Some(true))
        .await
        .unwrap();
    gateway.handshake(&writer.plaintext).await;

    let applied = gateway
        .call(
            &writer.plaintext,
            "set_settings",
            serde_json::json!({
                "shared_theme_enabled": true,
                "shared_theme_skin": "octopus",
                "shared_theme_mode": "light",
                "shared_theme_accent": "Sand",
                "shared_theme_log_style": "octopus",
                "shared_theme_nav_layout": "octopus",
                "shared_theme_sidebar_width": 320,
            }),
        )
        .await;
    assert_eq!(applied["result"]["isError"], false, "{applied:?}");
    let read = gateway
        .call(&writer.plaintext, "get_settings", serde_json::json!({}))
        .await;
    let settings = tool_payload(&read)["settings"].clone();
    assert_eq!(settings["shared_theme_skin"], "octopus");
    assert_eq!(settings["shared_theme_sidebar_width"], 320);
    assert_eq!(
        Store::shared_theme_value(&gateway.store.settings().await.unwrap()),
        Some(serde_json::json!({
            "skin": "octopus",
            "mode": "light",
            "accent": "Sand",
            "log_style": "octopus",
            "nav_layout": "octopus",
            "sidebar_width": 320,
        }))
    );

    for (args, needle) in [
        (
            serde_json::json!({"shared_theme_skin": "neon"}),
            "one of the listed values",
        ),
        (
            serde_json::json!({"shared_theme_sidebar_width": 250}),
            "shared_theme_sidebar_width must be one of",
        ),
    ] {
        let rejected = gateway
            .call(&writer.plaintext, "set_settings", args.clone())
            .await;
        assert_eq!(rejected["result"]["isError"], true, "{args:?}");
        let error = tool_payload(&rejected)["error"].to_string();
        assert!(error.contains(needle), "{args:?} -> {error}");
    }
}

#[tokio::test]
async fn http_and_mcp_route_probes_keep_unified_address_keys_together() {
    use axum::{Router, response::IntoResponse, routing::any};
    use serde_json::{Value, json};
    use std::sync::{Arc, Mutex};
    async fn upstream(
        expected: &'static str,
        responses_only: bool,
    ) -> (String, Arc<Mutex<Vec<(String, String)>>>) {
        let hits = Arc::new(Mutex::new(Vec::new()));
        let recorded = hits.clone();
        let handler = any(move |request: axum::extract::Request| {
            let hits = recorded.clone();
            async move {
                let auth = request
                    .headers()
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_owned();
                let responses = request.uri().path().ends_with("/responses");
                let body = axum::body::to_bytes(request.into_body(), 1024 * 1024)
                    .await
                    .unwrap();
                let body: Value = serde_json::from_slice(&body).unwrap();
                let model = body["model"].as_str().unwrap_or("").to_owned();
                hits.lock().unwrap().push((auth.clone(), model.clone()));
                if auth != expected {
                    return axum::http::StatusCode::UNAUTHORIZED.into_response();
                }
                if responses_only {
                    if !responses {
                        return axum::http::StatusCode::NOT_FOUND.into_response();
                    }
                    return axum::Json(json!({"id":"paired-response","model":model,"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"paired pong"}]}]})).into_response();
                }
                axum::Json(json!({"id":"chat-probe","model":model,"choices":[{"index":0,"message":{"role":"assistant","content":"paired pong"},"finish_reason":"stop"}]})).into_response()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(axum::serve(listener, Router::new().fallback(handler)).into_future());
        (endpoint, hits)
    }
    let (first, first_hits) = upstream("Bearer first-secret", false).await;
    let (second, second_hits) = upstream("Bearer second-secret", true).await;
    let mut gateway = McpGateway::start().await;
    gateway
        .store
        .set_setting("mcp_server_enabled", &json!(true))
        .await
        .unwrap();
    let keys = sepia_gateway::KeyStore::testing();
    let provider = gateway
        .store
        .create_provider(
            sepia_gateway::NewProvider {
                name: "unified probe".into(),
                protocol: sepia_gateway::ProviderProtocol::OpenAI,
                endpoint: first.clone(),
                models: vec!["m1".into(), "m2".into(), "unserved".into()],
                plugin_id: None,
                mode: "unified".into(),
                rewrite: Default::default(),
            },
            "first-secret",
            &[("first-secret".into(), vec!["m1".into()])],
            &keys,
        )
        .await
        .unwrap();
    let endpoints = gateway
        .store
        .sync_provider_endpoints(provider.id, &[first, second])
        .await
        .unwrap();
    gateway
        .store
        .add_provider_key(
            provider.id,
            "second-secret",
            Some(&["m2".into()]),
            Some(endpoints[1].id),
            &keys,
        )
        .await
        .unwrap();
    let route = gateway
        .store
        .create_route(sepia_gateway::NewRoute {
            slug: "unified-probe".into(),
            name: "unified probe".into(),
            description: String::new(),
            patterns: vec!["unified-probe".into()],
            provider_id: provider.id,
            model: "m1".into(),
            is_default: false,
            list_members: false,
            candidates: vec![
                (provider.id, "m1".into()),
                (provider.id, "m2".into()),
                (provider.id, "unserved".into()),
            ],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    gateway
        .store
        .create_user(
            "probe-admin",
            "probe-admin-pass",
            sepia_gateway::store::UserRole::Admin,
        )
        .await
        .unwrap();
    let cookie = format!(
        "sepia_session={}",
        gateway.store.login_token("probe-admin").await.unwrap()
    );
    let http: Value = gateway
        .client
        .post(format!(
            "http://{}/api/v1/routes/{}/test",
            gateway.address, route.id
        ))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let key = gateway
        .store
        .create_client_key_with_mcp(key_input("probe ops"), Some(true), Some(true))
        .await
        .unwrap();
    gateway.handshake(&key.plaintext).await;
    let mcp = tool_payload(
        &gateway
            .call(&key.plaintext, "test_route", json!({"id":route.id}))
            .await,
    );
    {
        let first_hits = first_hits.lock().unwrap();
        assert!(
            first_hits
                .iter()
                .all(|(auth, model)| auth == "Bearer first-secret" && model == "m1"),
            "foreign address credential sent to first address: {first_hits:?}"
        );
        assert_eq!(first_hits.len(), 2);
        let second_hits = second_hits.lock().unwrap();
        assert_eq!(
            second_hits.as_slice(),
            vec![("Bearer second-secret".into(), "m2".into()); 4]
        );
    }
    for result in [http, mcp] {
        assert_eq!(result["candidates"][0]["result"]["ok"], true);
        assert_eq!(result["candidates"][1]["result"]["ok"], true);
        assert_eq!(result["candidates"][1]["result"]["endpoint"], "responses");
        assert_eq!(result["candidates"][2]["result"]["ok"], false);
    }
    let db = sqlx::SqlitePool::connect(&format!(
        "sqlite://{}",
        gateway._directory.path().join("mcp-http.db").display()
    ))
    .await
    .unwrap();
    sqlx::query("UPDATE provider_keys SET disabled = 1 WHERE provider_id = ? AND endpoint_id = ?")
        .bind(provider.id)
        .bind(endpoints[1].id)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE provider_keys SET endpoint_id = NULL WHERE provider_id = ? AND endpoint_id = ?",
    )
    .bind(provider.id)
    .bind(endpoints[0].id)
    .execute(&db)
    .await
    .unwrap();
    for disabled_provider in [false, true] {
        gateway
            .store
            .set_provider_enabled(provider.id, !disabled_provider)
            .await
            .unwrap();
        let http: Value = gateway
            .client
            .post(format!(
                "http://{}/api/v1/routes/{}/test",
                gateway.address, route.id
            ))
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let mcp = tool_payload(
            &gateway
                .call(&key.plaintext, "test_route", json!({"id":route.id}))
                .await,
        );
        for result in [http, mcp] {
            assert_eq!(result["candidates"][0]["result"]["ok"], !disabled_provider);
            assert_eq!(result["candidates"][1]["result"]["ok"], false);
            assert_eq!(result["candidates"][2]["result"]["ok"], false);
        }
    }
    assert_eq!(first_hits.lock().unwrap().len(), 4);
    assert_eq!(
        second_hits.lock().unwrap().len(),
        4,
        "disabled key/provider must not send a probe"
    );
    assert!(gateway.store.requests().await.unwrap().is_empty());
    db.close().await;
}

#[tokio::test]
async fn maintenance_ignores_idle_mcp_streams_but_drains_disconnected_tools() {
    use serde_json::json;
    use std::{sync::Arc, time::Duration};
    use tokio::sync::{Notify, Semaphore};
    let mut gateway = McpGateway::start().await;
    let key = gateway
        .store
        .create_client_key_with_mcp(key_input("maintenance"), Some(true), Some(true))
        .await
        .unwrap();
    gateway.handshake(&key.plaintext).await;
    let idle = gateway
        .client
        .get(format!("http://{}/mcp", gateway.address))
        .bearer_auth(&key.plaintext)
        .header("accept", "text/event-stream")
        .header("mcp-protocol-version", "2025-06-18")
        .header("mcp-session-id", &gateway.session)
        .send()
        .await
        .unwrap();
    assert_eq!(idle.status(), 200);
    let maintenance = gateway.store.maintenance().clone();
    let freeze = maintenance
        .enter(Duration::from_millis(100))
        .await
        .expect("an idle MCP GET must not keep the gateway busy");
    let (status, _) = gateway.post(&key.plaintext, json!({"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"list_routes","arguments":{}}})).await;
    assert_eq!(status, 503);
    assert!(gateway.store.mcp_audit(10).await.unwrap().is_empty());
    drop(freeze);
    drop(idle);

    let started = Arc::new(Notify::new());
    let release = Arc::new(Semaphore::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let signalled = started.clone();
    let permitted = release.clone();
    let upstream = tokio::spawn(axum::serve(listener, axum::Router::new().fallback(axum::routing::post(move || {
        let started = signalled.clone(); let release = permitted.clone();
        async move {
            started.notify_one();
            let _permit = release.acquire().await.unwrap();
            axum::Json(json!({"id":"probe","model":"m1","choices":[{"message":{"role":"assistant","content":"pong"},"finish_reason":"stop"}]}))
        }
    }))).into_future());
    let provider = gateway
        .store
        .create_provider(
            sepia_gateway::NewProvider {
                name: "draining probe".into(),
                protocol: sepia_gateway::ProviderProtocol::OpenAI,
                endpoint,
                models: vec!["m1".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "probe-secret",
            &[],
            &sepia_gateway::KeyStore::testing(),
        )
        .await
        .unwrap();
    let route = gateway
        .store
        .create_route(sepia_gateway::NewRoute {
            slug: "draining".into(),
            name: "draining".into(),
            description: String::new(),
            patterns: vec!["draining".into()],
            provider_id: provider.id,
            model: "m1".into(),
            is_default: false,
            list_members: false,
            candidates: vec![(provider.id, "m1".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let response = gateway.client.post(format!("http://{}/mcp", gateway.address))
        .bearer_auth(&key.plaintext)
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-06-18")
        .header("mcp-session-id", &gateway.session)
        .json(&json!({"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"test_route","arguments":{"id":route.id}}}))
        .send().await.unwrap();
    assert_eq!(response.status(), 200);
    tokio::time::timeout(Duration::from_secs(3), started.notified())
        .await
        .unwrap();
    drop(response);
    assert!(
        maintenance.enter(Duration::from_millis(30)).await.is_err(),
        "disconnected session work must still drain"
    );
    release.add_permits(1);
    let freeze = maintenance.enter(Duration::from_secs(3)).await.unwrap();
    let audit = gateway.store.mcp_audit(10).await.unwrap();
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0].tool, "test_route");
    assert!(audit[0].ok);
    drop(freeze);
    upstream.abort();
}
