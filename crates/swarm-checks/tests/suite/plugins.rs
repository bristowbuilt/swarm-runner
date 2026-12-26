//! `ProjectCheckRegistry` triggers and the `formal`, `verify`, `benchmark`, `visual` plugins.

use std::collections::BTreeSet;
#[cfg(unix)]
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

#[cfg(unix)]
use swarm_checks::VisualQaCheck;
use swarm_checks::{
    BenchmarkCheck, BoxFuture, BuildJobLimiter, CheckCache, CheckContext, CheckContextSpec,
    CheckError, FormalCheck, FormalToolchain, ProjectCheck, ProjectCheckRegistry,
    build_check_context, trigger_matches,
};
use swarm_core::config::EffectiveConfig;
use swarm_core::gates::ProofKind;
use swarm_core::ports::{CheckOutcome, CheckStatus, ProjectCheckTrigger};
use swarm_core::rigour_contract::FormalProofSpec;
use swarm_core::types::{Rigour, SandboxPolicy};

#[cfg(not(windows))]
use crate::common::script;
#[cfg(windows)]
use crate::common::write;
use crate::common::{Repo, Res, TestResult, bump, count};

async fn run(registry: &ProjectCheckRegistry, id: &str, ctx: &CheckContext) -> Res<CheckOutcome> {
    let limiter = BuildJobLimiter::new(1)?;
    Ok(registry
        .run_check(id, ctx, &limiter, &CheckCache::new())
        .await?)
}

fn with(check: impl swarm_checks::ProjectCheck + 'static) -> ProjectCheckRegistry {
    let mut registry = ProjectCheckRegistry::with_builtins();
    registry.replace(Arc::new(check));
    registry
}

#[tokio::test]
async fn triggers_resolve_in_registration_order() -> TestResult {
    let repo = Repo::new()?;
    let base = repo.commit("base")?;
    let registry = ProjectCheckRegistry::with_builtins();
    assert_eq!(registry.ids(), ["formal", "benchmark", "verify", "visual"]);
    let mut ctx = repo.ctx(&base, &base).await?;
    assert_eq!(registry.triggered_checks(&ctx).await?.len(), 0);

    ctx.rigour = Rigour::Formal;
    ctx.opt_in_flags = ["visual", "benchmark"].map(str::to_owned).into();
    assert_eq!(
        registry.triggered_checks(&ctx).await?,
        ["formal", "benchmark", "visual"]
    );

    ctx.rigour = Rigour::Standard;
    ctx.opt_in_flags.clear();
    ctx.changed_files = vec![".swarm/bench/api/bench".to_owned()];
    assert_eq!(registry.triggered_checks(&ctx).await?, ["benchmark"]);

    repo.script(".swarm/verify/check", "exit 0")?;
    let with_pack = repo.commit("verify pack")?;
    let ctx = repo.ctx(&with_pack, &with_pack).await?;
    assert_eq!(registry.triggered_checks(&ctx).await?, ["verify"]);

    assert!(trigger_matches(
        &ProjectCheckTrigger::PathGlob("src/**".to_owned()),
        &{
            let mut c = ctx.clone();
            c.changed_files = vec!["src/a/b.rs".to_owned()];
            c
        }
    ));
    let mut dup = ProjectCheckRegistry::with_builtins();
    assert!(matches!(
        dup.register(Arc::new(BenchmarkCheck)),
        Err(CheckError::InvalidInput(_))
    ));
    assert!(matches!(
        run(&registry, "nope", &ctx).await,
        Err(e) if e.to_string().contains("unknown project check")
    ));
    Ok(())
}

const SPEC: &str = "---- MODULE Spec ----\nVARIABLE x\nInit == x = 0\nNext == x' = x\n====\n";

