//! Pure-core types, URL parsing, binding validation, token precedence, and
//! deterministic prompt formatting for GitHub & Linear integrations (T1).
//!
//! Pure core isolation: zero external I/O, runtime, or transport dependencies.

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::core::error::CoreError;
use crate::core::github::GitHubMergeMethod;
use crate::core::pr_babysit::default_babysit_max_fix_rounds;
pub use crate::core::pr_babysit::{
    DEFAULT_BABYSIT_MAX_FIX_ROUNDS, MAX_BABYSIT_FIX_ROUNDS, PrBabysitMode,
};

/// External issue-tracker / code-host integration provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IntegrationProvider {
    GitHub,
    Linear,
}

impl IntegrationProvider {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::GitHub => "github",
            Self::Linear => "linear",
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::GitHub => "GitHub",
            Self::Linear => "Linear",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "github" => Some(Self::GitHub),
            "linear" => Some(Self::Linear),
            _ => None,
        }
    }
}

/// Source from which an integration credential was resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenSource {
    Vault,
    Env,
    GhCli,
    #[default]
    None,
}

/// Safe, serializable auth status summary for an integration provider.
/// Never carries raw credentials.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct IntegrationAuthSummary {
    pub configured: bool,
    pub source: TokenSource,
    pub masked_hint: Option<String>,
}

fn default_babysit_pr_mode() -> PrBabysitMode {
    PrBabysitMode::UntilReady
}

/// Per-repository GitHub binding and PR automation preferences.
#[allow(
    clippy::struct_excessive_bools,
    reason = "persisted JSON integration schema with independent user-facing boolean toggles"
)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubRepoBinding {
    pub owner: String,
    pub repo: String,
    #[serde(default)]
    pub pr_per_swarm: bool,
    #[serde(default)]
    pub draft_pr_default: bool,
    #[serde(default)]
    pub base_branch: Option<String>,
    #[serde(default)]
    pub auto_detected: bool,
    #[serde(default = "default_babysit_pr_mode")]
    pub babysit_pr: PrBabysitMode,
    #[serde(default = "default_babysit_max_fix_rounds")]
    pub babysit_max_fix_rounds: u32,
    #[serde(default)]
    pub babysit_auto_merge: bool,
    #[serde(default)]
    pub babysit_merge_method: GitHubMergeMethod,
}

impl Default for GitHubRepoBinding {
    fn default() -> Self {
        Self {
            owner: String::new(),
            repo: String::new(),
            pr_per_swarm: false,
            draft_pr_default: false,
            base_branch: None,
            auto_detected: false,
            babysit_pr: PrBabysitMode::UntilReady,
            babysit_max_fix_rounds: DEFAULT_BABYSIT_MAX_FIX_ROUNDS,
            babysit_auto_merge: false,
            babysit_merge_method: GitHubMergeMethod::Squash,
        }
    }
}

/// Returns `true` only when both `babysit_pr == PrBabysitMode::AutoMerge` and the
/// explicit `babysit_auto_merge` opt-in boolean is enabled.
pub fn effective_babysit_auto_merge(binding: &GitHubRepoBinding) -> bool {
    binding.babysit_pr == PrBabysitMode::AutoMerge && binding.babysit_auto_merge
}

/// Per-repository Linear team/project binding and lifecycle sync preferences.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinearRepoBinding {
    pub team_id: String,
    pub team_key: String,
    pub team_name: String,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub project_name: Option<String>,
    #[serde(default)]
    pub auto_sync_lifecycle: bool,
    #[serde(default)]
    pub in_progress_state_id: Option<String>,
    #[serde(default)]
    pub in_review_state_id: Option<String>,
    #[serde(default)]
    pub done_state_id: Option<String>,
}

/// Persisted per-repository integration bindings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoIntegrationsConfig {
    #[serde(default)]
    pub github: Option<GitHubRepoBinding>,
    #[serde(default)]
    pub linear: Option<LinearRepoBinding>,
}

/// Persistent link between an external GitHub/Linear issue and a local brief/run/PR.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalIssueLink {
    pub id: String,
    pub provider: IntegrationProvider,
    pub external_id: String,
    pub key: String,
    pub title: String,
    pub url: String,
    #[serde(default)]
    pub brief_id: Option<String>,
    #[serde(default)]
    pub run_id: Option<String>,
    #[serde(default)]
    pub pr_number: Option<u64>,
    #[serde(default)]
    pub pr_url: Option<String>,
    pub created_at_utc: String,
    pub updated_at_utc: String,
}

