//! Persistent `0o600` remote access configuration, pairing token store, and
//! LAN/Tailscale IP detection adapter (Ticket T4).
//!
//! Configuration and signing secret are persisted strictly under
//! `<hub_home>/remote.json` (default `~/.swarm-runner/remote.json`) with
//! atomic writes and `0o600` Unix permissions — NEVER inside git repositories.

use std::fmt;
use std::fs;
use std::io::Write;
use std::net::{IpAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::adapters::platform::atomic_replace_file;
use crate::core::remote_auth::{PairingTokenRecord, consume_pairing_token, mint_session_token};

pub const DEFAULT_BIND_ADDR: &str = "127.0.0.1";
pub const REMOTE_BIND_ADDR: &str = "0.0.0.0";
const MIN_PAIR_TTL_SECS: u64 = 30;
const MAX_PAIR_TTL_SECS: u64 = 60 * 60 * 24;
const MAX_RETAINED_PAIR_TOKENS: usize = 32;

static REMOTE_CONFIG_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

#[derive(Debug, Error)]
pub enum RemoteAuthError {
    #[error(
        "invalid bind IP address '{0}': expected an IPv4 or IPv6 literal (e.g. 127.0.0.1, 0.0.0.0, ::1)"
    )]
    InvalidBindAddr(String),

    #[error("failed to read or write remote config '{path}': {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },

    #[error("failed to parse remote config '{path}': {source}")]
    Parse {
        path: PathBuf,
        source: serde_json::Error,
    },

    #[error("failed to serialize remote config: {source}")]
    Serialize { source: serde_json::Error },
}

/// Persisted `<hub_home>/remote.json` configuration.
#[derive(Clone, Serialize, Deserialize)]
pub struct RemoteAccessConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_bind_addr")]
    pub bind_addr: String,
    #[serde(default)]
    pub secret: String,
    #[serde(default)]
    pub active_pair_tokens: Vec<PairingTokenRecord>,
}

fn default_bind_addr() -> String {
    DEFAULT_BIND_ADDR.to_owned()
}

impl Default for RemoteAccessConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind_addr: default_bind_addr(),
            secret: String::new(),
            active_pair_tokens: Vec::new(),
        }
    }
}

impl fmt::Debug for RemoteAccessConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteAccessConfig")
            .field("enabled", &self.enabled)
            .field("bind_addr", &self.bind_addr)
            .field("secret", &"[REDACTED]")
            .field("active_pair_tokens_count", &self.active_pair_tokens.len())
            .finish()
    }
}

/// Safe HTTP/UI projection of `<hub_home>/remote.json` — NEVER exposes the raw
/// HMAC signing `secret` or stored pairing tokens.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemoteSettingsView {
    pub enabled: bool,
    pub bind_addr: String,
    pub active_pairing_tokens: usize,
    pub suggested_host: String,
    pub port: u16,
    pub config_path: String,
}

/// Newly generated one-time pairing credential returned to the owner upon
/// explicit creation (`swarm-runner pair` or `PUT /api/settings/remote`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PairingGrant {
    pub token: String,
    pub url: String,
    pub expires_at_epoch_secs: u64,
    pub ttl_secs: u64,
}

/// Canonical path to the `0o600` remote access configuration file (`<hub_home>/remote.json`).
pub fn remote_config_path(hub_home: &Path) -> PathBuf {
    hub_home.join("remote.json")
}

/// Current UTC Unix timestamp in seconds.
pub fn now_epoch_secs() -> u64 {
    u64::try_from(Utc::now().timestamp()).unwrap_or(0)
}

/// Validates and canonicalizes a bind IP address string.
pub fn validate_bind_addr(raw: &str) -> Result<String, RemoteAuthError> {
    let trimmed = raw.trim();
    let parsed = trimmed
        .parse::<IpAddr>()
        .map_err(|_parse_err| RemoteAuthError::InvalidBindAddr(trimmed.to_owned()))?;
    Ok(parsed.to_string())
}

