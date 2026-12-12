//! Copyable client-key storage and the admin TOTP table migration.
//!
//! Covers the new single-INSERT create path, the legacy rows that stay
//! hash-only, secret validation/duplicate reporting and the `admin_totp`
//! schema required by second-factor enrollment.

use sepia_gateway::{KeyStore, Store, UpsertClientKey, store::UserRole};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

fn key_input(name: &str, secret: Option<&str>) -> UpsertClientKey {
    UpsertClientKey {
        name: name.into(),
        models: vec!["*".into()],
        token_limit: 0,
        max_amount_micros: 0,
        rpm: 0,
        tpm: 0,
        expires_at: None,
        secret: secret.map(str::to_string),
    }
}

#[tokio::test]
async fn copyable_keys_round_trip_and_legacy_keys_stay_hash_only() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("client-keys.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let secret = "abcdefghijklmnop.qrstuvwx";

    let id = store
        .create_copyable_client_key(
            key_input("copyable", Some(secret)),
            Some(true),
            Some(false),
            &keys,
        )
        .await
        .unwrap();
    let listed = store.client_keys().await.unwrap();
    let row = listed.iter().find(|key| key.id == id).unwrap();
    assert!(row.copyable, "a new key must be copyable");
    assert!(row.mcp_enabled, "the explicit MCP read grant is stored");
    assert!(!row.mcp_write);
    assert_eq!(
        row.token_hint, None,
        "a copyable key must not grow a partial display hint"
    );
    assert_eq!(
        store
            .copyable_client_key(id, &keys)
            .await
            .unwrap()
            .unwrap()
            .as_str(),
        secret
    );

    let legacy = store
        .create_client_key(key_input("legacy", Some("legacy-secret-123")))
        .await
        .unwrap();
    assert_eq!(
        store
            .authenticate_client("legacy-secret-123")
            .await
            .unwrap()
            .expect("a legacy hash-only key keeps working")
            .id,
        legacy.id
    );
    let listed = store.client_keys().await.unwrap();
    let legacy_row = listed.iter().find(|key| key.id == legacy.id).unwrap();
    assert!(
        !legacy_row.copyable,
        "legacy rows keep no reversible secret"
    );
    assert!(
        legacy_row.token_hint.is_some(),
        "legacy rows keep their display hint"
    );
    assert!(
        store
            .copyable_client_key(legacy.id, &keys)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .copyable_client_key(999_999, &keys)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn blank_secret_is_generated_and_validated_secrets_are_enforced() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("generated.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();

    let generated = store
        .create_copyable_client_key(key_input("generated", None), None, None, &keys)
        .await
        .unwrap();
    let revealed = store
        .copyable_client_key(generated, &keys)
        .await
        .unwrap()
        .unwrap();
    let authenticated = store
        .authenticate_client(revealed.as_str())
        .await
        .unwrap()
        .expect("a generated secret authenticates its key");
    assert_eq!(authenticated.id, generated);

    let short = store
        .create_copyable_client_key(key_input("short", Some("too-short")), None, None, &keys)
        .await
        .unwrap_err();
    assert!(short.contains("16 to 256"), "{short}");
    let spaced = store
        .create_copyable_client_key(
            key_input("spaced", Some("not a valid client key secret")),
            None,
            None,
            &keys,
        )
        .await
        .unwrap_err();
    assert!(spaced.contains("may only contain"), "{spaced}");
    let external = store
        .create_copyable_client_key(
            key_input("external", Some("abcdefghijklmnopqrstuvw=")),
            None,
            None,
            &keys,
        )
        .await
        .unwrap();
    assert!(external > 0, "a trailing = is part of the alphabet");
}

#[tokio::test]
async fn duplicate_secret_is_reported_without_echoing_it() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("duplicate.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let secret = "duplicate-secret.value";
    store
        .create_copyable_client_key(key_input("first", Some(secret)), None, None, &keys)
        .await
        .unwrap();
    let error = store
        .create_copyable_client_key(key_input("second", Some(secret)), None, None, &keys)
        .await
        .unwrap_err();
    assert_eq!(error, "client key secret is already in use");
    assert!(!error.contains(secret));
    let lowered = error.to_ascii_lowercase();
    assert!(!lowered.contains("unique") && !lowered.contains("duplicate"));
}

#[tokio::test]
async fn admin_totp_table_has_its_columns_and_cascades_with_the_user() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("totp.db");
    let store = Store::connect(&path).await.unwrap();
    let user = store
        .create_user("totp-admin", "password12345", UserRole::Admin)
        .await
        .unwrap();
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&path)
                .foreign_keys(true),
        )
        .await
        .unwrap();

    sqlx::query(
        "INSERT INTO admin_totp (user_id, nonce, ciphertext, pending_until, last_step, attempts, window_start, pending_session_hash) VALUES (?, 'nonce', 'ciphertext', 0, -1, 0, 0, 'session')",
    )
    .bind(user.id)
    .execute(&pool)
    .await
    .expect("the admin_totp row uses the migrated columns");

    let pending: i64 = sqlx::query_scalar("SELECT last_step FROM admin_totp WHERE user_id = ?")
        .bind(user.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        pending, -1,
        "a start ceremony is marked with last_step = -1"
    );

    sqlx::query("DELETE FROM users WHERE id = ?")
        .bind(user.id)
        .execute(&pool)
        .await
        .unwrap();
    let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM admin_totp WHERE user_id = ?")
        .bind(user.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(remaining, 0, "deleting the user drops its enrollment");
}
