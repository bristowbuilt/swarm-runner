//! Cross-platform runtime helpers for home directory resolution, `PATH` augmentation,
//! executable lookup, background subprocess hygiene (`CREATE_NO_WINDOW` + `.cmd`/`.bat`),
//! and Windows-safe atomic file replacement.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use uuid::Uuid;

use crate::core::providers::windows_executable_candidates;
use crate::core::service::augment_path_for_platform;

#[path = "win_cmd_shim.rs"]
pub mod win_cmd_shim;
#[path = "win_compat.rs"]
pub(crate) mod win_compat;
pub use win_compat::{canonicalize, shell_program};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Returns the current user's home directory.
///
/// On Windows, checks `USERPROFILE` first, then `HOME`, then `HOMEDRIVE` + `HOMEPATH`.
/// On Unix, checks `HOME`.
pub fn user_home_dir() -> Option<PathBuf> {
    user_home_dir_from_env(
        cfg!(windows),
        std::env::var_os("USERPROFILE").as_deref(),
        std::env::var_os("HOME").as_deref(),
        std::env::var_os("HOMEDRIVE").as_deref(),
        std::env::var_os("HOMEPATH").as_deref(),
    )
}

fn user_home_dir_from_env(
    is_windows: bool,
    userprofile: Option<&OsStr>,
    home: Option<&OsStr>,
    homedrive: Option<&OsStr>,
    homepath: Option<&OsStr>,
) -> Option<PathBuf> {
    let non_empty = |val: Option<&OsStr>| -> Option<PathBuf> {
        let raw = val?;
        if raw.to_string_lossy().trim().is_empty() {
            None
        } else {
            Some(PathBuf::from(raw))
        }
    };

    if is_windows {
        if let Some(dir) = non_empty(userprofile).or_else(|| non_empty(home)) {
            return Some(dir);
        }
        if let (Some(drive), Some(path)) = (homedrive, homepath) {
            let mut combined = drive.to_os_string();
            combined.push(path);
            if !combined.to_string_lossy().trim().is_empty() {
                return Some(PathBuf::from(combined));
            }
        }
        None
    } else {
        non_empty(home)
    }
}

#[cfg(windows)]
fn windows_env_dir(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|v| !v.to_string_lossy().trim().is_empty())
        .map(PathBuf::from)
}

#[cfg(not(windows))]
fn windows_env_dir(_key: &str) -> Option<PathBuf> {
    None
}

/// Returns `%APPDATA%` on Windows when set and non-empty, or `None` on non-Windows platforms.
pub fn user_appdata_dir() -> Option<PathBuf> {
    windows_env_dir("APPDATA")
}

/// Returns `%LOCALAPPDATA%` on Windows when set and non-empty, or `None` on non-Windows platforms.
pub fn user_local_appdata_dir() -> Option<PathBuf> {
    windows_env_dir("LOCALAPPDATA")
}

/// Pure-inputs helper that augments `PATH` for the requested platform, including
/// `%APPDATA%\npm`, Node (`<ProgramFiles>\nodejs`), and Git (`<ProgramFiles>\Git\cmd`) on Windows.
pub fn augment_path_with_windows_appdata(
    current_path: &str,
    home_dir: Option<&str>,
    appdata_dir: Option<&str>,
    is_windows: bool,
) -> String {
    augment_path_with_windows_dirs(current_path, home_dir, appdata_dir, None, is_windows)
}

