//! Golden cross-crate path under an `Enforced` OS sandbox: run workspaces and a builder
//! worktree (`swarm-git`), a sandboxed `.git` write attempt (`swarm-sandbox`), the red test
//! and its fix through hub-side commits, a speculative merge into run-root, then the fast
//! jig check and the locked spec tests on run-root (`swarm-checks`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use swarm_checks::{
    BuildJobLimiter, CheckCache, CheckContext, CheckRunner, JigRegistry, ProjectCheckRegistry,
};
use swarm_core::config::EffectiveConfig;
use swarm_core::ids::{CommitSha, MemberName, RepoId, RunId, SpecId, TicketId};
use swarm_core::ports::{CheckStatus, MergeOutcome};
use swarm_core::spec::{CriterionVerdict, SpecRecord, SpecVerdict};
use swarm_core::types::{Rigour, SandboxMode, SandboxPolicy};
use swarm_git::tree::compute_code_tree_oid;
use swarm_git::{MergePrep, RunWorkspaces, WorkspaceRoot};
use swarm_sandbox::build_sandboxed_command;

use crate::common::{Res, TestResult, sh_git, write};

const TEST_PATH: &str = "tests/red.rs";
const STUB: &str = "pub fn add(a: u32, b: u32) -> u32 { a * b }\n";
const FIX: &str = "pub fn add(a: u32, b: u32) -> u32 { a + b }\n";
const RED_TEST: &str = "#[test]\nfn adds() {\n    assert_eq!(golden::add(1, 2), 3);\n}\n";
/// Fast jig loaded from the base commit: passes only once the fix reached the checked tree.
const JIG: &str = "for wt; do :; done\ngrep -q 'a + b' \"$wt/src/lib.rs\"";

/// Live kernel sandboxing works here: always on macOS, on Linux only when `bwrap` runs.
fn sandbox_usable() -> bool {
    cfg!(target_os = "macos")
        || (cfg!(target_os = "linux")
            && std::process::Command::new("bwrap")
                .args(["--ro-bind", "/", "/", "/bin/true"])
                .stdin(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success()))
}

fn enforced(worktree: &Path) -> SandboxPolicy {
    SandboxPolicy {
        mode: SandboxMode::Enforced,
        ..SandboxPolicy::off(worktree.to_string_lossy())
    }
}

async fn ctx(repo: &Path, wt: &Path, base: &CommitSha, commit: &CommitSha) -> Res<CheckContext> {
    Ok(CheckContext {
        formal_proof: None,
        repo_path: repo.to_path_buf(),
        worktree_path: wt.to_path_buf(),
        base_sha: base.clone(),
        commit_sha: commit.clone(),
        code_tree_oid: compute_code_tree_oid(repo, commit.as_str()).await?,
        rigour: Rigour::Standard,
        effective_config: EffectiveConfig::default(),
        changed_files: Vec::new(),
        opt_in_flags: BTreeSet::new(),
        sandbox: enforced(wt),
        env: BTreeMap::new(),
        timeout: Duration::from_secs(300),
    })
}

/// `sh -c script` in `wt` under the enforced sandbox; `true` when it exited 0.
async fn sandboxed_sh(wt: &Path, script: &str) -> Res<bool> {
    let args = ["-c".to_owned(), script.to_owned()];
    let mut prepared = build_sandboxed_command(&enforced(wt), "sh", &args, wt, &BTreeMap::new())?;
    let out = prepared
        .command
        .stdin(std::process::Stdio::null())
        .output()
        .await?;
    Ok(out.status.success())
}

