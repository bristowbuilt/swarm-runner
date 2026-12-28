//! The pluggable `ProjectCheck` trait, its execution context, and the registry that resolves
//! triggers and runs checks through the build-job limiter and check cache.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use swarm_core::config::EffectiveConfig;
use swarm_core::gates::ProofKind;
use swarm_core::ids::{CommitSha, TreeOid};
use swarm_core::paths::matches_owned_path;
use swarm_core::ports::{CheckOutcome, CheckStatus, ProjectCheckSpec, ProjectCheckTrigger};
use swarm_core::rigour_contract::FormalProofSpec;
use swarm_core::types::{Rigour, SandboxPolicy};

use crate::cache::{BuildJobLimiter, CheckCache, CheckCacheKey};
use crate::definition::build_check_env;
use crate::error::CheckError;
use crate::plugins::{BenchmarkCheck, FormalCheck, VerifyPackCheck, VisualQaCheck};

/// A boxed, `Send` future (keeps [`ProjectCheck`] object-safe).
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Everything a check needs to know about the commit it proves.
#[derive(Debug, Clone)]
pub struct CheckContext {
    /// The owner's repository (source of the immutable `base_sha` objects).
    pub repo_path: PathBuf,
    /// The checkout being checked (untrusted: builder-written).
    pub worktree_path: PathBuf,
    /// The run's immutable base commit; scripts and config are only ever read from here.
    pub base_sha: CommitSha,
    pub commit_sha: CommitSha,
    pub code_tree_oid: TreeOid,
    pub rigour: Rigour,
    pub formal_proof: Option<FormalProofSpec>,
    pub effective_config: EffectiveConfig,
    /// Repo-relative files changed in `base_sha..commit_sha`.
    pub changed_files: Vec<String>,
    pub opt_in_flags: BTreeSet<String>,
    /// The OS sandbox policy every check subprocess runs under
    /// ([`SandboxPolicy::off`] when unsandboxed).
    pub sandbox: SandboxPolicy,
    /// Declared environment for every check subprocess (built by `build_check_env`; empty
    /// falls back to `build_check_env(&effective_config, &BTreeMap::new())`).
    pub env: BTreeMap<String, String>,
    /// Per-command time limit (`Duration::ZERO` = the `CheckRunner` default).
    pub timeout: Duration,
}

impl CheckContext {
    #[must_use]
    pub fn with_formal_proof(mut self, formal_proof: Option<FormalProofSpec>) -> Self {
        self.formal_proof = formal_proof;
        self
    }

    /// The complete declared environment for a subprocess, with `extra` merged on top.
    pub fn env_for(&self, extra: &BTreeMap<String, String>) -> BTreeMap<String, String> {
        let mut out = if self.env.is_empty() {
            build_check_env(&self.effective_config, extra)
        } else {
            let mut base = self.env.clone();
            for (k, v) in extra {
                base.insert(k.clone(), v.clone());
            }
            base
        };
        out.entry("PATH".to_owned())
            .or_insert_with(swarm_sandbox::platform::login_shell_path);
        out
    }

    /// A `CheckOutcome` for this context's commit and code tree, recording the declared
    /// environment's variable names (never values).
    pub fn outcome(
        &self,
        kind: ProofKind,
        status: CheckStatus,
        summary: String,
        output_excerpt: Option<String>,
        duration_ms: u64,
    ) -> CheckOutcome {
        let env_keys = swarm_sandbox::env_var_names(&self.env_for(&BTreeMap::new()));
        self.outcome_with_env(kind, status, summary, output_excerpt, duration_ms, env_keys)
    }

    /// Like [`Self::outcome`] with an explicit variable-name list from the exact env used.
    pub fn outcome_with_env(
        &self,
        kind: ProofKind,
        status: CheckStatus,
        summary: String,
        output_excerpt: Option<String>,
        duration_ms: u64,
        env_keys: Vec<String>,
    ) -> CheckOutcome {
        CheckOutcome {
            kind,
            commit_sha: self.commit_sha.clone(),
            code_tree_oid: self.code_tree_oid.clone(),
            status,
            summary,
            output_excerpt,
            duration_ms,
            env_keys,
            artifact_commit: None,
            failure_signature: None,
        }
    }
}

/// Whether `trigger` activates for `ctx`.
pub fn trigger_matches(trigger: &ProjectCheckTrigger, ctx: &CheckContext) -> bool {
    match trigger {
        ProjectCheckTrigger::Always => true,
        ProjectCheckTrigger::RigourAtLeast(min) => ctx.rigour >= *min,
        ProjectCheckTrigger::PathGlob(glob) => ctx
            .changed_files
            .iter()
            .any(|f| matches_owned_path(f, glob)),
        ProjectCheckTrigger::OptInFlag(flag) => ctx.opt_in_flags.contains(flag),
    }
}

/// A pluggable project-level check (formal model, benchmark, verification pack, visual QA...).
pub trait ProjectCheck: Send + Sync {
    fn id(&self) -> &str;

