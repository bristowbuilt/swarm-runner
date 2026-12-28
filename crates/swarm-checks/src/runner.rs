//! `CheckRunner`: jigs, project checks and spec tests behind one build-job limiter and one
//! tree-OID check cache.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use swarm_core::gates::ProofKind;
use swarm_core::ids::CommitSha;
use swarm_core::ports::{CheckOutcome, CheckStatus};
use swarm_core::spec::{RedTestEvidence, SpecRecord};
use swarm_sandbox::SandboxError;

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

    /// Jigs in `--mode fast`, always passing `--base <ctx.base_sha>`.
    pub async fn run_fast_check(&self, ctx: &CheckContext) -> Result<CheckOutcome, CheckError> {
        let result = self.run_jigs(ctx, JigMode::Fast, Some(&ctx.base_sha)).await;
        could_not_start(ctx, ProofKind::FastCheck, result)
    }

    /// Jigs in `--mode full`.
    pub async fn run_full_check(&self, ctx: &CheckContext) -> Result<CheckOutcome, CheckError> {
        let result = self.run_jigs(ctx, JigMode::Full, None).await;
        could_not_start(ctx, ProofKind::FullCheck, result)
    }

    /// The style failure ([`JigMode::Lint`], never cached) of a spec's `test_paths`, written since
    /// `since`: once they are locked the builder must pass the same lint but may not edit them.
    /// `None` when they are clean, no linter ran, or only files the author may not touch failed.
    pub async fn spec_style_failure(
        &self,
        ctx: &CheckContext,
        since: &CommitSha,
        test_paths: &[String],
    ) -> Result<Option<CheckOutcome>, CheckError> {
        let ctx = self.resolve(ctx);
        let run = async {
            let _slot = self.limiter.acquire().await?;
            self.jigs
                .run(JigMode::Lint, &ctx, Some(since), &BTreeMap::new())
                .await
        };
        let out = could_not_start(&ctx, ProofKind::RedTest, run.await)?;
        let output = out.output_excerpt.as_deref().unwrap_or("");
        // The jigs' own command echoes and banners name every file they were given.
        let own = output
            .lines()
            .filter(|l| !l.starts_with("+ ") && !l.ends_with("failed:"))
            .map(|l| l.replace('\\', "/"))
            .any(|l| test_paths.iter().any(|p| l.contains(p.as_str())));
        Ok((out.status == CheckStatus::Failed && own).then_some(out))
    }

    /// The registered project check `check_id`.
    pub async fn run_project_check(
        &self,
        ctx: &CheckContext,
        check_id: &str,
    ) -> Result<CheckOutcome, CheckError> {
        let resolved = self.resolve(ctx);
        let result = self
            .project_checks
            .run_check(check_id, &resolved, &self.limiter, &self.cache)
            .await;
        could_not_start(ctx, ProofKind::ProjectCheck(check_id.to_owned()), result)
    }

    /// The mechanical red-test + anti-hollow check of `spec` in `ctx.worktree_path`: runs
    /// `test_command` under one build-job slot and `ctx.sandbox` (never cached: the evidence
    /// is about this exact checkout). Returns the evidence and the run's `RedTest` outcome,
    /// whose status says whether the evidence counts (see `red_test_evidence`).
    pub async fn verify_red_test(
        &self,
        ctx: &CheckContext,
        spec: &SpecRecord,
        test_command: &[String],
    ) -> Result<(RedTestEvidence, CheckOutcome), CheckError> {
        let (evidence, outcome, _) = self.observe_red_test(ctx, spec, test_command).await?;
        Ok((evidence, outcome))
    }

    /// Repeat the original check on the spec commit. A historical event count
    /// can be replaced only by an exact reproduction with grouped diagnostics.
    pub async fn recount_unittest(
        &self,
        ctx: &CheckContext,
        spec: &SpecRecord,
        test_command: &[String],
    ) -> Result<Option<RedTestEvidence>, CheckError> {
        let Some(old) = &spec.red_test else {
            return Ok(None);
        };
        if old.failed_tests <= old.total_tests || spec.commit_sha != ctx.commit_sha {
            return Ok(None);
        }
        let (fresh, outcome, events) = self.observe_red_test(ctx, spec, test_command).await?;
        Ok((events == Some(old.failed_tests)
            && fresh.total_tests == old.total_tests
            && outcome.status == CheckStatus::Passed
            && fresh.is_valid_red_test()
            && fresh.failed_tests <= fresh.total_tests)
            .then_some(fresh))
    }

    async fn observe_red_test(
        &self,
        ctx: &CheckContext,
        spec: &SpecRecord,
        test_command: &[String],
    ) -> Result<(RedTestEvidence, CheckOutcome, Option<u32>), CheckError> {
        let resolved = self.resolve(ctx);
        let mut env = resolved.env_for(&BTreeMap::new());
        self.limiter.apply_parallelism_env(&mut env);
        let env_keys = swarm_sandbox::env_var_names(&env);
        let run = async {
            let _slot = self.limiter.acquire().await?;
            red_test_evidence(
                &resolved.worktree_path,
                spec,
                test_command,
                &env,
                &resolved.sandbox,
                resolved.timeout,
            )
            .await
        };
        let run = match run.await {
            Ok(run) => run,
            Err(err) => {
                let outcome = could_not_start(ctx, ProofKind::RedTest, Err(err))?;
                let evidence = RedTestEvidence {
                    compiled: false,
                    total_tests: 0,
                    failed_tests: 0,
                    non_hollow: true,
                    detail: outcome.summary.clone(),
                };
                return Ok((evidence, outcome, None));
            }
        };
        let outcome = ctx.outcome_with_env(
            ProofKind::RedTest,
            run.status,
            run.summary,
            run.output,
            run.duration_ms,
            env_keys,
        );
        Ok((run.evidence, outcome, run.subtest_events))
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
        let outer = ctx;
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
            let mut env = ctx.env_for(&BTreeMap::new());
            self.limiter.apply_parallelism_env(&mut env);
            run_spec_command(
                &ctx.worktree_path,
                &ctx.commit_sha,
                &ctx.code_tree_oid,
                test_command,
                expected_min_tests,
                &env,
                &ctx.sandbox,
                ctx.timeout,
            )
            .await
        };
        let result = self.cached(&ctx, key, run).await;
        could_not_start(outer, ProofKind::SpecTests, result)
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
            let mut env = ctx.env_for(&BTreeMap::new());
            self.limiter.apply_parallelism_env(&mut env);
            let mut jig_extra = BTreeMap::new();
            for key in [
                "CARGO_BUILD_JOBS",
                "NEXTEST_TEST_THREADS",
                "RUST_TEST_THREADS",
            ] {
                if !ctx.env.contains_key(key)
                    && let Some(val) = env.get(key)
                {
                    jig_extra.insert(key.to_owned(), val.clone());
                }
            }
            let jig_outcome = if self.jigs.jigs().is_empty() {
                None
            } else {
                Some(self.jigs.run(mode, &ctx, base, &jig_extra).await?)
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
        let mut key = key;
        if self.cache.requires_commit() {
            key.extra_key = format!("commit={};{}", ctx.commit_sha, key.extra_key);
        }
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

/// A check that could not start on this machine (its scratch files, sandbox, git query or
/// program failed before it ran) is an environment status like one whose process could not
/// run: the owner fixes the machine and re-runs it. Input errors (an unknown check, an empty
/// command, a bad path or config) stay errors.
fn could_not_start(
    ctx: &CheckContext,
    kind: ProofKind,
    result: Result<CheckOutcome, CheckError>,
) -> Result<CheckOutcome, CheckError> {
    let status = match &result {
        Err(CheckError::Sandbox(SandboxError::ExecutableNotFound(_))) => CheckStatus::MissingTool,
        Err(CheckError::Io(_) | CheckError::Sandbox(_) | CheckError::Git(_)) => {
            CheckStatus::EnvironmentFailure
        }
        _ => return result,
    };
    let err = result.err().map(|e| e.to_string()).unwrap_or_default();
    Ok(ctx.outcome(kind, status, format!("could not start: {err}"), None, 0))
}
