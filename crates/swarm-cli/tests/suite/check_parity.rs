//! CLI parity, multi-failure check reporting, `doctor --baseline`, and real-process launcher
//! env-isolation drills using the compiled `swarm-runner` binary.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use serde_json::Value;
use swarm_checks::{RepoCheckSpec, prepare_repo_check};
use swarm_core::ids::CommitSha;
use swarm_core::ports::CheckStatus;

type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn git(dir: &Path, args: &[&str]) -> Res<String> {
    let out = Command::new("git").current_dir(dir).args(args).output()?;
    if !out.status.success() {
        return Err(format!(
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn write(root: &Path, rel: &str, body: &str) -> Res<()> {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, body)?;
    Ok(())
}

fn init_repo(dir: &Path) -> Res<()> {
    std::fs::create_dir_all(dir)?;
    git(dir, &["init", "-q", "-b", "main"])?;
    for (k, v) in [
        ("user.name", "Owner"),
        ("user.email", "owner@example.com"),
        ("commit.gpgsign", "false"),
    ] {
        git(dir, &["config", k, v])?;
    }
    Ok(())
}

fn commit(dir: &Path, msg: &str) -> Res<CommitSha> {
    git(dir, &["add", "-A"])?;
    git(dir, &["commit", "-q", "-m", msg])?;
    Ok(CommitSha::parse(&git(dir, &["rev-parse", "HEAD"])?)?)
}

fn bin(args: &[&str], extra_env: &[(&str, &str)]) -> Res<std::process::Output> {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_swarm-runner"));
    cmd.args(args);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    Ok(cmd.output()?)
}

async fn run_hub_full_and_fast(
    home: &Path,
    repo: &Path,
    worktree: &Path,
    base: &CommitSha,
    head: &CommitSha,
) -> Res<(
    swarm_core::ports::CheckOutcome,
    swarm_core::ports::CheckOutcome,
)> {
    let cfg_path = home.join("config.toml");
    let repo_canon = tokio::fs::canonicalize(repo).await?;
    let wt_canon = tokio::fs::canonicalize(worktree).await?;
    let prepared = prepare_repo_check(RepoCheckSpec {
        global_config_path: Some(&cfg_path),
        repo_path: &repo_canon,
        worktree_path: &wt_canon,
        base_sha: base.clone(),
        head_sha: head.clone(),
        verify_sandbox_override: None,
        hub_home: Some(home),
        workspaces_root: None,
        keep_workspace_paths: &[wt_canon.as_path()],
        opt_in_flags: BTreeSet::new(),
        timeout: Duration::from_secs(30),
        limiter: None,
        cache: None,
    })
    .await?;
    let full = prepared.runner.run_full_check(&prepared.ctx).await?;
    let fast = prepared.runner.run_fast_check(&prepared.ctx).await?;
    Ok((full, fast))
}

fn setup_freeze_repo(
    repo: &Path,
    home: &Path,
    env_dump: &Path,
) -> Res<(CommitSha, CommitSha, CommitSha)> {
    init_repo(repo)?;
    let freeze_script = format!(
        "#!/bin/sh\n\
         base=\"$1\"\n\
         printf 'LEAKED=%s\\nALLOWED=%s\\n' \"${{SWARM_LAUNCHER_SECRET:-}}\" \"${{SWARM_OWNER_ALLOWED:-}}\" >> '{}'\n\
         if git diff --name-only \"$base\" HEAD -- frozen.txt | grep -q frozen.txt; then\n\
           echo \"freeze violation: frozen.txt changed since $base\"\n\
           exit 1\n\
         fi\n\
         exit 0\n",
        env_dump.to_string_lossy().replace('\\', "/")
    );
    write(
        repo,
        ".swarm.toml",
        "[checks]\n\
         fast = [[\"sh\", \"scripts/freeze.sh\", \"{base_sha}\"]]\n\
         full = [[\"sh\", \"scripts/freeze.sh\", \"{base_sha}\"]]\n",
    )?;
    write(repo, "scripts/freeze.sh", &freeze_script)?;
    write(repo, "frozen.txt", "locked-v1\n")?;
    write(repo, "app.txt", "v1\n")?;
    let base = commit(repo, "base")?;
    write(repo, "app.txt", "v2\n")?;
    let head_ok = commit(repo, "safe change")?;
    write(repo, "frozen.txt", "modified-v2\n")?;
    let head_bad = commit(repo, "breaks freeze")?;
    write(
        home,
        "config.toml",
        "[sandbox]\nmode = \"off\"\n\n[env]\npassthrough = [\"SWARM_OWNER_ALLOWED\"]\n",
    )?;
    Ok((base, head_ok, head_bad))
}

/// Hub check (`prepare_repo_check` + `CheckRunner`) and `swarm-runner check` must agree on a
/// base-versus-head freeze check — both failing when a frozen file changed since `--base` and
/// both passing when checking an earlier `--head` commit that left the frozen file untouched.
/// Also verifies a variable injected into the CLI's launcher environment does not leak into
/// the check unless listed in owner `[env].passthrough`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hub_check_and_cli_check_agree_on_base_versus_head_freeze_check() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("hub");
    let env_dump = tmp.path().join("env-dump.txt");
    let (base, head_ok, head_bad) = setup_freeze_repo(&repo, &home, &env_dump)?;
    let home_s = home.to_string_lossy().into_owned();
    let repo_s = repo.to_string_lossy().into_owned();

    // 1. Both Hub and CLI fail on `base..head_bad` (full and fast modes).
    let (hub_bad_full, hub_bad_fast) =
        run_hub_full_and_fast(&home, &repo, &repo, &base, &head_bad).await?;
    assert_eq!(hub_bad_full.status, CheckStatus::Failed);
    assert_eq!(hub_bad_fast.status, CheckStatus::Failed);
    assert!(
        hub_bad_full
            .output_excerpt
            .as_deref()
            .unwrap_or("")
            .contains(&format!("frozen.txt changed since {base}"))
    );

    let cli_bad = bin(
        &[
            "--hub-home",
            &home_s,
            "check",
            "--repo",
            &repo_s,
            "--mode",
            "full",
            "--base",
            base.as_str(),
            "--head",
            head_bad.as_str(),
        ],
        &[
            ("SWARM_LAUNCHER_SECRET", "top-secret-launcher"),
            ("SWARM_OWNER_ALLOWED", "explicitly-allowed"),
        ],
    )?;
    assert!(
        !cli_bad.status.success(),
        "CLI check must fail on freeze violation"
    );
    let cli_bad_err = String::from_utf8_lossy(&cli_bad.stderr);
    assert!(
        cli_bad_err.contains(&format!("frozen.txt changed since {base}")),
        "CLI check must quote the same freeze violation as Hub: {cli_bad_err}"
    );
    let dump = std::fs::read_to_string(&env_dump)?;
    assert!(dump.contains("ALLOWED=explicitly-allowed\n"));
    assert!(!dump.contains("top-secret-launcher"));

    // 2. Both Hub and CLI pass on `base..head_ok` (where `head_ok != HEAD`, detached worktree).
    let wt_ok = tmp.path().join("wt-ok");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "--detach",
            wt_ok.to_str().ok_or("utf8")?,
            head_ok.as_str(),
        ],
    )?;
    let (hub_ok_out, _) = run_hub_full_and_fast(&home, &repo, &wt_ok, &base, &head_ok).await?;
    assert_eq!(hub_ok_out.status, CheckStatus::Passed);

    let cli_ok = bin(
        &[
            "--hub-home",
            &home_s,
            "check",
            "--repo",
            &repo_s,
            "--mode",
            "full",
            "--base",
            base.as_str(),
            "--head",
            head_ok.as_str(),
        ],
        &[],
    )?;
    assert!(
        cli_ok.status.success(),
        "{}",
        String::from_utf8_lossy(&cli_ok.stderr)
    );
    let cli_ok_json: Value = serde_json::from_slice(&cli_ok.stdout)?;
    assert_eq!(cli_ok_json["status"], "passed");
    assert_eq!(cli_ok_json["commit_sha"], head_ok.as_str());
    assert_eq!(
        cli_ok_json["code_tree_oid"],
        hub_ok_out.code_tree_oid.as_str()
    );
    assert_eq!(cli_ok_json["summary"], hub_ok_out.summary);
    Ok(())
}

