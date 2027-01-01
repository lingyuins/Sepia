mod inbound;

use sepia_gateway::{
    KeyStore,
    db_settings::{self, TransitionPhase},
    default_data_directory,
    server::{AppState, app},
};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[tokio::main]
async fn main() -> Result<(), String> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    if arguments.as_slice() == ["--version"] {
        println!("{}", sepia_gateway::self_update::CURRENT_VERSION);
        return Ok(());
    }
    let directory = std::env::var_os("SEPIA_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(default_data_directory);
    let directory = std::path::absolute(directory).map_err(|_| "data directory is invalid")?;
    if arguments.as_slice() == ["--reset-database-config"] {
        return db_settings::reset_config(&directory);
    }
    if !arguments.is_empty() {
        return migrate_database(&arguments).await;
    }
    db_settings::create_data_directory(&directory).map_err(|_| "data directory is unavailable")?;
    await_handoff_parent();
    let mut transition = db_settings::read_transition(&directory)?;
    if transition
        .as_ref()
        .is_some_and(|record| record.phase == TransitionPhase::FailedStopped)
    {
        eprintln!("database rollback stopped; run --reset-database-config to recover");
        std::future::pending::<()>().await;
    }
    let switching = transition.as_ref().is_some_and(|record| {
        matches!(
            record.phase,
            TransitionPhase::Draining
                | TransitionPhase::Migrating
                | TransitionPhase::Restarting
                | TransitionPhase::Starting
        )
    });
    let frontend = frontend_directory()?;
    if !switching
        && let Some((binary, assets)) = sepia_gateway::self_update::handoff_target(&directory)
    {
        let expected = sepia_gateway::self_update::read_marker(&directory)
            .map(|marker| marker.version)
            .unwrap_or_default();
        match sepia_gateway::self_update::validate_staged_binary(
            &binary, &assets, &directory, &expected,
        )
        .await
        {
            Ok(()) => {
                match sepia_gateway::self_update::restart_process(&binary, &assets, &directory) {
                    Ok(()) => return Ok(()),
                    Err(message) => {
                        eprintln!("staged update handoff failed: {message}");
                        sepia_gateway::self_update::discard_staged_update(&directory);
                        return Err(message);
                    }
                }
            }
            Err(message) => {
                eprintln!("staged update rejected: {message}");
                sepia_gateway::self_update::discard_staged_update(&directory);
            }
        }
    }
    if let Some(record) = transition.as_mut() {
        db_settings::apply_startup_rollback(&directory, record)?;
        if switching {
            db_settings::update_transition(
                &directory,
                record,
                TransitionPhase::Starting,
                "validating database startup",
            )?;
        }
    }
    std::env::set_current_dir(&directory).map_err(|_| "data directory is unavailable")?;
    let startup = if switching {
        match tokio::time::timeout(
            Duration::from_secs(60),
            start_gateway(&directory, &frontend, true),
        )
        .await
        {
            Ok(Ok(startup)) => startup,
            Ok(Err(message)) => {
                return recover_database_transition(&directory, &frontend, &message);
            }
            Err(_) => {
                return recover_database_transition(
                    &directory,
                    &frontend,
                    "database startup validation timed out",
                );
            }
        }
    } else {
        start_gateway(&directory, &frontend, false).await?
    };
    if let Some(record) = transition.as_mut()
        && switching
    {
        let (phase, message) = if record.rollback_attempted {
            (
                TransitionPhase::Failed,
                "the previous database was restored and is serving",
            )
        } else {
            (TransitionPhase::Complete, "the selected database is ready")
        };
        if db_settings::update_transition(&directory, record, phase, message).is_err() {
            drop(startup);
            return recover_database_transition(
                &directory,
                &frontend,
                "startup status could not be committed",
            );
        }
    }
    let Startup {
        listener,
        state,
        _database_guard,
        _epoch_ticker,
    } = startup;
    start_background(&state);
    println!(
        "Sepia gateway listening on http://{}",
        listener
            .local_addr()
            .map_err(|_| "listen address unavailable")?
    );
    let snapshots = state.snapshots.clone();
    inbound::serve(listener, app(state), snapshots).await
}

