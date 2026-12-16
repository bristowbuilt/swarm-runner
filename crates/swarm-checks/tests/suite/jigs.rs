//! Built-in jig embedding, marker detection, and exit-code / timeout mapping.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use swarm_checks::jigs::detect_jigs;
use swarm_checks::{CheckError, JigMode, JigRegistry, JigSource, VISUAL_QA_SCRIPT};
use swarm_core::gates::ProofKind;
use swarm_core::ports::CheckStatus;

use crate::common::{Repo, TestResult};

#[test]
fn all_builtin_jigs_and_visual_runner_are_embedded() -> TestResult {
    let ids = JigRegistry::builtin_ids();
    assert_eq!(
        ids,
        [
            "rust",
            "typescript",
            "python",
            "swift",
            "openapi",
            "sql-migrations"
        ]
    );
    for id in ids {
        let jig = JigRegistry::builtin(id).ok_or("missing builtin")?;
        assert_eq!(jig.source, JigSource::BuiltIn);
        assert!(jig.check_script.starts_with("#!/bin/sh"), "{id}");
        assert!(
            jig.prompt_hints.is_some_and(|h| !h.trim().is_empty()),
            "{id}"
        );
    }
    assert!(JigRegistry::builtin("cobol").is_none());
    assert!(VISUAL_QA_SCRIPT.contains("SWARM_VISUAL_QA_MISSING_TOOL:"));
    Ok(())
}

#[test]
fn markers_select_jigs() {
    let files: Vec<String> = [
        "Cargo.toml",
        "web/package.json",
        "pyproject.toml",
        "App.xcodeproj/project.pbxproj",
        "openapi.yaml",
        "migrations/001_init.sql",
    ]
    .map(str::to_owned)
    .to_vec();
    assert_eq!(
        detect_jigs(&files),
        ["rust", "python", "swift", "openapi", "sql-migrations"]
    );
    assert_eq!(detect_jigs(&["README.md".to_owned()]).len(), 0);
    // A bare `.py` tree (no packaging marker) is still Python.
    let bare = ["README.md", "src/buggy_counter.py"].map(str::to_owned);
    assert_eq!(detect_jigs(&bare), ["python"]);
    // Python helper scripts in a Rust repo do not add the Python jig.
    let rust = ["Cargo.toml", "scripts/check_v2_limits.py"].map(str::to_owned);
    assert_eq!(detect_jigs(&rust), ["rust"]);
}

#[tokio::test]
async fn auto_detects_rust_from_base_cargo_toml() -> TestResult {
    let repo = Repo::new()?;
    repo.write("Cargo.toml", "[package]\nname = \"x\"\n")?;
    let base = repo.commit("rust project")?;
    // An uncommitted marker in the worktree is not seen.
    repo.write("package.json", "{}\n")?;
    let jigs = JigRegistry::load_at_base(&repo.path, &base, &[]).await?;
    let ids: Vec<&str> = jigs.jigs().iter().map(|j| j.id.as_str()).collect();
    assert_eq!(ids, ["rust"]);
    assert_eq!(
        jigs.jigs().first().map(|j| j.source),
        Some(JigSource::BuiltIn)
    );
    Ok(())
}

#[tokio::test]
async fn unknown_or_invalid_configured_jigs_are_errors() -> TestResult {
    let repo = Repo::new()?;
    let base = repo.commit("empty")?;
    for bad in ["nope", "../x", "UPPER"] {
        let res = JigRegistry::load_at_base(&repo.path, &base, &[bad.to_owned()]).await;
        assert!(
            matches!(res, Err(CheckError::InvalidInput(_))),
            "{bad}: {res:?}"
        );
    }
    Ok(())
}

