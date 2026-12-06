//! Pure-core semantic versioning and release update comparison logic.
//!
//! Strictly I/O-free: zero filesystem, network, subprocess, or async dependencies.

use std::cmp::Ordering;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::core::error::CoreError;

/// Parsed Semantic Version (`major.minor.patch` with optional `-prerelease`).
///
/// Build metadata (`+build`) is ignored for precedence and stripped during parsing.
///
/// Ordering follows `SemVer` 2.0.0 Section 11:
/// 1. Compare `major`, then `minor`, then `patch` numerically.
/// 2. A stable release (`pre: None`) has strictly higher precedence than any prerelease
///    (`pre: Some(_)`), e.g., `0.2.0 > 0.2.0-rc.1`.
/// 3. Two prereleases are compared dot-separated identifier by identifier from left to right:
///    - Identifiers consisting solely of ASCII digits are compared numerically
///      (e.g., `rc.10 > rc.2`).
///    - Identifiers containing non-digit characters are compared lexically in ASCII sort order.
///    - Numeric identifiers always have lower precedence than non-numeric identifiers.
///    - If all compared identifiers are equal, the prerelease with more identifiers has
///      higher precedence (e.g., `alpha.1 > alpha`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Option<String>,
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        self.major
            .cmp(&other.major)
            .then_with(|| self.minor.cmp(&other.minor))
            .then_with(|| self.patch.cmp(&other.patch))
            .then_with(|| compare_prereleases(self.pre.as_deref(), other.pre.as_deref()))
    }
}

fn is_ascii_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_valid_ident_chars(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn compare_numeric_ident(a: &str, b: &str) -> Ordering {
    let a_norm = a.trim_start_matches('0');
    let b_norm = b.trim_start_matches('0');
    a_norm
        .len()
        .cmp(&b_norm.len())
        .then_with(|| a_norm.cmp(b_norm))
}

fn compare_prereleases(a: Option<&str>, b: Option<&str>) -> Ordering {
    match (a, b) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(ap), Some(bp)) => {
            let mut a_ids = ap.split('.');
            let mut b_ids = bp.split('.');
            loop {
                match (a_ids.next(), b_ids.next()) {
                    (None, None) => return Ordering::Equal,
                    (None, Some(_)) => return Ordering::Less,
                    (Some(_), None) => return Ordering::Greater,
                    (Some(ai), Some(bi)) => {
                        let ord = match (is_ascii_digits(ai), is_ascii_digits(bi)) {
                            (true, true) => compare_numeric_ident(ai, bi),
                            (true, false) => Ordering::Less,
                            (false, true) => Ordering::Greater,
                            (false, false) => ai.cmp(bi),
                        };
                        if ord != Ordering::Equal {
                            return ord;
                        }
                    }
                }
            }
        }
    }
}

fn parse_core_segment(seg: &str) -> Option<u64> {
    if !is_ascii_digits(seg) {
        return None;
    }
    if seg.len() > 1 && seg.starts_with('0') {
        return None;
    }
    seg.parse::<u64>().ok()
}

fn is_valid_prerelease(pre: &str) -> bool {
    if pre.is_empty() {
        return false;
    }
    pre.split('.').all(|ident| {
        if !is_valid_ident_chars(ident) {
            return false;
        }
        if is_ascii_digits(ident) && ident.len() > 1 && ident.starts_with('0') {
            return false;
        }
        true
    })
}

fn is_valid_build_metadata(build: &str) -> bool {
    if build.is_empty() {
        return false;
    }
    build.split('.').all(is_valid_ident_chars)
}

/// Classification of a release update check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateStatus {
    UpToDate,
    UpdateAvailable,
    Offline,
    Unknown,
}

/// Structured result of checking the running version against a remote release tag.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateCheckResult {
    pub status: UpdateStatus,
    pub update_available: bool,
    pub current_version: String,
    pub latest_version: Option<String>,
    pub release_url: Option<String>,
}