fn frontend_directory() -> Result<PathBuf, String> {
    let directory = if let Some(directory) = std::env::var_os("SEPIA_FRONTEND_DIR") {
        PathBuf::from(directory)
    } else {
        let local = std::env::current_dir()
            .map_err(|_| "working directory unavailable")?
            .join("frontend/dist");
        if local.is_dir() {
            local
        } else {
            std::env::current_exe()
                .map_err(|_| "executable path unavailable")?
                .parent()
                .and_then(Path::parent)
                .ok_or("packaged frontend directory unavailable")?
                .join("frontend/dist")
        }
    };
    std::path::absolute(directory).map_err(|_| "frontend path is invalid".into())
}

struct Startup {
    listener: tokio::net::TcpListener,
    state: AppState,
    _database_guard: Option<db_settings::DatabaseLock>,
    _epoch_ticker: tokio::task::JoinHandle<()>,
}

fn secure_cookie_for(address: &str, non_loopback: bool, http_loopback_cookie: bool) -> bool {
    non_loopback && !(address.starts_with("0.0.0.0:") && http_loopback_cookie)
}

async fn start_gateway(
    directory: &Path,
    frontend: &Path,
    switching: bool,
) -> Result<Startup, String> {
    let key_source = KeyStore::source(directory)?;
    let mut keys = KeyStore::load(&key_source, directory)?;
    let (config, _) = db_settings::effective_config(directory)?;
    if switching {
        db_settings::preflight(&config, directory, &keys, "connect").await?;
    }
    let database_guard = db_settings::acquire_instance_lock_raw(&config, directory).await?;
    // Only this process owns the data directory from here on, so work an
    // interrupted start or restore left behind is never picked up again.
    sepia_gateway::backup::remove_interrupted_work(directory);
    // An upload the previous process left running is never resumed, so a
    // record still waiting for it is settled as failed here.
    sepia_gateway::backup::fail_interrupted_uploads(directory);
    // A restore that committed its database but did not finish installing
    // the backup's master key leaves that key staged in the data directory.
    // The database decides which key is right: when its marker opens with the
    // staged key the restore committed and the key is installed. The file is
    // only removed once that decision could actually be made, so a start
    // that cannot reach the database leaves it for the next one.
    if let Some(staged) = sepia_gateway::backup::read_staged_master_key(directory)? {
        let candidate = KeyStore::from_backup_master(staged);
        if db_settings::verify_existing_keystore(&config, directory, &candidate)
            .await
            .is_ok_and(|marker| marker)
        {
            KeyStore::install(&key_source, staged)?;
            keys = candidate;
            let _ = sepia_gateway::backup::clear_staged_master_key(directory);
        } else if db_settings::verify_existing_keystore(&config, directory, &keys)
            .await
            .is_ok()
        {
            // The database was read and does not use the staged key: the
            // restore never committed, so the staged key is stale.
            let _ = sepia_gateway::backup::clear_staged_master_key(directory);
        }
    }
    db_settings::verify_existing_keystore(&config, directory, &keys).await?;
    sepia_gateway::restore::finish_restore(directory)?;
    let store = sepia_gateway::Store::connect_url(&db_settings::resolve_url(&config, directory)?)
        .await
        .map_err(|error| {
            format!(
                "database connection or schema initialization failed: {}",
                db_settings::sanitize_error(&error)
            )
        })?;
    store.verify_keystore(&keys).await?;
    store
        .recover_orphaned_requests()
        .await
        .map_err(|_| "orphaned request recovery failed")?;
    store
        .recover_orphaned_realtime_sessions()
        .await
        .map_err(|_| "orphaned realtime session recovery failed")?;
    store
        .recover_orphaned_responses()
        .await
        .map_err(|_| "orphaned response recovery failed")?;
    let snapshots = std::sync::Arc::new(
        sepia_gateway::snapshot::Snapshots::load(&store)
            .await
            .map_err(|_| "configuration snapshot failed")?,
    );
    let runtime = sepia_gateway::plugin::PluginRuntime::new()?;
    let plugins = sepia_gateway::plugin::shared(runtime);
    plugins
        .reload_from_store(&store)
        .await
        .map_err(|_| "plugin state loading failed")?;
    let bootstrap_token = std::fs::read_to_string(sepia_gateway::bootstrap::token_path(directory))
        .ok()
        .or_else(|| std::env::var("SEPIA_BOOTSTRAP_TOKEN").ok())
        .unwrap_or_else(|| sepia_gateway::crypto::random_token("sepia_bootstrap_"));
    if !store.initialized().await? {
        db_settings::write_private_file(
            &sepia_gateway::bootstrap::token_path(directory),
            bootstrap_token.as_bytes(),
        )?;
    } else {
        let _ = sepia_gateway::bootstrap::remove_token(directory).await;
    }
    let address = std::env::var("SEPIA_LISTEN").unwrap_or_else(|_| "127.0.0.1:5000".into());
    let non_loopback = !address.starts_with("127.0.0.1:") && !address.starts_with("[::1]:");
    let trusted_proxy = std::env::var("SEPIA_TRUSTED_PROXY").ok().as_deref() == Some("true");
    if non_loopback && !trusted_proxy {
        return Err("non-loopback listen requires SEPIA_TRUSTED_PROXY=true".into());
    }
    let http_loopback_cookie =
        std::env::var("SEPIA_HTTP_LOOPBACK_COOKIE").ok().as_deref() == Some("true");
    let secure_cookie = secure_cookie_for(&address, non_loopback, http_loopback_cookie);
    let listener = tokio::net::TcpListener::bind(&address)
        .await
        .map_err(|_| "gateway listen address unavailable")?;
    let epoch_ticker = plugins.read().await.spawn_epoch_ticker();
    let state = AppState {
        store,
        all_time_cache: sepia_gateway::analytics_cache::AllTimeCache::default(),
        keys,
        http: std::sync::Arc::new(std::sync::Mutex::new((
            snapshots.get().connect_timeout_seconds,
            sepia_gateway::relay::protected_http_client(snapshots.get().connect_timeout_seconds)?,
        ))),
        bootstrap_token,
        data_directory: directory.to_owned(),
        frontend_directory: frontend.to_owned(),
        snapshots,
        ai_concurrency: Default::default(),
        password_login_limiter: Default::default(),
        key_login_limiter: Default::default(),
        key_health: Default::default(),
        secure_cookie,
        trusted_proxy,
        metadata_source: std::env::var("SEPIA_METADATA_SOURCE")
            .unwrap_or_else(|_| sepia_gateway::metadata::DEFAULT_SOURCE.into()),
        litellm_source: std::env::var("SEPIA_LITELLM_SOURCE")
            .unwrap_or_else(|_| sepia_gateway::metadata::DEFAULT_LITELLM_SOURCE.into()),
        openrouter_source: std::env::var("SEPIA_OPENROUTER_SOURCE")
            .unwrap_or_else(|_| sepia_gateway::metadata::DEFAULT_OPENROUTER_SOURCE.into()),
        plugins,
        routing_stats: sepia_gateway::strategy::RoutingStats::shared(),
        proxies: sepia_gateway::proxy::ProxyRuntime::shared(),
        tunnels: sepia_gateway::tunnel::shared(),
        events: Default::default(),
        live: sepia_gateway::live::LiveRequests::new(),
        traffic: Default::default(),
        response_tasks: Default::default(),
        self_update: Default::default(),
        update_hint: Default::default(),
        update_routes: Default::default(),
        backup_jobs: Default::default(),
        model_sync_jobs: Default::default(),
        metadata_sync_jobs: Default::default(),
        proxy_refresh_jobs: Default::default(),
        site_sync_jobs: Default::default(),
        request_clear_jobs: Default::default(),
        context_probe_jobs: Default::default(),
        plugin_install_jobs: Default::default(),
        backup_import_jobs: Default::default(),
    };
    Ok(Startup {
        listener,
        state,
        _database_guard: database_guard,
        _epoch_ticker: epoch_ticker,
    })
}

