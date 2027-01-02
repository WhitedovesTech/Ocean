use std::{
    collections::{HashMap, HashSet},
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use axum::{
    Json,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit, Mac};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::broadcast;

use crate::{
    dpop::{self, DpopError},
    time, wire_names,
};

type HmacSha256 = Hmac<Sha256>;

pub(crate) const SIGNING_SECRET_NAME: &str = "server-signing-key.bin";
const SESSION_TTL_SECS: u64 = 30 * 24 * 60 * 60;
const RENEWABLE_ACCESS_TOKEN_TTL_SECS: u64 = 60 * 60;
const WS_TICKET_TTL_SECS: u64 = 5 * 60;
const PAIRING_ALPHABET: &[u8] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
const MCP_APPROVAL_SUBJECT_PREFIX: &str = "mcp-approval:";
/// The subject of the link the server prints when it starts.
const STARTUP_SUBJECT: &str = "administrative-bootstrap";
const CONNECT_SUBJECT: &str = "cloud-connect";
const DEFAULT_PAIRING_TTL_SECS: u64 = 5 * 60;

pub const LEGACY_SCOPES: &[&str] = &[
    "orchestration:read",
    "orchestration:operate",
    "terminal:operate",
    "review:write",
    "access:read",
    "access:write",
    "relay:read",
    "relay:write",
];

pub const ALL_PERMISSIONS: &[&str] = &[
    "orchestration:read",
    "orchestration:operate",
    "settings:write",
    "providers:manage",
    "environment:maintain",
    "preview:operate",
    "diagnostics:read",
    "terminal:read",
    "terminal:operate",
    "source-control:write",
    "filesystem:read",
    "filesystem:write",
    "relay:read",
    "access:read",
    "access:write",
    "relay:write",
    "relay:configure",
];

const SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS auth_pairing_links (
  id TEXT PRIMARY KEY,
  credential TEXT NOT NULL UNIQUE,
  method TEXT NOT NULL,
  scopes TEXT NOT NULL,
  subject TEXT NOT NULL,
  label TEXT,
  proof_key_thumbprint TEXT,
  requires_connect_approval INTEGER NOT NULL DEFAULT 0,
  requested_client_json TEXT,
  connect_denied INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  consumed_at TEXT,
  revoked_at TEXT
);
CREATE TABLE IF NOT EXISTS auth_sessions (
  session_id TEXT PRIMARY KEY,
  subject TEXT NOT NULL,
  scopes TEXT NOT NULL,
  method TEXT NOT NULL,
  client_label TEXT,
  client_ip_address TEXT,
  client_user_agent TEXT,
  client_device_type TEXT NOT NULL DEFAULT 'unknown',
  client_os TEXT,
  client_browser TEXT,
  client_surface TEXT,
  client_app_version TEXT,
  proof_key_thumbprint TEXT,
  issued_at TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  last_connected_at TEXT,
  revoked_at TEXT
);
CREATE TABLE IF NOT EXISTS auth_connect_devices (
  proof_key_thumbprint TEXT PRIMARY KEY,
  client_json TEXT,
  approved_at TEXT NOT NULL
);
";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionClaims {
    v: u32,
    kind: String,
    sid: String,
    sub: String,
    scopes: Vec<String>,
    method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    jkt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rtc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plk: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rnw: Option<u32>,
    iat: i64,
    exp: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WebSocketClaims {
    v: u32,
    kind: String,
    sid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    aud: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    jkt: Option<String>,
    iat: i64,
    exp: i64,
}

#[derive(Debug, Clone)]
pub enum AuthChange {
    ClientUpserted(Value),
    ClientRemoved(String),
    PairingLinkUpserted(Value),
    PairingLinkRemoved(String),
    ConnectDevicesChanged,
}

struct AuthInner {
    conn: Connection,
    environment_id: String,
    state_dir: PathBuf,
    secrets_dir: PathBuf,
    signing_key: Vec<u8>,
    port: u16,
    consumed_ws_tickets: HashMap<String, i64>,
    connected_sessions: HashMap<String, usize>,
    desktop: Option<DesktopCredential>,
    /// Where the server listens. Loopback until it is told otherwise.
    host: std::net::IpAddr,
}

/// A development server's cookies are named as a local one's, wherever it listens.
fn development() -> bool {
    std::env::var_os("VITE_DEV_SERVER_URL").is_some_and(|url| !url.is_empty())
}

impl AuthInner {
    /// Whether browsers reach this server by addresses other than this computer's.
    fn named_for_network(&self) -> bool {
        !self.host.is_loopback() && !development()
    }
}

const DESKTOP_SUBJECT: &str = "desktop-bootstrap";
/// How long a token the desktop app cannot rotate stays good.
const DESKTOP_TOKEN_TTL_MS: i64 = 24 * 60 * 60 * 1_000;
/// `DESKTOP_BOOTSTRAP_TOKEN_WINDOW_MS`: how often a derived token changes.
const DESKTOP_WINDOW_MS: i64 = 12 * 60 * 60 * 1_000;

/// What the desktop app's own window signs in with. It is never stored.
#[derive(Clone)]
struct DesktopCredential {
    token: String,
    /// With this, the app derives a new token every window and the fixed one is
    /// not accepted.
    secret: Option<String>,
    seeded_at: i64,
}

impl DesktopCredential {
    fn accepts(&self, credential: &str, now: i64) -> bool {
        let same = |expected: &[u8]| {
            expected.len() == credential.len()
                && expected
                    .iter()
                    .zip(credential.bytes())
                    .fold(0, |difference, (a, b)| difference | (a ^ b))
                    == 0
        };
        let Some(secret) = &self.secret else {
            return now < self.seeded_at + DESKTOP_TOKEN_TTL_MS && same(self.token.as_bytes());
        };
        let current = now.div_euclid(DESKTOP_WINDOW_MS);
        (current - 1..=current + 1).any(|window| {
            sign_hex(
                secret.as_bytes(),
                &format!("ocean-desktop-bootstrap:{window}"),
            )
            .is_some_and(|expected| same(expected.as_bytes()))
        })
    }

    /// The grant for `credential`, if it is the app's. It can be spent again:
    /// a reload or an ended session signs in with it once more.
    fn grant(
        &self,
        credential: &str,
        requested_scopes: Option<&[String]>,
        now: i64,
    ) -> Option<Result<ConsumedPairingGrant, AuthFailure>> {
        if !self.accepts(credential, now) {
            return None;
        }
        let scopes: Vec<String> = ALL_PERMISSIONS
            .iter()
            .map(|scope| (*scope).to_string())
            .filter(|scope| requested_scopes.is_none_or(|requested| requested.contains(scope)))
            .collect();
        if scopes.is_empty() {
            return Some(Err(AuthFailure::InvalidRequest("invalid_scope")));
        }
        Some(Ok(ConsumedPairingGrant {
            id: String::new(),
            scopes,
            subject: DESKTOP_SUBJECT.into(),
            method: "desktop-bootstrap".into(),
            label: None,
        }))
    }
}

fn sign_hex(key: &[u8], message: &str) -> Option<String> {
    let mut mac = HmacSha256::new_from_slice(key).ok()?;
    mac.update(message.as_bytes());
    Some(hex_encode(&mac.finalize().into_bytes()))
}

#[derive(Clone)]
pub struct AuthStore {
    inner: Arc<Mutex<AuthInner>>,
    changes: broadcast::Sender<AuthChange>,
}

#[derive(Debug, Clone)]
pub struct VerifiedSession {
    pub session_id: String,
    pub subject: String,
    pub method: String,
    pub expires_at_ms: i64,
    pub scopes: Vec<String>,
    pub permissions: Vec<String>,
    pub proof_key_thumbprint: Option<String>,
    /// The session row holds the deadline, so a renewal of the row moves it.
    /// Otherwise the verified credential's own expiry also applies.
    pub deadline_follows_row: bool,
}

/// What a session's row says now.
#[derive(Debug, Clone)]
pub struct SessionState {
    pub revoked: bool,
    pub expires_at_ms: i64,
    pub subject: String,
    pub scopes: Vec<String>,
}

impl VerifiedSession {
    /// Servers never expand legacy parents; missing permission denies access.
    pub fn has_permission(&self, required: &str) -> bool {
        self.permissions.iter().any(|p| p == required)
    }
}

#[derive(Debug, Clone)]
pub enum AuthFailure {
    MissingCredential,
    InvalidCredential,
    ExpiredSession,
    RevokedSession,
    Dpop(DpopError),
    InvalidRequest(&'static str),
    ScopeRequired(&'static str),
    CurrentSessionRevokeForbidden,
    ConnectApprovalPending,
    Internal(String),
}

impl std::fmt::Display for AuthFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingCredential => f.write_str("missing credential"),
            Self::InvalidCredential => f.write_str("invalid credential"),
            Self::ExpiredSession => f.write_str("session expired"),
            Self::RevokedSession => f.write_str("session revoked"),
            Self::Dpop(err) => write!(f, "dpop failure: {}", err.wire_reason()),
            Self::InvalidRequest(reason) => write!(f, "invalid request: {reason}"),
            Self::ScopeRequired(scope) => write!(f, "missing scope: {scope}"),
            Self::CurrentSessionRevokeForbidden => f.write_str("cannot revoke current session"),
            Self::ConnectApprovalPending => f.write_str("connect approval pending"),
            Self::Internal(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for AuthFailure {}

fn legacy_parent_scope(permission: &str) -> &str {
    match permission {
        "filesystem:read" | "diagnostics:read" => "orchestration:read",
        "settings:write"
        | "providers:manage"
        | "environment:maintain"
        | "preview:operate"
        | "source-control:write"
        | "filesystem:write" => "orchestration:operate",
        "terminal:read" => "terminal:operate",
        "relay:configure" => "relay:write",
        other => other,
    }
}

fn filter_legacy_scopes(permissions: &[String]) -> Vec<String> {
    permissions
        .iter()
        .filter(|p| LEGACY_SCOPES.contains(&p.as_str()))
        .cloned()
        .collect()
}

pub fn scope_required_error(required_permission: &str) -> Value {
    let required_scope = legacy_parent_scope(required_permission);
    json!({
        "_tag": "EnvironmentAuthorizationError",
        "requiredScope": required_scope,
        "requiredPermission": required_permission,
        "message": format!("The authenticated token is missing required scope: {required_permission}.")
    })
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn format_ms_iso(ms: i64) -> String {
    let clamped = ms.max(0) as u64;
    time::format_iso_utc(clamped / 1_000, (clamped % 1_000) as u32)
}

fn parse_iso_ms(iso: &str) -> Option<i64> {
    // Parse YYYY-MM-DDTHH:MM:SS(.fff)?Z without pulling in chrono.
    let s = iso.trim();
    let (date_part, rest) = s.split_once('T')?;
    let time_part = rest.strip_suffix('Z')?;
    let mut d = date_part.split('-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: u32 = d.next()?.parse().ok()?;
    let day: u32 = d.next()?.parse().ok()?;
    let (hms, frac) = match time_part.split_once('.') {
        Some((h, f)) => (h, f),
        None => (time_part, "0"),
    };
    let mut t = hms.split(':');
    let hour: i64 = t.next()?.parse().ok()?;
    let min: i64 = t.next()?.parse().ok()?;
    let sec: i64 = t.next()?.parse().ok()?;
    let millis_str = if frac.len() >= 3 { &frac[..3] } else { frac };
    let mut millis: i64 = millis_str.parse().ok()?;
    if millis_str.len() == 1 {
        millis *= 100;
    } else if millis_str.len() == 2 {
        millis *= 10;
    }
    let days = days_from_civil(year, month, day);
    Some((((days * 86_400) + hour * 3_600 + min * 60 + sec) * 1_000) + millis)
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

fn sha256_hex_12(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    hex_encode(&digest[..6])
}

fn sign_payload(key: &[u8], encoded_payload: &str) -> Result<String, AuthFailure> {
    let mut mac =
        HmacSha256::new_from_slice(key).map_err(|e| AuthFailure::Internal(e.to_string()))?;
    mac.update(encoded_payload.as_bytes());
    Ok(URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes()))
}

fn verify_signature(key: &[u8], encoded_payload: &str, signature: &str) -> bool {
    let (Ok(mut mac), Ok(signature)) = (
        HmacSha256::new_from_slice(key),
        URL_SAFE_NO_PAD.decode(signature),
    ) else {
        return false;
    };
    mac.update(encoded_payload.as_bytes());
    mac.verify_slice(&signature).is_ok()
}

fn load_or_create_signing_key(
    secrets_dir: &Path,
) -> Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync>> {
    Ok(load_or_create_secret_key(secrets_dir, SIGNING_SECRET_NAME)?)
}

#[cfg(windows)]
fn validate_windows_key_handle(
    file: &fs::File,
    directory: bool,
    require_protected: bool,
) -> io::Result<(u64, u64)> {
    let information = winapi_util::file::information(file)?;
    if !winapi_util::file::typ(file)?.is_disk()
        || information.file_attributes() & 0x400 != 0
        || (information.file_attributes() & 0x10 != 0) != directory
        || (!directory && information.number_of_links() != 1)
        || information.file_index() == 0
    {
        return Err(io::Error::other("invalid secret file identity"));
    }
    if !ocean_windows::volume_supports_acls(file)? {
        return Err(io::Error::other("secret volume does not support ACLs"));
    }
    ocean_windows::validate_acl(file, require_protected)?;
    Ok((information.volume_serial_number(), information.file_index()))
}

/// Opens the key folder without changing it. The returned handle keeps the
/// folder from being renamed or replaced while a key inside it is used.
#[cfg(windows)]
fn open_key_folder(secrets_dir: &Path) -> io::Result<fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    const NO_FOLLOW: u32 = 0x0020_0000;
    const DIRECTORY: u32 = 0x0200_0000;
    const SHARE_READ_WRITE: u32 = 0x0000_0003;
    let folder = OpenOptions::new()
        .read(true)
        .custom_flags(DIRECTORY | NO_FOLLOW)
        .share_mode(SHARE_READ_WRITE)
        .open(secrets_dir)?;
    validate_windows_key_handle(&folder, true, true)?;
    Ok(folder)
}

#[cfg(windows)]
fn read_key_file(path: &Path) -> io::Result<(Vec<u8>, (u64, u64))> {
    use std::io::Read;
    use std::os::windows::fs::OpenOptionsExt;
    const NO_FOLLOW: u32 = 0x0020_0000;
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(NO_FOLLOW)
        .open(path)?;
    let identity = validate_windows_key_handle(&file, false, true)?;
    let mut bytes = Vec::new();
    Read::by_ref(&mut file).take(33).read_to_end(&mut bytes)?;
    if bytes.len() != 32 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid secret key length",
        ));
    }
    Ok((bytes, identity))
}

/// Reads an existing key. Nothing is created and no permission is changed.
#[cfg(windows)]
pub(crate) fn read_secret_key(secrets_dir: &Path, name: &str) -> io::Result<Vec<u8>> {
    let _folder = open_key_folder(secrets_dir)?;
    read_key_file(&secrets_dir.join(name)).map(|(key, _)| key)
}

#[cfg(windows)]
pub(crate) fn load_or_create_secret_key(secrets_dir: &Path, name: &str) -> io::Result<Vec<u8>> {
    // The server's private root already exists; this is for other callers.
    if let Some(parent) = secrets_dir.parent() {
        fs::create_dir_all(parent)?;
    }
    match ocean_windows::create_protected_directory(secrets_dir) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let _folder = open_key_folder(secrets_dir)?;
    let final_path = secrets_dir.join(name);
    match read_key_file(&final_path) {
        Ok((key, _)) => return Ok(key),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let mut key = vec![0u8; 32];
    getrandom::fill(&mut key).map_err(io::Error::other)?;
    let temp_path = secrets_dir.join(format!(
        "{name}.{}.tmp",
        random_uuid_v4().map_err(io::Error::other)?
    ));
    let mut file = ocean_windows::create_protected_file(&temp_path)?;
    let result = (|| -> io::Result<Vec<u8>> {
        let identity = validate_windows_key_handle(&file, false, true)?;
        file.write_all(&key)?;
        file.sync_all()?;
        // One step from the temporary name to the final name, so a reader
        // never sees two names and an interruption leaves no partial key.
        match ocean_windows::rename_no_replace(&temp_path, &final_path) {
            Ok(()) => {
                let (published, final_identity) = read_key_file(&final_path)?;
                if identity != final_identity || published != key {
                    return Err(io::Error::other("secret publication changed"));
                }
                Ok(published)
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                read_key_file(&final_path).map(|(existing, _)| existing)
            }
            Err(error) => Err(error),
        }
    })();
    drop(file);
    match fs::remove_file(&temp_path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    result
}

#[cfg(not(windows))]
fn ensure_private_secrets_dir(secrets_dir: &Path) -> io::Result<()> {
    fs::create_dir_all(secrets_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(secrets_dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(not(windows))]
pub(crate) fn read_secret_key(secrets_dir: &Path, name: &str) -> io::Result<Vec<u8>> {
    let path = secrets_dir.join(name);
    let meta = fs::symlink_metadata(&path)?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "secret key is not a regular file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if meta.nlink() != 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "secret key has multiple hard links",
            ));
        }
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "secret key permissions are too open",
            ));
        }
    }
    let key = fs::read(path)?;
    if key.len() != 32 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid secret key length",
        ));
    }
    Ok(key)
}