/// Parses a version tag into a [`SemVer`].
///
/// Grammar contract:
/// - Strips an optional single leading `'v'` or `'V'`.
/// - Strips optional `+build` metadata (if `+` is present, the metadata portion must be
///   non-empty dot-separated identifiers of ASCII `[0-9A-Za-z-]`).
/// - Requires strict `major.minor.patch` where each segment is non-empty ASCII digits
///   parsing as `u64` without leading zeros (`SemVer` 2.0.0 §2) or signs/whitespace.
/// - Optional `-prerelease` (if `-` is present, must be non-empty dot-separated identifiers
///   of ASCII `[0-9A-Za-z-]`, rejecting numeric identifiers with leading zeros per §9).
/// - Rejects empty strings, missing parts, extra numeric parts, trailing junk, negative or
///   non-numeric core parts, and empty prerelease/build identifiers.
pub fn parse_semver(tag: &str) -> Option<SemVer> {
    let rest = tag.strip_prefix(['v', 'V']).unwrap_or(tag);
    if rest.is_empty() {
        return None;
    }

    let version_and_pre = match rest.split_once('+') {
        Some((before, build)) => {
            if !is_valid_build_metadata(build) {
                return None;
            }
            before
        }
        None => rest,
    };

    let (core, pre) = match version_and_pre.split_once('-') {
        Some((before, pre_str)) => {
            if !is_valid_prerelease(pre_str) {
                return None;
            }
            (before, Some(pre_str.to_owned()))
        }
        None => (version_and_pre, None),
    };

    let mut parts = core.split('.');
    let major = parse_core_segment(parts.next()?)?;
    let minor = parse_core_segment(parts.next()?)?;
    let patch = parse_core_segment(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }

    Some(SemVer {
        major,
        minor,
        patch,
        pre,
    })
}

/// Compares the running `current` version against a remote `latest_tag`.
///
/// Contract:
/// - If both `current` and `latest_tag` parse via [`parse_semver`]:
///   - `latest > current` -> `UpdateStatus::UpdateAvailable`, `update_available: true`,
///     `current_version: current.to_owned()`, `latest_version: Some(latest_tag.to_owned())`,
///     `release_url` preserved.
///   - `latest <= current` -> `UpdateStatus::UpToDate`, `update_available: false`,
///     `current_version: current.to_owned()`, `latest_version: Some(latest_tag.to_owned())`,
///     `release_url` preserved.
/// - If either tag fails [`parse_semver`]:
///   - `UpdateStatus::Unknown`, `update_available: false`,
///     `current_version: current.to_owned()`, `latest_version: None`, `release_url: None`.
pub fn compare_release_version(
    current: &str,
    latest_tag: &str,
    release_url: Option<String>,
) -> UpdateCheckResult {
    let (Some(cur), Some(lat)) = (parse_semver(current), parse_semver(latest_tag)) else {
        return UpdateCheckResult {
            status: UpdateStatus::Unknown,
            update_available: false,
            current_version: current.to_owned(),
            latest_version: None,
            release_url: None,
        };
    };

    let update_available = lat > cur;
    let status = if update_available {
        UpdateStatus::UpdateAvailable
    } else {
        UpdateStatus::UpToDate
    };

    UpdateCheckResult {
        status,
        update_available,
        current_version: current.to_owned(),
        latest_version: Some(latest_tag.to_owned()),
        release_url,
    }
}

/// Constructs a fail-open offline update check result.
///
/// Contract:
/// - `status: UpdateStatus::Offline`
/// - `update_available: false`
/// - `current_version: current.to_owned()`
/// - `latest_version: None`
/// - `release_url: None`
pub fn offline_update_result(current: &str) -> UpdateCheckResult {
    UpdateCheckResult {
        status: UpdateStatus::Offline,
        update_available: false,
        current_version: current.to_owned(),
        latest_version: None,
        release_url: None,
    }
}