#[tokio::test]
async fn formal_reports_missing_tlc_missing_specs_and_tlc_results() -> TestResult {
    let repo = Repo::new()?;
    let base = repo.commit("base")?;
    let none = with(FormalCheck::with_toolchain(FormalToolchain::default()));
    let ctx = repo.ctx(&base, &base).await?;
    assert_eq!(
        run(&none, "formal", &ctx).await?.status,
        CheckStatus::Failed
    );

    repo.write(".swarm/formal/Spec.tla", SPEC)?;
    repo.write(".swarm/formal/Spec.cfg", "INIT Init\nNEXT Next\n")?;
    let spec_commit = repo.commit("spec")?;
    let ctx = repo.ctx(&base, &spec_commit).await?;
    let out = run(&none, "formal", &ctx).await?;
    assert_eq!(out.status, CheckStatus::MissingTool, "{}", out.summary);
    assert_eq!(out.kind, ProofKind::ProjectCheck("formal".to_owned()));

    for (code, want) in [(0, CheckStatus::Passed), (12, CheckStatus::Failed)] {
        #[cfg(not(windows))]
        let tlc = script(
            repo.scratch(),
            &format!("tlc{code}"),
            &format!("exit {code}"),
        )?;
        #[cfg(windows)]
        let tlc = {
            let name = format!("tlc{code}.cmd");
            write(repo.scratch(), &name, &format!("@exit /b {code}\r\n"))?;
            repo.scratch().join(name)
        };
        let toolchain = FormalToolchain {
            tlc: Some(tlc),
            ..FormalToolchain::default()
        };
        let registry = with(FormalCheck::with_toolchain(toolchain));
        let out = run(&registry, "formal", &ctx).await?;
        assert_eq!(out.status, want, "{}", out.summary);
    }
    Ok(())
}

#[tokio::test]
async fn formal_prefers_the_base_commit_custom_script() -> TestResult {
    let repo = Repo::new()?;
    repo.script(".swarm/formal/check", "exit 1")?;
    let base = repo.commit("custom formal")?;
    repo.script(".swarm/formal/check", "exit 0")?; // worktree edit is ignored
    let registry = with(FormalCheck::with_toolchain(FormalToolchain::default()));
    let out = run(&registry, "formal", &repo.ctx(&base, &base).await?).await?;
    assert_eq!(out.status, CheckStatus::Failed, "{}", out.summary);
    Ok(())
}

#[allow(
    dead_code,
    reason = "pre-implementation fallback shadowed once CheckContext::with_formal_proof exists"
)]
trait PreImplWithFormalProof {
    fn with_formal_proof(self, formal_proof: Option<FormalProofSpec>) -> Self;
}

impl PreImplWithFormalProof for CheckContext {
    fn with_formal_proof(self, _formal_proof: Option<FormalProofSpec>) -> Self {
        self
    }
}

#[allow(
    dead_code,
    reason = "pre-implementation fallback bypassed once ProjectCheck::preflight(&self, ctx) exists"
)]
trait PreImplPreflight {
    fn preflight<'a>(&'a mut self, ctx: &'a CheckContext) -> BoxFuture<'a, Result<(), CheckError>>;
}

impl<T: ProjectCheck> PreImplPreflight for T {
    fn preflight<'a>(
        &'a mut self,
        _ctx: &'a CheckContext,
    ) -> BoxFuture<'a, Result<(), CheckError>> {
        Box::pin(async { Ok(()) })
    }
}

#[allow(
    dead_code,
    reason = "pre-implementation fallback shadowed once FormalCheck::verify_formal_readiness exists"
)]
trait PreImplVerifyFormalReadiness {
    fn verify_formal_readiness<'a>(
        &'a self,
        ctx: &'a CheckContext,
    ) -> BoxFuture<'a, Result<(), CheckError>>;
}

impl PreImplVerifyFormalReadiness for FormalCheck {
    fn verify_formal_readiness<'a>(
        &'a self,
        _ctx: &'a CheckContext,
    ) -> BoxFuture<'a, Result<(), CheckError>> {
        Box::pin(async { Ok(()) })
    }
}

#[allow(
    unused_mut,
    clippy::needless_pass_by_value,
    reason = "owned mut receiver resolves ProjectCheck::preflight(&self) ahead of PreImplPreflight::preflight(&mut self)"
)]
async fn call_preflight<T: ProjectCheck>(
    mut check: T,
    ctx: &CheckContext,
) -> Result<(), CheckError> {
    check.preflight(ctx).await
}

