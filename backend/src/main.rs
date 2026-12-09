use sepia_gateway::{
    KeyStore, default_data_directory,
    server::{AppState, app},
};

#[tokio::main]
async fn main() -> Result<(), String> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    if !arguments.is_empty() {
        return migrate_database(&arguments).await;
    }
    let directory = std::env::var_os("SEPIA_DATA_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(default_data_directory);
    // Resolve once against the launch directory, before handoff or chdir.
    // Every database, key and staged-update path must retain this anchor.
    let directory = std::path::absolute(&directory)
        .map_err(|error| format!("data directory {}: {error}", directory.display()))?;
    std::fs::create_dir_all(&directory)
        .map_err(|error| format!("data directory {}: {error}", directory.display()))?;
    // An in-app update restart on Windows spawns this process while the parent
    // still holds the listen port, so wait for the parent to exit before
    // touching the database or the port.
    await_handoff_parent();
    // A staged in-app update lives in the data directory, so it also takes
    // effect after container restarts where the image binary is read-only.
    if let Some((binary, frontend)) = sepia_gateway::self_update::handoff_target(&directory) {
        println!("Handing off to staged update {}", binary.display());
        return sepia_gateway::self_update::restart_process(&binary, &frontend, &directory);
    }
    let frontend_directory = if let Some(directory) = std::env::var_os("SEPIA_FRONTEND_DIR") {
        std::path::PathBuf::from(directory)
    } else {
        let working_directory =
            std::env::current_dir().map_err(|error| format!("working directory: {error}"))?;
        let local = working_directory.join("frontend/dist");
        if local.is_dir() {
            local
        } else {
            std::env::current_exe()
                .map_err(|error| format!("executable path: {error}"))?
                .parent()
                .and_then(std::path::Path::parent)
                .ok_or("cannot locate packaged frontend directory")?
                .join("frontend/dist")
        }
    };
    std::env::set_current_dir(&directory)
        .map_err(|error| format!("data directory {}: {error}", directory.display()))?;
    let keys =
        if cfg!(debug_assertions) && std::env::var_os("SEPIA_DEV_INSECURE_KEYSTORE").is_some() {
            KeyStore::at(&directory.join("development-master-key"))
                .map_err(|error| format!("development keystore: {error}"))?
        } else {
            KeyStore::production_with_override(
                std::env::var("SEPIA_MASTER_KEY").ok().as_deref(),
                &directory,
            )?
        };
    let store = match std::env::var("SEPIA_DATABASE_URL") {
        Ok(url) => sepia_gateway::Store::connect_url(&url)
            .await
            .map_err(|error| format!("database connection failed: {error}"))?,
        Err(std::env::VarError::NotPresent) => {
            sepia_gateway::Store::connect(&directory.join("sepia.db"))
                .await
                .map_err(|error| format!("database {}: {error}", directory.display()))?
        }
        Err(error) => return Err(format!("SEPIA_DATABASE_URL: {error}")),
    };
    store.verify_keystore(&keys).await?;
    let _database_guard = store.acquire_instance_lock().await?;
    // A previous process may have died mid-request (crash, kill, self-update
    // exec): its pending/routing rows would spin forever on the live log.
    match store.recover_orphaned_requests().await {
        Ok(0) => {}
        Ok(recovered) => println!("Recovered {recovered} interrupted request(s) as cancelled"),
        Err(message) => eprintln!("orphaned request recovery failed: {message}"),
    }
    let address = std::env::var("SEPIA_LISTEN").unwrap_or_else(|_| "127.0.0.1:5000".into());
    let non_loopback = !address.starts_with("127.0.0.1:") && !address.starts_with("[::1]:");
    let trusted_proxy = std::env::var("SEPIA_TRUSTED_PROXY").ok().as_deref() == Some("true");
    let secure_cookie = non_loopback
        && !(address == "0.0.0.0:5000"
            && std::env::var("SEPIA_HTTP_LOOPBACK_COOKIE").ok().as_deref() == Some("true"));
    if non_loopback && !trusted_proxy {
        return Err("non-loopback listen requires SEPIA_TRUSTED_PROXY=true".into());
    }
    let listener = tokio::net::TcpListener::bind(&address)
        .await
        .map_err(|e| e.to_string())?;
    let snapshots = std::sync::Arc::new(
        sepia_gateway::snapshot::Snapshots::load(&store)
            .await
            .map_err(|error| format!("configuration snapshot: {error}"))?,
    );
    let mut plugin_runtime = sepia_gateway::plugin::PluginRuntime::new()?;
    plugin_runtime.reload(&store).await?;
    let _epoch_ticker = plugin_runtime.spawn_epoch_ticker();
    let plugins = sepia_gateway::plugin::shared(plugin_runtime);
    let bootstrap_token = std::env::var("SEPIA_BOOTSTRAP_TOKEN")
        .unwrap_or_else(|_| sepia_gateway::crypto::random_token("sepia_bootstrap_"));
    if !store.initialized().await? {
        sepia_gateway::bootstrap::ensure_token(&store, &directory, &bootstrap_token).await?;
        println!("Bootstrap token: {bootstrap_token}");
    }
    println!("Sepia gateway listening on http://{address}");
    let events = sepia_gateway::events::Events::new();
    if let Ok(url) = std::env::var("SEPIA_REDIS_URL") {
        events.attach_redis(&url, store.clone(), snapshots.clone());
    }
    // Retention sweep: run once at startup, then hourly. `body_retention_days`
    // is read fresh each pass (0/unset keeps history forever).
    {
        let store = store.clone();
        let events = events.clone();
        tokio::spawn(async move {
            loop {
                if let Err(message) = store.enforce_retention(&events).await {
                    eprintln!("retention sweep failed: {message}");
                }
                tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
            }
        });
    }
    // One runtime shared by the sweep and AppState so pruning hits the same
    // client cache the serving path uses.
    let proxies = sepia_gateway::proxy::ProxyRuntime::shared();
    // Proxy subscription sweep: enabled feeds refresh on their own
    // `refresh_seconds` cadence (checked every 60 s). A changed entry set
    // publishes the pool domains so consoles reload without polling.
    {
        let store = store.clone();
        let keys = keys.clone();
        let events = events.clone();
        let proxies = proxies.clone();
        tokio::spawn(async move {
            let client = match sepia_gateway::proxy_feed::feed_client() {
                Ok(client) => client,
                Err(message) => {
                    eprintln!("proxy subscription client: {message}");
                    return;
                }
            };
            loop {
                match store.due_proxy_subscriptions().await {
                    Ok(due) => {
                        for subscription in due {
                            let before = pool_entry_fingerprint(&store, subscription.pool_id).await;
                            if let Err(message) = store
                                .refresh_proxy_subscription(subscription.id, &client, &keys)
                                .await
                            {
                                eprintln!("proxy subscription sweep failed: {message}");
                                continue;
                            }
                            let after = pool_entry_fingerprint(&store, subscription.pool_id).await;
                            if before != after {
                                events.publish(&["providers", "routes"]);
                            }
                        }
                    }
                    Err(message) => eprintln!("proxy subscription sweep failed: {message}"),
                }
                // Deleted entries must not leave cached clients behind.
                if let Ok(ids) = store.proxy_entry_ids().await {
                    proxies.prune_clients(&ids);
                }
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            }
        });
    }
    let state = AppState {
        store,
        keys,
        http: std::sync::Arc::new(std::sync::Mutex::new((
            snapshots.get().connect_timeout_seconds,
            sepia_gateway::relay::protected_http_client(snapshots.get().connect_timeout_seconds)?,
        ))),
        bootstrap_token,
        data_directory: directory,
        frontend_directory,
        snapshots,
        ai_concurrency: Default::default(),
        password_login_limiter: Default::default(),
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
        proxies: proxies.clone(),
        tunnels: sepia_gateway::tunnel::shared(),
        events,
        live: sepia_gateway::live::LiveRequests::new(),
        response_tasks: Default::default(),
    };
    // sing-box sidecar sweep: keeps the local tunnel inlets in sync with the
    // enabled tunnel entries (spawn/respawn/restart on spec change, download
    // the binary on first use). No tunnel entries = no child process.
    sepia_gateway::tunnel::spawn_sweep(
        state.tunnels.clone(),
        state.store.clone(),
        state.keys.clone(),
        state.proxies.clone(),
        state.data_directory.clone(),
    );
    axum::serve(
        listener,
        app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await
    .map_err(|e| e.to_string())
}

async fn migrate_database(arguments: &[String]) -> Result<(), String> {
    if arguments.len() != 3 || arguments[0] != "migrate-database" || arguments[1] != "--source" {
        return Err("usage: sepia-gateway migrate-database --source <sqlite-path>".into());
    }
    let source = std::path::absolute(&arguments[2]).map_err(|error| error.to_string())?;
    let url = std::env::var("SEPIA_DATABASE_URL").map_err(|_| "SEPIA_DATABASE_URL is required")?;
    if sepia_gateway::database::DatabaseKind::from_url(&url)?
        != sepia_gateway::database::DatabaseKind::Postgres
    {
        return Err("migration destination must be PostgreSQL".into());
    }
    let directory = std::env::var_os("SEPIA_DATA_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(default_data_directory);
    let keys = KeyStore::existing_production(
        std::env::var("SEPIA_MASTER_KEY").ok().as_deref(),
        &directory,
    )?;
    sepia_gateway::database_migration::verify_source_key(&source, &keys).await?;
    let target = sepia_gateway::Store::connect_url(&url).await?;
    let _guard = target.acquire_instance_lock().await?;
    let summary =
        sepia_gateway::database_migration::migrate_sqlite_to_postgres(&source, &target).await?;
    target.verify_keystore(&keys).await?;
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

/// Identity + credential-presence snapshot of a pool's entries: the sweep
/// publishes SSE only when a refresh actually changed the set (including
/// password rotations, which keep the entry id but change the outbound URL).
async fn pool_entry_fingerprint(
    store: &sepia_gateway::Store,
    pool_id: i64,
) -> Vec<(i64, String, String, i64, String, bool, bool, Option<i64>)> {
    store
        .proxy_entries(pool_id)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|entry| {
            (
                entry.id,
                entry.scheme,
                entry.host,
                entry.port,
                entry.username,
                entry.has_secret,
                entry.is_tunnel,
                entry.local_port,
            )
        })
        .collect()
}
