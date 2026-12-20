//! Administrator two-factor authentication (RFC 6238 TOTP) and the one-time
//! plaintext copy of a client-key secret.
//!
//! The TOTP seed and every counter live in the `admin_totp` table (one row per
//! administrator account): `pending_until = 0` marks an active enrollment,
//! `last_step = -1` marks a pending one. Verification is replay-safe (a step
//! and every older step are refused once consumed) and attempt counts are
//! durable, so restarting the gateway cannot reset the throttle.
//!
//! The schema carries `pending_session_hash`: enrollment is bound to the
//! exact browser session that started it (the SHA-256 of its session cookie,
//! never the cookie itself). Starting enrollment requires re-entering the
//! current account password through the bounded login verification, and
//! only that session can confirm; the binding is cleared once active.
//!
//! Secret material is only ever held in memory as a [`Zeroizing`] value and is
//! encrypted with the gateway [`KeyStore`] before it reaches the database. No
//! handler logs a seed or a code.

use crate::crypto::KeyStore;
use crate::server::AppState;
use crate::store::{AdminSession, Store, UserRole};
use aes_gcm::aead::rand_core::RngCore;
use axum::{
    Extension, Json,
    extract::{ConnectInfo, Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use hmac::{Hmac, Mac};
use serde::Deserialize;
use serde_json::{Value, json};
use sha1::Sha1;
use sqlx::Row;
use std::net::SocketAddr;
use std::time::{SystemTime, UNIX_EPOCH};
use zeroize::Zeroizing;

/// RFC 6238 time step.
const STEP_SECONDS: i64 = 30;
/// Six-digit codes, as required by the console.
const DIGITS: u32 = 6;
/// Accept exactly one adjacent step of clock skew, as authenticators do.
const SKEW_STEPS: i64 = 1;
/// A started enrollment must be confirmed within ten minutes.
const PENDING_TTL_SECONDS: i64 = 600;
/// Verification attempts per rolling window, per account.
const ATTEMPT_WINDOW_SECONDS: i64 = 60;
const MAX_ATTEMPTS: i64 = 5;
/// 160-bit seed, encoded as unpadded RFC 4648 base32 for entry in any
/// authenticator app.
const SECRET_BYTES: usize = 20;

type HmacSha1 = Hmac<Sha1>;

/// Domain outcome of a TOTP check. Storage failures stay distinct so handlers
/// can answer 500 without ever describing secret material.
#[derive(Debug)]
pub(crate) enum TotpFailure {
    Storage(String),
    NotEnrolled,
    AlreadyEnabled,
    NotPending,
    /// The pending enrollment was started by another browser session; only
    /// that session may confirm it.
    SessionMismatch,
    PendingExpired,
    RateLimited,
    InvalidCode,
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or_default()
}

/// Truncate an HMAC-SHA1 digest to a six-digit dynamic code (RFC 4226 §5.3).
fn hotp(secret: &[u8], counter: u64) -> u32 {
    let mut mac = HmacSha1::new_from_slice(secret).expect("HMAC accepts any key length");
    mac.update(&counter.to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let offset = (digest[19] & 0x0f) as usize;
    let value = u32::from_be_bytes([
        digest[offset] & 0x7f,
        digest[offset + 1],
        digest[offset + 2],
        digest[offset + 3],
    ]);
    value % 10u32.pow(DIGITS)
}

/// Numeric codes are compared without an early exit on the first differing
/// digit; the absolute difference would otherwise be timing-visible.
fn codes_equal(expected: u32, supplied: u32) -> bool {
    let mut left = expected;
    let mut right = supplied;
    let mut difference = 0u32;
    for _ in 0..DIGITS {
        difference |= (left % 10) ^ (right % 10);
        left /= 10;
        right /= 10;
    }
    difference == 0
}

/// The step whose code matches, preferring the current step and then the one
/// adjacent step on each side. Steps at or below `last_step` are never
/// returned: that is the replay guard.
fn matched_step(secret: &[u8], code: u32, now: i64, last_step: i64) -> Option<i64> {
    let current = now.div_euclid(STEP_SECONDS);
    for delta in [0, -SKEW_STEPS, SKEW_STEPS] {
        let step = current + delta;
        if step <= last_step {
            continue;
        }
        if codes_equal(hotp(secret, step as u64), code) {
            return Some(step);
        }
    }
    None
}

fn parse_code(code: &str) -> Option<u32> {
    let code = code.trim();
    if code.len() != DIGITS as usize || !code.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    code.parse().ok()
}

/// The stored seed is the unpadded RFC 4648 base32 text an authenticator app
/// receives. HMAC must key on the decoded bytes, exactly as the app does, or
/// every generated code would differ.
fn decode_secret(encoded: &str) -> Result<Zeroizing<Vec<u8>>, TotpFailure> {
    data_encoding::BASE32_NOPAD
        .decode(encoded.as_bytes())
        .map(Zeroizing::new)
        .map_err(|_| TotpFailure::Storage("stored two-factor secret is malformed".into()))
}

fn new_secret() -> Zeroizing<String> {
    let mut bytes = [0u8; SECRET_BYTES];
    aes_gcm::aead::OsRng.fill_bytes(&mut bytes);
    Zeroizing::new(data_encoding::BASE32_NOPAD.encode(&bytes))
}

/// Roll the attempt window forward once its slack has elapsed; a fresh window
/// starts with zero failures.
fn attempt_window(attempts: i64, window_start: i64, now: i64) -> (i64, i64) {
    if window_start <= 0 || now.saturating_sub(window_start) >= ATTEMPT_WINDOW_SECONDS {
        (0, now)
    } else {
        (attempts, window_start)
    }
}

fn storage(error: impl ToString) -> TotpFailure {
    TotpFailure::Storage(error.to_string())
}

impl Store {
    /// Whether an active (confirmed) enrollment exists for the account.
    pub(crate) async fn totp_enabled(&self, user_id: i64) -> Result<bool, String> {
        let row = sqlx::query("SELECT pending_until FROM admin_totp WHERE user_id = ?")
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|error| error.to_string())?;
        Ok(row.is_some_and(|row| sqlx::Row::get::<i64, _>(&row, "pending_until") == 0))
    }

    /// Starts (or restarts an expired) enrollment. An active enrollment is
    /// never replaced: resetting it is deliberately unsupported here.
    pub(crate) async fn totp_begin(
        &self,
        user_id: i64,
        secret: &str,
        keys: &KeyStore,
        now: i64,
        session_hash: &str,
    ) -> Result<(), TotpFailure> {
        let (nonce, ciphertext) = keys.encrypt(secret).map_err(storage)?;
        let pending_until = now.saturating_add(PENDING_TTL_SECONDS);
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(storage)?;
        let existing = sqlx::query("SELECT pending_until FROM admin_totp WHERE user_id = ?")
            .bind(user_id)
            .fetch_optional(&mut transaction)
            .await
            .map_err(storage)?;
        if let Some(row) = existing {
            if sqlx::Row::get::<i64, _>(&row, "pending_until") == 0 {
                return Err(TotpFailure::AlreadyEnabled);
            }
            sqlx::query(
                "UPDATE admin_totp SET nonce = ?, ciphertext = ?, pending_until = ?, last_step = -1, attempts = 0, window_start = 0, pending_session_hash = ? WHERE user_id = ?",
            )
            .bind(nonce)
            .bind(ciphertext)
            .bind(pending_until)
            .bind(session_hash)
            .bind(user_id)
            .execute(&mut transaction)
            .await
            .map_err(storage)?;
        } else {
            sqlx::query(
                "INSERT INTO admin_totp (user_id, nonce, ciphertext, pending_until, last_step, attempts, window_start, pending_session_hash) VALUES (?, ?, ?, ?, -1, 0, 0, ?)",
            )
            .bind(user_id)
            .bind(nonce)
            .bind(ciphertext)
            .bind(pending_until)
            .bind(session_hash)
            .execute(&mut transaction)
            .await
            .map_err(storage)?;
        }
        transaction.commit().await.map_err(storage)
    }

    /// Confirms a pending enrollment with the first code from the
    /// authenticator. Success flips the row to active in one conditional
    /// update; failures increment the durable attempt counter.
    pub(crate) async fn totp_confirm(
        &self,
        user_id: i64,
        code: u32,
        keys: &KeyStore,
        now: i64,
        session_hash: &str,
    ) -> Result<(), TotpFailure> {
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(storage)?;
        let Some(row) = sqlx::query(
            "SELECT nonce, ciphertext, pending_until, last_step, attempts, window_start, pending_session_hash FROM admin_totp WHERE user_id = ?",
        )
        .bind(user_id)
        .fetch_optional(&mut transaction)
        .await
        .map_err(storage)?
        else {
            return Err(TotpFailure::NotPending);
        };
        let pending_until: i64 = row.get("pending_until");
        let last_step: i64 = row.get("last_step");
        if pending_until == 0 || last_step != -1 {
            return Err(TotpFailure::AlreadyEnabled);
        }
        let pending_session_hash: Option<String> = row.get("pending_session_hash");
        if pending_session_hash.as_deref() != Some(session_hash) {
            return Err(TotpFailure::SessionMismatch);
        }
        if now >= pending_until {
            return Err(TotpFailure::PendingExpired);
        }
        let (attempts, window_start) =
            attempt_window(row.get("attempts"), row.get("window_start"), now);
        if attempts >= MAX_ATTEMPTS {
            return Err(TotpFailure::RateLimited);
        }
        let encoded = keys
            .decrypt(
                &row.get::<String, _>("nonce"),
                &row.get::<String, _>("ciphertext"),
            )
            .map_err(storage)?;
        let secret = decode_secret(&encoded)?;
        let Some(step) = matched_step(secret.as_slice(), code, now, last_step) else {
            let attempts = attempts + 1;
            sqlx::query(
                "UPDATE admin_totp SET attempts = ?, window_start = ? WHERE user_id = ? AND last_step = -1",
            )
            .bind(attempts)
            .bind(window_start)
            .bind(user_id)
            .execute(&mut transaction)
            .await
            .map_err(storage)?;
            transaction.commit().await.map_err(storage)?;
            return Err(if attempts >= MAX_ATTEMPTS {
                TotpFailure::RateLimited
            } else {
                TotpFailure::InvalidCode
            });
        };
        let updated = sqlx::query(
            "UPDATE admin_totp SET pending_until = 0, last_step = ?, attempts = ?, window_start = ?, pending_session_hash = NULL WHERE user_id = ? AND last_step = -1 AND pending_until = ?",
        )
        .bind(step)
        .bind(attempts + 1)
        .bind(window_start)
        .bind(user_id)
        .bind(pending_until)
        .execute(&mut transaction)
        .await
        .map_err(storage)?;
        if updated.rows_affected() == 0 {
            return Err(TotpFailure::NotPending);
        }
        transaction.commit().await.map_err(storage)
    }

    /// Consumes one TOTP step for a sensitive action. Each successful call
    /// advances `last_step`, so the same code (and every older one) is refused
    /// afterwards even across restarts.
    pub(crate) async fn totp_verify(
        &self,
        user_id: i64,
        code: u32,
        keys: &KeyStore,
        now: i64,
    ) -> Result<(), TotpFailure> {
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(storage)?;
        let Some(row) = sqlx::query(
            "SELECT nonce, ciphertext, pending_until, last_step, attempts, window_start FROM admin_totp WHERE user_id = ?",
        )
        .bind(user_id)
        .fetch_optional(&mut transaction)
        .await
        .map_err(storage)?
        else {
            return Err(TotpFailure::NotEnrolled);
        };
        if row.get::<i64, _>("pending_until") != 0 {
            return Err(TotpFailure::NotEnrolled);
        }
        let last_step: i64 = row.get("last_step");
        let (attempts, window_start) =
            attempt_window(row.get("attempts"), row.get("window_start"), now);
        if attempts >= MAX_ATTEMPTS {
            return Err(TotpFailure::RateLimited);
        }
        let encoded = keys
            .decrypt(
                &row.get::<String, _>("nonce"),
                &row.get::<String, _>("ciphertext"),
            )
            .map_err(storage)?;
        let secret = decode_secret(&encoded)?;
        let Some(step) = matched_step(secret.as_slice(), code, now, last_step) else {
            let attempts = attempts + 1;
            sqlx::query(
                "UPDATE admin_totp SET attempts = ?, window_start = ? WHERE user_id = ? AND last_step = ?",
            )
            .bind(attempts)
            .bind(window_start)
            .bind(user_id)
            .bind(last_step)
            .execute(&mut transaction)
            .await
            .map_err(storage)?;
            transaction.commit().await.map_err(storage)?;
            return Err(if attempts >= MAX_ATTEMPTS {
                TotpFailure::RateLimited
            } else {
                TotpFailure::InvalidCode
            });
        };
        let updated = sqlx::query(
            "UPDATE admin_totp SET last_step = ?, attempts = ?, window_start = ? WHERE user_id = ? AND last_step < ?",
        )
        .bind(step)
        .bind(attempts + 1)
        .bind(window_start)
        .bind(user_id)
        .bind(step)
        .execute(&mut transaction)
        .await
        .map_err(storage)?;
        if updated.rows_affected() == 0 {
            return Err(TotpFailure::InvalidCode);
        }
        transaction.commit().await.map_err(storage)
    }
}

#[derive(Deserialize)]
pub(crate) struct StartInput {
    password: String,
}

#[derive(Deserialize)]
pub(crate) struct CodeInput {
    code: String,
}

#[derive(Deserialize)]
pub(crate) struct CopyInput {
    code: Option<String>,
}

/// JSON delivered from a state-changing, secret-bearing surface: never cached
/// by a browser, proxy or the console's service worker.
fn no_store(status: StatusCode, body: Value) -> Response {
    (
        status,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::PRAGMA, "no-cache"),
        ],
        Json(body),
    )
        .into_response()
}

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    no_store(status, json!({"error":{"message":message.into()}}))
}

