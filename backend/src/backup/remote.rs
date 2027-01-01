//! Remote copy destinations for backups: S3-compatible storage, WebDAV, SFTP
//! and a local or mounted directory.
//!
//! `<data>/backup-remote.json` lists every destination. Each secret is sealed
//! under the gateway master key and never leaves the gateway in clear. The
//! file is written in the version 2 list layout only; the flat single-S3 file
//! an older gateway wrote is read in place and migrates on the first change.
use base64::Engine;
use futures_util::{StreamExt, stream::FuturesOrdered};
use hmac::{Hmac, Mac};
use russh::keys::HashAlg;
use russh_sftp::{
    client::{RawSftpSession, rawsession::PendingWrite},
    protocol::{FileAttributes, SftpHandle},
};
use sha2::{Digest, Sha256};
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::{Instant, timeout, timeout_at};

use super::{RemoteResult, blocking, file_sha256, private_create, remote_path};
use crate::KeyStore;

/// Upper bound for the destination list; a larger file counts as unconfigured.
const REMOTE_FILE_LIMIT: usize = 32 * 1024;
/// One whole upload or download may take this long.
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(300);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);
const SFTP_GRACE: Duration = Duration::from_secs(1);
/// Reading a host key stops here, with or without an answer.
const HOST_KEY_TIMEOUT: Duration = Duration::from_secs(15);
const TRANSFER_CHUNK: usize = 64 * 1024;
/// The id of the single S3 destination a pre-list settings file describes.
const LEGACY_S3_ID: &str = "legacy-s3";

/// Serialises the read-modify-write cycles on the destination list, so two
/// concurrent edits cannot silently drop one of them.
static DESTINATIONS: Mutex<()> = Mutex::new(());

// Rejection codes the console translates; the message is the English original.
const NAME_INVALID: &str = "name_invalid";
const S3_INVALID: &str = "s3_invalid";
const WEBDAV_INVALID: &str = "webdav_invalid";
const SFTP_INVALID: &str = "sftp_invalid";
const SFTP_KEY_INVALID: &str = "sftp_key_invalid";
const SFTP_AUTH_CHANGED: &str = "sftp_auth_changed";
const LOCAL_INVALID: &str = "local_invalid";
const LOCAL_MISSING: &str = "local_missing";
const LOCAL_UNWRITABLE: &str = "local_unwritable";
const LOCAL_INSIDE_BACKUPS: &str = "local_inside_backups";
const LOCAL_OUTSIDE_REQUIRED: &str = "local copy directory must be outside the backup directory";
const NOT_FOUND: &str = "not_found";
const TYPE_CHANGED: &str = "type_changed";
const HOST_KEY_UNREADABLE: &str = "host_key_unreadable";

/// Why an operator's destination was refused, with a code the console
/// translates and the English sentence for logs and other readers.
#[derive(Debug)]
pub struct RemoteRejected {
    pub code: &'static str,
    pub message: String,
}
impl RemoteRejected {
    fn new(code: &'static str, message: &str) -> Self {
        Self {
            code,
            message: message.to_string(),
        }
    }
}

/// A destination change that did not take effect.
#[derive(Debug)]
pub enum RemoteSaveError {
    /// A field the operator entered was refused.
    Rejected(RemoteRejected),
    /// The destination list would exceed the settings file's bound.
    TooLarge,
    /// The settings file or the keystore could not be used.
    Storage(String),
}
impl From<RemoteRejected> for RemoteSaveError {
    fn from(rejected: RemoteRejected) -> Self {
        Self::Rejected(rejected)
    }
}

// ---------------------------------------------------------------------------
// Stored form
// ---------------------------------------------------------------------------

#[derive(serde::Serialize, serde::Deserialize)]
struct RemoteFile {
    version: u32,
    destinations: Vec<RemoteStored>,
}

/// One destination as stored, its secret sealed by the keystore.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct RemoteStored {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub target: RemoteTarget,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum RemoteTarget {
    S3(S3Stored),
    Webdav(WebdavStored),
    Sftp(SftpStored),
    Local(LocalStored),
}
impl RemoteTarget {
    fn kind(&self) -> RemoteKind {
        match self {
            Self::S3(_) => RemoteKind::S3,
            Self::Webdav(_) => RemoteKind::Webdav,
            Self::Sftp(_) => RemoteKind::Sftp,
            Self::Local(_) => RemoteKind::Local,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
enum RemoteKind {
    S3,
    Webdav,
    Sftp,
    Local,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct S3Stored {
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    pub access_key: String,
    pub prefix: String,
    pub secret_nonce: String,
    pub secret_ciphertext: String,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct WebdavStored {
    pub url: String,
    pub username: String,
    pub secret_nonce: String,
    pub secret_ciphertext: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SftpAuth {
    Password,
    Key,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct SftpStored {
    pub host: String,
    pub port: u16,
    pub path: String,
    pub auth: SftpAuth,
    pub host_key: String,
    pub username: String,
    pub secret_nonce: String,
    pub secret_ciphertext: String,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct LocalStored {
    pub directory: String,
}

/// The flat object the settings file held before destinations became a list.
#[derive(serde::Deserialize)]
struct LegacyS3 {
    endpoint: String,
    bucket: String,
    region: String,
    access_key: String,
    prefix: String,
    secret_nonce: String,
    secret_ciphertext: String,
}

/// Every stored destination, in file order. Unreadable or damaged content
/// reads as no destination rather than as a guess; the legacy flat S3 object
/// reads as one enabled destination.
pub(super) fn load_remotes(directory: &Path) -> Vec<RemoteStored> {
    read_remotes(directory).unwrap_or_default()
}

// An edit may initialize a missing file, but must never replace unreadable settings.
pub(super) fn read_remotes(directory: &Path) -> Result<Vec<RemoteStored>, RemoteSaveError> {
    let bytes = match fs::read(remote_path(directory)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => {
            return Err(RemoteSaveError::Storage(
                "remote copy settings could not be read".into(),
            ));
        }
    };
    let invalid = || RemoteSaveError::Storage("remote copy settings are invalid".into());
    if bytes.len() > REMOTE_FILE_LIMIT {
        return Err(invalid());
    }
    let contents = std::str::from_utf8(&bytes).map_err(|_| invalid())?;
    if let Ok(file) = serde_json::from_str::<RemoteFile>(contents) {
        if file.version != 2 {
            return Err(invalid());
        }
        return Ok(file.destinations);
    }
    match serde_json::from_str::<LegacyS3>(contents) {
        Ok(legacy) => Ok(vec![RemoteStored {
            id: LEGACY_S3_ID.into(),
            name: "S3".into(),
            enabled: true,
            target: RemoteTarget::S3(S3Stored {
                endpoint: legacy.endpoint,
                bucket: legacy.bucket,
                region: legacy.region,
                access_key: legacy.access_key,
                prefix: legacy.prefix,
                secret_nonce: legacy.secret_nonce,
                secret_ciphertext: legacy.secret_ciphertext,
            }),
        }]),
        Err(_) => Err(invalid()),
    }
}

fn write_remotes(directory: &Path, file: &RemoteFile) -> Result<(), RemoteSaveError> {
    let bytes = serde_json::to_vec(file).map_err(|_| {
        RemoteSaveError::Storage("remote copy settings could not be encoded".into())
    })?;
    if bytes.len() > REMOTE_FILE_LIMIT {
        return Err(RemoteSaveError::TooLarge);
    }
    crate::db_settings::write_private_file(&remote_path(directory), &bytes)
        .map_err(RemoteSaveError::Storage)
}

/// Applies one change to the destination list and writes the result back.
fn edit_remotes<T>(
    directory: &Path,
    edit: impl FnOnce(&mut Vec<RemoteStored>) -> Result<T, RemoteSaveError>,
) -> Result<T, RemoteSaveError> {
    let _serial = DESTINATIONS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut destinations = read_remotes(directory)?;
    let value = edit(&mut destinations)?;
    write_remotes(
        directory,
        &RemoteFile {
            version: 2,
            destinations,
        },
    )?;
    Ok(value)
}

fn fresh_id(destinations: &[RemoteStored]) -> String {
    for _ in 0..16 {
        let id = hex::encode(rand::random::<[u8; 6]>());
        if !destinations.iter().any(|stored| stored.id == id) {
            return id;
        }
    }
    hex::encode(rand::random::<[u8; 16]>())
}

/// Ids from the URL are opaque and only ever used for lookup.
fn check_id(id: &str) -> Result<(), RemoteSaveError> {
    let well_formed = !id.is_empty()
        && id.len() <= 32
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    match well_formed {
        true => Ok(()),
        false => Err(RemoteRejected::new(NOT_FOUND, "remote copy destination not found").into()),
    }
}

// ---------------------------------------------------------------------------
// Input and validation
// ---------------------------------------------------------------------------

#[derive(serde::Deserialize)]
pub struct RemoteInput {
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub target: RemoteTargetInput,
}

fn default_true() -> bool {
    true
}

#[derive(serde::Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum RemoteTargetInput {
    S3(S3Input),
    Webdav(WebdavInput),
    Sftp(SftpInput),
    Local(LocalInput),
}
impl RemoteTargetInput {
    fn kind(&self) -> RemoteKind {
        match self {
            Self::S3(_) => RemoteKind::S3,
            Self::Webdav(_) => RemoteKind::Webdav,
            Self::Sftp(_) => RemoteKind::Sftp,
            Self::Local(_) => RemoteKind::Local,
        }
    }
}

/// Every field is read as an empty string when absent, so a client that omits
/// a secret keeps the stored one instead of failing the whole request.
#[derive(serde::Deserialize)]
pub struct S3Input {
    #[serde(default)]
    pub endpoint: String,
    #[serde(default)]
    pub bucket: String,
    #[serde(default)]
    pub region: String,
    #[serde(default)]
    pub access_key: String,
    #[serde(default)]
    pub secret_key: String,
    #[serde(default)]
    pub prefix: String,
}

#[derive(serde::Deserialize)]
pub struct WebdavInput {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
}

#[derive(serde::Deserialize)]
pub struct SftpInput {
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub auth: String,
    #[serde(default)]
    pub host_key: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub private_key: String,
}

#[derive(serde::Deserialize)]
pub struct LocalInput {
    #[serde(default)]
    pub directory: String,
}

fn validate_name(name: &str) -> Result<String, RemoteSaveError> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 64 {
        return Err(
            RemoteRejected::new(NAME_INVALID, "remote copy destination name is invalid").into(),
        );
    }
    Ok(name.to_string())
}

fn loopback(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]")
}

/// Validates one destination against the stored one it replaces, if any, and
/// seals its secret. A blank secret or username keeps the stored value; a
/// destination without a predecessor must carry both.
fn build_target(
    input: &RemoteTargetInput,
    previous: Option<&RemoteTarget>,
    keys: &KeyStore,
    data_directory: &Path,
) -> Result<RemoteTarget, RemoteSaveError> {
    match input {
        RemoteTargetInput::S3(input) => {
            let previous = match previous {
                Some(RemoteTarget::S3(stored)) => Some(stored),
                _ => None,
            };
            validate_s3(input, previous, keys)
        }
        RemoteTargetInput::Webdav(input) => {
            let previous = match previous {
                Some(RemoteTarget::Webdav(stored)) => Some(stored),
                _ => None,
            };
            validate_webdav(input, previous, keys)
        }
        RemoteTargetInput::Sftp(input) => {
            let previous = match previous {
                Some(RemoteTarget::Sftp(stored)) => Some(stored),
                _ => None,
            };
            validate_sftp(input, previous, keys)
        }
        RemoteTargetInput::Local(input) => validate_local(input, data_directory),
    }
}

fn validate_s3(
    input: &S3Input,
    previous: Option<&S3Stored>,
    keys: &KeyStore,
) -> Result<RemoteTarget, RemoteSaveError> {
    let endpoint = input.endpoint.trim();
    let url = url::Url::parse(endpoint)
        .map_err(|_| RemoteRejected::new(S3_INVALID, "S3 endpoint URL invalid"))?;
    let plain_origin = matches!(url.scheme(), "https" | "http")
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && (url.path().is_empty() || url.path() == "/");
    if !plain_origin {
        return Err(RemoteRejected::new(
            S3_INVALID,
            "S3 endpoint must be a plain HTTP(S) origin without credentials or path",
        )
        .into());
    }
    if url.scheme() != "https" && !url.host_str().is_some_and(loopback) {
        return Err(RemoteRejected::new(
            S3_INVALID,
            "S3 endpoint must use HTTPS except for loopback testing",
        )
        .into());
    }
    // The console never echoes either credential, so a blank one keeps the
    // stored value; a first destination needs both.
    let missing = |value: &str| value.is_empty() && previous.is_none();
    if input.bucket.is_empty()
        || !input
            .bucket
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
        || input.region.is_empty()
        || input.region.len() > 64
        || input.access_key.len() > 256
        || input.secret_key.len() > 512
        || missing(&input.access_key)
        || missing(&input.secret_key)
        || input
            .prefix
            .split('/')
            .any(|part| part == ".." || part == ".")
    {
        return Err(
            RemoteRejected::new(S3_INVALID, "S3 backup destination fields are invalid").into(),
        );
    }
    let access_key = match (previous, input.access_key.as_str()) {
        (Some(stored), "") => stored.access_key.clone(),
        (_, value) => value.to_string(),
    };
    let (secret_nonce, secret_ciphertext) = match (previous, input.secret_key.as_str()) {
        (Some(stored), "") => (
            stored.secret_nonce.clone(),
            stored.secret_ciphertext.clone(),
        ),
        (_, secret) => keys.encrypt(secret).map_err(RemoteSaveError::Storage)?,
    };
    Ok(RemoteTarget::S3(S3Stored {
        endpoint: endpoint.trim_end_matches('/').into(),
        bucket: input.bucket.clone(),
        region: input.region.clone(),
        access_key,
        prefix: input.prefix.trim_matches('/').to_owned(),
        secret_nonce,
        secret_ciphertext,
    }))
}

fn validate_webdav(
    input: &WebdavInput,
    previous: Option<&WebdavStored>,
    keys: &KeyStore,
) -> Result<RemoteTarget, RemoteSaveError> {
    let raw = input.url.trim();
    let url = url::Url::parse(raw)
        .map_err(|_| RemoteRejected::new(WEBDAV_INVALID, "WebDAV URL invalid"))?;
    let secure_directory = (url.scheme() == "https"
        || (url.scheme() == "http" && url.host_str().is_some_and(loopback)))
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && raw.len() <= 2048;
    if !secure_directory {
        return Err(RemoteRejected::new(
            WEBDAV_INVALID,
            "WebDAV URL must be an HTTPS directory URL without credentials",
        )
        .into());
    }
    // Blank credentials keep the stored pair; a first destination needs both.
    let username = input.username.trim();
    let missing = |value: &str| value.is_empty() && previous.is_none();
    if username.len() > 256
        || input.password.len() > 1024
        || missing(username)
        || missing(&input.password)
    {
        return Err(RemoteRejected::new(WEBDAV_INVALID, "WebDAV credentials are invalid").into());
    }
    let username = match (previous, username) {
        (Some(stored), "") => stored.username.clone(),
        (_, value) => value.to_string(),
    };
    let (secret_nonce, secret_ciphertext) = match (previous, input.password.as_str()) {
        (Some(stored), "") => (
            stored.secret_nonce.clone(),
            stored.secret_ciphertext.clone(),
        ),
        (_, password) => keys.encrypt(password).map_err(RemoteSaveError::Storage)?,
    };
    Ok(RemoteTarget::Webdav(WebdavStored {
        url: raw.trim_end_matches('/').into(),
        username,
        secret_nonce,
        secret_ciphertext,
    }))
}

/// `host` without the brackets an IPv6 literal may be written with.
pub fn validate_host(host: &str) -> Result<String, RemoteRejected> {
    let host = host.trim();
    let bare = host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'));
    let checked = bare.unwrap_or(host);
    let valid = !checked.is_empty()
        && checked.len() <= 253
        && !checked
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b"/\\@#?".contains(&b));
    match valid {
        true => Ok(checked.to_string()),
        false => Err(RemoteRejected::new(SFTP_INVALID, "SFTP host is invalid")),
    }
}

fn validate_sftp_path(path: &str) -> Result<String, RemoteRejected> {
    let path = path.trim().trim_end_matches('/');
    let segments: Vec<&str> = path.split('/').collect();
    let leading_slash = path.starts_with('/');
    let valid = !path.is_empty()
        && path.len() <= 1024
        && !path.chars().any(char::is_control)
        && segments.iter().enumerate().all(|(index, part)| {
            if part.is_empty() {
                return index == 0 && leading_slash;
            }
            *part != "." && *part != ".."
        });
    match valid {
        true => Ok(path.to_string()),
        false => Err(RemoteRejected::new(
            SFTP_INVALID,
            "SFTP directory is invalid",
        )),
    }
}

static HOST_KEY_PATTERN: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"^SHA256:[A-Za-z0-9+/]{43}$").expect("static host key pattern")
});

fn validate_sftp(
    input: &SftpInput,
    previous: Option<&SftpStored>,
    keys: &KeyStore,
) -> Result<RemoteTarget, RemoteSaveError> {
    let host = validate_host(&input.host)?;
    let port = match input.port {
        None => 22,
        Some(port) if (1..=65535).contains(&port) => port,
        Some(_) => return Err(RemoteRejected::new(SFTP_INVALID, "SFTP port is invalid").into()),
    };
    let path = validate_sftp_path(&input.path)?;
    let auth = match input.auth.as_str() {
        "password" => SftpAuth::Password,
        "key" => SftpAuth::Key,
        _ => {
            return Err(
                RemoteRejected::new(SFTP_INVALID, "SFTP authentication method is invalid").into(),
            );
        }
    };
    let host_key = input.host_key.trim();
    if !HOST_KEY_PATTERN.is_match(host_key) {
        return Err(RemoteRejected::new(
            SFTP_INVALID,
            "SFTP host key fingerprint must be SHA256:…",
        )
        .into());
    }
    let username = input.username.trim();
    if username.is_empty() && previous.is_none() || username.len() > 128 {
        return Err(RemoteRejected::new(SFTP_INVALID, "SFTP username is invalid").into());
    }
    // A stored secret only keeps its meaning under the authentication method
    // it was entered for: switching the method requires entering the new one.
    let switched = previous.is_some_and(|stored| stored.auth != auth);
    let secret = match auth {
        SftpAuth::Password => input.password.as_str(),
        SftpAuth::Key => input.private_key.trim(),
    };
    if switched && secret.is_empty() {
        return Err(RemoteRejected::new(
            SFTP_AUTH_CHANGED,
            "enter the password or private key for the new authentication method",
        )
        .into());
    }
    match auth {
        SftpAuth::Password => {
            if input.password.is_empty() && previous.is_none() || input.password.len() > 1024 {
                return Err(RemoteRejected::new(SFTP_INVALID, "SFTP password is invalid").into());
            }
        }
        SftpAuth::Key => {
            let invalid = |message| RemoteRejected::new(SFTP_KEY_INVALID, message);
            if secret.len() > 32 * 1024 || (secret.is_empty() && previous.is_none()) {
                return Err(invalid("SFTP private key is invalid or passphrase-protected").into());
            }
            if !secret.is_empty() && russh::keys::decode_secret_key(secret, None).is_err() {
                return Err(invalid("SFTP private key is invalid or passphrase-protected").into());
            }
        }
    }
    let username = match (previous, username) {
        (Some(stored), "") => stored.username.clone(),
        (_, value) => value.to_string(),
    };
    let (secret_nonce, secret_ciphertext) = match (previous, secret) {
        (Some(stored), "") => (
            stored.secret_nonce.clone(),
            stored.secret_ciphertext.clone(),
        ),
        (_, secret) => keys.encrypt(secret).map_err(RemoteSaveError::Storage)?,
    };
    Ok(RemoteTarget::Sftp(SftpStored {
        host,
        port,
        path,
        auth,
        host_key: host_key.to_string(),
        username,
        secret_nonce,
        secret_ciphertext,
    }))
}

fn validate_local(
    input: &LocalInput,
    data_directory: &Path,
) -> Result<RemoteTarget, RemoteSaveError> {
    let directory = input.directory.trim();
    let path = Path::new(directory);
    if directory.is_empty() || directory.len() > 4096 || !path.is_absolute() {
        return Err(RemoteRejected::new(
            LOCAL_INVALID,
            "local copy directory must be an absolute path",
        )
        .into());
    }
    let canonical = fs::canonicalize(path)
        .map_err(|_| RemoteRejected::new(LOCAL_MISSING, "local copy directory does not exist"))?;
    if !canonical.is_dir() {
        return Err(
            RemoteRejected::new(LOCAL_MISSING, "local copy directory does not exist").into(),
        );
    }
    // Exercise the same creation and cleanup primitives as an actual copy.
    let writable = LocalTemp::create(&canonical, &temporary_name("probe"))
        .and_then(|temporary| temporary.finish(None));
    if writable.is_err() {
        return Err(
            RemoteRejected::new(LOCAL_UNWRITABLE, "local copy directory is not writable").into(),
        );
    }
    // A copy that lands beside its own source is no second copy.
    if let Ok(backups) = fs::canonicalize(data_directory.join("backups"))
        && canonical.starts_with(&backups)
    {
        return Err(RemoteRejected::new(LOCAL_INSIDE_BACKUPS, LOCAL_OUTSIDE_REQUIRED).into());
    }
    Ok(RemoteTarget::Local(LocalStored {
        directory: directory.to_string(),
    }))
}

// ---------------------------------------------------------------------------
// Destination changes
// ---------------------------------------------------------------------------

pub fn create_remote(
    directory: &Path,
    keys: &KeyStore,
    input: &RemoteInput,
) -> Result<String, RemoteSaveError> {
    let name = validate_name(&input.name)?;
    let target = build_target(&input.target, None, keys, directory)?;
    edit_remotes(directory, |destinations| {
        let id = fresh_id(destinations);
        destinations.push(RemoteStored {
            id: id.clone(),
            name,
            enabled: input.enabled,
            target,
        });
        Ok(id)
    })
}

/// Replaces a destination. Its type is fixed at creation, and a blank secret
/// or username keeps the stored one.
pub fn update_remote(
    directory: &Path,
    keys: &KeyStore,
    id: &str,
    input: &RemoteInput,
) -> Result<(), RemoteSaveError> {
    check_id(id)?;
    let name = validate_name(&input.name)?;
    edit_remotes(directory, |destinations| {
        let index = destinations
            .iter()
            .position(|stored| stored.id == id)
            .ok_or_else(|| RemoteRejected::new(NOT_FOUND, "remote copy destination not found"))?;
        if input.target.kind() != destinations[index].target.kind() {
            return Err(RemoteRejected::new(
                TYPE_CHANGED,
                "remote copy destination type cannot change",
            )
            .into());
        }
        let target = build_target(
            &input.target,
            Some(&destinations[index].target),
            keys,
            directory,
        )?;
        destinations[index] = RemoteStored {
            id: id.to_string(),
            name,
            enabled: input.enabled,
            target,
        };
        Ok(())
    })
}

pub fn delete_remote(directory: &Path, id: &str) -> Result<(), RemoteSaveError> {
    check_id(id)?;
    edit_remotes(directory, |destinations| {
        let index = destinations
            .iter()
            .position(|stored| stored.id == id)
            .ok_or_else(|| RemoteRejected::new(NOT_FOUND, "remote copy destination not found"))?;
        destinations.remove(index);
        Ok(())
    })
}

pub fn set_remote_enabled(
    directory: &Path,
    id: &str,
    enabled: bool,
) -> Result<(), RemoteSaveError> {
    check_id(id)?;
    edit_remotes(directory, |destinations| {
        let stored = destinations
            .iter_mut()
            .find(|stored| stored.id == id)
            .ok_or_else(|| RemoteRejected::new(NOT_FOUND, "remote copy destination not found"))?;
        stored.enabled = enabled;
        Ok(())
    })
}

/// The destinations as the console sees them: no credential, no username.
#[derive(Debug, serde::Serialize)]
pub struct RemoteStatus {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub target: RemoteStatusTarget,
}

#[derive(Debug, serde::Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum RemoteStatusTarget {
    S3 {
        endpoint: String,
        bucket: String,
        region: String,
        prefix: String,
    },
    Webdav {
        url: String,
    },
    Sftp {
        host: String,
        port: u16,
        path: String,
        auth: SftpAuth,
        host_key: String,
    },
    Local {
        directory: String,
    },
}