fn formal_spec(name: &str) -> FormalProofSpec {
    FormalProofSpec::TlaPair {
        tla_path: format!(".swarm/formal/{name}.tla"),
        cfg_path: format!(".swarm/formal/{name}.cfg"),
    }
}

fn fake_tlc(repo: &Repo, name: &str, log: &std::path::Path, code: i32) -> Res<std::path::PathBuf> {
    #[cfg(not(windows))]
    {
        script(
            repo.scratch(),
            name,
            &format!("printf '%s\\n' \"$*\" >> '{}'\nexit {code}", log.display()),
        )
    }
    #[cfg(windows)]
    {
        let file = format!("{name}.cmd");
        write(
            repo.scratch(),
            &file,
            &format!("@echo %*>>\"{}\"\r\n@exit /b {code}\r\n", log.display()),
        )?;
        Ok(repo.scratch().join(file))
    }
}

async fn formal_ctx(repo: &Repo, base: &swarm_core::ids::CommitSha) -> Res<CheckContext> {
    Ok(build_check_context(CheckContextSpec {
        repo_path: repo.path.clone(),
        worktree_path: repo.path.clone(),
        base_sha: base.clone(),
        head_sha: base.clone(),
        rigour: Rigour::Formal,
        effective_config: EffectiveConfig::default(),
        opt_in_flags: BTreeSet::new(),
        sandbox: SandboxPolicy::off(repo.path.to_string_lossy()),
        timeout: Duration::from_secs(60),
    })
    .await?)
}

#[tokio::test]
async fn formal_tla_pair_target_runs_only_approved_pair_and_matches_summary() -> TestResult {
    let repo = Repo::new()?;
    repo.write(".swarm/formal/RigourFloor.tla", SPEC)?;
    repo.write(".swarm/formal/RigourFloor.cfg", "INIT Init\nNEXT Next\n")?;
    repo.write(".swarm/formal/Other.tla", SPEC)?;
    repo.write(".swarm/formal/Other.cfg", "INIT Init\nNEXT Next\n")?;
    let base = repo.commit("two formal pairs")?;

    let approved = formal_spec("RigourFloor");
    let ctx = formal_ctx(&repo, &base)
        .await?
        .with_formal_proof(Some(approved.clone()));

    let log = repo.scratch().join("tlc-target.log");
    let ok_check = FormalCheck::with_toolchain(FormalToolchain {
        tlc: Some(fake_tlc(&repo, "tlc-target", &log, 0)?),
        ..FormalToolchain::default()
    });
    // Pre-workspace readiness reads from base_sha even when worktree_path does not yet exist.
    let mut pre_ws_ctx = ctx.clone();
    pre_ws_ctx.worktree_path = repo.scratch().join("pre-workspace-absent");
    assert!(call_preflight(ok_check.clone(), &pre_ws_ctx).await.is_ok());
    assert!(ok_check.verify_formal_readiness(&pre_ws_ctx).await.is_ok());

    let passed = run(&with(ok_check), "formal", &ctx).await?;
    assert_eq!(passed.status, CheckStatus::Passed, "{}", passed.summary);
    assert_eq!(passed.kind, ProofKind::ProjectCheck("formal".to_owned()));
    assert!(
        approved.matches_summary(&passed.summary),
        "expected summary matching {approved:?}, got: {}",
        passed.summary
    );
    assert_eq!(count(&log), 1, "must run TLC only on the approved pair");
    let invoked = std::fs::read_to_string(&log)?;
    assert!(invoked.contains("RigourFloor.cfg"), "{invoked}");
    assert!(invoked.contains("RigourFloor.tla"), "{invoked}");
    assert!(!invoked.contains("Other.tla"), "{invoked}");

    let fail_log = repo.scratch().join("tlc-target-fail.log");
    let fail_reg = with(FormalCheck::with_toolchain(FormalToolchain {
        tlc: Some(fake_tlc(&repo, "tlc-target-fail", &fail_log, 12)?),
        ..FormalToolchain::default()
    }));
    let failed = run(&fail_reg, "formal", &ctx).await?;
    assert_eq!(failed.status, CheckStatus::Failed, "{}", failed.summary);
    assert!(!approved.matches_summary(&failed.summary));
    Ok(())
}

