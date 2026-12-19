//! Pure rendering tests for the macOS Seatbelt profile (run on every host).

use std::path::PathBuf;

use swarm_core::types::SandboxMode;
use swarm_sandbox::SandboxError;
use swarm_sandbox::seatbelt::render_seatbelt_profile;

use crate::support::{R, policy};

const WT: &str = "/nonexistent-swarm/work/tree";

fn caches() -> Vec<PathBuf> {
    vec![PathBuf::from("/nonexistent-swarm/home/.cargo")]
}

#[test]
fn writable_profile_denies_writes_except_devices_temp_worktree_and_caches() -> R {
    let mut p = policy(SandboxMode::Enforced, WT, false);
    p.extra_writable_caches = vec!["/nonexistent-swarm/extra-cache".to_owned()];
    let out = render_seatbelt_profile(&p, &caches())?;
    assert!(out.starts_with("(version 1)\n(allow default)\n(deny file-write*)\n"));
    for needle in [
        r#"(literal "/dev/null")"#,
        r#"(literal "/dev/tty")"#,
        r#"(literal "/dev/urandom")"#,
        r#"(literal "/dev/ptmx")"#,
        r#"(require-all (regex #"^/dev/ttys[0-9]+$") (extension "com.apple.sandbox.pty"))"#,
        r#"(subpath "/dev/fd")"#,
        r#"(subpath "/tmp")"#,
        r#"(subpath "/private/tmp")"#,
        r#"(subpath "/private/var/folders")"#,
        r#"(subpath "/nonexistent-swarm/work/tree")"#,
        r#"(subpath "/nonexistent-swarm/home/.cargo")"#,
        r#"(subpath "/nonexistent-swarm/extra-cache")"#,
        "swarm-sandbox-profiles",
    ] {
        assert!(out.contains(needle), "missing {needle} in\n{out}");
    }
    assert!(
        !out.contains("/dev/pty"),
        "dead-weight BSD /dev/pty* rule must be absent:\n{out}"
    );
    assert!(
        !out.contains("(deny file-read*"),
        "no denied paths, no read rule"
    );
    Ok(())
}

