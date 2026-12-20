//! `ProjectCheckRegistry` triggers and the `formal`, `verify`, `benchmark`, `visual` plugins.

#[cfg(unix)]
use std::path::PathBuf;
use std::sync::Arc;

#[cfg(unix)]
use swarm_checks::VisualQaCheck;
use swarm_checks::{
    BenchmarkCheck, BuildJobLimiter, CheckCache, CheckContext, CheckError, FormalCheck,
    FormalToolchain, ProjectCheckRegistry, trigger_matches,
};
use swarm_core::gates::ProofKind;
use swarm_core::ports::{CheckOutcome, CheckStatus, ProjectCheckTrigger};
use swarm_core::types::Rigour;

#[cfg(unix)]
use crate::common::script;
#[cfg(windows)]
use crate::common::write;
use crate::common::{Repo, Res, TestResult};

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