#[tokio::test]
async fn formal_run_and_preflight_fail_closed_when_approved_target_pair_is_missing() -> TestResult {
    let repo = Repo::new()?;
    repo.write(".swarm/formal/Unrelated.tla", SPEC)?;
    repo.write(".swarm/formal/Unrelated.cfg", "INIT Init\nNEXT Next\n")?;
    let base = repo.commit("only unrelated green model")?;

    let approved = formal_spec("RigourFloor");
    let ctx = formal_ctx(&repo, &base)
        .await?
        .with_formal_proof(Some(approved.clone()));
    let log = repo.scratch().join("tlc-unrelated-missing.log");
    let formal = FormalCheck::with_toolchain(FormalToolchain {
        tlc: Some(fake_tlc(&repo, "tlc-unrelated-missing", &log, 0)?),
        ..FormalToolchain::default()
    });

    let out = run(&with(formal.clone()), "formal", &ctx).await?;
    assert_eq!(out.status, CheckStatus::Failed, "{}", out.summary);
    assert_eq!(count(&log), 0, "must not execute unrelated model");
    assert!(!approved.matches_summary(&out.summary));
    assert!(
        call_preflight(formal.clone(), &ctx).await.is_err(),
        "FormalCheck::preflight must fail closed when approved target is missing"
    );
    assert!(
        formal.verify_formal_readiness(&ctx).await.is_err(),
        "FormalCheck::verify_formal_readiness must fail closed when approved target is missing"
    );
    assert!(
        call_preflight(BenchmarkCheck, &ctx).await.is_ok(),
        "ProjectCheck::preflight default must be a no-op"
    );

    // Target .tla without its matching .cfg must still fail closed alongside unrelated green pair.
    repo.write(".swarm/formal/RigourFloor.tla", SPEC)?;
    let partial = repo.commit("target missing cfg")?;
    let ctx_partial = formal_ctx(&repo, &partial)
        .await?
        .with_formal_proof(Some(approved));
    let out_partial = run(&with(formal.clone()), "formal", &ctx_partial).await?;
    assert_eq!(
        out_partial.status,
        CheckStatus::Failed,
        "{}",
        out_partial.summary
    );
    assert_eq!(count(&log), 0);
    assert!(call_preflight(formal.clone(), &ctx_partial).await.is_err());
    assert!(formal.verify_formal_readiness(&ctx_partial).await.is_err());
    Ok(())
}

