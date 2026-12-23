//! Encrypted, authenticated gateway backup archives and SQLite snapshot helpers.
use aes_gcm::{
    Aes256Gcm, Nonce,
    aead::{Aead, KeyInit, Payload},
};
use argon2::{Algorithm, Argon2, Params, Version};
use chrono::Datelike;
use hmac::{Hmac, Mac};
use rand::RngCore;
use sha2::{Digest, Sha256};
use sqlx::{
    Connection,
    sqlite::{SqliteConnectOptions, SqliteConnection},
};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};
use zeroize::Zeroizing;

/// Archive format 2: the header also carries the gateway's backup settings.
const MAGIC: &[u8; 8] = b"SEPIABK2";
/// Format 1 archives, written before backup settings travelled inside them.
const LEGACY_MAGIC: &[u8; 8] = b"SEPIABK1";
/// Identifies the chunk framing in every chunk's AAD. Format 2 kept it, so a
/// format 1 reader rejects a format 2 archive at the header, never mid-stream.
const CHUNK_MAGIC: &[u8; 8] = b"SEPIABK1";
/// Upper bound for the encrypted settings block.
const SETTINGS_LIMIT: usize = 64 * 1024;
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 12;
const KEY_LEN: usize = 32;
const TAG_LEN: usize = 16;
const CHUNK_LEN: usize = 1024 * 1024;

/// The gateway's backup settings as they travel inside an archive. Each entry
/// is the verbatim content of the data-directory file it restores to.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct ArchiveSettings {
    /// `backup-recovery-key.json`: salt and the phrase-derived wrap key,
    /// sealed under the archive's master key.
    pub recovery: Option<Vec<u8>>,
    /// `backup-config.json`: schedule, retention and size cap.
    pub config: Option<Vec<u8>>,
    /// `backup-remote.json`: S3 destination, its secret sealed under the
    /// master key.
    pub remote: Option<Vec<u8>>,
}
#[derive(Clone, PartialEq, Eq)]
pub struct ArchiveMetadata {
    pub bytes: u64,
    pub sha256: String,
    master_key: [u8; KEY_LEN],
    /// `None` for a format 1 archive.
    pub settings: Option<ArchiveSettings>,
}
impl ArchiveMetadata {
    /// The master key the archive carries, for installing it on restore.
    pub fn master_key(&self) -> [u8; KEY_LEN] {
        self.master_key
    }
}
// Never prints the key: metadata can reach logs.
impl std::fmt::Debug for ArchiveMetadata {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ArchiveMetadata")
            .field("bytes", &self.bytes)
            .field("sha256", &self.sha256)
            .field("master_key", &"<redacted>")
            .field(
                "settings",
                &self.settings.as_ref().map(|settings| {
                    (
                        settings.recovery.as_ref().map(Vec::len),
                        settings.config.as_ref().map(Vec::len),
                        settings.remote.as_ref().map(Vec::len),
                    )
                }),
            )
            .finish()
    }
}
#[derive(serde::Serialize, serde::Deserialize, Clone)]
pub struct BackupConfig {
    pub enabled: bool,
    pub daily_time: String,
    pub include_bodies: bool,
    pub keep_daily: usize,
    pub keep_weekly: usize,
    pub keep_monthly: usize,
    pub max_bytes: u64,
}
impl Default for BackupConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            daily_time: "02:00".into(),
            include_bodies: true,
            keep_daily: 7,
            keep_weekly: 4,
            keep_monthly: 12,
            max_bytes: 10 * 1024 * 1024 * 1024,
        }
    }
}
#[derive(serde::Serialize, serde::Deserialize, Clone)]
#[serde(default)]
pub struct BackupRecord {
    pub id: String,
    pub created_at: String,
    pub bytes: u64,
    pub sha256: String,
    pub include_bodies: bool,
    pub verified: bool,
    pub remote: String,
    pub remote_attempts: u8,
    pub error: String,
}
impl Default for BackupRecord {
    fn default() -> Self {
        Self {
            id: String::new(),
            created_at: String::new(),
            bytes: 0,
            sha256: String::new(),
            include_bodies: false,
            verified: false,
            remote: "not_configured".into(),
            remote_attempts: 0,
            error: String::new(),
        }
    }
}
#[derive(serde::Deserialize)]
pub struct RemoteInput {
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    pub access_key: String,
    pub secret_key: String,
    pub prefix: String,
}
#[derive(serde::Serialize, serde::Deserialize)]
struct RemoteStored {
    endpoint: String,
    bucket: String,
    region: String,
    access_key: String,
    prefix: String,
    secret_nonce: String,
    secret_ciphertext: String,
}
#[derive(Debug, serde::Serialize)]
pub struct RemoteStatus {
    pub configured: bool,
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    pub prefix: String,
}
#[derive(Debug, serde::Serialize, Default, serde::Deserialize)]
#[serde(default)]
pub struct ScheduleStatus {
    pub last_success_date: String,
    pub last_attempt_date: String,
    pub attempts: u8,
    pub last_error: String,
}

struct Cleanup(Option<PathBuf>);
impl Cleanup {
    fn disarm(&mut self) {
        self.0 = None;
    }
}
impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(path);
        }
    }
}
fn staging_path(path: &Path) -> Result<(PathBuf, Cleanup), String> {
    let parent = path.parent().ok_or("backup parent unavailable")?;
    fs::create_dir_all(parent).map_err(|_| "backup directory unavailable")?;
    let name = path
        .file_name()
        .ok_or("backup filename invalid")?
        .to_string_lossy();
    for _ in 0..16 {
        let mut random = [0; 16];
        rand::rng().fill_bytes(&mut random);
        let candidate = parent.join(format!(".{name}.{}.tmp", hex::encode(random)));
        if !candidate.exists() {
            return Ok((candidate.clone(), Cleanup(Some(candidate))));
        }
    }
    Err("backup staging filename unavailable".into())
}

/// Runs archive work off the async workers. Encryption, decryption, hashing
/// and the recovery-phrase derivation are synchronous and read or write the
/// whole archive; on a worker thread they would stall inference and streams
/// for as long as a multi-gigabyte archive takes.
pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    match tokio::task::spawn_blocking(work).await {
        Ok(result) => result,
        Err(error) => Err(format!("archive task did not finish: {error}")),
    }
}

/// Decrypts an archive on a blocking thread; see [`blocking`].
pub(crate) async fn decrypt_on_worker(
    archive: &Path,
    destination: &Path,
    recovery_password: &str,
) -> Result<ArchiveMetadata, String> {
    let (archive, destination) = (archive.to_path_buf(), destination.to_path_buf());
    let phrase = recovery_password.to_string();
    blocking(move || decrypt_archive(&archive, &destination, &phrase)).await
}

/// SHA-256 of a whole file, for the signed payload hash of an upload.
fn file_sha256(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(|_| "backup file unavailable")?;
    let mut hash = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let n = file
            .read(&mut buffer)
            .map_err(|_| "backup checksum failed")?;
        if n == 0 {
            return Ok(hex::encode(hash.finalize()));
        }
        hash.update(&buffer[..n]);
    }
}

