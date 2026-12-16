//! Encrypted local vault for connection profiles, saved SQL, backup jobs and history.
//!
//! On-disk layout (JSON envelope, every byte outside `ciphertext` is authenticated as AAD):
//! ```text
//! { "format": "pgrs-vault", "version": 1, "kdf": "argon2id",
//!   "kdf_params": { "m_cost_kib": 65536, "t_cost": 3, "p_cost": 1 },
//!   "salt": "<16 bytes, base64>", "nonce": "<24 bytes, base64>",
//!   "ciphertext": "<XChaCha20-Poly1305(payload), base64>" }
//! ```
//! Passwords never touch the file. The derived key only lives in memory (inside
//! `Zeroizing`) while the vault is unlocked.

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use argon2::{Algorithm, Argon2, Params, Version};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use rand::RngCore;
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use zeroize::Zeroizing;

pub const VAULT_FORMAT: &str = "pgrs-vault";
pub const VAULT_VERSION: u32 = 1;
pub const MIN_PASSWORD_CHARS: usize = 8;
pub const MAX_PASSWORD_BYTES: usize = 1024;
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 24;
const MAX_VAULT_FILE_BYTES: u64 = 64 * 1024 * 1024;

// ---------------------------------------------------------------------------
// Models
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DbKind {
    Sqlite,
    Postgres,
}

impl DbKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Sqlite => "SQLite",
            Self::Postgres => "PostgreSQL",
        }
    }

    pub fn short(self) -> &'static str {
        match self {
            Self::Sqlite => "SQLite",
            Self::Postgres => "PG",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum SslMode {
    Disable,
    #[default]
    Prefer,
    Require,
}

impl SslMode {
    pub const ALL: [SslMode; 3] = [SslMode::Disable, SslMode::Prefer, SslMode::Require];

    pub fn label(self) -> &'static str {
        match self {
            Self::Disable => "disable",
            Self::Prefer => "prefer",
            Self::Require => "require (verify)",
        }
    }

    pub fn from_label(label: &str) -> Self {
        match label {
            "disable" => Self::Disable,
            "require (verify)" => Self::Require,
            _ => Self::Prefer,
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Disable => Self::Prefer,
            Self::Prefer => Self::Require,
            Self::Require => Self::Disable,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Self::Disable => Self::Require,
            Self::Prefer => Self::Disable,
            Self::Require => Self::Prefer,
        }
    }
}

fn default_host() -> String {
    "localhost".to_string()
}

fn default_port() -> u16 {
    5432
}

#[derive(Serialize, Deserialize, Clone)]
pub struct ConnectionConfig {
    pub id: String,
    pub name: String,
    pub kind: DbKind,
    // SQLite
    #[serde(default)]
    pub path: String,
    // PostgreSQL
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub database: String,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub ssl_mode: SslMode,
}

impl fmt::Debug for ConnectionConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectionConfig")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("path", &self.path)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("database", &self.database)
            .field("user", &self.user)
            .field("password", &"<redacted>")
            .field("ssl_mode", &self.ssl_mode)
            .finish()
    }
}

impl ConnectionConfig {
    pub fn new_sqlite(name: impl Into<String>, path: impl Into<String>) -> Self {
        Self {
            id: new_id(),
            name: name.into(),
            kind: DbKind::Sqlite,
            path: path.into(),
            host: default_host(),
            port: default_port(),
            database: String::new(),
            user: String::new(),
            password: String::new(),
            ssl_mode: SslMode::default(),
        }
    }

    pub fn new_postgres(name: impl Into<String>) -> Self {
        Self {
            id: new_id(),
            name: name.into(),
            kind: DbKind::Postgres,
            path: String::new(),
            host: default_host(),
            port: default_port(),
            database: String::new(),
            user: String::new(),
            password: String::new(),
            ssl_mode: SslMode::default(),
        }
    }

    /// A short, non-secret target description for headers and history.
    pub fn target_label(&self) -> String {
        match self.kind {
            DbKind::Sqlite => self.path.clone(),
            DbKind::Postgres => format!(
                "{}@{}:{}/{}",
                self.user, self.host, self.port, self.database
            ),
        }
    }
}

