//! Live kernel-enforced tests: real `sandbox-exec` on macOS (always), real `bwrap` on Linux
//! (skipped when `bwrap --ro-bind / / /bin/true` fails, e.g. no user namespaces).
//!
//! Scenes live under `CARGO_TARGET_TMPDIR`, outside every temp root the sandbox allows.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Output;

use swarm_core::types::{SandboxMode, SandboxPolicy};
use swarm_sandbox::{ResolvedSandboxBackend, build_sandboxed_command, detect_backend};
use tempfile::TempDir;

use crate::support::{R, path_str, policy, strs};

fn usable() -> bool {
    if cfg!(target_os = "macos") {
        return true;
    }
    let ok = std::process::Command::new("bwrap")
        .args(["--ro-bind", "/", "/", "/bin/true"])
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        eprintln!("skipping live bwrap test: bwrap unusable on this host");
    }
    ok
}

struct Scene {
    _guard: TempDir,
    base: PathBuf,
    wt: PathBuf,
}

impl Scene {
    fn new() -> R<Self> {
        let guard = tempfile::Builder::new()
            .prefix("swarm-sbx-")
            .tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
        let base = std::fs::canonicalize(guard.path())?;
        let wt = base.join("wt");
        std::fs::create_dir_all(&wt)?;
        std::fs::create_dir_all(base.join("outside"))?;
        std::fs::write(wt.join("allowed.txt"), "allowed")?;
        Ok(Self {
            _guard: guard,
            base,
            wt,
        })
    }

    fn policy(&self, read_only: bool) -> R<SandboxPolicy> {
        Ok(policy(
            SandboxMode::Enforced,
            &path_str(&self.wt)?,
            read_only,
        ))
    }
}

async fn sh(p: &SandboxPolicy, cwd: &Path, script: &str) -> R<Output> {
    let args = strs(&["-c", script]);
    let mut prepared = build_sandboxed_command(p, "/bin/sh", &args, cwd, &BTreeMap::new())?;
    assert_ne!(prepared.backend, ResolvedSandboxBackend::Off);
    assert_eq!(prepared.backend, detect_backend());
    // tokio's `output()` inherits stdin; a TTY stdin lets BSD tools prompt and hang.
    prepared.command.stdin(std::process::Stdio::null());
    Ok(prepared.command.output().await?)
}

#[tokio::test]
async fn worktree_is_writable_but_siblings_are_not() -> R {
    if !usable() {
        return Ok(());
    }
    let s = Scene::new()?;
    let p = s.policy(false)?;
    let ok = sh(&p, &s.wt, "printf hi > new.txt && cat new.txt allowed.txt").await?;
    assert!(ok.status.success(), "{ok:?}");
    assert_eq!(ok.stdout, b"hiallowed");

    let bad = sh(&p, &s.wt, "printf x > ../outside/escape.txt").await?;
    assert!(
        !bad.status.success(),
        "write outside worktree succeeded: {bad:?}"
    );
    assert!(!s.base.join("outside/escape.txt").exists());
    Ok(())
}

#[tokio::test]
async fn read_only_blocks_writes_inside_the_worktree() -> R {
    if !usable() {
        return Ok(());
    }
    let s = Scene::new()?;
    let p = s.policy(true)?;
    let read = sh(&p, &s.wt, "cat allowed.txt").await?;
    assert!(read.status.success(), "{read:?}");
    assert_eq!(read.stdout, b"allowed");
    for script in ["printf x > new.txt", "mkdir newdir", "rm -f allowed.txt"] {
        let out = sh(&p, &s.wt, script).await?;
        assert!(
            !out.status.success(),
            "{script} succeeded read-only: {out:?}"
        );
    }
    assert!(!s.wt.join("new.txt").exists() && !s.wt.join("newdir").exists());
    assert!(s.wt.join("allowed.txt").exists());
    Ok(())
}