fn recover_database_transition(
    directory: &Path,
    frontend: &Path,
    _message: &str,
) -> Result<(), String> {
    let Some(mut record) = db_settings::read_transition(directory)? else {
        return Err("database startup failed".into());
    };
    if !matches!(
        record.phase,
        TransitionPhase::Starting | TransitionPhase::Restarting
    ) {
        return Err("database startup failed".into());
    }
    if record.rollback_attempted {
        db_settings::update_transition(
            directory,
            &mut record,
            TransitionPhase::FailedStopped,
            "the previous database could not start; use --reset-database-config",
        )?;
        return Err("database rollback stopped; use --reset-database-config".into());
    }
    // Persist the rollback intent in a retryable phase before attempting the
    // previous configuration write so a crash or failed write is resumed by
    // startup instead of silently connecting to the target.
    db_settings::update_transition(
        directory,
        &mut record,
        TransitionPhase::Draining,
        "target startup failed; restoring the previous database",
    )?;
    if db_settings::restore_config(directory, &record.previous).is_err() {
        let _ = db_settings::update_transition(
            directory,
            &mut record,
            TransitionPhase::Draining,
            "target startup failed; the previous database configuration could not be restored",
        );
        return Err(
            "the previous database configuration could not be restored; restart to retry".into(),
        );
    }
    record.rollback_attempted = true;
    record.attempt = record.attempt.saturating_add(1);
    db_settings::update_transition(
        directory,
        &mut record,
        TransitionPhase::Restarting,
        "target startup failed; restoring the previous database",
    )?;
    let _ = std::fs::remove_file(sepia_gateway::bootstrap::token_path(directory));
    let binary = std::env::current_exe().map_err(|_| "current executable unavailable")?;
    sepia_gateway::self_update::restart_process(&binary, frontend, directory)
}