#[tokio::test]
async fn formal_base_script_vs_tla_pair_override_and_missing_tlc() -> TestResult {
    let repo = Repo::new()?;
    let script_hits = repo.scratch().join("formal-base-script.count");
    repo.script(
        ".swarm/formal/check",
        &format!("{}\nexit 0", bump(&script_hits)),
    )?;
    repo.write(".swarm/formal/RigourFloor.tla", SPEC)?;
    repo.write(".swarm/formal/RigourFloor.cfg", "INIT Init\nNEXT Next\n")?;
    let base = repo.commit("base script and tla pair")?;
    // Untrusted worktree script edit must remain ignored.
    repo.script(".swarm/formal/check", "exit 1")?;

    let base_spec = FormalProofSpec::BaseScript {
        script_path: ".swarm/formal/check".to_owned(),
    };
    let tla_spec = formal_spec("RigourFloor");
    let no_tlc = FormalCheck::with_toolchain(FormalToolchain::default());
    let no_tlc_reg = with(no_tlc.clone());

    // 1. formal_proof == None prefers base `.swarm/formal/check` without requiring TLC.
    let ctx_none = formal_ctx(&repo, &base).await?;
    let out_none = run(&no_tlc_reg, "formal", &ctx_none).await?;
    assert_eq!(out_none.status, CheckStatus::Passed, "{}", out_none.summary);
    assert_eq!(count(&script_hits), 1);
    assert!(
        base_spec.matches_summary(&out_none.summary),
        "{}",
        out_none.summary
    );
    assert!(call_preflight(no_tlc.clone(), &ctx_none).await.is_ok());
    assert!(no_tlc.verify_formal_readiness(&ctx_none).await.is_ok());

    // 2. FormalProofSpec::BaseScript runs base `.swarm/formal/check` without requiring TLC.
    let ctx_script = ctx_none.clone().with_formal_proof(Some(base_spec.clone()));
    let out_script = run(&no_tlc_reg, "formal", &ctx_script).await?;
    assert_eq!(
        out_script.status,
        CheckStatus::Passed,
        "{}",
        out_script.summary
    );
    assert_eq!(count(&script_hits), 2);
    assert!(
        base_spec.matches_summary(&out_script.summary),
        "{}",
        out_script.summary
    );
    assert!(call_preflight(no_tlc.clone(), &ctx_script).await.is_ok());

    // 3. FormalProofSpec::TlaPair bypasses base `.swarm/formal/check` and fails with MissingTool
    // when TLC is unavailable.
    let ctx_tla = ctx_none.with_formal_proof(Some(tla_spec.clone()));
    let out_missing_tlc = run(&no_tlc_reg, "formal", &ctx_tla).await?;
    assert_eq!(
        out_missing_tlc.status,
        CheckStatus::MissingTool,
        "{}",
        out_missing_tlc.summary
    );
    assert_eq!(count(&script_hits), 2, "TlaPair must not run base script");
    assert!(call_preflight(no_tlc.clone(), &ctx_tla).await.is_err());
    assert!(no_tlc.verify_formal_readiness(&ctx_tla).await.is_err());

    // 4. With TLC available, FormalProofSpec::TlaPair runs TLC instead of base script.
    let tlc_log = repo.scratch().join("tlc-override.log");
    let with_tlc = FormalCheck::with_toolchain(FormalToolchain {
        tlc: Some(fake_tlc(&repo, "tlc-override", &tlc_log, 0)?),
        ..FormalToolchain::default()
    });
    let out_tla = run(&with(with_tlc.clone()), "formal", &ctx_tla).await?;
    assert_eq!(out_tla.status, CheckStatus::Passed, "{}", out_tla.summary);
    assert_eq!(count(&script_hits), 2, "TlaPair must bypass base script");
    assert_eq!(count(&tlc_log), 1);
    assert!(
        tla_spec.matches_summary(&out_tla.summary),
        "{}",
        out_tla.summary
    );
    assert!(call_preflight(with_tlc.clone(), &ctx_tla).await.is_ok());

    // 5. FormalProofSpec::BaseScript fails closed when `.swarm/formal/check` is absent on base.
    let no_script_repo = Repo::new()?;
    let empty_base = no_script_repo.commit("no base script")?;
    no_script_repo.script(".swarm/formal/check", "exit 0")?;
    let ctx_absent = formal_ctx(&no_script_repo, &empty_base)
        .await?
        .with_formal_proof(Some(base_spec));
    let out_absent = run(&no_tlc_reg, "formal", &ctx_absent).await?;
    assert!(
        matches!(
            out_absent.status,
            CheckStatus::MissingTool | CheckStatus::Failed
        ),
        "absent base script must fail closed, got: {} ({:?})",
        out_absent.summary,
        out_absent.status
    );
    assert!(call_preflight(no_tlc.clone(), &ctx_absent).await.is_err());
    assert!(no_tlc.verify_formal_readiness(&ctx_absent).await.is_err());
    Ok(())
}