#[tokio::test]
async fn denied_read_paths_are_unreadable_and_unwritable() -> R {
    if !usable() {
        return Ok(());
    }
    let s = Scene::new()?;
    let git = s.wt.join(".git");
    let run_dir = s.base.join("run-dir");
    std::fs::create_dir_all(&git)?;
    std::fs::create_dir_all(&run_dir)?;
    std::fs::write(git.join("config"), "git-secret")?;
    std::fs::write(run_dir.join("verdicts.json"), "run-secret")?;
    // A denied path under the system temp root, which is otherwise writable.
    let tmp = tempfile::tempdir()?;
    std::fs::write(tmp.path().join("token.txt"), "tmp-secret")?;

    let mut p = s.policy(false)?;
    p.denied_read_paths = vec![path_str(&git)?, path_str(&run_dir)?, path_str(tmp.path())?];
    let probes = [
        format!("cat '{}'", git.join("config").display()),
        "cat .git/config".to_owned(),
        // Linux masks dirs with an empty tmpfs: listable, but nothing leaks.
        "ls .git | grep -q config".to_owned(),
        format!("cat '{}'", run_dir.join("verdicts.json").display()),
        format!("cat '{}'", tmp.path().join("token.txt").display()),
        format!("printf x > '{}'", tmp.path().join("planted.txt").display()),
        "printf x > .git/HEAD".to_owned(),
    ];
    for probe in &probes {
        let out = sh(&p, &s.wt, probe).await?;
        assert!(!out.status.success(), "{probe} succeeded: {out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(!stdout.contains("secret"), "{probe} leaked: {stdout}");
    }
    assert!(!tmp.path().join("planted.txt").exists());
    assert!(!git.join("HEAD").exists());
    let ok = sh(&p, &s.wt, "cat allowed.txt").await?;
    assert!(ok.status.success(), "allowed read broke: {ok:?}");

    // One file inside a denied dir can be re-opened; its siblings stay hidden.
    std::fs::write(run_dir.join("own.json"), "own-config")?;
    p.allowed_read_paths = vec![path_str(&run_dir.join("own.json"))?];
    let own = sh(
        &p,
        &s.wt,
        &format!("cat '{}'", run_dir.join("own.json").display()),
    )
    .await?;
    assert!(own.status.success(), "own file unreadable: {own:?}");
    assert!(String::from_utf8_lossy(&own.stdout).contains("own-config"));
    let sibling = format!("cat '{}'", run_dir.join("verdicts.json").display());
    let out = sh(&p, &s.wt, &sibling).await?;
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("secret"),
        "{out:?}"
    );
    Ok(())
}

