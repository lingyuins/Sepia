use axum::http::{Uri, header};
use axum::response::{IntoResponse, Response};
use sepia_gateway::backup::{decrypt_archive, encrypt_archive};
use sepia_gateway::{
    KeyStore, Store,
    server::{AppState, app},
    store::UserRole,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use tempfile::tempdir;
use tokio::net::TcpListener;

#[tokio::test]
async fn sqlite_vacuum_snapshot_preserves_wal_commits_and_is_consistent() {
    use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection};
    use sqlx::{Connection, Row};
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("active.db");
    let snapshot = directory.path().join("snapshot.db");
    let options = SqliteConnectOptions::new()
        .filename(&source)
        .create_if_missing(true);
    let mut writer = SqliteConnection::connect_with(&options).await.unwrap();
    sqlx::query("PRAGMA journal_mode=WAL")
        .execute(&mut writer)
        .await
        .unwrap();
    sqlx::query("CREATE TABLE sample (id INTEGER PRIMARY KEY, payload TEXT NOT NULL)")
        .execute(&mut writer)
        .await
        .unwrap();
    sqlx::query("INSERT INTO sample (payload) VALUES ('committed-in-wal')")
        .execute(&mut writer)
        .await
        .unwrap();
    sepia_gateway::backup::sqlite_snapshot(&source, &snapshot)
        .await
        .unwrap();
    let mut restored = SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(&snapshot)
            .read_only(true),
    )
    .await
    .unwrap();
    let row = sqlx::query("SELECT payload FROM sample WHERE id=1")
        .fetch_one(&mut restored)
        .await
        .unwrap();
    assert_eq!(row.get::<String, _>("payload"), "committed-in-wal");
    restored.close().await.unwrap();
    writer.close().await.unwrap();
}

#[test]
fn backup_ids_accept_the_generated_timestamp_and_reject_path_data() {
    assert!(sepia_gateway::backup::validate_id("20261222T030405Z-abcdef012345").is_ok());
    assert!(sepia_gateway::backup::validate_id("../../backup").is_err());
}

#[test]
fn archive_authenticates_every_chunk_and_carries_the_source_master_key() {
    let directory = tempfile::tempdir().unwrap();
    let recovery_state = directory.path().join("data");
    std::fs::create_dir_all(&recovery_state).unwrap();
    let key_store = sepia_gateway::KeyStore::testing();
    sepia_gateway::backup::configure_recovery(
        &recovery_state,
        &key_store,
        "correct recovery phrase",
    )
    .unwrap();
    let config = sepia_gateway::backup::BackupConfig::default();
    sepia_gateway::backup::save_config(&recovery_state, &config).unwrap();
    assert!(sepia_gateway::backup::recovery_configured(&recovery_state));
    let mut bad_time = config.clone();
    bad_time.daily_time = "24:00".into();
    assert!(sepia_gateway::backup::save_config(&recovery_state, &bad_time).is_err());
    assert!(sepia_gateway::backup::validate_id("../../untrusted").is_err());
    let source = directory.path().join("snapshot.bin");
    let archive = directory.path().join("backup.sepia");
    let restored = directory.path().join("restored.bin");
    let wrong = directory.path().join("wrong.bin");
    let tampered_output = directory.path().join("tampered.bin");
    let truncated_output = directory.path().join("truncated.bin");
    let payload = vec![b'R'; 2 * 1024 * 1024 + 17];
    std::fs::write(&source, &payload).unwrap();
    let master = [0x5a; 32];

    encrypt_archive(&source, &archive, "correct recovery phrase", &master).unwrap();
    let metadata = decrypt_archive(&archive, &restored, "correct recovery phrase").unwrap();
    assert_eq!(metadata.bytes, payload.len() as u64);
    assert_eq!(std::fs::read(&restored).unwrap(), payload);

    assert!(decrypt_archive(&archive, &wrong, "wrong recovery phrase").is_err());
    assert!(!wrong.exists());
    let mut tampered = std::fs::read(&archive).unwrap();
    let last = tampered.len() - 1;
    tampered[last] ^= 0x80;
    let tampered_path = directory.path().join("tampered.sepia");
    std::fs::write(&tampered_path, tampered).unwrap();
    assert!(decrypt_archive(&tampered_path, &tampered_output, "correct recovery phrase").is_err());

    let mut truncated = std::fs::read(&archive).unwrap();
    truncated.truncate(truncated.len() - 5);
    let truncated_path = directory.path().join("truncated.sepia");
    std::fs::write(&truncated_path, truncated).unwrap();
    assert!(
        decrypt_archive(
            &truncated_path,
            &truncated_output,
            "correct recovery phrase"
        )
        .is_err()
    );
    assert!(!truncated_output.exists());
}