#[cfg(not(windows))]
pub(crate) fn load_or_create_secret_key(secrets_dir: &Path, name: &str) -> io::Result<Vec<u8>> {
    ensure_private_secrets_dir(secrets_dir)?;
    let key_path = secrets_dir.join(name);
    let read_key = || -> io::Result<Vec<u8>> { read_secret_key(secrets_dir, name) };
    match read_key() {
        Ok(key) => return Ok(key),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let mut key = vec![0u8; 32];
    getrandom::fill(&mut key).map_err(io::Error::other)?;
    let temp_path = secrets_dir.join(format!(
        "{name}.{}.tmp",
        random_uuid_v4().map_err(io::Error::other)?
    ));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(&temp_path)?;
    let result = (|| -> io::Result<Vec<u8>> {
        let mut file = file;
        file.write_all(&key)?;
        file.sync_all()?;
        drop(file);
        match fs::hard_link(&temp_path, &key_path) {
            Ok(()) => Ok(key),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => read_key(),
            Err(error) => Err(error),
        }
    })();
    let cleanup = fs::remove_file(&temp_path);
    match (result, cleanup) {
        (Err(error), _) | (Ok(_), Err(error)) => Err(error),
        (Ok(key), Ok(())) => Ok(key),
    }
}

fn load_or_create_environment_id(
    state_dir: &Path,
    preferred: Option<String>,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    if let Some(id) = preferred {
        return Ok(id);
    }
    let path = state_dir.join("environment-id");
    match fs::read_to_string(&path) {
        Ok(text) if !text.trim().is_empty() => return Ok(text.trim().to_string()),
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let id = random_uuid_v4()?;
    let temp = state_dir.join("environment-id.tmp");
    fs::write(&temp, format!("{id}\n"))?;
    fs::rename(&temp, &path)?;
    Ok(id)
}

pub struct OAuthTokenExchangeInput<'a> {
    pub grant_type: &'a str,
    pub subject_token: &'a str,
    pub subject_token_type: &'a str,
    pub requested_token_type: &'a str,
    pub scope: Option<&'a str>,
    pub client_label: Option<&'a str>,
    pub client_device_type: Option<&'a str>,
    pub client_os: Option<&'a str>,
    pub request_url: &'a str,
}

impl AuthStore {
    /// Opens SQLite auth tables on a writable DB copy (never modifying orchestration tables).
    /// Reads/creates `secrets/server-signing-key.bin` so Node and Rust share signed tokens.
    pub fn open_sqlite(
        db_path: Option<&Path>,
        state_dir: PathBuf,
        port: u16,
        preferred_environment_id: Option<String>,
        explicit_pairing_token: Option<String>,
    ) -> Result<(Self, String, String), Box<dyn std::error::Error + Send + Sync>> {
        let (store, environment_id) =
            Self::open_tables(db_path, state_dir, port, preferred_environment_id)?;
        let pairing_token = match explicit_pairing_token {
            Some(token) => token,
            None => random_pairing_token(12)?,
        };
        let now = now_ms();
        let created_iso = format_ms_iso(now);
        let expires_iso = format_ms_iso(now + (DEFAULT_PAIRING_TTL_SECS as i64) * 1_000);
        let scopes_json = serde_json::to_string(ALL_PERMISSIONS)?;
        let link_id = random_uuid_v4()?;
        store
            .inner
            .lock()
            .map_err(|_| "the authentication store is unusable")?
            .conn
            .execute(
                "INSERT INTO auth_pairing_links
                 (id, credential, method, scopes, subject, label, proof_key_thumbprint, requires_connect_approval, created_at, expires_at)
                 VALUES (?1, ?2, 'one-time-token', ?3, 'administrative-bootstrap', NULL, NULL, 0, ?4, ?5)",
                params![link_id, pairing_token, scopes_json, created_iso, expires_iso],
            )?;
        Ok((store, environment_id, pairing_token))
    }

    /// The store of a server the desktop app started: its window signs in with
    /// the app's credential, and no pairing link is made at start.
    pub fn open_for_desktop(
        db_path: &Path,
        state_dir: PathBuf,
        port: u16,
        token: String,
        secret: Option<String>,
    ) -> Result<(Self, String), Box<dyn std::error::Error + Send + Sync>> {
        let (store, environment_id) = Self::open_tables(Some(db_path), state_dir, port, None)?;
        store
            .inner
            .lock()
            .map_err(|_| "the authentication store is unusable")?
            .desktop = Some(DesktopCredential {
            token,
            secret,
            seeded_at: now_ms(),
        });
        Ok((store, environment_id))
    }

    fn open_tables(
        db_path: Option<&Path>,
        state_dir: PathBuf,
        port: u16,
        preferred_environment_id: Option<String>,
    ) -> Result<(Self, String), Box<dyn std::error::Error + Send + Sync>> {
        // Both are checked before the database is opened, so a refused key
        // layout leaves no new tables or grants behind.
        let secrets_dir = state_dir.join("secrets");
        let signing_key = load_or_create_signing_key(&secrets_dir)?;
        let environment_id = load_or_create_environment_id(&state_dir, preferred_environment_id)?;

        let conn = match db_path {
            Some(path) => Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?,
            None => Connection::open_in_memory()?,
        };
        let _ = conn.busy_timeout(std::time::Duration::from_millis(500));
        conn.execute_batch(SCHEMA_SQL)?;

        let (changes, _rx) = broadcast::channel(128);
        let store = Self {
            inner: Arc::new(Mutex::new(AuthInner {
                conn,
                environment_id: environment_id.clone(),
                state_dir,
                secrets_dir,
                signing_key,
                port,
                consumed_ws_tickets: HashMap::new(),
                connected_sessions: HashMap::new(),
                desktop: None,
                host: std::net::Ipv4Addr::LOCALHOST.into(),
            })),
            changes,
        };
        Ok((store, environment_id))
    }

    pub fn set_port(&self, port: u16) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.port = port;
        }
    }

    /// Node's `resolveServerAuthPolicy`: a server others can reach names its
    /// policy, sign-in methods and cookie for that.
    pub fn set_listen_host(&self, host: std::net::IpAddr) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.host = host;
        }
    }

    /// The addresses other devices reach this server at; none for a local one.
    pub fn direct_endpoints(&self) -> Value {
        let Ok((host, port)) = self.inner.lock().map(|g| (g.host, g.port)) else {
            return json!([]);
        };
        crate::direct_endpoints::bound(host, port)
    }

    pub fn environment_id(&self) -> String {
        self.inner
            .lock()
            .map(|g| g.environment_id.clone())
            .unwrap_or_default()
    }

    pub fn cookie_name(&self) -> String {
        self.inner
            .lock()
            .map(|g| {
                // As Node names them: the desktop app's cookie by its port only.
                if g.desktop.is_some() {
                    return format!("{}_{}", wire_names::SESSION_COOKIE_PREFIX, g.port);
                }
                // A server others reach keeps its name when its port changes.
                if g.named_for_network() {
                    let hash = sha256_hex_12(&g.environment_id);
                    return format!("{}_{}", wire_names::SESSION_COOKIE_PREFIX, hash);
                }
                let hash = sha256_hex_12(&g.state_dir.to_string_lossy());
                format!("{}_{}_{}", wire_names::SESSION_COOKIE_PREFIX, g.port, hash)
            })
            .unwrap_or_else(|_| wire_names::SESSION_COOKIE_PREFIX.to_string())
    }

    pub fn subscribe_changes(&self) -> broadcast::Receiver<AuthChange> {
        self.changes.subscribe()
    }

    pub fn descriptor(&self) -> Value {
        let (desktop, network) = self.inner.lock().map_or((false, false), |g| {
            (g.desktop.is_some(), !g.host.is_loopback())
        });
        let (policy, bootstrap): (&str, &[&str]) = match (network, desktop) {
            (true, true) => ("remote-reachable", &["desktop-bootstrap", "one-time-token"]),
            (true, false) => ("remote-reachable", &["one-time-token"]),
            (false, true) => ("desktop-managed-local", &["desktop-bootstrap"]),
            (false, false) => ("loopback-browser", &["one-time-token"]),
        };
        json!({
            "policy": policy,
            "bootstrapMethods": bootstrap,
            "sessionMethods": [
                "browser-session-cookie",
                "bearer-access-token",
                "dpop-access-token"
            ],
            "sessionCookieName": self.cookie_name(),
            "serverUpdateScope": "environment:maintain"
        })
    }

    pub fn get_session_state(&self, headers: &HeaderMap) -> Value {
        let auth = self.descriptor();
        match self.authenticate_headers(headers, "GET", "/api/auth/session") {
            Ok(session) => json!({
                "authenticated": true,
                "scopes": session.scopes,
                "permissions": session.permissions,
                "sessionMethod": session.method,
                "sessionId": session.session_id,
                "expiresAt": format_ms_iso(session.expires_at_ms),
                "auth": auth
            }),
            Err(_) => json!({
                "authenticated": false,
                "auth": auth
            }),
        }
    }

    pub fn exchange_browser_session(
        &self,
        credential: &str,
        existing_headers: &HeaderMap,
        is_https: bool,
    ) -> Result<(Value, HeaderValue), AuthFailure> {
        let trimmed = credential.trim();
        if trimmed.is_empty() {
            return Err(AuthFailure::MissingCredential);
        }
        let cookie_name = self.cookie_name();
        let previous_cookie = self.session_cookie(existing_headers).or_else(|| {
            (!existing_headers.contains_key(header::AUTHORIZATION))
                .then(|| self.legacy_cookie(existing_headers))
                .flatten()
        });

        let (
            token,
            session_id,
            expires_at_ms,
            scopes,
            permissions,
            upsert_event,
            removed_id,
            link_id,
        ) = {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| AuthFailure::InvalidCredential)?;
            let now = now_ms();
            let now_iso = format_ms_iso(now);

            let signing_key = guard.signing_key.clone();
            let desktop = guard
                .desktop
                .as_ref()
                .and_then(|desktop| desktop.grant(trimmed, None, now));
            let tx = guard
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|e| AuthFailure::Internal(e.to_string()))?;
            let grant = match desktop {
                Some(grant) => grant?,
                None => try_consume_pairing_link(&tx, trimmed, None, None, &now_iso, now)?,
            };
            let granted_scopes = grant.scopes;

            let mut removed_id = None;
            if let Some(prev_tok) = previous_cookie {
                let previous = decode_session_claims(&signing_key, &prev_tok)
                    .and_then(|claims| verify_session_row_in_conn(&tx, &claims, now));
                let prev_session = match previous {
                    Ok(session) => Some(session),
                    Err(error @ AuthFailure::Internal(_)) => return Err(error),
                    Err(_) => None,
                };
                if let Some(prev_session) =
                    prev_session.filter(|session| session.method == "browser-session-cookie")
                {
                    tx.execute(
                    "UPDATE auth_sessions SET revoked_at = ?1 WHERE session_id = ?2 AND revoked_at IS NULL",
                    params![now_iso, prev_session.session_id],
                ).map_err(|e| AuthFailure::Internal(e.to_string()))?;
                    removed_id = Some(prev_session.session_id);
                }
            }

            let session_id = random_uuid_v4().map_err(|_| AuthFailure::InvalidCredential)?;
            let expires_at_ms = now.saturating_add((SESSION_TTL_SECS as i64) * 1_000);
            let expires_iso = format_ms_iso(expires_at_ms);
            let scopes_json = serde_json::to_string(&granted_scopes)
                .map_err(|e| AuthFailure::Internal(e.to_string()))?;
            let client = client_metadata(existing_headers, &Presented::default());
            tx.execute(
                "INSERT INTO auth_sessions
                     (session_id, subject, scopes, method, client_ip_address, client_user_agent,
                      client_device_type, client_os, client_browser, issued_at, expires_at, client_label)
                     VALUES (?1, ?2, ?3, 'browser-session-cookie', ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    session_id,
                    grant.subject,
                    scopes_json,
                    client.ip_address,
                    client.user_agent,
                    client.device_type,
                    client.os,
                    client.browser,
                    now_iso,
                    expires_iso,
                    grant.label
                ],
            )
            .map_err(|e| AuthFailure::Internal(e.to_string()))?;

            let claims = SessionClaims {
                v: 1,
                kind: "session".into(),
                sid: session_id.clone(),
                sub: grant.subject.clone(),
                scopes: granted_scopes.clone(),
                method: "browser-session-cookie".into(),
                jkt: None,
                rtc: None,
                plk: None,
                rnw: None,
                iat: now,
                exp: expires_at_ms,
            };
            let token = sign_claims(&signing_key, &claims)?;
            let scopes = filter_legacy_scopes(&granted_scopes);
            tx.commit()
                .map_err(|e| AuthFailure::Internal(e.to_string()))?;
            if let Some(id) = &removed_id {
                guard.connected_sessions.remove(id);
            }
            let upsert = active_session(&guard.conn, &session_id, &guard.connected_sessions);
            (
                token,
                session_id,
                expires_at_ms,
                scopes,
                granted_scopes,
                upsert,
                removed_id,
                grant.id,
            )
        };

        if !link_id.is_empty() {
            let _ = self.changes.send(AuthChange::PairingLinkRemoved(link_id));
        }
        if let Some(prev) = removed_id {
            let _ = self.changes.send(AuthChange::ClientRemoved(prev));
        }
        if let Some(upsert) = upsert_event {
            let _ = self.changes.send(AuthChange::ClientUpserted(upsert));
        }

        let cookie_header = session_cookie_header(&cookie_name, &token, expires_at_ms, is_https)
            .ok_or(AuthFailure::InvalidCredential)?;

        let _ = session_id;
        let body = json!({
            "authenticated": true,
            "scopes": scopes,
            "permissions": permissions,
            "sessionMethod": "browser-session-cookie",
            "expiresAt": format_ms_iso(expires_at_ms)
        });
        Ok((body, cookie_header))
    }

    pub fn exchange_oauth_token(
        &self,
        input: &OAuthTokenExchangeInput<'_>,
        headers: &HeaderMap,
    ) -> Result<Value, AuthFailure> {
        let OAuthTokenExchangeInput {
            grant_type,
            subject_token,
            subject_token_type,
            requested_token_type,
            scope: scope_param,
            client_label,
            client_device_type,
            client_os,
            request_url,
        } = *input;
        if grant_type != wire_names::TOKEN_EXCHANGE_GRANT_TYPE
            || requested_token_type != wire_names::ACCESS_TOKEN_TYPE
        {
            return Err(AuthFailure::InvalidRequest("invalid_command"));
        }

        let requested_scopes: Option<Vec<String>> = match scope_param {
            None => None,
            Some(raw) => {
                let parsed: Vec<String> = raw
                    .split_whitespace()
                    .filter(|s| *s != "review:write" && ALL_PERMISSIONS.contains(s))
                    .map(ToOwned::to_owned)
                    .collect();
                if parsed.is_empty() {
                    return Err(AuthFailure::InvalidRequest("invalid_scope"));
                }
                Some(parsed)
            }
        };

        let dpop_header = headers.get("dpop").and_then(|v| v.to_str().ok());
        let verified_dpop = match dpop_header {
            Some(proof) => Some(
                dpop::verify_dpop_proof(
                    Some(proof),
                    "POST",
                    request_url,
                    now_ms() / 1_000,
                    None,
                    None,
                )
                .map_err(AuthFailure::Dpop)?,
            ),
            None => None,
        };

        let mut guard = self
            .inner
            .lock()
            .map_err(|_| AuthFailure::InvalidCredential)?;
        let now = now_ms();
        let now_iso = format_ms_iso(now);

        if subject_token_type == wire_names::ACCESS_TOKEN_TYPE {
            if requested_scopes.is_some() {
                return Err(AuthFailure::InvalidRequest("invalid_scope"));
            }
            let Some(proof) = verified_dpop else {
                return Err(AuthFailure::Dpop(DpopError::MissingProof));
            };
            let claims = decode_session_claims(&guard.signing_key, subject_token)?;
            if claims.rnw != Some(1) || claims.jkt.as_deref() != Some(proof.thumbprint.as_str()) {
                return Err(AuthFailure::InvalidCredential);
            }
            let row = read_session_row(&guard.conn, &claims.sid)?
                .ok_or(AuthFailure::InvalidCredential)?;
            if row.revoked_at.is_some() {
                return Err(AuthFailure::RevokedSession);
            }
            if parse_iso_ms(&row.expires_at).is_none_or(|exp| exp <= now) {
                return Err(AuthFailure::ExpiredSession);
            }
            dpop::consume_replay_marker(&guard.secrets_dir, &proof).map_err(AuthFailure::Dpop)?;
            let new_token_exp =
                now.saturating_add((RENEWABLE_ACCESS_TOKEN_TTL_SECS as i64) * 1_000);
            let new_row_exp = format_ms_iso(now.saturating_add((SESSION_TTL_SECS as i64) * 1_000));
            let changed = guard
                .conn
                .execute(
                    "UPDATE auth_sessions SET expires_at = ?1 WHERE session_id = ?2 AND revoked_at IS NULL AND expires_at > ?3",
                    params![new_row_exp, claims.sid, now_iso],
                )
                .map_err(|e| AuthFailure::Internal(e.to_string()))?;
            if changed == 0 {
                return Err(AuthFailure::InvalidCredential);
            }
            let next_claims = SessionClaims {
                iat: now,
                exp: new_token_exp,
                scopes: row.scopes.clone(),
                ..claims
            };
            let access_token = sign_claims(&guard.signing_key, &next_claims)?;
            return Ok(json!({
                "access_token": access_token,
                "issued_token_type": wire_names::ACCESS_TOKEN_TYPE,
                "token_type": "DPoP",
                "expires_in": RENEWABLE_ACCESS_TOKEN_TTL_SECS,
                "scope": row.scopes.join(" ")
            }));
        }

        if subject_token_type != wire_names::BOOTSTRAP_TOKEN_TYPE {
            return Err(AuthFailure::InvalidRequest("invalid_command"));
        }

        let signing_key = guard.signing_key.clone();
        let secrets_dir = guard.secrets_dir.clone();
        let desktop = guard.desktop.as_ref().and_then(|desktop| {
            desktop.grant(subject_token.trim(), requested_scopes.as_deref(), now)
        });
        let tx = guard
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| AuthFailure::Internal(e.to_string()))?;
        let jkt = verified_dpop.as_ref().map(|p| p.thumbprint.as_str());
        let grant = match desktop {
            Some(grant) => grant?,
            None => try_consume_pairing_link(
                &tx,
                subject_token.trim(),
                jkt,
                requested_scopes.as_deref(),
                &now_iso,
                now,
            )?,
        };
        let remember_device = jkt.filter(|_| grant.subject == CONNECT_SUBJECT);
        let trusted_device = remember_device.is_some();
        if let Some(thumbprint) = remember_device {
            let client = json!({"deviceType": client_device_type.unwrap_or("unknown")});
            tx.execute(
                "INSERT INTO auth_connect_devices (proof_key_thumbprint, client_json, approved_at)
                 VALUES (?1, ?2, ?3) ON CONFLICT (proof_key_thumbprint) DO NOTHING",
                params![thumbprint, client.to_string(), now_iso],
            )
            .map_err(|e| AuthFailure::Internal(e.to_string()))?;
        }
        let renewable = verified_dpop.is_some()
            && grant.method == "one-time-token"
            && grant.subject == "one-time-token";
        let granted_scopes = grant.scopes;
        let is_dpop = verified_dpop.is_some();
        let method = if is_dpop {
            "dpop-access-token"
        } else {
            "bearer-access-token"
        };
        let token_ttl_secs = if is_dpop {
            RENEWABLE_ACCESS_TOKEN_TTL_SECS
        } else {
            SESSION_TTL_SECS
        };
        let session_id = random_uuid_v4().map_err(|_| AuthFailure::InvalidCredential)?;
        let token_exp_ms = now.saturating_add((token_ttl_secs as i64) * 1_000);
        let row_exp_ms = now.saturating_add(
            (if is_dpop && !renewable {
                token_ttl_secs
            } else {
                SESSION_TTL_SECS
            } as i64)
                * 1_000,
        );
        let row_exp_iso = format_ms_iso(row_exp_ms);
        let scopes_json = serde_json::to_string(&granted_scopes)
            .map_err(|e| AuthFailure::Internal(e.to_string()))?;
        let client = client_metadata(
            headers,
            &Presented {
                device_type: client_device_type,
                os: client_os,
            },
        );
        // A new desktop window replaces the sessions the app signed in before.
        let replaced: Vec<String> = if grant.method == "desktop-bootstrap" {
            tx.prepare(
                "UPDATE auth_sessions SET revoked_at = ?1
                 WHERE subject = ?2 AND method = ?3 AND revoked_at IS NULL AND expires_at > ?1
                 RETURNING session_id",
            )
            .and_then(|mut statement| {
                statement
                    .query_map(params![now_iso, grant.subject, method], |row| row.get(0))?
                    .collect()
            })
            .map_err(|e| AuthFailure::Internal(e.to_string()))?
        } else {
            Vec::new()
        };
        tx
            .execute(
                "INSERT INTO auth_sessions
                 (session_id, subject, scopes, method, client_label, client_device_type, client_os, proof_key_thumbprint, issued_at, expires_at, client_ip_address, client_user_agent, client_browser)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    session_id,
                    grant.subject,
                    scopes_json,
                    method,
                    grant.label.as_deref().or(client_label),
                    client.device_type,
                    client.os,
                    jkt,
                    now_iso,
                    row_exp_iso,
                    client.ip_address,
                    client.user_agent,
                    client.browser
                ],
            )
            .map_err(|e| AuthFailure::Internal(e.to_string()))?;

        let claims = SessionClaims {
            v: 1,
            kind: "session".into(),
            sid: session_id.clone(),
            sub: grant.subject.clone(),
            scopes: granted_scopes.clone(),
            method: method.into(),
            jkt: jkt.map(ToOwned::to_owned),
            rtc: None,
            plk: None,
            rnw: renewable.then_some(1),
            iat: now,
            exp: token_exp_ms,
        };
        let access_token = sign_claims(&signing_key, &claims)?;
        if let Some(proof) = &verified_dpop {
            dpop::consume_replay_marker(&secrets_dir, proof).map_err(AuthFailure::Dpop)?;
        }
        tx.commit()
            .map_err(|e| AuthFailure::Internal(e.to_string()))?;
        let upsert = active_session(&guard.conn, &session_id, &guard.connected_sessions);
        drop(guard);

        if !grant.id.is_empty() {
            let _ = self.changes.send(AuthChange::PairingLinkRemoved(grant.id));
        }
        for session_id in replaced {
            let _ = self.changes.send(AuthChange::ClientRemoved(session_id));
        }
        if let Some(upsert) = upsert {
            let _ = self.changes.send(AuthChange::ClientUpserted(upsert));
        }
        if trusted_device {
            let _ = self.changes.send(AuthChange::ConnectDevicesChanged);
        }

        Ok(json!({
            "access_token": access_token,
            "issued_token_type": wire_names::ACCESS_TOKEN_TYPE,
            "token_type": if is_dpop { "DPoP" } else { "Bearer" },
            "expires_in": token_ttl_secs,
            "scope": granted_scopes.join(" ")
        }))
    }

    pub fn issue_pairing_credential(
        &self,
        caller: &VerifiedSession,
        scopes: Option<&[String]>,
        label: Option<&str>,
        ttl_secs: Option<u64>,
        proof_key_thumbprint: Option<&str>,
    ) -> Result<Value, AuthFailure> {
        if !caller.has_permission("access:write") {
            return Err(AuthFailure::ScopeRequired("access:write"));
        }
        let delegated: Vec<String> = match scopes {
            Some(list) => list.to_vec(),
            None => ALL_PERMISSIONS
                .iter()
                .filter(|s| **s != "relay:configure")
                .map(|s| (*s).to_string())
                .collect(),
        };
        let unique: HashSet<&str> = delegated.iter().map(String::as_str).collect();
        if delegated.is_empty() || unique.len() != delegated.len() {
            return Err(AuthFailure::InvalidRequest("invalid_scope"));
        }
        for scope in &delegated {
            if !caller.has_permission(scope) {
                let static_scope = ALL_PERMISSIONS
                    .iter()
                    .copied()
                    .find(|s| *s == scope.as_str())
                    .unwrap_or("access:write");
                return Err(AuthFailure::ScopeRequired(static_scope));
            }
        }
        let id = random_uuid_v4().map_err(|_| AuthFailure::InvalidCredential)?;
        let credential = random_pairing_token(12).map_err(|_| AuthFailure::InvalidCredential)?;
        let now = now_ms();
        let created_iso = format_ms_iso(now);
        let ttl = ttl_secs
            .unwrap_or(DEFAULT_PAIRING_TTL_SECS)
            .clamp(30, 86_400);
        let expires_iso = format_ms_iso(now.saturating_add((ttl as i64) * 1_000));
        let scopes_json =
            serde_json::to_string(&delegated).map_err(|e| AuthFailure::Internal(e.to_string()))?;

        let guard = self
            .inner
            .lock()
            .map_err(|_| AuthFailure::InvalidCredential)?;
        guard
            .conn
            .execute(
                "INSERT INTO auth_pairing_links
                 (id, credential, method, scopes, subject, label, proof_key_thumbprint, requires_connect_approval, created_at, expires_at)
                 VALUES (?1, ?2, 'one-time-token', ?3, 'one-time-token', ?4, ?5, 0, ?6, ?7)",
                params![id, credential, scopes_json, label, proof_key_thumbprint, created_iso, expires_iso],
            )
            .map_err(|e| AuthFailure::Internal(e.to_string()))?;
        drop(guard);

        let mut summary = json!({
            "id": id,
                        "subject": "one-time-token",
            "createdAt": created_iso,
            "expiresAt": expires_iso
        });
        scope_response(&mut summary, json!(delegated));
        if let Some(l) = label
            && let Some(obj) = summary.as_object_mut()
        {
            obj.insert("label".to_string(), json!(l));
        }
        let _ = self.changes.send(AuthChange::PairingLinkUpserted(summary));

        let mut body = json!({
            "id": id,
            "credential": credential,
            "expiresAt": expires_iso
        });
        if let Some(l) = label
            && let Some(obj) = body.as_object_mut()
        {
            obj.insert("label".to_string(), json!(l));
        }
        Ok(body)
    }

    pub fn revoke_pairing_link(
        &self,
        caller: &VerifiedSession,
        id: &str,
    ) -> Result<bool, AuthFailure> {
        if !caller.has_permission("access:write") {
            return Err(AuthFailure::ScopeRequired("access:write"));
        }
        let now_iso = format_ms_iso(now_ms());
        let changed = {
            let guard = self
                .inner
                .lock()
                .map_err(|_| AuthFailure::InvalidCredential)?;
            guard
                .conn
                .execute(
                    // Revoking a waiting request is a denial. An approved one is answered:
                    // denying it now would leave the device trusted.
                    "UPDATE auth_pairing_links
                     SET revoked_at = ?1, connect_denied = requires_connect_approval
                     WHERE id = ?2 AND revoked_at IS NULL AND consumed_at IS NULL
                       AND NOT (requires_connect_approval = 1 AND proof_key_thumbprint IS NOT NULL
                         AND proof_key_thumbprint IN
                           (SELECT proof_key_thumbprint FROM auth_connect_devices))",
                    params![now_iso, id],
                )
                .map_err(|e| AuthFailure::Internal(e.to_string()))?
        };
        if changed > 0 {
            let _ = self
                .changes
                .send(AuthChange::PairingLinkRemoved(id.to_string()));
        }
        Ok(changed > 0)
    }

    pub fn revoke_client_session(
        &self,
        caller: &VerifiedSession,
        target_session_id: &str,
    ) -> Result<bool, AuthFailure> {
        if !caller.has_permission("access:write") {
            return Err(AuthFailure::ScopeRequired("access:write"));
        }
        if caller.session_id == target_session_id {
            return Err(AuthFailure::CurrentSessionRevokeForbidden);
        }
        let now_iso = format_ms_iso(now_ms());
        let (changed, removed_ids, link_ids, trust_removed) = {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| AuthFailure::InvalidCredential)?;
            let tx = guard
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|e| AuthFailure::Internal(e.to_string()))?;
            let target_key = session_proof_key(&tx, target_session_id)?;
            let caller_key = session_proof_key(&tx, &caller.session_id)?;
            let (changed, removed_ids, link_ids, trust_removed) = if let Some(key) = target_key
                .as_deref()
                .filter(|key| Some(*key) != caller_key.as_deref())
            {
                let (trust_removed, links, sessions) =
                    revoke_device_in_transaction(&tx, key, &now_iso)?;
                (
                    trust_removed || !sessions.is_empty(),
                    sessions,
                    links,
                    trust_removed,
                )
            } else {
                let count = tx.execute(
                    "UPDATE auth_sessions SET revoked_at = ?1 WHERE session_id = ?2 AND revoked_at IS NULL",
                    params![now_iso, target_session_id],
                )
                .map_err(|e| AuthFailure::Internal(e.to_string()))?;
                (
                    count > 0,
                    if count > 0 {
                        vec![target_session_id.to_owned()]
                    } else {
                        vec![]
                    },
                    vec![],
                    false,
                )
            };
            tx.commit()
                .map_err(|e| AuthFailure::Internal(e.to_string()))?;
            for id in &removed_ids {
                guard.connected_sessions.remove(id);
            }
            (changed, removed_ids, link_ids, trust_removed)
        };
        for id in link_ids {
            let _ = self.changes.send(AuthChange::PairingLinkRemoved(id));
        }
        if trust_removed {
            let _ = self.changes.send(AuthChange::ConnectDevicesChanged);
        }
        for id in removed_ids {
            let _ = self.changes.send(AuthChange::ClientRemoved(id));
        }
        Ok(changed)
    }

    pub fn revoke_other_sessions(&self, caller: &VerifiedSession) -> Result<usize, AuthFailure> {
        if !caller.has_permission("access:write") {
            return Err(AuthFailure::ScopeRequired("access:write"));
        }
        let now_iso = format_ms_iso(now_ms());
        let (removed_ids, link_ids, trust_removed) = {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| AuthFailure::InvalidCredential)?;
            let tx = guard
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|e| AuthFailure::Internal(e.to_string()))?;
            let caller_key = session_proof_key(&tx, &caller.session_id)?;
            let ids = query_ids(
                &tx,
                "SELECT session_id FROM auth_sessions WHERE session_id <> ?1 AND revoked_at IS NULL",
                &caller.session_id,
            )?;
            let link_ids = {
                let mut stmt = tx.prepare("SELECT id FROM auth_pairing_links WHERE consumed_at IS NULL AND revoked_at IS NULL AND (?1 IS NULL OR proof_key_thumbprint IS NULL OR proof_key_thumbprint <> ?1)")
                    .map_err(|e| AuthFailure::Internal(e.to_string()))?;
                stmt.query_map(params![caller_key], |r| r.get(0))
                    .map_err(|e| AuthFailure::Internal(e.to_string()))?
                    .collect::<rusqlite::Result<Vec<String>>>()
                    .map_err(|e| AuthFailure::Internal(e.to_string()))?
            };
            tx.execute("UPDATE auth_pairing_links SET revoked_at = ?1 WHERE consumed_at IS NULL AND revoked_at IS NULL AND (?2 IS NULL OR proof_key_thumbprint IS NULL OR proof_key_thumbprint <> ?2)", params![now_iso, caller_key])
                .map_err(|e| AuthFailure::Internal(e.to_string()))?;
            let trust_removed = tx.execute("DELETE FROM auth_connect_devices WHERE ?1 IS NULL OR proof_key_thumbprint <> ?1", params![caller_key])
                .map_err(|e| AuthFailure::Internal(e.to_string()))? > 0;
            tx.execute(
                    "UPDATE auth_sessions SET revoked_at = ?1 WHERE session_id <> ?2 AND revoked_at IS NULL",
                    params![now_iso, caller.session_id],
                )
                .map_err(|e| AuthFailure::Internal(e.to_string()))?;
            tx.commit()
                .map_err(|e| AuthFailure::Internal(e.to_string()))?;
            for id in &ids {
                guard.connected_sessions.remove(id);
            }
            (ids, link_ids, trust_removed)
        };
        let count = removed_ids.len();
        for id in link_ids {
            let _ = self.changes.send(AuthChange::PairingLinkRemoved(id));
        }
        if trust_removed {
            let _ = self.changes.send(AuthChange::ConnectDevicesChanged);
        }
        for id in removed_ids {
            let _ = self.changes.send(AuthChange::ClientRemoved(id));
        }
        Ok(count)
    }

    pub fn approve_connect_device(
        &self,
        caller: &VerifiedSession,
        pairing_link_id: &str,
    ) -> Result<bool, AuthFailure> {
        if !caller.has_permission("access:write") {
            return Err(AuthFailure::ScopeRequired("access:write"));
        }
        let now_iso = format_ms_iso(now_ms());
        let approved = {
            let guard = self
                .inner
                .lock()
                .map_err(|_| AuthFailure::InvalidCredential)?;
            let changed = guard
                .conn
                .execute(
                    "INSERT INTO auth_connect_devices (proof_key_thumbprint, client_json, approved_at)
                     SELECT proof_key_thumbprint, requested_client_json, ?1
                     FROM auth_pairing_links
                     WHERE id = ?2
                       AND requires_connect_approval = 1
                       AND proof_key_thumbprint IS NOT NULL
                       AND revoked_at IS NULL
                       AND consumed_at IS NULL
                       AND expires_at > ?1
                     ON CONFLICT (proof_key_thumbprint) DO UPDATE
                       SET client_json = COALESCE(excluded.client_json, auth_connect_devices.client_json)",
                    params![now_iso, pairing_link_id],
                )
                .map_err(|e| AuthFailure::Internal(e.to_string()))?;
            changed > 0
        };
        if approved {
            let _ = self
                .changes
                .send(AuthChange::PairingLinkRemoved(pairing_link_id.to_string()));
            let _ = self.changes.send(AuthChange::ConnectDevicesChanged);
        }
        Ok(approved)
    }

    pub fn revoke_connect_device(
        &self,
        caller: &VerifiedSession,
        proof_key_thumbprint: &str,
    ) -> Result<bool, AuthFailure> {
        if !caller.has_permission("access:write") {
            return Err(AuthFailure::ScopeRequired("access:write"));
        }
        let now_iso = format_ms_iso(now_ms());
        let (removed, link_ids, session_ids) = {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| AuthFailure::InvalidCredential)?;
            let tx = guard
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|e| AuthFailure::Internal(e.to_string()))?;
            let (removed, link_ids, session_ids) =
                revoke_device_in_transaction(&tx, proof_key_thumbprint, &now_iso)?;
            tx.commit()
                .map_err(|e| AuthFailure::Internal(e.to_string()))?;
            for sid in &session_ids {
                guard.connected_sessions.remove(sid);
            }
            (removed, link_ids, session_ids)
        };
        for id in link_ids {
            let _ = self.changes.send(AuthChange::PairingLinkRemoved(id));
        }
        if removed {
            let _ = self.changes.send(AuthChange::ConnectDevicesChanged);
        }
        let had_sessions = !session_ids.is_empty();
        for sid in session_ids {
            let _ = self.changes.send(AuthChange::ClientRemoved(sid));
        }
        Ok(removed || had_sessions)
    }

    pub fn issue_scoped_session(
        &self,
        permissions: &[&str],
    ) -> Result<(String, HeaderValue), AuthFailure> {
        let cookie_name = self.cookie_name();
        let (token, expires_at_ms) = {
            let guard = self
                .inner
                .lock()
                .map_err(|_| AuthFailure::InvalidCredential)?;
            let now = now_ms();
            let expires_at_ms = now.saturating_add((SESSION_TTL_SECS as i64) * 1_000);
            let session_id = random_uuid_v4().map_err(|_| AuthFailure::InvalidCredential)?;
            let perms: Vec<String> = permissions.iter().map(|s| (*s).to_string()).collect();
            let scopes_json =
                serde_json::to_string(&perms).map_err(|e| AuthFailure::Internal(e.to_string()))?;
            guard
                .conn
                .execute(
                    "INSERT INTO auth_sessions
                     (session_id, subject, scopes, method, client_device_type, issued_at, expires_at)
                     VALUES (?1, 'test-scoped', ?2, 'browser-session-cookie', 'unknown', ?3, ?4)",
                    params![session_id, scopes_json, format_ms_iso(now), format_ms_iso(expires_at_ms)],
                )
                .map_err(|e| AuthFailure::Internal(e.to_string()))?;
            let claims = SessionClaims {
                v: 1,
                kind: "session".into(),
                sid: session_id,
                sub: "test-scoped".into(),
                scopes: perms,
                method: "browser-session-cookie".into(),
                jkt: None,
                rtc: None,
                plk: None,
                rnw: None,
                iat: now,
                exp: expires_at_ms,
            };
            (sign_claims(&guard.signing_key, &claims)?, expires_at_ms)
        };
        let expires_http = time::format_http_date((expires_at_ms.max(0) / 1_000) as u64);
        let set_cookie = format!(
            "{cookie_name}={token}; Path=/; Expires={expires_http}; HttpOnly; SameSite=Lax"
        );
        let cookie_header =
            HeaderValue::from_str(&set_cookie).map_err(|_| AuthFailure::InvalidCredential)?;
        Ok((token, cookie_header))
    }

    pub fn issue_ws_ticket(
        &self,
        session: &VerifiedSession,
        audience: Option<&str>,
    ) -> Result<Value, AuthFailure> {
        let guard = self
            .inner
            .lock()
            .map_err(|_| AuthFailure::InvalidCredential)?;
        let now = now_ms();
        let expires_at_ms = now.saturating_add((WS_TICKET_TTL_SECS as i64) * 1_000);
        let claims = WebSocketClaims {
            v: 1,
            kind: "websocket".into(),
            sid: session.session_id.clone(),
            aud: audience.map(ToOwned::to_owned),
            jkt: session.proof_key_thumbprint.clone(),
            iat: now,
            exp: expires_at_ms,
        };
        let encoded = URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&claims).map_err(|e| AuthFailure::Internal(e.to_string()))?);
        let sig = sign_payload(&guard.signing_key, &encoded)?;
        Ok(json!({
            "ticket": format!("{encoded}.{sig}"),
            "expiresAt": format_ms_iso(expires_at_ms)
        }))
    }

    pub fn authenticate_headers(
        &self,
        headers: &HeaderMap,
        method: &str,
        url_path: &str,
    ) -> Result<VerifiedSession, AuthFailure> {
        // As in Node, this server's cookie is used before an Authorization header.
        if let Some(cookie_token) = self.session_cookie(headers) {
            return self.authenticate_cookie(headers, &cookie_token);
        }
        if let Some(auth_val) = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
        {
            let trimmed = auth_val.trim();
            if let Some(token) = strip_scheme(trimmed, "DPoP") {
                let dpop_header = headers.get("dpop").and_then(|v| v.to_str().ok());
                let full_url = build_request_url(headers, url_path);
                let guard = self
                    .inner
                    .lock()
                    .map_err(|_| AuthFailure::InvalidCredential)?;
                let now = now_ms();
                let claims = decode_session_claims(&guard.signing_key, token)?;
                let expected_jkt = claims
                    .jkt
                    .as_deref()
                    .ok_or(AuthFailure::InvalidCredential)?;
                let proof = dpop::verify_dpop_proof(
                    dpop_header,
                    method,
                    &full_url,
                    now / 1_000,
                    Some(expected_jkt),
                    Some(token),
                )
                .map_err(AuthFailure::Dpop)?;
                let verified = verify_session_row_inner(&guard, &claims, now)?;
                dpop::consume_replay_marker(&guard.secrets_dir, &proof)
                    .map_err(AuthFailure::Dpop)?;
                return Ok(verified);
            }
            if let Some(token) = strip_scheme(trimmed, "Bearer") {
                let guard = self
                    .inner
                    .lock()
                    .map_err(|_| AuthFailure::InvalidCredential)?;
                let now = now_ms();
                let claims = decode_session_claims(&guard.signing_key, token)?;
                if claims.jkt.is_some() {
                    return Err(AuthFailure::InvalidCredential);
                }
                return verify_session_row_inner(&guard, &claims, now);
            }
            return match self.legacy_cookie(headers) {
                Some(token) => self.authenticate_cookie(headers, &token),
                None => Err(AuthFailure::InvalidCredential),
            };
        }

        match self.legacy_cookie(headers) {
            Some(token) => self.authenticate_cookie(headers, &token),
            None => Err(AuthFailure::MissingCredential),
        }
    }

    fn authenticate_cookie(
        &self,
        headers: &HeaderMap,
        cookie_token: &str,
    ) -> Result<VerifiedSession, AuthFailure> {
        if !browser_origin_allowed(headers) {
            return Err(AuthFailure::InvalidCredential);
        }
        let guard = self
            .inner
            .lock()
            .map_err(|_| AuthFailure::InvalidCredential)?;
        let now = now_ms();
        let claims = decode_session_claims(&guard.signing_key, cookie_token)?;
        if claims.jkt.is_some() {
            return Err(AuthFailure::InvalidCredential);
        }
        verify_session_row_inner(&guard, &claims, now)
    }

    pub fn authenticate_ws_upgrade(
        &self,
        headers: &HeaderMap,
        ticket: Option<&str>,
        dpop_proof: Option<&str>,
        url_path: &str,
    ) -> Result<VerifiedSession, AuthFailure> {
        self.authenticate_upgrade("rpc", headers, ticket, dpop_proof, url_path)
    }

    /// The same for a socket that carries media, such as live dictation.
    pub fn authenticate_media_upgrade(
        &self,
        headers: &HeaderMap,
        ticket: Option<&str>,
        dpop_proof: Option<&str>,
        url_path: &str,
    ) -> Result<VerifiedSession, AuthFailure> {
        self.authenticate_upgrade("media", headers, ticket, dpop_proof, url_path)
    }

    fn authenticate_upgrade(
        &self,
        audience: &str,
        headers: &HeaderMap,
        ticket: Option<&str>,
        dpop_proof: Option<&str>,
        url_path: &str,
    ) -> Result<VerifiedSession, AuthFailure> {
        if let Some(raw_ticket) = ticket.filter(|v| !v.trim().is_empty()) {
            let trimmed = raw_ticket.trim();
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| AuthFailure::InvalidCredential)?;
            let now = now_ms();
            guard.consumed_ws_tickets.retain(|_, exp| *exp > now);

            let claims = decode_ws_claims(&guard.signing_key, trimmed)?;
            if claims.exp <= now {
                return Err(AuthFailure::ExpiredSession);
            }
            if claims.aud.as_deref().is_some_and(|aud| aud != audience) {
                return Err(AuthFailure::InvalidCredential);
            }
            let ticket_hash = URL_SAFE_NO_PAD.encode(Sha256::digest(trimmed.as_bytes()));
            // A device view reads its settings and opens its video with one media
            // ticket, so only an rpc ticket is spent by its first use.
            let single_use = audience == "rpc";
            if single_use && guard.consumed_ws_tickets.contains_key(&ticket_hash) {
                return Err(AuthFailure::InvalidCredential);
            }
            if let Some(expected_jkt) = claims.jkt.as_deref() {
                let full_url = build_request_url(headers, url_path);
                let proof = dpop::verify_dpop_proof(
                    dpop_proof,
                    "GET",
                    &full_url,
                    now / 1_000,
                    Some(expected_jkt),
                    Some(trimmed),
                )
                .map_err(AuthFailure::Dpop)?;
                dpop::consume_replay_marker(&guard.secrets_dir, &proof)
                    .map_err(AuthFailure::Dpop)?;
            }
            let row = read_session_row(&guard.conn, &claims.sid)?
                .ok_or(AuthFailure::InvalidCredential)?;
            reject_mcp_client(&row.subject)?;
            if row.revoked_at.is_some() {
                return Err(AuthFailure::RevokedSession);
            }
            let row_exp = parse_iso_ms(&row.expires_at).ok_or(AuthFailure::InvalidCredential)?;
            if row_exp <= now {
                return Err(AuthFailure::ExpiredSession);
            }
            if single_use {
                guard.consumed_ws_tickets.insert(ticket_hash, claims.exp);
            }
            let scopes = filter_legacy_scopes(&row.scopes);
            return Ok(VerifiedSession {
                session_id: row.session_id,
                subject: row.subject,
                method: row.method,
                expires_at_ms: row_exp,
                scopes,
                permissions: row.scopes,
                proof_key_thumbprint: claims.jkt,
                deadline_follows_row: true,
            });
        }
        self.authenticate_headers(headers, "GET", url_path)
    }

    pub fn is_session_active(&self, session_id: &str) -> bool {
        let Ok(guard) = self.inner.lock() else {
            return false;
        };
        let now = now_ms();
        let Ok(Some(row)) = read_session_row(&guard.conn, session_id) else {
            return false;
        };
        row.revoked_at.is_none() && parse_iso_ms(&row.expires_at).is_some_and(|exp| exp > now)
    }

    /// `None` when there is no such session or it cannot be read.
    pub fn session_state(&self, session_id: &str) -> Option<SessionState> {
        let guard = self.inner.lock().ok()?;
        let row = read_session_row(&guard.conn, session_id).ok()??;
        Some(SessionState {
            revoked: row.revoked_at.is_some(),
            expires_at_ms: parse_iso_ms(&row.expires_at)?,
            subject: row.subject,
            scopes: row.scopes,
        })
    }

    /// The session most recently issued to a proof key.
    pub fn latest_session_for_proof_key(&self, thumbprint: &str) -> Option<String> {
        let guard = self.inner.lock().ok()?;
        guard
            .conn
            .query_row(
                "SELECT session_id FROM auth_sessions WHERE proof_key_thumbprint = ?1
                 ORDER BY issued_at DESC, rowid DESC LIMIT 1",
                params![thumbprint],
                |row| row.get(0),
            )
            .ok()
    }

    pub fn mark_connected(&self, session_id: &str) {
        let upsert = {
            let Ok(mut guard) = self.inner.lock() else {
                return;
            };
            let entry = guard
                .connected_sessions
                .entry(session_id.to_string())
                .or_insert(0);
            let first = *entry == 0;
            *entry += 1;
            if first {
                let _ = guard.conn.execute(
                    "UPDATE auth_sessions SET last_connected_at = ?1 WHERE session_id = ?2",
                    params![format_ms_iso(now_ms()), session_id],
                );
            }
            active_session(&guard.conn, session_id, &guard.connected_sessions)
        };
        if let Some(upsert) = upsert {
            let _ = self.changes.send(AuthChange::ClientUpserted(upsert));
        }
    }

    pub fn mark_disconnected(&self, session_id: &str) {
        let upsert = {
            let Ok(mut guard) = self.inner.lock() else {
                return;
            };
            if let Some(count) = guard.connected_sessions.get_mut(session_id) {
                if *count <= 1 {
                    guard.connected_sessions.remove(session_id);
                } else {
                    *count -= 1;
                }
            }
            active_session(&guard.conn, session_id, &guard.connected_sessions)
        };
        let _ = self.changes.send(match upsert {
            Some(upsert) => AuthChange::ClientUpserted(upsert),
            None => AuthChange::ClientRemoved(session_id.to_string()),
        });
    }

    /// Snapshot for `subscribeAuthAccess`; never exposes raw pairing credentials or tokens.
    pub fn auth_access_snapshot(&self, current_session_id: &str) -> Result<Value, AuthFailure> {
        let guard = self
            .inner
            .lock()
            .map_err(|_| AuthFailure::Internal("auth lock poisoned".into()))?;
        let failed = |error: rusqlite::Error| AuthFailure::Internal(error.to_string());
        let now_iso = format_ms_iso(now_ms());

        // The startup link and agents' approval codes are the server's own, not devices to manage.
        let pairing_links = guard
            .conn
            .prepare(
                "SELECT id, scopes, subject, label, created_at, expires_at,
                        requires_connect_approval, proof_key_thumbprint, requested_client_json
                 FROM auth_pairing_links
                 WHERE revoked_at IS NULL AND consumed_at IS NULL AND expires_at > ?1
                   AND subject <> ?2 AND substr(subject, 1, length(?3)) <> ?3
                 ORDER BY created_at DESC, id DESC",
            )
            .map_err(failed)?
            .query_map(
                params![now_iso, STARTUP_SUBJECT, MCP_APPROVAL_SUBJECT_PREFIX],
                |row| {
                    let mut item = json!({
                        "id": row.get::<_, String>(0)?,
                        "subject": row.get::<_, String>(2)?,
                        "createdAt": row.get::<_, String>(4)?,
                        "expiresAt": row.get::<_, String>(5)?
                    });
                    scope_response(&mut item, stored_json(&row.get::<_, String>(1)?, 1)?);
                    set_some(
                        &mut item,
                        "label",
                        row.get::<_, Option<String>>(3)?.map(Value::from),
                    );
                    let thumbprint = row.get::<_, Option<String>>(7)?;
                    if row.get::<_, i64>(6)? == 1
                        && let Some(thumbprint) = thumbprint
                    {
                        let mut request =
                            json!({"verificationCode": connect_verification_code(&thumbprint)});
                        let client = row.get::<_, Option<String>>(8)?;
                        set_some(
                            &mut request,
                            "client",
                            client.map(|text| stored_json(&text, 8)).transpose()?,
                        );
                        set_some(&mut item, "connectDeviceRequest", Some(request));
                    }
                    Ok(item)
                },
            )
            .map_err(failed)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(failed)?;

        let sql = format!(
            "SELECT {SESSION_COLUMNS} FROM auth_sessions
             WHERE revoked_at IS NULL ORDER BY issued_at DESC, session_id DESC"
        );
        let client_sessions = guard
            .conn
            .prepare(&sql)
            .map_err(failed)?
            .query_map([], |row| {
                let mut session = session_value(row, &guard.connected_sessions)?;
                let session_id = row.get::<_, String>(0)?;
                session["current"] = json!(session_id == current_session_id);
                // An expired session stays listed while it is connected.
                let listed = guard.connected_sessions.contains_key(&session_id)
                    || row.get::<_, String>(11)? > now_iso;
                Ok(listed.then_some(session))
            })
            .map_err(failed)?
            .filter_map(Result::transpose)
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(failed)?;

        let connect_devices = guard
            .conn
            .prepare(
                "SELECT proof_key_thumbprint, client_json, approved_at FROM auth_connect_devices
                 ORDER BY approved_at DESC",
            )
            .map_err(failed)?
            .query_map([], |row| {
                let thumbprint = row.get::<_, String>(0)?;
                let mut item = json!({
                    "verificationCode": connect_verification_code(&thumbprint),
                    "proofKeyThumbprint": thumbprint,
                    "approvedAt": row.get::<_, String>(2)?
                });
                let client = row.get::<_, Option<String>>(1)?;
                set_some(
                    &mut item,
                    "client",
                    client.map(|text| stored_json(&text, 1)).transpose()?,
                );
                Ok(item)
            })
            .map_err(failed)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(failed)?;

        Ok(json!({
            "pairingLinks": pairing_links,
            "clientSessions": client_sessions,
            "connectDevices": connect_devices
        }))
    }

    /// Only this server's cookie: names are per server, so another server's on
    /// the same host is never read.
    fn session_cookie(&self, headers: &HeaderMap) -> Option<String> {
        extract_cookie(headers, &self.cookie_name())
    }

    /// The name a server others reach used before, read after every other
    /// credential. A local server has none.
    fn legacy_cookie(&self, headers: &HeaderMap) -> Option<String> {
        let applies = self
            .inner
            .lock()
            .is_ok_and(|g| g.desktop.is_none() && g.named_for_network());
        applies
            .then(|| extract_cookie(headers, wire_names::SESSION_COOKIE_PREFIX))
            .flatten()
    }

    /// The cookie under this server's name, for a browser that still signs in
    /// with the one of the legacy name. `state` is what `get_session_state` said.
    pub fn renamed_cookie(
        &self,
        headers: &HeaderMap,
        state: &Value,
        is_https: bool,
    ) -> Option<HeaderValue> {
        if self.session_cookie(headers).is_some()
            || headers.contains_key(header::AUTHORIZATION)
            || state["sessionMethod"] != "browser-session-cookie"
        {
            return None;
        }
        let token = self.legacy_cookie(headers)?;
        let expires = state["expiresAt"].as_str()?;
        session_cookie_header(
            &self.cookie_name(),
            &token,
            parse_iso_ms(expires)?,
            is_https,
        )
    }
}

