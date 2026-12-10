//! Pure-core GitHub token scope classification, capability probing evaluation,
//! per-project vault key derivation, and actionable 403/404 scope error formatting.
//!
//! Pure core isolation: zero filesystem, subprocess, network, async, or DB imports.

use serde::{Deserialize, Serialize};

use crate::core::integrations::TokenSource;

const REPO_TOKEN_PREFIX: &str = "GITHUB_TOKEN_";
const MAX_SECRET_KEY_LEN: usize = 64;
const HASH_SUFFIX_LEN: usize = 8;

const ALL_REPO_PERMS: [GitHubPermission; 6] = [
    GitHubPermission::ContentsRead,
    GitHubPermission::ContentsWrite,
    GitHubPermission::IssuesRead,
    GitHubPermission::IssuesWrite,
    GitHubPermission::PullRequestsRead,
    GitHubPermission::PullRequestsWrite,
];

/// Fine-grained GitHub repository permission required for Hub operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitHubPermission {
    ContentsRead,
    ContentsWrite,
    IssuesRead,
    IssuesWrite,
    PullRequestsRead,
    PullRequestsWrite,
}

impl GitHubPermission {
    /// Human-readable GitHub fine-grained permission label shown in Settings and errors.
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::ContentsRead => "Contents: read",
            Self::ContentsWrite => "Contents: write",
            Self::IssuesRead => "Issues: read",
            Self::IssuesWrite => "Issues: write",
            Self::PullRequestsRead => "Pull requests: read",
            Self::PullRequestsWrite => "Pull requests: write",
        }
    }
}

/// Tri-state capability outcome for a probed GitHub permission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityStatus {
    Allowed,
    Denied,
    #[default]
    Unknown,
}

/// Non-secret provenance metadata for a resolved GitHub token.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct GitHubTokenOrigin {
    pub source: TokenSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub masked_hint: Option<String>,
}

impl GitHubTokenOrigin {
    /// Formats a safe, human-readable description of where the token came from.
    pub fn describe(&self) -> String {
        let key = self
            .secret_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let hint = self
            .masked_hint
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let src = match self.source {
            TokenSource::Vault => "vault",
            TokenSource::Env => "env",
            TokenSource::GhCli => "gh CLI",
            TokenSource::None if key.is_some() || hint.is_some() => "token of unknown source",
            TokenSource::None => "unconfigured",
        };
        match (key, hint) {
            (Some(k), Some(h)) => format!("{src} ({k}, {h})"),
            (Some(k), None) => format!("{src} ({k})"),
            (None, Some(h)) => format!("{src} ({h})"),
            (None, None) => src.to_owned(),
        }
    }
}

/// Raw HTTP probe signals collected against a GitHub repository.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoProbeSignals {
    pub owner: String,
    pub repo: String,
    pub origin: GitHubTokenOrigin,
    pub project_token_key: Option<String>,
    pub repo_status: u16,
    pub repo_private: Option<bool>,
    pub perm_pull: Option<bool>,
    pub perm_push: Option<bool>,
    pub oauth_scopes: Option<Vec<String>>,
    pub issues_read_status: Option<u16>,
    pub pulls_read_status: Option<u16>,
    pub issues_write_status: Option<u16>,
    pub pulls_write_status: Option<u16>,
    pub upstream_error: Option<String>,
}