fn augment_path_with_windows_dirs(
    current_path: &str,
    home_dir: Option<&str>,
    appdata_dir: Option<&str>,
    program_files: Option<&str>,
    is_windows: bool,
) -> String {
    if !is_windows {
        return match home_dir.map(str::trim).filter(|s| !s.is_empty()) {
            Some(home) => augment_path_for_platform(current_path, home, false),
            None => current_path.to_owned(),
        };
    }
    let pf = program_files
        .map(|s| s.trim().trim_end_matches(['\\', '/']))
        .filter(|s| !s.is_empty())
        .unwrap_or(r"C:\Program Files");
    let mut parts: Vec<String> = Vec::new();
    if !current_path.trim().is_empty() {
        parts.push(current_path.to_owned());
    }
    if let Some(appdata) = appdata_dir.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(format!(r"{}\npm", appdata.trim_end_matches(['\\', '/'])));
    }
    parts.push(format!(r"{pf}\nodejs"));
    parts.push(format!(r"{pf}\Git\cmd"));
    augment_path_for_platform(&parts.join(";"), home_dir.unwrap_or(""), true)
}

/// Augments `current_path` for the host OS using [`user_home_dir`] and (on Windows)
/// `%APPDATA%\npm` and `%ProgramFiles%` (Node, Git).
pub fn augment_path_for_current_platform(current_path: &str) -> String {
    let home = user_home_dir();
    let appdata = user_appdata_dir();
    let pf = windows_env_dir("ProgramFiles").or_else(|| windows_env_dir("PROGRAMFILES"));
    let home_str = home.as_ref().map(|p| p.to_string_lossy());
    let appdata_str = appdata.as_ref().map(|p| p.to_string_lossy());
    let pf_str = pf.as_ref().map(|p| p.to_string_lossy());
    augment_path_with_windows_dirs(
        current_path,
        home_str.as_deref(),
        appdata_str.as_deref(),
        pf_str.as_deref(),
        cfg!(windows),
    )
}

/// Applies augmented Windows `PATH` (Node, Git, npm, Cargo, Bun) and default `PATHEXT` to `cmd`.
pub fn apply_windows_shell_env(cmd: &mut std::process::Command) {
    #[cfg(windows)]
    {
        const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD;.VBS;.VBE;.JS;.JSE;.WSF;.WSH;.MSC";
        let mut path =
            augment_path_for_current_platform(&std::env::var("PATH").unwrap_or_default());
        // Put the shell's own tools first, as Git Bash does: otherwise `grep`/`head` are missing
        // and a script's `#!/usr/bin/env bash` finds System32's WSL `bash.exe` before Git's.
        let sh = shell_program();
        let sh = if sh.is_absolute() {
            Some(sh)
        } else {
            find_executable_in_path("sh", &[])
        };
        if let Some(dir) = sh.as_deref().and_then(Path::parent) {
            path = format!("{};{path}", dir.display());
        }
        if !path.is_empty() {
            cmd.env("PATH", path);
        }
        if std::env::var_os("PATHEXT").is_none_or(|v| v.to_string_lossy().trim().is_empty()) {
            cmd.env("PATHEXT", DEFAULT_PATHEXT);
        }
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

/// Returns true when `path` is a regular executable file on this platform.
#[cfg(unix)]
pub fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
}

/// Returns true when `path` is a regular file on non-Unix platforms.
#[cfg(not(unix))]
pub fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

/// Searches `dirs` for an executable matching `name`, expanding Windows `PATHEXT` when `is_windows`.
pub fn find_executable_in_dirs(
    name: &str,
    dirs: &[PathBuf],
    pathext: Option<&str>,
    is_windows: bool,
) -> Option<PathBuf> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    if is_windows {
        let candidates = windows_executable_candidates(trimmed, pathext);
        dirs.iter().find_map(|dir| {
            candidates
                .iter()
                .map(|c| dir.join(c))
                .find(|cand| cand.is_file())
        })
    } else {
        dirs.iter()
            .map(|dir| dir.join(trimmed))
            .find(|cand| is_executable_file(cand))
    }
}