/// Storage failures are answered generically: SQL errors can name internal
/// schema objects and must never become a client-visible diagnostic.
fn storage_error(_message: String) -> Response {
    eprintln!("totp: storage operation failed");
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "two-factor storage operation failed",
    )
}

/// The console only reads these handlers as an administrator. The shared auth
/// middleware only enforces that for non-GET calls, so every handler here
/// checks the role itself: a plugin's `admin.request` capability can issue GET
/// requests with the invoking administrator's cookie and must not learn TOTP
/// state or copy key material without the code.
async fn admin_user(
    state: &AppState,
    session: &AdminSession,
) -> Result<crate::store::User, Box<Response>> {
    if session.role != UserRole::Admin {
        return Err(Box::new(error(
            StatusCode::FORBIDDEN,
            "administrator role required",
        )));
    }
    match state.store.user_by_name(&session.username).await {
        // Re-read the role: the session extension was resolved when the
        // request entered and a demotion must take effect immediately.
        Ok(Some(user)) if user.role == UserRole::Admin => Ok(user),
        Ok(Some(_)) => Err(Box::new(error(
            StatusCode::FORBIDDEN,
            "administrator role required",
        ))),
        Ok(None) => Err(Box::new(error(StatusCode::UNAUTHORIZED, "invalid session"))),
        Err(message) => Err(Box::new(storage_error(message))),
    }
}

