//! Runs a test that probes the machine (provider discovery, `gh auth token`, `launchctl`, the
//! default hub home) in a child process with an empty home folder and stand-ins for every agent tool, so it
//! never runs a tool or reads a credential installed on the developer's machine.
//!
//! Use it as the first line of the test, with the test's full name as `cargo test` prints it:
//!
//! ```ignore
//! if !isolated::rerun("pdd_advisor_hub::inv_a10_driver_multimodal_delivery") { return; }
//! ```

#![allow(
    clippy::expect_used,
    reason = "test set-up fails loudly with the reason"
)]

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

const CHILD: &str = "SWARM_RUNNER_TEST_ISOLATED";

/// Tools the code looks for by name. Each stand-in prints nothing and exits 1, so it reads as
/// installed but not signed in.
const STAND_INS: &[&str] = &[
    "omp",
    "claude",
    "agy",
    "antigravity",
    "gemini",
    "codex",
    "codex-acp",
    "pi",
    "opencode",
    "gh",
    "launchctl",
];

/// Returns true inside the child: run the test body. In the parent it runs the named test in the
/// child, fails if the child fails, and returns false: the parent then returns at once.
pub(crate) fn rerun(test: &str) -> bool {
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let home = tempfile::TempDir::new().expect("temp home");
    let out = Command::new(std::env::current_exe().expect("test binary"))
        .args([test, "--exact", "--test-threads=1", "--nocapture"])
        .env_clear()
        .envs(environment(home.path()))
        .env(CHILD, "1")
        .output()
        .expect("run isolated child");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "isolated run of `{test}` failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    false
}

/// The whole environment of a process that must not see this machine: `home` as its home folder,
/// a stand-in for every agent tool first on PATH, and the temp folder. Use it after `env_clear()`.
/// ponytail: assumes macOS, where none of the stand-in names exist in `/usr/bin` or `/bin` except
/// `launchctl`; the code moves `$HOME/.local/bin` behind those two when it looks for agent tools.
pub(crate) fn environment(home: &Path) -> Vec<(OsString, OsString)> {
    // The code also searches `$HOME/.local/bin` before the Homebrew folders it always adds.
    let bin = home.join(".local/bin");
    fs::create_dir_all(&bin).expect("mkdir stand-in bin");
    for tool in STAND_INS {
        let path = bin.join(tool);
        fs::write(&path, "#!/bin/sh\nexit 1\n").expect("write stand-in");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod stand-in");
    }
    let path = format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", bin.display());
    let mut env: Vec<(OsString, OsString)> =
        vec![("HOME".into(), home.into()), ("PATH".into(), path.into())];
    for keep in ["TMPDIR", "RUST_BACKTRACE"] {
        if let Some(val) = std::env::var_os(keep) {
            env.push((keep.into(), val));
        }
    }
    env
}