/// Locates an executable across explicit `extra_candidates` and the host's augmented `PATH`.
pub fn find_executable_in_path(name: &str, extra_candidates: &[PathBuf]) -> Option<PathBuf> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    let pathext = cfg!(windows)
        .then(|| std::env::var("PATHEXT").ok())
        .flatten();
    if let Some(found) = extra_candidates
        .iter()
        .find_map(|cand| check_explicit_candidate(cand, pathext.as_deref()))
    {
        return Some(found);
    }
    if (trimmed.contains('/') || trimmed.contains('\\'))
        && let Some(found) = check_explicit_candidate(Path::new(trimmed), pathext.as_deref())
    {
        return Some(found);
    }
    let current_path = std::env::var("PATH").unwrap_or_default();
    let search_path = augment_path_for_current_platform(&current_path);
    let path_dirs: Vec<PathBuf> = std::env::split_paths(&search_path).collect();
    if let Some(found) =
        find_executable_in_dirs(trimmed, &path_dirs, pathext.as_deref(), cfg!(windows))
    {
        return Some(found);
    }
    #[cfg(windows)]
    {
        let fallback_dirs = windows_fallback_dirs(&path_dirs);
        find_executable_in_dirs(trimmed, &fallback_dirs, pathext.as_deref(), true)
    }
    #[cfg(not(windows))]
    {
        None
    }
}

fn check_explicit_candidate(cand: &Path, pathext: Option<&str>) -> Option<PathBuf> {
    if cfg!(windows) {
        if let (Some(parent), Some(file_name)) =
            (cand.parent(), cand.file_name().and_then(OsStr::to_str))
            && let Some(full) = windows_executable_candidates(file_name, pathext)
                .into_iter()
                .map(|expanded| parent.join(expanded))
                .find(|full| full.is_file())
        {
            return Some(full);
        }
        cand.is_file().then(|| cand.to_path_buf())
    } else {
        is_executable_file(cand).then(|| cand.to_path_buf())
    }
}

#[cfg(windows)]
fn windows_fallback_dirs(already_searched: &[PathBuf]) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut push_unique = |candidate: PathBuf| {
        let cand_str = candidate.to_string_lossy().into_owned();
        let seen = |list: &[PathBuf]| {
            list.iter()
                .any(|e| e.to_string_lossy().eq_ignore_ascii_case(&cand_str))
        };
        if !cand_str.trim().is_empty() && !seen(already_searched) && !seen(&dirs) {
            dirs.push(candidate);
        }
    };
    if let Some(appdata) = user_appdata_dir() {
        push_unique(appdata.join("npm"));
    }
    if let Some(local_appdata) = user_local_appdata_dir() {
        let programs = local_appdata.join("Programs");
        push_unique(programs.clone());
        for entry in fs::read_dir(&programs).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                push_unique(path.clone());
                for sub in ["cmd", "bin"] {
                    let nested = path.join(sub);
                    if nested.is_dir() {
                        push_unique(nested);
                    }
                }
            }
        }
    }
    if let Some(home) = user_home_dir() {
        for rel in [".cargo/bin", ".bun/bin", ".local/bin"] {
            push_unique(home.join(rel));
        }
    }
    dirs
}

/// Resolves a CLI program name or path for execution, returning `(program, prefix_args)`.
/// On Windows, resolves via `PATHEXT` and unwraps npm `.cmd`/`.bat` shims to `.exe` or `node <script>`.
#[cfg(not(windows))]
pub fn resolve_command_for_execution(program: &OsStr) -> (PathBuf, Vec<OsString>) {
    (PathBuf::from(program), Vec::new())
}

#[cfg(windows)]
pub fn resolve_command_for_execution(program: &OsStr) -> (PathBuf, Vec<OsString>) {
    let resolved = program
        .to_str()
        .map(str::trim)
        .filter(|s| {
            !s.is_empty() && ((!s.contains('/') && !s.contains('\\')) || !Path::new(s).is_file())
        })
        .and_then(|s| find_executable_in_path(s, &[]))
        .unwrap_or_else(|| PathBuf::from(program));
    win_cmd_shim::resolve_windows_cmd_shim(&resolved, || find_executable_in_path("node", &[]))
        .unwrap_or((resolved, Vec::new()))
}

