//! macOS Seatbelt (`sandbox-exec`) profile rendering and temp-profile lifetime.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use swarm_core::types::SandboxPolicy;

use crate::error::SandboxError;
use crate::platform::runtime_scratch_root;
use crate::policy::{
    allowed_paths, cache_roots, check_path, denied_paths, protected_bin_dirs, session_dirs,
    with_canonical, worktree,
};

const DEV_LITERALS: [&str; 6] = [
    "/dev/null",
    "/dev/ptmx",
    "/dev/tty",
    "/dev/zero",
    "/dev/urandom",
    "/dev/dtracehelper",
];
/// PTY slave device nodes (`script`, `expect`, interactive CLIs) allocated by this sandboxed
/// process through `/dev/ptmx`; `com.apple.sandbox.pty` keeps foreign user terminals unwritable.
const PTY_SLAVE_RULE: &str =
    r#"(require-all (regex #"^/dev/ttys[0-9]+$") (extension "com.apple.sandbox.pty"))"#;
const TEMP_ROOTS: [&str; 4] = ["/dev/fd", "/tmp", "/private/tmp", "/private/var/folders"];

/// Renders an SBPL profile: `(allow default)` with every file write denied except the device
/// nodes (including `/dev/ptmx` and own-allocated `/dev/ttys*` PTY slaves gated on
/// `com.apple.sandbox.pty`), temp roots (`/tmp`, `/private/tmp`, `/private/var/folders`,
/// `$TMPDIR`), `writable_session_dirs`, and, unless `read_only`, the worktree and cache roots.
/// Login-`PATH` dirs inside caches, `<worktree>/.git` (file or directory), the hub's runtime
/// scratch root, and the profile directory itself stay unwritable. Each `denied_read_paths` entry
/// gets trailing `(deny file-read*)` and `(deny file-write*)` rules (raw and canonical), which
/// override the earlier allows because later SBPL rules win. Each `allowed_read_paths` file then
/// gets a final `(allow file-read*)` literal, so one file inside a denied directory stays
/// readable.
///
/// Paths must be absolute and free of control characters (`InvalidPolicy` otherwise); `\` and
/// `"` are escaped inside SBPL strings.
pub fn render_seatbelt_profile(
    policy: &SandboxPolicy,
    default_caches: &[PathBuf],
) -> Result<String, SandboxError> {
    render_seatbelt_profile_with_path(policy, default_caches, "")
}

/// Like [`render_seatbelt_profile`], also protecting any directory in `extra_path_env` (such as
/// owner `[env].path`) that sits inside a writable cache root.
pub fn render_seatbelt_profile_with_path(
    policy: &SandboxPolicy,
    default_caches: &[PathBuf],
    extra_path_env: &str,
) -> Result<String, SandboxError> {
    let worktree = worktree(policy)?;
    let caches = cache_roots(policy, default_caches)?;
    let denied = denied_paths(policy)?;
    let sessions = session_dirs(policy)?;

    let mut allow: Vec<String> = DEV_LITERALS.iter().map(|p| literal(p)).collect();
    allow.push(PTY_SLAVE_RULE.to_owned());
    allow.extend(TEMP_ROOTS.iter().map(|p| subpath(Path::new(p))));
    if let Some(tmp) = std::env::var("TMPDIR")
        .ok()
        .filter(|t| !crate::platform::is_transient_temp_dir(t))
        && let Ok(tmp) = check_path("TMPDIR", &tmp)
    {
        allow.extend(with_canonical(&tmp).iter().map(|p| subpath(p)));
    }
    if !policy.read_only {
        let roots = worktree.iter().chain(&caches);
        allow.extend(roots.flat_map(|r| with_canonical(r)).map(|p| subpath(&p)));
    }
    allow.extend(
        sessions
            .iter()
            .flat_map(|r| with_canonical(r))
            .map(|p| subpath(&p)),
    );

    let mut locked: Vec<PathBuf> = with_canonical(&crate::platform::durable_temp_dir())
        .into_iter()
        .map(|t| t.join(PROFILE_DIR_NAME))
        .collect();
    locked.push(runtime_scratch_root());
    // A builder must never swap the worktree's `.git` pointer for one that runs hub-side code.
    if !policy.read_only {
        locked.extend(worktree.iter().map(|wt| wt.join(".git")));
    }
    locked.extend(protected_bin_dirs(&caches, extra_path_env));
    let locked: Vec<String> = locked
        .iter()
        .filter(|p| !p.to_string_lossy().chars().any(char::is_control))
        .flat_map(|p| with_canonical(p))
        .map(|p| subpath(&p))
        .collect();
    let denied: Vec<String> = denied
        .iter()
        .flat_map(|p| with_canonical(p))
        .map(|p| subpath(&p))
        .collect();
    let readable: Vec<String> = allowed_paths(policy)?
        .iter()
        .flat_map(|p| with_canonical(p))
        .map(|p| literal(&p.to_string_lossy()))
        .collect();

    let mut out = String::from("(version 1)\n(allow default)\n(deny file-write*)\n");
    // An SBPL rule with no filters matches everything, so empty groups are never emitted.
    for (action, filters) in [
        ("allow file-write*", &allow),
        ("deny file-write*", &locked),
        ("deny file-read*", &denied),
        ("deny file-write*", &denied),
        ("allow file-read*", &readable),
    ] {
        if !filters.is_empty() {
            let _ = writeln!(out, "({action}\n    {})", filters.join("\n    "));
        }
    }
    Ok(out)
}

fn escape(raw: &str) -> String {
    raw.replace('\\', "\\\\").replace('"', "\\\"")
}

fn literal(path: &str) -> String {
    format!("(literal \"{}\")", escape(path))
}

fn subpath(path: &Path) -> String {
    format!("(subpath \"{}\")", escape(&path.to_string_lossy()))
}

const PROFILE_DIR_NAME: &str = "swarm-sandbox-profiles";

/// Owns a rendered `.sb` profile on disk and removes it (best effort) on drop.
///
/// Profiles live in `$TMPDIR/swarm-sandbox-profiles/`, a directory every rendered profile
/// denies writes to, so one sandboxed child cannot rewrite another's pending profile.
#[derive(Debug)]
pub struct TempProfileGuard {
    path: PathBuf,
}

impl TempProfileGuard {
    /// Location of the profile file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Writes `profile` to a fresh `0600` file created with `O_EXCL` in the profile directory.
    #[cfg(target_os = "macos")]
    pub(crate) fn write(profile: &str) -> Result<Self, SandboxError> {
        use std::io::Write as _;
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);

        let dir = crate::platform::durable_temp_dir().join(PROFILE_DIR_NAME);
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Err(err) if err.kind() != std::io::ErrorKind::AlreadyExists => return Err(err.into()),
            _ => {}
        }
        if !std::fs::symlink_metadata(&dir)?.is_dir() {
            return Err(SandboxError::SandboxUnavailable(format!(
                "profile directory is not a real directory: {}",
                dir.display()
            )));
        }
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("{}-{nanos}-{seq}.sb", std::process::id()));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        let guard = Self { path };
        file.write_all(profile.as_bytes())?;
        Ok(guard)
    }
}

impl Drop for TempProfileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}
