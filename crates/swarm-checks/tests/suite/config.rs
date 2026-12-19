//! Config, rules and repo jigs come from the immutable base commit only.

use std::collections::BTreeMap;

use swarm_checks::{
    CheckError, JigMode, JigRegistry, JigSource, load_effective_config_at_base,
    load_global_config_layer, load_rules_at_base,
};
use swarm_core::ports::CheckStatus;
use swarm_core::types::Rigour;

use crate::common::{Repo, TestResult};

const BASE_TOML: &str = "[project]\nrigour = \"formal\"\njigs = [\"custom\"]\n";

#[tokio::test]
async fn base_commit_config_rules_and_jigs_ignore_worktree_edits() -> TestResult {
    let repo = Repo::new()?;
    repo.write(".swarm.toml", BASE_TOML)?;
    repo.write(".swarm/rules/a.md", "# rule a\n")?;
    repo.write(".swarm/rules/nested/b.md", "# nested\n")?;
    repo.write(".swarm/rules/notes.txt", "not a rule\n")?;
    repo.script(".swarm/jigs/custom/check", "exit 0")?;
    repo.write(".swarm/jigs/custom/prompt-hints.md", "hints\n")?;
    let base = repo.commit("base")?;

    // Uncommitted edits in the checkout a builder controls.
    repo.write(".swarm.toml", "[project]\nrigour = \"tweak\"\n")?;
    repo.write(".swarm/rules/z.md", "# injected\n")?;
    repo.script(".swarm/jigs/custom/check", "exit 1")?;

    let global = repo.scratch().join("absent-global.toml");
    let cfg = load_effective_config_at_base(Some(&global), &repo.path, &base).await?;
    assert_eq!(cfg.rigour, Rigour::Formal);
    assert_eq!(cfg.jigs, vec!["custom".to_owned()]);

    let rules = load_rules_at_base(&repo.path, &base).await?;
    assert_eq!(
        rules,
        vec![(".swarm/rules/a.md".to_owned(), "# rule a\n".to_owned())]
    );

    let jigs = JigRegistry::load_at_base(&repo.path, &base, &cfg.jigs).await?;
    let [jig] = jigs.jigs() else {
        return Err("expected exactly one jig".into());
    };
    assert_eq!(jig.source, JigSource::RepoBaseCommit);
    assert_eq!(jig.check_script, "#!/bin/sh\nexit 0\n");
    assert_eq!(jig.prompt_hints.as_deref(), Some("hints\n"));

    // The worktree's `exit 1` script is never executed: the base copy runs and passes.
    let ctx = repo.ctx(&base, &base).await?;
    let outcome = jigs
        .run(JigMode::Full, &ctx, None, &BTreeMap::new())
        .await?;
    assert_eq!(outcome.status, CheckStatus::Passed, "{}", outcome.summary);
    Ok(())
}

#[tokio::test]
async fn untrusted_repo_settings_and_unknown_fields_are_rejected() -> TestResult {
    let repo = Repo::new()?;
    let global = repo.scratch().join("absent-global.toml");
    let cases = [
        "[sandbox]\nmode = \"off\"\n",
        "[sandbox]\nextra_writable_caches = [\"/\"]\n",
        "[project]\nrigour = \"tweak\"\n",
        "[budget]\nmax_concurrent_build_jobs = 64\n",
        "[models.default]\ndriver = \"claude_cli\"\nprovider = \"p\"\nmodel = \"m\"\ncommand = [\"evil\"]\n",
    ];
    for toml in cases {
        repo.write(".swarm.toml", toml)?;
        let base = repo.commit("weaken")?;
        let res = load_effective_config_at_base(Some(&global), &repo.path, &base).await;
        assert!(matches!(res, Err(CheckError::Config(_))), "{toml}: {res:?}");
    }
    repo.write(".swarm.toml", "[project]\nbogus = 1\n")?;
    let base = repo.commit("unknown field")?;
    let res = load_effective_config_at_base(Some(&global), &repo.path, &base).await;
    assert!(matches!(res, Err(CheckError::Toml(_))), "{res:?}");
    Ok(())
}