pub fn remote_status(directory: &Path) -> Vec<RemoteStatus> {
    load_remotes(directory)
        .into_iter()
        .map(|stored| RemoteStatus {
            target: match &stored.target {
                RemoteTarget::S3(stored) => RemoteStatusTarget::S3 {
                    endpoint: stored.endpoint.clone(),
                    bucket: stored.bucket.clone(),
                    region: stored.region.clone(),
                    prefix: stored.prefix.clone(),
                },
                RemoteTarget::Webdav(stored) => RemoteStatusTarget::Webdav {
                    url: stored.url.clone(),
                },
                RemoteTarget::Sftp(stored) => RemoteStatusTarget::Sftp {
                    host: stored.host.clone(),
                    port: stored.port,
                    path: stored.path.clone(),
                    auth: stored.auth,
                    host_key: stored.host_key.clone(),
                },
                RemoteTarget::Local(stored) => RemoteStatusTarget::Local {
                    directory: stored.directory.clone(),
                },
            },
            id: stored.id,
            name: stored.name,
            enabled: stored.enabled,
        })
        .collect()
}

/// The SHA256 fingerprint of an SFTP server's host key, read before any
/// authentication so the operator can compare and save it. Nothing is stored.
pub async fn sftp_host_key_fingerprint(host: &str, port: u16) -> Result<String, RemoteRejected> {
    let host = validate_host(host)?;
    let port = match port {
        1..=65535 => port,
        _ => return Err(RemoteRejected::new(SFTP_INVALID, "SFTP port is invalid")),
    };
    let seen = std::sync::Arc::new(tokio::sync::Mutex::new(None));
    let handler = HostKeyReader { seen: seen.clone() };
    let config = russh::client::Config::default();
    let attempt =
        russh::client::connect(std::sync::Arc::new(config), (host.as_str(), port), handler);
    // The handler records the key and refuses it, which ends the handshake
    // before anything is authenticated; the outcome only matters for timing.
    let _ = tokio::time::timeout(HOST_KEY_TIMEOUT, attempt).await;
    seen.lock()
        .await
        .clone()
        .ok_or_else(|| RemoteRejected::new(HOST_KEY_UNREADABLE, "SFTP host key could not be read"))
}

// ---------------------------------------------------------------------------
// Transfers
// ---------------------------------------------------------------------------

