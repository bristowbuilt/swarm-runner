//! Config and rules loading. The repo layer and rules are read **only** from the immutable
//! base commit (`<base_sha>:.swarm.toml`, `<base_sha>:.swarm/rules/*.md`), never from a run or
//! builder working tree, so code under review cannot rewrite the rules it is checked by.

use std::path::{Path, PathBuf};

use swarm_core::config::{ConfigLayer, EffectiveConfig, merge_config_layers};
use swarm_core::ids::CommitSha;
use swarm_git::tree::{list_files_at_commit, read_file_at_commit};

use crate::error::CheckError;

/// Repo-relative path of the per-repo config layer.
pub const REPO_CONFIG_PATH: &str = ".swarm.toml";
/// Removed v1 fallback path; rejected loudly if committed so it is never silently ignored.
pub const LEGACY_REPO_CONFIG_PATH: &str = ".swarm/project.toml";
/// Repo-relative directory of rule documents.
pub const RULES_DIR: &str = ".swarm/rules";

/// `~/.swarm-runner/config.toml`, when a home directory is known.
pub fn default_global_config_path() -> Option<PathBuf> {
    swarm_sandbox::platform::user_home_dir().map(|h| h.join(".swarm-runner").join("config.toml"))
}

/// Parses the owner's global config layer from `path` (default
/// [`default_global_config_path`]). A missing file yields `ConfigLayer::default()`.
pub fn load_global_config_layer(path: Option<&Path>) -> Result<ConfigLayer, CheckError> {
    let Some(path) = path
        .map(Path::to_path_buf)
        .or_else(default_global_config_path)
    else {
        return Ok(ConfigLayer::default());
    };
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(toml::from_str::<ConfigLayer>(&text)?),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(ConfigLayer::default()),
        Err(err) => Err(err.into()),
    }
}

/// Parses `<base_sha>:.swarm.toml` strictly (`deny_unknown_fields`); absent means default.
/// Rejects `<base_sha>:.swarm/project.toml` loudly so a legacy v1 file is never silently ignored.
pub async fn load_repo_config_at_base(
    repo_path: &Path,
    base_sha: &CommitSha,
) -> Result<ConfigLayer, CheckError> {
    if read_file_at_commit(repo_path, base_sha.as_str(), LEGACY_REPO_CONFIG_PATH)
        .await?
        .is_some()
    {
        return Err(CheckError::InvalidInput(format!(
            "{LEGACY_REPO_CONFIG_PATH} is not supported in swarm-runner v2 (only {REPO_CONFIG_PATH} \
             at the repository root is loaded); move its settings to {REPO_CONFIG_PATH} and remove \
             {LEGACY_REPO_CONFIG_PATH}"
        )));
    }
    let Some(bytes) = read_file_at_commit(repo_path, base_sha.as_str(), REPO_CONFIG_PATH).await?
    else {
        return Ok(ConfigLayer::default());
    };
    let text = String::from_utf8(bytes)
        .map_err(|e| CheckError::InvalidInput(format!("{REPO_CONFIG_PATH} is not UTF-8: {e}")))?;
    Ok(toml::from_str::<ConfigLayer>(&text)?)
}

/// Defaults -> global layer -> base-commit repo layer, merged and validated by
/// [`merge_config_layers`] (which rejects untrusted repo settings such as `sandbox.mode = "off"`
/// or `models.*.command`).
pub async fn load_effective_config_at_base(
    global_config_path: Option<&Path>,
    repo_path: &Path,
    base_sha: &CommitSha,
) -> Result<EffectiveConfig, CheckError> {
    let global = load_global_config_layer(global_config_path)?;
    let repo = load_repo_config_at_base(repo_path, base_sha).await?;
    Ok(merge_config_layers(
        &EffectiveConfig::default(),
        &global,
        &repo,
    )?)
}

/// `(repo-relative path, contents)` of every `.swarm/rules/*.md` directly in the rules dir on
/// `base_sha`, sorted by path.
pub async fn load_rules_at_base(
    repo_path: &Path,
    base_sha: &CommitSha,
) -> Result<Vec<(String, String)>, CheckError> {
    let mut rules = Vec::new();
    for path in list_files_at_commit(repo_path, base_sha.as_str(), RULES_DIR).await? {
        let Some(name) = path
            .strip_prefix(RULES_DIR)
            .and_then(|r| r.strip_prefix('/'))
        else {
            continue;
        };
        if name.contains('/')
            || !std::path::Path::new(name)
                .extension()
                .is_some_and(|x| x.eq_ignore_ascii_case("md"))
        {
            continue;
        }
        if let Some(bytes) = read_file_at_commit(repo_path, base_sha.as_str(), &path).await? {
            rules.push((path, String::from_utf8_lossy(&bytes).into_owned()));
        }
    }
    Ok(rules)
}
