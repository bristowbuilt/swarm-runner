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
    let global = repo.scratch().join("config.toml");
    std::fs::write(
        &global,
        "[budget]\nmax_concurrent_build_jobs = 2\n[sandbox]\nmode = \"off\"\n",
    )?;
    let layer = load_global_config_layer(Some(&global))?;
    assert_eq!(layer.budget.max_concurrent_build_jobs, Some(2));
    let cfg = load_effective_config_at_base(Some(&global), &repo.path, &base).await?;
    assert_eq!(cfg.budget.max_concurrent_build_jobs, 2);
    assert_eq!(cfg.sandbox_mode, swarm_core::types::SandboxMode::Off);
    assert_eq!(cfg.rigour, Rigour::Standard);
    assert_eq!(load_rules_at_base(&repo.path, &base).await?.len(), 0);
    Ok(())
}