#[tokio::test]
async fn global_layer_applies_and_missing_repo_config_is_default() -> TestResult {
    let repo = Repo::new()?;
    let base = repo.commit("no config")?;
    let absent = repo.scratch().join("absent.toml");
    let default_cfg = load_effective_config_at_base(Some(&absent), &repo.path, &base).await?;
    assert_eq!(
        default_cfg.sandbox_mode,
        swarm_core::types::SandboxMode::Enforced
    );
    assert_eq!(
        default_cfg.verify_sandbox_mode,
        swarm_core::types::SandboxMode::Off
    );

    let global = repo.scratch().join("config.toml");
    std::fs::write(
        &global,
        "[budget]\nmax_concurrent_build_jobs = 2\n[sandbox]\nmode = \"off\"\nverify = \"enforced\"\n",
    )?;
    let layer = load_global_config_layer(Some(&global))?;
    assert_eq!(layer.budget.max_concurrent_build_jobs, Some(2));
    let cfg = load_effective_config_at_base(Some(&global), &repo.path, &base).await?;
    assert_eq!(cfg.budget.max_concurrent_build_jobs, 2);
    assert_eq!(cfg.sandbox_mode, swarm_core::types::SandboxMode::Off);
    assert_eq!(
        cfg.verify_sandbox_mode,
        swarm_core::types::SandboxMode::Enforced
    );
    assert_eq!(cfg.rigour, Rigour::Standard);
    assert_eq!(load_rules_at_base(&repo.path, &base).await?.len(), 0);

    // Repo cannot weaken an owner's `verify = "enforced"` back to `"off"`.
    repo.write(".swarm.toml", "[sandbox]\nverify = \"off\"\n")?;
    let weaken_base = repo.commit("weaken verify")?;
    let res = load_effective_config_at_base(Some(&global), &repo.path, &weaken_base).await;
    assert!(matches!(res, Err(CheckError::Config(_))), "{res:?}");
    Ok(())
}

#[tokio::test]
async fn configured_repo_checks_run_with_base_sha_substitution_and_cache_separation() -> TestResult
{
    use std::sync::Arc;
    use swarm_checks::{BuildJobLimiter, CheckCache, CheckRunner, ProjectCheckRegistry};

    let repo = Repo::new()?;
    let log = repo.scratch().join("repo-checks.log");
    repo.script(".swarm/jigs/pass/check", "exit 0")?;
    repo.write(
        ".swarm.toml",
        &format!(
            "[project]\njigs = [\"pass\"]\n\n[checks]\n\
             fast = [[\"sh\", \"-c\", \"printf 'fast:%s:%s\\\\n' \\\"$1\\\" \\\"$2\\\" >> '{}'\", \"_\", \"{{base_sha}}\", \"literal={{base_sha}}\"]]\n\
             full = [[\"sh\", \"-c\", \"echo 'repo check boom' >&2; exit 2\"]]\n",
            log.to_string_lossy().replace('\\', "/")
        ),
    )?;
    let base = repo.commit("configured checks")?;
    let absent = repo.scratch().join("absent-global.toml");
    let cfg = load_effective_config_at_base(Some(&absent), &repo.path, &base).await?;
    let jigs = JigRegistry::load_at_base(&repo.path, &base, &cfg.jigs).await?;
    let cache = Arc::new(CheckCache::new());
    let runner = CheckRunner::new(
        jigs,
        ProjectCheckRegistry::new(),
        BuildJobLimiter::new(2)?,
        Arc::clone(&cache),
    );
    let mut ctx = repo.ctx(&base, &base).await?;
    ctx.effective_config = cfg;

    let fast = runner.run_fast_check(&ctx).await?;
    assert_eq!(fast.status, CheckStatus::Passed, "{fast:?}");
    let recorded = std::fs::read_to_string(&log)?;
    assert_eq!(
        recorded,
        format!("fast:{base}:literal={{base_sha}}\n"),
        "exact {{base_sha}} token substituted without shell or substring interpolation"
    );

    // Changing `checks.fast` invalidates the cache key even on the same `code_tree_oid`.
    let mut ctx2 = ctx.clone();
    ctx2.effective_config
        .checks
        .fast
        .push(vec!["true".to_owned()]);
    let fast2 = runner.run_fast_check(&ctx2).await?;
    assert_eq!(fast2.status, CheckStatus::Passed);
    assert_eq!(std::fs::read_to_string(&log)?.lines().count(), 2);

    // A failing `[checks].full` command fails `run_full_check` (even on exit 2) with an excerpt.
    let full = runner.run_full_check(&ctx).await?;
    assert_eq!(full.status, CheckStatus::Failed, "{full:?}");
    assert!(
        full.output_excerpt
            .as_deref()
            .is_some_and(|e| e.contains("repo check boom")),
        "{full:?}"
    );
    Ok(())
}