/// Why a copy to or from one destination failed. `code` is what the console
/// translates; `detail` is the English diagnosis.
#[derive(Clone, serde::Serialize)]
pub struct RemoteFailure {
    pub code: RemoteFailureCode,
    pub detail: String,
}
impl RemoteFailure {
    fn new(code: RemoteFailureCode, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteFailureCode {
    AuthFailed,
    Forbidden,
    NotFound,
    HttpStatus,
    HostKeyMismatch,
    Unreachable,
    Timeout,
    RemoteError,
    LocalUnavailable,
}
impl RemoteFailureCode {
    /// Whether another attempt could succeed without an operator's change.
    /// An authentication or host key refusal is final, and retrying a
    /// password login three times in a row can lock the account on real servers.
    fn retryable(self) -> bool {
        matches!(
            self,
            Self::Unreachable | Self::Timeout | Self::HttpStatus | Self::RemoteError
        )
    }
}

/// A destination with its secret decrypted, ready to copy to or from.
pub(super) enum Destination {
    S3(S3Dest),
    Webdav(WebdavDest),
    // Cleanup may need to reconnect after the caller has been cancelled.
    Sftp(Arc<SftpDest>),
    Local(LocalDest),
}

impl Destination {
    pub(super) fn open(stored: &RemoteStored, keys: &KeyStore) -> Result<Self, RemoteFailure> {
        let unseal = |nonce: &str, ciphertext: &str| -> Result<String, RemoteFailure> {
            keys.decrypt(nonce, ciphertext)
                .map(|secret| secret.to_string())
                .map_err(|_| {
                    RemoteFailure::new(
                        RemoteFailureCode::RemoteError,
                        "stored credential cannot be decrypted",
                    )
                })
        };
        let destination_id = &stored.id;
        Ok(match &stored.target {
            RemoteTarget::S3(stored) => Destination::S3(S3Dest {
                endpoint: stored.endpoint.clone(),
                bucket: stored.bucket.clone(),
                region: stored.region.clone(),
                access_key: stored.access_key.clone(),
                prefix: stored.prefix.clone(),
                secret: unseal(&stored.secret_nonce, &stored.secret_ciphertext)?,
            }),
            RemoteTarget::Webdav(stored) => Destination::Webdav(WebdavDest {
                url: stored.url.clone(),
                username: stored.username.clone(),
                password: unseal(&stored.secret_nonce, &stored.secret_ciphertext)?,
            }),
            RemoteTarget::Sftp(stored) => Destination::Sftp(Arc::new(SftpDest {
                destination_id: destination_id.clone(),
                host: stored.host.clone(),
                port: stored.port,
                path: stored.path.clone(),
                username: stored.username.clone(),
                auth: stored.auth,
                host_key: stored.host_key.clone(),
                key: match stored.auth {
                    SftpAuth::Key => Some(
                        russh::keys::decode_secret_key(
                            &unseal(&stored.secret_nonce, &stored.secret_ciphertext)?,
                            None,
                        )
                        .map_err(|_| {
                            RemoteFailure::new(
                                RemoteFailureCode::RemoteError,
                                "SFTP private key could not be decoded",
                            )
                        })?,
                    ),
                    SftpAuth::Password => None,
                },
                password: match stored.auth {
                    SftpAuth::Password => {
                        Some(unseal(&stored.secret_nonce, &stored.secret_ciphertext)?)
                    }
                    SftpAuth::Key => None,
                },
            })),
            RemoteTarget::Local(stored) => Destination::Local(LocalDest {
                destination_id: destination_id.clone(),
                directory: PathBuf::from(&stored.directory),
            }),
        })
    }

    /// Copies the archive `source` to the destination as `{id}.sepia`,
    /// counting in `sent` every byte read for the copy.
    async fn store(
        &self,
        id: &str,
        source: &Path,
        expected: u64,
        sent: &Arc<AtomicU64>,
        publishing: &mut Option<LocalPublication>,
    ) -> Result<(), RemoteFailure> {
        let deadline = Instant::now() + TRANSFER_TIMEOUT;
        match self {
            Self::S3(dest) => {
                transfer_until(deadline, dest.store(id, source, expected, sent)).await
            }
            Self::Webdav(dest) => transfer_until(deadline, dest.store(id, source, sent)).await,
            Self::Sftp(dest) => dest.store_until(id, source, sent, deadline).await,
            Self::Local(dest) => {
                dest.store_until(id, source, sent, deadline, publishing)
                    .await
            }
        }
    }

    /// Copies the destination's `{id}.sepia` into `staging`, never more than
    /// `limit` bytes.
    pub(super) async fn fetch(
        &self,
        id: &str,
        limit: u64,
        staging: &Path,
        traffic: &crate::traffic::TrafficMeter,
    ) -> Result<(), RemoteFailure> {
        let copy = async {
            match self {
                Self::S3(dest) => dest.fetch(id, limit, staging, traffic).await,
                Self::Webdav(dest) => dest.fetch(id, limit, staging, traffic).await,
                Self::Sftp(dest) => dest.fetch(id, limit, staging, traffic).await,
                Self::Local(dest) => dest.fetch(id, limit, staging, traffic).await,
            }
        };
        tokio::time::timeout(TRANSFER_TIMEOUT, copy)
            .await
            .unwrap_or_else(|_| {
                Err(RemoteFailure::new(
                    RemoteFailureCode::Timeout,
                    "remote copy timed out",
                ))
            })
    }
}

/// Uploads one archive to one destination, retrying transient failures up to
/// three times (1 s, then 2 s), and reports the outcome for the backup record.
/// `sent` restarts at 0 only when beginning a new copy.
pub(super) async fn replicate(
    stored: &RemoteStored,
    keys: &KeyStore,
    id: &str,
    source: &Path,
    expected: u64,
    sent: &Arc<AtomicU64>,
    traffic: &crate::traffic::TrafficMeter,
) -> RemoteResult {
    let mut result = RemoteResult {
        id: stored.id.clone(),
        name: stored.name.clone(),
        remote: "failed".into(),
        attempts: 0,
        code: String::new(),
        error: String::new(),
    };
    let destination = match Destination::open(stored, keys) {
        Ok(destination) => destination,
        Err(failure) => {
            result.code = serde_json::to_value(failure.code)
                .ok()
                .and_then(|value| value.as_str().map(str::to_string))
                .unwrap_or_default();
            result.error = failure.detail;
            return result;
        }
    };
    // A late publication belongs only to this archive and destination.
    let mut publishing = None;
    for attempt in 1..=3u8 {
        result.attempts = attempt;
        if publishing.is_none() {
            sent.store(0, Ordering::Relaxed);
        }
        let sent_before = sent.load(Ordering::Relaxed);
        let outcome = destination
            .store(id, source, expected, sent, &mut publishing)
            .await;
        // The copy loops count every byte read for the transfer in `sent`
        // (reqwest body chunks, SFTP WRITE data, local copy blocks); the delta
        // is what this attempt moved, failed legs included.
        traffic.record_system(
            crate::traffic::Direction::ToUpstream,
            sent.load(Ordering::Relaxed).saturating_sub(sent_before),
        );
        match outcome {
            Ok(()) => {
                result.remote = "uploaded".into();
                result.code.clear();
                result.error.clear();
                return result;
            }
            Err(failure) => {
                let retry = failure.code.retryable() && attempt < 3;
                result.code = code_name(failure.code);
                result.error = failure.detail;
                if !retry {
                    return result;
                }
                tokio::time::sleep(Duration::from_secs(1 << (attempt - 1))).await;
            }
        }
    }
    result
}

fn code_name(code: RemoteFailureCode) -> String {
    serde_json::to_value(code)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_default()
}

fn too_large() -> RemoteFailure {
    RemoteFailure::new(
        RemoteFailureCode::HttpStatus,
        "remote backup is larger than its record",
    )
}

/// Maps a non-success HTTP status of one destination request.
fn http_failure(status: reqwest::StatusCode, service: &str, fetching: bool) -> RemoteFailure {
    let code = match status.as_u16() {
        401 => RemoteFailureCode::AuthFailed,
        403 => RemoteFailureCode::Forbidden,
        404 if fetching => RemoteFailureCode::NotFound,
        _ => RemoteFailureCode::HttpStatus,
    };
    RemoteFailure::new(code, format!("{service} returned HTTP {}", status.as_u16()))
}

fn mkcol() -> reqwest::Method {
    reqwest::Method::from_bytes(b"MKCOL").expect("MKCOL is a valid HTTP method")
}

fn remote_http_client() -> Result<reqwest::Client, RemoteFailure> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(TRANSFER_TIMEOUT)
        .build()
        .map_err(|_| {
            RemoteFailure::new(
                RemoteFailureCode::LocalUnavailable,
                "HTTP client unavailable",
            )
        })
}

fn upload_unavailable(_: io::Error) -> RemoteFailure {
    RemoteFailure::new(
        RemoteFailureCode::LocalUnavailable,
        "backup file unavailable",
    )
}

async fn streaming_body(path: &Path, sent: Arc<AtomicU64>) -> Result<reqwest::Body, RemoteFailure> {
    let file = tokio::fs::File::open(path)
        .await
        .map_err(upload_unavailable)?;
    Ok(counted_body(file, sent, None))
}

async fn s3_body(
    path: &Path,
    expected: u64,
    sent: Arc<AtomicU64>,
) -> Result<(reqwest::Body, Arc<AtomicBool>), RemoteFailure> {
    let file = tokio::fs::File::open(path)
        .await
        .map_err(upload_unavailable)?;
    let metadata = file.metadata().await.map_err(upload_unavailable)?;
    if !metadata.is_file() {
        return Err(RemoteFailure::new(
            RemoteFailureCode::LocalUnavailable,
            "backup is not a regular file",
        ));
    }
    // Every attempt must send the length recorded when the archive was created.
    if metadata.len() != expected {
        return Err(RemoteFailure::new(
            RemoteFailureCode::LocalUnavailable,
            "backup file length changed",
        ));
    }
    let failed = Arc::new(AtomicBool::new(false));
    let body = counted_body(file, sent, Some((expected, failed.clone())));
    Ok((body, failed))
}

fn read_limit(remaining: Option<u64>) -> usize {
    remaining.unwrap_or(u64::MAX).min(TRANSFER_CHUNK as u64) as usize
}

/// WebDAV reads to EOF. S3 must deliver exactly the advertised byte count.
fn counted_body(
    mut file: tokio::fs::File,
    sent: Arc<AtomicU64>,
    fixed: Option<(u64, Arc<AtomicBool>)>,
) -> reqwest::Body {
    let stream = async_stream::stream! {
        let mut buffer = vec![0; TRANSFER_CHUNK];
        let mut remaining = fixed.as_ref().map(|(length, _)| *length);
        while remaining != Some(0) {
            match file.read(&mut buffer[..read_limit(remaining)]).await {
                Ok(0) => {
                    if let Some((_, failed)) = &fixed {
                        failed.store(true, Ordering::Release);
                        yield Err(io::Error::from(io::ErrorKind::UnexpectedEof));
                    }
                    break;
                }
                Ok(n) => {
                    remaining = remaining.map(|left| left - n as u64);
                    sent.fetch_add(n as u64, Ordering::Relaxed);
                    yield Ok(bytes::Bytes::copy_from_slice(&buffer[..n]));
                }
                Err(error) => {
                    if let Some((_, failed)) = &fixed {
                        failed.store(true, Ordering::Release);
                    }
                    yield Err(error);
                    break;
                }
            }
        }
    };
    reqwest::Body::wrap_stream(stream)
}

/// Copies into an exclusively created temporary file, syncing it before publication.
async fn copy_counting(
    source: &Path,
    mut output: tokio::fs::File,
    sent: &AtomicU64,
) -> Result<(), io::Error> {
    let mut input = tokio::fs::File::open(source).await?;
    let mut buffer = vec![0; TRANSFER_CHUNK];
    loop {
        let n = input.read(&mut buffer).await?;
        if n == 0 {
            break;
        }
        output.write_all(&buffer[..n]).await?;
        sent.fetch_add(n as u64, Ordering::Relaxed);
    }
    output.flush().await?;
    output.sync_all().await?;
    Ok(())
}

/// Streams an HTTP response into the staging file, stopping as soon as it
/// grows past `limit`. The caller's guard removes the partial file on failure.
async fn download_http(
    response: reqwest::Response,
    limit: u64,
    staging: &Path,
    service: &str,
    traffic: &crate::traffic::TrafficMeter,
) -> Result<(), RemoteFailure> {
    if response
        .content_length()
        .is_some_and(|length| length > limit)
    {
        return Err(too_large());
    }
    let mut stream = response.bytes_stream();
    let mut file = tokio::fs::File::from_std(private_create(staging).map_err(|_| {
        RemoteFailure::new(
            RemoteFailureCode::LocalUnavailable,
            "backup staging file could not be created",
        )
    })?);
    let mut written = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| {
            RemoteFailure::new(
                RemoteFailureCode::Unreachable,
                format!("{service} download failed"),
            )
        })?;
        traffic.record_system(crate::traffic::Direction::FromUpstream, chunk.len() as u64);
        written = written.saturating_add(chunk.len() as u64);
        if written > limit {
            return Err(too_large());
        }
        file.write_all(&chunk)
            .await
            .map_err(|_| staging_failure("backup staging write failed"))?;
    }
    file.sync_all()
        .await
        .map_err(|_| staging_failure("backup staging flush failed"))
}

fn staging_failure(detail: &str) -> RemoteFailure {
    RemoteFailure::new(RemoteFailureCode::LocalUnavailable, detail)
}

/// Copies `source` into the staging file in 64 KiB blocks, stopping as soon
/// as it grows past `limit`. The caller's guard removes the partial file on
/// failure.
async fn copy_into_staging<R: tokio::io::AsyncRead + Unpin>(
    mut source: R,
    limit: u64,
    staging: &Path,
    read_failure: impl Fn(io::Error) -> RemoteFailure,
    traffic: &crate::traffic::TrafficMeter,
) -> Result<(), RemoteFailure> {
    let mut file = tokio::fs::File::from_std(
        private_create(staging)
            .map_err(|_| staging_failure("backup staging file could not be created"))?,
    );
    let mut buffer = vec![0; TRANSFER_CHUNK];
    let mut copied = 0u64;
    loop {
        let n = source.read(&mut buffer).await.map_err(&read_failure)?;
        if n == 0 {
            break;
        }
        traffic.record_system(crate::traffic::Direction::FromUpstream, n as u64);
        copied += n as u64;
        if copied > limit {
            return Err(too_large());
        }
        file.write_all(&buffer[..n])
            .await
            .map_err(|_| staging_failure("backup staging write failed"))?;
    }
    file.sync_all()
        .await
        .map_err(|_| staging_failure("backup staging flush failed"))
}

fn signing_key(secret: &str, date: &str, region: &str) -> [u8; 32] {
    let date_key = hmac_sign(format!("AWS4{secret}").as_bytes(), date.as_bytes());
    let region_key = hmac_sign(&date_key, region.as_bytes());
    let service_key = hmac_sign(&region_key, b"s3");
    hmac_sign(&service_key, b"aws4_request")
        .try_into()
        .expect("HMAC output length")
}

fn hmac_sign(key: &[u8], message: &[u8]) -> Vec<u8> {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC key length");
    mac.update(message);
    mac.finalize().into_bytes().to_vec()
}

// ---------------------------------------------------------------------------
// S3-compatible storage (SigV4, path-style)
// ---------------------------------------------------------------------------

pub(super) struct S3Dest {
    endpoint: String,
    bucket: String,
    region: String,
    access_key: String,
    prefix: String,
    secret: String,
}

