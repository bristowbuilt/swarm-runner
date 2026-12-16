//! `CheckRunner`: jigs, project checks and spec tests behind one build-job limiter and one
//! tree-OID check cache.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use swarm_core::gates::ProofKind;
use swarm_core::ids::CommitSha;
use swarm_core::ports::CheckOutcome;
use swarm_core::spec::SpecRecord;

use crate::cache::{BuildJobLimiter, CheckCache, CheckCacheKey};
use crate::error::CheckError;
use crate::jigs::{JigMode, JigRegistry};
use crate::project_check::{CheckContext, ProjectCheckRegistry};
use crate::spec_runner::{integrity_failure, run_spec_command, verify_spec_integrity};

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

    /// Locked spec tests: integrity is verified live on every call (never cached), then
    /// `test_command` runs (cached per code tree and command) under `ctx.sandbox`.
    pub async fn run_spec_tests(
        &self,
        ctx: &CheckContext,
        specs: &[SpecRecord],
        current_hashes: &BTreeMap<String, String>,
        test_command: &[String],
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
            format!("cmd={test_command:?};specs={}", ids.join(",")),
        );
        let run = || async {
            let _slot = self.limiter.acquire().await?;
            run_spec_command(
                &ctx.worktree_path,
                &ctx.commit_sha,
                &ctx.code_tree_oid,
                test_command,
                ctx.sandbox.as_ref(),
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
        let base_key = base.map_or("-", CommitSha::as_str);
        let extra = format!("jigs={};base={base_key}", self.jigs.signature());
        let key = Self::key(&ctx, mode.proof_kind(), extra);
        let run = || async {
            let _slot = self.limiter.acquire().await?;
            let env = swarm_git::cache::sccache_env();
            self.jigs.run(mode, &ctx, base, &env).await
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