fn start_background(state: &AppState) {
    sepia_gateway::provider_monitor::spawn(state.clone());
    if let Ok(url) = std::env::var("SEPIA_REDIS_URL") {
        state
            .events
            .attach_redis(&url, state.store.clone(), state.snapshots.clone());
    }
    sepia_gateway::deletion::resume(state.clone());
    let store = state.store.clone();
    let events = state.events.clone();
    // Realtime event previews follow body_retention_days; 0 means the
    // sessions and previews are retained forever.
    tokio::spawn(async move {
        loop {
            if let Err(message) = store.enforce_retention(&events).await {
                eprintln!("retention sweep failed: {message}");
            }
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
    });
    // Aggregates the usage rollup's history and the hours the reads do not
    // maintain themselves, in short background writes.
    let store = state.store.clone();
    tokio::spawn(async move { store.maintain_usage_rollup().await });
    // Traffic rollup history, plus the periodic flush of the process-memory
    // system meter into the rollup's `system` dimension (survives restarts).
    let store = state.store.clone();
    tokio::spawn(async move { store.maintain_traffic_rollup().await });
    let flush_store = state.store.clone();
    let meter = state.traffic.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            let delta = meter.take_system_delta();
            if let Err(message) = flush_store.flush_system_traffic(delta).await {
                eprintln!("traffic system flush failed: {message}");
            }
        }
    });
    let state = state.clone();
    sepia_gateway::tunnel::spawn_sweep(
        state.tunnels.clone(),
        state.store.clone(),
        state.keys.clone(),
        state.proxies.clone(),
        state.data_directory.clone(),
        state.traffic.clone(),
    );
    let proxy_state = state.clone();
    tokio::spawn(async move {
        let Ok(client) = sepia_gateway::proxy_feed::feed_client() else {
            return;
        };
        loop {
            run_proxy_sweep_once(&proxy_state, &client).await;
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    });
    let model_sync_state = state.clone();
    tokio::spawn(async move {
        loop {
            if let Some(activity) = model_sync_state.maintenance().try_activity() {
                // A replica mirrors the model lists its primary syncs.
                if model_sync_state.store.site_role().await
                    == sepia_gateway::replication::SiteRole::Replica
                {
                    drop(activity);
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    continue;
                }
                match model_sync_state.store.due_provider_model_syncs().await {
                    Ok(provider_ids) => {
                        for provider_id in provider_ids {
                            match sepia_gateway::model_sync::sync_provider(
                                &model_sync_state,
                                provider_id,
                            )
                            .await
                            {
                                Ok(result) => {
                                    for key in result.key_errors {
                                        eprintln!(
                                            "provider model sync for {provider_id} skipped key {}: {}",
                                            key.key_index, key.message
                                        );
                                    }
                                }
                                Err(message) => eprintln!(
                                    "provider model sync failed for {provider_id}: {message}"
                                ),
                            }
                        }
                    }
                    Err(message) => {
                        eprintln!("provider model sync schedule read failed: {message}")
                    }
                }
                drop(activity);
            }
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    });
    // A replica checks its primary for a newer configuration.
    sepia_gateway::replication::spawn_sync_loop(state.clone());
    let backup_state = state.clone();
    tokio::spawn(async move {
        loop {
            if let Some(day) = sepia_gateway::backup::scheduled_day_if_due(
                &backup_state.data_directory,
                chrono::Local::now().naive_local(),
            ) && let Err(message) =
                sepia_gateway::backup::create_scheduled_backup_for_day(&backup_state, day).await
            {
                eprintln!("scheduled backup failed: {message}");
            }
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    });
}

async fn migrate_database(arguments: &[String]) -> Result<(), String> {
    if arguments.len() != 3 || arguments[0] != "migrate-database" || arguments[1] != "--source" {
        return Err("usage: sepia-gateway migrate-database --source <sqlite-path>".into());
    }
    let source = std::path::absolute(&arguments[2]).map_err(|error| error.to_string())?;
    let url = std::env::var("SEPIA_DATABASE_URL").map_err(|_| "SEPIA_DATABASE_URL is required")?;
    if url.trim().is_empty() {
        return Err("SEPIA_DATABASE_URL is required".into());
    }
    let kind = sepia_gateway::database::DatabaseKind::from_url(&url)?;
    if kind != sepia_gateway::database::DatabaseKind::Postgres {
        return Err("migration destination must be PostgreSQL".into());
    }
    let directory = std::env::var_os("SEPIA_DATA_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(default_data_directory);
    let keys = KeyStore::existing_production(
        std::env::var("SEPIA_MASTER_KEY").ok().as_deref(),
        &directory,
    )?;
    let target = db_settings::DatabaseConfig { kind, url };
    let summary = sepia_gateway::database_migration::migrate_database_cli(
        &source, &target, &directory, &keys,
    )
    .await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&summary).map_err(|error| error.to_string())?
    );
    Ok(())
}

/// Waits for the process that spawned this one during a Windows in-app update
/// restart, then clears the handoff variable so it cannot reach a later
/// generation. On Unix the restart uses `exec`, which keeps the PID, so there
/// is nothing to wait for.
fn await_handoff_parent() {
    let variable = sepia_gateway::self_update::HANDOFF_PARENT_PID_ENV;
    let Some(parent) = std::env::var(variable)
        .ok()
        .and_then(|value| value.trim().parse::<u32>().ok())
    else {
        return;
    };
    // SAFETY: runs at the very start of `main`, before any application thread
    // reads the environment; the variable is only an internal handoff signal.
    unsafe { std::env::remove_var(variable) };
    wait_for_process_exit(parent, std::time::Duration::from_secs(15));
}

#[cfg(windows)]
fn wait_for_process_exit(pid: u32, limit: std::time::Duration) {
    if pid == std::process::id() {
        return;
    }
    let deadline = std::time::Instant::now() + limit;
    while process_running(pid) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

#[cfg(not(windows))]
fn wait_for_process_exit(_pid: u32, _limit: std::time::Duration) {}

#[cfg(windows)]
fn process_running(pid: u32) -> bool {
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const WAIT_OBJECT_0: u32 = 0;
    const WAIT_TIMEOUT: u32 = 0x102;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(
            desired_access: u32,
            inherit_handle: i32,
            process_id: u32,
        ) -> *mut core::ffi::c_void;
        fn WaitForSingleObject(handle: *mut core::ffi::c_void, milliseconds: u32) -> u32;
        fn CloseHandle(object: *mut core::ffi::c_void) -> i32;
    }

    // SAFETY: `pid` is the PID of the process that spawned us; the handle is
    // closed before returning and never reused.
    let handle = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        // Gone, or not ours to open: either way it cannot hold the port.
        return false;
    }
    let status = unsafe { WaitForSingleObject(handle, 0) };
    // SAFETY: `handle` came from OpenProcess and is not used afterwards.
    unsafe { CloseHandle(handle) };
    match status {
        WAIT_OBJECT_0 => false,
        WAIT_TIMEOUT => true,
        // WAIT_FAILED and anything unexpected must not hang startup.
        _ => false,
    }
}