fn failure_response(failure: TotpFailure) -> Response {
    match failure {
        TotpFailure::Storage(message) => storage_error(message),
        TotpFailure::NotEnrolled => error(
            StatusCode::CONFLICT,
            "two-factor authentication is not enabled",
        ),
        TotpFailure::AlreadyEnabled => error(
            StatusCode::CONFLICT,
            "two-factor authentication is already enabled",
        ),
        TotpFailure::NotPending => error(StatusCode::CONFLICT, "no pending two-factor enrollment"),
        TotpFailure::SessionMismatch => error(
            StatusCode::CONFLICT,
            "this two-factor enrollment was started by another session",
        ),
        TotpFailure::PendingExpired => error(
            StatusCode::CONFLICT,
            "two-factor enrollment expired, start again",
        ),
        TotpFailure::RateLimited => error(
            StatusCode::TOO_MANY_REQUESTS,
            "too many verification attempts, wait and try again",
        ),
        TotpFailure::InvalidCode => error(StatusCode::BAD_REQUEST, "invalid verification code"),
    }
}

pub(crate) async fn status(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
) -> Response {
    let user = match admin_user(&state, &session).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    match state.store.totp_enabled(user.id).await {
        Ok(enabled) => no_store(StatusCode::OK, json!({"enabled":enabled})),
        Err(message) => storage_error(message),
    }
}

