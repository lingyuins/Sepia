use sepia_gateway::{KeyStore, Store};

#[tokio::test]
async fn dropping_request_guard_releases_quota_and_marks_cancelled() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("drop.db"))
        .await
        .unwrap();
    let key = store
        .create_client_key(sepia_gateway::UpsertClientKey {
            name: "limited".into(),
            models: vec!["*".into()],
            token_limit: 10,
            max_amount_micros: 0,
            rpm: 0,
            tpm: 10,
            expires_at: None,
            secret: None,
        })
        .await
        .unwrap();
    let reservation = store.reserve_quota(key.id, "model", 10).await.unwrap();
    let request = store
        .begin_request(key.id, sepia_gateway::ProviderProtocol::OpenAI, "model")
        .await
        .unwrap();
    {
        let _guard = sepia_gateway::lifecycle::RequestGuard::new(
            store.clone(),
            request.clone(),
            reservation,
            Default::default(),
        );
    }
    for _ in 0..30 {
        if store.requests().await.unwrap()[0].status == "cancelled" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(store.requests().await.unwrap()[0].status, "cancelled");
    assert!(store.reserve_quota(key.id, "model", 1).await.is_ok());
    let _ = KeyStore::testing();
}

#[tokio::test]
async fn terminal_write_failure_rolls_back_quota_and_admission_drop_cleans_up() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("atomic.db");
    let store = Store::connect(&path).await.unwrap();
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", path.display()))
        .await
        .unwrap();
    let key = store
        .create_client_key(sepia_gateway::UpsertClientKey {
            name: "atomic".into(),
            models: vec!["*".into()],
            token_limit: 10,
            max_amount_micros: 0,
            rpm: 0,
            tpm: 0,
            expires_at: None,
            secret: None,
        })
        .await
        .unwrap();
    let id = store
        .begin_request(key.id, sepia_gateway::ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    let reservation = store.reserve_quota(key.id, "m", 10).await.unwrap();
    let guard = sepia_gateway::lifecycle::RequestGuard::new(
        store.clone(),
        id,
        reservation,
        Default::default(),
    );
    sqlx::query("CREATE TRIGGER reject_success BEFORE UPDATE OF status ON requests WHEN NEW.status='success' BEGIN SELECT RAISE(FAIL,'injected'); END").execute(&pool).await.unwrap();
    assert!(
        guard
            .complete("success", 3, 2, Some(7))
            .await
            .unwrap_err()
            .contains("injected")
    );
    assert!(store.reserve_quota(key.id, "m", 1).await.is_err());
    sqlx::query("DROP TRIGGER reject_success")
        .execute(&pool)
        .await
        .unwrap();
    guard.complete("success", 3, 2, Some(7)).await.unwrap();
    assert_eq!(store.requests().await.unwrap()[0].cost_micros, 7);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT SUM(tokens) FROM quota_usage")
            .fetch_one(&pool)
            .await
            .unwrap(),
        5
    );
    let id = store
        .begin_request(key.id, sepia_gateway::ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    drop(sepia_gateway::lifecycle::RequestGuard::pending(
        store.clone(),
        id.clone(),
        Default::default(),
    ));
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !store
            .requests()
            .await
            .unwrap()
            .iter()
            .any(|r| r.id == id && r.status == "cancelled")
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}