/// Serializable capability probe result for a GitHub token against a repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubRepoProbeResult {
    pub ok: bool,
    pub owner: String,
    pub repo: String,
    pub source: TokenSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub masked_hint: Option<String>,
    pub repo_accessible: bool,
    pub can_read_repo: CapabilityStatus,
    pub can_read_issues: CapabilityStatus,
    pub can_write_issues: CapabilityStatus,
    pub can_push: CapabilityStatus,
    pub can_open_pr: CapabilityStatus,
    #[serde(default)]
    pub missing_permissions: Vec<GitHubPermission>,
    #[serde(default)]
    pub missing_permission_labels: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn fnv1a_32(input: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in input.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// Deterministically derives a valid vault secret key (`^[A-Z][A-Z0-9_]{1,63}$`)
/// for storing a per-project GitHub token override for `repo_id`.
pub fn repo_github_token_secret_key(repo_id: &str) -> String {
    let hash = fnv1a_32(repo_id);
    let max_slug = MAX_SECRET_KEY_LEN - REPO_TOKEN_PREFIX.len() - 1 - HASH_SUFFIX_LEN;
    let mut slug = String::with_capacity(max_slug);
    let mut prev_us = false;
    for ch in repo_id.chars() {
        if slug.len() >= max_slug {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_uppercase());
            prev_us = false;
        } else if !slug.is_empty() && !prev_us {
            slug.push('_');
            prev_us = true;
        }
    }
    while slug.ends_with('_') {
        slug.pop();
    }
    if slug.is_empty() {
        format!("{REPO_TOKEN_PREFIX}{hash:08X}")
    } else {
        format!("{REPO_TOKEN_PREFIX}{slug}_{hash:08X}")
    }
}

/// Parses GitHub's comma-separated `X-OAuth-Scopes` header into normalized,
/// lowercase, deduplicated scope names.
pub fn parse_oauth_scopes_header(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in raw.split(',') {
        let norm = part.trim().to_ascii_lowercase();
        if !norm.is_empty() && !out.contains(&norm) {
            out.push(norm);
        }
    }
    out
}