/// Binds enrollment ceremonies to the exact session: the stored value is the
/// irreversible hash of the session cookie, never the cookie itself.
fn session_binding(headers: &HeaderMap) -> Option<String> {
    crate::admin::session_cookie(headers).map(crate::crypto::token_hash)
}

fn verify_response(status: StatusCode) -> Response {
    match status {
        StatusCode::UNAUTHORIZED => error(StatusCode::UNAUTHORIZED, "invalid password"),
        StatusCode::TOO_MANY_REQUESTS => error(
            StatusCode::TOO_MANY_REQUESTS,
            "too many attempts, wait and try again",
        ),
        other => error(other, "current password could not be verified"),
    }
}

pub(crate) async fn start(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(input): Json<StartInput>,
) -> Response {
    let user = match admin_user(&state, &session).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    match state.store.totp_enabled(user.id).await {
        Ok(true) => {
            return error(
                StatusCode::CONFLICT,
                "two-factor authentication is already enabled",
            );
        }
        Ok(false) => {}
        Err(message) => return storage_error(message),
    }
    let Some(session_hash) = session_binding(&headers) else {
        return error(StatusCode::UNAUTHORIZED, "missing session");
    };
    // Re-enter the current account password through the existing bounded
    // login verification; it never issues a session.
    if let Err(status) = crate::admin::verify_current_password(
        &state,
        &headers,
        peer.ip(),
        &user.username,
        &input.password,
    )
    .await
    {
        return verify_response(status);
    }
    let secret = new_secret();
    match state
        .store
        .totp_begin(user.id, &secret, &state.keys, unix_now(), &session_hash)
        .await
    {
        Ok(()) => no_store(StatusCode::OK, json!({"secret": secret.as_str()})),
        Err(failure) => failure_response(failure),
    }
}

