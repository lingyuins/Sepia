use sepia_gateway::updates::ProviderPatch;
use sepia_gateway::{KeyStore, NewProvider, NewRoute, ProviderProtocol, Store};

fn provider_input(name: &str, endpoint: &str) -> NewProvider {
    NewProvider {
        name: name.into(),
        protocol: ProviderProtocol::OpenAI,
        endpoint: endpoint.into(),
        models: vec!["m".into(), "n".into()],
        plugin_id: None,
        mode: "single".into(),
        rewrite: Default::default(),
    }
}

#[tokio::test]
async fn provider_patch_rolls_back_metadata_and_pruning_when_endpoint_sync_fails() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("atomic-provider.db");
    let store = Store::connect(&path).await.unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            provider_input("relay", "http://127.0.0.1:9/v1/"),
            "secret",
            &[],
            &keys,
        )
        .await
        .unwrap();
    let route = store
        .create_route(NewRoute {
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
    let endpoints_before = store.provider_endpoints(provider.id).await.unwrap();
    assert_eq!(endpoints_before.len(), 1);
    let key_ids_before: Vec<i64> = store
        .provider_keys(provider.id)
        .await
        .unwrap()
        .iter()
        .map(|key| key.id)
        .collect();
    assert_eq!(key_ids_before.len(), 1);

    // Fail the address reconciliation deterministically: the patch has already
    // written the provider row and pruned model `n` when the UPDATE fires.
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!("sqlite://{}", path.display()))
        .await
        .unwrap();
    sqlx::query("CREATE TRIGGER reject_endpoint_update BEFORE UPDATE ON provider_endpoints BEGIN SELECT RAISE(ABORT, 'endpoint update blocked'); END")
        .execute(&pool)
        .await
        .unwrap();

    let error = store
        .patch_provider(
            provider.id,
            ProviderPatch {
                name: Some("renamed"),
                endpoint: Some("http://127.0.0.1:10/v1"),
                models: Some(&["m".to_string()][..]),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(
        error.contains("endpoint update blocked"),
        "unexpected error: {error}"
    );

    // Nothing from the rejected save survives: name, models, address, route
    // candidates and the upstream key are exactly what they were.
    let stored = store.provider(provider.id).await.unwrap();
    assert_eq!(stored.name, "relay");
    assert_eq!(stored.models, vec!["m".to_string(), "n".to_string()]);
    assert_eq!(stored.endpoint, "http://127.0.0.1:9/v1");
    assert_eq!(stored.key_count, 1);
    let endpoints_after = store.provider_endpoints(provider.id).await.unwrap();
    assert_eq!(endpoints_after.len(), 1);
    assert_eq!(endpoints_after[0].id, endpoints_before[0].id);
    assert_eq!(endpoints_after[0].endpoint, "http://127.0.0.1:9/v1");
    let route_after = store
        .route_by_id(route.id)
        .await
        .unwrap()
        .expect("route pruned by a rejected save");
    assert_eq!(route_after.candidates, vec![(provider.id, "n".to_string())]);
    let key_ids_after: Vec<i64> = store
        .provider_keys(provider.id)
        .await
        .unwrap()
        .iter()
        .map(|key| key.id)
        .collect();
    assert_eq!(key_ids_after, key_ids_before);

    sqlx::query("DROP TRIGGER reject_endpoint_update")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
}

#[tokio::test]
async fn provider_patch_commits_address_and_metadata_together_and_keeps_key_identity() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("atomic-provider-ok.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            provider_input("relay", "http://127.0.0.1:9/v1/"),
            "secret",
            &[],
            &keys,
        )
        .await
        .unwrap();
    let endpoint_before = store
        .provider_endpoints(provider.id)
        .await
        .unwrap()
        .remove(0);
    let key_before = store.provider_keys(provider.id).await.unwrap().remove(0);
    assert_eq!(key_before.endpoint_id, Some(endpoint_before.id));

    let patched = store
        .patch_provider(
            provider.id,
            ProviderPatch {
                name: Some("renamed"),
                endpoint: Some("http://127.0.0.1:10/v1/"),
                models: Some(&["m".to_string()][..]),
                group: Some("official"),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(patched.name, "renamed");
    assert_eq!(patched.endpoint, "http://127.0.0.1:10/v1");
    assert_eq!(patched.models, vec!["m".to_string()]);
    assert_eq!(patched.key_count, 1);

    // The address row is updated in place and its key stays bound to it, so the
    // stored credential is neither dropped nor recreated.
    let endpoints_after = store.provider_endpoints(provider.id).await.unwrap();
    assert_eq!(endpoints_after.len(), 1);
    assert_eq!(endpoints_after[0].id, endpoint_before.id);
    assert_eq!(endpoints_after[0].endpoint, "http://127.0.0.1:10/v1");
    let keys_after = store.provider_keys(provider.id).await.unwrap();
    assert_eq!(keys_after.len(), 1);
    assert_eq!(keys_after[0].id, key_before.id);
    assert_eq!(keys_after[0].endpoint_id, Some(endpoint_before.id));

    // Unified channels still own their addresses in the console only.
    let unified = store
        .create_provider(
            NewProvider {
                mode: "unified".into(),
                ..provider_input("unified", "http://127.0.0.1:9/v2")
            },
            "unified-secret",
            &[],
            &keys,
        )
        .await
        .unwrap();
    let error = store
        .patch_provider(
            unified.id,
            ProviderPatch {
                endpoint: Some("http://127.0.0.1:10/v2"),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(
        error.contains("unified channel"),
        "unexpected error: {error}"
    );
    assert_eq!(
        store.provider_endpoints(unified.id).await.unwrap()[0].endpoint,
        "http://127.0.0.1:9/v2"
    );
}