/// Configures a background `std::process::Command` so it does not flash a console window on Windows.
pub fn configure_background_command(cmd: &mut std::process::Command) -> &mut std::process::Command {
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(cmd, CREATE_NO_WINDOW);
    cmd
}

/// Configures a background `tokio::process::Command` so it does not flash a console window on Windows.
pub fn configure_background_tokio_command(
    cmd: &mut tokio::process::Command,
) -> &mut tokio::process::Command {
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

/// Formats a spawn failure message naming both `program` and `resolved_path`
/// (`failed to spawn <program> (resolved: <path>): <err>`) without masking OS error details.
pub fn format_spawn_error(program: &str, resolved_path: &Path, err: &std::io::Error) -> String {
    format!(
        "failed to spawn {program} (resolved: {}): {err}",
        resolved_path.display()
    )
}

/// Builds a background `std::process::Command` with Windows `PATHEXT`/`.cmd`/`.bat` shim
/// unwrapping and `CREATE_NO_WINDOW` applied.
pub fn background_std_command<S: AsRef<OsStr>>(program: S) -> std::process::Command {
    let (exec_program, prefix_args) = resolve_command_for_execution(program.as_ref());
    let mut cmd = std::process::Command::new(exec_program);
    cmd.args(prefix_args);
    configure_background_command(&mut cmd);
    cmd
}

/// Builds a background `tokio::process::Command` with Windows `PATHEXT`/`.cmd`/`.bat` shim
/// unwrapping and `CREATE_NO_WINDOW` applied.
pub fn background_tokio_command<S: AsRef<OsStr>>(program: S) -> tokio::process::Command {
    let (exec_program, prefix_args) = resolve_command_for_execution(program.as_ref());
    let mut cmd = tokio::process::Command::new(exec_program);
    cmd.args(prefix_args);
    configure_background_tokio_command(&mut cmd);
    cmd
}

/// Atomically replaces `target` with `tmp_path` in the same directory without ever deleting
/// `target` first (on Windows, retries briefly on transient sharing/access violations).
#[cfg(not(windows))]
pub fn atomic_replace_file(tmp_path: &Path, target: &Path) -> std::io::Result<()> {
    fs::rename(tmp_path, target)
}

#[cfg(windows)]
pub fn atomic_replace_file(tmp_path: &Path, target: &Path) -> std::io::Result<()> {
    const RETRY_DELAYS_MS: [u64; 5] = [10, 20, 40, 80, 150];
    let mut last_err: Option<std::io::Error> = None;
    for attempt in 0..=RETRY_DELAYS_MS.len() {
        match fs::rename(tmp_path, target) {
            Ok(()) => return Ok(()),
            Err(err)
                if matches!(err.raw_os_error(), Some(5 | 32 | 33))
                    || err.kind() == std::io::ErrorKind::PermissionDenied =>
            {
                last_err = Some(err);
                if let Some(&delay_ms) = RETRY_DELAYS_MS.get(attempt) {
                    std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                }
            }
            Err(err) => return Err(err),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "atomic file replacement failed after retries",
        )
    }))
}

