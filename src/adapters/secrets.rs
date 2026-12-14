//! Local `0o600` provider secrets vault, safe driver env injection, and OAuth
//! login output parsing helpers (Ticket T2).
//!
//! Secrets are persisted strictly under `<hub_home>/secrets.json` (default
//! `~/.swarm-runner/secrets.json`) and NEVER inside any git repository tree.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::adapters::platform::atomic_replace_file;
use crate::core::error::CoreError;
use crate::core::secrets::{
    SecretSummary, build_secret_summaries, mask_secret_value, redact_text_with_secrets,
    validate_secret_key, validate_secret_value,
};

const VAULT_SCHEMA_VERSION: u32 = 1;

static VAULT_WRITE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

#[derive(Debug, Error)]
pub enum SecretsError {
    #[error("{0}")]
    Core(#[from] CoreError),

    #[error("failed to read or write secrets vault '{path}': {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },

    #[error("failed to parse secrets vault '{path}': {source}")]
    Parse {
        path: PathBuf,
        source: serde_json::Error,
    },

    #[error("failed to serialize secrets vault: {source}")]
    Serialize { source: serde_json::Error },
}

#[derive(Clone, Serialize, Deserialize)]
struct StoredSecretEntry {
    value: String,
    updated_at_utc: String,
}

impl fmt::Debug for StoredSecretEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredSecretEntry")
            .field("value", &"[REDACTED]")
            .field("updated_at_utc", &self.updated_at_utc)
            .finish()
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct SecretsVaultFile {
    #[serde(default = "default_vault_version")]
    version: u32,
    #[serde(default)]
    secrets: BTreeMap<String, StoredSecretEntry>,
}

const fn default_vault_version() -> u32 {
    VAULT_SCHEMA_VERSION
}

impl Default for SecretsVaultFile {
    fn default() -> Self {
        Self {
            version: VAULT_SCHEMA_VERSION,
            secrets: BTreeMap::new(),
        }
    }
}

impl fmt::Debug for SecretsVaultFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let keys: Vec<&String> = self.secrets.keys().collect();
        f.debug_struct("SecretsVaultFile")
            .field("version", &self.version)
            .field("keys", &keys)
            .finish()
    }
}

/// Canonical path to the local `0o600` secrets vault (`<hub_home>/secrets.json`).
pub fn secrets_vault_path(hub_home: &Path) -> PathBuf {
    hub_home.join("secrets.json")
}

/// Lists safe masked summaries for all known provider keys plus any custom stored keys.
pub fn list_secret_summaries(hub_home: &Path) -> Result<Vec<SecretSummary>, SecretsError> {
    let vault = read_vault_file(hub_home)?;
    let mut stored = BTreeMap::new();
    for (key, entry) in vault.secrets {
        if validate_secret_key(&key).is_ok() && validate_secret_value(&entry.value).is_ok() {
            stored.insert(key, (entry.value, entry.updated_at_utc));
        }
    }
    Ok(build_secret_summaries(&stored))
}

/// Validates and atomically persists a secret into `<hub_home>/secrets.json` with `0o600`
/// permissions on Unix. Returns strictly the safe `SecretSummary` (never echoes the raw value).
pub fn set_secret(hub_home: &Path, key: &str, value: &str) -> Result<SecretSummary, SecretsError> {
    let valid_key = validate_secret_key(key)?;
    let valid_value = validate_secret_value(value)?;

    let _guard = VAULT_WRITE_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let mut vault = read_vault_file(hub_home)?;
    let now = Utc::now().to_rfc3339();
    let masked_hint = mask_secret_value(&valid_value);
    vault.version = VAULT_SCHEMA_VERSION;
    vault.secrets.insert(
        valid_key.clone(),
        StoredSecretEntry {
            value: valid_value,
            updated_at_utc: now.clone(),
        },
    );
    write_vault_file_atomic(hub_home, &vault)?;

    Ok(SecretSummary {
        key: valid_key,
        configured: true,
        masked_hint: Some(masked_hint),
        updated_at_utc: Some(now),
    })
}

/// Validates `key` and removes it from `<hub_home>/secrets.json` atomically (idempotent if absent).
pub fn delete_secret(hub_home: &Path, key: &str) -> Result<String, SecretsError> {
    let valid_key = validate_secret_key(key)?;

    let _guard = VAULT_WRITE_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let path = secrets_vault_path(hub_home);
    if !path.is_file() {
        return Ok(valid_key);
    }

    let mut vault = read_vault_file(hub_home)?;
    if vault.secrets.remove(&valid_key).is_some() {
        write_vault_file_atomic(hub_home, &vault)?;
    }
    Ok(valid_key)
}