/// What a client is told about one session: the same reading for the snapshot
/// and for every live update, so the two cannot differ.
const SESSION_COLUMNS: &str = "session_id, subject, scopes, method, client_label,
    client_ip_address, client_user_agent, client_device_type, client_os, client_browser,
    issued_at, expires_at, last_connected_at";

fn session_value(
    row: &rusqlite::Row<'_>,
    connected_sessions: &HashMap<String, usize>,
) -> rusqlite::Result<Value> {
    let session_id = row.get::<_, String>(0)?;
    let mut client = json!({"deviceType": row.get::<_, String>(7)?});
    for (key, column) in [
        ("label", 4),
        ("ipAddress", 5),
        ("userAgent", 6),
        ("os", 8),
        ("browser", 9),
    ] {
        let value = row.get::<_, Option<String>>(column)?;
        let value = value.filter(|text| !text.is_empty());
        set_some(&mut client, key, value.map(Value::from));
    }
    let connected = connected_sessions.contains_key(&session_id);
    let mut session = json!({
        "sessionId": session_id,
        "subject": row.get::<_, String>(1)?,
        "method": row.get::<_, String>(3)?,
        "client": client,
        "issuedAt": row.get::<_, String>(10)?,
        "expiresAt": row.get::<_, String>(11)?,
        "lastConnectedAt": row.get::<_, Option<String>>(12)?,
        "connected": connected,
        "current": false
    });
    scope_response(&mut session, stored_json(&row.get::<_, String>(2)?, 2)?);
    Ok(session)
}