impl S3Dest {
    /// The signed `host` header, the URL before the object path, and the
    /// object path itself, built from the stored fields.
    fn target(&self, id: &str) -> Result<(String, String, String), RemoteFailure> {
        let endpoint = url::Url::parse(&self.endpoint).map_err(|_| {
            RemoteFailure::new(RemoteFailureCode::RemoteError, "S3 endpoint invalid")
        })?;
        let host = match endpoint.port() {
            Some(port) => format!("{}:{port}", endpoint.host_str().unwrap_or("")),
            None => endpoint.host_str().unwrap_or("").to_owned(),
        };
        let base = format!("{}://{host}", endpoint.scheme());
        let key = if self.prefix.is_empty() {
            format!("{id}.sepia")
        } else {
            format!("{}/{id}.sepia", self.prefix)
        };
        let encode = |s: &str| {
            s.bytes()
                .map(|b| {
                    if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                        (b as char).to_string()
                    } else {
                        format!("%{b:02X}")
                    }
                })
                .collect::<String>()
        };
        let path = format!(
            "/{}/{}",
            encode(&self.bucket),
            key.split('/').map(encode).collect::<Vec<_>>().join("/")
        );
        Ok((host, base, path))
    }

    /// One SigV4-signed request for the object `{id}.sepia`.
    async fn request(
        &self,
        method: reqwest::Method,
        id: &str,
        body: Option<(&Path, u64, &Arc<AtomicU64>)>,
    ) -> Result<reqwest::Response, RemoteFailure> {
        let (host, base, path) = self.target(id)?;
        let payload_hash = match body {
            Some((file, _, _)) => {
                let file = file.to_path_buf();
                blocking(move || file_sha256(&file))
                    .await
                    .map_err(|detail| {
                        RemoteFailure::new(RemoteFailureCode::LocalUnavailable, detail)
                    })?
            }
            None => hex::encode(Sha256::digest([])),
        };
        let now = chrono::Utc::now();
        let stamp = now.format("%Y%m%dT%H%M%SZ").to_string();
        let date = now.format("%Y%m%d").to_string();
        let canonical_headers =
            format!("host:{host}\nx-amz-content-sha256:{payload_hash}\nx-amz-date:{stamp}\n");
        let signed_headers = "host;x-amz-content-sha256;x-amz-date";
        // SigV4: CanonicalHeaders end with one newline, then SignedHeaders on its own line.
        let canonical =
            format!("{method}\n{path}\n\n{canonical_headers}\n{signed_headers}\n{payload_hash}");
        let scope = format!("{date}/{}/s3/aws4_request", self.region);
        let string_to_sign = format!(
            "AWS4-HMAC-SHA256\n{stamp}\n{scope}\n{}",
            hex::encode(Sha256::digest(canonical.as_bytes()))
        );
        let signature = hex::encode(hmac_sign(
            &signing_key(&self.secret, &date, &self.region),
            string_to_sign.as_bytes(),
        ));
        let authorization = format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
            self.access_key
        );
        let client = remote_http_client()?;
        let mut request = client
            .request(method, format!("{base}{path}"))
            .header("host", host)
            .header("x-amz-date", stamp)
            .header("x-amz-content-sha256", payload_hash)
            .header("authorization", authorization);
        let mut read_failed = None;
        if let Some((file, expected, sent)) = body {
            let (body, failed) = s3_body(file, expected, sent.clone()).await?;
            read_failed = Some(failed);
            request = request
                .header(reqwest::header::CONTENT_LENGTH, expected)
                .body(body);
        }
        let response = request.send().await;
        // reqwest can wrap a body error as a transport failure. Retrying a
        // short read would sign a different, truncated archive.
        if read_failed.is_some_and(|failed| failed.load(Ordering::Acquire)) {
            return Err(RemoteFailure::new(
                RemoteFailureCode::LocalUnavailable,
                "backup file could not be read",
            ));
        }
        response
            .map_err(|_| RemoteFailure::new(RemoteFailureCode::Unreachable, "S3 request failed"))
    }

    async fn store(
        &self,
        id: &str,
        source: &Path,
        expected: u64,
        sent: &Arc<AtomicU64>,
    ) -> Result<(), RemoteFailure> {
        let response = self
            .request(reqwest::Method::PUT, id, Some((source, expected, sent)))
            .await?;
        let status = response.status();
        match status.is_success() {
            true => Ok(()),
            false => Err(http_failure(status, "S3", false)),
        }
    }

    async fn fetch(
        &self,
        id: &str,
        limit: u64,
        staging: &Path,
        traffic: &crate::traffic::TrafficMeter,
    ) -> Result<(), RemoteFailure> {
        let response = self.request(reqwest::Method::GET, id, None).await?;
        let status = response.status();
        if !status.is_success() {
            return Err(http_failure(status, "S3", true));
        }
        download_http(response, limit, staging, "S3", traffic).await
    }
}

// ---------------------------------------------------------------------------
// WebDAV
// ---------------------------------------------------------------------------

pub(super) struct WebdavDest {
    url: String,
    username: String,
    password: String,
}

impl WebdavDest {
    fn object(&self, id: &str) -> String {
        format!("{}/{id}.sepia", self.url)
    }

    fn authorization(&self) -> String {
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD
                .encode(format!("{}:{}", self.username, self.password))
        )
    }

    async fn request(
        &self,
        method: reqwest::Method,
        url: &str,
        body: Option<(&Path, &Arc<AtomicU64>)>,
    ) -> Result<reqwest::Response, RemoteFailure> {
        let mut request = remote_http_client()?
            .request(method, url)
            .header(reqwest::header::AUTHORIZATION, self.authorization());
        if let Some((file, sent)) = body {
            request = request.body(streaming_body(file, sent.clone()).await?);
        }
        request.send().await.map_err(|_| {
            RemoteFailure::new(RemoteFailureCode::Unreachable, "WebDAV request failed")
        })
    }

    async fn store(
        &self,
        id: &str,
        source: &Path,
        sent: &Arc<AtomicU64>,
    ) -> Result<(), RemoteFailure> {
        let object = self.object(id);
        let mut response = self
            .request(reqwest::Method::PUT, &object, Some((source, sent)))
            .await?;
        if matches!(response.status().as_u16(), 404 | 409) {
            // The folder may not exist yet: create it once, then try again.
            self.request(mkcol(), &self.url, None).await?;
            response = self
                .request(reqwest::Method::PUT, &object, Some((source, sent)))
                .await?;
            if matches!(response.status().as_u16(), 404 | 409) {
                return Err(RemoteFailure::new(
                    RemoteFailureCode::NotFound,
                    "WebDAV directory does not exist",
                ));
            }
        }
        let status = response.status();
        match status.is_success() {
            true => Ok(()),
            false => Err(http_failure(status, "WebDAV", false)),
        }
    }

    async fn fetch(
        &self,
        id: &str,
        limit: u64,
        staging: &Path,
        traffic: &crate::traffic::TrafficMeter,
    ) -> Result<(), RemoteFailure> {
        let response = self
            .request(reqwest::Method::GET, &self.object(id), None)
            .await?;
        let status = response.status();
        if !status.is_success() {
            return Err(http_failure(status, "WebDAV", true));
        }
        download_http(response, limit, staging, "WebDAV", traffic).await
    }
}

fn transfer_timeout() -> RemoteFailure {
    RemoteFailure::new(RemoteFailureCode::Timeout, "remote copy timed out")
}

async fn transfer_until<T>(
    deadline: Instant,
    operation: impl Future<Output = Result<T, RemoteFailure>>,
) -> Result<T, RemoteFailure> {
    timeout_at(deadline, operation)
        .await
        .map_err(|_| transfer_timeout())?
}

fn temporary_name(id: &str) -> String {
    let suffix = hex::encode(rand::random::<[u8; 8]>());
    format!(".{id}.sepia.{suffix}.tmp")
}

fn cleanup_unconfirmed(destination_id: &str, name: &str, code: RemoteFailureCode) {
    #[cfg(test)]
    temporary_tests::UNCONFIRMED.with(|count| count.set(count.get() + 1));
    // Only the generated basename and destination id are safe to log.
    eprintln!(
        "backup temporary file cleanup unconfirmed: destination={destination_id:?} temporary={name:?} code={}",
        code_name(code)
    );
}

/// Owns just this attempt's temporary name. The cleanup task survives cancellation
/// even if the caller is cancelled while waiting for explicit error cleanup.
struct TempGuard {
    runtime: tokio::runtime::Handle,
    cleanup: Option<futures_util::future::BoxFuture<'static, ()>>,
}

impl TempGuard {
    fn new(
        destination_id: &str,
        name: &str,
        remove: impl Future<Output = Result<(), RemoteFailureCode>> + Send + 'static,
    ) -> Self {
        let destination_id = destination_id.to_owned();
        let name = name.to_owned();
        let cleanup = async move {
            let code = match timeout(CLEANUP_TIMEOUT, remove).await {
                Ok(Ok(())) => return,
                Ok(Err(code)) => code,
                Err(_) => RemoteFailureCode::Timeout,
            };
            cleanup_unconfirmed(&destination_id, &name, code);
        };
        Self {
            runtime: tokio::runtime::Handle::current(),
            cleanup: Some(Box::pin(cleanup)),
        }
    }

    fn start_cleanup(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        let task = self.cleanup.take()?;
        Some(self.runtime.spawn(task))
    }

    async fn cleanup(mut self) {
        if let Some(task) = self.start_cleanup() {
            let _ = task.await;
        }
    }

    async fn complete(mut self, outcome: Result<(), RemoteFailure>) -> Result<(), RemoteFailure> {
        if outcome.is_ok() {
            self.cleanup = None;
        } else {
            self.cleanup().await;
        }
        outcome
    }
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        drop(self.start_cleanup());
    }
}

// ---------------------------------------------------------------------------
// Local or mounted directory
// ---------------------------------------------------------------------------

mod local_temp;
use local_temp::LocalTemp;

async fn remove_local(temporary: Arc<LocalTemp>) -> Result<(), RemoteFailureCode> {
    tokio::task::spawn_blocking(move || temporary.finish(None))
        .await
        .map_err(|_| RemoteFailureCode::LocalUnavailable)?
        .map_err(|_| RemoteFailureCode::LocalUnavailable)
}

fn local_copy_failure() -> RemoteFailure {
    RemoteFailure::new(RemoteFailureCode::LocalUnavailable, "local copy failed")
}

type LocalPublication = tokio::task::JoinHandle<(TempGuard, Result<(), RemoteFailure>)>;

// A timeout cannot stop a running linkat. Keep its exact result across
// attempts, so a retry never races it or mistakes a foreign file for success.
async fn publish_local_until(
    publishing: &mut Option<LocalPublication>,
    deadline: Instant,
    start: impl Future<Output = Result<LocalPublication, RemoteFailure>>,
) -> Result<(), RemoteFailure> {
    let task = match publishing {
        Some(task) => task,
        None => publishing.insert(start.await?),
    };
    let result = timeout_at(deadline, task)
        .await
        .map_err(|_| transfer_timeout())?;
    *publishing = None;
    let (guard, outcome) = result.map_err(|_| local_copy_failure())?;
    guard.complete(outcome).await
}

pub(super) struct LocalDest {
    destination_id: String,
    directory: PathBuf,
}

impl LocalDest {
    fn copy_path(&self, id: &str) -> PathBuf {
        self.directory.join(format!("{id}.sepia"))
    }

    async fn store_until(
        &self,
        id: &str,
        source: &Path,
        sent: &Arc<AtomicU64>,
        deadline: Instant,
        publishing: &mut Option<LocalPublication>,
    ) -> Result<(), RemoteFailure> {
        publish_local_until(
            publishing,
            deadline,
            self.start_store(id, source, sent, deadline),
        )
        .await
    }

    async fn start_store(
        &self,
        id: &str,
        source: &Path,
        sent: &Arc<AtomicU64>,
        deadline: Instant,
    ) -> Result<LocalPublication, RemoteFailure> {
        // Restoring settings can move the archive directory, and symlinks
        // can change since setup. Use the checked directory for both paths.
        let destination = transfer_until(deadline, async {
            let backups = source.parent().ok_or_else(local_copy_failure)?;
            let backups = tokio::fs::canonicalize(backups)
                .await
                .map_err(|_| local_copy_failure())?;
            let directory = tokio::fs::canonicalize(&self.directory)
                .await
                .map_err(|_| local_copy_failure())?;
            if directory.starts_with(&backups) {
                return Err(RemoteFailure::new(
                    RemoteFailureCode::LocalUnavailable,
                    LOCAL_OUTSIDE_REQUIRED,
                ));
            }
            Ok(Self {
                destination_id: self.destination_id.clone(),
                directory,
            })
        })
        .await?;
        destination
            .start_publish(id, temporary_name(id), deadline, |output| {
                copy_counting(source, output, sent)
            })
            .await
    }

    async fn start_publish<F: Future<Output = io::Result<()>>>(
        &self,
        id: &str,
        name: String,
        deadline: Instant,
        write: impl FnOnce(tokio::fs::File) -> F,
    ) -> Result<LocalPublication, RemoteFailure> {
        let directory = self.directory.clone();
        let destination_id = self.destination_id.clone();
        // Install ownership in the blocking operation itself. If the caller
        // leaves during create, dropping its late result still schedules removal.
        let mut opening = tokio::task::spawn_blocking(move || {
            let temporary =
                Arc::new(LocalTemp::create(&directory, &name).map_err(|_| local_copy_failure())?);
            let guard = if local_temp::ANONYMOUS {
                // The descriptor itself is the cleanup guard, even if a
                // blocking write finishes after cancellation.
                TempGuard {
                    runtime: tokio::runtime::Handle::current(),
                    cleanup: None,
                }
            } else {
                TempGuard::new(&destination_id, &name, remove_local(temporary.clone()))
            };
            let file = temporary
                .file
                .try_clone()
                .map_err(|_| local_copy_failure())?;
            Ok::<_, RemoteFailure>((file, temporary, guard))
        });
        let (output, temporary, mut guard) = match timeout_at(deadline, &mut opening).await {
            Ok(result) => result.map_err(|_| local_copy_failure())??,
            Err(_) => {
                // Abort if still queued. An already running filesystem call
                // cannot be interrupted, so give it the cleanup budget to settle.
                opening.abort();
                let _ = timeout(CLEANUP_TIMEOUT, async {
                    if let Ok(Ok((file, _, guard))) = opening.await {
                        drop(file);
                        guard.cleanup().await;
                    }
                })
                .await;
                return Err(transfer_timeout());
            }
        };
        let written = transfer_until(deadline, async {
            write(tokio::fs::File::from_std(output))
                .await
                .map_err(|_| local_copy_failure())
        })
        .await;
        if let Err(failure) = written {
            guard.cleanup().await;
            return Err(failure);
        }
        // A blocking publication can outlive the caller. Move the guard into that
        // operation so cancellation cannot run cleanup against it concurrently.
        let target = format!("{id}.sepia");
        Ok(tokio::task::spawn_blocking(move || {
            let outcome = temporary
                .finish(Some(&target))
                .map_err(|_| local_copy_failure());
            if outcome.is_ok() {
                guard.cleanup = None;
            }
            (guard, outcome)
        }))
    }