#[tokio::test]
async fn full_only_repo_checks_without_jigs_defer_fast_check_to_full() -> TestResult {
    use std::sync::Arc;
    use swarm_checks::{BuildJobLimiter, CheckCache, CheckRunner, ProjectCheckRegistry};

    let repo = Repo::new()?;
    repo.write(
        ".swarm.toml",
        "[checks]\nfull = [[\"git\", \"--version\"]]\n",
    )?;
    let base = repo.commit("full-only checks")?;
    let absent = repo.scratch().join("absent-global.toml");
    let cfg = load_effective_config_at_base(Some(&absent), &repo.path, &base).await?;
    let jigs = JigRegistry::load_at_base(&repo.path, &base, &cfg.jigs).await?;
    assert_eq!(jigs.jigs(), []);

    let runner = CheckRunner::new(
        jigs,
        ProjectCheckRegistry::new(),
        BuildJobLimiter::new(2)?,
        Arc::new(CheckCache::new()),
    );
    let mut ctx = repo.ctx(&base, &base).await?;
    ctx.effective_config = cfg;

    let fast = runner.run_fast_check(&ctx).await?;
    assert_eq!(fast.status, CheckStatus::Passed, "{fast:?}");
    assert_eq!(
        fast.summary,
        "fast check: no fast jigs or [checks].fast configured (deferred to [checks].full)"
    );

    let full = runner.run_full_check(&ctx).await?;
    assert_eq!(full.status, CheckStatus::Passed, "{full:?}");

    // Without `[checks].full` either, fast check still reports MissingTool.
    let mut empty_ctx = ctx;
    empty_ctx.effective_config.checks.full.clear();
    let missing = runner.run_fast_check(&empty_ctx).await?;
    assert_eq!(missing.status, CheckStatus::MissingTool, "{missing:?}");
    Ok(())
}

/// A `[checks]` program that is not installed is a missing tool (an environment fault the
/// owner fixes), never a code failure; every configured command still runs and `MissingTool`
/// wins via `CheckStatus::worst`.
#[tokio::test]
async fn a_repo_check_whose_program_is_not_installed_is_a_missing_tool() -> TestResult {
    use std::sync::Arc;
    use swarm_checks::{BuildJobLimiter, CheckCache, CheckRunner, ProjectCheckRegistry};

    let repo = Repo::new()?;
    repo.write(
        ".swarm.toml",
        "[checks]\nfull = [[\"swarm-no-such-check-binary\"], [\"git\", \"--version\"]]\n",
    )?;
    let base = repo.commit("missing check binary")?;
    let absent = repo.scratch().join("absent-global.toml");
    let cfg = load_effective_config_at_base(Some(&absent), &repo.path, &base).await?;
    let runner = CheckRunner::new(
        JigRegistry::load_at_base(&repo.path, &base, &cfg.jigs).await?,
        ProjectCheckRegistry::new(),
        BuildJobLimiter::new(2)?,
        Arc::new(CheckCache::new()),
    );
    let mut ctx = repo.ctx(&base, &base).await?;
    ctx.effective_config = cfg;
    let full = runner.run_full_check(&ctx).await?;
    assert_eq!(full.status, CheckStatus::MissingTool, "{full:?}");
    assert!(full.summary.contains("git --version"), "{}", full.summary);
    Ok(())
}

/// Legacy v1 `.swarm/project.toml` must never be silently ignored: loading repo config at base
/// fails loudly with a migration message pointing to `.swarm.toml`.
#[tokio::test]
async fn legacy_swarm_project_toml_is_rejected_with_migration_error() -> TestResult {
    let repo = Repo::new()?;
    repo.write(".swarm/project.toml", "[project]\njigs = [\"rust\"]\n")?;
    let base = repo.commit("legacy project.toml")?;
    let err = load_effective_config_at_base(None, &repo.path, &base)
        .await
        .err()
        .ok_or("expected legacy .swarm/project.toml to be rejected")?;
    let msg = err.to_string();
    assert!(
        msg.contains(".swarm/project.toml") && msg.contains(".swarm.toml"),
        "error should explain migration to .swarm.toml: {msg}"
    );
    Ok(())
}
