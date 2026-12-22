//! Pure rendering tests for Linux Bubblewrap arguments (run on every host).

use std::path::{Path, PathBuf};

use swarm_core::types::SandboxMode;
use swarm_sandbox::SandboxError;
use swarm_sandbox::bwrap::render_bwrap_args;

use crate::support::{R, has_seq, path_str, policy, strs};

const WT: &str = "/nonexistent-swarm/work/tree";
const CWD: &str = "/nonexistent-swarm/work/tree/sub";

fn render(p: &swarm_core::types::SandboxPolicy, caches: &[PathBuf]) -> R<Vec<String>> {
    let args = strs(&["-c", "echo 'multi\nline'"]);
    Ok(render_bwrap_args(
        p,
        caches,
        "/bin/sh",
        &args,
        Path::new(CWD),
    )?)
}

#[test]
fn base_mounts_then_writable_worktree_then_program_after_separator() -> R {
    let out = render(&policy(SandboxMode::Enforced, WT, false), &[])?;
    let head = strs(&[
        "--die-with-parent",
        "--ro-bind",
        "/",
        "/",
        "--dev",
        "/dev",
        "--proc",
        "/proc",
        "--tmpfs",
        "/tmp",
    ]);
    assert_eq!(out.get(..head.len()), Some(head.as_slice()), "{out:?}");
    assert!(has_seq(&out, &["--bind", WT, WT]), "{out:?}");
    let tail = ["--chdir", CWD, "--", "/bin/sh", "-c", "echo 'multi\nline'"];
    assert!(out.ends_with(&strs(&tail)), "{out:?}");
    assert_eq!(out.iter().filter(|a| *a == "--").count(), 1);
    Ok(())
}

#[test]
fn read_only_binds_worktree_read_only_and_skips_caches() -> R {
    let cache = tempfile::tempdir()?;
    let cache_s = path_str(cache.path())?;
    let mut p = policy(SandboxMode::Enforced, WT, true);
    p.extra_writable_caches = vec![cache_s.clone()];
    let out = render(&p, &[cache.path().to_path_buf()])?;
    assert!(has_seq(&out, &["--ro-bind", WT, WT]), "{out:?}");
    assert!(!out.iter().any(|a| a == "--bind"), "{out:?}");
    assert!(!out.contains(&cache_s));
    Ok(())
}

#[test]
fn git_pointer_is_rebound_read_only_and_session_paths_writable() -> R {
    let tmp = tempfile::tempdir()?;
    let wt = path_str(tmp.path())?;
    let git = tmp.path().join(".git");
    std::fs::write(&git, "gitdir: /elsewhere\n")?;
    let git = path_str(&git)?;
    let session = tmp.path().join("sessions");
    std::fs::create_dir(&session)?;
    let session = path_str(&session)?;
    let mut p = policy(SandboxMode::Enforced, &wt, true);
    let login = tmp.path().join("auth.json");
    std::fs::write(&login, "")?;
    let login = path_str(&login)?;
    p.writable_session_dirs = vec![
        session.clone(),
        login.clone(),
        "/nonexistent-swarm/s".to_owned(),
    ];
    let out = render(&p, &[])?;
    assert!(
        has_seq(&out, &["--ro-bind", &wt, &wt, "--ro-bind", &git, &git]),
        "{out:?}"
    );
    assert!(has_seq(&out, &["--bind", &session, &session]), "{out:?}");
    assert!(has_seq(&out, &["--bind", &login, &login]), "{out:?}");
    assert!(!out.iter().any(|a| a == "/nonexistent-swarm/s"), "{out:?}");
    p.read_only = false;
    let out = render(&p, &[])?;
    assert!(
        has_seq(&out, &["--bind", &wt, &wt, "--ro-bind", &git, &git]),
        "{out:?}"
    );
    Ok(())
}

#[test]
fn only_existing_caches_are_bound_writable() -> R {
    let cache = tempfile::tempdir()?;
    let cache_s = path_str(cache.path())?;
    let mut p = policy(SandboxMode::Enforced, WT, false);
    p.extra_writable_caches = vec!["/nonexistent-swarm/extra".to_owned()];
    let out = render(&p, &[cache.path().to_path_buf()])?;
    assert!(has_seq(&out, &["--bind", &cache_s, &cache_s]), "{out:?}");
    assert!(
        !out.iter().any(|a| a.contains("/nonexistent-swarm/extra")),
        "{out:?}"
    );
    Ok(())
}