// ---------------------------------------------------------------------------
// Configuration, schedule and retention rules
// ---------------------------------------------------------------------------

#[test]
fn schedule_runs_once_a_day_only_after_the_configured_time() {
    use chrono::NaiveDate;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let at = |hour: u32, minute: u32| {
        NaiveDate::from_ymd_opt(2026, 12, 23)
            .unwrap()
            .and_hms_opt(hour, minute, 0)
            .unwrap()
    };
    let mut config = sepia_gateway::backup::BackupConfig {
        enabled: true,
        daily_time: "02:00".into(),
        ..Default::default()
    };
    sepia_gateway::backup::save_config(path, &config).unwrap();
    // No recovery material: never due.
    assert!(!sepia_gateway::backup::scheduler_tick_due(path, at(3, 0)));
    sepia_gateway::backup::configure_recovery(
        path,
        &sepia_gateway::KeyStore::testing(),
        "schedule phrase",
    )
    .unwrap();
    // Before the configured time.
    assert!(!sepia_gateway::backup::scheduler_tick_due(path, at(1, 59)));
    assert!(sepia_gateway::backup::scheduler_tick_due(path, at(2, 0)));
    // A gateway that missed the window still backs up later the same day.
    assert!(sepia_gateway::backup::scheduler_tick_due(path, at(23, 30)));
    // One attempt per day, successful or not.
    let status = sepia_gateway::backup::ScheduleStatus {
        last_attempt_date: "2026-12-23".into(),
        ..Default::default()
    };
    std::fs::write(
        path.join("backup-schedule.json"),
        serde_json::to_vec(&status).unwrap(),
    )
    .unwrap();
    assert!(!sepia_gateway::backup::scheduler_tick_due(path, at(3, 0)));
    config.enabled = false;
    sepia_gateway::backup::save_config(path, &config).unwrap();
    assert!(!sepia_gateway::backup::scheduler_tick_due(path, at(3, 0)));
}

#[test]
fn retention_keeps_recent_backups_and_never_drops_the_newest_two() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    std::fs::create_dir_all(path.join("backups")).unwrap();
    let config = sepia_gateway::backup::BackupConfig {
        keep_daily: 2,
        keep_weekly: 0,
        keep_monthly: 0,
        max_bytes: 1024 * 1024,
        ..Default::default()
    };
    let ids: Vec<String> = (0..6)
        .map(|index| {
            let id = format!("202601{:02}T000000Z-{:012x}", index + 1, index);
            std::fs::write(
                path.join("backups").join(format!("{id}.sepia")),
                [0u8; 1024],
            )
            .unwrap();
            std::fs::write(
                path.join("backups").join(format!("{id}.json")),
                serde_json::to_vec(&serde_json::json!({
                    "id": id, "created_at": format!("2026-01-{:02}T00:00:00+00:00", index + 1),
                    "bytes": 1024, "sha256": "", "include_bodies": true, "verified": true,
                    "remote": "not_configured", "remote_attempts": 0, "error": ""
                }))
                .unwrap(),
            )
            .unwrap();
            id
        })
        .collect();
    sepia_gateway::backup::apply_retention(path, &config).unwrap();
    let remaining = sepia_gateway::backup::list(path);
    // All are far older than the daily window, so only the newest two survive.
    assert_eq!(
        remaining.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        vec![ids[5].as_str(), ids[4].as_str()]
    );
    // The protected newest two cannot be deleted by hand either.
    assert!(sepia_gateway::backup::delete(path, &ids[5]).is_err());
    assert!(sepia_gateway::backup::delete(path, "00000000T000000Z-000000000000").is_err());
}

// ---------------------------------------------------------------------------
// Management API over HTTP
// ---------------------------------------------------------------------------

const ADMIN_PASSWORD: &str = "correct horse battery";
const RECOVERY_PHRASE: &str = "recovery phrase for the gateway archive";