fn private_create(path: &Path) -> Result<File, String> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(path)
        .map_err(|_| "private backup file could not be created".into())
}
fn kdf(password: &str, salt: &[u8; SALT_LEN]) -> Result<Zeroizing<[u8; KEY_LEN]>, String> {
    if password.trim().is_empty() || password.len() > 4096 {
        return Err("recovery password is invalid".into());
    }
    let params =
        Params::new(19 * 1024, 2, 1, Some(KEY_LEN)).map_err(|_| "backup KDF parameters invalid")?;
    let mut key = Zeroizing::new([0; KEY_LEN]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(password.as_bytes(), salt, &mut *key)
        .map_err(|_| "backup key derivation failed")?;
    Ok(key)
}
fn cipher(key: &[u8; KEY_LEN]) -> Aes256Gcm {
    Aes256Gcm::new_from_slice(key).expect("AES-256 key")
}
fn random_nonce() -> [u8; NONCE_LEN] {
    let mut nonce = [0; NONCE_LEN];
    rand::rng().fill_bytes(&mut nonce);
    nonce
}

/// Encrypts a snapshot without the gateway's backup settings; used where no
/// data directory is involved.
pub fn encrypt_archive(
    source: &Path,
    destination: &Path,
    password: &str,
    master_key: &[u8; KEY_LEN],
) -> Result<ArchiveMetadata, String> {
    let mut salt = [0; SALT_LEN];
    rand::rng().fill_bytes(&mut salt);
    let wrap_key = kdf(password, &salt)?;
    encrypt_with_key(
        source,
        destination,
        &wrap_key,
        &salt,
        master_key,
        &ArchiveSettings::default(),
    )
}
fn encrypt_with_key(
    source: &Path,
    destination: &Path,
    wrap_key: &[u8; KEY_LEN],
    salt: &[u8; SALT_LEN],
    master_key: &[u8; KEY_LEN],
    settings: &ArchiveSettings,
) -> Result<ArchiveMetadata, String> {
    if destination.exists() {
        return Err("backup destination already exists".into());
    }
    let (staging, mut cleanup) = staging_path(destination)?;
    let mut input = File::open(source).map_err(|_| "snapshot unavailable")?;
    let mut output = private_create(&staging)?;
    let mut data_key = Zeroizing::new([0; KEY_LEN]);
    rand::rng().fill_bytes(&mut *data_key);
    let data_nonce = random_nonce();
    let wrapped = cipher(wrap_key)
        .encrypt(
            Nonce::from_slice(&data_nonce),
            Payload {
                msg: &*data_key,
                aad: b"sepia-backup-data-v1",
            },
        )
        .map_err(|_| "backup data key wrap failed")?;
    let master_nonce = random_nonce();
    let wrapped_master = cipher(&data_key)
        .encrypt(
            Nonce::from_slice(&master_nonce),
            Payload {
                msg: master_key,
                aad: b"sepia-backup-master-v1",
            },
        )
        .map_err(|_| "backup master key wrap failed")?;
    use base64::Engine;
    let settings_json = serde_json::to_vec(&serde_json::json!({
        "recovery": settings.recovery.as_ref().map(|bytes| base64::engine::general_purpose::STANDARD.encode(bytes)),
        "config": settings.config.as_ref().map(|bytes| base64::engine::general_purpose::STANDARD.encode(bytes)),
        "remote": settings.remote.as_ref().map(|bytes| base64::engine::general_purpose::STANDARD.encode(bytes)),
    }))
    .map_err(|_| "backup settings encoding failed")?;
    if settings_json.len() > SETTINGS_LIMIT {
        return Err("backup settings too large".into());
    }
    let settings_nonce = random_nonce();
    let sealed = cipher(&data_key)
        .encrypt(
            Nonce::from_slice(&settings_nonce),
            Payload {
                msg: &settings_json,
                aad: b"sepia-backup-settings-v1",
            },
        )
        .map_err(|_| "backup settings wrap failed")?;
    output
        .write_all(MAGIC)
        .and_then(|_| output.write_all(salt))
        .and_then(|_| output.write_all(&data_nonce))
        .and_then(|_| output.write_all(&wrapped))
        .and_then(|_| output.write_all(&master_nonce))
        .and_then(|_| output.write_all(&wrapped_master))
        .and_then(|_| output.write_all(&settings_nonce))
        .and_then(|_| output.write_all(&(sealed.len() as u32).to_be_bytes()))
        .and_then(|_| output.write_all(&sealed))
        .map_err(|_| "backup header write failed")?;
    let mut digest = Sha256::new();
    let mut size = 0u64;
    let mut seq = 0u32;
    let mut buffer = vec![0; CHUNK_LEN];
    loop {
        let n = input
            .read(&mut buffer)
            .map_err(|_| "snapshot read failed")?;
        if n == 0 {
            break;
        }
        if seq == u32::MAX {
            return Err("too many backup chunks".into());
        }
        let iv = random_nonce();
        let mut aad = [0; 12];
        aad[..8].copy_from_slice(CHUNK_MAGIC);
        aad[8..].copy_from_slice(&seq.to_be_bytes());
        let encrypted = cipher(&data_key)
            .encrypt(
                Nonce::from_slice(&iv),
                Payload {
                    msg: &buffer[..n],
                    aad: &aad,
                },
            )
            .map_err(|_| "backup chunk encryption failed")?;
        output
            .write_all(&(n as u32).to_be_bytes())
            .and_then(|_| output.write_all(&seq.to_be_bytes()))
            .and_then(|_| output.write_all(&iv))
            .and_then(|_| output.write_all(&encrypted))
            .map_err(|_| "backup chunk write failed")?;
        digest.update(&buffer[..n]);
        size += n as u64;
        seq += 1
    }
    let hash = digest.clone().finalize();
    let mut aad = Vec::new();
    aad.extend_from_slice(CHUNK_MAGIC);
    aad.extend_from_slice(&seq.to_be_bytes());
    aad.extend_from_slice(&size.to_be_bytes());
    aad.extend_from_slice(&hash);
    let iv = random_nonce();
    let tag = cipher(&data_key)
        .encrypt(
            Nonce::from_slice(&iv),
            Payload {
                msg: &[],
                aad: &aad,
            },
        )
        .map_err(|_| "backup footer failed")?;
    output
        .write_all(&0u32.to_be_bytes())
        .and_then(|_| output.write_all(&seq.to_be_bytes()))
        .and_then(|_| output.write_all(&iv))
        .and_then(|_| output.write_all(&tag))
        .and_then(|_| output.sync_all())
        .map_err(|_| "backup final write failed")?;
    drop(output);
    let verify = staging.with_extension("verify");
    let metadata = decrypt_inner(&staging, &verify, wrap_key)?;
    let _ = fs::remove_file(verify);
    if metadata.bytes != size
        || metadata.sha256 != hex::encode(hash)
        || metadata.master_key != *master_key
    {
        return Err("backup verification failed".into());
    }
    fs::rename(&staging, destination).map_err(|_| "backup publish failed")?;
    cleanup.disarm();
    Ok(metadata)
}
pub fn decrypt_archive(
    archive: &Path,
    destination: &Path,
    password: &str,
) -> Result<ArchiveMetadata, String> {
    let mut file = File::open(archive).map_err(|_| "backup archive unavailable")?;
    let mut magic = [0; 8];
    let mut salt = [0; SALT_LEN];
    file.read_exact(&mut magic)
        .and_then(|_| file.read_exact(&mut salt))
        .map_err(|_| "backup header truncated")?;
    if &magic != MAGIC && &magic != LEGACY_MAGIC {
        return Err("backup format unsupported".into());
    }
    let key = kdf(password, &salt)?;
    decrypt_inner(archive, destination, &key)
}
fn decrypt_inner(
    archive: &Path,
    destination: &Path,
    wrap_key: &[u8; KEY_LEN],
) -> Result<ArchiveMetadata, String> {
    if destination.exists() {
        return Err("restore destination already exists".into());
    }
    let (staging, mut cleanup) = staging_path(destination)?;
    let mut input = File::open(archive).map_err(|_| "backup unavailable")?;
    let mut magic = [0; 8];
    input
        .read_exact(&mut magic)
        .map_err(|_| "backup truncated")?;
    if &magic != MAGIC && &magic != LEGACY_MAGIC {
        return Err("backup format unsupported".into());
    }
    let mut salt = [0; SALT_LEN];
    let mut data_nonce = [0; NONCE_LEN];
    let mut wrapped = [0; KEY_LEN + TAG_LEN];
    let mut master_nonce = [0; NONCE_LEN];
    let mut wrapped_master = [0; KEY_LEN + TAG_LEN];
    input
        .read_exact(&mut salt)
        .and_then(|_| input.read_exact(&mut data_nonce))
        .and_then(|_| input.read_exact(&mut wrapped))
        .and_then(|_| input.read_exact(&mut master_nonce))
        .and_then(|_| input.read_exact(&mut wrapped_master))
        .map_err(|_| "backup header truncated")?;
    let mut settings_nonce = [0; NONCE_LEN];
    let mut settings_len = [0; 4];
    if &magic == MAGIC {
        input
            .read_exact(&mut settings_nonce)
            .and_then(|_| input.read_exact(&mut settings_len))
            .map_err(|_| "backup header truncated")?;
    }
    let settings_length = u32::from_be_bytes(settings_len) as usize;
    if settings_length > SETTINGS_LIMIT + TAG_LEN {
        return Err("backup settings block invalid".into());
    }
    let data_bytes = cipher(wrap_key)
        .decrypt(
            Nonce::from_slice(&data_nonce),
            Payload {
                msg: &wrapped,
                aad: b"sepia-backup-data-v1",
            },
        )
        .map_err(|_| "wrong recovery password or backup authentication failed")?;
    let data_key: [u8; KEY_LEN] = data_bytes.try_into().map_err(|_| "backup key invalid")?;
    let master_bytes = cipher(&data_key)
        .decrypt(
            Nonce::from_slice(&master_nonce),
            Payload {
                msg: &wrapped_master,
                aad: b"sepia-backup-master-v1",
            },
        )
        .map_err(|_| "backup master key authentication failed")?;
    let master_key: [u8; KEY_LEN] = master_bytes
        .try_into()
        .map_err(|_| "backup master key invalid")?;
    let mut settings = None;
    if &magic == MAGIC {
        let mut sealed = vec![0; settings_length];
        input
            .read_exact(&mut sealed)
            .map_err(|_| "backup header truncated")?;
        let plain = cipher(&data_key)
            .decrypt(
                Nonce::from_slice(&settings_nonce),
                Payload {
                    msg: &sealed,
                    aad: b"sepia-backup-settings-v1",
                },
            )
            .map_err(|_| "backup settings authentication failed")?;
        settings = Some(parse_settings(&plain)?);
    }
    let mut output = private_create(&staging)?;
    let mut digest = Sha256::new();
    let mut size = 0u64;
    let mut expected = 0u32;
    loop {
        let mut nbuf = [0; 4];
        let mut sbuf = [0; 4];
        let mut iv = [0; NONCE_LEN];
        input
            .read_exact(&mut nbuf)
            .and_then(|_| input.read_exact(&mut sbuf))
            .and_then(|_| input.read_exact(&mut iv))
            .map_err(|_| "backup truncated")?;
        let n = u32::from_be_bytes(nbuf) as usize;
        let seq = u32::from_be_bytes(sbuf);
        if seq != expected {
            return Err("backup chunk sequence invalid".into());
        }
        if n == 0 {
            let mut tag = [0; TAG_LEN];
            input
                .read_exact(&mut tag)
                .map_err(|_| "backup footer truncated")?;
            let mut aad = Vec::new();
            aad.extend_from_slice(CHUNK_MAGIC);
            aad.extend_from_slice(&seq.to_be_bytes());
            aad.extend_from_slice(&size.to_be_bytes());
            aad.extend_from_slice(&digest.clone().finalize());
            let plain = cipher(&data_key)
                .decrypt(
                    Nonce::from_slice(&iv),
                    Payload {
                        msg: &tag,
                        aad: &aad,
                    },
                )
                .map_err(|_| "backup footer authentication failed")?;
            if !plain.is_empty() {
                return Err("backup footer invalid".into());
            }
            let mut extra = [0; 1];
            if input.read(&mut extra).map_err(|_| "backup read failed")? != 0 {
                return Err("backup trailing data".into());
            }
            break;
        }
        if n > CHUNK_LEN || seq == u32::MAX {
            return Err("backup chunk size invalid".into());
        }
        let mut encrypted = vec![0; n + TAG_LEN];
        input
            .read_exact(&mut encrypted)
            .map_err(|_| "backup chunk truncated")?;
        let mut aad = [0; 12];
        aad[..8].copy_from_slice(CHUNK_MAGIC);
        aad[8..].copy_from_slice(&seq.to_be_bytes());
        let plain = cipher(&data_key)
            .decrypt(
                Nonce::from_slice(&iv),
                Payload {
                    msg: &encrypted,
                    aad: &aad,
                },
            )
            .map_err(|_| "backup chunk authentication failed")?;
        if plain.len() != n {
            return Err("backup chunk length invalid".into());
        }
        output
            .write_all(&plain)
            .map_err(|_| "restore staging write failed")?;
        digest.update(&plain);
        size += n as u64;
        expected += 1
    }
    output
        .sync_all()
        .map_err(|_| "restore staging flush failed")?;
    drop(output);
    if destination.exists() {
        return Err("restore destination already exists".into());
    }
    fs::rename(&staging, destination).map_err(|_| "restore publish failed")?;
    cleanup.disarm();
    Ok(ArchiveMetadata {
        bytes: size,
        sha256: hex::encode(digest.finalize()),
        master_key,
        settings,
    })
}

/// Decodes the settings block of a format 2 archive. Only the three known
/// files are accepted, each bounded, so a crafted archive cannot plant an
/// arbitrary file in the data directory.
fn parse_settings(plain: &[u8]) -> Result<ArchiveSettings, String> {
    use base64::Engine;
    let value: serde_json::Value =
        serde_json::from_slice(plain).map_err(|_| "backup settings invalid")?;
    let decode = |key: &str| -> Result<Option<Vec<u8>>, String> {
        match value.get(key) {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(serde_json::Value::String(encoded)) => {
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(encoded)
                    .map_err(|_| "backup settings invalid")?;
                if bytes.len() > SETTINGS_LIMIT {
                    return Err("backup settings invalid".into());
                }
                Ok(Some(bytes))
            }
            Some(_) => Err("backup settings invalid".into()),
        }
    };
    Ok(ArchiveSettings {
        recovery: decode("recovery")?,
        config: decode("config")?,
        remote: decode("remote")?,
    })
}

/// Puts the backup's own backup settings in place after its data was restored.
/// An archive without a setting leaves the gateway's current one untouched.
pub fn apply_restore_settings(directory: &Path, settings: &ArchiveSettings) -> Result<(), String> {
    for (path, contents) in [
        (recovery_path(directory), settings.recovery.as_ref()),
        (config_path(directory), settings.config.as_ref()),
        (remote_path(directory), settings.remote.as_ref()),
    ] {
        if let Some(contents) = contents {
            crate::db_settings::write_private_file(&path, contents)?;
        }
    }
    Ok(())
}

/// The backup's master key, staged while a restore runs.
///
/// It is written before the database commit and removed once startup has
/// decided with the database marker whether it is the key in use: installed
/// because the restore committed, or discarded because it never did. Reading
/// it never removes it — a start that cannot reach the database must find
/// it again on the next one.
fn staged_key_path(directory: &Path) -> PathBuf {
    directory.join("restore-staged-master-key")
}
pub fn stage_master_key(directory: &Path, master: [u8; KEY_LEN]) -> Result<(), String> {
    use base64::Engine;
    crate::db_settings::write_private_file(
        &staged_key_path(directory),
        base64::engine::general_purpose::STANDARD
            .encode(master)
            .as_bytes(),
    )
}
pub fn read_staged_master_key(directory: &Path) -> Result<Option<[u8; KEY_LEN]>, String> {
    use base64::Engine;
    let path = staged_key_path(directory);
    let encoded = match fs::read_to_string(&path) {
        Ok(encoded) => encoded,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("staged master key is unreadable".into()),
    };
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .map_err(|_| "staged master key is invalid".to_string())?;
    decoded
        .try_into()
        .map(Some)
        .map_err(|_| "staged master key has the wrong length".to_string())
}
pub fn clear_staged_master_key(directory: &Path) -> Result<(), String> {
    match fs::remove_file(staged_key_path(directory)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err("staged master key could not be removed".into()),
    }
}

/// Work files an interrupted process left in the backup directory: decrypted
/// snapshots and verification copies, an unfinished archive, an abandoned
/// upload. None of them is ever resumed after a restart, and the decrypted
/// ones hold the whole database, so a start removes them.
pub fn remove_interrupted_work(directory: &Path) {
    let Ok(entries) = fs::read_dir(directory.join("backups")) else {
        return;
    };
    for entry in entries.flatten() {
        let temporary = entry.file_name().to_str().is_some_and(|name| {
            name.starts_with('.')
                && [
                    ".tmp",
                    ".part",
                    ".restore.db",
                    ".restore-check.db",
                    ".verify.db",
                    ".import-check.db",
                ]
                .iter()
                .any(|suffix| name.ends_with(suffix))
        });
        if temporary {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Registers an archive uploaded from another gateway as a local backup.
///
/// The file is moved into place under a fresh id and decrypted once with the
/// supplied phrase, so an unreadable or foreign archive is rejected before it
/// appears in the list.
pub async fn import_archive(
    directory: &Path,
    upload: &Path,
    recovery_password: &str,
) -> Result<BackupRecord, String> {
    let mut file = File::open(upload).map_err(|_| "uploaded backup unavailable")?;
    let mut magic = [0; 8];
    file.read_exact(&mut magic)
        .map_err(|_| "uploaded backup is too small to be a backup")?;
    if &magic != MAGIC && &magic != LEGACY_MAGIC {
        return Err("the file is not a Sepia backup".into());
    }
    let dir = directory.join("backups");
    fs::create_dir_all(&dir).map_err(|_| "backup directory unavailable")?;
    let id = format!(
        "{}-{}",
        chrono::Utc::now().format("%Y%m%dT%H%M%SZ"),
        hex::encode(rand::random::<[u8; 6]>())
    );
    let archive = dir.join(format!("{id}.sepia"));
    fs::rename(upload, &archive).map_err(|_| "uploaded backup could not be stored")?;
    let check = dir.join(format!(".{id}.import-check.db"));
    let guard = Cleanup(Some(check.clone()));
    let outcome = decrypt_on_worker(&archive, &check, recovery_password)
        .await
        .map(|_| ());
    drop(guard);
    if let Err(message) = outcome {
        let _ = fs::remove_file(&archive);
        return Err(message);
    }
    let record = BackupRecord {
        id: id.clone(),
        created_at: chrono::Utc::now().to_rfc3339(),
        bytes: fs::metadata(&archive)
            .map_err(|_| "backup archive unavailable")?
            .len(),
        sha256: String::new(),
        include_bodies: true,
        verified: true,
        remote: "not_configured".into(),
        remote_attempts: 0,
        error: String::new(),
    };
    write_record(directory, &record)?;
    Ok(record)
}

fn recovery_path(directory: &Path) -> PathBuf {
    directory.join("backup-recovery-key.json")
}
pub fn recovery_configured(directory: &Path) -> bool {
    recovery_path(directory).is_file()
}
fn remote_path(directory: &Path) -> PathBuf {
    directory.join("backup-remote.json")
}
pub fn remote_status(directory: &Path) -> RemoteStatus {
    let stored = load_remote(directory);
    match stored {
        Some(r) => RemoteStatus {
            configured: true,
            endpoint: r.endpoint,
            bucket: r.bucket,
            region: r.region,
            prefix: r.prefix,
        },
        None => RemoteStatus {
            configured: false,
            endpoint: String::new(),
            bucket: String::new(),
            region: String::new(),
            prefix: String::new(),
        },
    }
}
fn load_remote(directory: &Path) -> Option<RemoteStored> {
    let bytes = fs::read(remote_path(directory)).ok()?;
    if bytes.len() > 8192 {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}
pub fn save_remote(
    directory: &Path,
    keys: &crate::KeyStore,
    input: &RemoteInput,
) -> Result<(), String> {
    let url = url::Url::parse(&input.endpoint).map_err(|_| "S3 endpoint URL invalid")?;
    if !matches!(url.scheme(), "https" | "http")
        || url.host_str().is_none()
        || url.username() != ""
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || (!url.path().is_empty() && url.path() != "/")
    {
        return Err(
            "S3 endpoint must be a plain HTTP(S) origin without credentials or path".into(),
        );
    }
    if url.scheme() != "https"
        && !url
            .host_str()
            .is_some_and(|host| host == "localhost" || host == "127.0.0.1" || host == "::1")
    {
        return Err("S3 endpoint must use HTTPS except for loopback testing".into());
    }
    // The console never echoes either credential, so a blank one keeps the
    // stored value; a first destination needs both.
    let stored = load_remote(directory);
    let missing = |value: &str| value.is_empty() && stored.is_none();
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
        return Err("S3 backup destination fields are invalid".into());
    }
    let access_key = match (&stored, input.access_key.as_str()) {
        (Some(stored), "") => stored.access_key.clone(),
        (_, value) => value.to_string(),
    };
    let (secret_nonce, secret_ciphertext) = match (&stored, input.secret_key.as_str()) {
        (Some(stored), "") => (
            stored.secret_nonce.clone(),
            stored.secret_ciphertext.clone(),
        ),
        (_, secret) => keys.encrypt(secret)?,
    };
    let value = RemoteStored {
        endpoint: input.endpoint.trim_end_matches('/').into(),
        bucket: input.bucket.clone(),
        region: input.region.clone(),
        access_key,
        prefix: input.prefix.trim_matches('/').to_owned(),
        secret_nonce,
        secret_ciphertext,
    };
    crate::db_settings::write_private_file(
        &remote_path(directory),
        &serde_json::to_vec(&value).map_err(|_| "S3 config encoding failed")?,
    )
}
pub fn clear_remote(directory: &Path) -> Result<(), String> {
    match fs::remove_file(remote_path(directory)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err("S3 config could not be removed".into()),
    }
}
pub fn configure_recovery(
    directory: &Path,
    keys: &crate::KeyStore,
    password: &str,
) -> Result<(), String> {
    let mut salt = [0; SALT_LEN];
    rand::rng().fill_bytes(&mut salt);
    let key = kdf(password, &salt)?;
    let wrapped = keys.encrypt(&hex::encode(*key))?;
    let value = serde_json::json!({"version":1,"salt":hex::encode(salt),"nonce":wrapped.0,"ciphertext":wrapped.1});
    crate::db_settings::write_private_file(
        &recovery_path(directory),
        &serde_json::to_vec(&value).map_err(|_| "backup config encoding failed")?,
    )
}
fn saved_recovery(
    directory: &Path,
    keys: &crate::KeyStore,
) -> Result<[u8; SALT_LEN + KEY_LEN], String> {
    let bytes = fs::read(recovery_path(directory))
        .map_err(|_| "backup recovery password is not configured")?;
    if bytes.len() > 4096 {
        return Err("backup recovery config invalid".into());
    }
    let value: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|_| "backup recovery config invalid")?;
    if value["version"].as_u64() != Some(1) {
        return Err("backup recovery version unsupported".into());
    }
    let salt_vec = hex::decode(
        value["salt"]
            .as_str()
            .ok_or("backup recovery config invalid")?,
    )
    .map_err(|_| "backup recovery config invalid")?;
    let salt: [u8; SALT_LEN] = salt_vec
        .try_into()
        .map_err(|_| "backup recovery config invalid")?;
    let clear = keys.decrypt(
        value["nonce"]
            .as_str()
            .ok_or("backup recovery config invalid")?,
        value["ciphertext"]
            .as_str()
            .ok_or("backup recovery config invalid")?,
    )?;
    let key_vec = hex::decode(&*clear).map_err(|_| "backup recovery config invalid")?;
    let key: [u8; KEY_LEN] = key_vec
        .try_into()
        .map_err(|_| "backup recovery config invalid")?;
    let mut result = [0; SALT_LEN + KEY_LEN];
    result[..SALT_LEN].copy_from_slice(&salt);
    result[SALT_LEN..].copy_from_slice(&key);
    Ok(result)
}
fn schedule_path(directory: &Path) -> PathBuf {
    directory.join("backup-schedule.json")
}
pub fn schedule_status(directory: &Path) -> ScheduleStatus {
    fs::read(schedule_path(directory))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}
fn save_schedule_status(directory: &Path, status: &ScheduleStatus) -> Result<(), String> {
    crate::db_settings::write_private_file(
        &schedule_path(directory),
        &serde_json::to_vec(status).map_err(|_| "backup status encoding failed")?,
    )
}
pub fn scheduler_tick_due(directory: &Path, now: chrono::NaiveDateTime) -> bool {
    let cfg = config(directory);
    if !cfg.enabled || !recovery_configured(directory) {
        return false;
    }
    let Ok(time) = chrono::NaiveTime::parse_from_str(&cfg.daily_time, "%H:%M") else {
        return false;
    };
    let due = now.time() >= time;
    let today = now.format("%Y-%m-%d").to_string();
    let status = schedule_status(directory);
    due && status.last_success_date != today && status.last_attempt_date != today
}
fn config_path(directory: &Path) -> PathBuf {
    directory.join("backup-config.json")
}
pub fn config(directory: &Path) -> BackupConfig {
    fs::read(config_path(directory))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}
pub fn save_config(directory: &Path, value: &BackupConfig) -> Result<(), String> {
    if value.daily_time.len() != 5
        || value.daily_time.as_bytes().get(2) != Some(&b':')
        || value.daily_time[..2].parse::<u8>().unwrap_or(99) > 23
        || value.daily_time[3..].parse::<u8>().unwrap_or(99) > 59
        || !value
            .daily_time
            .bytes()
            .enumerate()
            .all(|(i, b)| i == 2 || b.is_ascii_digit())
    {
        return Err("daily time must be HH:MM".into());
    }
    if value.keep_daily > 366
        || value.keep_weekly > 104
        || value.keep_monthly > 120
        || value.max_bytes < 1024 * 1024
    {
        return Err("backup retention limit invalid".into());
    }
    crate::db_settings::write_private_file(
        &config_path(directory),
        &serde_json::to_vec(value).map_err(|_| "backup config encoding failed")?,
    )
}
fn record_path(directory: &Path, id: &str) -> Result<PathBuf, String> {
    validate_id(id)?;
    Ok(directory.join("backups").join(format!("{id}.json")))
}
pub fn validate_id(id: &str) -> Result<(), String> {
    if id.len() != 29
        || id.as_bytes()[8] != b'T'
        || id.as_bytes()[15] != b'Z'
        || id.as_bytes()[16] != b'-'
        || !id.bytes().enumerate().all(|(i, b)| {
            if i == 8 {
                b == b'T'
            } else if i == 15 {
                b == b'Z'
            } else if i == 16 {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
    {
        return Err("backup id invalid".into());
    }
    Ok(())
}
fn write_record(directory: &Path, record: &BackupRecord) -> Result<(), String> {
    crate::db_settings::write_private_file(
        &record_path(directory, &record.id)?,
        &serde_json::to_vec(record).map_err(|_| "backup record encoding failed")?,
    )
}
pub fn list(directory: &Path) -> Vec<BackupRecord> {
    let Ok(entries) = fs::read_dir(directory.join("backups")) else {
        return Vec::new();
    };
    let mut out = entries
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if p.extension()?.to_str()? != "json" {
                return None;
            }
            serde_json::from_slice(&fs::read(p).ok()?).ok()
        })
        .collect::<Vec<BackupRecord>>();
    out.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    out
}

pub async fn sqlite_snapshot(source: &Path, destination: &Path) -> Result<(), String> {
    if destination.exists() {
        return Err("snapshot already exists".into());
    }
    let opts = SqliteConnectOptions::new()
        .filename(source)
        .create_if_missing(false);
    let mut conn = SqliteConnection::connect_with(&opts)
        .await
        .map_err(|_| "SQLite source unavailable")?;
    let path = destination.to_string_lossy().replace('\'', "''");
    let result = sqlx::query(&format!("VACUUM INTO '{path}'"))
        .execute(&mut conn)
        .await;
    let close = conn.close().await;
    if result.is_err() || close.is_err() {
        let _ = fs::remove_file(destination);
        return Err("consistent SQLite snapshot failed".into());
    }
    Ok(())
}

/// An operator-triggered backup. It never touches the schedule bookkeeping, so
/// backing up by hand cannot suppress that day's scheduled run.
pub async fn create_backup(
    state: &crate::server::AppState,
    include_bodies: bool,
) -> Result<BackupRecord, String> {
    run_backup(state, include_bodies).await
}

/// The scheduled run: records one attempt per day before it starts and the
/// success date after it completes, so a failure is retried only tomorrow.
pub async fn create_scheduled_backup(
    state: &crate::server::AppState,
) -> Result<BackupRecord, String> {
    let mut status = schedule_status(&state.data_directory);
    status.last_attempt_date = chrono::Local::now().format("%Y-%m-%d").to_string();
    status.attempts = status.attempts.saturating_add(1);
    save_schedule_status(&state.data_directory, &status)?;
    match run_backup(state, config(&state.data_directory).include_bodies).await {
        Ok(record) => {
            status.last_success_date = chrono::Local::now().format("%Y-%m-%d").to_string();
            status.last_error.clear();
            let _ = save_schedule_status(&state.data_directory, &status);
            Ok(record)
        }
        Err(message) => {
            status.last_error = message.chars().take(500).collect();
            let _ = save_schedule_status(&state.data_directory, &status);
            Err(message)
        }
    }
}

async fn run_backup(
    state: &crate::server::AppState,
    include_bodies: bool,
) -> Result<BackupRecord, String> {
    let _activity = state
        .maintenance()
        .try_activity()
        .ok_or("database maintenance in progress")?;
    let _job = state
        .maintenance()
        .try_operation()
        .map_err(|_| "backup or database transition active")?;
    let recovery = {
        let (directory, keys) = (state.data_directory.clone(), state.keys.clone());
        blocking(move || saved_recovery(&directory, &keys)).await?
    };
    let dir = state.data_directory.join("backups");
    fs::create_dir_all(&dir).map_err(|_| "backup directory unavailable")?;
    let id = format!(
        "{}-{}",
        chrono::Utc::now().format("%Y%m%dT%H%M%SZ"),
        hex::encode(rand::random::<[u8; 6]>())
    );
    let archive = dir.join(format!("{id}.sepia"));
    let snapshot = dir.join(format!(".{id}.snapshot.tmp"));
    let guard = Cleanup(Some(snapshot.clone()));
    if state.store.pool.kind() == crate::database::DatabaseKind::Sqlite {
        let db_config = crate::db_settings::effective_config(&state.data_directory)?.0;
        let url = crate::db_settings::resolve_url(&db_config, &state.data_directory)?;
        sqlite_snapshot(&crate::db_settings::sqlite_path(&url)?, &snapshot).await?;
    } else {
        // Server engines are read in one consistent snapshot and written to
        // a portable SQLite file, so every archive restores into any engine.
        crate::restore::snapshot_from_store(&state.store, &snapshot).await?;
    }
    if !include_bodies {
        let opts = SqliteConnectOptions::new().filename(&snapshot);
        let mut conn = SqliteConnection::connect_with(&opts)
            .await
            .map_err(|_| "snapshot open failed")?;
        sqlx::query("DELETE FROM request_bodies")
            .execute(&mut conn)
            .await
            .map_err(|_| "snapshot body exclusion failed")?;
        // DELETE only frees the pages: rebuilt, the file neither carries the
        // bodies nor the space they took.
        sqlx::query("VACUUM")
            .execute(&mut conn)
            .await
            .map_err(|_| "snapshot body exclusion failed")?;
        conn.close().await.map_err(|_| "snapshot close failed")?
    }
    let salt: [u8; SALT_LEN] = recovery[..SALT_LEN].try_into().unwrap();
    let key: [u8; KEY_LEN] = recovery[SALT_LEN..].try_into().unwrap();
    let settings = ArchiveSettings {
        recovery: fs::read(recovery_path(&state.data_directory)).ok(),
        config: fs::read(config_path(&state.data_directory)).ok(),
        remote: fs::read(remote_path(&state.data_directory)).ok(),
    };
    let metadata = {
        let (snapshot, archive, master_key) = (
            snapshot.clone(),
            archive.clone(),
            state.keys.backup_master_key(),
        );
        blocking(move || encrypt_with_key(&snapshot, &archive, &key, &salt, &master_key, &settings))
            .await?
    };
    drop(guard);
    let mut record = BackupRecord {
        id: id.clone(),
        created_at: chrono::Utc::now().to_rfc3339(),
        // The stored archive is what gets downloaded, capped and replicated.
        bytes: fs::metadata(&archive)
            .map_err(|_| "backup archive unavailable")?
            .len(),
        sha256: metadata.sha256,
        include_bodies,
        verified: true,
        remote: "not_configured".into(),
        remote_attempts: 0,
        error: String::new(),
    };
    write_record(&state.data_directory, &record)?;
    record_remote_result(&state.data_directory, &state.keys, &mut record).await;
    write_record(&state.data_directory, &record)?;
    apply_retention(&state.data_directory, &config(&state.data_directory))?;
    Ok(record)
}
pub async fn restore_preflight(
    state: &crate::server::AppState,
    id: &str,
    recovery_password: &str,
) -> Result<serde_json::Value, String> {
    let directory = &state.data_directory;
    validate_id(id)?;
    let expected_bytes = list(directory)
        .into_iter()
        .find(|record| record.id == id)
        .map(|record| record.bytes)
        .ok_or("backup not found")?;
    let archive = download_remote(directory, &state.keys, id, expected_bytes).await?;
    let temp = directory
        .join("backups")
        .join(format!(".{id}.restore-check.db"));
    let guard = Cleanup(Some(temp.clone()));
    let metadata = decrypt_on_worker(&archive, &temp, recovery_password).await?;
    let opts = SqliteConnectOptions::new()
        .filename(&temp)
        .read_only(true)
        .create_if_missing(false);
    let mut conn = SqliteConnection::connect_with(&opts)
        .await
        .map_err(|_| "backup snapshot is not SQLite")?;
    let integrity: String = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_one(&mut conn)
        .await
        .map_err(|_| "SQLite integrity check failed")?;
    if integrity != "ok" {
        return Err("SQLite integrity check failed".into());
    }
    let marker = sqlx::query("SELECT nonce,ciphertext FROM keystore_metadata WHERE id=1")
        .fetch_one(&mut conn)
        .await
        .map_err(|_| "backup keystore marker missing")?;
    let nonce: String =
        sqlx::Row::try_get(&marker, "nonce").map_err(|_| "backup marker invalid")?;
    let ciphertext: String =
        sqlx::Row::try_get(&marker, "ciphertext").map_err(|_| "backup marker invalid")?;
    let recovered = crate::KeyStore::from_backup_master(metadata.master_key);
    let marker_value = recovered
        .decrypt(&nonce, &ciphertext)
        .map_err(|_| "backup master key does not match DB")?;
    if &*marker_value != "sepia-key-check-v1" {
        return Err("backup master key does not match DB".into());
    }
    conn.close()
        .await
        .map_err(|_| "backup verify close failed")?;
    // The checks a restore runs, so the answer is never "restorable" for an
    // archive the restore endpoint would refuse.
    if let Some(message) =
        crate::restore::restore_blockers(state, &temp, metadata.master_key()).await
    {
        return Err(message);
    }
    drop(guard);
    Ok(
        serde_json::json!({"id":id,"bytes":metadata.bytes,"sha256":metadata.sha256,"verified":true,"key_compatible":true,"restore_supported":true}),
    )
}
fn signing_key(secret: &str, date: &str, region: &str) -> [u8; 32] {
    fn hmac(key: &[u8], message: &[u8]) -> Vec<u8> {
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC key length");
        mac.update(message);
        mac.finalize().into_bytes().to_vec()
    }
    let date_key = hmac(format!("AWS4{secret}").as_bytes(), date.as_bytes());
    let region_key = hmac(&date_key, region.as_bytes());
    let service_key = hmac(&region_key, b"s3");
    let final_key = hmac(&service_key, b"aws4_request");
    final_key.try_into().expect("HMAC output length")
}
async fn remote_request(
    directory: &Path,
    keys: &crate::KeyStore,
    method: &str,
    id: &str,
    body_path: Option<&Path>,
) -> Result<reqwest::Response, String> {
    validate_id(id)?;
    let remote = load_remote(directory).ok_or("S3 backup is not configured")?;
    let secret = keys
        .decrypt(&remote.secret_nonce, &remote.secret_ciphertext)
        .map_err(|_| "S3 credential cannot be decrypted")?;
    let endpoint = url::Url::parse(&remote.endpoint).map_err(|_| "S3 endpoint invalid")?;
    let host = match endpoint.port() {
        Some(port) => format!("{}:{port}", endpoint.host_str().unwrap_or("")),
        None => endpoint.host_str().unwrap_or("").to_owned(),
    };
    let key = if remote.prefix.is_empty() {
        format!("{id}.sepia")
    } else {
        format!("{}/{id}.sepia", remote.prefix)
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
        encode(&remote.bucket),
        key.split('/').map(encode).collect::<Vec<_>>().join("/")
    );
    let url = format!(
        "{}://{}{}{}",
        endpoint.scheme(),
        host,
        endpoint.path().trim_end_matches('/'),
        path
    );
    let payload_hash = if let Some(file) = body_path {
        let file = file.to_path_buf();
        blocking(move || file_sha256(&file)).await?
    } else {
        hex::encode(Sha256::digest([]))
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
    let scope = format!("{date}/{}/s3/aws4_request", remote.region);
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{stamp}\n{scope}\n{}",
        hex::encode(Sha256::digest(canonical.as_bytes()))
    );
    let signature = hex::encode(hmac_sign(
        &signing_key(&secret, &date, &remote.region),
        string_to_sign.as_bytes(),
    ));
    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
        remote.access_key
    );
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(300))
        .build()
        .map_err(|_| "S3 client unavailable")?;
    let mut request = client
        .request(method.parse().map_err(|_| "S3 method invalid")?, &url)
        .header("host", host)
        .header("x-amz-date", stamp)
        .header("x-amz-content-sha256", payload_hash)
        .header("authorization", authorization);
    if let Some(file) = body_path {
        let file = tokio::fs::File::open(file)
            .await
            .map_err(|_| "backup file unavailable")?;
        let stream = async_stream::stream! {use tokio::io::AsyncReadExt;let mut file=file;let mut buffer=vec![0;64*1024];loop{match file.read(&mut buffer).await{Ok(0)=>break,Ok(n)=>yield Ok::<_,std::io::Error>(bytes::Bytes::copy_from_slice(&buffer[..n])),Err(e)=>{yield Err(e);break}}}};
        request = request.body(reqwest::Body::wrap_stream(stream));
    }
    let response = request.send().await.map_err(|_| "S3 request failed")?;
    if !response.status().is_success() {
        return Err(format!("S3 returned HTTP {}", response.status().as_u16()));
    }
    Ok(response)
}
fn hmac_sign(key: &[u8], message: &[u8]) -> Vec<u8> {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC key length");
    mac.update(message);
    mac.finalize().into_bytes().to_vec()
}
async fn upload_remote(directory: &Path, keys: &crate::KeyStore, id: &str) -> Result<(), String> {
    let path = directory.join("backups").join(format!("{id}.sepia"));
    let _ = remote_request(directory, keys, "PUT", id, Some(&path)).await?;
    Ok(())
}
/// Upper bound for a fetched archive whose recorded size is unknown, so a
/// misbehaving remote cannot fill the data volume.
const MAX_REMOTE_ARCHIVE_BYTES: u64 = 64 << 30;
async fn download_remote(
    directory: &Path,
    keys: &crate::KeyStore,
    id: &str,
    expected_bytes: u64,
) -> Result<PathBuf, String> {
    let path = directory.join("backups").join(format!("{id}.sepia"));
    if path.exists() {
        return Ok(path);
    }
    let limit = if expected_bytes > 0 {
        expected_bytes
    } else {
        MAX_REMOTE_ARCHIVE_BYTES
    };
    let response = remote_request(directory, keys, "GET", id, None).await?;
    if response
        .content_length()
        .is_some_and(|length| length > limit)
    {
        return Err("remote backup is larger than its record".into());
    }
    let (staging, mut cleanup) = staging_path(&path)?;
    let mut file = private_create(&staging)?;
    let mut stream = response.bytes_stream();
    use futures_util::StreamExt;
    let mut written = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| "S3 download failed")?;
        written = written.saturating_add(chunk.len() as u64);
        if written > limit {
            // `cleanup` removes the partial staging file on return.
            return Err("remote backup is larger than its record".into());
        }
        file.write_all(&chunk)
            .map_err(|_| "S3 download write failed")?;
    }
    file.sync_all().map_err(|_| "S3 download flush failed")?;
    drop(file);
    fs::rename(&staging, &path).map_err(|_| "S3 download publish failed")?;
    cleanup.disarm();
    Ok(path)
}