/// Parses GitHub's `X-Accepted-GitHub-Permissions` header into canonical sorted,
/// deduplicated `GitHubPermission` values.
pub fn parse_accepted_github_permissions(raw: &str) -> Vec<GitHubPermission> {
    let mut out = Vec::new();
    for token in raw.split([',', ';']) {
        let Some((res, lvl)) = token
            .trim()
            .split_once('=')
            .or_else(|| token.trim().split_once(':'))
        else {
            continue;
        };
        let perm = match (
            res.trim().to_ascii_lowercase().as_str(),
            lvl.trim().to_ascii_lowercase().as_str(),
        ) {
            ("contents" | "metadata", "read") => Some(GitHubPermission::ContentsRead),
            ("contents", "write" | "admin") => Some(GitHubPermission::ContentsWrite),
            ("issues", "read") => Some(GitHubPermission::IssuesRead),
            ("issues", "write" | "admin") => Some(GitHubPermission::IssuesWrite),
            ("pull_requests" | "pull-requests" | "pulls", "read") => {
                Some(GitHubPermission::PullRequestsRead)
            }
            ("pull_requests" | "pull-requests" | "pulls", "write" | "admin") => {
                Some(GitHubPermission::PullRequestsWrite)
            }
            _ => None,
        };
        if let Some(p) = perm {
            out.push(p);
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Infers the fine-grained `GitHubPermission` required by a repository-scoped
/// REST endpoint `(method, suffix)`.
pub fn required_permission_for_endpoint(method: &str, suffix: &str) -> Option<GitHubPermission> {
    let m = method.trim().to_ascii_uppercase();
    let is_read = matches!(m.as_str(), "GET" | "HEAD");
    let is_write = matches!(m.as_str(), "POST" | "PUT" | "PATCH" | "DELETE");
    if !is_read && !is_write {
        return None;
    }
    let path = suffix
        .split('?')
        .next()
        .unwrap_or(suffix)
        .trim()
        .trim_end_matches('/');
    if path == "/pulls" || path.starts_with("/pulls/") {
        return Some(if is_read {
            GitHubPermission::PullRequestsRead
        } else {
            GitHubPermission::PullRequestsWrite
        });
    }
    if path == "/issues" || path.starts_with("/issues/") {
        return Some(if is_read {
            GitHubPermission::IssuesRead
        } else {
            GitHubPermission::IssuesWrite
        });
    }
    if path.is_empty()
        || path == "/contents"
        || path.starts_with("/contents/")
        || path.starts_with("/git/")
        || path == "/merges"
    {
        return Some(if is_read {
            GitHubPermission::ContentsRead
        } else {
            GitHubPermission::ContentsWrite
        });
    }
    (path.starts_with("/commits/") && is_read).then_some(GitHubPermission::ContentsRead)
}

/// Formats an actionable 404 error when the resolved GitHub token cannot see a
/// private repository (`owner/repo`).
pub fn format_repo_not_found_scope_error(
    owner: &str,
    repo: &str,
    origin: &GitHubTokenOrigin,
    project_token_key: Option<&str>,
    _upstream_message: &str,
) -> String {
    let origin_desc = origin.describe();
    let fix = match project_token_key.map(str::trim).filter(|k| !k.is_empty()) {
        Some(key) => format!(
            "Add access for `{owner}/{repo}` to that token or set a token for this project in Settings -> Secrets under `{key}`."
        ),
        None => format!(
            "Add access for `{owner}/{repo}` to that token or set a token for this project in Settings -> Integrations."
        ),
    };
    format!(
        "The saved GitHub token ({origin_desc}) can't see `{owner}/{repo}` (private repos return 404 when the token lacks access). {fix}"
    )
}

/// Formats an actionable 403 error naming the missing GitHub permission(s),
/// target `owner/repo`, and resolved token origin.
#[allow(
    clippy::too_many_arguments,
    reason = "Pure core formatter signature locked by PDD spec INV-GH43-1"
)]
pub fn format_forbidden_scope_error(
    method: &str,
    suffix: &str,
    owner: &str,
    repo: &str,
    origin: &GitHubTokenOrigin,
    accepted_permissions_header: Option<&str>,
    oauth_scopes_header: Option<&str>,
    upstream_message: &str,
) -> String {
    let origin_desc = origin.describe();
    let mut missing = accepted_permissions_header
        .map(parse_accepted_github_permissions)
        .unwrap_or_default();
    if missing.is_empty()
        && let Some(inferred) = required_permission_for_endpoint(method, suffix)
    {
        missing.push(inferred);
    }
    let scopes = oauth_scopes_header
        .map(parse_oauth_scopes_header)
        .unwrap_or_default();
    let scopes_note = if scopes.is_empty() {
        String::new()
    } else {
        format!("; token OAuth scopes: {}", scopes.join(", "))
    };
    let detail = upstream_message.trim();
    let detail_note = if detail.is_empty() {
        String::new()
    } else {
        format!(" ({detail})")
    };
    if missing.is_empty() {
        format!(
            "GitHub token ({origin_desc}) was denied access (403{scopes_note}) for `{owner}/{repo}`{detail_note}."
        )
    } else {
        let joined = permission_labels(&missing).join(", ");
        format!(
            "GitHub token ({origin_desc}) lacks required permission ({joined}) for `{owner}/{repo}` (403{scopes_note}){detail_note}. Grant {joined} on this token."
        )
    }
}

fn permission_labels(perms: &[GitHubPermission]) -> Vec<String> {
    perms.iter().map(|p| p.display_name().to_owned()).collect()
}

fn is_denied_status(status: u16) -> bool {
    matches!(status, 401 | 403 | 404)
}

fn eval_write_status(status: Option<u16>, classic_write_ok: Option<bool>) -> CapabilityStatus {
    match status {
        Some(s) if is_denied_status(s) => CapabilityStatus::Denied,
        Some(422 | 200..=299) => {
            if classic_write_ok == Some(false) {
                CapabilityStatus::Denied
            } else {
                CapabilityStatus::Allowed
            }
        }
        _ => match classic_write_ok {
            Some(true) => CapabilityStatus::Allowed,
            Some(false) => CapabilityStatus::Denied,
            None => CapabilityStatus::Unknown,
        },
    }
}

fn denied_probe(
    signals: &RepoProbeSignals,
    missing_permissions: Vec<GitHubPermission>,
    summary: String,
    error: String,
) -> GitHubRepoProbeResult {
    let missing_permission_labels = permission_labels(&missing_permissions);
    GitHubRepoProbeResult {
        ok: false,
        owner: signals.owner.clone(),
        repo: signals.repo.clone(),
        source: signals.origin.source,
        secret_key: signals.origin.secret_key.clone(),
        masked_hint: signals.origin.masked_hint.clone(),
        repo_accessible: false,
        can_read_repo: CapabilityStatus::Denied,
        can_read_issues: CapabilityStatus::Denied,
        can_write_issues: CapabilityStatus::Denied,
        can_push: CapabilityStatus::Denied,
        can_open_pr: CapabilityStatus::Denied,
        missing_permissions,
        missing_permission_labels,
        summary: Some(summary),
        error: Some(error),
    }
}

/// Evaluates raw HTTP probe signals into a structured `GitHubRepoProbeResult`.
pub fn evaluate_github_repo_probe(signals: &RepoProbeSignals) -> GitHubRepoProbeResult {
    let origin_desc = signals.origin.describe();
    let slug = format!("{}/{}", signals.owner, signals.repo);

    if signals.repo_status == 404 {
        let err = format_repo_not_found_scope_error(
            &signals.owner,
            &signals.repo,
            &signals.origin,
            signals.project_token_key.as_deref(),
            signals.upstream_error.as_deref().unwrap_or("Not Found"),
        );
        return denied_probe(
            signals,
            ALL_REPO_PERMS.to_vec(),
            format!("Token ({origin_desc}) can't see {slug} (404)"),
            err,
        );
    }

    if signals.repo_status != 200 {
        let missing = if signals.repo_status == 403 {
            ALL_REPO_PERMS.to_vec()
        } else {
            Vec::new()
        };
        let detail = signals
            .upstream_error
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("request failed");
        let err = if signals.repo_status == 403 {
            let scopes_hdr = signals.oauth_scopes.as_ref().map(|s| s.join(", "));
            format_forbidden_scope_error(
                "GET",
                "",
                &signals.owner,
                &signals.repo,
                &signals.origin,
                None,
                scopes_hdr.as_deref(),
                detail,
            )
        } else {
            format!(
                "GitHub probe failed (HTTP {}) for `{slug}` using {origin_desc}: {detail}",
                signals.repo_status
            )
        };
        return denied_probe(
            signals,
            missing,
            format!("Probe failed for {slug} (HTTP {})", signals.repo_status),
            err,
        );
    }

    evaluate_accessible_repo_probe(signals, &origin_desc, &slug)
}

fn collect_missing_permissions(
    can_push: CapabilityStatus,
    can_read_issues: CapabilityStatus,
    can_write_issues: CapabilityStatus,
    can_open_pr: CapabilityStatus,
    pulls_read_status: Option<u16>,
) -> Vec<GitHubPermission> {
    let mut missing = Vec::new();
    if can_push == CapabilityStatus::Denied {
        missing.push(GitHubPermission::ContentsWrite);
    }
    if can_read_issues == CapabilityStatus::Denied {
        missing.push(GitHubPermission::IssuesRead);
    }
    if can_write_issues == CapabilityStatus::Denied {
        missing.push(GitHubPermission::IssuesWrite);
    }
    if pulls_read_status.is_some_and(is_denied_status) && can_open_pr != CapabilityStatus::Allowed {
        missing.push(GitHubPermission::PullRequestsRead);
    }
    if can_open_pr == CapabilityStatus::Denied {
        missing.push(GitHubPermission::PullRequestsWrite);
    }
    missing.sort();
    missing.dedup();
    missing
}

fn format_probe_outcome(
    ok: bool,
    origin_desc: &str,
    slug: &str,
    labels: &[String],
    project_token_key: Option<&str>,
) -> (Option<String>, Option<String>) {
    if ok {
        return (
            Some(format!(
                "Token ({origin_desc}) has full repository access for {slug}"
            )),
            None,
        );
    }
    if labels.is_empty() {
        return (
            Some(format!(
                "Token ({origin_desc}) could not verify all capabilities for {slug}"
            )),
            None,
        );
    }
    let joined = labels.join(", ");
    let fix = match project_token_key.map(str::trim).filter(|k| !k.is_empty()) {
        Some(key) => {
            format!("Grant these permissions on this token or set a project token under `{key}`.")
        }
        None => "Grant these permissions on this token.".to_owned(),
    };
    (
        Some(format!("Missing permissions for {slug}: {joined}")),
        Some(format!(
            "Token ({origin_desc}) lacks {joined} for `{slug}`. {fix}"
        )),
    )
}

fn evaluate_accessible_repo_probe(
    signals: &RepoProbeSignals,
    origin_desc: &str,
    slug: &str,
) -> GitHubRepoProbeResult {
    let classic_write_ok = signals.oauth_scopes.as_ref().map(|scopes| {
        let has_repo = scopes.iter().any(|s| s.eq_ignore_ascii_case("repo"));
        let has_public = scopes.iter().any(|s| s.eq_ignore_ascii_case("public_repo"));
        has_repo || (!signals.repo_private.unwrap_or(true) && has_public)
    });
    let can_read_repo = CapabilityStatus::Allowed;
    let can_push = if signals.perm_push == Some(false) || classic_write_ok == Some(false) {
        CapabilityStatus::Denied
    } else if signals.perm_push == Some(true) || classic_write_ok == Some(true) {
        CapabilityStatus::Allowed
    } else {
        CapabilityStatus::Unknown
    };
    let can_read_issues = match signals.issues_read_status {
        Some(200..=299) => CapabilityStatus::Allowed,
        Some(s) if is_denied_status(s) => CapabilityStatus::Denied,
        _ => match classic_write_ok {
            Some(true) => CapabilityStatus::Allowed,
            Some(false) if signals.repo_private == Some(false) => CapabilityStatus::Allowed,
            Some(false) => CapabilityStatus::Denied,
            None => CapabilityStatus::Unknown,
        },
    };
    let can_write_issues = eval_write_status(signals.issues_write_status, classic_write_ok);
    let can_open_pr = match eval_write_status(signals.pulls_write_status, classic_write_ok) {
        CapabilityStatus::Unknown if signals.pulls_read_status.is_some_and(is_denied_status) => {
            CapabilityStatus::Denied
        }
        other => other,
    };

    let missing = collect_missing_permissions(
        can_push,
        can_read_issues,
        can_write_issues,
        can_open_pr,
        signals.pulls_read_status,
    );
    let labels = permission_labels(&missing);
    let all_allowed = [
        can_read_repo,
        can_read_issues,
        can_write_issues,
        can_push,
        can_open_pr,
    ]
    .into_iter()
    .all(|s| s == CapabilityStatus::Allowed);
    let ok = all_allowed && missing.is_empty();
    let (summary, error) = format_probe_outcome(
        ok,
        origin_desc,
        slug,
        &labels,
        signals.project_token_key.as_deref(),
    );

    GitHubRepoProbeResult {
        ok,
        owner: signals.owner.clone(),
        repo: signals.repo.clone(),
        source: signals.origin.source,
        secret_key: signals.origin.secret_key.clone(),
        masked_hint: signals.origin.masked_hint.clone(),
        repo_accessible: true,
        can_read_repo,
        can_read_issues,
        can_write_issues,
        can_push,
        can_open_pr,
        missing_permissions: missing,
        missing_permission_labels: labels,
        summary,
        error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_with_masked_hint_never_describes_as_unconfigured() {
        let unknown_src = GitHubTokenOrigin {
            source: TokenSource::None,
            secret_key: None,
            masked_hint: Some("git...1234".to_owned()),
        };
        let desc = unknown_src.describe();
        assert!(!desc.to_ascii_lowercase().contains("unconfigured"));
        assert!(desc.contains("token of unknown source"));
        assert!(desc.contains("git...1234"));

        assert_eq!(GitHubTokenOrigin::default().describe(), "unconfigured");

        let msg = format_forbidden_scope_error(
            "POST",
            "/pulls",
            "acme",
            "app",
            &unknown_src,
            Some("pull_requests=write"),
            None,
            "Resource not accessible by personal access token",
        );
        assert!(!msg.to_ascii_lowercase().contains("unconfigured"));
        assert!(!msg.to_ascii_lowercase().contains("per-project"));
        assert!(msg.contains("Pull requests: write"));
        assert!(msg.contains("acme/app"));
    }
}