/// Parses a GitHub remote URL (`git@github.com:owner/repo.git`,
/// `https://github.com/owner/repo.git`, `ssh://git@github.com/owner/repo`)
/// into validated `(owner, repo)` segments, rejecting non-GitHub hosts,
/// path traversal, extra path segments, and control/whitespace characters.
pub fn parse_github_remote_url(remote_url: &str) -> Option<(String, String)> {
    if remote_url.is_empty()
        || remote_url
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }

    let path = remote_url
        .strip_prefix("git@github.com:")
        .or_else(|| remote_url.strip_prefix("https://github.com/"))
        .or_else(|| remote_url.strip_prefix("ssh://git@github.com/"))?;

    let trimmed_slash = path.strip_suffix('/').unwrap_or(path);
    let without_git = trimmed_slash.strip_suffix(".git").unwrap_or(trimmed_slash);

    let (owner, rest) = without_git.split_once('/')?;
    if rest.contains('/') {
        return None;
    }

    if !is_valid_github_owner(owner) || !is_valid_github_repo(rest) {
        return None;
    }

    Some((owner.to_owned(), rest.to_owned()))
}

/// Validates a GitHub owner/organization identifier (1..=39 ASCII alphanumerics or
/// single internal hyphens; cannot start/end with `-` or contain `--`).
pub fn is_valid_github_owner(owner: &str) -> bool {
    let bytes = owner.as_bytes();
    if bytes.is_empty() || bytes.len() > 39 {
        return false;
    }
    if bytes[0] == b'-' || bytes[bytes.len() - 1] == b'-' || owner.contains("--") {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
}

/// Validates a GitHub repository name (1..=100 ASCII alphanumerics, `.`, `_`, `-`;
/// rejects `.`, `..`, and any `..` traversal sequence).
pub fn is_valid_github_repo(repo: &str) -> bool {
    let bytes = repo.as_bytes();
    if bytes.is_empty() || bytes.len() > 100 {
        return false;
    }
    if repo == "." || repo.contains("..") {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn is_valid_git_branch(branch: &str) -> bool {
    if branch.is_empty() || branch.len() > 255 {
        return false;
    }
    if branch.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    if branch.starts_with('/')
        || branch.ends_with('/')
        || branch.starts_with('.')
        || branch.ends_with('.')
        || branch
            .rsplit_once('.')
            .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("lock"))
        || branch.contains("..")
        || branch.contains("//")
        || branch.contains("@{")
    {
        return false;
    }
    !branch
        .bytes()
        .any(|b| matches!(b, b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\'))
}

/// Validates a `GitHubRepoBinding`, failing closed on invalid owner, repo, or base branch.
pub fn validate_github_binding(binding: &GitHubRepoBinding) -> Result<(), CoreError> {
    if !is_valid_github_owner(&binding.owner) {
        return Err(CoreError::InvalidConfig(format!(
            "invalid GitHub owner '{}': must be 1..=39 ASCII alphanumerics or single hyphens",
            binding.owner
        )));
    }
    if !is_valid_github_repo(&binding.repo) {
        return Err(CoreError::InvalidConfig(format!(
            "invalid GitHub repo '{}': must be 1..=100 safe characters without '..'",
            binding.repo
        )));
    }
    if let Some(branch) = &binding.base_branch
        && !is_valid_git_branch(branch)
    {
        return Err(CoreError::InvalidConfig(format!(
            "invalid GitHub base branch '{branch}'"
        )));
    }
    if binding.babysit_max_fix_rounds > MAX_BABYSIT_FIX_ROUNDS {
        return Err(CoreError::InvalidConfig(format!(
            "invalid GitHub babysit_max_fix_rounds {}: must be <= {MAX_BABYSIT_FIX_ROUNDS}",
            binding.babysit_max_fix_rounds
        )));
    }
    Ok(())
}

fn validate_non_empty_identifier(
    field: &str,
    value: &str,
    max_len: usize,
) -> Result<(), CoreError> {
    if value.trim().is_empty() || value.len() > max_len {
        return Err(CoreError::InvalidConfig(format!(
            "Linear {field} must be non-empty and at most {max_len} characters"
        )));
    }
    if value.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(CoreError::InvalidConfig(format!(
            "Linear {field} must not contain whitespace or control characters"
        )));
    }
    Ok(())
}

fn validate_optional_field(
    field: &str,
    value: Option<&str>,
    max_len: usize,
) -> Result<(), CoreError> {
    if let Some(val) = value {
        if val.trim().is_empty() || val.len() > max_len || val.chars().any(char::is_control) {
            return Err(CoreError::InvalidConfig(format!(
                "invalid Linear {field}: must be non-empty without control characters"
            )));
        }
    }
    Ok(())
}

/// Validates a `LinearRepoBinding`, failing closed on empty or malformed team identifiers.
pub fn validate_linear_binding(binding: &LinearRepoBinding) -> Result<(), CoreError> {
    validate_non_empty_identifier("team_id", &binding.team_id, 128)?;
    validate_non_empty_identifier("team_key", &binding.team_key, 32)?;
    if binding.team_name.trim().is_empty()
        || binding.team_name.len() > 128
        || binding.team_name.chars().any(char::is_control)
    {
        return Err(CoreError::InvalidConfig(
            "Linear team_name must be non-empty without control characters".to_owned(),
        ));
    }
    validate_optional_field("project_id", binding.project_id.as_deref(), 128)?;
    validate_optional_field("project_name", binding.project_name.as_deref(), 128)?;
    validate_optional_field(
        "in_progress_state_id",
        binding.in_progress_state_id.as_deref(),
        128,
    )?;
    validate_optional_field(
        "in_review_state_id",
        binding.in_review_state_id.as_deref(),
        128,
    )?;
    validate_optional_field("done_state_id", binding.done_state_id.as_deref(), 128)?;
    Ok(())
}

/// Validates an entire `RepoIntegrationsConfig`.
pub fn validate_repo_integrations_config(config: &RepoIntegrationsConfig) -> Result<(), CoreError> {
    if let Some(gh) = &config.github {
        validate_github_binding(gh)?;
    }
    if let Some(lin) = &config.linear {
        validate_linear_binding(lin)?;
    }
    Ok(())
}

/// Resolves token precedence strictly as `Vault > Env > GhCli > None`, ignoring blank values.
pub fn resolve_token_precedence(
    vault: Option<&str>,
    env: Option<&str>,
    gh_cli: Option<&str>,
) -> Option<(String, TokenSource)> {
    for (candidate, source) in [
        (vault, TokenSource::Vault),
        (env, TokenSource::Env),
        (gh_cli, TokenSource::GhCli),
    ] {
        if let Some(raw) = candidate {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return Some((trimmed.to_owned(), source));
            }
        }
    }
    None
}

/// Deterministically formats an external GitHub/Linear issue into a self-contained
/// Advisor prompt ready for brief synthesis.
pub fn format_issue_brief_prompt(
    provider: IntegrationProvider,
    key: &str,
    title: &str,
    body: &str,
    url: &str,
    labels: &[String],
) -> String {
    let mut out = String::new();
    let clean_key = key.trim();
    let clean_title = title.trim();
    let clean_url = url.trim();
    let clean_body = body.trim();
    let clean_labels: Vec<&str> = labels
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();

    let _ = writeln!(
        out,
        "Draft a self-contained swarm brief for {} issue `{clean_key}`: {clean_title}",
        provider.display_name()
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "- **Provider:** {}", provider.display_name());
    let _ = writeln!(out, "- **Issue Key:** `{clean_key}`");
    let _ = writeln!(out, "- **Title:** {clean_title}");
    let _ = writeln!(out, "- **URL:** {clean_url}");
    if !clean_labels.is_empty() {
        let _ = writeln!(out, "- **Labels:** {}", clean_labels.join(", "));
    }
    if !clean_body.is_empty() {
        let _ = writeln!(out, "\n## Issue Description\n{clean_body}");
    }
    let _ = write!(
        out,
        "\nInspect the repository read-only, clarify only genuine product or architectural forks if needed, and propose an executable swarm brief covering acceptance criteria and verification."
    );
    out.trim().to_owned()
}