/// Full check with two failing commands runs BOTH and reports BOTH failures in one pass.
#[test]
fn full_check_with_two_failing_commands_reports_both() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("hub");
    init_repo(&repo)?;
    write(
        &repo,
        ".swarm.toml",
        "[checks]\n\
         full = [\n\
           [\"sh\", \"-c\", \"echo alpha-failure-detail; exit 1\"],\n\
           [\"sh\", \"-c\", \"echo beta-failure-detail; exit 1\"],\n\
         ]\n",
    )?;
    commit(&repo, "base")?;
    write(&home, "config.toml", "[sandbox]\nmode = \"off\"\n")?;

    let out = bin(
        &[
            "--hub-home",
            home.to_str().ok_or("utf8")?,
            "check",
            "--repo",
            repo.to_str().ok_or("utf8")?,
            "--mode",
            "full",
        ],
        &[],
    )?;
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("alpha-failure-detail") && stderr.contains("beta-failure-detail"),
        "both failing commands must be reported in one pass: {stderr}"
    );
    Ok(())
}

/// `swarm-runner doctor --repo <repo> --baseline` reports `declared_path` and classifies
/// red-on-base vs cannot-run (missing tool) using the same baseline path as launch.
#[test]
fn doctor_baseline_reports_declared_path_red_on_base_and_cannot_run() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("hub");
    let extra_bin = tmp.path().join("extra-bin");
    std::fs::create_dir_all(&extra_bin)?;
    let extra_bin_toml = serde_json::to_string(&extra_bin.to_string_lossy())?;
    write(
        &home,
        "config.toml",
        &format!("[sandbox]\nmode = \"off\"\n\n[env]\npath = [{extra_bin_toml}]\n"),
    )?;
    let home_s = home.to_str().ok_or("utf8")?;

    // Repo 1: red on untouched base.
    let red_repo = tmp.path().join("red-repo");
    init_repo(&red_repo)?;
    write(
        &red_repo,
        ".swarm.toml",
        "[checks]\nfull = [[\"sh\", \"-c\", \"echo 'test base::broken ... FAILED'; exit 1\"]]\n",
    )?;
    commit(&red_repo, "red base")?;
    let doc1 = bin(
        &[
            "--hub-home",
            home_s,
            "doctor",
            "--repo",
            red_repo.to_str().ok_or("utf8")?,
            "--baseline",
        ],
        &[],
    )?;
    assert!(
        doc1.status.success(),
        "{}",
        String::from_utf8_lossy(&doc1.stderr)
    );
    let doc1_json: Value = serde_json::from_slice(&doc1.stdout)?;
    assert!(
        doc1_json["declared_path"]
            .as_str()
            .unwrap_or("")
            .contains(&extra_bin.display().to_string()),
        "doctor must print declared_path: {doc1_json}"
    );
    assert_eq!(doc1_json["baseline"]["verdict"], "red_on_base");
    assert_eq!(
        doc1_json["baseline"]["failure_signature"]["unparsed"],
        serde_json::json!(true)
    );

    // Repo 2: missing tool (cannot run).
    let missing_repo = tmp.path().join("missing-repo");
    init_repo(&missing_repo)?;
    write(
        &missing_repo,
        ".swarm.toml",
        "[checks]\nfull = [[\"definitely-not-an-installed-tool-xyz-99999\"]]\n",
    )?;
    commit(&missing_repo, "missing tool base")?;

    let doc2 = bin(
        &[
            "--hub-home",
            home_s,
            "doctor",
            "--repo",
            missing_repo.to_str().ok_or("utf8")?,
            "--baseline",
        ],
        &[],
    )?;
    assert!(
        doc2.status.success(),
        "{}",
        String::from_utf8_lossy(&doc2.stderr)
    );
    let doc2_json: Value = serde_json::from_slice(&doc2.stdout)?;
    assert_eq!(doc2_json["baseline"]["verdict"], "cannot_run");
    assert_eq!(doc2_json["baseline"]["status"], "missing_tool");
    Ok(())
}

