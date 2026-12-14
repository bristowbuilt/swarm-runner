//! Pure-core validation, masking, redaction, and safe summary contracts for
//! the in-app provider secrets vault (Ticket T2).
//!
//! Pure core isolation: this module performs zero filesystem, process, network,
//! database, or async I/O.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::core::error::CoreError;

/// Vault-only opt-in for direct `OpenAI` routing. Never inject this into agent processes.
pub const OPENAI_ROUTING_KEY: &str = "SWARM_OPENAI_ROUTING_KEY";

/// Canonical set of known provider API secret environment variable keys,
/// ordered for standard display in secret summaries.
pub const KNOWN_PROVIDER_SECRET_KEYS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "GEMINI_API_KEY",
    "OPENROUTER_API_KEY",
    "DEEPSEEK_API_KEY",
];

/// Canonical set of known external integration secret environment variable keys
/// (GitHub & Linear), stored in the local `0o600` secrets vault.
pub const KNOWN_INTEGRATION_SECRET_KEYS: &[&str] = &["GITHUB_TOKEN", "LINEAR_API_KEY"];

/// Safe, serializable metadata summary for a provider or custom secret.
///
/// Structurally excludes raw secret values so JSON serialization and UI/API
/// payloads cannot leak credentials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretSummary {
    pub key: String,
    pub configured: bool,
    pub masked_hint: Option<String>,
    pub updated_at_utc: Option<String>,
}

const RESERVED_SYSTEM_ENV_KEYS: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "SHELL",
    "TERM",
    "TMPDIR",
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "IFS",
    "ENV",
    "BASH_ENV",
    "RUSTFLAGS",
];

fn is_reserved_system_env_key(key: &str) -> bool {
    RESERVED_SYSTEM_ENV_KEYS.contains(&key) || key.starts_with("DYLD_")
}

/// Validate a secret environment variable key.
///
/// Accepts `^[A-Z][A-Z0-9_]{1,63}$` (total length `2..=64` ASCII characters)
/// and strictly rejects empty strings, lowercase letters, whitespace, path
/// separators or special characters, and reserved system environment variables
/// (`PATH`, `HOME`, `USER`, `SHELL`, `TERM`, `TMPDIR`, `LD_PRELOAD`,
/// `LD_LIBRARY_PATH`, any `DYLD_*`, `IFS`, `ENV`, `BASH_ENV`, `RUSTFLAGS`).
pub fn validate_secret_key(key: &str) -> Result<String, CoreError> {
    let bytes = key.as_bytes();
    if !(2..=64).contains(&bytes.len()) {
        return Err(CoreError::InvalidConfig(
            "secret key must be 2..=64 uppercase ASCII characters".to_owned(),
        ));
    }
    if !bytes[0].is_ascii_uppercase() {
        return Err(CoreError::InvalidConfig(
            "secret key must start with an uppercase ASCII letter (A-Z)".to_owned(),
        ));
    }
    if !bytes[1..]
        .iter()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_')
    {
        return Err(CoreError::InvalidConfig(
            "secret key may contain only uppercase ASCII letters, digits, and '_'".to_owned(),
        ));
    }
    if is_reserved_system_env_key(key) {
        return Err(CoreError::InvalidConfig(format!(
            "secret key '{key}' is a reserved system environment variable"
        )));
    }
    Ok(key.to_owned())
}

/// Validate a raw secret value before storage.
///
/// Rejects empty strings, whitespace-only strings, and any value containing
/// `\n`, `\r`, or `\0` bytes.
pub fn validate_secret_value(val: &str) -> Result<String, CoreError> {
    if val.is_empty() || val.trim().is_empty() {
        return Err(CoreError::InvalidConfig(
            "secret value must not be empty or whitespace-only".to_owned(),
        ));
    }
    if val.chars().any(|c| matches!(c, '\n' | '\r' | '\0')) {
        return Err(CoreError::InvalidConfig(
            "secret value must not contain newline, carriage return, or NUL bytes".to_owned(),
        ));
    }
    Ok(val.to_owned())
}

/// Deterministically mask a raw secret value into a safe display hint.
///
/// Exact masking rule (by Unicode scalar count `n = raw.chars().count()`):
/// - `n <= 8`: returns `"****"`.
/// - `n >= 9`: returns `<prefix>...<last4>`, where `<last4>` is the final 4
///   characters of `raw` and `<prefix>` is the first `p` characters of `raw`
///   with `p = 3` when `n >= 11` and `p = 1` when `n` is `9..=10`.
///
/// Because `p + 3 + 4 < n` for every `n >= 9`, the masked hint is strictly
/// shorter than `raw` and can never equal or contain the full raw secret.
pub fn mask_secret_value(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let n = chars.len();
    if n <= 8 {
        return "****".to_owned();
    }
    let prefix_len = if n >= 11 { 3 } else { 1 };
    let prefix: String = chars[..prefix_len].iter().collect();
    let suffix: String = chars[n - 4..].iter().collect();
    format!("{prefix}...{suffix}")
}

/// Scrub every non-empty secret occurrence from `text`, replacing each match
/// with `[REDACTED]` using longest-first replacement order.
pub fn redact_text_with_secrets(text: &str, secrets: &[&str]) -> String {
    let mut needles: Vec<&str> = secrets.iter().copied().filter(|s| !s.is_empty()).collect();
    if needles.is_empty() || text.is_empty() {
        return text.to_owned();
    }
    needles.sort_unstable_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    needles.dedup();

    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < text.len() {
        let rest = &text[i..];
        if let Some(matched) = needles.iter().find(|&&needle| rest.starts_with(needle)) {
            out.push_str("[REDACTED]");
            i += matched.len();
        } else if let Some(ch) = rest.chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// Build safe, deterministic `SecretSummary` entries from stored
/// `key -> (raw_value, updated_at_utc)` pairs.
///
/// Always includes all `KNOWN_PROVIDER_SECRET_KEYS` first (in canonical order),
/// followed by any custom stored keys in sorted order. Unset known keys have
/// `configured: false`, `masked_hint: None`, and `updated_at_utc: None`.
pub fn build_secret_summaries(stored: &BTreeMap<String, (String, String)>) -> Vec<SecretSummary> {
    let mut summaries = Vec::with_capacity(KNOWN_PROVIDER_SECRET_KEYS.len() + stored.len());

    for &known_key in KNOWN_PROVIDER_SECRET_KEYS {
        if let Some((raw_val, updated_at)) = stored.get(known_key) {
            summaries.push(SecretSummary {
                key: known_key.to_owned(),
                configured: true,
                masked_hint: Some(mask_secret_value(raw_val)),
                updated_at_utc: Some(updated_at.clone()),
            });
        } else {
            summaries.push(SecretSummary {
                key: known_key.to_owned(),
                configured: false,
                masked_hint: None,
                updated_at_utc: None,
            });
        }
    }

    for (key, (raw_val, updated_at)) in stored {
        if KNOWN_PROVIDER_SECRET_KEYS.contains(&key.as_str()) {
            continue;
        }
        summaries.push(SecretSummary {
            key: key.clone(),
            configured: true,
            masked_hint: Some(mask_secret_value(raw_val)),
            updated_at_utc: Some(updated_at.clone()),
        });
    }

    summaries
}
