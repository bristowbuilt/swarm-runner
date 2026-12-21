//! Executable resolution, `SandboxMode::Off` execution, input validation, and process-tree
//! termination.

use std::collections::BTreeMap;

use swarm_core::types::SandboxMode;
use swarm_sandbox::platform::{default_toolchain_cache_dirs, resolve_executable, user_home_dir};
use swarm_sandbox::{
    ResolvedSandboxBackend, SandboxError, build_sandboxed_command, detect_backend,
};

use crate::support::{R, policy};

#[test]
fn resolve_executable_rejects_blank_nul_and_unknown_names() {
    for bad in ["", "   ", "a\0b", "swarm-sandbox-no-such-tool-xyz"] {
        assert_eq!(resolve_executable(bad), None, "{bad:?}");
    }
}

#[test]
fn cache_dirs_are_absolute_and_unique() {
    let dirs = default_toolchain_cache_dirs();
    assert!(dirs.iter().all(|d| d.is_absolute()), "{dirs:?}");
    // Host toolchains, ~/go/bin, and SwiftPM config/security must never be writable from inside
    // the sandbox.
    assert!(!dirs.iter().any(|d| d.ends_with(".rustup")), "{dirs:?}");
    assert!(!dirs.iter().any(|d| d.ends_with("go/bin")), "{dirs:?}");
    assert!(!dirs.iter().any(|d| d.ends_with("go")), "{dirs:?}");
    assert!(
        !dirs
            .iter()
            .any(|d| d.to_string_lossy().contains("org.swift.swiftpm")),
        "{dirs:?}"
    );
    if let Some(home) = user_home_dir()
        && home.is_absolute()
    {
        assert!(dirs.contains(&home.join("go/pkg/mod")), "{dirs:?}");
        assert!(!dirs.contains(&home.join("go/bin")), "{dirs:?}");
        assert!(!dirs.contains(&home.join("go")), "{dirs:?}");
    }
    let mut sorted = dirs.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), dirs.len());
}

#[test]
fn build_rejects_bad_program_cwd_and_missing_tools() -> R {
    let tmp = tempfile::tempdir()?;
    let env = BTreeMap::new();
    for mode in [SandboxMode::Off, SandboxMode::Enforced] {
        let p = policy(mode, &tmp.path().to_string_lossy(), false);
        for bad in ["", "sh\0"] {
            let res = build_sandboxed_command(&p, bad, &[], tmp.path(), &env);
            assert!(
                matches!(res, Err(SandboxError::InvalidPolicy(_))),
                "{res:?}"
            );
        }
        let gone = tmp.path().join("missing-dir");
        let res = build_sandboxed_command(&p, "sh", &[], &gone, &env);
        assert!(
            matches!(res, Err(SandboxError::InvalidPolicy(_))),
            "{res:?}"
        );
        let res = build_sandboxed_command(&p, "swarm-no-such-tool-xyz", &[], tmp.path(), &env);
        assert!(
            matches!(res, Err(SandboxError::ExecutableNotFound(_))),
            "{res:?}"
        );
    }
    Ok(())
}

#[test]
fn enforced_never_silently_downgrades() -> R {
    let tmp = tempfile::tempdir()?;
    let p = policy(SandboxMode::Enforced, &tmp.path().to_string_lossy(), false);
    let program = if cfg!(windows) { "cmd" } else { "sh" };
    let res = build_sandboxed_command(&p, program, &[], tmp.path(), &BTreeMap::new());
    match detect_backend() {
        ResolvedSandboxBackend::Off => {
            assert!(
                matches!(res, Err(SandboxError::SandboxUnavailable(_))),
                "{res:?}"
            );
        }
        backend => assert_eq!(res?.backend, backend),
    }
    if cfg!(target_os = "macos") {
        assert_eq!(detect_backend(), ResolvedSandboxBackend::MacOsSeatbelt);
    }
    Ok(())
}