impl Drop for ConnectionConfig {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.password.zeroize();
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Snippet {
    pub id: String,
    pub name: String,
    pub sql: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Schedule {
    #[default]
    Manual,
    EveryMinutes {
        minutes: u32,
    },
    Daily {
        hour: u8,
        minute: u8,
    },
}

impl Schedule {
    pub fn describe(&self) -> String {
        match self {
            Self::Manual => "Manual".to_string(),
            Self::EveryMinutes { minutes } => {
                if *minutes >= 60 && minutes % 60 == 0 {
                    format!("Every {}h", minutes / 60)
                } else {
                    format!("Every {}m", minutes)
                }
            }
            Self::Daily { hour, minute } => format!("Daily {hour:02}:{minute:02}"),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum BackupFormat {
    /// SQLite: consistent online snapshot of the database file.
    /// PostgreSQL: `pg_dump --format=custom` archive.
    #[default]
    Snapshot,
    /// Plain SQL script that can be replayed with `sqlite3` / `psql`.
    SqlDump,
}

impl BackupFormat {
    pub fn label(self) -> &'static str {
        match self {
            Self::Snapshot => "Snapshot",
            Self::SqlDump => "SQL dump",
        }
    }

    pub fn extension(self, kind: DbKind) -> &'static str {
        match (self, kind) {
            (Self::Snapshot, DbKind::Sqlite) => "sqlite",
            (Self::Snapshot, DbKind::Postgres) => "dump",
            (Self::SqlDump, _) => "sql",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Success,
    Failed,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct BackupJob {
    pub id: String,
    pub name: String,
    pub connection_id: String,
    pub directory: String,
    pub format: BackupFormat,
    pub schedule: Schedule,
    pub enabled: bool,
    /// Number of newest archives to keep; `0` keeps every archive.
    pub keep: u32,
    pub created_at: i64,
    pub next_run_at: Option<i64>,
    pub last_run_at: Option<i64>,
    pub last_status: Option<RunStatus>,
    pub last_message: Option<String>,
    pub last_file: Option<String>,
    pub last_duration_ms: Option<u64>,
}

impl Default for BackupJob {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            connection_id: String::new(),
            directory: String::new(),
            format: BackupFormat::Snapshot,
            schedule: Schedule::Manual,
            enabled: true,
            keep: 7,
            created_at: 0,
            next_run_at: None,
            last_run_at: None,
            last_status: None,
            last_message: None,
            last_file: None,
            last_duration_ms: None,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct HistoryEntry {
    pub ts: i64,
    pub sql: String,
    pub connection: String,
    pub kind: DbKind,
    pub ok: bool,
    pub elapsed_ms: u64,
    pub rows: Option<u64>,
    pub summary: String,
}

impl Default for HistoryEntry {
    fn default() -> Self {
        Self {
            ts: 0,
            sql: String::new(),
            connection: String::new(),
            kind: DbKind::Sqlite,
            ok: true,
            elapsed_ms: 0,
            rows: None,
            summary: String::new(),
        }
    }
}

fn default_schema_max_chars() -> u32 {
    12_000
}

fn default_timeout_seconds() -> u32 {
    120
}

fn default_page_size() -> u32 {
    100
}

/// Local AI assistant preferences. The assistant is **off by default**: no CLI
/// is detected for use, prompted, or spawned until the user enables it in
/// Settings (`Cmd+,` / `Ctrl+,` / `F9`).
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct AiSettings {
    pub enabled: bool,
    pub include_schema: bool,
    pub include_sql: bool,
    pub include_last_error: bool,
    pub schema_max_chars: u32,
    pub timeout_seconds: u32,
    pub extra_instructions: String,
    /// Optional per-tool executable overrides, keyed by tool key
    /// (`opencode`, `claude`, `codex`). Empty means auto-detect on PATH.
    pub tool_paths: std::collections::BTreeMap<String, String>,
    /// Optional per-tool model overrides, keyed by tool key. Empty means use
    /// the CLI's default model.
    pub tool_models: std::collections::BTreeMap<String, String>,
}

impl Default for AiSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            include_schema: true,
            include_sql: true,
            include_last_error: true,
            schema_max_chars: default_schema_max_chars(),
            timeout_seconds: default_timeout_seconds(),
            extra_instructions: String::new(),
            tool_paths: std::collections::BTreeMap::new(),
            tool_models: std::collections::BTreeMap::new(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Settings {
    pub last_connection_id: Option<String>,
    pub preferred_ai_tool: Option<String>,
    pub ai: AiSettings,
    /// Rows fetched per page in the table data browser (50 / 100 / 200 / 500).
    pub data_page_size: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            last_connection_id: None,
            preferred_ai_tool: None,
            ai: AiSettings::default(),
            data_page_size: default_page_size(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct VaultData {
    pub connections: Vec<ConnectionConfig>,
    pub snippets: Vec<Snippet>,
    pub backup_jobs: Vec<BackupJob>,
    pub history: Vec<HistoryEntry>,
    pub settings: Settings,
}

impl VaultData {
    pub fn connection(&self, id: &str) -> Option<&ConnectionConfig> {
        self.connections.iter().find(|c| c.id == id)
    }

    pub fn connection_mut(&mut self, id: &str) -> Option<&mut ConnectionConfig> {
        self.connections.iter_mut().find(|c| c.id == id)
    }

    pub fn job(&self, id: &str) -> Option<&BackupJob> {
        self.backup_jobs.iter().find(|j| j.id == id)
    }

    pub fn job_mut(&mut self, id: &str) -> Option<&mut BackupJob> {
        self.backup_jobs.iter_mut().find(|j| j.id == id)
    }
}

/// Random, URL-safe-enough identifier (24 hex characters).
pub fn new_id() -> String {
    let mut bytes = [0u8; 12];
    OsRng.fill_bytes(&mut bytes);
    let mut out = String::with_capacity(24);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

// ---------------------------------------------------------------------------
// Crypto + envelope
// ---------------------------------------------------------------------------

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub struct KdfParams {
    pub m_cost_kib: u32,
    pub t_cost: u32,
    pub p_cost: u32,
}

impl Default for KdfParams {
    fn default() -> Self {
        // 64 MiB / 3 passes / 1 lane: interactive-unfriendly for offline guessing,
        // while still unlocking in a fraction of a second on a laptop.
        Self {
            m_cost_kib: 64 * 1024,
            t_cost: 3,
            p_cost: 1,
        }
    }
}

impl KdfParams {
    fn validate(&self) -> Result<(), VaultError> {
        if self.m_cost_kib < 8 * 1024
            || self.m_cost_kib > 512 * 1024
            || self.t_cost == 0
            || self.t_cost > 10
            || self.p_cost == 0
            || self.p_cost > 4
            || self.m_cost_kib < 8 * self.p_cost
        {
            return Err(VaultError::Corrupt(
                "unsupported key-derivation parameters".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct VaultEnvelope {
    format: String,
    version: u32,
    kdf: String,
    kdf_params: KdfParams,
    salt: String,
    nonce: String,
    ciphertext: String,
}

#[derive(Clone)]
struct VaultHeader {
    params: KdfParams,
    salt: [u8; SALT_LEN],
}

impl VaultHeader {
    fn aad(&self) -> Vec<u8> {
        format!(
            "{}|v{}|argon2id|m={},t={},p={}|salt={}",
            VAULT_FORMAT,
            VAULT_VERSION,
            self.params.m_cost_kib,
            self.params.t_cost,
            self.params.p_cost,
            B64.encode(self.salt)
        )
        .into_bytes()
    }
}

/// In-memory handle for an unlocked vault. Holds the derived key; dropping it
/// zeroizes the key material.
pub struct VaultSession {
    key: Zeroizing<[u8; 32]>,
    header: VaultHeader,
}

impl fmt::Debug for VaultSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VaultSession")
            .field("key", &"<redacted>")
            .field("kdf_params", &self.header.params)
            .finish()
    }
}

#[derive(Debug, Error)]
pub enum VaultError {
    #[error("vault already exists at {0}")]
    AlreadyExists(PathBuf),
    #[error("vault not found at {0}")]
    NotFound(PathBuf),
    #[error("the master password is incorrect, or the vault file was modified")]
    InvalidPasswordOrCorrupt,
    #[error("vault file is corrupt: {0}")]
    Corrupt(String),
    #[error("vault file is too large")]
    TooLarge,
    #[error("password must be at least {MIN_PASSWORD_CHARS} characters")]
    PasswordTooShort,
    #[error("password is too long")]
    PasswordTooLong,
    #[error("could not derive encryption key")]
    Kdf,
    #[error("could not encrypt vault")]
    Encrypt,
    #[error("i/o error on vault: {0}")]
    Io(#[from] std::io::Error),
    #[error("vault serialization failed: {0}")]
    Serde(#[from] serde_json::Error),
}

/// Returns a human-readable problem with a new master password, if any.
pub fn password_problem(password: &str) -> Option<String> {
    if password.chars().count() < MIN_PASSWORD_CHARS {
        return Some(format!(
            "Use at least {MIN_PASSWORD_CHARS} characters for your master password."
        ));
    }
    if password.len() > MAX_PASSWORD_BYTES {
        return Some("That password is too long.".to_string());
    }
    None
}

/// Very small, non-authoritative strength meter for the setup screen (0..=4).
pub fn password_strength(password: &str) -> (u8, &'static str) {
    let len = password.chars().count();
    if len == 0 {
        return (0, "Empty");
    }
    let classes = [
        password.chars().any(|c| c.is_lowercase()),
        password.chars().any(|c| c.is_uppercase()),
        password.chars().any(|c| c.is_ascii_digit()),
        password.chars().any(|c| !c.is_alphanumeric()),
    ]
    .into_iter()
    .filter(|b| *b)
    .count() as u8;
    let score = match (len, classes) {
        (0..=7, _) => 1,
        (8..=11, 0..=1) => 1,
        (8..=11, 2) => 2,
        (8..=11, _) => 3,
        (12..=15, 0..=1) => 2,
        (12..=15, 2) => 3,
        (16.., 0..=1) => 2,
        (16.., 2) => 3,
        _ => 4,
    };
    let label = match score {
        0 => "Empty",
        1 => "Weak",
        2 => "Fair",
        3 => "Good",
        _ => "Strong",
    };
    (score, label)
}

fn derive_key(
    password: &str,
    salt: &[u8; SALT_LEN],
    params: &KdfParams,
) -> Result<Zeroizing<[u8; 32]>, VaultError> {
    if password.len() > MAX_PASSWORD_BYTES {
        return Err(VaultError::PasswordTooLong);
    }
    params.validate()?;
    let argon_params = Params::new(params.m_cost_kib, params.t_cost, params.p_cost, Some(32))
        .map_err(|_| VaultError::Kdf)?;
    let argon = Argon2::new(Algorithm::Argon2id, Version::V0x13, argon_params);
    let mut key = Zeroizing::new([0u8; 32]);
    argon
        .hash_password_into(password.as_bytes(), salt, key.as_mut())
        .map_err(|_| VaultError::Kdf)?;
    Ok(key)
}

fn encrypt_with_key(
    key: &[u8; 32],
    header: &VaultHeader,
    data: &VaultData,
) -> Result<VaultEnvelope, VaultError> {
    let cipher = XChaCha20Poly1305::new(Key::from_slice(key));
    let mut nonce = [0u8; NONCE_LEN];
    OsRng.fill_bytes(&mut nonce);
    let aad = header.aad();
    let plaintext = Zeroizing::new(serde_json::to_vec(data)?);
    let ciphertext = cipher
        .encrypt(
            XNonce::from_slice(&nonce),
            Payload {
                msg: plaintext.as_slice(),
                aad: &aad,
            },
        )
        .map_err(|_| VaultError::Encrypt)?;
    Ok(VaultEnvelope {
        format: VAULT_FORMAT.to_string(),
        version: VAULT_VERSION,
        kdf: "argon2id".to_string(),
        kdf_params: header.params.clone(),
        salt: B64.encode(header.salt),
        nonce: B64.encode(nonce),
        ciphertext: B64.encode(ciphertext),
    })
}

fn decode_fixed<const N: usize>(field: &str, value: &str) -> Result<[u8; N], VaultError> {
    let bytes = B64
        .decode(value)
        .map_err(|_| VaultError::Corrupt(format!("invalid base64 in {field}")))?;
    bytes
        .try_into()
        .map_err(|_| VaultError::Corrupt(format!("invalid length for {field}")))
}

fn write_atomic(path: &Path, envelope: &VaultEnvelope) -> Result<(), VaultError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if !parent.exists() {
        fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    let bytes = serde_json::to_vec_pretty(envelope)?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".pgrs-vault-")
        .suffix(".tmp")
        .tempfile_in(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    tmp.write_all(&bytes)?;
    tmp.write_all(b"\n")?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| VaultError::Io(e.error))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    // Make the rename itself durable where the platform supports it.
    #[cfg(unix)]
    if let Ok(dir) = OpenOptions::new().read(true).open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

fn read_envelope(path: &Path) -> Result<VaultEnvelope, VaultError> {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(VaultError::NotFound(path.to_path_buf()));
        }
        Err(e) => return Err(VaultError::Io(e)),
    };
    if !meta.is_file() {
        return Err(VaultError::Corrupt(
            "vault path is not a regular file".into(),
        ));
    }
    if meta.len() > MAX_VAULT_FILE_BYTES {
        return Err(VaultError::TooLarge);
    }
    let bytes = fs::read(path)?;
    let envelope: VaultEnvelope = serde_json::from_slice(&bytes)
        .map_err(|_| VaultError::Corrupt("not a valid pgrs vault file".into()))?;
    Ok(envelope)
}

fn open_envelope(
    envelope: &VaultEnvelope,
    password: &str,
) -> Result<(VaultSession, VaultData), VaultError> {
    if envelope.format != VAULT_FORMAT {
        return Err(VaultError::Corrupt("unrecognized vault format".into()));
    }
    if envelope.version != VAULT_VERSION {
        return Err(VaultError::Corrupt(format!(
            "unsupported vault version {}",
            envelope.version
        )));
    }
    if envelope.kdf != "argon2id" {
        return Err(VaultError::Corrupt("unsupported key derivation".into()));
    }
    envelope.kdf_params.validate()?;
    let salt = decode_fixed::<SALT_LEN>("salt", &envelope.salt)?;
    let nonce = decode_fixed::<NONCE_LEN>("nonce", &envelope.nonce)?;
    let ciphertext = B64
        .decode(&envelope.ciphertext)
        .map_err(|_| VaultError::Corrupt("invalid base64 in ciphertext".into()))?;
    if ciphertext.len() < 16 {
        return Err(VaultError::Corrupt("ciphertext is too short".into()));
    }
    let header = VaultHeader {
        params: envelope.kdf_params.clone(),
        salt,
    };
    let key = derive_key(password, &salt, &envelope.kdf_params)?;
    let cipher = XChaCha20Poly1305::new(Key::from_slice(key.as_ref()));
    let aad = header.aad();
    let plaintext = Zeroizing::new(
        cipher
            .decrypt(
                XNonce::from_slice(&nonce),
                Payload {
                    msg: &ciphertext,
                    aad: &aad,
                },
            )
            .map_err(|_| VaultError::InvalidPasswordOrCorrupt)?,
    );
    let data: VaultData = serde_json::from_slice(plaintext.as_slice()).map_err(|e| {
        VaultError::Corrupt(format!("decrypted payload is not valid vault data: {e}"))
    })?;
    Ok((VaultSession { key, header }, data))
}

/// Create a brand-new vault. Fails if `path` already exists so a typo can never
/// overwrite an existing encrypted vault.
pub fn create_vault(
    path: &Path,
    password: &str,
    data: &VaultData,
) -> Result<VaultSession, VaultError> {
    create_vault_with_params(path, password, data, KdfParams::default())
}

pub fn create_vault_with_params(
    path: &Path,
    password: &str,
    data: &VaultData,
    params: KdfParams,
) -> Result<VaultSession, VaultError> {
    if password.chars().count() < MIN_PASSWORD_CHARS {
        return Err(VaultError::PasswordTooShort);
    }
    if password.len() > MAX_PASSWORD_BYTES {
        return Err(VaultError::PasswordTooLong);
    }
    params.validate()?;
    if path.exists() {
        return Err(VaultError::AlreadyExists(path.to_path_buf()));
    }
    let mut salt = [0u8; SALT_LEN];
    OsRng.fill_bytes(&mut salt);
    let key = derive_key(password, &salt, &params)?;
    let header = VaultHeader { params, salt };
    let envelope = encrypt_with_key(&key, &header, data)?;
    write_atomic(path, &envelope)?;
    Ok(VaultSession { key, header })
}

/// Decrypt and parse the vault at `path`.
pub fn unlock_vault(path: &Path, password: &str) -> Result<(VaultSession, VaultData), VaultError> {
    if password.len() > MAX_PASSWORD_BYTES {
        return Err(VaultError::InvalidPasswordOrCorrupt);
    }
    let envelope = read_envelope(path)?;
    let opened = open_envelope(&envelope, password)?;
    // Best effort: tighten permissions if the vault was copied/extracted with
    // a world-readable mode. Failure here never blocks unlocking.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = fs::metadata(path)
            && meta.permissions().mode() & 0o077 != 0
        {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        }
    }
    Ok(opened)
}

/// Re-encrypt with a fresh nonce and atomically replace the vault file.
pub fn save_vault(path: &Path, session: &VaultSession, data: &VaultData) -> Result<(), VaultError> {
    let envelope = encrypt_with_key(&session.key, &session.header, data)?;
    write_atomic(path, &envelope)
}

/// Default vault location: `~/.config/pgrs/vault.pgv` (or the OS equivalent).
pub fn default_vault_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("pgrs")
        .join("vault.pgv")
}

/// Expand a leading `~` without touching environment variables or shell syntax.
pub fn expand_tilde(input: &str) -> PathBuf {
    let trimmed = input.trim();
    if trimmed == "~" {
        if let Some(home) = dirs::home_dir() {
            return home;
        }
    } else if let Some(rest) = trimmed.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fast_params() -> KdfParams {
        KdfParams {
            m_cost_kib: 8 * 1024,
            t_cost: 1,
            p_cost: 1,
        }
    }

    fn sample_data() -> VaultData {
        let mut data = VaultData::default();
        let mut conn = ConnectionConfig::new_postgres("prod");
        conn.password = "s3cret-db-pass".into();
        conn.host = "db.internal".into();
        conn.database = "app".into();
        conn.user = "app".into();
        data.connections.push(conn);
        data.snippets.push(Snippet {
            id: new_id(),
            name: "active users".into(),
            sql: "select * from users where active = 1".into(),
            ..Default::default()
        });
        data
    }

    #[test]
    fn roundtrip_and_wrong_password() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault.pgv");
        let data = sample_data();
        let session =
            create_vault_with_params(&path, "correct horse battery", &data, fast_params()).unwrap();
        assert!(path.exists());

        let (session2, loaded) = unlock_vault(&path, "correct horse battery").unwrap();
        assert_eq!(loaded.connections.len(), 1);
        assert_eq!(loaded.connections[0].password, "s3cret-db-pass");
        assert_eq!(loaded.snippets[0].name, "active users");

        assert!(matches!(
            unlock_vault(&path, "wrong password!"),
            Err(VaultError::InvalidPasswordOrCorrupt)
        ));

        // Saving again must use a fresh nonce and leave a readable vault.
        let before = fs::read(&path).unwrap();
        save_vault(&path, &session, &loaded).unwrap();
        let after = fs::read(&path).unwrap();
        assert_ne!(before, after);
        let (_s, reloaded) = unlock_vault(&path, "correct horse battery").unwrap();
        assert_eq!(reloaded.connections[0].name, "prod");
        drop(session2);
    }

    #[test]
    fn tampering_any_header_field_is_detected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault.pgv");
        create_vault_with_params(&path, "password123", &sample_data(), fast_params()).unwrap();
        let raw = fs::read_to_string(&path).unwrap();
        let mut env: VaultEnvelope = serde_json::from_str(&raw).unwrap();

        // Ciphertext flip
        let mut ct = B64.decode(&env.ciphertext).unwrap();
        ct[0] ^= 0x01;
        let mut tampered = env.clone();
        tampered.ciphertext = B64.encode(&ct);
        assert!(matches!(
            open_envelope(&tampered, "password123"),
            Err(VaultError::InvalidPasswordOrCorrupt)
        ));

        // Salt flip (changes both key and AAD)
        let mut salt = B64.decode(&env.salt).unwrap();
        salt[0] ^= 0x01;
        let mut tampered = env.clone();
        tampered.salt = B64.encode(&salt);
        assert!(matches!(
            open_envelope(&tampered, "password123"),
            Err(VaultError::InvalidPasswordOrCorrupt)
        ));

        // Downgrading the KDF cost changes the AAD, so authentication fails.
        env.kdf_params.t_cost = 2;
        assert!(matches!(
            open_envelope(&env, "password123"),
            Err(VaultError::InvalidPasswordOrCorrupt)
        ));

        // Invalid format/version are rejected without running the KDF.
        env.format = "other".into();
        assert!(matches!(
            open_envelope(&env, "password123"),
            Err(VaultError::Corrupt(_))
        ));
    }

    #[test]
    fn refuses_to_overwrite_and_creates_private_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("vault.pgv");
        create_vault_with_params(&path, "password123", &VaultData::default(), fast_params())
            .unwrap();
        assert!(matches!(
            create_vault_with_params(&path, "password123", &VaultData::default(), fast_params()),
            Err(VaultError::AlreadyExists(_))
        ));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "vault file must be private");
            let dir_mode = fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700, "new config directory must be private");
        }
    }

    #[test]
    fn corrupt_file_and_bad_params_do_not_panic() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault.pgv");
        fs::write(&path, b"not json").unwrap();
        assert!(matches!(
            unlock_vault(&path, "password123"),
            Err(VaultError::Corrupt(_))
        ));

        // Huge KDF cost in a crafted file is rejected before allocating memory.
        let env = VaultEnvelope {
            format: VAULT_FORMAT.into(),
            version: 1,
            kdf: "argon2id".into(),
            kdf_params: KdfParams {
                m_cost_kib: 4 * 1024 * 1024,
                t_cost: 3,
                p_cost: 1,
            },
            salt: B64.encode([0u8; 16]),
            nonce: B64.encode([0u8; 24]),
            ciphertext: B64.encode([0u8; 32]),
        };
        fs::write(&path, serde_json::to_vec(&env).unwrap()).unwrap();
        assert!(matches!(
            unlock_vault(&path, "password123"),
            Err(VaultError::Corrupt(_))
        ));
    }

    #[test]
    fn password_rules_and_strength() {
        assert!(password_problem("short").is_some());
        assert!(password_problem("longenough").is_none());
        assert!(password_strength("").0 == 0);
        assert!(password_strength("abcdefgh").0 == 1);
        assert!(password_strength("Correct-Horse-9-Battery").0 >= 3);
    }

    #[test]
    fn debug_redacts_connection_password() {
        let conn = sample_data().connections.remove(0);
        let text = format!("{conn:?}");
        assert!(!text.contains("s3cret-db-pass"));
        assert!(text.contains("<redacted>"));
    }

    #[test]
    fn tilde_expansion() {
        let p = expand_tilde("~/data.db");
        if let Some(home) = dirs::home_dir() {
            assert_eq!(p, home.join("data.db"));
        }
        assert_eq!(expand_tilde("/tmp/x.db"), PathBuf::from("/tmp/x.db"));
    }
}