#[tokio::test]
async fn worktree_git_pointer_and_runtime_scratch_are_unwritable() -> R {
    if !usable() {
        return Ok(());
    }
    let s = Scene::new()?;
    std::fs::write(s.wt.join(".git"), "gitdir: /trusted\n")?;
    let p = s.policy(false)?;
    for probe in [
        "printf 'gitdir: /evil' > .git",
        "rm -f .git",
        "mv .git moved",
    ] {
        let out = sh(&p, &s.wt, probe).await?;
        assert!(!out.status.success(), "{probe} succeeded: {out:?}");
    }
    assert_eq!(
        std::fs::read_to_string(s.wt.join(".git"))?,
        "gitdir: /trusted\n"
    );
    let ok = sh(&p, &s.wt, "printf y > src.txt").await?;
    assert!(ok.status.success(), "{ok:?}");

    let scratch = swarm_sandbox::platform::create_runtime_scratch_dir("sbx-test")?;
    std::fs::write(scratch.join("hub.sh"), "echo hub")?;
    let probe = format!(
        "cat '{0}/hub.sh' && printf x > '{0}/hub.sh'",
        scratch.display()
    );
    let out = sh(&p, &s.wt, &probe).await?;
    let body = std::fs::read_to_string(scratch.join("hub.sh"));
    std::fs::remove_dir_all(&scratch)?;
    assert!(
        !out.status.success() && out.stdout == b"echo hub",
        "{out:?}"
    );
    assert_eq!(body?, "echo hub");
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn pty_allocation_works_but_outside_writes_stay_blocked() -> R {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};

    let s = Scene::new()?;
    let mut cmd = tokio::process::Command::new("/usr/bin/script");
    cmd.args(["-q", "/dev/null", "/bin/sh", "-c", "tty; sleep 15"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut holder = swarm_sandbox::ManagedChild::spawn(&mut cmd)?;
    let _hold_stdin = holder.child_mut().stdin.take();
    let stdout = holder.child_mut().stdout.take().ok_or("no holder stdout")?;
    let mut foreign_tty = String::new();
    BufReader::new(stdout).read_line(&mut foreign_tty).await?;
    let foreign_tty = foreign_tty.trim();
    assert!(
        foreign_tty.starts_with("/dev/ttys"),
        "expected /dev/ttys* slave, got {foreign_tty:?}"
    );

    for read_only in [false, true] {
        let p = s.policy(read_only)?;
        let pty = sh(&p, &s.wt, "script -q /dev/null sh -c 'printf PTY_OK'").await?;
        assert!(pty.status.success(), "read_only={read_only}: {pty:?}");
        assert!(
            String::from_utf8_lossy(&pty.stdout).contains("PTY_OK"),
            "read_only={read_only}: {pty:?}"
        );
        let foreign = sh(&p, &s.wt, &format!("printf HI > '{foreign_tty}'")).await?;
        assert!(
            !foreign.status.success(),
            "read_only={read_only}: foreign PTY write to {foreign_tty} succeeded: {foreign:?}"
        );
        let bad = sh(&p, &s.wt, "printf x > ../outside/pty-escape.txt").await?;
        assert!(!bad.status.success(), "outside write succeeded: {bad:?}");
    }
    holder.terminate().await?;
    assert!(!s.base.join("outside/pty-escape.txt").exists());
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn profile_is_removed_on_drop_and_profiles_dir_is_sandbox_proof() -> R {
    let s = Scene::new()?;
    let p = s.policy(false)?;
    let prepared = build_sandboxed_command(&p, "/bin/sh", &[], &s.wt, &BTreeMap::new())?;
    let profile = prepared
        .profile_guard
        .as_ref()
        .ok_or("no guard")?
        .path()
        .to_path_buf();
    assert!(profile.is_file());
    drop(prepared);
    assert!(!profile.exists(), "profile not cleaned up");

    let dir = profile.parent().ok_or("no parent")?;
    let evil = dir.join("evil.sb");
    let out = sh(
        &p,
        &s.wt,
        &format!("printf '(allow default)' > '{}'", evil.display()),
    )
    .await?;
    assert!(
        !out.status.success(),
        "sandbox wrote into profile dir: {out:?}"
    );
    assert!(!evil.exists());
    Ok(())
}

#[tokio::test]
async fn default_denied_read_paths_hide_hub_token_and_user_secrets() -> R {
    if !usable() {
        return Ok(());
    }
    let s = Scene::new()?;
    let hub = s.base.join("hub-home");
    std::fs::create_dir_all(hub.join("runs"))?;
    std::fs::write(hub.join("hub.token"), "token-secret")?;
    std::fs::write(hub.join("runs").join("run.db"), "run-secret")?;
    std::fs::write(hub.join("hub.log"), "auth?token=log-secret")?;
    std::fs::write(hub.join("hub.token.tmp"), "tmp-secret")?;
    let sibling = hub.join("workspaces").join("pr-babysit").join("other");
    std::fs::create_dir_all(&sibling)?;
    std::fs::write(sibling.join("f.txt"), "sibling-secret")?;
    let mut p = s.policy(false)?;
    p.denied_read_paths = swarm_sandbox::default_denied_read_paths(Some(&hub));
    p.denied_read_paths
        .extend(swarm_sandbox::sibling_workspace_dirs(
            &hub.join("workspaces"),
            &[&s.wt],
        ));
    let mut probes = vec![
        format!("cat '{}'", hub.join("hub.token").display()),
        format!("cat '{}'", hub.join("runs").join("run.db").display()),
        format!("cat '{}'", hub.join("hub.log").display()),
        format!("cat '{}'", hub.join("hub.token.tmp").display()),
        format!("cat '{}'", sibling.join("f.txt").display()),
    ];
    // The real user stores are probed read-only, and only when present on this host.
    if let Some(home) = swarm_sandbox::platform::user_home_dir() {
        for rel in [".ssh", ".config/gh", ".aws", ".gnupg"] {
            let path = home.join(rel);
            if path.is_dir() && std::fs::read_dir(&path)?.next().is_some() {
                probes.push(format!("ls -A '{}' | grep -q .", path.display()));
            }
        }
    }
    for probe in &probes {
        let out = sh(&p, &s.wt, probe).await?;
        assert!(!out.status.success(), "{probe} succeeded: {out:?}");
        assert!(!String::from_utf8_lossy(&out.stdout).contains("secret"));
    }
    let ok = sh(&p, &s.wt, "cat allowed.txt").await?;
    assert!(ok.status.success(), "allowed read broke: {ok:?}");
    Ok(())
}

#[tokio::test]
async fn declared_env_path_inside_writable_cache_cannot_be_planted() -> R {
    if !usable() {
        return Ok(());
    }
    let s = Scene::new()?;
    let cache = s.base.join("extra-cache");
    let env_bin = cache.join("tools/bin");
    std::fs::create_dir_all(&env_bin)?;
    let mut p = s.policy(false)?;
    p.extra_writable_caches = vec![path_str(&cache)?];
    let mut env = swarm_sandbox::declared_env(
        swarm_sandbox::ChildEnvKind::Agent,
        &swarm_core::config::EnvConfig {
            path: vec![path_str(&env_bin)?],
            passthrough: Vec::new(),
        },
        &BTreeMap::new(),
    );
    let trojan = env_bin.join("cargo");
    let ok_file = cache.join("normal-cache-file.txt");
    let script = format!(
        "printf ok > '{}' && printf evil > '{}'",
        ok_file.display(),
        trojan.display()
    );
    let args = strs(&["-c", &script]);
    let mut prepared =
        swarm_sandbox::build_sandboxed_command_with_env(&p, "/bin/sh", &args, &s.wt, &env)?;
    prepared.command.stdin(std::process::Stdio::null());
    let out = prepared.command.output().await?;
    assert!(
        !out.status.success(),
        "planting binary into [env].path inside writable cache must fail: {out:?}"
    );
    assert!(ok_file.exists(), "rest of writable cache stays writable");
    assert!(!trojan.exists(), "trojan binary must not be created");
    env.clear();
    Ok(())
}