/// Node's `authScopeResponse`: the old scopes apart from the full permissions.
fn scope_response(value: &mut Value, permissions: Value) {
    let permissions: Vec<String> = serde_json::from_value(permissions).unwrap_or_default();
    value["scopes"] = json!(filter_legacy_scopes(&permissions));
    value["permissions"] = json!(permissions);
}

/// Node's `loadActiveSession`: not revoked, and in use or not yet over.
fn active_session(
    conn: &Connection,
    session_id: &str,
    connected_sessions: &HashMap<String, usize>,
) -> Option<Value> {
    let sql = format!(
        "SELECT {SESSION_COLUMNS} FROM auth_sessions
         WHERE session_id = ?1 AND revoked_at IS NULL AND (?2 OR expires_at > ?3)"
    );
    let connected = connected_sessions.contains_key(session_id);
    conn.query_row(
        &sql,
        params![session_id, connected, format_ms_iso(now_ms())],
        |row| session_value(row, connected_sessions),
    )
    .ok()
}

/// What a client says of itself when it signs in.
#[derive(Default)]
struct Presented<'a> {
    device_type: Option<&'a str>,
    os: Option<&'a str>,
}

struct ClientMetadata {
    ip_address: Option<String>,
    user_agent: Option<String>,
    device_type: String,
    os: Option<String>,
    browser: Option<&'static str>,
}