/// Seam 10: Real Rust jig running under cleared declared env on a dirty checkout in BOTH
/// `doctor --baseline`'s detached worktree and `swarm-runner check` produces a structured
/// `failed_stages: ["rust:test"]` report, ignores uncommitted fixes, and strips report sentinels.
#[test]
fn doctor_baseline_and_cli_check_produce_structured_rust_jig_report_under_declared_env() -> Res<()>
{
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("hub");
    let repo = tmp.path().join("rust-jig-repo");
    init_repo(&repo)?;
    write(
        &repo,
        "Cargo.toml",
        "[package]\nname = \"seam10_fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )?;
    write(
        &repo,
        "src/lib.rs",
        "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    fn legacy_broken() {\n        assert_eq!(add(1, 1), 3);\n    }\n}\n",
    )?;
    write(&repo, ".swarm.toml", "[project]\njigs = [\"rust\"]\n")?;
    commit(&repo, "red rust base")?;

    // Uncommitted passing fix in live working tree must NOT affect detached-worktree checks.
    write(
        &repo,
        "src/lib.rs",
        "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    fn legacy_broken() {\n        assert_eq!(add(1, 1), 2);\n    }\n}\n",
    )?;

    let user_home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    let cargo_bin = std::env::var_os("CARGO_HOME")
        .map(|c| Path::new(&c).join("bin"))
        .or_else(|| user_home.map(|h| Path::new(&h).join(".cargo/bin")))
        .unwrap_or_default();
    let cfg = format!(
        "[sandbox]\nmode = \"off\"\n\n[env]\npath = [{}]\n",
        serde_json::to_string(&cargo_bin.to_string_lossy())?
    );
    write(&home, "config.toml", &cfg)?;
    let home_s = home.to_str().ok_or("utf8")?;
    let repo_s = repo.to_str().ok_or("utf8")?;

    let doc = bin(
        &[
            "--hub-home",
            home_s,
            "doctor",
            "--repo",
            repo_s,
            "--baseline",
        ],
        &[("UNLISTED_SEAM10_VAR", "must-not-leak")],
    )?;
    assert!(
        doc.status.success(),
        "{}",
        String::from_utf8_lossy(&doc.stderr)
    );
    let doc_json: Value = serde_json::from_slice(&doc.stdout)?;
    assert_eq!(doc_json["baseline"]["verdict"], "red_on_base");
    assert_eq!(
        doc_json["baseline"]["failure_signature"]["failed_stages"],
        serde_json::json!(["rust:test"])
    );
    assert_eq!(
        doc_json["baseline"]["failure_signature"]["truncated"],
        serde_json::json!(false)
    );
    let tests = doc_json["baseline"]["failure_signature"]["failed_tests"]
        .as_array()
        .ok_or("failed_tests array")?;
    assert!(
        tests
            .iter()
            .any(|t| t.as_str().is_some_and(|s| s.contains("legacy_broken"))),
        "expected legacy_broken in {tests:?}"
    );
    assert!(
        !doc_json["baseline"]["output"]
            .as_str()
            .unwrap_or("")
            .contains("__SWARM_CHECK_REPORT_"),
        "structured report sentinels must be stripped from output"
    );

    let chk = bin(
        &[
            "--hub-home",
            home_s,
            "check",
            "--repo",
            repo_s,
            "--mode",
            "full",
        ],
        &[("UNLISTED_SEAM10_VAR", "must-not-leak")],
    )?;
    assert!(
        !chk.status.success(),
        "dirty working tree fix must not pass check"
    );
    let stderr = String::from_utf8_lossy(&chk.stderr);
    assert!(stderr.contains("legacy_broken"), "stderr={stderr}");
    assert!(
        !stderr.contains("__SWARM_CHECK_REPORT_"),
        "structured report sentinels must be stripped from CLI check output: {stderr}"
    );
    Ok(())
}