/// Loads `<hub_home>/remote.json`, creating it atomically with `0o600`
/// permissions and a freshly generated 256-bit CSPRNG secret if missing or
/// lacking a signing secret.
#[cfg(test)]
fn load_or_init_remote_config(hub_home: &Path) -> Result<RemoteAccessConfig, RemoteAuthError> {
    let _guard = REMOTE_CONFIG_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    load_or_init_locked(hub_home)
}

/// Reads `<hub_home>/remote.json` without creating it on disk if absent.
/// Returns a safe default (`enabled = false`, `bind_addr = "127.0.0.1"`) when
/// the file does not exist yet.
pub fn read_remote_config(hub_home: &Path) -> Result<RemoteAccessConfig, RemoteAuthError> {
    let path = remote_config_path(hub_home);
    if !path.is_file() {
        return Ok(RemoteAccessConfig::default());
    }
    read_remote_config_raw(&path)
}

/// Updates `enabled` and/or `bind_addr` in `<hub_home>/remote.json` atomically
/// with `0o600` permissions, auto-initializing a strong secret if needed.
pub fn update_remote_settings(
    hub_home: &Path,
    enabled: Option<bool>,
    bind_addr: Option<&str>,
) -> Result<RemoteAccessConfig, RemoteAuthError> {
    let validated_bind = match bind_addr {
        Some(raw) => Some(validate_bind_addr(raw)?),
        None => None,
    };

    let _guard = REMOTE_CONFIG_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let mut cfg = load_or_init_locked(hub_home)?;
    if let Some(flag) = enabled {
        cfg.enabled = flag;
    }
    if let Some(addr) = validated_bind {
        cfg.bind_addr = addr;
    }
    write_remote_config_atomic(hub_home, &cfg)?;
    Ok(cfg)
}

/// Generates a fresh, cryptographically strong one-time pairing token,
/// persists it in `<hub_home>/remote.json` with `0o600` permissions, and
/// optionally enables remote access.
pub fn create_pairing_token(
    hub_home: &Path,
    ttl_secs: u64,
    enable_remote: bool,
) -> Result<(PairingTokenRecord, RemoteAccessConfig), RemoteAuthError> {
    let _guard = REMOTE_CONFIG_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let mut cfg = load_or_init_locked(hub_home)?;
    let now = now_epoch_secs();
    let bounded_ttl = ttl_secs.clamp(MIN_PAIR_TTL_SECS, MAX_PAIR_TTL_SECS);

    // Prune already-used or expired tokens before appending a new one.
    cfg.active_pair_tokens
        .retain(|rec| !rec.used && now <= rec.expires_at_epoch_secs);

    let record = PairingTokenRecord {
        token: generate_random_hex_secret(),
        created_at_epoch_secs: now,
        expires_at_epoch_secs: now.saturating_add(bounded_ttl),
        used: false,
    };
    cfg.active_pair_tokens.push(record.clone());
    if cfg.active_pair_tokens.len() > MAX_RETAINED_PAIR_TOKENS {
        let excess = cfg.active_pair_tokens.len() - MAX_RETAINED_PAIR_TOKENS;
        cfg.active_pair_tokens.drain(..excess);
    }
    if enable_remote {
        cfg.enabled = true;
    }

    write_remote_config_atomic(hub_home, &cfg)?;
    Ok((record, cfg))
}

/// Attempts to consume a one-time pairing token in constant time.
///
/// On success, marks the token `used = true`, persists `<hub_home>/remote.json`
/// atomically so replay fails across requests and restarts, and returns a
/// newly minted HMAC-SHA256 signed session token (`v1.<now>.<mac>`).
pub fn redeem_pairing_token(
    hub_home: &Path,
    candidate: &str,
) -> Result<Option<String>, RemoteAuthError> {
    let trimmed = candidate.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    let _guard = REMOTE_CONFIG_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let path = remote_config_path(hub_home);
    if !path.is_file() {
        return Ok(None);
    }
    let mut cfg = read_remote_config_raw(&path)?;
    if cfg.secret.trim().is_empty() {
        return Ok(None);
    }

    let now = now_epoch_secs();
    if !consume_pairing_token(&mut cfg.active_pair_tokens, trimmed, now) {
        return Ok(None);
    }

    write_remote_config_atomic(hub_home, &cfg)?;
    Ok(Some(mint_session_token(&cfg.secret, now)))
}