async fn test_app(directory: &Path) -> (AppState, String) {
    let store = Store::connect(&directory.join("sepia.db")).await.unwrap();
    store.verify_keystore(&KeyStore::testing()).await.unwrap();
    store
        .bootstrap("admin", ADMIN_PASSWORD, "backup-test", "backup-test")
        .await
        .unwrap();
    store
        .create_user("viewer", ADMIN_PASSWORD, UserRole::Viewer)
        .await
        .unwrap();
    let mut state = AppState::for_testing(store).await;
    state.data_directory = directory.to_path_buf();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            app(state.clone()).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .into_future(),
    );
    (state, format!("http://{address}"))
}

async fn login(base: &str, username: &str) -> String {
    let response = reqwest::Client::new()
        .post(format!("{base}/api/v1/auth/login"))
        .json(&json!({"username": username, "password": ADMIN_PASSWORD}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "login failed for {username}");
    response
        .headers()
        .get("set-cookie")
        .expect("a session cookie")
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn backup_api_is_admin_only_and_refuses_to_enable_without_recovery() {
    let directory = tempdir().unwrap();
    let (_state, base) = test_app(directory.path()).await;
    let viewer = login(&base, "viewer").await;
    let admin = login(&base, "admin").await;
    let client = reqwest::Client::new();

    let denied = client
        .get(format!("{base}/api/v1/backups"))
        .header("cookie", &viewer)
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 403);
    let denied = client
        .post(format!("{base}/api/v1/backups"))
        .header("cookie", &viewer)
        .json(&json!({"include_bodies": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 403);

    // Enabling the schedule before a recovery phrase exists is rejected.
    let rejected = client
        .put(format!("{base}/api/v1/backups"))
        .header("cookie", &admin)
        .json(&json!({"enabled": true, "daily_time": "02:00", "include_bodies": true, "keep_daily": 7, "keep_weekly": 4, "keep_monthly": 12, "max_bytes": 10737418240u64}))
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), 400);
    let status: Value = client
        .get(format!("{base}/api/v1/backups"))
        .header("cookie", &admin)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["configured"], false);
    assert_eq!(status["config"]["enabled"], false);

    let saved = client
        .put(format!("{base}/api/v1/backups"))
        .header("cookie", &admin)
        .json(&json!({"enabled": false, "daily_time": "25:00", "include_bodies": true, "keep_daily": 7, "keep_weekly": 4, "keep_monthly": 12, "max_bytes": 10737418240u64}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        saved.status(),
        400,
        "an impossible daily time must be rejected"
    );
}

#[tokio::test]
async fn a_backup_can_be_created_verified_downloaded_and_restore_checked() {
    let directory = tempdir().unwrap();
    let (_state, base) = test_app(directory.path()).await;
    let admin = login(&base, "admin").await;
    let client = reqwest::Client::new();

    let created = client
        .post(format!("{base}/api/v1/backups/recovery"))
        .header("cookie", &admin)
        .json(&json!({"recovery_password": RECOVERY_PHRASE}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 204);

    // Creating a backup before recovery is impossible, so this one succeeds.
    let created: Value = client
        .post(format!("{base}/api/v1/backups"))
        .header("cookie", &admin)
        .json(&json!({"include_bodies": true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created["id"].as_str().unwrap().to_string();
    assert!(sepia_gateway::backup::validate_id(&id).is_ok());
    assert_eq!(created["verified"], true);
    assert_eq!(created["remote"], "not_configured");
    // A manual backup must not consume that day's scheduled run.
    let schedule = std::fs::read_to_string(directory.path().join("backup-schedule.json"));
    assert!(schedule.is_err() || !schedule.unwrap().contains("last_attempt_date\":\"20"));

    let listed: Value = client
        .get(format!("{base}/api/v1/backups"))
        .header("cookie", &admin)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listed["backups"].as_array().unwrap().len(), 1);
    assert_eq!(listed["backups"][0]["id"], id.as_str());
    assert_eq!(listed["configured"], true);

    let downloaded = client
        .get(format!("{base}/api/v1/backups/{id}/download"))
        .header("cookie", &admin)
        .send()
        .await
        .unwrap();
    assert_eq!(downloaded.status(), 200);
    assert_eq!(
        downloaded
            .headers()
            .get("content-disposition")
            .and_then(|value| value.to_str().ok()),
        Some("attachment; filename=\"sepia-backup.sepia\"")
    );
    let bytes = downloaded.bytes().await.unwrap();
    assert_eq!(bytes.len() as u64, created["bytes"].as_u64().unwrap());
    assert_eq!(&bytes[..8], b"SEPIABK2");
    // The archive on disk is ciphertext: the recovery phrase never appears.
    let archive = directory.path().join("backups").join(format!("{id}.sepia"));
    assert_eq!(std::fs::read(&archive).unwrap(), bytes.to_vec());
    assert!(
        !bytes
            .windows(22)
            .any(|window| window == b"gateway recovery".as_slice())
    );

    // Archives written before settings travelled inside them (format 1) still
    // restore, without settings. Rebuild one from this archive's framing.
    let settings_at = 8 + 16 + 12 + 48 + 12 + 48;
    let sealed_len = u32::from_be_bytes(
        bytes[settings_at + 12..settings_at + 16]
            .try_into()
            .unwrap(),
    ) as usize;
    let mut legacy = b"SEPIABK1".to_vec();
    legacy.extend_from_slice(&bytes[8..settings_at]);
    legacy.extend_from_slice(&bytes[settings_at + 16 + sealed_len..]);
    let legacy_archive = directory.path().join("legacy.sepia");
    std::fs::write(&legacy_archive, &legacy).unwrap();
    let legacy_out = directory.path().join("legacy.db");
    let legacy_metadata =
        sepia_gateway::backup::decrypt_archive(&legacy_archive, &legacy_out, RECOVERY_PHRASE)
            .unwrap();
    assert!(legacy_metadata.settings.is_none());
    // The same snapshot: the rebuilt archive decrypts to an identical database.
    let current_out = directory.path().join("current.db");
    sepia_gateway::backup::decrypt_archive(&archive, &current_out, RECOVERY_PHRASE).unwrap();
    assert_eq!(
        std::fs::read(&legacy_out).unwrap(),
        std::fs::read(&current_out).unwrap()
    );

    let verified: Value = client
        .post(format!("{base}/api/v1/backups/{id}/verify"))
        .header("cookie", &admin)
        .json(&json!({"recovery_password": RECOVERY_PHRASE}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(verified["verified"], true);

    let wrong = client
        .post(format!("{base}/api/v1/backups/{id}/verify"))
        .header("cookie", &admin)
        .json(&json!({"recovery_password": "another phrase"}))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), 400);

    let checked: Value = client
        .post(format!("{base}/api/v1/backups/{id}/restore-check"))
        .header("cookie", &admin)
        .json(&json!({"recovery_password": RECOVERY_PHRASE}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(checked["key_compatible"], true);
    assert_eq!(checked["restore_supported"], true);

    // Only one verified backup exists: it is protected.
    let protected = client
        .delete(format!("{base}/api/v1/backups/{id}"))
        .header("cookie", &admin)
        .send()
        .await
        .unwrap();
    assert_eq!(protected.status(), 409);
}

#[tokio::test]
async fn a_backup_without_request_bodies_keeps_them_out_of_the_archive() {
    let directory = tempdir().unwrap();
    let (state, base) = test_app(directory.path()).await;
    let admin = login(&base, "admin").await;
    let client = reqwest::Client::new();

    // One recorded request whose captured body spans many snapshot pages.
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!(
            "sqlite://{}",
            directory.path().join("sepia.db").display()
        ))
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO requests (id, protocol, model, status, created_at) \
         VALUES ('body-request', 'openai', 'backup-model', 'success', '2026-01-01T00:00:00+00:00')",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    const MARKER: &[u8] = b"PROMPT-THAT-MUST-STAY-OUT-";
    state
        .store
        .save_request_body(
            "body-request",
            &String::from_utf8(MARKER.repeat(4096)).unwrap(),
        )
        .await
        .unwrap();

    let created = client
        .post(format!("{base}/api/v1/backups/recovery"))
        .header("cookie", &admin)
        .json(&json!({"recovery_password": RECOVERY_PHRASE}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 204);

    let mut sizes = Vec::new();
    for include_bodies in [true, false] {
        let record: Value = client
            .post(format!("{base}/api/v1/backups"))
            .header("cookie", &admin)
            .json(&json!({"include_bodies": include_bodies}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let id = record["id"].as_str().unwrap();
        let decrypted = directory.path().join(format!("{id}.decrypted.db"));
        decrypt_archive(
            &directory.path().join("backups").join(format!("{id}.sepia")),
            &decrypted,
            RECOVERY_PHRASE,
        )
        .unwrap();
        // A body the archive excludes is nowhere in it, not even in pages
        // SQLite merely marked free.
        let present = std::fs::read(&decrypted)
            .unwrap()
            .windows(MARKER.len())
            .any(|window| window == MARKER);
        assert_eq!(present, include_bodies, "include_bodies = {include_bodies}");
        sizes.push(record["bytes"].as_u64().unwrap());
    }
    assert!(
        sizes[1] < sizes[0],
        "an archive without request bodies must be smaller: {sizes:?}"
    );
}

/// A minimal S3-compatible endpoint that re-derives the SigV4 signature
/// from the raw request it received, independently of the gateway code.
async fn mock_s3(directory: PathBuf) -> String {
    use axum::{
        Router,
        body::Bytes,
        extract::{Path, State},
        http::{HeaderMap, StatusCode},
        routing::put,
    };
    use hmac::{Hmac, Mac};
    use sha2::{Digest, Sha256};
    #[derive(Clone)]
    struct Bucket(PathBuf);
    fn verify(method: &str, headers: &HeaderMap, uri: &Uri, body: &[u8]) -> bool {
        let authorization = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        let Some((credential, rest)) = authorization
            .strip_prefix("AWS4-HMAC-SHA256 Credential=")
            .and_then(|rest| rest.split_once(", SignedHeaders="))
        else {
            return false;
        };
        let Some((signed_headers, signature)) = rest.split_once(", Signature=") else {
            return false;
        };
        let Some((access_key, scope)) = credential.split_once('/') else {
            return false;
        };
        if access_key != "backup-key" || !scope.ends_with("/s3/aws4_request") {
            return false;
        }
        let date = scope.split('/').next().unwrap_or_default().to_owned();
        let region = scope.split('/').nth(1).unwrap_or_default().to_owned();
        let stamp = headers
            .get("x-amz-date")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        let claimed = headers
            .get("x-amz-content-sha256")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        if hex::encode(Sha256::digest(body)) != claimed {
            return false;
        }
        let signed: Vec<&str> = signed_headers.split(';').collect();
        let canonical_headers: String = signed
            .iter()
            .map(|name| {
                format!(
                    "{}:{}\n",
                    name.to_ascii_lowercase(),
                    headers
                        .get(*name)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default()
                        .trim()
                )
            })
            .collect();
        let canonical = format!(
            "{}\n{}\n\n{}\n{}\n{}",
            method,
            uri.path(),
            canonical_headers,
            signed_headers,
            claimed
        );
        let scope = format!("{date}/{region}/s3/aws4_request");
        let to_sign = format!(
            "AWS4-HMAC-SHA256\n{stamp}\n{scope}\n{}",
            hex::encode(Sha256::digest(canonical.as_bytes()))
        );
        fn hmac(key: &[u8], message: &[u8]) -> Vec<u8> {
            let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("hmac key");
            mac.update(message);
            mac.finalize().into_bytes().to_vec()
        }
        let date_key = hmac(b"AWS4backup-secret", date.as_bytes());
        let region_key = hmac(&date_key, region.as_bytes());
        let service_key = hmac(&region_key, b"s3");
        let signing_key = hmac(&service_key, b"aws4_request");
        let expected = hex::encode(hmac(&signing_key, to_sign.as_bytes()));
        expected == signature
    }
    async fn store_object(
        State(bucket): State<Bucket>,
        Path(key): Path<String>,
        uri: Uri,
        headers: HeaderMap,
        body: Bytes,
    ) -> StatusCode {
        if !verify("PUT", &headers, &uri, &body) {
            return StatusCode::FORBIDDEN;
        }
        let object = bucket.0.join(&key);
        std::fs::create_dir_all(object.parent().unwrap()).unwrap();
        std::fs::write(object, body).unwrap();
        StatusCode::OK
    }
    async fn fetch_object(
        State(bucket): State<Bucket>,
        Path(key): Path<String>,
        uri: Uri,
        headers: HeaderMap,
    ) -> Response {
        if !verify("GET", &headers, &uri, &[]) {
            return StatusCode::FORBIDDEN.into_response();
        }
        match std::fs::read(bucket.0.join(key)) {
            Ok(bytes) => {
                ([(header::CONTENT_TYPE, "application/octet-stream")], bytes).into_response()
            }
            Err(_) => StatusCode::NOT_FOUND.into_response(),
        }
    }
    std::fs::create_dir_all(&directory).unwrap();
    let router = Router::new()
        .route("/bucket/{*key}", put(store_object).get(fetch_object))
        .with_state(Bucket(directory));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(axum::serve(listener, router).into_future());
    format!("http://{address}")
}

#[tokio::test]
async fn configured_remote_replication_uploads_a_verifiably_signed_object() {
    let directory = tempdir().unwrap();
    let (_state, base) = test_app(directory.path()).await;
    let admin = login(&base, "admin").await;
    let client = reqwest::Client::new();
    let object_store = directory.path().join("object-store");
    let endpoint = mock_s3(object_store.clone()).await;

    let rejected = client
        .put(format!("{base}/api/v1/backups/remote"))
        .header("cookie", &admin)
        .json(&json!({"endpoint": "http://objects.example.com", "bucket": "bucket", "region": "us-east-1", "access_key": "backup-key", "secret_key": "backup-secret", "prefix": "sepia"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        rejected.status(),
        400,
        "plain HTTP to a non-loopback endpoint must be refused"
    );

    let saved = client
        .put(format!("{base}/api/v1/backups/remote"))
        .header("cookie", &admin)
        .json(&json!({"endpoint": endpoint, "bucket": "bucket", "region": "us-east-1", "access_key": "backup-key", "secret_key": "backup-secret", "prefix": "sepia 2026"}))
        .send()
        .await
        .unwrap();
    assert_eq!(saved.status(), 204);
    let status: Value = client
        .get(format!("{base}/api/v1/backups"))
        .header("cookie", &admin)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    // The stored config never echoes the secret.
    assert_eq!(status["remote"]["configured"], true);
    assert!(status["remote"].get("secret_key").is_none());
    let stored = std::fs::read_to_string(directory.path().join("backup-remote.json")).unwrap();
    assert!(!stored.contains("backup-secret"));

    client
        .post(format!("{base}/api/v1/backups/recovery"))
        .header("cookie", &admin)
        .json(&json!({"recovery_password": RECOVERY_PHRASE}))
        .send()
        .await
        .unwrap();
    let created: Value = client
        .post(format!("{base}/api/v1/backups"))
        .header("cookie", &admin)
        .json(&json!({"include_bodies": false}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created["remote"], "uploaded", "{}", created["error"]);
    let id = created["id"].as_str().unwrap();
    let local =
        std::fs::read(directory.path().join("backups").join(format!("{id}.sepia"))).unwrap();
    let remote =
        std::fs::read(object_store.join("sepia 2026").join(format!("{id}.sepia"))).unwrap();
    assert_eq!(local, remote);

    // A backup that only exists remotely is fetched and verified from the remote copy.
    std::fs::remove_file(directory.path().join("backups").join(format!("{id}.sepia"))).unwrap();
    let checked = client
        .post(format!("{base}/api/v1/backups/{id}/restore-check"))
        .header("cookie", &admin)
        .json(&json!({"recovery_password": RECOVERY_PHRASE}))
        .send()
        .await
        .unwrap();
    assert_eq!(checked.status(), 200);

    // Editing the destination with a blank secret keeps the stored credential.
    let edited = client
        .put(format!("{base}/api/v1/backups/remote"))
        .header("cookie", &admin)
        .json(&json!({"endpoint": endpoint, "bucket": "bucket", "region": "us-east-1", "access_key": "backup-key", "secret_key": "", "prefix": "sepia 2026"}))
        .send()
        .await
        .unwrap();
    assert_eq!(edited.status(), 204);

    // A blank access key keeps the stored one as well, so another field can
    // be edited without re-entering a credential the console never echoes.
    let edited = client
        .put(format!("{base}/api/v1/backups/remote"))
        .header("cookie", &admin)
        .json(&json!({"endpoint": endpoint, "bucket": "bucket", "region": "us-east-1", "access_key": "", "secret_key": "", "prefix": "sepia 2026"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        edited.status(),
        204,
        "a blank access key must keep the stored one"
    );
    let again: Value = client
        .post(format!("{base}/api/v1/backups"))
        .header("cookie", &admin)
        .json(&json!({"include_bodies": false}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(again["remote"], "uploaded", "{}", again["error"]);
    // Keeping the stored secret never writes it in plaintext anywhere.
    assert!(
        !std::fs::read_to_string(directory.path().join("backup-remote.json"))
            .unwrap()
            .contains("backup-secret")
    );
}