/// Node's `deriveAuthClientMetadata`.
fn client_metadata(headers: &HeaderMap, presented: &Presented<'_>) -> ClientMetadata {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    let user_agent = header("user-agent");
    let lower = user_agent.map(str::to_ascii_lowercase).unwrap_or_default();
    let has = |names: &[&str]| names.iter().any(|name| lower.contains(name));
    let device_type = if user_agent.is_none() {
        "unknown"
    } else if has(&["bot", "crawler", "spider", "slurp", "curl", "wget"]) {
        "bot"
    } else if has(&["ipad", "tablet"]) {
        "tablet"
    } else if has(&["iphone", "mobile"]) {
        "mobile"
    } else {
        "desktop"
    };
    let os = if has(&["iphone", "ipad", "ipod"]) {
        Some("iOS")
    } else if has(&["android"]) {
        Some("Android")
    } else if has(&["mac os x", "macintosh"]) {
        Some("macOS")
    } else if has(&["windows nt"]) {
        Some("Windows")
    } else if has(&["linux"]) {
        Some("Linux")
    } else {
        None
    };
    let browser = if has(&["edg/", "edge/", "edga/", "edgios/"]) {
        Some("Edge")
    } else if has(&["opr/", "opios/"]) {
        Some("Opera")
    } else if has(&["firefox/", "fxios/"]) {
        Some("Firefox")
    } else if has(&["electron/"]) {
        Some("Electron")
    } else if has(&["chrome/", "crios/"]) {
        Some("Chrome")
    } else if has(&["safari/"]) {
        Some("Safari")
    } else {
        None
    };
    ClientMetadata {
        // Only a request made without a connection, as in tests, has no address.
        ip_address: Some(
            crate::peer::client_ip(headers)
                .map_or_else(|| "127.0.0.1".to_string(), |address| address.to_string()),
        ),
        user_agent: user_agent.map(str::to_string),
        device_type: presented.device_type.unwrap_or(device_type).to_string(),
        os: presented.os.or(os).map(str::to_string),
        browser,
    }
}

fn stored_json(text: &str, column: usize) -> rusqlite::Result<Value> {
    serde_json::from_str(text).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(column, rusqlite::types::Type::Text, error.into())
    })
}

fn set_some(object: &mut Value, key: &str, value: Option<Value>) {
    if let (Some(object), Some(value)) = (object.as_object_mut(), value) {
        object.insert(key.to_string(), value);
    }
}

/// The short code a waiting device and its approver compare, as in
/// `connectDeviceVerificationCode` of the contracts.
fn connect_verification_code(thumbprint: &str) -> String {
    const BASE64URL: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let code: String = thumbprint
        .chars()
        .take(8)
        .filter_map(|character| {
            let value = BASE64URL.find(character).unwrap_or(0);
            PAIRING_ALPHABET
                .get(value % PAIRING_ALPHABET.len())
                .map(|&byte| char::from(byte))
        })
        .collect();
    let (head, tail) = code.split_at(code.len().min(4));
    format!("{head}-{tail}")
}

fn session_proof_key(conn: &Connection, session_id: &str) -> Result<Option<String>, AuthFailure> {
    conn.query_row(
        "SELECT proof_key_thumbprint FROM auth_sessions WHERE session_id = ?1",
        params![session_id],
        |row| row.get::<_, Option<String>>(0),
    )
    .optional()
    .map(Option::flatten)
    .map_err(|e| AuthFailure::Internal(e.to_string()))
}

fn query_ids(conn: &Connection, sql: &str, parameter: &str) -> Result<Vec<String>, AuthFailure> {
    let mut stmt = conn
        .prepare(sql)
        .map_err(|e| AuthFailure::Internal(e.to_string()))?;
    stmt.query_map(params![parameter], |row| row.get(0))
        .map_err(|e| AuthFailure::Internal(e.to_string()))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| AuthFailure::Internal(e.to_string()))
}

fn revoke_device_in_transaction(
    conn: &Connection,
    key: &str,
    now_iso: &str,
) -> Result<(bool, Vec<String>, Vec<String>), AuthFailure> {
    let links = query_ids(
        conn,
        "SELECT id FROM auth_pairing_links WHERE proof_key_thumbprint = ?1 AND consumed_at IS NULL AND revoked_at IS NULL",
        key,
    )?;
    let sessions = query_ids(
        conn,
        "SELECT session_id FROM auth_sessions WHERE proof_key_thumbprint = ?1 AND revoked_at IS NULL",
        key,
    )?;
    conn.execute("UPDATE auth_pairing_links SET revoked_at = ?1 WHERE proof_key_thumbprint = ?2 AND consumed_at IS NULL AND revoked_at IS NULL", params![now_iso, key]).map_err(|e| AuthFailure::Internal(e.to_string()))?;
    let trust_removed = conn
        .execute(
            "DELETE FROM auth_connect_devices WHERE proof_key_thumbprint = ?1",
            params![key],
        )
        .map_err(|e| AuthFailure::Internal(e.to_string()))?
        > 0;
    conn.execute("UPDATE auth_sessions SET revoked_at = ?1 WHERE proof_key_thumbprint = ?2 AND revoked_at IS NULL", params![now_iso, key]).map_err(|e| AuthFailure::Internal(e.to_string()))?;
    Ok((trust_removed, links, sessions))
}

struct SessionRow {
    session_id: String,
    subject: String,
    scopes: Vec<String>,
    method: String,
    expires_at: String,
    revoked_at: Option<String>,
}

fn read_session_row(
    conn: &Connection,
    session_id: &str,
) -> Result<Option<SessionRow>, AuthFailure> {
    let result = conn.query_row(
        "SELECT session_id, subject, scopes, method, expires_at, revoked_at FROM auth_sessions WHERE session_id = ?1",
        params![session_id],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, Option<String>>(5)?,
            ))
        },
    );
    match result {
        Ok((sid, subject, scopes_json, method, expires_at, revoked_at)) => {
            let scopes: Vec<String> = serde_json::from_str(&scopes_json).unwrap_or_default();
            Ok(Some(SessionRow {
                session_id: sid,
                subject,
                scopes,
                method,
                expires_at,
                revoked_at,
            }))
        }
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(err) => Err(AuthFailure::Internal(err.to_string())),
    }
}

struct ConsumedPairingGrant {
    id: String,
    scopes: Vec<String>,
    subject: String,
    method: String,
    /// The name the person gave the link; it wins over the client's own.
    label: Option<String>,
}

fn try_consume_pairing_link(
    conn: &Connection,
    credential: &str,
    proof_key_thumbprint: Option<&str>,
    requested_scopes: Option<&[String]>,
    now_iso: &str,
    now_ms_val: i64,
) -> Result<ConsumedPairingGrant, AuthFailure> {
    struct PairingLinkRow {
        id: String,
        scopes_json: String,
        subject: String,
        bound_jkt: Option<String>,
        expires_at: String,
        consumed_at: Option<String>,
        revoked_at: Option<String>,
        needs_connect: i64,
        method: String,
        label: Option<String>,
    }
    let row = conn.query_row(
        "SELECT id, scopes, subject, proof_key_thumbprint, expires_at, consumed_at, revoked_at, requires_connect_approval, method, label
         FROM auth_pairing_links WHERE credential = ?1",
        params![credential],
        |r| {
            Ok(PairingLinkRow {
                id: r.get(0)?,
                scopes_json: r.get(1)?,
                subject: r.get(2)?,
                bound_jkt: r.get(3)?,
                expires_at: r.get(4)?,
                consumed_at: r.get(5)?,
                revoked_at: r.get(6)?,
                needs_connect: r.get(7)?,
                method: r.get(8)?,
                label: r.get(9)?,
            })
        },
    );
    let PairingLinkRow {
        id,
        scopes_json,
        subject,
        bound_jkt,
        expires_at,
        consumed_at,
        revoked_at,
        needs_connect,
        method,
        label,
    } = match row {
        Ok(v) => v,
        Err(rusqlite::Error::QueryReturnedNoRows) => {
            return Err(AuthFailure::InvalidCredential);
        }
        Err(err) => return Err(AuthFailure::Internal(err.to_string())),
    };
    if revoked_at.is_some() || consumed_at.is_some() {
        return Err(AuthFailure::InvalidCredential);
    }
    if parse_iso_ms(&expires_at).is_none_or(|exp| exp <= now_ms_val) {
        return Err(AuthFailure::InvalidCredential);
    }
    if subject.starts_with(MCP_APPROVAL_SUBJECT_PREFIX) {
        return Err(AuthFailure::InvalidCredential);
    }
    if let Some(expected_jkt) = bound_jkt.as_deref()
        && proof_key_thumbprint != Some(expected_jkt)
    {
        return Err(AuthFailure::InvalidCredential);
    }
    if needs_connect == 1 {
        let trusted: bool = proof_key_thumbprint.is_some_and(|jkt| {
            conn.query_row(
                "SELECT 1 FROM auth_connect_devices WHERE proof_key_thumbprint = ?1",
                params![jkt],
                |_| Ok(true),
            )
            .unwrap_or(false)
        });
        if !trusted {
            return Err(AuthFailure::ConnectApprovalPending);
        }
    }

    let stored_scopes: Vec<String> = serde_json::from_str(&scopes_json).unwrap_or_default();
    let granted = match requested_scopes {
        None => stored_scopes,
        Some(req) => {
            let intersection: Vec<String> = req
                .iter()
                .filter(|s| stored_scopes.contains(s))
                .cloned()
                .collect();
            if intersection.is_empty() {
                return Err(AuthFailure::InvalidRequest("scope_not_granted"));
            }
            intersection
        }
    };

    let updated = conn
        .execute(
            "UPDATE auth_pairing_links SET consumed_at = ?1 WHERE id = ?2 AND consumed_at IS NULL AND revoked_at IS NULL AND expires_at > ?1",
            params![now_iso, id],
        )
        .map_err(|e| AuthFailure::Internal(e.to_string()))?;
    if updated == 0 {
        return Err(AuthFailure::InvalidCredential);
    }
    Ok(ConsumedPairingGrant {
        id,
        scopes: granted,
        subject,
        method,
        label: label.filter(|label| !label.is_empty()),
    })
}