async fn run_proxy_sweep_once(state: &AppState, client: &reqwest::Client) {
    let Some(_activity) = state.maintenance().try_activity() else {
        return;
    };
    // A replica mirrors the entries its primary refreshes.
    if state.store.site_role().await != sepia_gateway::replication::SiteRole::Replica
        && let Ok(due) = state.store.due_proxy_subscriptions().await
    {
        for subscription in due {
            if let Err(message) = sepia_gateway::proxy_refresh::refresh_scheduled_subscription(
                state,
                subscription.id,
                client,
            )
            .await
            {
                eprintln!("proxy subscription sweep failed: {message}");
            }
        }
    }
    if let Ok(ids) = state.store.proxy_entry_ids().await {
        state.proxies.prune_clients(&ids);
    }
}

#[cfg(test)]
mod proxy_sweep_tests {
    use super::{AppState, Duration, run_proxy_sweep_once};
    use axum::{Router, extract::State, http::Uri};
    use sepia_gateway::{Store, replication::SiteRole};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::sync::broadcast::error::TryRecvError;

    #[tokio::test]
    async fn sweep_respects_maintenance_and_replica_role_and_continues_after_failure() {
        let calls = Arc::new(AtomicUsize::new(0));
        let router = Router::new()
            .fallback(
                |State(calls): State<Arc<AtomicUsize>>, uri: Uri| async move {
                    calls.fetch_add(1, Ordering::Relaxed);
                    if uri.path() == "/empty" {
                        ""
                    } else {
                        "http://127.0.0.1:8001"
                    }
                },
            )
            .with_state(calls.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(axum::serve(listener, router).into_future());
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        for replica in [true, false] {
            let directory = tempfile::tempdir().unwrap();
            let store = Store::connect(&directory.path().join("sweep.db"))
                .await
                .unwrap();
            if replica {
                let label = format!("sample {}", address.port());
                store
                    .bootstrap_with_role(
                        &format!("column{}", address.port()),
                        &label,
                        &label,
                        &label,
                        Some(SiteRole::Replica),
                    )
                    .await
                    .unwrap();
            }
            let state = AppState::for_testing(store.clone()).await;
            let pool = store.create_proxy_pool("Sweep", 3, 60).await.unwrap();
            for path in ["empty", "nodes"] {
                store
                    .create_proxy_subscription(
                        pool.id,
                        &format!("http://{address}/{path}"),
                        "raw",
                        3600,
                        true,
                    )
                    .await
                    .unwrap();
            }
            let mut events = state.events.subscribe();
            let guard = state
                .maintenance()
                .enter(Duration::from_secs(1))
                .await
                .unwrap();
            run_proxy_sweep_once(&state, &client).await;
            assert_eq!(calls.load(Ordering::Relaxed), 0);
            drop(guard);
            run_proxy_sweep_once(&state, &client).await;
            if replica {
                assert_eq!(calls.load(Ordering::Relaxed), 0);
            } else {
                assert_eq!(calls.load(Ordering::Relaxed), 2);
                assert_eq!(store.proxy_entries(pool.id).await.unwrap().len(), 1);
                assert_eq!(events.try_recv().unwrap(), ["providers", "routes"]);
                run_proxy_sweep_once(&state, &client).await;
                assert_eq!(calls.load(Ordering::Relaxed), 2);
            }
            assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
        }
        server.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::secure_cookie_for;

    #[test]
    fn http_loopback_cookie_opt_in_covers_any_all_interfaces_port() {
        assert!(!secure_cookie_for("0.0.0.0:5000", true, true));
        assert!(!secure_cookie_for("0.0.0.0:8899", true, true));
        assert!(secure_cookie_for("0.0.0.0:8899", true, false));
        assert!(secure_cookie_for("192.168.10.19:8899", true, true));
        assert!(!secure_cookie_for("127.0.0.1:8899", false, false));
    }
}