#[cfg(unix)]
mod unix {
    use std::path::Path;
    use std::process::Stdio;

    use swarm_sandbox::platform::{login_shell_path, rustup_toolchain_bins};

    use swarm_sandbox::ManagedChild;
    use tokio::io::{AsyncBufReadExt, BufReader};

    use super::*;
    use crate::support::strs;

    #[test]
    fn login_path_finds_sh_and_drops_transient_dirs() -> R {
        let path = login_shell_path();
        assert!(
            path.split(':').any(|e| e == "/usr/bin" || e == "/bin"),
            "{path}"
        );
        assert!(
            !path
                .split(':')
                .any(|e| e == "/tmp" || e.starts_with("/tmp/")),
            "{path}"
        );
        let sh = resolve_executable("sh").ok_or("sh not found")?;
        assert!(sh.is_absolute());
        assert_eq!(resolve_executable(&sh.to_string_lossy()), Some(sh));
        Ok(())
    }

    #[test]
    fn rustup_toolchain_bins_canonicalizes_dedups_orders_stable_first_and_skips_transient() -> R {
        use std::os::unix::fs::symlink;

        let fake_home = tempfile::Builder::new()
            .prefix("swarm-tc-home-")
            .tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
        let tc = fake_home.path().join(".rustup").join("toolchains");
        let stable_bin = tc.join("stable-aarch64").join("bin");
        let pinned_bin = tc.join("1.88.0-aarch64").join("bin");
        let nightly_bin = tc.join("nightly-aarch64").join("bin");
        for dir in [&stable_bin, &pinned_bin, &nightly_bin] {
            std::fs::create_dir_all(dir)?;
        }
        // Duplicate symlinks (both `stable` and a non-stable alias) to the same canonical bin.
        symlink(tc.join("stable-aarch64"), tc.join("stable"))?;
        symlink(tc.join("stable-aarch64"), tc.join("custom-alias"))?;
        // Symlink pointing into transient `/tmp` (or `/var/folders`) must be rejected.
        let transient = tempfile::tempdir()?;
        std::fs::create_dir_all(tc.join("stable-poisoned"))?;
        symlink(transient.path(), tc.join("stable-poisoned").join("bin"))?;
        // Broken symlink must be skipped cleanly.
        std::fs::create_dir_all(tc.join("dangling"))?;
        symlink(
            fake_home.path().join("missing-bin"),
            tc.join("dangling").join("bin"),
        )?;

        let canon = |p: &Path| -> R<String> {
            Ok(std::fs::canonicalize(p)?.to_string_lossy().into_owned())
        };
        assert_eq!(
            rustup_toolchain_bins(fake_home.path()),
            vec![
                canon(&stable_bin)?,
                canon(&pinned_bin)?,
                canon(&nightly_bin)?,
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn off_mode_runs_in_cwd_with_extra_env() -> R {
        let tmp = tempfile::tempdir()?;
        let p = policy(SandboxMode::Off, "", false);
        let env = BTreeMap::from([("SWARM_TEST_VAR".to_owned(), "hello world".to_owned())]);
        let args = strs(&["-c", r#"printf '%s|%s' "$SWARM_TEST_VAR" "$(pwd -P)""#]);
        let mut prepared = build_sandboxed_command(&p, "sh", &args, tmp.path(), &env)?;
        assert_eq!(prepared.backend, ResolvedSandboxBackend::Off);
        assert!(prepared.profile_guard.is_none());
        let out = prepared.command.output().await?;
        assert!(out.status.success(), "{out:?}");
        let expected = format!(
            "hello world|{}",
            std::fs::canonicalize(tmp.path())?.display()
        );
        assert_eq!(String::from_utf8(out.stdout)?, expected);
        Ok(())
    }

    #[tokio::test]
    async fn relative_program_path_resolves_against_cwd() -> R {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir()?;
        let script = tmp.path().join("tool.sh");
        std::fs::write(&script, "#!/bin/sh\nprintf ok\n")?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
        let p = policy(SandboxMode::Off, "", false);
        let mut prepared =
            build_sandboxed_command(&p, "./tool.sh", &[], tmp.path(), &BTreeMap::new())?;
        let out = prepared.command.output().await?;
        assert_eq!(out.stdout, b"ok");
        Ok(())
    }

    async fn spawn_with_grandchild(cmd_dir: &Path) -> R<(ManagedChild, u32)> {
        let p = policy(SandboxMode::Off, "", false);
        let args = strs(&["-c", "sleep 30 & echo $!; wait"]);
        let mut prepared = build_sandboxed_command(&p, "sh", &args, cmd_dir, &BTreeMap::new())?;
        prepared.command.stdout(Stdio::piped()).stdin(Stdio::null());
        let mut child = ManagedChild::spawn(&mut prepared.command)?;
        let stdout = child.child_mut().stdout.take().ok_or("no stdout")?;
        let mut line = String::new();
        BufReader::new(stdout).read_line(&mut line).await?;
        Ok((child, line.trim().parse()?))
    }

    async fn is_alive(pid: u32) -> R<bool> {
        let status = tokio::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(Stdio::null())
            .status()
            .await?;
        Ok(status.success())
    }

    async fn wait_until_dead(pid: u32) -> R<bool> {
        for _ in 0..100 {
            if !is_alive(pid).await? {
                return Ok(true);
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        Ok(false)
    }

    #[tokio::test]
    async fn terminate_kills_the_whole_process_tree() -> R {
        let tmp = tempfile::tempdir()?;
        let (mut child, grandchild) = spawn_with_grandchild(tmp.path()).await?;
        assert!(is_alive(grandchild).await?);
        child.terminate().await?;
        assert!(child.id().is_none(), "child must be reaped");
        assert!(
            wait_until_dead(grandchild).await?,
            "grandchild {grandchild} survived"
        );
        // Terminating an already-reaped child is a no-op.
        child.terminate().await?;
        Ok(())
    }

    #[tokio::test]
    async fn dropping_a_running_managed_child_kills_its_tree() -> R {
        let tmp = tempfile::tempdir()?;
        let (child, grandchild) = spawn_with_grandchild(tmp.path()).await?;
        drop(child);
        assert!(
            wait_until_dead(grandchild).await?,
            "grandchild {grandchild} survived"
        );
        Ok(())
    }

    #[tokio::test]
    async fn wait_reaps_grandchildren_left_in_the_group() -> R {
        let p = policy(SandboxMode::Off, "", false);
        let tmp = tempfile::tempdir()?;
        let args = strs(&["-c", "sleep 30 >/dev/null 2>&1 & echo $!"]);
        let mut prepared = build_sandboxed_command(&p, "sh", &args, tmp.path(), &BTreeMap::new())?;
        prepared.command.stdout(Stdio::piped()).stdin(Stdio::null());
        let mut child = ManagedChild::spawn(&mut prepared.command)?;
        let stdout = child.child_mut().stdout.take().ok_or("no stdout")?;
        let mut line = String::new();
        BufReader::new(stdout).read_line(&mut line).await?;
        let grandchild: u32 = line.trim().parse()?;
        assert!(child.wait().await?.success());
        assert!(
            wait_until_dead(grandchild).await?,
            "grandchild {grandchild} outlived wait()"
        );
        Ok(())
    }

    #[tokio::test]
    async fn managed_child_reports_exit_status() -> R {
        let mut cmd = swarm_sandbox::platform::command_with_path("sh");
        cmd.args(["-c", "exit 3"]);
        let mut child = ManagedChild::spawn(&mut cmd)?;
        assert_eq!(child.wait().await?.code(), Some(3));
        let mut missing = tokio::process::Command::new("/nonexistent-swarm/bin");
        let res = ManagedChild::spawn(&mut missing);
        assert!(matches!(res, Err(SandboxError::SpawnFailed(_))), "{res:?}");
        Ok(())
    }
}