    fn spec(&self) -> ProjectCheckSpec;

    fn run<'a>(&'a self, ctx: &'a CheckContext) -> BoxFuture<'a, Result<CheckOutcome, CheckError>>;

    /// Check prerequisites before a workspace exists.
    fn preflight<'a>(&'a self, _ctx: &'a CheckContext) -> BoxFuture<'a, Result<(), CheckError>> {
        Box::pin(async { Ok(()) })
    }

    /// Whether this check applies to `ctx`; defaults to [`trigger_matches`] on `spec().trigger`.
    fn is_triggered<'a>(
        &'a self,
        ctx: &'a CheckContext,
    ) -> BoxFuture<'a, Result<bool, CheckError>> {
        let hit = trigger_matches(&self.spec().trigger, ctx);
        Box::pin(async move { Ok(hit) })
    }

    /// `false` for checks that read `.swarm/formal/**` or `.swarm/bench/**` (excluded from
    /// `code_tree_oid`), so their results are cached per commit instead of per code tree.
    fn cache_by_code_tree(&self) -> bool {
        true
    }
}

trait FormalCacheKey {
    fn cache_key(&self) -> Result<String, CheckError>;
}

impl FormalCacheKey for FormalProofSpec {
    fn cache_key(&self) -> Result<String, CheckError> {
        // Preserve both paths without delimiter collisions.
        Ok(serde_json::to_string(self)?)
    }
}

/// Registered project checks, in registration order.
#[derive(Default)]
pub struct ProjectCheckRegistry {
    checks: Vec<Arc<dyn ProjectCheck>>,
}

impl fmt::Debug for ProjectCheckRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.ids()).finish()
    }
}

impl ProjectCheckRegistry {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// `formal`, `benchmark`, `verify` and `visual` with host-detected tools.
    pub fn with_builtins() -> Self {
        let checks: Vec<Arc<dyn ProjectCheck>> = vec![
            Arc::new(FormalCheck::default()),
            Arc::new(BenchmarkCheck),
            Arc::new(VerifyPackCheck),
            Arc::new(VisualQaCheck::default()),
        ];
        Self { checks }
    }

    /// Adds `check`; an id that is already registered is rejected.
    pub fn register(&mut self, check: Arc<dyn ProjectCheck>) -> Result<(), CheckError> {
        if self.get(check.id()).is_some() {
            return Err(CheckError::InvalidInput(format!(
                "project check '{}' is already registered",
                check.id()
            )));
        }
        self.checks.push(check);
        Ok(())
    }

    /// Replaces the check with the same id (or adds it), e.g. to swap in a configured toolchain.
    pub fn replace(&mut self, check: Arc<dyn ProjectCheck>) {
        self.checks.retain(|c| c.id() != check.id());
        self.checks.push(check);
    }

    pub fn ids(&self) -> Vec<&str> {
        self.checks.iter().map(|c| c.id()).collect()
    }

    pub fn get(&self, id: &str) -> Option<Arc<dyn ProjectCheck>> {
        self.checks.iter().find(|c| c.id() == id).map(Arc::clone)
    }

    /// Ids of the checks that apply to `ctx`, in registration order, without duplicates.
    pub async fn triggered_checks(&self, ctx: &CheckContext) -> Result<Vec<String>, CheckError> {
        let mut out: Vec<String> = Vec::new();
        for check in &self.checks {
            if !out.iter().any(|id| id == check.id()) && check.is_triggered(ctx).await? {
                out.push(check.id().to_owned());
            }
        }
        Ok(out)
    }

    /// Runs check `id` under one `limiter` slot, coalesced and cached in `cache`. The outcome is
    /// stamped with `ProofKind::ProjectCheck(id)` and the caller's commit.
    pub async fn run_check(
        &self,
        id: &str,
        ctx: &CheckContext,
        limiter: &BuildJobLimiter,
        cache: &CheckCache,
    ) -> Result<CheckOutcome, CheckError> {
        let check = self
            .get(id)
            .ok_or_else(|| CheckError::InvalidInput(format!("unknown project check '{id}'")))?;
        let kind = ProofKind::ProjectCheck(id.to_owned());
        let mut extra_key = format!("base={}", ctx.base_sha);
        if cache.requires_commit() || !check.cache_by_code_tree() {
            extra_key = format!("{extra_key};commit={}", ctx.commit_sha);
        }
        if let ("formal", Some(proof)) = (id, &ctx.formal_proof) {
            extra_key = format!("{extra_key};proof={}", proof.cache_key()?);
        }
        let key = CheckCacheKey {
            code_tree_oid: ctx.code_tree_oid.clone(),
            kind: kind.clone(),
            extra_key,
        };
        let mut outcome = cache
            .get_or_run(key, || async {
                let _slot = limiter.acquire().await?;
                check.run(ctx).await
            })
            .await?;
        outcome.kind = kind;
        outcome.commit_sha = ctx.commit_sha.clone();
        Ok(outcome)
    }
}