    async fn fetch(
        &self,
        id: &str,
        limit: u64,
        staging: &Path,
        traffic: &crate::traffic::TrafficMeter,
    ) -> Result<(), RemoteFailure> {
        let source = match tokio::fs::File::open(self.copy_path(id)).await {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(RemoteFailure::new(
                    RemoteFailureCode::NotFound,
                    "local copy does not exist",
                ));
            }
            Err(_) => {
                return Err(RemoteFailure::new(
                    RemoteFailureCode::LocalUnavailable,
                    "local copy could not be read",
                ));
            }
        };
        let size = source
            .metadata()
            .await
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        if size > limit {
            return Err(too_large());
        }
        copy_into_staging(
            source,
            limit,
            staging,
            |_| {
                RemoteFailure::new(
                    RemoteFailureCode::LocalUnavailable,
                    "local copy could not be read",
                )
            },
            traffic,
        )
        .await
    }
}

// ---------------------------------------------------------------------------
// SFTP
// ---------------------------------------------------------------------------

pub(super) struct SftpDest {
    destination_id: String,
    host: String,
    port: u16,
    path: String,
    username: String,
    auth: SftpAuth,
    host_key: String,
    /// The password, or the private key, by `auth`; the other is absent.
    password: Option<String>,
    key: Option<russh::keys::PrivateKey>,
}

/// Refuses any server whose host key is not the saved fingerprint.
struct SftpClient {
    expected: String,
}

impl russh::client::Handler for SftpClient {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let fingerprint = server_public_key
            .public_key()
            .fingerprint(HashAlg::Sha256)
            .to_string();
        match fingerprint == self.expected {
            true => Ok(true),
            false => Err(russh::Error::UnknownKey),
        }
    }
}

/// Records the server's host key and refuses it, which ends the handshake
/// before anything is authenticated.
struct HostKeyReader {
    seen: std::sync::Arc<tokio::sync::Mutex<Option<String>>>,
}

impl russh::client::Handler for HostKeyReader {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        *self.seen.lock().await = Some(
            server_public_key
                .public_key()
                .fingerprint(HashAlg::Sha256)
                .to_string(),
        );
        Err(russh::Error::UnknownKey)
    }
}

/// Uploads need WRITE receipts independently of the optional FSYNC.
struct SftpConnection {
    // In-memory protocol tests use a duplex stream without an SSH transport.
    session: Option<russh::client::Handle<SftpClient>>,
    sftp: RawSftpSession,
    path: String,
    fsync: bool,
    posix_rename: bool,
    packet_limit: u64,
    write_limit: u64,
}

impl SftpDest {
    async fn channel(
        &self,
    ) -> Result<
        (
            russh::client::Handle<SftpClient>,
            russh::Channel<russh::client::Msg>,
        ),
        RemoteFailure,
    > {
        let mut config = russh::client::Config::default();
        config.keepalive_interval = Some(Duration::from_secs(15));
        config.keepalive_max = 3;
        let mut session = russh::client::connect(
            std::sync::Arc::new(config),
            (self.host.as_str(), self.port),
            SftpClient {
                expected: self.host_key.clone(),
            },
        )
        .await
        .map_err(ssh_failure)?;
        let authenticated = match self.auth {
            SftpAuth::Password => {
                session
                    .authenticate_password(
                        &self.username,
                        self.password.as_deref().unwrap_or_default(),
                    )
                    .await
            }
            SftpAuth::Key => {
                let key = self.key.clone().ok_or_else(|| {
                    RemoteFailure::new(
                        RemoteFailureCode::RemoteError,
                        "SFTP private key is missing",
                    )
                })?;
                let hash = match key.algorithm() {
                    russh::keys::Algorithm::Rsa { .. } => {
                        match session.best_supported_rsa_hash().await {
                            Ok(Some(Some(alg))) => Some(alg),
                            _ => Some(HashAlg::Sha256),
                        }
                    }
                    _ => None,
                };
                session
                    .authenticate_publickey(
                        &self.username,
                        russh::keys::PrivateKeyWithHashAlg::new(std::sync::Arc::new(key), hash),
                    )
                    .await
            }
        }
        .map_err(ssh_failure)?;
        if !authenticated.success() {
            return Err(RemoteFailure::new(
                RemoteFailureCode::AuthFailed,
                "SFTP authentication failed",
            ));
        }
        let channel = session.channel_open_session().await.map_err(ssh_failure)?;
        channel
            .request_subsystem(true, "sftp")
            .await
            .map_err(ssh_failure)?;
        Ok((session, channel))
    }

    async fn connect(&self) -> Result<SftpConnection, RemoteFailure> {
        let (session, channel) = self.channel().await?;
        SftpConnection::new(Some(session), channel.into_stream(), self.path.clone()).await
    }

    async fn store_until(
        self: &Arc<Self>,
        id: &str,
        source: &Path,
        sent: &Arc<AtomicU64>,
        deadline: Instant,
    ) -> Result<(), RemoteFailure> {
        let connection = transfer_until(deadline, self.connect()).await?;
        let destination = self.clone();
        connection
            .publish_until(
                &self.destination_id,
                id,
                source,
                sent,
                deadline,
                async move { destination.connect().await },
            )
            .await
    }

    async fn fetch(
        &self,
        id: &str,
        limit: u64,
        staging: &Path,
        traffic: &crate::traffic::TrafficMeter,
    ) -> Result<(), RemoteFailure> {
        let (session, channel) = self.channel().await?;
        let sftp = russh_sftp::client::SftpSession::new(channel.into_stream())
            .await
            .map_err(sftp_failure)?;
        let path = format!("{}/{id}.sepia", self.path);
        let outcome = Self::fetch_file(&sftp, &path, limit, staging, traffic).await;
        let _ = session
            .disconnect(russh::Disconnect::ByApplication, "", "")
            .await;
        outcome
    }

    async fn fetch_file(
        sftp: &russh_sftp::client::SftpSession,
        path: &str,
        limit: u64,
        staging: &Path,
        traffic: &crate::traffic::TrafficMeter,
    ) -> Result<(), RemoteFailure> {
        match sftp.metadata(path).await {
            Ok(metadata) if metadata.size.is_some_and(|size| size > limit) => {
                return Err(too_large());
            }
            Err(russh_sftp::client::error::Error::Status(status))
                if status.status_code == russh_sftp::protocol::StatusCode::NoSuchFile =>
            {
                return Err(RemoteFailure::new(
                    RemoteFailureCode::NotFound,
                    "SFTP file does not exist",
                ));
            }
            _ => {}
        }
        let file = sftp.open(path).await.map_err(sftp_failure)?;
        copy_into_staging(
            file,
            limit,
            staging,
            |error| RemoteFailure::new(RemoteFailureCode::RemoteError, format!("SFTP: {error}")),
            traffic,
        )
        .await
    }
}

impl SftpConnection {
    async fn new(
        session: Option<russh::client::Handle<SftpClient>>,
        stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
        path: String,
    ) -> Result<Self, RemoteFailure> {
        use russh_sftp::{client::Config, extensions};

        let mut sftp = RawSftpSession::new(stream);
        let version = sftp.init().await.map_err(sftp_failure)?;
        let supports = |name: &str| version.extensions.get(name).is_some_and(|v| v == "1");
        let limits = if supports(extensions::LIMITS) {
            sftp.limits().await.map_err(sftp_failure)?.into()
        } else {
            Default::default()
        };
        sftp.set_limits(limits);
        let config = Config::default();
        let packet_limit = u64::from(config.max_write_packet_len.min(config.max_packet_len));
        Ok(Self {
            session,
            sftp,
            path,
            fsync: supports(extensions::FSYNC),
            posix_rename: supports(extensions::POSIX_RENAME),
            packet_limit: packet_limit.min(limits.packet_len.unwrap_or(u64::MAX)),
            write_limit: limits.write_len.unwrap_or(u64::MAX),
        })
    }

    fn remote_path(&self, name: &str) -> String {
        format!("{}/{}", self.path, name)
    }

    async fn remove_temporary(&self, path: &str) -> Result<(), RemoteFailureCode> {
        match self.sftp.remove(path).await.map_err(sftp_failure) {
            Ok(_) => Ok(()),
            Err(e) if e.code == RemoteFailureCode::NotFound => Ok(()),
            Err(e) => Err(e.code),
        }
    }

    async fn publish_until(
        self,
        destination_id: &str,
        id: &str,
        source: &Path,
        sent: &Arc<AtomicU64>,
        deadline: Instant,
        reconnect: impl Future<Output = Result<Self, RemoteFailure>> + Send + 'static,
    ) -> Result<(), RemoteFailure> {
        let connection = Arc::new(self);
        let name = temporary_name(id);
        let temporary = connection.remote_path(&name);
        let original = connection.clone();
        let path = temporary.clone();
        let source = source.to_owned();
        let sent = sent.clone();
        let destination_id = destination_id.to_owned();
        // Dropping the caller stops copying but cannot retract a sent OPEN or
        // CLOSE. Keep their original waiters and connection alive until settled.
        let (caller, mut stopped) = tokio::sync::watch::channel(());
        let mut cancel_copy = stopped.clone();
        let preparing = tokio::spawn(async move {
            let prepare = async {
                let file = original
                    .create(&path, &destination_id, &name, &mut cancel_copy)
                    .await?;
                // Keep pending receipts outside the cancellable copy. Unlike
                // File::flush, draining them here never submits an FSYNC.
                let mut pending = FuturesOrdered::new();
                let mut written = tokio::select! {
                    biased;
                    _ = cancel_copy.changed() => Err(transfer_timeout()),
                    result = original.write(&file, &source, &sent, &mut pending) => result,
                };
                while let Some(reply) = pending.next().await {
                    written = written.and(reply.map(|_| ()).map_err(sftp_io_failure));
                }
                if written.is_ok() && original.fsync {
                    written = tokio::select! {
                        biased;
                        _ = cancel_copy.changed() => Err(transfer_timeout()),
                        reply = original.sftp.fsync(&file) => reply.map(|_| ()).map_err(sftp_io_failure),
                    };
                }
                if let Err(error) = original.sftp.close(file).await {
                    let failure = sftp_io_failure(error);
                    cleanup_unconfirmed(&destination_id, &name, failure.code);
                    return written.and(Err(failure));
                }
                // Only now can NotFound mean that the temporary is gone.
                // A late result dropped by the caller still runs this guard.
                let cleanup = original.clone();
                let temporary = path.clone();
                let guard = TempGuard::new(&destination_id, &name, async move {
                    if matches!(
                        timeout(SFTP_GRACE, cleanup.remove_temporary(&temporary)).await,
                        Ok(Ok(()))
                    ) {
                        return Ok(());
                    }
                    let fresh = reconnect.await.map_err(|e| e.code)?;
                    fresh.remove_temporary(&temporary).await
                });
                if let Err(failure) = written {
                    guard.cleanup().await;
                    return Err(failure);
                }
                Ok(guard)
            };
            tokio::pin!(prepare);
            tokio::select! {
                result = &mut prepare => result,
                _ = stopped.changed() => {
                    if timeout(CLEANUP_TIMEOUT, prepare).await.is_err() {
                        cleanup_unconfirmed(&destination_id, &name, RemoteFailureCode::Timeout);
                    }
                    Err(transfer_timeout())
                }
            }
        });
        let guard = timeout_at(deadline, preparing)
            .await
            .map_err(|_| transfer_timeout())?
            .map_err(|_| {
                RemoteFailure::new(RemoteFailureCode::RemoteError, "SFTP upload interrupted")
            })??;
        drop(caller);
        let outcome = transfer_until(deadline, connection.publish(id, &temporary)).await;
        let outcome = guard.complete(outcome).await;
        let _ = timeout(SFTP_GRACE, connection.finish()).await;
        outcome
    }

    async fn create(
        &self,
        path: &str,
        destination_id: &str,
        name: &str,
        cancelled: &mut tokio::sync::watch::Receiver<()>,
    ) -> Result<SftpHandle, RemoteFailure> {
        use russh_sftp::{
            client::error::Error,
            protocol::{OpenFlags, StatusCode},
        };
        let flags = OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE;
        let mut tried_mkdir = false;
        loop {
            if cancelled.has_changed().is_err() {
                return Err(transfer_timeout());
            }
            match self.sftp.open(path, flags, FileAttributes::empty()).await {
                Ok(file) => return Ok(file.handle),
                Err(Error::Status(status)) => {
                    if tried_mkdir || status.status_code != StatusCode::NoSuchFile {
                        return Err(sftp_failure(Error::Status(status)));
                    }
                    tried_mkdir = true;
                    tokio::select! {
                        _ = cancelled.changed() => return Err(transfer_timeout()),
                        _ = self.sftp.mkdir(&self.path, FileAttributes::empty()) => {}
                    }
                }
                Err(error) => {
                    // No handle and no definite rejection. Never guess ownership.
                    let failure = sftp_failure(error);
                    cleanup_unconfirmed(destination_id, name, failure.code);
                    return Err(failure);
                }
            }
        }
    }