/// Builds a safe, secret-free settings view for HTTP/UI inspection.
pub fn build_remote_settings_view(
    hub_home: &Path,
    port: u16,
) -> Result<RemoteSettingsView, RemoteAuthError> {
    let cfg = read_remote_config(hub_home)?;
    let now = now_epoch_secs();
    let active_pairing_tokens = cfg
        .active_pair_tokens
        .iter()
        .filter(|rec| !rec.used && now <= rec.expires_at_epoch_secs)
        .count();
    Ok(RemoteSettingsView {
        enabled: cfg.enabled,
        bind_addr: if cfg.bind_addr.trim().is_empty() {
            DEFAULT_BIND_ADDR.to_owned()
        } else {
            cfg.bind_addr
        },
        active_pairing_tokens,
        suggested_host: detect_lan_or_tailscale_ip(),
        port,
        config_path: remote_config_path(hub_home).to_string_lossy().into_owned(),
    })
}

/// Detects the preferred reachable Tailscale (`100.64.0.0/10`) or LAN IPv4
/// address without sending any packets on the wire, falling back to `127.0.0.1`.
pub fn detect_lan_or_tailscale_ip() -> String {
    // 1. Prefer Tailscale interface if a route to MagicDNS (100.100.100.100) exists.
    if let Some(ip) = probe_outbound_ip("100.100.100.100:53") {
        if is_tailscale_cgnat(ip) {
            return ip.to_string();
        }
    }
    // 2. Otherwise detect primary LAN outbound interface IPv4.
    if let Some(ip) = probe_outbound_ip("1.1.1.1:80") {
        if !ip.is_loopback() && !ip.is_unspecified() {
            return ip.to_string();
        }
    }
    DEFAULT_BIND_ADDR.to_owned()
}

/// Formats a one-time pairing URL (`http://<host>:<port>/pair?token=<token>`),
/// bracketing bare IPv6 literals per RFC 3986.
pub fn build_pairing_url(host: &str, port: u16, token: &str) -> String {
    let host_part = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    format!("http://{host_part}:{port}/pair?token={token}")
}

fn probe_outbound_ip(target: &str) -> Option<IpAddr> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect(target).ok()?;
    Some(sock.local_addr().ok()?.ip())
}

const fn is_tailscale_cgnat(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, _, _] = v4.octets();
            a == 100 && matches!(b, 64..=127)
        }
        IpAddr::V6(_) => false,
    }
}

fn load_or_init_locked(hub_home: &Path) -> Result<RemoteAccessConfig, RemoteAuthError> {
    let path = remote_config_path(hub_home);
    let mut cfg = if path.is_file() {
        read_remote_config_raw(&path)?
    } else {
        RemoteAccessConfig::default()
    };

    let mut needs_write = !path.is_file();
    if cfg.secret.trim().is_empty() {
        cfg.secret = generate_random_hex_secret();
        needs_write = true;
    }
    if cfg.bind_addr.trim().is_empty() {
        DEFAULT_BIND_ADDR.clone_into(&mut cfg.bind_addr);
        needs_write = true;
    }

    if needs_write {
        write_remote_config_atomic(hub_home, &cfg)?;
    }
    Ok(cfg)
}

