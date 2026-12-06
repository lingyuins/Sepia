//! Reproduction for the production incident (2026-12-06): the retention sweep
//! deleting large captured bodies held the SQLite write lock long enough that
//! concurrent `begin_request` inserts failed with `database is locked` (500
//! "observability unavailable"). Run with:
//!   cargo test --manifest-path backend/Cargo.toml --test prune_starvation -- --ignored --nocapture
//! It seeds ~600 MiB of aged bodies, runs `prune_requests(30)` concurrently
//! with small inference-style inserts, and reports how many inserts starved.
use sepia_gateway::{ProviderProtocol, Store, UpsertClientKey};
use std::time::{Duration, Instant};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "manual reproduction: seeds ~600 MiB, takes ~1 min"]
async fn prune_starves_concurrent_inserts() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("starve.db"))
        .await
        .unwrap();
    let key = store
        .create_client_key(UpsertClientKey {
            name: "repro".into(),
            models: vec!["*".into()],
            token_limit: 0,
            max_amount_micros: 0,
            rpm: 0,
            tpm: 0,
            expires_at: None,
            secret: None,
        })
        .await
        .unwrap();
    // 4000 aged rows x 1 MiB response body ≈ 4 GiB, production's actual scale:
    // back-to-back batches must outlast the 5 s busy_timeout.
    let body = "x".repeat(1024 * 1024);
    let aged = (chrono::Utc::now() - chrono::Duration::days(40)).to_rfc3339();
    let mut ids = Vec::new();
    for _ in 0..4000 {
        let id = store
            .begin_request(key.id, ProviderProtocol::OpenAI, "m")
            .await
            .unwrap();
        store.save_request_body(&id, "{}").await.unwrap();
        store.save_response_body(&id, &body).await.unwrap();
        ids.push(id);
    }
    // Backdate through a second connection (Store::pool is crate-private).
    let pool = sqlx::sqlite::SqlitePool::connect(&format!(
        "sqlite://{}",
        directory.path().join("starve.db").display()
    ))
    .await
    .unwrap();
    for id in &ids {
        sqlx::query("UPDATE requests SET created_at = ? WHERE id = ?")
            .bind(&aged)
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
    }
    println!("seeded 4000 aged rows with 1 MiB bodies");

    let pruner = store.clone();
    let sweep = tokio::spawn(async move {
        let started = Instant::now();
        let deleted = pruner.prune_requests(30).await.unwrap();
        (deleted, started.elapsed())
    });

    // Inference-style small inserts every 50 ms while the sweep runs.
    let writer = store.clone();
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = done.clone();
    let probe = tokio::spawn(async move {
        let mut failures = 0usize;
        let mut attempts = 0usize;
        let mut worst = Duration::ZERO;
        while !flag.load(std::sync::atomic::Ordering::Relaxed) {
            let started = Instant::now();
            attempts += 1;
            if writer
                .begin_request(key.id, ProviderProtocol::OpenAI, "m")
                .await
                .is_err()
            {
                failures += 1;
            }
            worst = worst.max(started.elapsed());
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        (attempts, failures, worst)
    });

    let (deleted, sweep_time) = sweep.await.unwrap();
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    let (attempts, failures, worst) = probe.await.unwrap();
    println!(
        "deleted={deleted} sweep={sweep_time:?} inserts={attempts} failed={failures} worst_insert={worst:?}"
    );
    assert_eq!(deleted, 4000);
    assert_eq!(
        failures, 0,
        "{failures}/{attempts} inference inserts starved during the sweep"
    );
}