/// Loads all validated `KEY -> VALUE` pairs from `<hub_home>/secrets.json`.
///
/// Re-validates every key and value against the pure-core policy so a tampered vault file
/// can never inject reserved system environment variables (`PATH`, `DYLD_*`, `LD_PRELOAD`, etc.).
/// Returns an empty map when the vault file does not exist or cannot be read.
pub fn load_secret_env_map(hub_home: &Path) -> BTreeMap<String, String> {
    let Ok(vault) = read_vault_file(hub_home) else {
        return BTreeMap::new();
    };
    let mut out = BTreeMap::new();
    for (key, entry) in vault.secrets {
        if validate_secret_key(&key).is_ok() && validate_secret_value(&entry.value).is_ok() {
            out.insert(key, entry.value);
        }
    }
    out
}

/// Scrubs all stored vault secret values from `text`.
pub fn redact_with_vault_secrets(hub_home: &Path, text: &str) -> String {
    let vault = load_secret_env_map(hub_home);
    redact_with_env_map(&vault, text)
}

/// Scrubs all secret values present in `vault` from `text`.
pub fn redact_with_env_map(vault: &BTreeMap<String, String>, text: &str) -> String {
    if vault.is_empty() || text.is_empty() {
        return text.to_owned();
    }
    let refs: Vec<&str> = vault.values().map(String::as_str).collect();
    redact_text_with_secrets(text, &refs)
}

/// Injects stored vault env vars into a `tokio::process::Command` without overwriting
/// non-empty explicit overrides already present in the process environment.
pub fn apply_vault_env_tokio(cmd: &mut tokio::process::Command, hub_home: &Path) {
    apply_vault_env_tokio_filtered(cmd, hub_home, &[]);
}

/// Injects stored vault env vars into a `tokio::process::Command`, skipping any keys listed
/// in `excluded_keys` and preserving non-empty explicit process environment overrides.
pub fn apply_vault_env_tokio_filtered(
    cmd: &mut tokio::process::Command,
    hub_home: &Path,
    excluded_keys: &[&str],
) {
    let vault = load_secret_env_map(hub_home);
    apply_env_map_tokio(cmd, &vault, excluded_keys);
}

/// Applies a pre-loaded vault env map onto a `tokio::process::Command`, skipping `excluded_keys`
/// and preserving non-empty explicit process environment overrides.
pub fn apply_env_map_tokio(
    cmd: &mut tokio::process::Command,
    vault: &BTreeMap<String, String>,
    excluded_keys: &[&str],
) {
    for (key, value) in vault {
        if key == crate::core::secrets::OPENAI_ROUTING_KEY || excluded_keys.contains(&key.as_str())
        {
            continue;
        }
        let has_explicit_override = std::env::var(key).is_ok_and(|v| !v.trim().is_empty());
        if !has_explicit_override {
            cmd.env(key, value);
        }
    }
}

fn read_vault_file(hub_home: &Path) -> Result<SecretsVaultFile, SecretsError> {
    let path = secrets_vault_path(hub_home);
    if !path.is_file() {
        return Ok(SecretsVaultFile::default());
    }
    let raw = fs::read_to_string(&path).map_err(|source| SecretsError::Io {
        path: path.clone(),
        source,
    })?;
    if raw.trim().is_empty() {
        return Ok(SecretsVaultFile::default());
    }
    serde_json::from_str(&raw).map_err(|source| SecretsError::Parse { path, source })
}

fn ensure_hub_home_dir(hub_home: &Path) -> Result<(), SecretsError> {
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
            .map_err(|source| SecretsError::Io {
                path: hub_home.to_path_buf(),
                source,
            })?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(hub_home).map_err(|source| SecretsError::Io {
            path: hub_home.to_path_buf(),
            source,
        })?;
    }
    Ok(())
}