async fn record_remote_result(directory: &Path, keys: &crate::KeyStore, record: &mut BackupRecord) {
    if load_remote(directory).is_none() {
        record.remote = "not_configured".into();
        return;
    }
    record.remote = "pending".into();
    if write_record(directory, record).is_err() {
        record.remote = "failed".into();
        record.error = "backup status could not be saved".into();
        return;
    }
    let mut uploaded = false;
    let mut last_error = String::new();
    for attempt in 1..=3 {
        record.remote_attempts = attempt;
        match upload_remote(directory, keys, &record.id).await {
            Ok(()) => {
                uploaded = true;
                break;
            }
            Err(message) => {
                last_error = message;
                if attempt < 3 {
                    tokio::time::sleep(std::time::Duration::from_secs(2u64.pow(attempt as u32 - 1)))
                        .await
                }
            }
        }
    }
    record.remote = if uploaded { "uploaded" } else { "failed" }.into();
    if !uploaded {
        record.error = format!("remote upload failed: {last_error}");
    }
    let _ = write_record(directory, record);
}

pub async fn verify_archive(
    directory: &Path,
    id: &str,
    password: &str,
) -> Result<BackupRecord, String> {
    validate_id(id)?;
    let mut record = list(directory)
        .into_iter()
        .find(|r| r.id == id)
        .ok_or("backup not found")?;
    let archive = directory.join("backups").join(format!("{id}.sepia"));
    let temp = directory.join("backups").join(format!(".{id}.verify.db"));
    let guard = Cleanup(Some(temp.clone()));
    let metadata = decrypt_on_worker(&archive, &temp, password).await?;
    let opts = SqliteConnectOptions::new()
        .filename(&temp)
        .read_only(true)
        .create_if_missing(false);
    let mut conn = SqliteConnection::connect_with(&opts)
        .await
        .map_err(|_| "backup snapshot is not SQLite")?;
    let integrity: String = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_one(&mut conn)
        .await
        .map_err(|_| "SQLite integrity check failed")?;
    if integrity != "ok" {
        return Err("SQLite integrity check failed".into());
    }
    let marker = sqlx::query("SELECT nonce,ciphertext FROM keystore_metadata WHERE id=1")
        .fetch_one(&mut conn)
        .await
        .map_err(|_| "backup keystore marker missing")?;
    let nonce: String =
        sqlx::Row::try_get(&marker, "nonce").map_err(|_| "backup marker invalid")?;
    let ciphertext: String =
        sqlx::Row::try_get(&marker, "ciphertext").map_err(|_| "backup marker invalid")?;
    let recovered = crate::KeyStore::from_backup_master(metadata.master_key);
    let marker_value = recovered
        .decrypt(&nonce, &ciphertext)
        .map_err(|_| "backup master key does not match DB")?;
    if &*marker_value != "sepia-key-check-v1" {
        return Err("backup master key does not match DB".into());
    }
    conn.close()
        .await
        .map_err(|_| "backup verify close failed")?;
    drop(guard);
    record.verified = true;
    record.error.clear();
    write_record(directory, &record)?;
    Ok(record)
}
pub fn delete(directory: &Path, id: &str) -> Result<(), String> {
    validate_id(id)?;
    let records = list(directory);
    let rec = records
        .iter()
        .find(|r| r.id == id)
        .ok_or("backup not found")?;
    if rec.verified && records.iter().filter(|r| r.verified).count() <= 2 {
        return Err("last two verified backups are protected".into());
    }
    fs::remove_file(directory.join("backups").join(format!("{id}.sepia")))
        .map_err(|_| "backup delete failed")?;
    let _ = fs::remove_file(record_path(directory, id)?);
    Ok(())
}
pub fn apply_retention(directory: &Path, cfg: &BackupConfig) -> Result<(), String> {
    let records = list(directory);
    let mut keep = std::collections::HashSet::new();
    for r in records.iter().take(2) {
        keep.insert(r.id.clone());
    }
    let now = chrono::Utc::now().date_naive();
    let mut weeks = Vec::new();
    let mut months = Vec::new();
    for r in &records {
        if let Ok(t) = chrono::DateTime::parse_from_rfc3339(&r.created_at) {
            let d = t.date_naive();
            let age = (now - d).num_days();
            if age >= 0 && age < cfg.keep_daily as i64 {
                keep.insert(r.id.clone());
            }
            let w = (d.iso_week().year(), d.iso_week().week());
            let m = (d.year(), d.month());
            if !weeks.contains(&w) {
                weeks.push(w)
            }
            if !months.contains(&m) {
                months.push(m)
            }
            if weeks.iter().position(|x| *x == w).unwrap_or(usize::MAX) < cfg.keep_weekly
                || months.iter().position(|x| *x == m).unwrap_or(usize::MAX) < cfg.keep_monthly
            {
                keep.insert(r.id.clone());
            }
        }
    }
    let mut total = records
        .iter()
        .filter(|r| keep.contains(&r.id))
        .map(|r| r.bytes)
        .sum::<u64>();
    for r in records.iter().rev() {
        if total > cfg.max_bytes
            && keep.contains(&r.id)
            && !records.iter().take(2).any(|x| x.id == r.id)
        {
            total = total.saturating_sub(r.bytes);
            keep.remove(&r.id);
        }
    }
    for r in records {
        if !keep.contains(&r.id) {
            let _ = fs::remove_file(directory.join("backups").join(format!("{}.sepia", r.id)));
            let _ = fs::remove_file(record_path(directory, &r.id)?);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reading_the_staged_key_keeps_it_until_it_is_cleared() {
        let directory = tempfile::tempdir().unwrap();
        assert_eq!(read_staged_master_key(directory.path()).unwrap(), None);
        stage_master_key(directory.path(), [5; KEY_LEN]).unwrap();
        for _ in 0..2 {
            assert_eq!(
                read_staged_master_key(directory.path()).unwrap(),
                Some([5; KEY_LEN]),
                "reading must not consume the key a later start still needs"
            );
        }
        clear_staged_master_key(directory.path()).unwrap();
        assert_eq!(read_staged_master_key(directory.path()).unwrap(), None);
    }

    #[test]
    fn interrupted_work_is_removed_and_records_are_kept() {
        let directory = tempfile::tempdir().unwrap();
        let backups = directory.path().join("backups");
        fs::create_dir_all(&backups).unwrap();
        for name in [
            ".20260101T000000Z-0123456789ab.restore.db",
            ".20260101T000000Z-0123456789ab.restore-check.db",
            ".20260101T000000Z-0123456789ab.verify.db",
            ".20260101T000000Z-0123456789ab.import-check.db",
            ".20260101T000000Z-0123456789ab.snapshot.tmp",
            ".20260101T000000Z-0123456789ab.sepia.0123456789abcdef.tmp",
            ".upload-0123456789abcdef0123456789abcdef.part",
        ] {
            fs::write(backups.join(name), b"work").unwrap();
        }
        for name in [
            "20260101T000000Z-0123456789ab.json",
            "20260101T000000Z-0123456789ab.sepia",
        ] {
            fs::write(backups.join(name), b"kept").unwrap();
        }

        remove_interrupted_work(directory.path());

        let mut left: Vec<String> = fs::read_dir(&backups)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "20260101T000000Z-0123456789ab.json",
                "20260101T000000Z-0123456789ab.sepia"
            ]
        );
        fs::remove_dir_all(directory.path()).unwrap();
        remove_interrupted_work(directory.path());
    }

    #[test]
    fn archive_roundtrip_and_rejects_wrong_password_truncation_and_tampering() {
        let d = tempfile::tempdir().unwrap();
        let source = d.path().join("source");
        let archive = d.path().join("backup");
        let output = d.path().join("out");
        let data = vec![42; CHUNK_LEN + 17];
        fs::write(&source, &data).unwrap();
        let master = [9; KEY_LEN];
        let made = encrypt_archive(&source, &archive, "recovery phrase", &master).unwrap();
        let got = decrypt_archive(&archive, &output, "recovery phrase").unwrap();
        assert_eq!(made, got);
        assert_eq!(fs::read(output).unwrap(), data);
        let wrong = d.path().join("wrong");
        assert!(decrypt_archive(&archive, &wrong, "wrong phrase").is_err());
        assert!(!wrong.exists());
        let bad = d.path().join("bad");
        let mut b = fs::read(&archive).unwrap();
        let i = b.len() - 1;
        b[i] ^= 1;
        fs::write(&bad, b).unwrap();
        assert!(decrypt_archive(&bad, &d.path().join("bad-out"), "recovery phrase").is_err());
        let trunc = d.path().join("trunc");
        let mut b = fs::read(&archive).unwrap();
        b.truncate(b.len() - 5);
        fs::write(&trunc, b).unwrap();
        assert!(decrypt_archive(&trunc, &d.path().join("trunc-out"), "recovery phrase").is_err());
    }
}