/// A cargo crate whose `add` is a stub, plus the fast jig, committed on `main`; the scene sits
/// under `CARGO_TARGET_TMPDIR`, outside every temp root the sandbox leaves writable.
fn scene() -> Res<(tempfile::TempDir, PathBuf)> {
    let tmp = tempfile::Builder::new()
        .prefix("swarm-golden-")
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let repo = std::fs::canonicalize(tmp.path())?.join("repo");
    std::fs::create_dir_all(&repo)?;
    sh_git(&repo, &["init", "-q", "-b", "main"])?;
    for (k, v) in [
        ("user.name", "Owner"),
        ("user.email", "owner@example.com"),
        ("commit.gpgsign", "false"),
        ("core.autocrlf", "false"),
    ] {
        sh_git(&repo, &["config", k, v])?;
    }
    let manifest =
        "[package]\nname = \"golden\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n";
    write(&repo, "Cargo.toml", manifest)?;
    write(&repo, ".gitignore", "target/\nCargo.lock\n")?;
    write(&repo, "src/lib.rs", STUB)?;
    crate::common::script(&repo, ".swarm/jigs/golden/check", JIG)?;
    sh_git(&repo, &["add", "-A"])?;
    sh_git(&repo, &["commit", "-q", "-m", "base"])?;
    Ok((tmp, repo))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn red_test_fix_merge_and_run_root_checks_under_an_enforced_sandbox() -> TestResult {
    if !sandbox_usable() {
        eprintln!("skipping golden test: no usable sandbox backend");
        return Ok(());
    }
    let (tmp, repo) = scene()?;
    let base = CommitSha::parse(&sh_git(&repo, &["rev-parse", "HEAD"])?)?;
    let layout = WorkspaceRoot::from_path(repo.with_file_name("ws"));
    let (repo_id, run_id) = (RepoId::parse("golden")?, RunId::parse("run-golden")?);
    let ws = RunWorkspaces::init_run_root(layout, &repo, &repo_id, &run_id, "main").await?;
    let ticket = TicketId::parse("t-1")?;
    let wt = ws.create_ticket_worktree(&ticket, &base, false).await?;

    // 1. The builder's sandbox may write its worktree but never its `.git` pointer.
    let pointer = std::fs::read(wt.join(".git"))?;
    assert!(sandboxed_sh(&wt, "echo ok > note.txt").await?);
    assert!(wt.join("note.txt").exists());
    std::fs::remove_file(wt.join("note.txt"))?;
    assert!(!sandboxed_sh(&wt, "echo 'gitdir: /tmp/evil' > .git").await?);
    assert_eq!(
        std::fs::read(wt.join(".git"))?,
        pointer,
        ".git must be unwritable"
    );

    // 2. Red test: a real failing, non-hollow test, committed by the hub.
    write(&wt, TEST_PATH, RED_TEST)?;
    let red = ws
        .commit_worktree(&wt, "Spec Author", "spec@example.com", "red test")
        .await?;
    let mut spec = SpecRecord::new_draft(
        SpecId::parse("spec-1")?,
        ticket.clone(),
        1,
        MemberName::parse("spec-author")?,
        red.clone(),
        &[TEST_PATH.to_owned()],
        Vec::new(),
    )?;
    let runner = CheckRunner::new(
        JigRegistry::load_at_base(&repo, &base, &["golden".to_owned()]).await?,
        ProjectCheckRegistry::new(),
        BuildJobLimiter::new(1)?,
        Arc::new(CheckCache::new()),
    );
    let cargo = ["cargo", "test", "--offline", "--color", "never"].map(str::to_owned);
    let (evidence, run) = runner
        .verify_red_test(&ctx(&repo, &wt, &base, &red).await?, &spec, &cargo)
        .await?;
    assert_eq!(run.status, CheckStatus::Passed, "{}", run.summary);
    assert!(evidence.is_valid_red_test(), "{evidence:?}");
    let total_tests = evidence.total_tests;
    spec.record_red_test(evidence)?;

    // 3. The fix, merged into run-root by the hub.
    write(&wt, "src/lib.rs", FIX)?;
    let fix = ws
        .commit_worktree(&wt, "Builder", "builder@example.com", "fix")
        .await?;
    let MergePrep::Ready(merge) = ws.prepare_speculative_merge(&fix).await? else {
        return Err("the fix conflicts with run-root".into());
    };
    let locked_paths = [TEST_PATH.to_owned()];
    let state = match merge
        .commit(std::slice::from_ref(&fix), &locked_paths)
        .await?
    {
        MergeOutcome::FastForwarded(s) | MergeOutcome::Merged(s) => s,
        MergeOutcome::Conflict(c) => return Err(c.into()),
    };
    assert_eq!(state.run_root_head, fix);
    assert_eq!(state.unreviewed_commits, 0);
    let hashes: BTreeMap<String, String> = state
        .spec_file_hashes
        .iter()
        .map(|(path, oid)| (path.clone(), oid.as_str().to_owned()))
        .collect();
    spec.record_verdict(
        SpecVerdict {
            correctness: CriterionVerdict::Pass,
            simplicity: CriterionVerdict::Pass,
            scope_fit: CriterionVerdict::Pass,
            reviewer: MemberName::parse("verifier")?,
            reviewed_at_utc: "2026-12-16T00:00:00Z".to_owned(),
        },
        &[MemberName::parse("builder")?],
    )?;
    spec.lock(&hashes)?;

    // 4. Run-root checks under the enforced sandbox: fast jig, then the locked spec tests.
    let root = ws.run_root_path().to_path_buf();
    let root_ctx = ctx(&repo, &root, &base, &state.run_root_head).await?;
    let fast = runner.run_fast_check(&root_ctx).await?;
    assert_eq!(fast.status, CheckStatus::Passed, "{}", fast.summary);
    let specs = [spec];
    let min = usize::try_from(total_tests)?;
    let tests = runner
        .run_spec_tests(&root_ctx, &specs, &hashes, &cargo, min)
        .await?;
    assert_eq!(tests.status, CheckStatus::Passed, "{}", tests.summary);
    ws.remove_run_workspaces().await?;
    drop(tmp);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn formal_builtin_isolates_configs_for_one_model() -> TestResult {
    use crate::common::{Repo, path_with_bin, script};
    use swarm_core::rigour_contract::FormalProofSpec;

    let repo = Repo::new()?;
    repo.write(".swarm/formal/Model.tla", "---- MODULE Model ----\n====")?;
    repo.write(".swarm/formal/Model.cfg", "INIT Init")?;
    repo.write(".swarm/formal/alt.cfg", "INIT Other")?;
    let base = repo.commit("two configurations")?;
    script(
        repo.scratch(),
        "tlc",
        r#"case "$*" in
        *alt.cfg*) exit 1 ;;
        *Model.cfg*) exit 0 ;;
        *) exit 127 ;;
    esac"#,
    )?;
    let mut ctx = repo.ctx(&base, &base).await?;
    ctx.env = path_with_bin(repo.scratch());
    let registry = ProjectCheckRegistry::with_builtins();
    let formal = registry.get("formal").ok_or("missing formal plugin")?;
    let limiter = BuildJobLimiter::new(1)?;
    let cache = CheckCache::new();
    for (config, expected) in [("Model", CheckStatus::Passed), ("alt", CheckStatus::Failed)] {
        let target = ctx
            .clone()
            .with_formal_proof(Some(FormalProofSpec::TlaPair {
                tla_path: ".swarm/formal/Model.tla".to_owned(),
                cfg_path: format!(".swarm/formal/{config}.cfg"),
            }));
        formal.preflight(&target).await?;
        let out = registry
            .run_check("formal", &target, &limiter, &cache)
            .await?;
        assert_eq!(out.status, expected, "{}", out.summary);
    }
    Ok(())
}
