//! `CheckRunner`: jigs, project checks and spec tests behind one build-job limiter and one
//! tree-OID check cache.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use swarm_core::gates::ProofKind;
use swarm_core::ids::CommitSha;
use swarm_core::ports::CheckOutcome;
use swarm_core::spec::{RedTestEvidence, SpecRecord};

use crate::cache::{BuildJobLimiter, CheckCache, CheckCacheKey};
use crate::error::CheckError;
use crate::jigs::{JigMode, JigRegistry};
use crate::project_check::{CheckContext, ProjectCheckRegistry};
use crate::repo_checks::{commands_for, run_configured_checks};
use crate::spec_runner::{
    integrity_failure, red_test_evidence, run_spec_command, verify_spec_integrity,
};

/// Default per-command limit: a deadlocked test must not hold a build slot forever.
pub const DEFAULT_CHECK_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Runs every kind of check for one run.
#[derive(Debug)]
pub struct CheckRunner {
    jigs: JigRegistry,
    project_checks: ProjectCheckRegistry,
    limiter: BuildJobLimiter,
    cache: Arc<CheckCache>,
    default_timeout: Duration,
}

impl CheckRunner {
    /// `cache` and `limiter` may be shared across runners (host-wide limits and reuse).
    pub fn new(
        jigs: JigRegistry,
        project_checks: ProjectCheckRegistry,
        limiter: BuildJobLimiter,
        cache: Arc<CheckCache>,
    ) -> Self {
        Self {
            jigs,
            project_checks,
            limiter,
            cache,
            default_timeout: DEFAULT_CHECK_TIMEOUT,
        }
    }

    /// Time limit used when a `CheckContext::timeout` is zero.
    #[must_use]
    pub fn with_default_timeout(mut self, timeout: Duration) -> Self {
        self.default_timeout = timeout;
        self
    }

    pub fn jigs(&self) -> &JigRegistry {
        &self.jigs
    }

    pub fn project_checks(&self) -> &ProjectCheckRegistry {
        &self.project_checks
    }

    pub fn limiter(&self) -> &BuildJobLimiter {
        &self.limiter
    }

    pub fn cache(&self) -> &Arc<CheckCache> {
        &self.cache
    }

    /// Jigs in `--mode fast`, passing `--base <base_sha>` when given.
    pub async fn run_fast_check(
        &self,
        ctx: &CheckContext,
        base_sha: Option<&CommitSha>,
    ) -> Result<CheckOutcome, CheckError> {
        self.run_jigs(ctx, JigMode::Fast, base_sha).await
    }

    /// Jigs in `--mode full`.
    pub async fn run_full_check(&self, ctx: &CheckContext) -> Result<CheckOutcome, CheckError> {
        self.run_jigs(ctx, JigMode::Full, None).await
    }

    /// The registered project check `check_id`.
    pub async fn run_project_check(
        &self,
        ctx: &CheckContext,
        check_id: &str,
    ) -> Result<CheckOutcome, CheckError> {
        let ctx = self.resolve(ctx);
        self.project_checks
            .run_check(check_id, &ctx, &self.limiter, &self.cache)
            .await
    }

    /// The mechanical red-test + anti-hollow check of `spec` in `ctx.worktree_path`: runs
    /// `test_command` under one build-job slot and `ctx.sandbox` (never cached: the evidence
    /// is about this exact checkout).
    pub async fn verify_red_test(
        &self,
        ctx: &CheckContext,
        spec: &SpecRecord,
        test_command: &[String],
    ) -> Result<RedTestEvidence, CheckError> {
        let ctx = self.resolve(ctx);
        let _slot = self.limiter.acquire().await?;
        red_test_evidence(
            &ctx.worktree_path,
            spec,
            test_command,
            &ctx.sandbox,
            ctx.timeout,
        )
        .await
    }