/// Parses a GitHub `/releases/latest` JSON response body into `(tag_name, html_url)`.
///
/// Contract:
/// - Expects a JSON object containing string fields `tag_name` and `html_url`.
/// - Rejects invalid JSON or non-object JSON values.
/// - Rejects draft releases (`"draft": true`); omitted `"draft"` is treated as `false`.
/// - Rejects empty or whitespace-only `tag_name`.
/// - Rejects `html_url` values that do not start with `"https://"`, have nothing after
///   `"https://"`, or contain whitespace.
pub fn parse_github_latest_release(body: &str) -> Option<(String, String)> {
    let val: Value = serde_json::from_str(body).ok()?;
    let obj = val.as_object()?;

    let is_draft = match obj.get("draft") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return None,
    };
    if is_draft {
        return None;
    }

    let tag_name = obj.get("tag_name")?.as_str()?;
    if tag_name.trim().is_empty() {
        return None;
    }

    let html_url = obj.get("html_url")?.as_str()?;
    let after_scheme = html_url.strip_prefix("https://")?;
    if after_scheme.is_empty() || html_url.chars().any(char::is_whitespace) {
        return None;
    }

    Some((tag_name.to_owned(), html_url.to_owned()))
}

/// Runtime self-update status snapshot reported by `GET /api/diagnostics`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelfUpdateStatus {
    pub running_sha: String,
    pub source_head_sha: Option<String>,
    pub source_dir: Option<String>,
    pub rebuild_available: bool,
    pub update_in_progress: bool,
    pub active_swarms: usize,
    pub desktop_app_installed: bool,
}

/// Pure precondition guard for starting a self-update rebuild.
///
/// Fails closed unless `active_swarms == 0 && !update_in_progress && has_source_dir`.
pub fn can_start_self_update(
    active_swarms: usize,
    update_in_progress: bool,
    has_source_dir: bool,
) -> Result<(), CoreError> {
    if update_in_progress {
        return Err(CoreError::InvalidConfig(
            "a self-update rebuild is already in progress".to_owned(),
        ));
    }
    if active_swarms > 0 {
        return Err(CoreError::InvalidConfig(format!(
            "cannot self-update while {active_swarms} active swarm(s) are running; stop them first"
        )));
    }
    if !has_source_dir {
        return Err(CoreError::InvalidConfig(
            "swarm-runner source checkout not found; set SWARM_SOURCE_DIR to a valid swarm-runner repository"
                .to_owned(),
        ));
    }
    Ok(())
}

/// Pure comparison determining whether a running build SHA differs from the source HEAD SHA.
///
/// Returns `false` when either side is empty, whitespace-only, or `"unknown"` (case-insensitive),
/// or when both SHAs are equal or one is a case-insensitive prefix of the other.
/// Returns `true` only when both are valid distinct SHAs with neither prefixing the other.
pub fn is_build_behind(running_sha: &str, head_sha: &str) -> bool {
    let run = running_sha.trim().to_ascii_lowercase();
    let head = head_sha.trim().to_ascii_lowercase();
    if run.is_empty() || head.is_empty() || run == "unknown" || head == "unknown" {
        return false;
    }
    !(run == head || head.starts_with(&run) || run.starts_with(&head))
}

#[cfg(test)]
mod tests {
    use super::parse_semver;

    #[test]
    fn rejects_leading_zeros_in_core_and_numeric_prerelease() {
        for raw in [
            "01.2.3",
            "1.02.3",
            "1.2.03",
            "00.0.0",
            "1.2.3-rc.01",
            "1.2.3-00",
        ] {
            assert_eq!(
                parse_semver(raw),
                None,
                "must reject leading zero in {raw:?}"
            );
        }
        assert!(parse_semver("0.0.0").is_some());
        assert!(parse_semver("1.2.3-0").is_some());
        assert!(parse_semver("1.2.3-0alpha").is_some());
        assert!(parse_semver("1.2.3+001").is_some());
    }
}
