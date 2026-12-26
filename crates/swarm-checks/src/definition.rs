//! The one definition of a check: its config, jigs, working directory, base and head commits,
//! sandbox policy, and declared environment. Used identically by the Hub (baseline, fast,
//! merge, full, spec, red-test, project checks), `swarm-runner check`, and `swarm-runner doctor`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use swarm_core::config::EffectiveConfig;
use swarm_core::ids::CommitSha;
use swarm_core::types::{Rigour, SandboxMode, SandboxPolicy};
use swarm_git::tree::{changed_files_between, compute_code_tree_oid};
use swarm_sandbox::{ChildEnvKind, declared_env};

use crate::cache::{BuildJobLimiter, CheckCache, default_max_build_jobs};
use crate::config_loader::load_effective_config_at_base;
use crate::error::CheckError;
use crate::jigs::JigRegistry;
use crate::project_check::{CheckContext, ProjectCheckRegistry};
use crate::runner::CheckRunner;

/// Inputs to [`build_check_sandbox`]: one place that constructs the `SandboxPolicy` every
/// check subprocess runs under.
#[derive(Debug, Clone)]
pub struct CheckSandboxSpec<'a> {
    pub worktree_path: &'a Path,
    pub mode: SandboxMode,
    pub extra_writable_caches: &'a [String],
    pub hub_home: Option<&'a Path>,
    pub workspaces_root: Option<&'a Path>,
    pub keep_workspace_paths: &'a [&'a Path],
}

/// Builds the canonical verification-check [`SandboxPolicy`]: Hub secrets and sibling
/// workspaces are denied even when `mode` is `Off` so the policy shape is identical everywhere.
pub fn build_check_sandbox(spec: &CheckSandboxSpec<'_>) -> SandboxPolicy {
    let mut denied = match spec.workspaces_root {
        Some(root) => swarm_sandbox::sibling_workspace_dirs(root, spec.keep_workspace_paths),
        None => Vec::new(),
    };
    denied.extend(swarm_sandbox::default_denied_read_paths(spec.hub_home));
    SandboxPolicy {
        mode: spec.mode,
        read_only: false,
        extra_writable_caches: match spec.mode {
            SandboxMode::Enforced => spec.extra_writable_caches.to_vec(),
            SandboxMode::Off => Vec::new(),
        },
        denied_read_paths: denied,
        allowed_read_paths: Vec::new(),
        writable_session_dirs: Vec::new(),
        ..SandboxPolicy::off(spec.worktree_path.to_string_lossy())
    }
}

/// Builds the declared environment for a check subprocess: OS/toolchain allowlist + owner
/// `[env].path` and `[env].passthrough` + `sccache` (when installed) + explicit `extra`.
/// Drops every unlisted variable from the Hub/CLI launcher's environment.
pub fn build_check_env(
    config: &EffectiveConfig,
    extra: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    build_check_env_for_sandbox(config, extra, SandboxMode::Off)
}

/// Like [`build_check_env`], refusing to inject or keep `sccache` as `RUSTC_WRAPPER` under
/// `SandboxMode::Enforced` when no unsandboxed `sccache` daemon is listening.
pub fn build_check_env_for_sandbox(
    config: &EffectiveConfig,
    extra: &BTreeMap<String, String>,
    sandbox_mode: SandboxMode,
) -> BTreeMap<String, String> {
    let search_path = swarm_sandbox::declared_path(&config.env.path);
    let mut merged = swarm_git::cache::sccache_env_for_sandbox(&search_path, sandbox_mode);
    for (k, v) in extra {
        merged.insert(k.clone(), v.clone());
    }
    let mut out = declared_env(ChildEnvKind::Check, &config.env, &merged);
    let _ = swarm_sandbox::sccache::sanitize_sandboxed_sccache_env(&mut out, sandbox_mode);
    out
}

/// Inputs to [`build_check_context`]: the repo, worktree, base and head commits, config,
/// sandbox and timeout for one check invocation.
#[derive(Debug, Clone)]
pub struct CheckContextSpec {
    pub repo_path: PathBuf,
    pub worktree_path: PathBuf,
    pub base_sha: CommitSha,
    pub head_sha: CommitSha,
    pub rigour: Rigour,
    pub effective_config: EffectiveConfig,
    pub opt_in_flags: BTreeSet<String>,
    pub sandbox: SandboxPolicy,
    pub timeout: Duration,
}