#[tokio::test]
async fn check_context_spec_unchanged_and_formal_cache_isolates_targets() -> TestResult {
    let repo = Repo::new()?;
    repo.write(".swarm/formal/ModelA.tla", SPEC)?;
    repo.write(".swarm/formal/ModelA.cfg", "INIT Init\nNEXT Next\n")?;
    repo.write(".swarm/formal/ModelB.tla", SPEC)?;
    repo.write(".swarm/formal/ModelB.cfg", "INIT Init\nNEXT Next\n")?;
    let base = repo.commit("two models on same commit")?;

    // Exact 9-field CheckContextSpec literal guards unowned launch.rs compatibility.
    let base_ctx = build_check_context(CheckContextSpec {
        repo_path: repo.path.clone(),
        worktree_path: repo.path.clone(),
        base_sha: base.clone(),
        head_sha: base,
        rigour: Rigour::Formal,
        effective_config: EffectiveConfig::default(),
        opt_in_flags: BTreeSet::new(),
        sandbox: SandboxPolicy::off(repo.path.to_string_lossy()),
        timeout: Duration::from_secs(60),
    })
    .await?;

    let spec_a = formal_spec("ModelA");
    let spec_b = formal_spec("ModelB");
    let spec_missing = formal_spec("ModelC");
    let ctx_a = base_ctx.clone().with_formal_proof(Some(spec_a.clone()));
    let ctx_b = base_ctx.clone().with_formal_proof(Some(spec_b.clone()));
    let ctx_missing = base_ctx.clone().with_formal_proof(Some(spec_missing));
    assert_eq!(ctx_a.base_sha, ctx_b.base_sha);
    assert_eq!(ctx_a.commit_sha, ctx_b.commit_sha);
    assert_eq!(ctx_a.code_tree_oid, ctx_b.code_tree_oid);

    let log = repo.scratch().join("tlc-cache-targets.log");
    let registry = with(FormalCheck::with_toolchain(FormalToolchain {
        tlc: Some(fake_tlc(&repo, "tlc-cache-targets", &log, 0)?),
        ..FormalToolchain::default()
    }));
    let limiter = BuildJobLimiter::new(1)?;
    let cache = CheckCache::new();

    let first = registry
        .run_check("formal", &ctx_a, &limiter, &cache)
        .await?;
    let hit = registry
        .run_check("formal", &ctx_a, &limiter, &cache)
        .await?;
    assert_eq!(first.status, CheckStatus::Passed, "{}", first.summary);
    assert_eq!(hit.status, CheckStatus::Passed, "{}", hit.summary);
    assert!(spec_a.matches_summary(&first.summary), "{}", first.summary);
    assert_eq!(count(&log), 1, "repeat run of ModelA must hit cache");
    assert_eq!(cache.len(), 1);

    // Same base_sha, commit_sha, and code_tree_oid with a different FormalProofSpec must not hit
    // ModelA's cached pass.
    let second = registry
        .run_check("formal", &ctx_b, &limiter, &cache)
        .await?;
    assert_eq!(second.status, CheckStatus::Passed, "{}", second.summary);
    assert!(
        spec_b.matches_summary(&second.summary),
        "{}",
        second.summary
    );
    assert!(!spec_a.matches_summary(&second.summary));
    assert_eq!(
        count(&log),
        2,
        "ModelB must re-run TLC instead of hitting ModelA cache"
    );
    assert_eq!(cache.len(), 2);

    // Missing target on the same commit must fail closed and never inherit ModelA/ModelB cache.
    let missing = registry
        .run_check("formal", &ctx_missing, &limiter, &cache)
        .await?;
    assert_eq!(missing.status, CheckStatus::Failed, "{}", missing.summary);
    assert_eq!(count(&log), 2);
    assert_eq!(cache.len(), 2);

    // Unspecified target (`formal_proof: None`) has its own cache key distinct from targeted runs.
    let untargeted = registry
        .run_check("formal", &base_ctx, &limiter, &cache)
        .await?;
    assert_eq!(
        untargeted.status,
        CheckStatus::Passed,
        "{}",
        untargeted.summary
    );
    assert_eq!(
        count(&log),
        4,
        "untargeted run checks both ModelA and ModelB"
    );
    assert_eq!(cache.len(), 3);
    Ok(())
}