#[test]
fn read_only_profile_omits_worktree_and_cache_write_rules() -> R {
    let mut p = policy(SandboxMode::Enforced, WT, true);
    p.extra_writable_caches = vec!["/nonexistent-swarm/extra-cache".to_owned()];
    let out = render_seatbelt_profile(&p, &caches())?;
    assert!(!out.contains(WT), "{out}");
    assert!(!out.contains(".cargo"), "{out}");
    assert!(!out.contains("extra-cache"), "{out}");
    assert!(out.contains(r#"(literal "/dev/null")"#) && out.contains(r#"(subpath "/tmp")"#));
    for pty in [
        r#"(literal "/dev/ptmx")"#,
        r#"(require-all (regex #"^/dev/ttys[0-9]+$") (extension "com.apple.sandbox.pty"))"#,
    ] {
        assert!(out.contains(pty), "read-only missing {pty} in\n{out}");
    }
    assert!(!out.contains("/dev/pty"), "{out}");
    // A read-only judge may omit the worktree entirely.
    render_seatbelt_profile(&policy(SandboxMode::Enforced, "", true), &[])?;
    Ok(())
}

#[test]
fn git_pointer_scratch_and_session_dirs_are_handled() -> R {
    let mut p = policy(SandboxMode::Enforced, WT, false);
    p.writable_session_dirs = vec!["/nonexistent-swarm/home/.claude/projects".to_owned()];
    let out = render_seatbelt_profile(&p, &caches())?;
    let locked = out.rfind("(deny file-write*").ok_or("no locked block")?;
    let tail = out.get(locked..).ok_or("slice")?;
    assert!(tail.contains(&format!(r#"(subpath "{WT}/.git")"#)), "{out}");
    let scratch = swarm_sandbox::platform::runtime_scratch_root();
    assert!(
        tail.contains(&format!("(subpath \"{}\")", scratch.display())),
        "{out}"
    );
    let session = r#"(subpath "/nonexistent-swarm/home/.claude/projects")"#;
    assert!(
        out.get(..locked).is_some_and(|head| head.contains(session)),
        "{out}"
    );
    // Session dirs stay writable for a read-only (non-blind) turn; nothing else does.
    p.read_only = true;
    let ro = render_seatbelt_profile(&p, &caches())?;
    assert!(ro.contains(session) && !ro.contains(".cargo"), "{ro}");
    Ok(())
}

#[test]
fn denied_read_paths_get_read_and_write_denies_after_the_allows() -> R {
    let mut p = policy(SandboxMode::Enforced, WT, false);
    p.denied_read_paths = vec![
        format!("{WT}/.git"),
        "/nonexistent-swarm/run-dir".to_owned(),
    ];
    let out = render_seatbelt_profile(&p, &[])?;
    let allow = out.find("(allow file-write*").ok_or("no allow block")?;
    let read = out.find("(deny file-read*").ok_or("no read deny")?;
    let write = out.rfind("(deny file-write*").ok_or("no write deny")?;
    assert!(allow < read && read < write, "{out}");
    let tail = out.get(read..).ok_or("slice")?;
    for path in &p.denied_read_paths {
        let rule = format!(r#"(subpath "{path}")"#);
        assert_eq!(
            tail.matches(&rule).count(),
            2,
            "{rule} read+write in\n{out}"
        );
    }
    Ok(())
}

#[test]
fn quotes_and_backslashes_are_escaped() -> R {
    let p = policy(SandboxMode::Enforced, r#"/nonexistent-swarm/a"b\c"#, false);
    let out = render_seatbelt_profile(&p, &[])?;
    assert!(
        out.contains(r#"(subpath "/nonexistent-swarm/a\"b\\c")"#),
        "{out}"
    );
    assert!(!out.contains(r#"a"b"#));
    Ok(())
}

#[test]
fn control_characters_and_relative_paths_are_rejected_everywhere() {
    let bad = [
        "/x\n(allow file-write*)",
        "/x\0y",
        "/x\ry",
        "/x\ty",
        "relative/path",
        "",
    ];
    for raw in bad {
        let mut wt = policy(SandboxMode::Enforced, raw, false);
        let mut denied = policy(SandboxMode::Enforced, WT, false);
        denied.denied_read_paths = vec![raw.to_owned()];
        let mut extra = policy(SandboxMode::Enforced, WT, false);
        extra.extra_writable_caches = vec![raw.to_owned()];
        for (name, p) in [
            ("worktree", &mut wt),
            ("denied", &mut denied),
            ("cache", &mut extra),
        ] {
            let res = render_seatbelt_profile(p, &[]);
            assert!(
                matches!(res, Err(SandboxError::InvalidPolicy(_))),
                "{name} {raw:?} -> {res:?}"
            );
        }
    }
    let res = render_seatbelt_profile(
        &policy(SandboxMode::Enforced, WT, false),
        &[PathBuf::from("/cache\nx")],
    );
    assert!(matches!(res, Err(SandboxError::InvalidPolicy(_))));
}

#[test]
fn existing_paths_also_emit_their_canonical_form() -> R {
    let tmp = tempfile::tempdir()?;
    let real = tmp.path().join("real");
    std::fs::create_dir(&real)?;
    let link = tmp.path().join("link");
    std::os::unix::fs::symlink(&real, &link)?;
    let mut p = policy(SandboxMode::Enforced, WT, false);
    p.denied_read_paths = vec![crate::support::path_str(&link)?];
    let out = render_seatbelt_profile(&p, &[])?;
    let canon = std::fs::canonicalize(&real)?;
    assert!(
        out.contains(&format!("(subpath \"{}\")", link.display())),
        "{out}"
    );
    assert!(
        out.contains(&format!("(subpath \"{}\")", canon.display())),
        "{out}"
    );
    Ok(())
}

#[test]
fn declared_env_path_inside_writable_cache_is_locked_read_only() -> R {
    let mut p = policy(SandboxMode::Enforced, WT, false);
    p.extra_writable_caches = vec!["/nonexistent-swarm/cache".to_owned()];
    let env_bin = "/nonexistent-swarm/cache/tools/bin";
    let out = swarm_sandbox::seatbelt::render_seatbelt_profile_with_path(&p, &[], env_bin)?;
    let locked = out.rfind("(deny file-write*").ok_or("no locked block")?;
    let tail = out.get(locked..).ok_or("slice")?;
    assert!(
        tail.contains(&format!(r#"(subpath "{env_bin}")"#)),
        "declared [env].path inside writable cache must be denied writes:\n{out}"
    );
    Ok(())
}