/// Resolves git metadata (`code_tree_oid`, `changed_files` across `base..head`) and the
/// declared check environment into one [`CheckContext`].
pub async fn build_check_context(spec: CheckContextSpec) -> Result<CheckContext, CheckError> {
    let repo_path = swarm_sandbox::win::strip_verbatim_prefix(spec.repo_path);
    let worktree_path = swarm_sandbox::win::strip_verbatim_prefix(spec.worktree_path);
    let code_tree_oid = compute_code_tree_oid(&repo_path, spec.head_sha.as_str()).await?;
    let changed_files =
        changed_files_between(&repo_path, spec.base_sha.as_str(), spec.head_sha.as_str()).await?;
    let env =
        build_check_env_for_sandbox(&spec.effective_config, &BTreeMap::new(), spec.sandbox.mode);
    Ok(CheckContext {
        formal_proof: None,
        repo_path,
        worktree_path,
        base_sha: spec.base_sha,
        commit_sha: spec.head_sha,
        code_tree_oid,
        rigour: spec.rigour,
        effective_config: spec.effective_config,
        changed_files,
        opt_in_flags: spec.opt_in_flags,
        sandbox: spec.sandbox,
        env,
        timeout: spec.timeout,
    })
}

/// Inputs to [`prepare_repo_check`]: shared by `swarm-runner check` and `swarm-runner doctor`.
#[derive(Debug)]
pub struct RepoCheckSpec<'a> {
    pub global_config_path: Option<&'a Path>,
    pub repo_path: &'a Path,
    pub worktree_path: &'a Path,
    pub base_sha: CommitSha,
    pub head_sha: CommitSha,
    pub verify_sandbox_override: Option<SandboxMode>,
    pub hub_home: Option<&'a Path>,
    pub workspaces_root: Option<&'a Path>,
    pub keep_workspace_paths: &'a [&'a Path],
    pub opt_in_flags: BTreeSet<String>,
    pub timeout: Duration,
    pub limiter: Option<BuildJobLimiter>,
    pub cache: Option<Arc<CheckCache>>,
}

/// Ready-to-run check runner and context assembled from one repo check definition.
#[derive(Debug)]
pub struct PreparedRepoCheck {
    pub runner: CheckRunner,
    pub ctx: CheckContext,
    pub config: EffectiveConfig,
}

/// Loads effective config and jigs at `spec.base_sha` and assembles the [`CheckRunner`] and
/// [`CheckContext`] through the exact same definition the Hub uses.
pub async fn prepare_repo_check(spec: RepoCheckSpec<'_>) -> Result<PreparedRepoCheck, CheckError> {
    let mut config =
        load_effective_config_at_base(spec.global_config_path, spec.repo_path, &spec.base_sha)
            .await?;
    if let Some(mode) = spec.verify_sandbox_override {
        config.verify_sandbox_mode = mode;
    }
    let jigs = JigRegistry::load_at_base(spec.repo_path, &spec.base_sha, &config.jigs).await?;
    let limiter = match spec.limiter {
        Some(limiter) => limiter,
        None => BuildJobLimiter::new(default_max_build_jobs())?,
    };
    let cache = spec.cache.unwrap_or_else(|| Arc::new(CheckCache::new()));
    let mut runner = CheckRunner::new(jigs, ProjectCheckRegistry::with_builtins(), limiter, cache);
    if !spec.timeout.is_zero() {
        runner = runner.with_default_timeout(spec.timeout);
    }
    let sandbox = build_check_sandbox(&CheckSandboxSpec {
        worktree_path: spec.worktree_path,
        mode: config.verify_sandbox_mode,
        extra_writable_caches: &config.extra_writable_caches,
        hub_home: spec.hub_home,
        workspaces_root: spec.workspaces_root,
        keep_workspace_paths: spec.keep_workspace_paths,
    });
    let ctx = build_check_context(CheckContextSpec {
        repo_path: spec.repo_path.to_path_buf(),
        worktree_path: spec.worktree_path.to_path_buf(),
        base_sha: spec.base_sha,
        head_sha: spec.head_sha,
        rigour: config.rigour,
        effective_config: config.clone(),
        opt_in_flags: spec.opt_in_flags,
        sandbox,
        timeout: spec.timeout,
    })
    .await?;
    Ok(PreparedRepoCheck {
        runner,
        ctx,
        config,
    })
}