pub(crate) async fn confirm(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
    headers: HeaderMap,
    Json(input): Json<CodeInput>,
) -> Response {
    let user = match admin_user(&state, &session).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    let Some(session_hash) = session_binding(&headers) else {
        return error(StatusCode::UNAUTHORIZED, "missing session");
    };
    let Some(code) = parse_code(&input.code) else {
        return error(StatusCode::BAD_REQUEST, "code must be six digits");
    };
    match state
        .store
        .totp_confirm(user.id, code, &state.keys, unix_now(), &session_hash)
        .await
    {
        Ok(()) => no_store(StatusCode::OK, json!({"enabled":true})),
        Err(failure) => failure_response(failure),
    }
}

pub(crate) async fn copy(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
    Path(id): Path<i64>,
    Json(input): Json<CopyInput>,
) -> Response {
    let user = match admin_user(&state, &session).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    match state.store.client_key_exists(id).await {
        Ok(true) => {}
        Ok(false) => return error(StatusCode::NOT_FOUND, "client key not found"),
        Err(message) => return storage_error(message),
    }
    match state.store.require_totp_for_key_copy().await {
        Ok(true) => {
            let Some(code) = input.code.as_deref().and_then(parse_code) else {
                return error(StatusCode::BAD_REQUEST, "code must be six digits");
            };
            if let Err(failure) = state
                .store
                .totp_verify(user.id, code, &state.keys, unix_now())
                .await
            {
                return failure_response(failure);
            }
        }
        Ok(false) => {}
        Err(message) => return storage_error(message),
    }
    match state.store.copyable_client_key(id, &state.keys).await {
        Ok(Some(secret)) => no_store(StatusCode::OK, json!({"secret": secret.as_str()})),
        Ok(None) => error(
            StatusCode::CONFLICT,
            "this client key has no stored secret to copy",
        ),
        Err(message) => storage_error(message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::UserRole;

    /// RFC 6238's shared seed, used by both published vector sets.
    const RFC_SECRET: &[u8] = b"12345678901234567890";
    /// Session those enrollment tests started from.
    const SESSION: &str = "session-a";

    #[test]
    fn hotp_matches_rfc4226_vectors() {
        let expected = [
            755224, 287082, 359152, 969429, 338314, 254676, 287922, 162583, 399871, 520489,
        ];
        for (counter, code) in expected.into_iter().enumerate() {
            assert_eq!(hotp(RFC_SECRET, counter as u64), code);
            assert!(codes_equal(hotp(RFC_SECRET, counter as u64), code));
            assert!(!codes_equal(hotp(RFC_SECRET, counter as u64), code + 1));
        }
    }

    #[test]
    fn totp_matches_rfc6238_time_vectors() {
        // RFC 6238's SHA-1 vectors are eight digits; the six-digit truncation
        // of the same dynamic value is the code this gateway uses.
        let expected = [
            (59, 287082),
            (1_111_111_109, 81_804),
            (1_111_111_111, 50_471),
            (1_234_567_890, 5_924),
            (2_000_000_000, 279037),
            (20_000_000_000, 353130),
        ];
        for (now, code) in expected {
            let step = now / STEP_SECONDS;
            assert_eq!(hotp(RFC_SECRET, step as u64), code);
        }
    }

    #[test]
    fn base32_seed_round_trips_through_an_authenticator_format() {
        let encoded = data_encoding::BASE32_NOPAD.encode(RFC_SECRET);
        assert_eq!(encoded, "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ");
        assert_eq!(
            data_encoding::BASE32_NOPAD
                .decode(encoded.as_bytes())
                .unwrap(),
            RFC_SECRET
        );
        let generated = new_secret();
        assert_eq!(generated.len(), 32);
        assert_eq!(
            data_encoding::BASE32_NOPAD
                .decode(generated.as_bytes())
                .unwrap()
                .len(),
            SECRET_BYTES
        );
    }

    #[test]
    fn codes_must_be_six_ascii_digits() {
        assert_eq!(parse_code("012345"), Some(12345));
        assert_eq!(parse_code(" 012345 "), Some(12345));
        assert_eq!(parse_code("01234"), None);
        assert_eq!(parse_code("0123456"), None);
        assert_eq!(parse_code("01234a"), None);
        assert_eq!(parse_code(""), None);
    }

    #[test]
    fn replay_guard_rejects_consumed_steps() {
        let now = 1_111_111_111;
        let step = now / STEP_SECONDS;
        let code = hotp(RFC_SECRET, step as u64);
        assert_eq!(matched_step(RFC_SECRET, code, now, -1), Some(step));
        assert_eq!(matched_step(RFC_SECRET, code, now, step), None);
        // One step of skew is accepted, but never twice.
        let previous = hotp(RFC_SECRET, step as u64 - 1);
        assert_eq!(
            matched_step(RFC_SECRET, previous, now, step - 2),
            Some(step - 1)
        );
        assert_eq!(matched_step(RFC_SECRET, previous, now, step - 1), None);
        // Two steps away is outside the skew.
        let older = hotp(RFC_SECRET, step as u64 - 2);
        assert_eq!(matched_step(RFC_SECRET, older, now, -1), None);
    }

    async fn store_with_totp_table() -> (tempfile::TempDir, Store) {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("totp.db"))
            .await
            .unwrap();
        // The migration series ships the table; creating it defensively keeps
        // these unit tests independent from migration numbering.
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS admin_totp (user_id INTEGER PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE, nonce TEXT NOT NULL, ciphertext TEXT NOT NULL, pending_until BIGINT NOT NULL, last_step BIGINT NOT NULL, attempts BIGINT NOT NULL, window_start BIGINT NOT NULL, pending_session_hash TEXT)",
        )
        .execute(&store.pool)
        .await
        .unwrap();
        (directory, store)
    }

    async fn admin(store: &Store) -> (i64, String) {
        let user = store
            .create_user("admin", "correct horse", UserRole::Admin)
            .await
            .unwrap();
        (user.id, user.username)
    }

    #[tokio::test]
    async fn enrollment_requires_pending_confirmation_and_consumes_steps() {
        let (_directory, store) = store_with_totp_table().await;
        let (user_id, _) = admin(&store).await;
        let keys = KeyStore::testing();
        let now = 1_111_111_111;
        assert!(!store.totp_enabled(user_id).await.unwrap());
        assert!(matches!(
            store.totp_verify(user_id, 123_456, &keys, now).await,
            Err(TotpFailure::NotEnrolled)
        ));
        store
            .totp_begin(
                user_id,
                "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ",
                &keys,
                now,
                SESSION,
            )
            .await
            .unwrap();
        assert!(!store.totp_enabled(user_id).await.unwrap());
        // A pending enrollment cannot authorize copies yet.
        assert!(matches!(
            store.totp_verify(user_id, 123_456, &keys, now).await,
            Err(TotpFailure::NotEnrolled)
        ));

        let step = now / STEP_SECONDS;
        let mut wrong = hotp(RFC_SECRET, (step + 10) as u64);
        while matched_step(RFC_SECRET, wrong, now, -1).is_some() {
            wrong = (wrong + 1) % 1_000_000;
        }
        assert!(matches!(
            store
                .totp_confirm(user_id, wrong, &keys, now, SESSION)
                .await,
            Err(TotpFailure::InvalidCode)
        ));
        let code = hotp(RFC_SECRET, step as u64);
        store
            .totp_confirm(user_id, code, &keys, now, SESSION)
            .await
            .unwrap();
        assert!(store.totp_enabled(user_id).await.unwrap());
        // Replay of the confirmation step is refused.
        assert!(matches!(
            store.totp_verify(user_id, code, &keys, now).await,
            Err(TotpFailure::InvalidCode)
        ));
        let next = hotp(RFC_SECRET, (step + 2) as u64);
        store
            .totp_verify(user_id, next, &keys, now + 60)
            .await
            .unwrap();
        assert!(matches!(
            store.totp_verify(user_id, next, &keys, now + 60).await,
            Err(TotpFailure::InvalidCode)
        ));
        assert!(matches!(
            store
                .totp_begin(
                    user_id,
                    "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ",
                    &keys,
                    now + 60,
                    SESSION
                )
                .await,
            Err(TotpFailure::AlreadyEnabled)
        ));
    }

    #[tokio::test]
    async fn pending_enrollment_expires() {
        let (_directory, store) = store_with_totp_table().await;
        let (user_id, _) = admin(&store).await;
        let keys = KeyStore::testing();
        let now = 1_111_111_111;
        store
            .totp_begin(
                user_id,
                "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ",
                &keys,
                now,
                SESSION,
            )
            .await
            .unwrap();
        let code = hotp(RFC_SECRET, (now / STEP_SECONDS) as u64);
        assert!(matches!(
            store
                .totp_confirm(user_id, code, &keys, now + PENDING_TTL_SECONDS, SESSION)
                .await,
            Err(TotpFailure::PendingExpired)
        ));
        assert!(!store.totp_enabled(user_id).await.unwrap());
    }

    #[tokio::test]
    async fn confirmation_is_bound_to_the_starting_session() {
        let (_directory, store) = store_with_totp_table().await;
        let (user_id, _) = admin(&store).await;
        let keys = KeyStore::testing();
        let now = 1_111_111_111;
        store
            .totp_begin(
                user_id,
                "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ",
                &keys,
                now,
                SESSION,
            )
            .await
            .unwrap();
        let code = hotp(RFC_SECRET, (now / STEP_SECONDS) as u64);
        assert!(matches!(
            store
                .totp_confirm(user_id, code, &keys, now, "another-session")
                .await,
            Err(TotpFailure::SessionMismatch)
        ));
        assert!(!store.totp_enabled(user_id).await.unwrap());
        // A refused confirmation did not consume the step or the attempt.
        store
            .totp_confirm(user_id, code, &keys, now, SESSION)
            .await
            .unwrap();
        assert!(store.totp_enabled(user_id).await.unwrap());
    }

    #[tokio::test]
    async fn failed_attempts_are_throttled_and_durable() {
        let (directory, store) = store_with_totp_table().await;
        let (user_id, _) = admin(&store).await;
        let keys = KeyStore::testing();
        let now = 1_111_111_111;
        store
            .totp_begin(
                user_id,
                "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ",
                &keys,
                now,
                SESSION,
            )
            .await
            .unwrap();
        let step = now / STEP_SECONDS;
        let mut wrong = Vec::new();
        let mut candidate = hotp(RFC_SECRET, (step + 10) as u64);
        while wrong.len() < MAX_ATTEMPTS as usize {
            if matched_step(RFC_SECRET, candidate, now, -1).is_none() {
                wrong.push(candidate);
            }
            candidate = (candidate + 1) % 1_000_000;
        }
        for (index, code) in wrong.iter().enumerate() {
            let outcome = store
                .totp_confirm(user_id, *code, &keys, now, SESSION)
                .await;
            if index + 1 == MAX_ATTEMPTS as usize {
                assert!(matches!(outcome, Err(TotpFailure::RateLimited)));
            } else {
                assert!(matches!(outcome, Err(TotpFailure::InvalidCode)));
            }
        }
        // A correct code is refused while the window is exhausted.
        let correct = hotp(RFC_SECRET, (step + 1) as u64);
        assert!(matches!(
            store
                .totp_confirm(user_id, correct, &keys, now + 1, SESSION)
                .await,
            Err(TotpFailure::RateLimited)
        ));

        // The counters are durable, not process-local.
        drop(store);
        let reopened = Store::connect(&directory.path().join("totp.db"))
            .await
            .unwrap();
        assert!(matches!(
            reopened
                .totp_confirm(user_id, correct, &keys, now + 2, SESSION)
                .await,
            Err(TotpFailure::RateLimited)
        ));
        // Once the window rolls over the code is accepted again.
        reopened
            .totp_confirm(
                user_id,
                correct,
                &keys,
                now + ATTEMPT_WINDOW_SECONDS,
                SESSION,
            )
            .await
            .unwrap();
        assert!(reopened.totp_enabled(user_id).await.unwrap());
    }

    #[tokio::test]
    async fn copy_verification_is_throttled() {
        let (_directory, store) = store_with_totp_table().await;
        let (user_id, _) = admin(&store).await;
        let keys = KeyStore::testing();
        let now = 1_111_111_111;
        store
            .totp_begin(
                user_id,
                "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ",
                &keys,
                now,
                SESSION,
            )
            .await
            .unwrap();
        let step = now / STEP_SECONDS;
        store
            .totp_confirm(user_id, hotp(RFC_SECRET, step as u64), &keys, now, SESSION)
            .await
            .unwrap();
        let mut wrong = hotp(RFC_SECRET, (step + 10) as u64);
        while matched_step(RFC_SECRET, wrong, now, step).is_some() {
            wrong = (wrong + 1) % 1_000_000;
        }
        // The successful confirmation already consumed one attempt.
        for index in 0..MAX_ATTEMPTS {
            let outcome = store.totp_verify(user_id, wrong, &keys, now).await;
            if index + 2 >= MAX_ATTEMPTS {
                assert!(
                    matches!(outcome, Err(TotpFailure::RateLimited)),
                    "attempt {} should be rate limited",
                    index + 1
                );
            } else {
                assert!(matches!(outcome, Err(TotpFailure::InvalidCode)));
            }
        }
        // A valid step is still refused while the window is exhausted.
        let correct = hotp(RFC_SECRET, (step + 1) as u64);
        assert!(matches!(
            store.totp_verify(user_id, correct, &keys, now + 1).await,
            Err(TotpFailure::RateLimited)
        ));
    }
}