#[test]
fn denied_paths_are_masked_after_binds_and_missing_ones_skipped() -> R {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().join(".git");
    let file = tmp.path().join("secret.txt");
    std::fs::create_dir(&dir)?;
    std::fs::write(&file, "s3cret")?;
    let own = dir.join("own.json");
    std::fs::write(&own, "mine")?;
    let (dir_c, file_c) = (std::fs::canonicalize(&dir)?, std::fs::canonicalize(&file)?);
    let (dir_s, file_s) = (path_str(&dir_c)?, path_str(&file_c)?);
    let own_s = path_str(&std::fs::canonicalize(&own)?)?;
    let mut p = policy(SandboxMode::Enforced, WT, false);
    p.denied_read_paths = vec![
        path_str(&dir)?,
        path_str(&file)?,
        "/nonexistent-swarm/missing".to_owned(),
    ];
    p.allowed_read_paths = vec![path_str(&own)?, "/nonexistent-swarm/own".to_owned()];
    let out = render(&p, &[])?;
    let at = |seq: &[&str]| {
        out.windows(seq.len())
            .position(|w| w.iter().zip(seq).all(|(a, b)| a == b))
    };
    let tmpfs = at(&["--tmpfs", &dir_s]).ok_or("no tmpfs mask")?;
    let reopened = at(&["--ro-bind", &own_s, &own_s]).ok_or("own file not re-bound")?;
    let remount = at(&["--remount-ro", &dir_s]).ok_or("no remount")?;
    assert!(tmpfs < reopened && reopened < remount, "{out:?}");
    assert!(
        has_seq(&out, &["--ro-bind", "/dev/null", &file_s]),
        "{out:?}"
    );
    assert!(!out.iter().any(|a| a.contains("missing")), "{out:?}");
    let bind = out.iter().position(|a| a == "--bind").ok_or("no bind")?;
    let mask = out.iter().position(|a| *a == dir_s).ok_or("no mask")?;
    assert!(bind < mask, "masks must follow binds: {out:?}");
    Ok(())
}

#[test]
fn nul_bytes_and_relative_paths_are_rejected() {
    let p = policy(SandboxMode::Enforced, WT, false);
    let cwd = Path::new(CWD);
    let cases = [
        render_bwrap_args(&p, &[], "", &[], cwd),
        render_bwrap_args(&p, &[], "/bin/s\0h", &[], cwd),
        render_bwrap_args(&p, &[], "/bin/sh", &strs(&["a\0b"]), cwd),
        render_bwrap_args(&p, &[], "/bin/sh", &[], Path::new("relative")),
        render_bwrap_args(
            &policy(SandboxMode::Enforced, "/w\0t", false),
            &[],
            "/bin/sh",
            &[],
            cwd,
        ),
        render_bwrap_args(
            &policy(SandboxMode::Enforced, "", false),
            &[],
            "/bin/sh",
            &[],
            cwd,
        ),
    ];
    for (idx, res) in cases.into_iter().enumerate() {
        assert!(
            matches!(res, Err(SandboxError::InvalidPolicy(_))),
            "case {idx}: {res:?}"
        );
    }
}

#[test]
fn declared_env_path_inside_writable_cache_is_rebound_read_only() -> R {
    let tmp = tempfile::tempdir()?;
    let cache = tmp.path().join("cache");
    let bin_dir = cache.join("tools/bin");
    std::fs::create_dir_all(&bin_dir)?;
    let cache_c = std::fs::canonicalize(&cache)?;
    let bin_c = std::fs::canonicalize(&bin_dir)?;
    let cache_s = path_str(&cache_c)?;
    let bin_s = path_str(&bin_c)?;
    let mut p = policy(SandboxMode::Enforced, WT, false);
    p.extra_writable_caches = vec![cache_s.clone()];
    let args = strs(&["-c", "true"]);
    let out = swarm_sandbox::bwrap::render_bwrap_args_with_path(
        &p,
        &[],
        &bin_s,
        "/bin/sh",
        &args,
        Path::new(CWD),
    )?;
    assert!(has_seq(&out, &["--bind", &cache_s, &cache_s]), "{out:?}");
    assert!(has_seq(&out, &["--ro-bind", &bin_s, &bin_s]), "{out:?}");
    Ok(())
}

#[test]
fn runtime_scratch_root_is_bound_read_only_after_tmpfs() -> R {
    let subdir = swarm_sandbox::platform::create_runtime_scratch_dir("bwrap-test")?;
    let scratch = swarm_sandbox::platform::runtime_scratch_root();
    let scratch_s = path_str(&scratch)?;
    let out = render(&policy(SandboxMode::Enforced, WT, false), &[]);
    let _ = std::fs::remove_dir_all(&subdir);
    let out = out?;
    let at = |seq: &[&str]| {
        out.windows(seq.len())
            .position(|w| w.iter().zip(seq).all(|(a, b)| a == b))
    };
    let tmpfs = at(&["--tmpfs", "/tmp"]).ok_or("no /tmp tmpfs")?;
    let ro = at(&["--ro-bind", &scratch_s, &scratch_s])
        .ok_or("runtime_scratch_root not bound read-only")?;
    assert!(tmpfs < ro, "{out:?}");
    assert!(
        !has_seq(&out, &["--bind", &scratch_s, &scratch_s]),
        "{out:?}"
    );
    Ok(())
}