    async fn write(
        &self,
        file: &SftpHandle,
        source: &Path,
        sent: &AtomicU64,
        pending: &mut FuturesOrdered<PendingWrite>,
    ) -> Result<(), RemoteFailure> {
        // Framed WRITE: length, type, request id, handle length, offset and data length.
        let overhead = 25 + file.as_bytes().len() as u64;
        let chunk = self
            .packet_limit
            .saturating_sub(overhead)
            .min(self.write_limit) as usize;
        if chunk == 0 {
            return Err(RemoteFailure::new(
                RemoteFailureCode::RemoteError,
                "SFTP write limit too small",
            ));
        }
        let window = russh_sftp::client::Config::default().max_concurrent_writes;
        let mut offset = 0;
        let mut input = tokio::fs::File::open(source)
            .await
            .map_err(|_| staging_failure("backup file unavailable"))?;
        let mut buffer = vec![0; TRANSFER_CHUNK];
        loop {
            let n = input
                .read(&mut buffer)
                .await
                .map_err(|_| staging_failure("backup file could not be read"))?;
            if n == 0 {
                break;
            }
            sent.fetch_add(n as u64, Ordering::Relaxed);
            for data in buffer[..n].chunks(chunk) {
                if pending.len() >= window {
                    pending
                        .next()
                        .await
                        .expect("full write window")
                        .map_err(sftp_io_failure)?;
                }
                let reply = self
                    .sftp
                    .write_nowait(file, offset, data)
                    .map_err(sftp_io_failure)?;
                pending.push_back(reply);
                offset += data.len() as u64;
            }
        }
        Ok(())
    }

    async fn publish(&self, id: &str, temporary: &str) -> Result<(), RemoteFailure> {
        let final_path = self.remote_path(&format!("{id}.sepia"));
        if self.posix_rename {
            self.sftp.posix_rename(temporary, &final_path).await
        } else {
            self.sftp.rename(temporary, &final_path).await
        }
        .map(|_| ())
        .map_err(sftp_failure)
    }

    async fn finish(&self) {
        if let Some(session) = &self.session {
            let _ = session
                .disconnect(russh::Disconnect::ByApplication, "", "")
                .await;
        }
    }
}

fn sftp_io_failure(error: russh_sftp::client::error::Error) -> RemoteFailure {
    use russh_sftp::client::error::Error;
    match error {
        Error::Timeout => sftp_failure(error),
        Error::Status(status) => RemoteFailure::new(
            RemoteFailureCode::RemoteError,
            format!("SFTP: {}", status.error_message),
        ),
        other => RemoteFailure::new(RemoteFailureCode::RemoteError, format!("SFTP: {other}")),
    }
}

fn ssh_failure(error: russh::Error) -> RemoteFailure {
    match error {
        russh::Error::UnknownKey => RemoteFailure::new(
            RemoteFailureCode::HostKeyMismatch,
            "SFTP host key does not match the saved fingerprint",
        ),
        _ => RemoteFailure::new(RemoteFailureCode::Unreachable, "SFTP connection failed"),
    }
}

fn sftp_failure(error: russh_sftp::client::error::Error) -> RemoteFailure {
    use russh_sftp::client::error::Error;
    match error {
        Error::Status(status) => RemoteFailure::new(
            match status.status_code {
                russh_sftp::protocol::StatusCode::NoSuchFile => RemoteFailureCode::NotFound,
                russh_sftp::protocol::StatusCode::PermissionDenied => RemoteFailureCode::Forbidden,
                _ => RemoteFailureCode::RemoteError,
            },
            format!("SFTP: {}", status.error_message),
        ),
        Error::Timeout => RemoteFailure::new(RemoteFailureCode::Timeout, "SFTP request timed out"),
        other => RemoteFailure::new(RemoteFailureCode::Unreachable, format!("SFTP: {other}")),
    }
}

#[cfg(test)]
#[path = "../../tests/support/sftp_fixture.rs"]
mod sftp_fixture;

#[cfg(test)]
mod temporary_tests {
    use super::*;
    use local_temp::ANONYMOUS;
    use sftp_fixture::{MemorySftp, RequestPause, SftpStore};
    use std::future::pending;

    const WATCHDOG: Duration = Duration::from_secs(10);