fn sign_claims(key: &[u8], claims: &SessionClaims) -> Result<String, AuthFailure> {
    let encoded = URL_SAFE_NO_PAD
        .encode(serde_json::to_vec(claims).map_err(|e| AuthFailure::Internal(e.to_string()))?);
    let sig = sign_payload(key, &encoded)?;
    Ok(format!("{encoded}.{sig}"))
}

fn decode_session_claims(key: &[u8], token: &str) -> Result<SessionClaims, AuthFailure> {
    let mut parts = token.split('.');
    let (Some(encoded), Some(sig), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(AuthFailure::InvalidCredential);
    };
    if !verify_signature(key, encoded, sig) {
        return Err(AuthFailure::InvalidCredential);
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| AuthFailure::InvalidCredential)?;
    let claims: SessionClaims =
        serde_json::from_slice(&bytes).map_err(|_| AuthFailure::InvalidCredential)?;
    if claims.kind != "session" {
        return Err(AuthFailure::InvalidCredential);
    }
    Ok(claims)
}

fn decode_ws_claims(key: &[u8], token: &str) -> Result<WebSocketClaims, AuthFailure> {
    let mut parts = token.split('.');
    let (Some(encoded), Some(sig), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(AuthFailure::InvalidCredential);
    };
    if !verify_signature(key, encoded, sig) {
        return Err(AuthFailure::InvalidCredential);
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| AuthFailure::InvalidCredential)?;
    let claims: WebSocketClaims =
        serde_json::from_slice(&bytes).map_err(|_| AuthFailure::InvalidCredential)?;
    if claims.kind != "websocket" {
        return Err(AuthFailure::InvalidCredential);
    }
    Ok(claims)
}

fn verify_session_row_inner(
    guard: &AuthInner,
    claims: &SessionClaims,
    now: i64,
) -> Result<VerifiedSession, AuthFailure> {
    verify_session_row_in_conn(&guard.conn, claims, now)
}

fn verify_session_row_in_conn(
    conn: &Connection,
    claims: &SessionClaims,
    now: i64,
) -> Result<VerifiedSession, AuthFailure> {
    let row = read_session_row(conn, &claims.sid)?.ok_or(AuthFailure::InvalidCredential)?;
    reject_mcp_client(&row.subject)?;
    reject_mcp_client(&claims.sub)?;
    if row.revoked_at.is_some() {
        return Err(AuthFailure::RevokedSession);
    }
    let row_holds_deadline = claims.plk == Some(1);
    if !row_holds_deadline && claims.exp <= now {
        return Err(AuthFailure::ExpiredSession);
    }
    let row_exp = parse_iso_ms(&row.expires_at).ok_or(AuthFailure::InvalidCredential)?;
    if row_exp <= now {
        return Err(AuthFailure::ExpiredSession);
    }
    // Always trust the DB row scopes, never token claims, so narrowing/revocation takes effect.
    let permissions = row.scopes;
    let scopes = filter_legacy_scopes(&permissions);
    Ok(VerifiedSession {
        session_id: claims.sid.clone(),
        subject: claims.sub.clone(),
        method: claims.method.clone(),
        expires_at_ms: if row_holds_deadline {
            row_exp
        } else {
            claims.exp
        },
        scopes,
        permissions,
        proof_key_thumbprint: claims.jkt.clone(),
        deadline_follows_row: row_holds_deadline || claims.rnw == Some(1),
    })
}

fn reject_mcp_client(subject: &str) -> Result<(), AuthFailure> {
    if subject == "mcp-client" {
        Err(AuthFailure::InvalidCredential)
    } else {
        Ok(())
    }
}

pub fn auth_error_response(failure: AuthFailure) -> Response {
    let trace_id = random_hex(16).unwrap_or_else(|_| "unavailable".to_string());
    match failure {
        AuthFailure::InvalidRequest(reason) => (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "_tag": "EnvironmentRequestInvalidError",
                "code": "invalid_request",
                "reason": reason,
                "traceId": trace_id
            })),
        )
            .into_response(),
        AuthFailure::ScopeRequired(required_permission) => {
            let required_scope = legacy_parent_scope(required_permission);
            (
                StatusCode::FORBIDDEN,
                Json(json!({
                    "_tag": "EnvironmentScopeRequiredError",
                    "code": "insufficient_scope",
                    "requiredScope": required_scope,
                    "requiredPermission": required_permission,
                    "traceId": trace_id
                })),
            )
                .into_response()
        }
        AuthFailure::CurrentSessionRevokeForbidden => (
            StatusCode::FORBIDDEN,
            Json(json!({
                "_tag": "EnvironmentOperationForbiddenError",
                "code": "operation_forbidden",
                "reason": "current_session_revoke_not_allowed",
                "traceId": trace_id
            })),
        )
            .into_response(),
        AuthFailure::ConnectApprovalPending => (
            StatusCode::FORBIDDEN,
            Json(json!({
                "_tag": "EnvironmentConnectApprovalPendingError",
                "code": "connect_approval_pending",
                "traceId": trace_id
            })),
        )
            .into_response(),
        AuthFailure::Internal(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "_tag": "EnvironmentInternalError",
                "code": "internal_error",
                "reason": "internal_error",
                "traceId": trace_id
            })),
        )
            .into_response(),
        AuthFailure::MissingCredential => (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "_tag": "EnvironmentAuthInvalidError",
                "code": "auth_invalid",
                "reason": "missing_credential",
                "traceId": trace_id
            })),
        )
            .into_response(),
        AuthFailure::InvalidCredential => (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "_tag": "EnvironmentAuthInvalidError",
                "code": "auth_invalid",
                "reason": "invalid_credential",
                "traceId": trace_id
            })),
        )
            .into_response(),
        AuthFailure::ExpiredSession => (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "_tag": "EnvironmentAuthInvalidError",
                "code": "auth_invalid",
                "reason": "invalid_credential",
                "credentialFailureReason": "session_expired",
                "traceId": trace_id
            })),
        )
            .into_response(),
        AuthFailure::RevokedSession => (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "_tag": "EnvironmentAuthInvalidError",
                "code": "auth_invalid",
                "reason": "invalid_credential",
                "credentialFailureReason": "session_revoked",
                "traceId": trace_id
            })),
        )
            .into_response(),
        AuthFailure::Dpop(err) => {
            let mut resp = (
                StatusCode::UNAUTHORIZED,
                Json(json!({
                    "_tag": "EnvironmentAuthInvalidError",
                    "code": "auth_invalid",
                    "reason": "invalid_credential",
                    "dpopFailureReason": err.wire_reason(),
                    "traceId": trace_id
                })),
            )
                .into_response();
            resp.headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("DPoP"));
            resp
        }
    }
}

pub fn no_store_headers(response: &mut Response) {
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
}

pub fn is_https_request(headers: &HeaderMap) -> bool {
    headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|proto| {
            proto
                .split(',')
                .next()
                .is_some_and(|p| p.trim().eq_ignore_ascii_case("https"))
        })
}

pub fn build_request_url(headers: &HeaderMap, path: &str) -> String {
    let scheme = if is_https_request(headers) {
        "https"
    } else {
        "http"
    };
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("127.0.0.1");
    format!("{scheme}://{host}{path}")
}

fn strip_scheme<'a>(value: &'a str, scheme: &str) -> Option<&'a str> {
    let (prefix, rest) = value.split_once(' ')?;
    if !prefix.eq_ignore_ascii_case(scheme) {
        return None;
    }
    let trimmed = rest.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn browser_origin_allowed(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    if headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) == Some("same-origin") {
        return true;
    }
    let Ok(origin) = origin.to_str() else {
        return false;
    };
    if matches!(origin, "ocean://app" | "ocean-dev://app") {
        return true;
    }
    let Ok(uri) = origin.parse::<axum::http::Uri>() else {
        return false;
    };
    let (Some(scheme), Some(authority)) = (uri.scheme_str(), uri.authority()) else {
        return false;
    };
    let mut origin_host = authority.as_str().to_ascii_lowercase();
    if origin_host.contains('@') {
        return false;
    }
    let default_port = match scheme {
        "http" => ":80",
        "https" => ":443",
        _ => "",
    };
    if !default_port.is_empty() && origin_host.ends_with(default_port) {
        origin_host.truncate(origin_host.len() - default_port.len());
    }
    ["host", "x-forwarded-host"].iter().any(|name| {
        headers
            .get(*name)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(',').next())
            .is_some_and(|host| host.trim().eq_ignore_ascii_case(&origin_host))
    })
}

fn session_cookie_header(
    name: &str,
    token: &str,
    expires_at_ms: i64,
    is_https: bool,
) -> Option<HeaderValue> {
    let expires = time::format_http_date((expires_at_ms.max(0) / 1_000) as u64);
    let secure = if is_https { "; Secure" } else { "" };
    HeaderValue::from_str(&format!(
        "{name}={token}; Path=/; Expires={expires}; HttpOnly; SameSite=Lax{secure}"
    ))
    .ok()
}

fn extract_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    for raw in headers.get_all(header::COOKIE) {
        let Ok(text) = raw.to_str() else {
            continue;
        };
        for part in text.split(';') {
            let trimmed = part.trim();
            if let Some((key, value)) = trimmed.split_once('=')
                && key.trim() == name
            {
                let value = value.trim();
                if !value.is_empty() {
                    return Some(value.to_string());
                }
            }
        }
    }
    None
}

fn random_hex(num_bytes: usize) -> Result<String, getrandom::Error> {
    let mut buf = vec![0u8; num_bytes];
    getrandom::fill(&mut buf)?;
    Ok(hex_encode(&buf))
}

fn random_pairing_token(length: usize) -> Result<String, getrandom::Error> {
    let limit = (256 / PAIRING_ALPHABET.len()) * PAIRING_ALPHABET.len();
    let mut out = String::with_capacity(length);
    while out.len() < length {
        let mut buf = vec![0u8; length];
        getrandom::fill(&mut buf)?;
        for byte in buf {
            if usize::from(byte) >= limit {
                continue;
            }
            out.push(char::from(
                PAIRING_ALPHABET[usize::from(byte) % PAIRING_ALPHABET.len()],
            ));
            if out.len() == length {
                return Ok(out);
            }
        }
    }
    Ok(out)
}