#[tokio::test]
async fn verify_runs_base_commit_packs_only() -> TestResult {
    let repo = Repo::new()?;
    let base = repo.commit("base")?;
    let registry = ProjectCheckRegistry::with_builtins();
    let out = run(&registry, "verify", &repo.ctx(&base, &base).await?).await?;
    assert_eq!(out.status, CheckStatus::MissingTool, "{}", out.summary);

    repo.script(".swarm/verify/a.sh", "exit 0")?;
    repo.script(".swarm/verify/b.sh", "echo broken; exit 1")?;
    let shs = repo.commit("sh packs")?;
    let out = run(&registry, "verify", &repo.ctx(&shs, &shs).await?).await?;
    assert_eq!(out.status, CheckStatus::Failed, "{}", out.summary);
    assert!(
        out.summary.contains(".swarm/verify/b.sh"),
        "{}",
        out.summary
    );

    repo.script(".swarm/verify/check", "exit 0")?;
    let pack = repo.commit("check pack")?;
    repo.script(".swarm/verify/check", "exit 1")?; // worktree edit is ignored
    let out = run(&registry, "verify", &repo.ctx(&pack, &pack).await?).await?;
    assert_eq!(out.status, CheckStatus::Passed, "{}", out.summary);
    Ok(())
}

#[tokio::test]
async fn benchmark_needs_a_base_commit_script() -> TestResult {
    let repo = Repo::new()?;
    let base = repo.commit("base")?;
    // A bench script added during the run (not on base) is never executed.
    repo.script(".swarm/bench/check", "exit 0")?;
    let added = repo.commit("bench added in run")?;
    let registry = ProjectCheckRegistry::with_builtins();
    let out = run(&registry, "benchmark", &repo.ctx(&base, &added).await?).await?;
    assert_eq!(out.status, CheckStatus::MissingTool, "{}", out.summary);

    repo.script(".swarm/bench/check", "echo regression; exit 1")?;
    let bench_base = repo.commit("bench on base")?;
    let out = run(
        &registry,
        "benchmark",
        &repo.ctx(&bench_base, &bench_base).await?,
    )
    .await?;
    assert_eq!(out.status, CheckStatus::Failed, "{}", out.summary);
    assert!(out.output_excerpt.is_some_and(|o| o.contains("regression")));
    Ok(())
}

/// A fake `node` that writes `result` to the runner config's `result_path`.
#[cfg(unix)]
fn fake_node(repo: &Repo, name: &str, result: &str) -> Res<PathBuf> {
    let body = format!(
        "out=$(sed -n 's/.*\"result_path\":\"\\([^\"]*\\)\".*/\\1/p' \"$2\")\nprintf '%s' '{result}' > \"$out\""
    );
    script(repo.scratch(), name, &body)
}