/// Commits repo jigs exiting `0`, `1`, `2`, plus one that hangs and one recording its args.
fn jig_repo() -> Result<(Repo, swarm_core::ids::CommitSha), Box<dyn std::error::Error + Send + Sync>>
{
    let repo = Repo::new()?;
    repo.script(".swarm/jigs/pass/check", "exit 0")?;
    repo.script(".swarm/jigs/fail/check", "echo boom; exit 1")?;
    repo.script(".swarm/jigs/tool/check", "echo 'missing: frob'; exit 2")?;
    repo.script(".swarm/jigs/hang/check", "sleep 30")?;
    let args_file = repo.scratch().join("args.txt");
    repo.script(
        ".swarm/jigs/args/check",
        &format!(
            "printf '%s|' \"$SWARM_CHECK_MODE\" \"$@\" > '{}'",
            args_file.display()
        ),
    )?;
    let base = repo.commit("jigs")?;
    Ok((repo, base))
}

async fn run(
    repo: &Repo,
    base: &swarm_core::ids::CommitSha,
    ids: &[&str],
    mode: JigMode,
    timeout: Duration,
) -> Result<swarm_core::ports::CheckOutcome, Box<dyn std::error::Error + Send + Sync>> {
    let ids: Vec<String> = ids.iter().map(|s| (*s).to_owned()).collect();
    let jigs = JigRegistry::load_at_base(&repo.path, base, &ids).await?;
    let mut ctx = repo.ctx(base, base).await?;
    ctx.timeout = timeout;
    Ok(jigs.run(mode, &ctx, Some(base), &BTreeMap::new()).await?)
}

#[tokio::test]
async fn exit_codes_map_to_statuses() -> TestResult {
    let (repo, base) = jig_repo()?;
    let t = Duration::from_secs(30);
    let cases = [
        (&["pass"][..], CheckStatus::Passed),
        (&["fail"][..], CheckStatus::Failed),
        (&["tool"][..], CheckStatus::MissingTool),
        (&["tool", "pass"][..], CheckStatus::MissingTool),
        // Stops at the first failure: `tool` never runs, and failure outranks it anyway.
        (&["pass", "fail", "tool"][..], CheckStatus::Failed),
    ];
    for (ids, want) in cases {
        let outcome = run(&repo, &base, ids, JigMode::Full, t).await?;
        assert_eq!(outcome.status, want, "{ids:?}: {}", outcome.summary);
        assert_eq!(outcome.kind, ProofKind::FullCheck);
    }
    let failed = run(&repo, &base, &["pass", "fail", "tool"], JigMode::Full, t).await?;
    assert!(!failed.summary.contains("tool:"), "{}", failed.summary);
    assert!(failed.output_excerpt.is_some_and(|o| o.contains("boom")));
    let empty = JigRegistry::default();
    let ctx = repo.ctx(&base, &base).await?;
    let none = empty
        .run(JigMode::Full, &ctx, None, &BTreeMap::new())
        .await?;
    assert_eq!(none.status, CheckStatus::MissingTool);
    Ok(())
}

#[tokio::test]
async fn timeout_kills_the_jig_and_is_an_environment_failure() -> TestResult {
    let (repo, base) = jig_repo()?;
    let start = Instant::now();
    let outcome = run(
        &repo,
        &base,
        &["hang"],
        JigMode::Full,
        Duration::from_millis(500),
    )
    .await?;
    assert_eq!(
        outcome.status,
        CheckStatus::EnvironmentFailure,
        "{}",
        outcome.summary
    );
    assert!(outcome.summary.contains("timed out"), "{}", outcome.summary);
    assert!(start.elapsed() < Duration::from_secs(10));
    Ok(())
}

#[tokio::test]
async fn fast_and_full_modes_pass_the_documented_arguments() -> TestResult {
    let (repo, base) = jig_repo()?;
    let args_file = repo.scratch().join("args.txt");
    let wt = repo.path.display().to_string();
    let t = Duration::from_secs(30);

    run(&repo, &base, &["args"], JigMode::Fast, t).await?;
    let fast = std::fs::read_to_string(&args_file)?;
    assert_eq!(fast, format!("fast|--mode|fast|--base|{base}|{wt}|"));

    run(&repo, &base, &["args"], JigMode::Full, t).await?;
    let full = std::fs::read_to_string(&args_file)?;
    assert_eq!(full, format!("full|--mode|full|{wt}|"));
    Ok(())
}