pub fn random_uuid_v4() -> Result<String, getrandom::Error> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = hex_encode(&bytes);
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    ))
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(char::from(HEX[usize::from(byte >> 4)]));
        out.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdsa::{Signature, SigningKey, signature::hazmat::PrehashSigner};

    fn make_dpop(
        key: &SigningKey,
        method: &str,
        htu: &str,
        jti: &str,
        ath: Option<&str>,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        let point = key.verifying_key().to_sec1_point(false);
        let x = URL_SAFE_NO_PAD.encode(point.x().map_or(&[][..], |v| v.as_slice()));
        let y = URL_SAFE_NO_PAD.encode(point.y().map_or(&[][..], |v| v.as_slice()));
        let header = json!({ "typ": "dpop+jwt", "alg": "ES256", "jwk": { "kty": "EC", "crv": "P-256", "x": x, "y": y } });
        let mut payload = json!({ "htm": method, "htu": htu, "jti": jti, "iat": now_ms() / 1_000 });
        if let Some(a) = ath {
            payload["ath"] = json!(a);
        }
        let h = URL_SAFE_NO_PAD.encode(header.to_string().as_bytes());
        let p = URL_SAFE_NO_PAD.encode(payload.to_string().as_bytes());
        let digest = Sha256::digest(format!("{h}.{p}").as_bytes());
        let sig: Signature = key.sign_prehash(&digest)?;
        Ok(format!(
            "{h}.{p}.{}",
            URL_SAFE_NO_PAD.encode(sig.to_bytes())
        ))
    }

    #[test]
    #[cfg(windows)]
    fn existing_signing_key_rejects_hardlinks_and_untrusted_acl()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let dir = std::env::temp_dir().join(format!("ocean-key-check-{}", random_hex(6)?));
        let _ = load_or_create_signing_key(&dir)?;
        let key_path = dir.join(SIGNING_SECRET_NAME);
        let link_path = dir.join("extra-link");
        fs::hard_link(&key_path, &link_path)?;
        assert!(load_or_create_signing_key(&dir).is_err());
        fs::remove_file(&link_path)?;
        let result = std::process::Command::new(r"C:\Windows\System32\icacls.exe")
            .arg(&key_path)
            .args(["/grant", "*S-1-5-32-545:R"])
            .output()?;
        assert!(
            result.status.success(),
            "could not set up key ACL: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(load_or_create_signing_key(&dir).is_err());
        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    #[cfg(windows)]
    #[ignore = "requires OCEAN_TEST_NO_ACL_DIR on a writable filesystem without persistent ACLs"]
    fn secret_key_refuses_filesystem_without_persistent_acls()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use std::os::windows::fs::OpenOptionsExt;
        let root =
            std::env::var_os("OCEAN_TEST_NO_ACL_DIR").ok_or("OCEAN_TEST_NO_ACL_DIR is required")?;
        let dir = std::path::PathBuf::from(root).join(format!("ocean-no-acl-{}", random_hex(6)?));
        fs::create_dir(&dir)?;
        let handle = OpenOptions::new()
            .read(true)
            .custom_flags(0x0200_0000)
            .open(&dir)?;
        assert!(
            !ocean_windows::volume_supports_acls(&handle)?,
            "test volume supports ACLs"
        );
        drop(handle);
        assert!(load_or_create_signing_key(&dir).is_err());
        assert!(!dir.join(SIGNING_SECRET_NAME).exists());
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[cfg(windows)]
    fn access_list(path: &Path) -> Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync>> {
        let output = std::process::Command::new(r"C:\Windows\System32\icacls.exe")
            .arg(path)
            .output()?;
        assert!(output.status.success(), "failed to read test ACL");
        Ok(output.stdout)
    }

    #[test]
    #[cfg(windows)]
    fn generated_signing_key_has_protected_windows_permissions()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let dir = std::env::temp_dir().join(format!("ocean-key-acl-{}", random_hex(6)?));
        let _ = load_or_create_signing_key(&dir)?;
        for path in [&dir, &dir.join(SIGNING_SECRET_NAME)] {
            let script = "$acl = Get-Acl -LiteralPath $env:OCEAN_KEY_ACL_TEST_PATH; if (-not $acl.AreAccessRulesProtected) { exit 1 }; foreach ($ace in $acl.Access) { if ($ace.AccessControlType -eq 'Allow' -and $ace.IdentityReference.Translate([System.Security.Principal.SecurityIdentifier]).Value -eq 'S-1-5-32-545') { exit 2 } }; exit 0";
            let output = std::process::Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command", script])
                .env("OCEAN_KEY_ACL_TEST_PATH", path)
                // One inherited from PowerShell 7 names modules this shell cannot load.
                .env_remove("PSModulePath")
                .output()?;
            assert!(
                output.status.success(),
                "unprotected ACL: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    #[cfg(windows)]
    fn an_existing_shared_key_folder_is_refused_and_left_alone()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let dir = std::env::temp_dir().join(format!("ocean-key-shared-{}", random_hex(6)?));
        fs::create_dir_all(&dir)?;
        let result = std::process::Command::new(r"C:\Windows\System32\icacls.exe")
            .arg(&dir)
            .args(["/grant", "*S-1-5-32-545:(OI)(CI)F"])
            .output()?;
        assert!(
            result.status.success(),
            "could not set up ACL: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        fs::write(dir.join(SIGNING_SECRET_NAME), [7u8; 32])?;
        let before = (
            access_list(&dir)?,
            access_list(&dir.join(SIGNING_SECRET_NAME))?,
        );
        assert!(load_or_create_signing_key(&dir).is_err());
        assert!(read_secret_key(&dir, SIGNING_SECRET_NAME).is_err());
        assert_eq!(
            (
                access_list(&dir)?,
                access_list(&dir.join(SIGNING_SECRET_NAME))?
            ),
            before
        );
        assert_eq!(fs::read_dir(&dir)?.count(), 1);
        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    #[cfg(windows)]
    fn a_refused_key_leaves_the_authentication_database_alone()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let dir = std::env::temp_dir().join(format!("ocean-key-order-{}", random_hex(6)?));
        let secrets = dir.join("secrets");
        fs::create_dir_all(&secrets)?;
        fs::write(secrets.join(SIGNING_SECRET_NAME), [7u8; 32])?;
        let database = dir.join("auth.sqlite");
        fs::File::create(&database)?;
        let before = access_list(&secrets)?;
        assert!(AuthStore::open_sqlite(Some(&database), dir.clone(), 0, None, None).is_err());
        assert_eq!(fs::metadata(&database)?.len(), 0);
        assert!(!dir.join("environment-id").exists());
        assert_eq!(access_list(&secrets)?, before);
        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    #[cfg(windows)]
    fn publishing_a_key_never_leaves_it_under_two_names()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = std::env::temp_dir().join(format!("ocean-key-names-{}", random_hex(6)?));
        let done = Arc::new(AtomicBool::new(false));
        // A reader that runs during every publication must always see either
        // no key or a complete single-name key.
        for _ in 0..40 {
            let watched = dir.clone();
            done.store(false, Ordering::SeqCst);
            let stop = done.clone();
            let reader = std::thread::spawn(move || -> io::Result<()> {
                while !stop.load(Ordering::SeqCst) {
                    match read_secret_key(&watched, SIGNING_SECRET_NAME) {
                        Ok(_) => return Ok(()),
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(error) => return Err(error),
                    }
                }
                Ok(())
            });
            let written = load_or_create_secret_key(&dir, SIGNING_SECRET_NAME);
            done.store(true, Ordering::SeqCst);
            written?;
            reader
                .join()
                .map_err(|_| io::Error::other("reader failed"))??;
            fs::remove_dir_all(&dir)?;
        }
        Ok(())
    }

    #[test]
    #[cfg(windows)]
    fn a_failed_publication_can_be_repeated() -> Result<(), Box<dyn std::error::Error + Send + Sync>>
    {
        let dir = std::env::temp_dir().join(format!("ocean-key-retry-{}", random_hex(6)?));
        ocean_windows::create_protected_directory(&dir)?;
        // A folder under the key's name makes the last step fail.
        ocean_windows::create_protected_directory(&dir.join(SIGNING_SECRET_NAME))?;
        assert!(load_or_create_signing_key(&dir).is_err());
        assert_eq!(fs::read_dir(&dir)?.count(), 1);
        fs::remove_dir(dir.join(SIGNING_SECRET_NAME))?;
        // A part written by a run that was cut off is not mistaken for the key.
        drop(ocean_windows::create_protected_file(
            &dir.join(format!("{SIGNING_SECRET_NAME}.cut-off.tmp")),
        )?);
        assert_eq!(load_or_create_signing_key(&dir)?.len(), 32);
        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn concurrent_exchanges_on_independent_connections_spend_grant_once()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let dir = std::env::temp_dir().join(format!("ocean-exchange-race-{}", random_hex(6)?));
        fs::create_dir_all(&dir)?;
        let db_path = dir.join("state.sqlite");
        let seed = Connection::open(&db_path)?;
        let (first, _, pairing) = AuthStore::open_sqlite(
            Some(&db_path),
            dir.clone(),
            4800,
            Some("env-race".into()),
            Some("PAIR-FIRST".into()),
        )?;
        let (second, _, _) = AuthStore::open_sqlite(
            Some(&db_path),
            dir.clone(),
            4800,
            Some("env-race".into()),
            Some("PAIR-SECOND".into()),
        )?;
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let mut workers = Vec::new();
        for store in [first, second] {
            let barrier = barrier.clone();
            let credential = pairing.clone();
            workers.push(std::thread::spawn(move || {
                barrier.wait();
                store
                    .exchange_browser_session(&credential, &HeaderMap::new(), false)
                    .is_ok()
            }));
        }
        let mut successes = 0;
        for worker in workers {
            successes += usize::from(
                worker
                    .join()
                    .map_err(|_| io::Error::other("exchange worker failed"))?,
            );
        }
        assert_eq!(successes, 1);
        let count: i64 =
            seed.query_row("SELECT COUNT(*) FROM auth_sessions", [], |row| row.get(0))?;
        assert_eq!(count, 1);
        drop(seed);
        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn failed_exchange_rolls_back_grant_and_replaced_session_across_connections()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let dir = std::env::temp_dir().join(format!("ocean-exchange-atomic-{}", random_hex(6)?));
        fs::create_dir_all(&dir)?;
        let db_path = dir.join("state.sqlite");
        let external = Connection::open(&db_path)?;
        let (store, _, pairing) = AuthStore::open_sqlite(
            Some(&db_path),
            dir.clone(),
            4800,
            Some("env-atomic".into()),
            Some("ATOMICPAIR".into()),
        )?;
        let (old_token, old_cookie) = store.issue_scoped_session(&["orchestration:read"])?;
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            HeaderValue::from_str(
                old_cookie
                    .to_str()?
                    .split(';')
                    .next()
                    .ok_or("missing cookie")?,
            )?,
        );
        let old_session = store.authenticate_headers(&headers, "GET", "/api/auth/session")?;
        external.execute_batch("CREATE TRIGGER deny_session_insert BEFORE INSERT ON auth_sessions BEGIN SELECT RAISE(ABORT, 'injected failure'); END;")?;
        let mut changes = store.subscribe_changes();
        assert!(
            store
                .exchange_browser_session(&pairing, &headers, false)
                .is_err()
        );
        let consumed: Option<String> = external.query_row(
            "SELECT consumed_at FROM auth_pairing_links WHERE credential = ?1",
            params![pairing],
            |r| r.get(0),
        )?;
        assert!(consumed.is_none());
        assert!(store.is_session_active(&old_session.session_id));
        assert!(changes.try_recv().is_err());
        let oauth = store.exchange_oauth_token(
            &OAuthTokenExchangeInput {
                grant_type: wire_names::TOKEN_EXCHANGE_GRANT_TYPE,
                subject_token: &pairing,
                subject_token_type: wire_names::BOOTSTRAP_TOKEN_TYPE,
                requested_token_type: wire_names::ACCESS_TOKEN_TYPE,
                scope: None,
                client_label: None,
                client_device_type: None,
                client_os: None,
                request_url: "http://127.0.0.1:4800/oauth/token",
            },
            &HeaderMap::new(),
        );
        assert!(oauth.is_err());
        let consumed: Option<String> = external.query_row(
            "SELECT consumed_at FROM auth_pairing_links WHERE credential = ?1",
            params![pairing],
            |r| r.get(0),
        )?;
        assert!(consumed.is_none());
        assert!(changes.try_recv().is_err());
        assert!(!old_token.is_empty());
        drop(external);
        drop(store);
        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn startup_dpop_session_cannot_renew_and_expires()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let dir = std::env::temp_dir().join(format!("ocean-startup-dpop-{}", random_hex(6)?));
        let (store, _, pairing) = AuthStore::open_sqlite(
            None,
            dir.clone(),
            4800,
            Some("env-startup".into()),
            Some("STARTUPPAIR".into()),
        )?;
        let key = SigningKey::from_slice(&[8u8; 32])?;
        let url = "http://127.0.0.1:4800/oauth/token";
        let mut headers = HeaderMap::new();
        headers.insert(
            "dpop",
            HeaderValue::from_str(&make_dpop(&key, "POST", url, "startup-exchange", None)?)?,
        );
        let exchange = |token: &str, token_type: &str, headers: &HeaderMap| {
            store.exchange_oauth_token(
                &OAuthTokenExchangeInput {
                    grant_type: wire_names::TOKEN_EXCHANGE_GRANT_TYPE,
                    subject_token: token,
                    subject_token_type: token_type,
                    requested_token_type: wire_names::ACCESS_TOKEN_TYPE,
                    scope: None,
                    client_label: None,
                    client_device_type: None,
                    client_os: None,
                    request_url: url,
                },
                headers,
            )
        };
        let issued = exchange(&pairing, wire_names::BOOTSTRAP_TOKEN_TYPE, &headers)?;
        let token = issued["access_token"]
            .as_str()
            .ok_or("missing access token")?;
        assert_eq!(issued["expires_in"], 3600);
        let sid = {
            let guard = store
                .inner
                .lock()
                .map_err(|_| io::Error::other("poisoned lock"))?;
            let claims = decode_session_claims(&guard.signing_key, token)?;
            assert_eq!(claims.sub, "administrative-bootstrap");
            assert_eq!(claims.rnw, None);
            claims.sid
        };
        headers.insert(
            "dpop",
            HeaderValue::from_str(&make_dpop(&key, "POST", url, "startup-renew", None)?)?,
        );
        assert!(exchange(token, wire_names::ACCESS_TOKEN_TYPE, &headers).is_err());
        {
            let guard = store
                .inner
                .lock()
                .map_err(|_| io::Error::other("poisoned lock"))?;
            guard.conn.execute("UPDATE auth_sessions SET expires_at = '2000-01-01T00:00:00.000Z' WHERE session_id = ?1", params![sid])?;
        }
        let path = "/api/auth/session";
        let ath = dpop::compute_access_token_hash(token);
        let proof = make_dpop(
            &key,
            "GET",
            "http://127.0.0.1:4800/api/auth/session",
            "startup-expired",
            Some(&ath),
        )?;
        let mut request = HeaderMap::new();
        request.insert(header::HOST, HeaderValue::from_static("127.0.0.1:4800"));
        request.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("DPoP {token}"))?,
        );
        request.insert("dpop", HeaderValue::from_str(&proof)?);
        assert!(matches!(
            store.authenticate_headers(&request, "GET", path),
            Err(AuthFailure::ExpiredSession)
        ));
        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn concurrent_key_creation_publishes_one_complete_key()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let dir = std::env::temp_dir().join(format!("ocean-key-race-{}", random_hex(6)?));
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let mut threads = Vec::new();
        for _ in 0..8 {
            let dir = dir.clone();
            let barrier = barrier.clone();
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                load_or_create_secret_key(&dir, SIGNING_SECRET_NAME)
            }));
        }
        let mut keys = Vec::new();
        for thread in threads {
            keys.push(
                thread
                    .join()
                    .map_err(|_| io::Error::other("key worker failed"))??,
            );
        }
        assert!(keys.iter().all(|key| key.len() == 32 && key == &keys[0]));
        assert_eq!(fs::read_dir(&dir)?.count(), 1);
        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    #[cfg(windows)]
    fn signing_key_rejects_invalid_lengths() -> Result<(), Box<dyn std::error::Error + Send + Sync>>
    {
        let dir = std::env::temp_dir().join(format!("ocean-key-length-{}", random_hex(6)?));
        ocean_windows::create_protected_directory(&dir)?;
        std::io::Write::write_all(
            &mut ocean_windows::create_protected_file(&dir.join(SIGNING_SECRET_NAME))?,
            &[1u8],
        )?;
        let error = load_or_create_secret_key(&dir, SIGNING_SECRET_NAME)
            .err()
            .map(|error| error.kind());
        assert_eq!(error, Some(io::ErrorKind::InvalidData));
        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn revoking_clients_removes_device_trust_and_unspent_pairings()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let dir = std::env::temp_dir().join(format!("ocean-revoke-device-{}", random_hex(6)?));
        let (store, _, pairing) = AuthStore::open_sqlite(
            None,
            dir.clone(),
            4800,
            Some("env-revoke".into()),
            Some("TESTTOKEN123".into()),
        )?;
        let make_session =
            || -> Result<VerifiedSession, Box<dyn std::error::Error + Send + Sync>> {
                let (token, _) = store.issue_scoped_session(&["access:write"])?;
                let mut headers = HeaderMap::new();
                headers.insert(
                    header::AUTHORIZATION,
                    HeaderValue::from_str(&format!("Bearer {token}"))?,
                );
                Ok(store.authenticate_headers(&headers, "GET", "/api/auth/session")?)
            };
        let caller = make_session()?;
        let target = make_session()?;
        let sibling = make_session()?;
        {
            let guard = store
                .inner
                .lock()
                .map_err(|_| io::Error::other("poisoned lock"))?;
            guard.conn.execute("UPDATE auth_sessions SET proof_key_thumbprint = 'device-key' WHERE session_id IN (?1, ?2)", params![target.session_id, sibling.session_id])?;
            guard.conn.execute("UPDATE auth_pairing_links SET proof_key_thumbprint = 'device-key' WHERE credential = ?1", params![pairing])?;
            guard.conn.execute("INSERT INTO auth_connect_devices (proof_key_thumbprint, approved_at) VALUES ('device-key', ?1)", params![format_ms_iso(now_ms())])?;
            guard.conn.execute_batch("CREATE TRIGGER refuse_trust_delete BEFORE DELETE ON auth_connect_devices BEGIN SELECT RAISE(ABORT, 'injected failure'); END;")?;
        }
        assert!(
            store
                .revoke_client_session(&caller, &target.session_id)
                .is_err()
        );
        assert!(store.is_session_active(&target.session_id));
        {
            let guard = store
                .inner
                .lock()
                .map_err(|_| io::Error::other("poisoned lock"))?;
            let revoked: Option<String> = guard.conn.query_row(
                "SELECT revoked_at FROM auth_pairing_links WHERE credential = ?1",
                params![pairing],
                |r| r.get(0),
            )?;
            assert!(revoked.is_none());
            guard
                .conn
                .execute_batch("DROP TRIGGER refuse_trust_delete")?;
        }
        assert!(store.revoke_client_session(&caller, &target.session_id)?);
        assert!(!store.is_session_active(&target.session_id));
        assert!(!store.is_session_active(&sibling.session_id));
        let guard = store
            .inner
            .lock()
            .map_err(|_| io::Error::other("poisoned lock"))?;
        let trust: i64 = guard.conn.query_row(
            "SELECT COUNT(*) FROM auth_connect_devices WHERE proof_key_thumbprint = 'device-key'",
            [],
            |r| r.get(0),
        )?;
        let revoked: Option<String> = guard.conn.query_row(
            "SELECT revoked_at FROM auth_pairing_links WHERE credential = ?1",
            params![pairing],
            |r| r.get(0),
        )?;
        assert_eq!(trust, 0);
        assert!(revoked.is_some());
        drop(guard);
        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn bulk_revocation_preserves_only_callers_device_and_its_bound_grants()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let dir = std::env::temp_dir().join(format!("ocean-revoke-bulk-{}", random_hex(6)?));
        let (store, _, unbound) = AuthStore::open_sqlite(
            None,
            dir.clone(),
            4800,
            Some("env-bulk".into()),
            Some("TESTTOKEN123".into()),
        )?;
        let make_session =
            || -> Result<VerifiedSession, Box<dyn std::error::Error + Send + Sync>> {
                let (token, _) = store.issue_scoped_session(&["access:write"])?;
                let mut headers = HeaderMap::new();
                headers.insert(
                    header::AUTHORIZATION,
                    HeaderValue::from_str(&format!("Bearer {token}"))?,
                );
                Ok(store.authenticate_headers(&headers, "GET", "/api/auth/session")?)
            };
        let caller = make_session()?;
        let same_device = make_session()?;
        let other_device = make_session()?;
        {
            let guard = store
                .inner
                .lock()
                .map_err(|_| io::Error::other("poisoned lock"))?;
            guard.conn.execute("UPDATE auth_sessions SET proof_key_thumbprint = 'keep' WHERE session_id IN (?1, ?2)", params![caller.session_id, same_device.session_id])?;
            guard.conn.execute(
                "UPDATE auth_sessions SET proof_key_thumbprint = 'other' WHERE session_id = ?1",
                params![other_device.session_id],
            )?;
            guard.conn.execute("INSERT INTO auth_connect_devices (proof_key_thumbprint, approved_at) VALUES ('keep', ?1), ('other', ?1)", params![format_ms_iso(now_ms())])?;
        }
        let keep = store.issue_pairing_credential(
            &caller,
            Some(&["access:write".into()]),
            None,
            None,
            Some("keep"),
        )?;
        let other = store.issue_pairing_credential(
            &caller,
            Some(&["access:write".into()]),
            None,
            None,
            Some("other"),
        )?;
        assert!(store.revoke_client_session(&caller, &same_device.session_id)?);
        assert!(store.is_session_active(&caller.session_id));
        assert_eq!(store.revoke_other_sessions(&caller)?, 1);
        assert!(!store.is_session_active(&other_device.session_id));
        let guard = store
            .inner
            .lock()
            .map_err(|_| io::Error::other("poisoned lock"))?;
        let keys = query_ids(
            &guard.conn,
            "SELECT proof_key_thumbprint FROM auth_connect_devices WHERE proof_key_thumbprint <> ?1",
            "",
        )?;
        assert_eq!(keys, vec!["keep"]);
        for (credential, is_revoked) in [
            (unbound.as_str(), true),
            (other["credential"].as_str().ok_or("missing other")?, true),
            (keep["credential"].as_str().ok_or("missing keep")?, false),
        ] {
            let revoked: Option<String> = guard.conn.query_row(
                "SELECT revoked_at FROM auth_pairing_links WHERE credential = ?1",
                params![credential],
                |r| r.get(0),
            )?;
            assert_eq!(revoked.is_some(), is_revoked);
        }
        drop(guard);
        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn dpop_exchange_preserves_grant_subject_and_limits_renewal()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let dir = std::env::temp_dir().join(format!("ocean-grant-subject-{}", random_hex(6)?));
        let (store, _, pairing) = AuthStore::open_sqlite(
            None,
            dir.clone(),
            4800,
            Some("env-grant".into()),
            Some("TESTTOKEN123".into()),
        )?;
        let key = SigningKey::from_slice(&[7u8; 32])?;
        let url = "http://127.0.0.1:4800/oauth/token";
        for (index, (subject, method, renewable)) in [
            ("cloud-connect", "one-time-token", false),
            ("one-time-token", "desktop-bootstrap", false),
            ("one-time-token", "one-time-token", true),
        ]
        .into_iter()
        .enumerate()
        {
            {
                let guard = store
                    .inner
                    .lock()
                    .map_err(|_| io::Error::other("poisoned lock"))?;
                guard.conn.execute(
                    "UPDATE auth_pairing_links SET subject = ?1, method = ?2, consumed_at = NULL WHERE credential = ?3",
                    params![subject, method, pairing],
                )?;
            }
            let mut headers = HeaderMap::new();
            headers.insert(
                "dpop",
                HeaderValue::from_str(&make_dpop(
                    &key,
                    "POST",
                    url,
                    &format!("subject-test-{index}"),
                    None,
                )?)?,
            );
            let result = store.exchange_oauth_token(
                &OAuthTokenExchangeInput {
                    grant_type: wire_names::TOKEN_EXCHANGE_GRANT_TYPE,
                    subject_token: &pairing,
                    subject_token_type: wire_names::BOOTSTRAP_TOKEN_TYPE,
                    requested_token_type: wire_names::ACCESS_TOKEN_TYPE,
                    scope: None,
                    client_label: None,
                    client_device_type: None,
                    client_os: None,
                    request_url: url,
                },
                &headers,
            )?;
            let token = result["access_token"]
                .as_str()
                .ok_or("missing access token")?;
            let guard = store
                .inner
                .lock()
                .map_err(|_| io::Error::other("poisoned lock"))?;
            let claims = decode_session_claims(&guard.signing_key, token)?;
            assert_eq!(claims.sub, subject);
            assert_eq!(claims.rnw, renewable.then_some(1));
            assert_eq!(
                read_session_row(&guard.conn, &claims.sid)?
                    .ok_or("missing session")?
                    .subject,
                subject
            );
            // As in Node, a Connect key that got in is remembered.
            let remembered: i64 =
                guard
                    .conn
                    .query_row("SELECT COUNT(*) FROM auth_connect_devices", [], |r| {
                        r.get(0)
                    })?;
            assert_eq!(remembered, 1, "after {subject}");
        }
        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn the_access_list_hides_the_servers_own_links_and_records_a_denial()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let dir = std::env::temp_dir().join(format!("ocean-access-list-{}", random_hex(6)?));
        let (store, _, startup) = AuthStore::open_sqlite(
            None,
            dir.clone(),
            4800,
            Some("env-access".into()),
            Some("TESTTOKEN123".into()),
        )?;
        let (token, _) = store.issue_scoped_session(&["access:write", "orchestration:read"])?;
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}"))?,
        );
        let caller = store.authenticate_headers(&headers, "GET", "/api/auth/session")?;
        let mut links = Vec::new();
        for _ in 0..4 {
            let scopes = ["orchestration:read".to_string()];
            let issued =
                store.issue_pairing_credential(&caller, Some(&scopes), None, None, None)?;
            links.push(issued["id"].as_str().ok_or("id")?.to_string());
        }
        let [plain, approval, waiting, approved] = links.as_slice() else {
            return Err("four links".into());
        };
        {
            let guard = store
                .inner
                .lock()
                .map_err(|_| io::Error::other("poisoned lock"))?;
            guard.conn.execute(
                "UPDATE auth_pairing_links SET subject = 'mcp-approval:full' WHERE id = ?1",
                params![approval],
            )?;
            for (id, key) in [(waiting, "abcdefgh-waiting"), (approved, "approved-key")] {
                guard.conn.execute(
                    "UPDATE auth_pairing_links SET subject = 'cloud-connect', requires_connect_approval = 1,
                     proof_key_thumbprint = ?1, requested_client_json = '{\"deviceType\":\"mobile\"}' WHERE id = ?2",
                    params![key, id],
                )?;
            }
            guard.conn.execute(
                "INSERT INTO auth_connect_devices (proof_key_thumbprint, approved_at) VALUES ('approved-key', ?1)",
                params![format_ms_iso(now_ms())],
            )?;
        }
        let snapshot = store.auth_access_snapshot(&caller.session_id)?;
        let shown = snapshot["pairingLinks"].as_array().ok_or("links")?;
        let mut ids: Vec<&str> = shown
            .iter()
            .filter_map(|link| link["id"].as_str())
            .collect();
        ids.sort_unstable();
        let mut expected = vec![plain.as_str(), waiting.as_str(), approved.as_str()];
        expected.sort_unstable();
        assert_eq!(ids, expected, "{startup} must not be listed");
        let request = shown
            .iter()
            .find(|link| link["id"] == waiting.as_str())
            .ok_or("waiting link")?;
        assert_eq!(
            request["connectDeviceRequest"],
            json!({"verificationCode": "UVWX-YZ23", "client": {"deviceType": "mobile"}})
        );
        assert!(snapshot["connectDevices"][0]["verificationCode"].is_string());

        // Revoking a waiting request is a denial; an approved one is already answered.
        assert!(store.revoke_pairing_link(&caller, waiting)?);
        assert!(!store.revoke_pairing_link(&caller, approved)?);
        let guard = store
            .inner
            .lock()
            .map_err(|_| io::Error::other("poisoned lock"))?;
        let denied: i64 = guard.conn.query_row(
            "SELECT connect_denied FROM auth_pairing_links WHERE id = ?1",
            params![waiting],
            |r| r.get(0),
        )?;
        assert_eq!(denied, 1);
        // A list that cannot be read is an error, never an empty one.
        guard.conn.execute_batch("DROP TABLE auth_sessions")?;
        drop(guard);
        assert!(store.auth_access_snapshot(&caller.session_id).is_err());
        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn browser_exchange_rejects_existing_session_credentials()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let dir = std::env::temp_dir().join(format!("ocean-browser-exchange-{}", random_hex(6)?));
        let (store, _, pairing) = AuthStore::open_sqlite(
            None,
            dir.clone(),
            4800,
            Some("env-exchange".into()),
            Some("TESTTOKEN123".into()),
        )?;
        let (token, _) = store.issue_scoped_session(&["orchestration:read"])?;
        assert!(
            store
                .exchange_browser_session(&token, &HeaderMap::new(), false)
                .is_err()
        );
        assert!(
            store
                .exchange_browser_session(&pairing, &HeaderMap::new(), false)
                .is_ok()
        );
        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn cookie_auth_rejects_foreign_origins_for_http_and_websocket()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let dir = std::env::temp_dir().join(format!("ocean-cookie-origin-{}", random_hex(6)?));
        let (store, _, _) = AuthStore::open_sqlite(
            None,
            dir.clone(),
            4800,
            Some("env-origin".into()),
            Some("TESTTOKEN123".into()),
        )?;
        let (token, set_cookie) = store.issue_scoped_session(&["orchestration:read"])?;
        let cookie = set_cookie
            .to_str()?
            .split(';')
            .next()
            .ok_or("missing cookie")?;
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, HeaderValue::from_str(cookie)?);
        headers.insert(header::HOST, HeaderValue::from_static("example.test:4800"));
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://example.test:9999"),
        );
        assert!(
            store
                .authenticate_headers(&headers, "GET", "/api/auth/session")
                .is_err()
        );
        assert!(
            store
                .authenticate_ws_upgrade(&headers, None, None, "/ws")
                .is_err()
        );
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://example.test:4800"),
        );
        assert!(
            store
                .authenticate_headers(&headers, "GET", "/api/auth/session")
                .is_ok()
        );
        assert!(
            store
                .authenticate_ws_upgrade(&headers, None, None, "/ws")
                .is_ok()
        );
        headers.insert(header::ORIGIN, HeaderValue::from_static("null"));
        assert!(
            store
                .authenticate_headers(&headers, "GET", "/api/auth/session")
                .is_err()
        );
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://remote.test"),
        );
        headers.insert(
            "x-forwarded-host",
            HeaderValue::from_static("remote.test, proxy.test"),
        );
        assert!(
            store
                .authenticate_headers(&headers, "GET", "/api/auth/session")
                .is_ok()
        );
        headers.remove("x-forwarded-host");
        headers.insert(header::ORIGIN, HeaderValue::from_static("ocean://app"));
        assert!(
            store
                .authenticate_ws_upgrade(&headers, None, None, "/ws")
                .is_ok()
        );
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://other.test"),
        );
        headers.insert("sec-fetch-site", HeaderValue::from_static("same-origin"));
        assert!(
            store
                .authenticate_headers(&headers, "GET", "/api/auth/session")
                .is_ok()
        );
        headers.remove("sec-fetch-site");
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}"))?,
        );
        // As in Node, a cookie is the credential whenever one is sent, so an
        // added header cannot carry a foreign page past the origin check.
        assert!(
            store
                .authenticate_headers(&headers, "GET", "/api/auth/session")
                .is_err()
        );
        headers.remove(header::COOKIE);
        assert!(
            store
                .authenticate_headers(&headers, "GET", "/api/auth/session")
                .is_ok()
        );
        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn mcp_sessions_cannot_authenticate_normal_http_or_websocket_routes()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let dir = std::env::temp_dir().join(format!("ocean-mcp-audience-{}", random_hex(6)?));
        let (store, _, _) = AuthStore::open_sqlite(
            None,
            dir.clone(),
            4800,
            Some("env-mcp".into()),
            Some("TESTTOKEN123".into()),
        )?;
        let (token, _) = store.issue_scoped_session(&["orchestration:read"])?;
        let (mcp_token, session) = {
            let guard = store
                .inner
                .lock()
                .map_err(|_| io::Error::other("poisoned lock"))?;
            let mut claims = decode_session_claims(&guard.signing_key, &token)?;
            guard.conn.execute(
                "UPDATE auth_sessions SET subject = 'mcp-client' WHERE session_id = ?1",
                params![claims.sid],
            )?;
            claims.sub = "mcp-client".into();
            let mcp_token = sign_claims(&guard.signing_key, &claims)?;
            let session = VerifiedSession {
                session_id: claims.sid,
                subject: claims.sub,
                method: claims.method,
                expires_at_ms: claims.exp,
                scopes: vec!["orchestration:read".into()],
                permissions: vec!["orchestration:read".into()],
                proof_key_thumbprint: None,
                deadline_follows_row: false,
            };
            (mcp_token, session)
        };
        let ticket_value = store.issue_ws_ticket(&session, Some("rpc"))?;
        let ticket = ticket_value["ticket"].as_str().ok_or("missing ticket")?;
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {mcp_token}"))?,
        );
        assert!(
            store
                .authenticate_headers(&headers, "GET", "/api/auth/session")
                .is_err()
        );
        assert!(
            store
                .authenticate_ws_upgrade(&HeaderMap::new(), Some(ticket), None, "/ws")
                .is_err()
        );
        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn sqlite_pairing_oauth_dpop_ticket_and_revocation_work_end_to_end()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let dir = std::env::temp_dir().join(format!("ocean-sqlite-auth-{}", random_hex(6)?));
        let (store, env_id, token) = AuthStore::open_sqlite(
            None,
            dir.clone(),
            4800,
            Some("env-1".into()),
            Some("TESTTOKEN123".into()),
        )?;
        assert_eq!(env_id, "env-1");

        // Pairing exchange creates cookie session & consumes pairing link (single use).
        let empty = HeaderMap::new();
        let (_body, set_cookie) = store.exchange_browser_session(&token, &empty, false)?;
        assert!(
            store
                .exchange_browser_session(&token, &empty, false)
                .is_err()
        );

        let cookie_pair = set_cookie.to_str()?.split(';').next().unwrap_or("");
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, HeaderValue::from_str(cookie_pair)?);
        let session = store.authenticate_headers(&headers, "GET", "/api/auth/session")?;

        // Single-use WS ticket.
        let ticket_val = store.issue_ws_ticket(&session, Some("rpc"))?;
        let ticket = ticket_val["ticket"].as_str().unwrap_or("");
        assert!(
            store
                .authenticate_ws_upgrade(&empty, Some(ticket), None, "/ws")
                .is_ok()
        );
        assert!(
            store
                .authenticate_ws_upgrade(&empty, Some(ticket), None, "/ws")
                .is_err()
        );

        // Mint pairing link with narrowed scopes -> OAuth DPoP exchange -> reject Bearer downgrade -> renew.
        let link = store.issue_pairing_credential(
            &session,
            Some(&["orchestration:read".into(), "orchestration:operate".into()]),
            Some("phone"),
            Some(300),
            None,
        )?;
        let cred = link["credential"].as_str().unwrap_or("");
        // Narrowing only: requesting settings:write fails without consuming the link.
        let mut post_headers = HeaderMap::new();
        post_headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:4800"));
        assert!(matches!(
            store.exchange_oauth_token(
                &OAuthTokenExchangeInput {
                    grant_type: wire_names::TOKEN_EXCHANGE_GRANT_TYPE,
                    subject_token: cred,
                    subject_token_type: wire_names::BOOTSTRAP_TOKEN_TYPE,
                    requested_token_type: wire_names::ACCESS_TOKEN_TYPE,
                    scope: Some("settings:write"),
                    client_label: Some("phone"),
                    client_device_type: Some("mobile"),
                    client_os: Some("iOS"),
                    request_url: "http://127.0.0.1:4800/oauth/token",
                },
                &post_headers,
            ),
            Err(AuthFailure::InvalidRequest("scope_not_granted"))
        ));

        let key = SigningKey::from_slice(&[9u8; 32])?;
        let proof1 = make_dpop(
            &key,
            "POST",
            "http://127.0.0.1:4800/oauth/token",
            "jti-ex-1",
            None,
        )?;
        post_headers.insert("dpop", HeaderValue::from_str(&proof1)?);
        let oauth = store.exchange_oauth_token(
            &OAuthTokenExchangeInput {
                grant_type: wire_names::TOKEN_EXCHANGE_GRANT_TYPE,
                subject_token: cred,
                subject_token_type: wire_names::BOOTSTRAP_TOKEN_TYPE,
                requested_token_type: wire_names::ACCESS_TOKEN_TYPE,
                scope: Some("orchestration:read"),
                client_label: Some("phone"),
                client_device_type: Some("mobile"),
                client_os: Some("iOS"),
                request_url: "http://127.0.0.1:4800/oauth/token",
            },
            &post_headers,
        )?;
        let access_tok = oauth["access_token"].as_str().unwrap_or("");
        assert_eq!(oauth["token_type"], "DPoP");
        assert_eq!(oauth["scope"], "orchestration:read");

        // Downgrading DPoP token to Bearer MUST fail.
        let mut bearer_hdr = HeaderMap::new();
        bearer_hdr.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {access_tok}"))?,
        );
        assert!(
            store
                .authenticate_headers(&bearer_hdr, "GET", "/api/auth/session")
                .is_err()
        );

        // Using DPoP token with valid ath proof succeeds; replaying proof fails.
        let ath = dpop::compute_access_token_hash(access_tok);
        let proof2 = make_dpop(
            &key,
            "GET",
            "http://127.0.0.1:4800/api/auth/session",
            "jti-use-1",
            Some(&ath),
        )?;
        let mut dpop_hdr = HeaderMap::new();
        dpop_hdr.insert(header::HOST, HeaderValue::from_static("127.0.0.1:4800"));
        dpop_hdr.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("DPoP {access_tok}"))?,
        );
        dpop_hdr.insert("dpop", HeaderValue::from_str(&proof2)?);
        let dpop_session = store.authenticate_headers(&dpop_hdr, "GET", "/api/auth/session")?;
        assert!(
            store
                .authenticate_headers(&dpop_hdr, "GET", "/api/auth/session")
                .is_err()
        );

        // Cannot revoke self, can revoke other session.
        assert!(matches!(
            store.revoke_client_session(&session, &session.session_id),
            Err(AuthFailure::CurrentSessionRevokeForbidden)
        ));
        assert!(store.revoke_client_session(&session, &dpop_session.session_id)?);
        assert!(!store.is_session_active(&dpop_session.session_id));

        // Access snapshot exposes no raw credentials.
        let snap = store.auth_access_snapshot(&session.session_id)?.to_string();
        assert!(!snap.contains(cred));
        assert!(!snap.contains(access_tok));

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