fn read_remote_config_raw(path: &Path) -> Result<RemoteAccessConfig, RemoteAuthError> {
    let raw = fs::read_to_string(path).map_err(|source| RemoteAuthError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if raw.trim().is_empty() {
        return Ok(RemoteAccessConfig::default());
    }
    serde_json::from_str(&raw).map_err(|source| RemoteAuthError::Parse {
        path: path.to_path_buf(),
        source,
    })
}

/// Generates 32 cryptographically strong random bytes (256 bits) encoded as 64
/// lowercase hexadecimal characters using OS CSPRNG (`/dev/urandom` on Unix,
/// falling back to `uuid::Uuid::new_v4()` backed by OS `getrandom`).
fn generate_random_hex_secret() -> String {
    #[cfg(unix)]
    {
        use std::fmt::Write as _;
        use std::io::Read;
        if let Ok(mut f) = fs::File::open("/dev/urandom") {
            let mut buf = [0u8; 32];
            if f.read_exact(&mut buf).is_ok() {
                let mut hex = String::with_capacity(64);
                for b in buf {
                    let _ = write!(&mut hex, "{b:02x}");
                }
                return hex;
            }
        }
    }
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

fn ensure_hub_home_dir(hub_home: &Path) -> Result<(), RemoteAuthError> {
    if hub_home.is_dir() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(hub_home)
            .map_err(|source| RemoteAuthError::Io {
                path: hub_home.to_path_buf(),
                source,
            })?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(hub_home).map_err(|source| RemoteAuthError::Io {
            path: hub_home.to_path_buf(),
            source,
        })?;
    }
    Ok(())
}

fn write_remote_config_atomic(
    hub_home: &Path,
    cfg: &RemoteAccessConfig,
) -> Result<(), RemoteAuthError> {
    ensure_hub_home_dir(hub_home)?;

    let encoded = serde_json::to_string_pretty(cfg)
        .map_err(|source| RemoteAuthError::Serialize { source })?;
    let target = remote_config_path(hub_home);
    let tmp_path = hub_home.join(format!("remote.json.{}.tmp", Uuid::new_v4().simple()));

    let write_res: Result<(), std::io::Error> = (|| {
        let mut file = open_temp_remote_file(&tmp_path)?;
        file.write_all(encoded.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        drop(file);
        enforce_owner_only_permissions(&tmp_path)?;
        atomic_replace_file(&tmp_path, &target)?;
        Ok(())
    })();

    if let Err(source) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(RemoteAuthError::Io {
            path: target,
            source,
        });
    }
    Ok(())
}

#[cfg(unix)]
fn open_temp_remote_file(path: &Path) -> std::io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn open_temp_remote_file(path: &Path) -> std::io::Result<fs::File> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

#[cfg(unix)]
fn enforce_owner_only_permissions(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
#[allow(
    clippy::unnecessary_wraps,
    reason = "matches the unix signature; Windows has no mode bits to set"
)]
fn enforce_owner_only_permissions(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "unit tests assert remote config persistence and permissions directly"
)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::core::remote_auth::{DEFAULT_SESSION_MAX_AGE_SECS, verify_session_token};

    #[test]
    fn remote_config_enforces_0600_and_single_use_pairing_redemption() {
        let tmp = TempDir::new().expect("tempdir");
        let hub_home = tmp.path().join("remote-home");

        let cfg = load_or_init_remote_config(&hub_home).expect("init remote config");
        assert!(!cfg.enabled);
        assert_eq!(cfg.bind_addr, "127.0.0.1");
        assert_eq!(cfg.secret.len(), 64);
        assert!(!format!("{cfg:?}").contains(&cfg.secret));

        let path = remote_config_path(&hub_home);
        assert!(path.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).expect("file meta").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            let dir_mode = fs::metadata(&hub_home)
                .expect("dir meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700);
        }

        let (pair, updated) = create_pairing_token(&hub_home, 600, true).expect("create pair");
        assert!(updated.enabled);
        assert_eq!(pair.token.len(), 64);

        let session = redeem_pairing_token(&hub_home, &pair.token)
            .expect("redeem")
            .expect("valid session token");
        assert!(verify_session_token(
            &session,
            &updated.secret,
            now_epoch_secs(),
            DEFAULT_SESSION_MAX_AGE_SECS
        ));

        // Immediate replay MUST fail closed.
        let replay = redeem_pairing_token(&hub_home, &pair.token).expect("replay check");
        assert!(replay.is_none());
    }
}