/// Writes `bytes` atomically to `target` via a same-directory temp file, `sync_all`, and
/// [`atomic_replace_file`], cleaning up the temp file on any error.
pub fn write_file_atomic(target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let stem = target.file_name().and_then(OsStr::to_str).unwrap_or("file");
    let tmp_path = parent.join(format!(".{stem}.{}.tmp", Uuid::new_v4().simple()));

    let write_res: std::io::Result<()> = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        atomic_replace_file(&tmp_path, target)
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "unit tests assert cross-platform helper invariants directly"
)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn user_home_dir_prefers_userprofile_on_windows_and_home_on_unix() {
        let s = |v: &'static str| Some(OsStr::new(v));
        assert_eq!(
            user_home_dir_from_env(true, s(r"C:\Users\alice"), s("/home/alice"), None, None),
            Some(PathBuf::from(r"C:\Users\alice"))
        );
        assert_eq!(
            user_home_dir_from_env(true, s("   "), s(r"C:\Users\bob"), None, None),
            Some(PathBuf::from(r"C:\Users\bob"))
        );
        assert_eq!(
            user_home_dir_from_env(true, None, None, s("C:"), s(r"\Users\carol")),
            Some(PathBuf::from(r"C:\Users\carol"))
        );
        assert_eq!(
            user_home_dir_from_env(false, s(r"C:\Users\ignored"), s("/Users/alice"), None, None),
            Some(PathBuf::from("/Users/alice"))
        );
    }

    #[test]
    fn augment_path_with_windows_appdata_appends_npm_without_duplicates() {
        let out = augment_path_with_windows_appdata(
            r"C:\Program Files\Git\cmd;C:\Windows\Temp\junk",
            Some(r"C:\Users\alice"),
            Some(r"C:\Users\alice\AppData\Roaming\"),
            true,
        );
        let parts: Vec<&str> = out.split(';').collect();
        assert_eq!(parts[0], r"C:\Program Files\Git\cmd");
        assert_eq!(parts[1], r"C:\Users\alice\AppData\Roaming\npm");
        for expected in [
            r"C:\Users\alice\.bun\bin",
            r"C:\Users\alice\.cargo\bin",
            r"C:\Users\alice\.local\bin",
        ] {
            assert!(parts.contains(&expected));
        }

        let dedup = augment_path_with_windows_appdata(
            r"c:\users\alice\appdata\roaming\npm;C:\Tools\bin",
            Some(r"C:\Users\alice"),
            Some(r"C:\Users\alice\AppData\Roaming"),
            true,
        );
        let hits = dedup
            .split(';')
            .filter(|p| p.eq_ignore_ascii_case(r"C:\Users\alice\AppData\Roaming\npm"))
            .count();
        assert_eq!(hits, 1);
    }

    #[test]
    fn find_executable_in_dirs_resolves_windows_pathext_and_skips_bare_shims() {
        let tmp = TempDir::new().expect("tempdir");
        let dir = tmp.path().join("npm");
        fs::create_dir_all(&dir).expect("mkdir npm");
        fs::write(dir.join("codex"), "#!/bin/sh\n").expect("write bash shim");
        fs::write(dir.join("codex.cmd"), "@echo off\r\n").expect("write cmd shim");
        fs::write(dir.join("claude.exe"), "MZ").expect("write exe");
        fs::write(dir.join("tool.CMD"), "@echo off\r\n").expect("write uppercase cmd");

        let dirs = std::slice::from_ref(&dir);
        assert_eq!(
            find_executable_in_dirs("codex", dirs, Some(".exe;.cmd;.bat"), true),
            Some(dir.join("codex.cmd"))
        );
        assert_eq!(
            find_executable_in_dirs("tool", dirs, None, true),
            Some(dir.join("tool.CMD"))
        );
        assert_eq!(
            find_executable_in_dirs("claude", dirs, Some(".exe;.cmd"), true),
            Some(dir.join("claude.exe"))
        );
    }

    #[test]
    fn write_file_atomic_overwrites_repeatedly_with_no_temp_files() {
        let tmp = TempDir::new().expect("tempdir");
        let target = tmp.path().join("repos.json");
        for i in 0..5 {
            let payload = format!(r#"{{"rev":{i}}}"#);
            write_file_atomic(&target, payload.as_bytes()).expect("atomic write");
            assert_eq!(fs::read_to_string(&target).expect("read"), payload);
        }
        let files: Vec<String> = fs::read_dir(tmp.path())
            .expect("readdir")
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        assert_eq!(files, vec!["repos.json".to_owned()]);
    }
}
