use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::adapters::platform::atomic_replace_file;
pub use crate::adapters::platform::user_home_dir;
pub use crate::core::check_mode::{JigSpec, select_jigs_for_diff};
pub use crate::core::checks::{BlastRadiusConfig, BoundaryConfig, ContractSpec};
pub use crate::core::providers::{
    FailoverConfig, ModelsConfig, ModelsConfigSource, RoleModelTarget,
};
use crate::core::types::{ProofTier, RepoPosture};

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read config '{path}': {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("failed to write config '{path}': {source}")]
    Write {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("failed to parse TOML '{path}': {source}")]
    Parse {
        path: PathBuf,
        source: Box<toml::de::Error>,
    },
    #[error("failed to serialize TOML config: {source}")]
    Serialize { source: toml::ser::Error },
    #[error("invalid config: {reason}")]
    Invalid { reason: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ProjectConfig {
    #[serde(default)]
    pub project: ProjectMeta,
    #[serde(default)]
    pub boundaries: BoundaryConfig,
    #[serde(default)]
    pub ratchet: RatchetConfig,
    #[serde(default)]
    pub blast_radius: BlastRadiusConfig,
    #[serde(default)]
    pub contracts: Vec<ContractSpec>,
    #[serde(default)]
    pub oracle: OracleConfig,
    #[serde(default)]
    pub cache: CacheConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectMeta {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub posture: RepoPosture,
    #[serde(default)]
    pub proof_tier: ProofTier,
    #[serde(default)]
    pub domains: Vec<String>,
    #[serde(default)]
    pub architecture: Option<String>,
    #[serde(default)]
    pub jigs: Vec<JigSpec>,
    /// Opt in to the mutation kill-rate gate (90% on standard/formal presets).
    #[serde(default)]
    pub mutation_testing: bool,
    /// Opt in to the performance benchmark gate (`.swarm/bench/<name>/bench`).
    #[serde(default)]
    pub benchmarks: bool,
    /// Repository-relative paths of the specs that govern this project (product, API, security,
    /// architecture). Listed in the standing instructions of `@spec-author`, `@reviewer` and
    /// every blind council member; see [`crate::core::packs::compose_authoritative_specs_section`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub authoritative_specs: Vec<String>,
}

impl Default for ProjectMeta {
    fn default() -> Self {
        Self {
            name: None,
            posture: RepoPosture::Greenfield,
            proof_tier: ProofTier::Standard,
            domains: Vec::new(),
            architecture: None,
            jigs: Vec::new(),
            mutation_testing: false,
            benchmarks: false,
            authoritative_specs: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RatchetConfig {
    #[serde(default = "default_exclude_dirs")]
    pub exclude_dirs: Vec<String>,
    #[serde(default)]
    pub baseline_suppressions: usize,
}

impl Default for RatchetConfig {
    fn default() -> Self {
        Self {
            exclude_dirs: default_exclude_dirs(),
            baseline_suppressions: 0,
        }
    }
}

fn default_exclude_dirs() -> Vec<String> {
    ["target", "node_modules", ".git", ".repos", "dist", ".swarm"]
        .into_iter()
        .map(ToOwned::to_owned)
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct OracleConfig {
    /// Optional read-only path to protected `teamwork_code_quality_swarm` repo.
    #[serde(default)]
    pub cqswarm_home: Option<PathBuf>,
    /// Optional external check commands (e.g. `cqswarm check-gates --gate 3`).
    #[serde(default)]
    pub extra_checks: Vec<String>,
    /// Optional extra jig directories (e.g. `~/wurkshop/jigs`), read-only.
    #[serde(default)]
    pub extra_jig_dirs: Vec<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CacheConfig {
    /// Pre-warm worktrees with APFS Copy-on-Write clones / lockfile-matched symlinks (default: `true`).
    #[serde(default = "default_warm_worktrees")]
    pub warm_worktrees: bool,
    /// Optional shared `CARGO_TARGET_DIR` path (relative to repo root or absolute).
    #[serde(default)]
    pub cargo_target_dir: Option<PathBuf>,
    /// Enable `RUSTC_WRAPPER=sccache` when `sccache` is on `PATH`
    /// (auto-enabled by default when installed; set `false` to opt out).
    #[serde(default)]
    pub sccache: Option<bool>,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            warm_worktrees: true,
            cargo_target_dir: None,
            sccache: None,
        }
    }
}

const fn default_warm_worktrees() -> bool {
    true
}

/// Loads `.swarm.toml` (or `.swarm/project.toml`) if present; otherwise auto-detects jigs
/// zero-friction without ever blocking the user.
pub fn load_or_detect_project_config(target: &Path) -> Result<ProjectConfig, ConfigError> {
    let candidates = [
        target.join(".swarm.toml"),
        target.join(".swarm/project.toml"),
    ];
    for path in candidates {
        if path.is_file() {
            let raw = fs::read_to_string(&path).map_err(|source| ConfigError::Read {
                path: path.clone(),
                source,
            })?;
            let mut cfg: ProjectConfig =
                toml::from_str(&raw).map_err(|source| ConfigError::Parse {
                    path: path.clone(),
                    source: Box::new(source),
                })?;
            for jig in &cfg.project.jigs {
                jig.validate().map_err(|err| ConfigError::Invalid {
                    reason: err.to_string(),
                })?;
            }
            if cfg.project.jigs.is_empty() {
                cfg.project.jigs = detect_jigs(target);
            }
            return Ok(cfg);
        }
    }

    let mut detected = ProjectConfig::default();
    detected.project.name = target
        .file_name()
        .and_then(|n| n.to_str())
        .map(ToOwned::to_owned);
    detected.project.jigs = detect_jigs(target);
    Ok(detected)
}

/// Default hub home directory (`~/.swarm-runner`, overridable via `SWARM_HUB_HOME`).
pub fn default_hub_home() -> PathBuf {
    if let Ok(custom) = std::env::var("SWARM_HUB_HOME") {
        if !custom.trim().is_empty() {
            return PathBuf::from(custom);
        }
    }
    user_home_dir().map_or_else(
        || PathBuf::from(".swarm-runner"),
        |h| h.join(".swarm-runner"),
    )
}

/// Returns the global hub-level `models.toml` path (`<hub_home>/models.toml`).
pub fn global_models_config_path(hub_home: &Path) -> PathBuf {
    hub_home.join("models.toml")
}

/// Loads `<hub_home>/models.toml` if present, or `Ok(None)` if absent.
pub fn load_global_models_config(hub_home: &Path) -> Result<Option<ModelsConfig>, ConfigError> {
    let path = global_models_config_path(hub_home);
    if !path.is_file() {
        return Ok(None);
    }
    read_models_toml(&path).map(Some)
}

/// Loads a repo-level `models.toml` override (`<repo>/.swarm/models.toml` then
/// `<repo>/models.toml`) if present, or `Ok(None)` if absent.
pub fn load_repo_models_config(repo_root: &Path) -> Result<Option<ModelsConfig>, ConfigError> {
    let candidates = [
        repo_root.join(".swarm/models.toml"),
        repo_root.join("models.toml"),
    ];
    for path in candidates {
        if path.is_file() {
            return read_models_toml(&path).map(Some);
        }
    }
    Ok(None)
}

/// Loads the effective `ModelsConfig` with strict whole-file precedence (no merging across files):
/// 1. Repo override (`<repo>/.swarm/models.toml` or `<repo>/models.toml`) -> `ModelsConfigSource::Repo`
/// 2. Global override (`<hub_home>/models.toml`) -> `ModelsConfigSource::Global`
/// 3. `auto_default` (or `ModelsConfig::default()`) -> `ModelsConfigSource::Auto`
pub fn load_effective_models_config(
    repo_root: Option<&Path>,
    hub_home: &Path,
    auto_default: Option<ModelsConfig>,
) -> Result<(ModelsConfig, ModelsConfigSource), ConfigError> {
    if let Some(repo) = repo_root {
        if let Some(repo_cfg) = load_repo_models_config(repo)? {
            return Ok((repo_cfg, ModelsConfigSource::Repo));
        }
    }
    if let Some(global_cfg) = load_global_models_config(hub_home)? {
        return Ok((global_cfg, ModelsConfigSource::Global));
    }
    Ok((auto_default.unwrap_or_default(), ModelsConfigSource::Auto))
}

/// Validates and atomically persists `<hub_home>/models.toml`.
///
/// Rejects invalid configs before touching disk, writes to a unique temp file inside `hub_home`,
/// atomically renames it into place, and cleans up the temp file on any error so zero temp files
/// remain on success or failure.
pub fn save_global_models_config(
    hub_home: &Path,
    cfg: &ModelsConfig,
) -> Result<PathBuf, ConfigError> {
    cfg.validate()
        .map_err(|reason| ConfigError::Invalid { reason })?;
    let encoded =
        toml::to_string_pretty(cfg).map_err(|source| ConfigError::Serialize { source })?;

    fs::create_dir_all(hub_home).map_err(|source| ConfigError::Write {
        path: hub_home.to_path_buf(),
        source,
    })?;

    let final_path = global_models_config_path(hub_home);
    let tmp_path = hub_home.join(format!(".models-{}.tmp", Uuid::new_v4()));

    let write_res = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&tmp_path)?;
        file.write_all(encoded.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(source) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(ConfigError::Write {
            path: tmp_path,
            source,
        });
    }

    if let Err(source) = atomic_replace_file(&tmp_path, &final_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(ConfigError::Write {
            path: final_path,
            source,
        });
    }

    Ok(final_path)
}

pub fn load_models_config(target: &Path) -> Result<ModelsConfig, ConfigError> {
    Ok(load_repo_models_config(target)?.unwrap_or_default())
}

fn read_models_toml(path: &Path) -> Result<ModelsConfig, ConfigError> {
    let raw = fs::read_to_string(path).map_err(|source| ConfigError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    let cfg: ModelsConfig = toml::from_str(&raw).map_err(|source| ConfigError::Parse {
        path: path.to_path_buf(),
        source: Box::new(source),
    })?;
    cfg.validate()
        .map_err(|reason| ConfigError::Invalid { reason })?;
    Ok(cfg)
}

const DETECT_JIGS_EXCLUDED_DIRS: &[&str] = &[
    "target",
    "node_modules",
    "dist",
    "build",
    "vendor",
    "venv",
    "__pycache__",
];

fn detect_manifests_in_dir(dir: &Path, rel_dir: Option<&str>, jigs: &mut Vec<JigSpec>) {
    let push_kind = |kind: &str, jigs: &mut Vec<JigSpec>| match rel_dir {
        Some(sub) => jigs.push(JigSpec::in_dir(kind, sub)),
        None => jigs.push(JigSpec::root(kind)),
    };
    if dir.join("Cargo.toml").is_file() {
        push_kind("rust", jigs);
    }
    if dir.join("package.json").is_file() {
        push_kind("typescript", jigs);
    }
    if dir.join("pyproject.toml").is_file() || dir.join("requirements.txt").is_file() {
        push_kind("python", jigs);
    }
}

/// Fast manifest-based jig auto-detection (root and 1-level-down sub-packages).
///
/// Returns root jigs first (`rust`, `typescript`, `python`), followed by 1-level-down
/// sub-package jigs sorted deterministically by directory name (then kind), skipping
/// hidden directories (`.git`, `.swarm`, `.venv`, ...) and build/vendor directories
/// (`target`, `node_modules`, `dist`, `build`, `vendor`, `venv`, `__pycache__`).
pub fn detect_jigs(target: &Path) -> Vec<JigSpec> {
    let mut jigs = Vec::new();
    detect_manifests_in_dir(target, None, &mut jigs);

    let Ok(entries) = fs::read_dir(target) else {
        return jigs;
    };
    let mut subdirs: Vec<String> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let file_type = entry.file_type().ok()?;
            if !file_type.is_dir() {
                return None;
            }
            let name = entry.file_name().into_string().ok()?;
            if name.starts_with('.') || DETECT_JIGS_EXCLUDED_DIRS.contains(&name.as_str()) {
                return None;
            }
            Some(name)
        })
        .collect();
    subdirs.sort();

    for subdir in subdirs {
        let sub_path = target.join(&subdir);
        detect_manifests_in_dir(&sub_path, Some(&subdir), &mut jigs);
    }

    jigs
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "unit tests assert invariants directly"
)]
mod tests {
    use std::collections::BTreeMap;

    use tempfile::TempDir;

    use super::*;

    fn target(driver: &str, provider: &str, model: &str) -> RoleModelTarget {
        RoleModelTarget {
            driver: driver.to_owned(),
            provider: provider.to_owned(),
            model: model.to_owned(),
            command: Vec::new(),
            reasoning_effort: None,
            billing: None,
            fallbacks: Vec::new(),
        }
    }

    #[test]
    fn save_global_models_config_rejects_invalid_without_creating_files() {
        let tmp = TempDir::new().expect("tempdir");
        let hub_home = tmp.path().join("hub-home");
        let bad = ModelsConfig {
            defaults: target("  ", "codex", "gpt-5"),
            roles: BTreeMap::new(),
            failover: FailoverConfig::default(),
            tools: std::collections::BTreeMap::new(),
            council: crate::core::council::CouncilConfig::default(),
        };
        let err = save_global_models_config(&hub_home, &bad);
        assert!(matches!(err, Err(ConfigError::Invalid { .. })));
        assert!(!global_models_config_path(&hub_home).exists());
        assert!(!hub_home.exists());
    }

    #[test]
    fn save_global_models_config_writes_atomically_with_zero_temp_files() {
        let tmp = TempDir::new().expect("tempdir");
        let hub_home = tmp.path().join("hub-home");

        let mut roles = BTreeMap::new();
        roles.insert("advisor".to_owned(), target("codex", "codex", "gpt-5.4"));
        let cfg = ModelsConfig {
            defaults: target("omp", "omp", "sonnet"),
            roles,
            failover: FailoverConfig {
                chain: vec!["sonnet".to_owned(), "gpt-5.4".to_owned()],
            },
            tools: std::collections::BTreeMap::new(),
            council: crate::core::council::CouncilConfig::default(),
        };

        let saved_path = save_global_models_config(&hub_home, &cfg).expect("save global");
        assert_eq!(saved_path, global_models_config_path(&hub_home));
        let loaded = load_global_models_config(&hub_home)
            .expect("load global")
            .expect("some global");
        assert_eq!(loaded, cfg);

        for entry in fs::read_dir(&hub_home).expect("read_dir") {
            let name = entry.expect("entry").file_name();
            let s = name.to_string_lossy();
            assert!(!s.ends_with(".tmp"), "unexpected leftover temp file: {s}");
        }
    }

    #[test]
    fn load_effective_models_config_enforces_whole_file_precedence() {
        let tmp = TempDir::new().expect("tempdir");
        let hub_home = tmp.path().join("hub-home");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".swarm")).expect("mkdir .swarm");

        let auto = ModelsConfig {
            defaults: target("acp", "omp", "auto-model"),
            roles: BTreeMap::new(),
            failover: FailoverConfig::default(),
            tools: std::collections::BTreeMap::new(),
            council: crate::core::council::CouncilConfig::default(),
        };

        // 1. Neither repo nor global -> Auto
        let (eff, src) =
            load_effective_models_config(Some(&repo), &hub_home, Some(auto.clone())).expect("auto");
        assert_eq!(src, ModelsConfigSource::Auto);
        assert_eq!(eff, auto);

        // 2. Global exists -> Global
        let mut global_roles = BTreeMap::new();
        global_roles.insert("reviewer".to_owned(), target("claude", "claude", "opus"));
        let global_cfg = ModelsConfig {
            defaults: target("codex", "codex", "gpt-5.4"),
            roles: global_roles,
            failover: FailoverConfig::default(),
            tools: std::collections::BTreeMap::new(),
            council: crate::core::council::CouncilConfig::default(),
        };
        save_global_models_config(&hub_home, &global_cfg).expect("save global");

        let (eff, src) = load_effective_models_config(Some(&repo), &hub_home, Some(auto.clone()))
            .expect("global");
        assert_eq!(src, ModelsConfigSource::Global);
        assert_eq!(eff, global_cfg);

        // 3. Repo exists -> Repo wins whole-file (does NOT inherit global `roles.reviewer`)
        let repo_cfg = ModelsConfig {
            defaults: target("pi", "pi", "repo-only-model"),
            roles: BTreeMap::new(),
            failover: FailoverConfig::default(),
            tools: std::collections::BTreeMap::new(),
            council: crate::core::council::CouncilConfig::default(),
        };
        fs::write(
            repo.join(".swarm/models.toml"),
            toml::to_string_pretty(&repo_cfg).expect("encode repo"),
        )
        .expect("write repo models");

        let (eff, src) =
            load_effective_models_config(Some(&repo), &hub_home, Some(auto)).expect("repo");
        assert_eq!(src, ModelsConfigSource::Repo);
        assert_eq!(eff, repo_cfg);
        assert!(!eff.roles.contains_key("reviewer"));
    }

    #[test]
    fn read_models_toml_validates_empty_driver_and_model() {
        let tmp = TempDir::new().expect("tempdir");
        let hub_home = tmp.path().join("hub-home");
        fs::create_dir_all(&hub_home).expect("mkdir hub_home");

        fs::write(
            global_models_config_path(&hub_home),
            r#"
[defaults]
driver = "codex"
provider = "codex"
model = ""
"#,
        )
        .expect("write invalid global models");

        let err = load_global_models_config(&hub_home);
        assert!(
            matches!(err, Err(ConfigError::Invalid { .. })),
            "expected ConfigError::Invalid for empty model, got {err:?}"
        );

        fs::write(
            global_models_config_path(&hub_home),
            r#"
[defaults]
driver = "   "
provider = "codex"
model = "gpt-5.4"
"#,
        )
        .expect("write invalid driver models");

        let err_driver = load_global_models_config(&hub_home);
        assert!(
            matches!(err_driver, Err(ConfigError::Invalid { .. })),
            "expected ConfigError::Invalid for empty driver, got {err_driver:?}"
        );
    }
}