    /// Locked spec tests: integrity is verified live on every call (never cached), then
    /// `test_command` runs (cached per code tree and command) under `ctx.sandbox`. A run that
    /// reports fewer than `expected_min_tests` tests (e.g. the sum of the locked specs'
    /// red-test `total_tests`) fails.
    pub async fn run_spec_tests(
        &self,
        ctx: &CheckContext,
        specs: &[SpecRecord],
        current_hashes: &BTreeMap<String, String>,
        test_command: &[String],
        expected_min_tests: usize,
    ) -> Result<CheckOutcome, CheckError> {
        if let Err(violation) = verify_spec_integrity(specs, current_hashes) {
            return Ok(integrity_failure(
                &ctx.commit_sha,
                &ctx.code_tree_oid,
                &violation,
            ));
        }
        let ctx = self.resolve(ctx);
        let ids: Vec<String> = specs
            .iter()
            .map(|s| format!("{}@{}", s.id, s.version))
            .collect();
        let key = Self::key(
            &ctx,
            ProofKind::SpecTests,
            format!(
                "cmd={test_command:?};specs={};min={expected_min_tests}",
                ids.join(",")
            ),
        );
        let run = || async {
            let _slot = self.limiter.acquire().await?;
            run_spec_command(
                &ctx.worktree_path,
                &ctx.commit_sha,
                &ctx.code_tree_oid,
                test_command,
                expected_min_tests,
                &ctx.sandbox,
                ctx.timeout,
            )
            .await
        };
        self.cached(&ctx, key, run).await
    }

    async fn run_jigs(
        &self,
        ctx: &CheckContext,
        mode: JigMode,
        base: Option<&CommitSha>,
    ) -> Result<CheckOutcome, CheckError> {
        let ctx = self.resolve(ctx);
        let cmds = commands_for(&ctx, mode);
        let uses_base =
            mode == JigMode::Fast || cmds.iter().flatten().any(|arg| arg == "{base_sha}");
        let base_key = if uses_base {
            base.unwrap_or(&ctx.base_sha).as_str()
        } else {
            base.map_or("-", CommitSha::as_str)
        };
        let deferred_full = mode == JigMode::Fast
            && self.jigs.jigs().is_empty()
            && cmds.is_empty()
            && !ctx.effective_config.checks.full.is_empty();
        let extra = format!(
            "jigs={};base={base_key};checks={cmds:?};deferred_full={deferred_full}",
            self.jigs.signature()
        );
        let key = Self::key(&ctx, mode.proof_kind(), extra);
        let run = || async {
            let _slot = self.limiter.acquire().await?;
            let env = swarm_git::cache::sccache_env();
            let jig_outcome = if self.jigs.jigs().is_empty() {
                None
            } else {
                Some(self.jigs.run(mode, &ctx, base, &env).await?)
            };
            run_configured_checks(&ctx, mode, base, jig_outcome, &env).await
        };
        self.cached(&ctx, key, run).await
    }

    fn key(ctx: &CheckContext, kind: ProofKind, extra_key: String) -> CheckCacheKey {
        CheckCacheKey {
            code_tree_oid: ctx.code_tree_oid.clone(),
            kind,
            extra_key,
        }
    }

    /// Runs through the cache, re-stamping a reused outcome with the caller's commit.
    async fn cached<F, Fut>(
        &self,
        ctx: &CheckContext,
        key: CheckCacheKey,
        run: F,
    ) -> Result<CheckOutcome, CheckError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<CheckOutcome, CheckError>>,
    {
        let mut outcome = self.cache.get_or_run(key, run).await?;
        outcome.commit_sha = ctx.commit_sha.clone();
        Ok(outcome)
    }

    /// `ctx` with a zero timeout replaced by the runner default.
    fn resolve<'a>(&self, ctx: &'a CheckContext) -> Cow<'a, CheckContext> {
        if ctx.timeout.is_zero() {
            let mut owned = ctx.clone();
            owned.timeout = self.default_timeout;
            Cow::Owned(owned)
        } else {
            Cow::Borrowed(ctx)
        }
    }
}