fn write_vault_file_atomic(hub_home: &Path, vault: &SecretsVaultFile) -> Result<(), SecretsError> {
    ensure_hub_home_dir(hub_home)?;

    let encoded =
        serde_json::to_string_pretty(vault).map_err(|source| SecretsError::Serialize { source })?;
    let target = secrets_vault_path(hub_home);
    let tmp_path = hub_home.join(format!("secrets.json.{}.tmp", Uuid::new_v4().simple()));

    let write_res: Result<(), std::io::Error> = (|| {
        let mut file = open_temp_secret_file(&tmp_path)?;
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
        return Err(SecretsError::Io {
            path: target,
            source,
        });
    }
    Ok(())
}

#[cfg(unix)]
fn open_temp_secret_file(path: &Path) -> std::io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn open_temp_secret_file(path: &Path) -> std::io::Result<fs::File> {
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

/// Removes ANSI CSI escape sequences so terminal styling never breaks URL or code extraction.
pub fn strip_ansi_codes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            let _ = chars.next();
            for next_ch in chars.by_ref() {
                if ('@'..='~').contains(&next_ch) {
                    break;
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

/// Extracts the first OAuth verification URL (`https://...` or loopback `http://127.0.0.1` /
/// `http://localhost`) emitted by a provider login CLI.
pub fn extract_oauth_url(output: &str) -> Option<String> {
    let clean = strip_ansi_codes(output);
    for token in clean.split_whitespace() {
        let trimmed = token.trim_matches(|c: char| {
            matches!(
                c,
                '"' | '\'' | '(' | ')' | '[' | ']' | '<' | '>' | '{' | '}' | ',' | ';' | '.' | '`'
            )
        });
        if trimmed.len() > 10
            && (trimmed.starts_with("https://")
                || trimmed.starts_with("http://localhost")
                || trimmed.starts_with("http://127.0.0.1"))
        {
            return Some(trimmed.to_owned());
        }
    }
    None
}

/// Extracts a short OAuth device verification code (e.g. `ABCD-1234`) if emitted on a line
/// mentioning code/device/verification prompts.
pub fn extract_device_code(output: &str) -> Option<String> {
    let clean = strip_ansi_codes(output);
    for line in clean.lines() {
        let lower = line.to_ascii_lowercase();
        if !(lower.contains("code") || lower.contains("enter") || lower.contains("device")) {
            continue;
        }
        for raw_token in line.split_whitespace() {
            let token = raw_token.trim_matches(|c: char| {
                matches!(
                    c,
                    '"' | '\'' | '(' | ')' | '[' | ']' | '<' | '>' | ',' | ';' | '.' | ':' | '`'
                )
            });
            if is_device_code_token(token) {
                return Some(token.to_owned());
            }
        }
    }
    None
}

fn is_device_code_token(token: &str) -> bool {
    let Some((left, right)) = token.split_once('-') else {
        return false;
    };
    if right.contains('-') {
        return false;
    }
    let valid_part = |part: &str| {
        (3..=5).contains(&part.len())
            && part
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    };
    valid_part(left) && valid_part(right)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "unit tests assert vault invariants directly"
)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn vault_roundtrip_enforces_0600_and_never_exposes_raw_value_in_debug() {
        let tmp = TempDir::new().expect("tempdir");
        let hub_home = tmp.path().join("vault-home");

        let secret = "sk-ant-api03-SUPER_SECRET_UNIT_TEST_9876";
        let summary = set_secret(&hub_home, "ANTHROPIC_API_KEY", secret).expect("set secret");
        assert!(summary.configured);
        assert_eq!(summary.key, "ANTHROPIC_API_KEY");
        assert_eq!(summary.masked_hint.as_deref(), Some("sk-...9876"));
        assert!(!format!("{summary:?}").contains(secret));

        let vault_path = secrets_vault_path(&hub_home);
        assert!(vault_path.is_file());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&vault_path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
            let dir_mode = fs::metadata(&hub_home)
                .expect("dir metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700);
        }

        let env_map = load_secret_env_map(&hub_home);
        assert_eq!(
            env_map.get("ANTHROPIC_API_KEY").map(String::as_str),
            Some(secret)
        );

        let redacted = redact_with_vault_secrets(&hub_home, &format!("auth failed: {secret}"));
        assert_eq!(redacted, "auth failed: [REDACTED]");

        delete_secret(&hub_home, "ANTHROPIC_API_KEY").expect("delete secret");
        assert!(!load_secret_env_map(&hub_home).contains_key("ANTHROPIC_API_KEY"));
    }

    #[test]
    fn oauth_parsers_extract_url_and_device_code_through_ansi_sequences() {
        let raw = "\x1b[32mOpen:\x1b[0m https://auth.example.com/device?user=1.\nEnter code: \x1b[1mWXYZ-9876\x1b[0m to continue.";
        assert_eq!(
            extract_oauth_url(raw).as_deref(),
            Some("https://auth.example.com/device?user=1")
        );
        assert_eq!(extract_device_code(raw).as_deref(), Some("WXYZ-9876"));
    }
}