#[cfg(unix)]
#[tokio::test]
async fn visual_maps_missing_node_playwright_and_results() -> TestResult {
    let repo = Repo::new()?;
    repo.write(
        ".swarm/visual/config.json",
        r#"{"url": "http://127.0.0.1:9/"}"#,
    )?;
    let base = repo.commit("visual config")?;
    let ctx = repo.ctx(&base, &base).await?;

    let absent = with(VisualQaCheck::with_node(repo.scratch().join("no-node")));
    assert_eq!(
        run(&absent, "visual", &ctx).await?.status,
        CheckStatus::MissingTool
    );

    let no_pw = script(
        repo.scratch(),
        "node-no-pw",
        "echo 'SWARM_VISUAL_QA_MISSING_TOOL: Playwright is not installed.' >&2; exit 2",
    )?;
    let out = run(&with(VisualQaCheck::with_node(no_pw)), "visual", &ctx).await?;
    assert_eq!(out.status, CheckStatus::MissingTool, "{}", out.summary);
    assert!(out.summary.contains("Playwright"), "{}", out.summary);

    let clean = r#"[{"name":"desktop","console_errors":[],"horizontal_overflow_px":0}]"#;
    let node = fake_node(&repo, "node-clean", clean)?;
    let out = run(&with(VisualQaCheck::with_node(node)), "visual", &ctx).await?;
    assert_eq!(out.status, CheckStatus::Passed, "{}", out.summary);

    let dirty = r#"[{"name":"mobile","console_errors":["boom"],"horizontal_overflow_px":0}]"#;
    let node = fake_node(&repo, "node-dirty", dirty)?;
    let out = run(&with(VisualQaCheck::with_node(node)), "visual", &ctx).await?;
    assert_eq!(out.status, CheckStatus::Failed, "{}", out.summary);
    assert!(
        out.summary.contains("mobile: 1 console_errors"),
        "{}",
        out.summary
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn formal_visual_and_sccache_honor_declared_env_path() -> TestResult {
    let repo = Repo::new()?;
    repo.write(".swarm/formal/Spec.tla", SPEC)?;
    repo.write(".swarm/formal/Spec.cfg", "INIT Init\nNEXT Next\n")?;
    repo.write(
        ".swarm/visual/config.json",
        r#"{"url": "http://127.0.0.1:9/"}"#,
    )?;
    let base = repo.commit("formal+visual")?;

    let tools = tempfile::tempdir()?;
    let tools_dir = tools.path().to_string_lossy().into_owned();
    script(tools.path(), "tlc", "exit 0")?;
    script(
        tools.path(),
        "node",
        r#"out=$(sed -n 's/.*"result_path":"\([^"]*\)".*/\1/p' "$2")
printf '%s' '[{"name":"desktop","console_errors":[],"horizontal_overflow_px":0}]' > "$out"
exit 0"#,
    )?;
    script(tools.path(), "sccache", "exit 0")?;

    let mut ctx = repo.ctx(&base, &base).await?;
    ctx.effective_config.env.path = vec![tools_dir.clone()];
    ctx.env =
        swarm_checks::build_check_env(&ctx.effective_config, &std::collections::BTreeMap::new());
    if std::env::var_os("RUSTC_WRAPPER").is_none_or(|v| v.is_empty()) {
        assert_eq!(
            ctx.env.get("RUSTC_WRAPPER").map(String::as_str),
            Some(tools.path().join("sccache").to_string_lossy().as_ref())
        );
    }

    let registry = ProjectCheckRegistry::with_builtins();
    let formal = run(&registry, "formal", &ctx).await?;
    assert_eq!(formal.status, CheckStatus::Passed, "{}", formal.summary);
    let visual = run(&registry, "visual", &ctx).await?;
    assert_eq!(visual.status, CheckStatus::Passed, "{}", visual.summary);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn build_check_env_for_sandbox_strips_unreachable_sccache_when_enforced() -> TestResult {
    use std::collections::BTreeMap;
    use std::net::TcpListener;
    use swarm_checks::definition::build_check_env_for_sandbox;
    use swarm_core::types::SandboxMode;

    let repo = Repo::new()?;
    let base = repo.commit("sccache-guard")?;
    let tools = tempfile::tempdir()?;
    let tools_dir = tools.path().to_string_lossy().into_owned();
    script(tools.path(), "sccache", "exit 0")?;

    let listener = TcpListener::bind("127.0.0.1:0")?;
    let dead_port = listener.local_addr()?.port().to_string();
    drop(listener);

    let mut ctx = repo.ctx(&base, &base).await?;
    ctx.effective_config.env.path = vec![tools_dir];
    let mut extra = BTreeMap::new();
    extra.insert("SCCACHE_SERVER_PORT".to_owned(), dead_port);

    let enforced =
        build_check_env_for_sandbox(&ctx.effective_config, &extra, SandboxMode::Enforced);
    assert!(
        !enforced.contains_key("RUSTC_WRAPPER"),
        "expected RUSTC_WRAPPER stripped under Enforced when daemon is unreachable"
    );

    let off = build_check_env_for_sandbox(&ctx.effective_config, &extra, SandboxMode::Off);
    if std::env::var_os("RUSTC_WRAPPER").is_none_or(|v| v.is_empty()) {
        assert_eq!(
            off.get("RUSTC_WRAPPER").map(String::as_str),
            Some(tools.path().join("sccache").to_string_lossy().as_ref())
        );
    }
    Ok(())
}