    // These tests run on separate current-thread runtimes.
    thread_local! {
        pub(super) static UNCONFIRMED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    fn assert_local_temporary(path: &Path) {
        if ANONYMOUS {
            assert!(!path.try_exists().unwrap());
        } else {
            assert!(path.is_file());
        }
    }

    impl LocalDest {
        async fn publish_until<F: Future<Output = io::Result<()>>>(
            &self,
            id: &str,
            name: String,
            deadline: Instant,
            write: impl FnOnce(tokio::fs::File) -> F,
        ) -> Result<(), RemoteFailure> {
            publish_local_until(
                &mut None,
                deadline,
                self.start_publish(id, name, deadline, write),
            )
            .await
        }
    }

    #[tokio::test]
    async fn local_timeout_removes_only_owned_temp() {
        let directory = tempfile::tempdir().unwrap();
        let dest = LocalDest {
            destination_id: "local".into(),
            directory: directory.path().into(),
        };
        let copy = dest.copy_path("item");
        let other = directory.path().join("other.tmp");
        fs::write(&copy, b"previous").unwrap();
        fs::write(&other, b"other").unwrap();
        let name = temporary_name("item");
        let path = directory.path().join(&name);
        let mut entered = false;
        let outcome = dest
            .publish_until(
                "item",
                name,
                Instant::now() + Duration::from_millis(500),
                |output| {
                    entered = true;
                    assert_local_temporary(&path);
                    async move {
                        let _output = output;
                        pending().await
                    }
                },
            )
            .await;
        assert!(entered);
        assert!(outcome.unwrap_err().code == RemoteFailureCode::Timeout);
        assert!(!path.exists());
        let collision = dest
            .publish_until(
                "item",
                "other.tmp".into(),
                Instant::now() + WATCHDOG,
                |_| async { Ok(()) },
            )
            .await;
        assert!(collision.unwrap_err().code == RemoteFailureCode::LocalUnavailable);
        assert_eq!(fs::read(&copy).unwrap(), b"previous");
        assert_eq!(fs::read(&other).unwrap(), b"other");
    }

    #[tokio::test]
    async fn local_cancel_and_io_failure_leave_a_clean_retry() {
        let directory = tempfile::tempdir().unwrap();
        let dest = LocalDest {
            destination_id: "local".into(),
            directory: directory.path().into(),
        };
        let name = temporary_name("item");
        let path = directory.path().join(&name);
        let (started, ready) = tokio::sync::oneshot::channel();
        let deadline = Instant::now() + WATCHDOG;
        {
            let mut upload =
                std::pin::pin!(
                    dest.publish_until("item", name, deadline, |output| async move {
                        started.send(()).unwrap();
                        let _output = output;
                        pending().await
                    })
                );
            tokio::select! {
                result = ready => result.unwrap(),
                _ = &mut upload => panic!("copy did not reach the write barrier"),
            }
            assert_local_temporary(&path);
        }
        timeout_at(deadline, async {
            while path.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let source_dir = tempfile::tempdir().unwrap();
        let source = source_dir.path().join("archive");
        let sent = Arc::new(AtomicU64::new(0));
        let error = dest
            .store_until("item", &source, &sent, deadline, &mut None)
            .await
            .unwrap_err();
        assert!(error.code == RemoteFailureCode::LocalUnavailable);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
        fs::write(&source, b"data").unwrap();
        assert!(
            dest.store_until("item", &source, &sent, deadline, &mut None)
                .await
                .is_ok()
        );
        assert_eq!(fs::read(dest.copy_path("item")).unwrap(), b"data");
        assert_eq!(sent.load(Ordering::Relaxed), 4);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_replacement_survives_timeout_cancellation_and_publication() {
        use std::os::unix::fs::MetadataExt;

        #[derive(Clone, Copy, PartialEq)]
        enum End {
            Timeout,
            Cancel,
            Publish,
        }
        for end in [End::Timeout, End::Cancel, End::Publish] {
            let directory = tempfile::tempdir().unwrap();
            let dest = LocalDest {
                destination_id: "local".into(),
                directory: directory.path().into(),
            };
            let previous = dest.copy_path("item");
            fs::write(&previous, b"previous").unwrap();
            let name = temporary_name("item");
            let path = directory.path().join(&name);
            let saved = directory.path().join("saved");
            let (started, ready) = tokio::sync::oneshot::channel();
            let limit = if end == End::Timeout {
                Duration::from_millis(500)
            } else {
                WATCHDOG
            };
            let before = UNCONFIRMED.get();
            let mut upload = Box::pin(dest.publish_until(
                "item",
                name,
                Instant::now() + limit,
                |output| async {
                    let owned = output.metadata().await.unwrap();
                    let identity = (owned.dev(), owned.ino());
                    if ANONYMOUS {
                        assert_eq!(owned.nlink(), 0);
                        assert!(!path.try_exists().unwrap());
                    } else {
                        fs::rename(&path, &saved).unwrap();
                        let moved = fs::metadata(&saved).unwrap();
                        assert_eq!(identity, (moved.dev(), moved.ino()));
                    }
                    fs::write(&path, b"replacement").unwrap();
                    let replaced = fs::symlink_metadata(&path).unwrap();
                    assert_ne!(identity, (replaced.dev(), replaced.ino()));
                    if end != End::Publish {
                        started.send(()).unwrap();
                        pending::<()>().await;
                    }
                    drop(output);
                    Ok(())
                },
            ));
            if end == End::Cancel {
                tokio::select! {
                    result = ready => result.unwrap(),
                    _ = &mut upload => panic!("copy did not reach the replacement barrier"),
                }
                drop(upload);
            } else {
                let failure = upload.await.unwrap_err();
                let expected = if end == End::Timeout {
                    RemoteFailureCode::Timeout
                } else {
                    RemoteFailureCode::LocalUnavailable
                };
                assert!(failure.code == expected);
            }
            if ANONYMOUS {
                assert_eq!(UNCONFIRMED.get(), before);
            } else {
                timeout(WATCHDOG, async {
                    while UNCONFIRMED.get() == before {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                assert!(saved.is_file());
            }
            assert_eq!(fs::read(&path).unwrap(), b"replacement");
            assert_eq!(fs::read(&previous).unwrap(), b"previous");
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[tokio::test]
    async fn local_retry_uses_the_timed_out_publication_result() {
        for collision in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let dest = LocalDest {
                destination_id: "local".into(),
                directory: directory.path().into(),
            };
            let source_dir = tempfile::tempdir().unwrap();
            let source = source_dir.path().join("archive");
            fs::write(&source, b"uploaded").unwrap();
            let target = dest.copy_path("item");
            if collision {
                fs::write(&target, b"previous").unwrap();
            }
            let sent = Arc::new(AtomicU64::new(0));
            let deadline = Instant::now() + WATCHDOG;
            let task = dest
                .start_store("item", &source, &sent, deadline)
                .await
                .unwrap_or_else(|e| panic!("{}", e.detail));
            // Hold the real publication result past the first deadline.
            let (release, blocked) = tokio::sync::oneshot::channel();
            let delayed = tokio::spawn(async move {
                let result = task.await.unwrap();
                blocked.await.unwrap();
                result
            });
            let mut publishing = None;
            let first =
                publish_local_until(&mut publishing, Instant::now(), async { Ok(delayed) }).await;
            assert!(first.unwrap_err().code == RemoteFailureCode::Timeout);
            fs::remove_file(&source).unwrap();
            release.send(()).unwrap();
            let retry = dest
                .store_until("item", &source, &sent, deadline, &mut publishing)
                .await;
            assert!(publishing.is_none());
            assert_eq!(sent.load(Ordering::Relaxed), 8);
            if collision {
                assert!(retry.unwrap_err().code == RemoteFailureCode::LocalUnavailable);
                assert_eq!(fs::read(target).unwrap(), b"previous");
            } else {
                assert!(retry.is_ok());
                assert_eq!(fs::read(target).unwrap(), b"uploaded");
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[tokio::test]
    async fn local_publication_links_the_open_inode_despite_extra_stage_entries() {
        use std::os::unix::fs::MetadataExt;

        let directory = tempfile::tempdir().unwrap();
        let dest = LocalDest {
            destination_id: "local".into(),
            directory: directory.path().into(),
        };
        let name = temporary_name("item");
        let stage = directory.path().join(&name);
        let before = UNCONFIRMED.get();
        let mut original = None;
        let outcome = dest
            .publish_until(
                "item",
                name,
                Instant::now() + WATCHDOG,
                |mut output| async {
                    output.write_all(b"data").await?;
                    output.flush().await?;
                    let owned = output.metadata().await?;
                    drop(output);
                    original = Some((owned.dev(), owned.ino()));
                    // Previously an extra entry made rmdir fail after a successful rename.
                    fs::create_dir_all(&stage)?;
                    fs::write(stage.join("other"), b"other")?;
                    Ok(())
                },
            )
            .await;
        let published = fs::metadata(dest.copy_path("item")).unwrap();
        assert_eq!(original, Some((published.dev(), published.ino())));
        assert_eq!(fs::read(dest.copy_path("item")).unwrap(), b"data");
        assert!(outcome.is_ok());
        assert_eq!(fs::read(stage.join("other")).unwrap(), b"other");
        assert_eq!(UNCONFIRMED.get(), before);
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[tokio::test]
    async fn local_cleanup_ignores_empty_directory_and_late_publish_collision() {
        for publish in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let dest = LocalDest {
                destination_id: "local".into(),
                directory: directory.path().into(),
            };
            let name = temporary_name("item");
            let stage = directory.path().join(&name);
            let target = dest.copy_path("item");
            let outcome = dest
                .publish_until("item", name, Instant::now() + WATCHDOG, |output| {
                    drop(output);
                    fs::create_dir(&stage).unwrap();
                    fs::write(&target, b"previous").unwrap();
                    async {
                        if publish {
                            Ok(())
                        } else {
                            Err(io::ErrorKind::Interrupted.into())
                        }
                    }
                })
                .await;
            assert!(outcome.unwrap_err().code == RemoteFailureCode::LocalUnavailable);
            assert!(stage.is_dir());
            assert_eq!(fs::read(&target).unwrap(), b"previous");
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn local_cleanup_retains_exclusive_handle_after_writer_drops() {
        let directory = tempfile::tempdir().unwrap();
        let dest = LocalDest {
            destination_id: "local".into(),
            directory: directory.path().into(),
        };
        let name = temporary_name("item");
        let path = directory.path().join(&name);
        let previous = dest.copy_path("item");
        fs::write(&previous, b"previous").unwrap();
        let mut entered = false;
        let result = dest
            .publish_until("item", name, Instant::now() + WATCHDOG, |output| {
                drop(output);
                entered = true;
                assert!(fs::rename(&path, directory.path().join("moved")).is_err());
                assert!(fs::remove_file(&path).is_err());
                async { Err(io::ErrorKind::Interrupted.into()) }
            })
            .await;
        assert!(entered && result.is_err());
        assert!(!path.exists());
        assert_eq!(fs::read(previous).unwrap(), b"previous");
    }

    #[tokio::test]
    async fn concurrent_local_uploads_publish_their_own_files() {
        let directory = tempfile::tempdir().unwrap();
        let dest = LocalDest {
            destination_id: "local".into(),
            directory: directory.path().into(),
        };
        let barrier = tokio::sync::Barrier::new(2);
        let publish = |id: &'static str| {
            let barrier = &barrier;
            dest.publish_until(
                id,
                temporary_name(id),
                Instant::now() + WATCHDOG,
                move |mut output| async move {
                    output.write_all(id.as_bytes()).await?;
                    output.flush().await?;
                    barrier.wait().await;
                    Ok(())
                },
            )
        };
        let (first, second) = tokio::join!(publish("first"), publish("second"));
        assert!(first.is_ok() && second.is_ok());
        for id in ["first", "second"] {
            assert_eq!(fs::read(dest.copy_path(id)).unwrap(), id.as_bytes());
        }
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);
    }

    type Store = Arc<tokio::sync::Mutex<SftpStore>>;

    async fn connect_memory(store: Store) -> Result<SftpConnection, RemoteFailure> {
        let (client, server) = tokio::io::duplex(64 * 1024);
        russh_sftp::server::run(server, MemorySftp::new(store)).await;
        memory_client(client).await
    }

    async fn memory_client(
        client: tokio::io::DuplexStream,
    ) -> Result<SftpConnection, RemoteFailure> {
        SftpConnection::new(None, client, "/copies".into()).await
    }

    #[derive(Clone, Copy, PartialEq)]
    enum PendingReply {
        Refused,
        Open,
        Close,
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Interruption {
        Cancel,
        Deadline,
        Disconnect,
    }

    async fn interrupt_sftp(reply: PendingReply, interruption: Interruption) {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("empty");
        fs::write(&source, []).unwrap();
        let gate = Arc::new(RequestPause::default());
        let mut initial = SftpStore {
            collide: reply == PendingReply::Refused,
            // A cancelled OPEN must skip FSYNC even if the server advertises it.
            fsync_delay: (reply == PendingReply::Open).then_some(CLEANUP_TIMEOUT + SFTP_GRACE),
            ..Default::default()
        };
        match reply {
            PendingReply::Refused | PendingReply::Open => initial.pause_open = Some(gate.clone()),
            PendingReply::Close => initial.pause_close = Some(gate.clone()),
        }
        let final_path = "/copies/item.sepia";
        initial
            .files
            .insert(final_path.into(), b"previous".to_vec());
        let store: Store = Arc::new(initial.into());
        let (client, mut upstream) = tokio::io::duplex(64 * 1024);
        let (mut downstream, server) = tokio::io::duplex(64 * 1024);
        russh_sftp::server::run(server, MemorySftp::new(store.clone())).await;
        let bridge = tokio::spawn(async move {
            let _ = tokio::io::copy_bidirectional(&mut upstream, &mut downstream).await;
        });
        let connection = memory_client(client)
            .await
            .unwrap_or_else(|e| panic!("{}", e.detail));
        let reconnect = connect_memory(store.clone());
        let upload = tokio::spawn(async move {
            let limit = if interruption == Interruption::Deadline {
                Duration::from_millis(350)
            } else {
                WATCHDOG
            };
            connection
                .publish_until(
                    "sftp",
                    "item",
                    &source,
                    &Arc::new(AtomicU64::new(0)),
                    Instant::now() + limit,
                    reconnect,
                )
                .await
        });
        gate.entered.notified().await;
        assert!(!upload.is_finished());
        if interruption == Interruption::Deadline {
            assert!(upload.await.unwrap().unwrap_err().code == RemoteFailureCode::Timeout);
        } else {
            upload.abort();
            assert!(matches!(upload.await, Err(e) if e.is_cancelled()));
        }
        if interruption == Interruption::Disconnect {
            bridge.abort();
            let _ = bridge.await;
        } else if interruption == Interruption::Deadline {
            // Let the original fallback window elapse before OPEN/CLOSE takes
            // effect. No fresh session can yet establish absence.
            tokio::time::sleep(SFTP_GRACE + Duration::from_millis(50)).await;
        }
        assert!(store.lock().await.removes.is_empty());
        gate.release.notify_one();
        // Wait for both the server handler and any reconnect future to exit.
        while Arc::strong_count(&store) > 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let state = store.lock().await;
        assert_eq!(state.files[final_path], b"previous");
        assert_eq!(state.fsyncs, 0);
        if reply == PendingReply::Refused {
            assert!(state.removes.is_empty());
            assert_eq!(state.files.len(), 2);
            assert!(state.files.values().any(|bytes| bytes == b"other"));
        } else if interruption == Interruption::Disconnect {
            // The server processed CLOSE, but the reply can never arrive.
            assert!(state.removes.is_empty());
            assert_eq!(state.files.len(), 2);
        } else {
            assert_eq!(state.removes.len(), 1);
            assert!(state.removes[0].starts_with("/copies/.item.sepia."));
            assert_eq!(state.files.len(), 1);
        }
    }

    #[tokio::test]
    async fn sftp_delayed_exclusive_refusal_never_removes_another_file() {
        timeout(WATCHDOG, async {
            tokio::join!(
                interrupt_sftp(PendingReply::Refused, Interruption::Deadline),
                interrupt_sftp(PendingReply::Refused, Interruption::Cancel),
            );
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn sftp_late_open_and_close_settle_before_removal() {
        timeout(WATCHDOG, async {
            tokio::join!(
                interrupt_sftp(PendingReply::Open, Interruption::Deadline),
                interrupt_sftp(PendingReply::Open, Interruption::Cancel),
                interrupt_sftp(PendingReply::Close, Interruption::Deadline),
                interrupt_sftp(PendingReply::Close, Interruption::Cancel),
            );
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn sftp_syncs_once_and_cleans_up_on_sync_timeout() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("archive");
        let data: Vec<u8> = (0..=255).cycle().take(TRANSFER_CHUNK * 18).collect();
        fs::write(&source, &data).unwrap();
        for delay in [Duration::ZERO, Duration::from_millis(1300)] {
            let initial = SftpStore {
                fsync_delay: Some(delay),
                ..Default::default()
            };
            let store: Store = Arc::new(initial.into());
            let connection = connect_memory(store.clone())
                .await
                .unwrap_or_else(|e| panic!("{}", e.detail));
            connection.sftp.set_timeout(1);
            let outcome = connection
                .publish_until(
                    "sftp",
                    "item",
                    &source,
                    &Arc::new(AtomicU64::new(0)),
                    Instant::now() + WATCHDOG,
                    connect_memory(store.clone()),
                )
                .await;
            let state = store.lock().await;
            assert_eq!(state.fsyncs, 1);
            if delay.is_zero() {
                assert!(outcome.is_ok());
                assert_eq!(state.files["/copies/item.sepia"], data);
                assert!(state.removes.is_empty());
            } else {
                assert!(outcome.unwrap_err().code == RemoteFailureCode::Timeout);
                assert_eq!(state.removes.len(), 1);
                assert!(state.files.is_empty());
            }
        }
    }

    #[tokio::test]
    async fn sftp_consecutive_write_refusals_keep_first_error_and_wait_for_close() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("archive");
        // One local read queues multiple SFTP packets before the first flush.
        fs::write(&source, vec![0; TRANSFER_CHUNK]).unwrap();
        let gate = Arc::new(RequestPause::default());
        let final_path = "/copies/item.sepia";
        let mut initial = SftpStore {
            write_errors: ["first refusal", "second refusal"].into(),
            fsync_delay: Some(Duration::ZERO),
            pause_close: Some(gate.clone()),
            ..Default::default()
        };
        initial
            .files
            .insert(final_path.into(), b"previous".to_vec());
        let store: Store = Arc::new(initial.into());
        let before = UNCONFIRMED.get();
        let connection = connect_memory(store.clone())
            .await
            .unwrap_or_else(|e| panic!("{}", e.detail));
        let sent = Arc::new(AtomicU64::new(0));
        let upload = connection.publish_until(
            "sftp",
            "item",
            &source,
            &sent,
            Instant::now() + WATCHDOG,
            connect_memory(store.clone()),
        );
        tokio::pin!(upload);
        tokio::select! {
            _ = gate.entered.notified() => {}
            _ = &mut upload => panic!("upload returned before CLOSE was acknowledged"),
        }
        {
            let state = store.lock().await;
            assert!(state.write_errors.is_empty());
            assert_eq!(state.fsyncs, 0);
            assert!(state.removes.is_empty());
        }
        gate.release.notify_one();
        let failure = upload.await.unwrap_err();
        assert!(failure.code == RemoteFailureCode::RemoteError);
        assert_eq!(failure.detail, "SFTP: first refusal");
        let state = store.lock().await;
        assert_eq!(state.removes.len(), 1);
        assert!(state.removes[0].starts_with("/copies/.item.sepia."));
        assert_eq!(state.files.len(), 1);
        assert_eq!(state.files[final_path], b"previous");
        assert_eq!(UNCONFIRMED.get(), before);
    }

    #[tokio::test]
    async fn sftp_disconnected_open_and_close_report_unconfirmed_without_removing() {
        let before = UNCONFIRMED.get();
        timeout(WATCHDOG, async {
            tokio::join!(
                interrupt_sftp(PendingReply::Refused, Interruption::Disconnect),
                interrupt_sftp(PendingReply::Close, Interruption::Disconnect),
            );
        })
        .await
        .unwrap();
        assert_eq!(UNCONFIRMED.get(), before + 2);
    }

    async fn stalled_rename(plain_rename: bool, after_move: bool, cancel: bool) {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("archive");
        fs::write(&source, b"data").unwrap();
        let gate = Arc::new(RequestPause {
            after_move,
            ..Default::default()
        });
        let mut initial = SftpStore {
            plain_rename,
            pause: Some(gate.clone()),
            ..Default::default()
        };
        let final_path = "/copies/item.sepia";
        initial
            .files
            .insert(final_path.into(), b"previous".to_vec());
        initial
            .files
            .insert("/copies/other.tmp".into(), b"other".to_vec());
        let removed = initial.removed.clone();
        let store: Store = Arc::new(initial.into());
        let connection = connect_memory(store.clone())
            .await
            .unwrap_or_else(|e| panic!("{}", e.detail));
        assert_eq!(connection.posix_rename, !plain_rename);
        let reconnect = connect_memory(store.clone());
        let upload = tokio::spawn(async move {
            let limit = if cancel {
                WATCHDOG
            } else {
                Duration::from_secs(1)
            };
            connection
                .publish_until(
                    "sftp",
                    "item",
                    &source,
                    &Arc::new(AtomicU64::new(0)),
                    Instant::now() + limit,
                    reconnect,
                )
                .await
        });
        gate.entered.notified().await;
        assert!(!upload.is_finished());
        let expected = if after_move {
            b"data".as_slice()
        } else {
            b"previous".as_slice()
        };
        let temporary = {
            let state = store.lock().await;
            assert_eq!(state.files[final_path], expected);
            let temp = state
                .files
                .keys()
                .find(|p| p.starts_with("/copies/.item.sepia."))
                .cloned();
            if !after_move {
                assert_eq!(state.files[temp.as_ref().unwrap()], b"data");
            }
            temp
        };
        if cancel {
            upload.abort();
            assert!(matches!(upload.await, Err(e) if e.is_cancelled()));
            removed.notified().await;
        } else {
            let error = upload.await.unwrap().unwrap_err();
            assert!(error.code == RemoteFailureCode::Timeout);
        }
        // The first session is still blocked. Only a fresh session can remove.
        {
            let state = store.lock().await;
            assert_eq!(state.removes.len(), 1);
            let removed = &state.removes[0];
            assert!(removed.starts_with("/copies/.item.sepia.") && removed.ends_with(".tmp"));
            if let Some(path) = temporary {
                assert_eq!(removed, &path);
            }
            assert!(!state.files.contains_key(removed));
        }
        gate.release.notify_one();
        gate.finished.notified().await;
        let state = store.lock().await;
        assert_eq!(state.files.len(), 2);
        assert_eq!(state.files[final_path], expected);
        assert_eq!(state.files["/copies/other.tmp"], b"other");
    }

    #[tokio::test]
    async fn sftp_timeout_after_close_removes_temp() {
        timeout(WATCHDOG, async {
            tokio::join!(
                stalled_rename(false, false, false),
                stalled_rename(true, false, false)
            );
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn sftp_lost_rename_ack_keeps_final() {
        timeout(WATCHDOG, stalled_rename(false, true, false))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn sftp_cancel_after_close_removes_temp() {
        timeout(WATCHDOG, stalled_rename(false, false, true))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn sftp_retries_use_distinct_names_and_respect_create_collisions() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("missing");
        let store = Store::default();
        let final_path = "/copies/item.sepia";
        store
            .lock()
            .await
            .files
            .insert(final_path.into(), b"previous".to_vec());
        let sent = Arc::new(AtomicU64::new(0));
        for attempt in 0..4 {
            store.lock().await.collide = attempt == 3;
            let connection = connect_memory(store.clone())
                .await
                .unwrap_or_else(|e| panic!("{}", e.detail));
            let result = connection
                .publish_until(
                    "sftp",
                    "item",
                    &source,
                    &sent,
                    Instant::now() + WATCHDOG,
                    connect_memory(store.clone()),
                )
                .await;
            assert!(result.is_err());
        }
        let state = store.lock().await;
        assert_eq!(state.removes.len(), 3);
        assert_eq!(
            state
                .removes
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len(),
            3
        );
        assert_eq!(state.files.len(), 2);
        assert_eq!(state.files[final_path], b"previous");
        assert!(state.files.values().any(|bytes| bytes == b"other"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;

    // No status means truncate as soon as the first PUT headers arrive.
    // A 503 changes the file only after a complete, valid first request.
    async fn s3_failed_upload(first_status: Option<StatusCode>) -> RemoteResult {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("archive");
        let expected = if first_status.is_none() {
            16 * 1024 * 1024
        } else {
            103
        };
        fs::File::create(&path).unwrap().set_len(expected).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let puts = requests.clone();
        let source = path.clone();
        let handler = move |request: axum::extract::Request| {
            let source = source.clone();
            let puts = puts.clone();
            async move {
                let (parts, body) = request.into_parts();
                let length = parts.headers["content-length"]
                    .to_str()
                    .unwrap()
                    .parse::<u64>()
                    .unwrap();
                let first = {
                    let mut requests = puts.lock().unwrap();
                    requests.push(length);
                    requests.len() == 1
                };
                let truncate = || {
                    fs::OpenOptions::new()
                        .write(true)
                        .open(&source)
                        .unwrap()
                        .set_len(23)
                        .unwrap()
                };
                if first && first_status.is_none() {
                    truncate();
                }
                let Ok(bytes) = axum::body::to_bytes(body, expected as usize).await else {
                    return StatusCode::BAD_REQUEST;
                };
                if bytes.len() as u64 != length
                    || parts.headers["x-amz-content-sha256"]
                        != hex::encode(Sha256::digest(&bytes)).as_str()
                {
                    return StatusCode::FORBIDDEN;
                }
                if first && let Some(status) = first_status {
                    if status == StatusCode::SERVICE_UNAVAILABLE {
                        truncate();
                    }
                    return status;
                }
                // A retry signed over the fragment would be accepted.
                StatusCode::OK
            }
        };
        let app = axum::Router::new().route("/{*path}", axum::routing::put(handler));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let keys = KeyStore::testing();
        let input = S3Input {
            endpoint,
            bucket: "copies".into(),
            region: "us-east-1".into(),
            prefix: String::new(),
            access_key: hex::encode(rand::random::<[u8; 16]>()),
            secret_key: hex::encode(rand::random::<[u8; 32]>()),
        };
        let stored = RemoteStored {
            id: "s3".into(),
            name: "S3".into(),
            enabled: true,
            target: validate_s3(&input, None, &keys).unwrap(),
        };
        let sent = Arc::new(AtomicU64::new(0));
        let result = timeout(
            Duration::from_secs(15),
            replicate(
                &stored,
                &keys,
                "item",
                &path,
                expected,
                &sent,
                &crate::traffic::TrafficMeter::new(),
            ),
        )
        .await
        .unwrap();
        server.abort();
        assert_eq!(result.remote, "failed");
        assert_eq!(*requests.lock().unwrap(), [expected]);
        if first_status.is_none() || first_status == Some(StatusCode::SERVICE_UNAVAILABLE) {
            assert_eq!(fs::metadata(&path).unwrap().len(), 23);
            assert!(sent.load(Ordering::Relaxed) < expected);
            assert_eq!(result.code, "local_unavailable");
        }
        result
    }

    #[tokio::test]
    async fn s3_short_read_during_put_is_permanent() {
        assert_eq!(s3_failed_upload(None).await.attempts, 1);
    }

    #[tokio::test]
    async fn s3_retry_refuses_to_send_a_changed_length() {
        let result = s3_failed_upload(Some(StatusCode::SERVICE_UNAVAILABLE)).await;
        assert_eq!(result.attempts, 2);
    }

    #[tokio::test]
    async fn s3_auth_refusals_are_still_permanent() {
        for (status, code) in [
            (StatusCode::UNAUTHORIZED, "auth_failed"),
            (StatusCode::FORBIDDEN, "forbidden"),
        ] {
            let result = s3_failed_upload(Some(status)).await;
            assert_eq!(result.attempts, 1);
            assert_eq!(result.code, code);
        }
    }

    #[tokio::test]
    async fn s3_stream_counts_exact_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("archive");
        let sent = Arc::new(AtomicU64::new(0));
        for size in [
            0,
            1,
            TRANSFER_CHUNK,
            TRANSFER_CHUNK + 1,
            3 * TRANSFER_CHUNK + 7,
        ] {
            let data = vec![42; size];
            fs::write(&path, &data).unwrap();
            sent.store(0, Ordering::Relaxed);
            let (body, failed) = s3_body(&path, size as u64, sent.clone())
                .await
                .unwrap_or_else(|e| panic!("{}", e.detail));
            let received = axum::body::to_bytes(axum::body::Body::new(body), size)
                .await
                .unwrap();
            assert_eq!(received.as_ref(), data.as_slice());
            assert!(!failed.load(Ordering::Acquire));
            assert_eq!(sent.load(Ordering::Relaxed), size as u64);
        }
        assert_eq!(read_limit(Some((1u64 << 32) + 1)), TRANSFER_CHUNK);
        fs::remove_file(&path).unwrap();
        for invalid in [path.as_path(), directory.path()] {
            assert!(matches!(
                s3_body(invalid, 0, sent.clone()).await,
                Err(RemoteFailure {
                    code: RemoteFailureCode::LocalUnavailable,
                    ..
                })
            ));
        }
    }

    #[tokio::test]
    async fn s3_stream_rejects_short_reads_and_stops_at_the_declared_length() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("archive");
        for (initial, changed) in [("data", "da"), ("da", "data")] {
            fs::write(&path, initial).unwrap();
            let sent = Arc::new(AtomicU64::new(0));
            let (body, failed) = s3_body(&path, initial.len() as u64, sent.clone())
                .await
                .unwrap_or_else(|e| panic!("{}", e.detail));
            fs::write(&path, changed).unwrap();
            let received = axum::body::to_bytes(axum::body::Body::new(body), 4).await;
            assert_eq!(
                failed.load(Ordering::Acquire),
                changed.len() < initial.len()
            );
            if changed.len() < initial.len() {
                assert!(received.is_err());
            } else {
                assert_eq!(received.unwrap().as_ref(), initial.as_bytes());
            }
            assert_eq!(sent.load(Ordering::Relaxed), 2);
        }
    }

    fn legacy_file() -> serde_json::Value {
        serde_json::json!({
            "endpoint": "https://objects.example.com", "bucket": "sepia", "region": "us-east-1",
            "access_key": "backup-key", "prefix": "backups",
            "secret_nonce": "bm9uY2U=", "secret_ciphertext": "Y2lwaGVy"
        })
    }

    #[test]
    fn a_legacy_flat_s3_file_reads_as_one_enabled_destination() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(remote_path(directory.path()), legacy_file().to_string()).unwrap();
        let stored = load_remotes(directory.path());
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].id, "legacy-s3");
        assert!(stored[0].enabled);
        match &stored[0].target {
            RemoteTarget::S3(s3) => {
                assert_eq!(s3.bucket, "sepia");
                assert_eq!(s3.access_key, "backup-key");
                assert_eq!(s3.secret_ciphertext, "Y2lwaGVy");
            }
            _ => panic!("the legacy file must read as an S3 destination"),
        }
        // Any change rewrites the whole list in the version 2 layout.
        delete_remote(directory.path(), "legacy-s3").unwrap();
        let file: RemoteFile =
            serde_json::from_slice(&fs::read(remote_path(directory.path())).unwrap()).unwrap();
        assert_eq!(file.version, 2);
        assert!(file.destinations.is_empty());
    }

    #[test]
    fn the_version_2_list_keeps_order_and_damaged_content_reads_as_empty() {
        let directory = tempfile::tempdir().unwrap();
        let s3 = RemoteStored {
            id: "aaaa".into(),
            name: "S3".into(),
            enabled: true,
            target: RemoteTarget::S3(S3Stored {
                endpoint: "https://objects.example.com".into(),
                bucket: "sepia".into(),
                region: "us-east-1".into(),
                access_key: "k".into(),
                prefix: String::new(),
                secret_nonce: "n".into(),
                secret_ciphertext: "c".into(),
            }),
        };
        let local = RemoteStored {
            id: "bbbb".into(),
            name: "NAS".into(),
            enabled: false,
            target: RemoteTarget::Local(LocalStored {
                directory: "/mnt/nas/sepia".into(),
            }),
        };
        write_remotes(
            directory.path(),
            &RemoteFile {
                version: 2,
                destinations: vec![s3, local],
            },
        )
        .unwrap();
        let stored = load_remotes(directory.path());
        assert_eq!(
            stored.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            ["aaaa", "bbbb"]
        );
        let status = remote_status(directory.path());
        assert!(matches!(
            &status[1].target,
            RemoteStatusTarget::Local { directory } if directory == "/mnt/nas/sepia"
        ));
        assert!(!status[1].enabled);

        for damaged in [
            b"{not json".as_slice(),
            b"[]".as_slice(),
            br#"{"version":2,"destinations":[{"id":"x"}]}"#.as_slice(),
            br#"{"version":3,"destinations":[]}"#.as_slice(),
        ] {
            fs::write(remote_path(directory.path()), damaged).unwrap();
            assert!(
                load_remotes(directory.path()).is_empty(),
                "{:?} must read as no destination",
                String::from_utf8_lossy(damaged)
            );
        }
        let mut oversized = Vec::new();
        for _ in 0..(REMOTE_FILE_LIMIT / 64 + 1) {
            oversized.extend_from_slice(&[b' '; 64]);
        }
        fs::write(remote_path(directory.path()), oversized).unwrap();
        assert!(load_remotes(directory.path()).is_empty());
    }

    #[test]
    fn creating_a_remote_preserves_damaged_settings_and_initializes_a_missing_file() {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;

        let directory = tempfile::tempdir().unwrap();
        let copies = tempfile::tempdir().unwrap();
        let input = RemoteInput {
            name: "Local copy".into(),
            enabled: true,
            target: RemoteTargetInput::Local(LocalInput {
                directory: copies.path().to_string_lossy().into_owned(),
            }),
        };
        let keys = KeyStore::testing();
        let path = remote_path(directory.path());
        let damaged = br#"{"version":2,"destinations":["#;
        fs::write(&path, damaged).unwrap();
        assert!(matches!(
            create_remote(directory.path(), &keys, &input),
            Err(RemoteSaveError::Storage(_))
        ));
        assert_eq!(fs::read(&path).unwrap(), damaged);

        fs::remove_file(&path).unwrap();
        let id = create_remote(directory.path(), &keys, &input).unwrap();
        let stored = load_remotes(directory.path());
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].id, id);

        let mut damaged = fs::read(&path).unwrap();
        assert_eq!(damaged.pop(), Some(b'}'));
        damaged.extend_from_slice(b",\"note\":\"\xff\"}");
        fs::write(&path, &damaged).unwrap();
        #[cfg(unix)]
        let inode = fs::metadata(&path).unwrap().ino();

        assert!(matches!(
            set_remote_enabled(directory.path(), &id, false),
            Err(RemoteSaveError::Storage(_))
        ));
        #[cfg(unix)]
        assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
        assert_eq!(fs::read(&path).unwrap(), damaged);
    }

    #[test]
    fn hosts_accept_names_and_bracketed_ipv6_but_no_path_or_userinfo() {
        assert_eq!(
            validate_host(" nas.example.com ").unwrap(),
            "nas.example.com"
        );
        assert_eq!(validate_host("[::1]").unwrap(), "::1");
        assert_eq!(validate_host("192.0.2.10").unwrap(), "192.0.2.10");
        for bad in [
            "",
            "  ",
            "a b",
            "host/path",
            "user@host",
            "host#x",
            "host?y",
            "host\\x",
        ] {
            assert!(validate_host(bad).is_err(), "{bad:?} must be refused");
        }
        let long = "a".repeat(254);
        assert!(validate_host(&long).is_err());
    }

    #[test]
    fn failure_codes_serialize_in_snake_case() {
        for (code, name) in [
            (RemoteFailureCode::AuthFailed, "auth_failed"),
            (RemoteFailureCode::Forbidden, "forbidden"),
            (RemoteFailureCode::NotFound, "not_found"),
            (RemoteFailureCode::HttpStatus, "http_status"),
            (RemoteFailureCode::HostKeyMismatch, "host_key_mismatch"),
            (RemoteFailureCode::Unreachable, "unreachable"),
            (RemoteFailureCode::Timeout, "timeout"),
            (
                RemoteFailure::new(RemoteFailureCode::RemoteError, "x").code,
                "remote_error",
            ),
            (RemoteFailureCode::LocalUnavailable, "local_unavailable"),
        ] {
            assert_eq!(code_name(code), name);
        }
        // Only a failure the next attempt could overcome is retried.
        for code in [
            RemoteFailureCode::AuthFailed,
            RemoteFailureCode::Forbidden,
            RemoteFailureCode::NotFound,
            RemoteFailureCode::HostKeyMismatch,
            RemoteFailureCode::LocalUnavailable,
        ] {
            assert!(!code.retryable());
        }
        for code in [
            RemoteFailureCode::Unreachable,
            RemoteFailureCode::Timeout,
            RemoteFailureCode::HttpStatus,
            RemoteFailureCode::RemoteError,
        ] {
            assert!(code.retryable());
        }
    }

    #[test]
    fn paths_refuse_traversal_and_empty_segments() {
        assert_eq!(validate_sftp_path("/srv/backups/").unwrap(), "/srv/backups");
        assert_eq!(validate_sftp_path("srv/backups").unwrap(), "srv/backups");
        assert_eq!(
            validate_sftp_path("/").unwrap_err().message,
            "SFTP directory is invalid"
        );
        // Trailing separators are dropped, so they are not an empty segment.
        assert_eq!(validate_sftp_path("/a/").unwrap(), "/a");
        assert_eq!(validate_sftp_path("/a//").unwrap(), "/a");
        for bad in [
            "",
            " ",
            ".",
            "..",
            "/srv/../etc",
            "/srv/./x",
            "a//b",
            "/a//b",
        ] {
            assert!(validate_sftp_path(bad).is_err(), "{bad:?} must be refused");
        }
    }
}
