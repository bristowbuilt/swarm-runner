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
/// `%APPDATA%\npm` in the Windows input `PATH` before calling [`augment_path_for_platform`].
pub fn augment_path_with_windows_appdata(
    current_path: &str,
    home_dir: Option<&str>,
    appdata_dir: Option<&str>,
    is_windows: bool,
) -> String {
    if is_windows {
        let mut effective = current_path.to_owned();
        if let Some(appdata) = appdata_dir.map(str::trim).filter(|s| !s.is_empty()) {
            let npm_dir = format!(r"{}\npm", appdata.trim_end_matches(['\\', '/']));
            if !effective.trim().is_empty() {
                effective.push(';');
            }
            effective.push_str(&npm_dir);
        }
        augment_path_for_platform(&effective, home_dir.unwrap_or(""), true)
    } else {
        match home_dir.map(str::trim).filter(|s| !s.is_empty()) {
            Some(home) => augment_path_for_platform(current_path, home, false),
            None => current_path.to_owned(),
        }
    }
}

/// Augments `current_path` for the host OS using [`user_home_dir`] and (on Windows)
/// `%APPDATA%\npm`.
pub fn augment_path_for_current_platform(current_path: &str) -> String {
    let home = user_home_dir();
    let appdata = user_appdata_dir();
    let home_str = home.as_ref().map(|p| p.to_string_lossy());
    let appdata_str = appdata.as_ref().map(|p| p.to_string_lossy());
    augment_path_with_windows_appdata(
        current_path,
        home_str.as_deref(),
        appdata_str.as_deref(),
        cfg!(windows),
    )
}

/// Returns true when `path` has a Windows batch script extension (`.cmd` or `.bat`).
#[cfg(any(windows, test))]
fn is_windows_batch_script(path: &Path) -> bool {
    path.extension()
        .and_then(OsStr::to_str)
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"))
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
        {
            for expanded in windows_executable_candidates(file_name, pathext) {
                let full = parent.join(expanded);
                if full.is_file() {
                    return Some(full);
                }
            }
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
        if cand_str.trim().is_empty() {
            return;
        }
        let exists_in = |list: &[PathBuf]| {
            list.iter()
                .any(|existing| existing.to_string_lossy().eq_ignore_ascii_case(&cand_str))
        };
        if !exists_in(already_searched) && !exists_in(&dirs) {
            dirs.push(candidate);
        }
    };

    if let Some(appdata) = user_appdata_dir() {
        push_unique(appdata.join("npm"));
    }
    if let Some(local_appdata) = user_local_appdata_dir() {
        let programs = local_appdata.join("Programs");
        push_unique(programs.clone());
        if let Ok(entries) = fs::read_dir(&programs) {
            for entry in entries.flatten() {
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
    }
    if let Some(home) = user_home_dir() {
        push_unique(home.join(".cargo").join("bin"));
        push_unique(home.join(".bun").join("bin"));
        push_unique(home.join(".local").join("bin"));
    }
    dirs
}

/// If `shim_path` is a Windows npm/yarn/pnpm `.cmd`/`.bat` shim launching a `.js`/`.mjs`/`.cjs`
/// entrypoint via Node, resolves it directly to `(node_executable, [flags..., script_path])` so
/// spawning bypasses `cmd.exe` (preserving multi-line arguments and avoiding `InvalidInput`).
#[cfg(any(windows, test))]
fn resolve_windows_cmd_shim(shim_path: &Path) -> Option<(PathBuf, Vec<OsString>)> {
    const MAX_SHIM_BYTES: u64 = 16 * 1024;
    if !is_windows_batch_script(shim_path) || fs::metadata(shim_path).ok()?.len() > MAX_SHIM_BYTES {
        return None;
    }
    let contents = fs::read_to_string(shim_path).ok()?;
    let prefix_args = parse_windows_npm_shim_args(shim_path, &contents)?;
    let shim_dir = shim_path.parent()?;
    let local_node = shim_dir.join("node.exe");
    let node_exe = if local_node.is_file() {
        local_node
    } else {
        find_executable_in_path("node", &[]).unwrap_or_else(|| PathBuf::from("node"))
    };
    Some((node_exe, prefix_args))
}

#[cfg(any(windows, test))]
fn parse_windows_npm_shim_args(shim_path: &Path, contents: &str) -> Option<Vec<OsString>> {
    let shim_dir = shim_path.parent()?;
    for line in contents.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("::")
            || trimmed
                .get(..4)
                .is_some_and(|p| p.eq_ignore_ascii_case("rem "))
        {
            continue;
        }
        let Some((flags, rel)) = extract_dp0_js_from_line(line) else {
            continue;
        };
        let mut script_path = shim_dir.to_path_buf();
        for seg in rel
            .trim_start_matches(['\\', '/'])
            .split(['\\', '/'])
            .filter(|s| !s.is_empty())
        {
            script_path.push(seg);
        }
        if script_path.is_file() {
            let mut args: Vec<OsString> = flags.into_iter().map(OsString::from).collect();
            args.push(script_path.into_os_string());
            return Some(args);
        }
    }
    None
}

#[cfg(any(windows, test))]
fn extract_dp0_js_from_line(line: &str) -> Option<(Vec<String>, String)> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'"' {
            i += 1;
            continue;
        }
        let quote_start = i;
        let Some(rel_end) = line[i + 1..].find('"') else {
            break;
        };
        let inner = &line[i + 1..i + 1 + rel_end];
        i = i + 1 + rel_end + 1;

        let lower = inner.to_ascii_lowercase();
        let rest = if lower.starts_with("%dp0%") || lower.starts_with("%~dp0") {
            &inner[5..]
        } else {
            continue;
        };
        if rest.is_empty() || rest.contains('%') || rest.contains('"') {
            continue;
        }
        let basename = rest.rsplit(['\\', '/']).next().unwrap_or(rest);
        let is_js = Path::new(basename)
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|ext| {
                ext.eq_ignore_ascii_case("js")
                    || ext.eq_ignore_ascii_case("mjs")
                    || ext.eq_ignore_ascii_case("cjs")
            });
        if !is_js {
            continue;
        }
        let mut flags: Vec<String> = line[..quote_start]
            .split_whitespace()
            .rev()
            .take_while(|tok| {
                tok.starts_with('-')
                    && tok.bytes().all(|b| {
                        b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'=' | b'.')
                    })
            })
            .map(ToOwned::to_owned)
            .collect();
        flags.reverse();
        return Some((flags, rest.to_owned()));
    }
    None
}

/// Resolves a CLI program name or path for execution, returning `(program, prefix_args)`.
///
/// On Windows, resolves bare names via `PATHEXT` and unwraps npm/pnpm `.cmd`/`.bat` shims into
/// direct `node <script.js>` invocations so multi-line arguments survive without `cmd.exe`
/// rejecting `\r`/`\n`. On Unix returns `(program, [])` unchanged.
pub fn resolve_command_for_execution(program: &OsStr) -> (PathBuf, Vec<OsString>) {
    #[cfg(windows)]
    {
        let resolved = if let Some(raw) = program.to_str() {
            let trimmed = raw.trim();
            let needs_lookup = (!trimmed.contains('/') && !trimmed.contains('\\'))
                || !Path::new(trimmed).is_file();
            if !trimmed.is_empty()
                && needs_lookup
                && let Some(found) = find_executable_in_path(trimmed, &[])
            {
                found
            } else {
                PathBuf::from(program)
            }
        } else {
            PathBuf::from(program)
        };
        if let Some(unwrapped) = resolve_windows_cmd_shim(&resolved) {
            return unwrapped;
        }
        (resolved, Vec::new())
    }
    #[cfg(not(windows))]
    {
        (PathBuf::from(program), Vec::new())
    }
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
        assert!(is_windows_batch_script(&dir.join("codex.cmd")));
        assert!(is_windows_batch_script(&dir.join("tool.BAT")));
        assert!(!is_windows_batch_script(&dir.join("claude.exe")));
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

    #[test]
    fn windows_npm_cmd_shim_unwraps_to_node_and_preserves_multiline_args() {
        let tmp = TempDir::new().expect("tempdir");
        let npm_dir = tmp.path().join("npm");
        let js_path = npm_dir.join("node_modules/@openai/codex/bin/codex.js");
        fs::create_dir_all(js_path.parent().expect("parent")).expect("mkdir js dir");
        fs::write(
            &js_path,
            "process.stdout.write(JSON.stringify(process.argv.slice(2)));",
        )
        .expect("write js");

        // Modern npm cmd-shim (`%dp0%`).
        let codex_cmd = npm_dir.join("codex.cmd");
        fs::write(
            &codex_cmd,
            "@ECHO off\r\nGOTO start\r\n:find_dp0\r\nSET dp0=%~dp0\r\nEXIT /b\r\n:start\r\nSETLOCAL\r\nCALL :find_dp0\r\nIF EXIST \"%dp0%\\node.exe\" (\r\n  SET \"_prog=%dp0%\\node.exe\"\r\n) ELSE (\r\n  SET \"_prog=node\"\r\n)\r\nendLocal & goto #_undefined_# 2>NUL || title %COMSPEC% & \"%_prog%\"  \"%dp0%\\node_modules\\@openai\\codex\\bin\\codex.js\" %*\r\n",
        )
        .expect("write codex.cmd");

        // Legacy / pnpm shim (`%~dp0`) with a Node flag.
        let claude_cmd = npm_dir.join("claude.cmd");
        fs::write(
            &claude_cmd,
            "@IF EXIST \"%~dp0\\node.exe\" (\r\n  \"%~dp0\\node.exe\" --no-warnings \"%~dp0\\node_modules\\@openai\\codex\\bin\\codex.js\" %*\r\n) ELSE (\r\n  node --no-warnings \"%~dp0\\node_modules\\@openai\\codex\\bin\\codex.js\" %*\r\n)\r\n",
        )
        .expect("write claude.cmd");

        // Non-npm batch script and broken shim must not unwrap.
        let plain_bat = npm_dir.join("plain.bat");
        fs::write(&plain_bat, "@echo off\r\necho hello\r\n").expect("write plain.bat");
        let broken_cmd = npm_dir.join("broken.cmd");
        fs::write(
            &broken_cmd,
            "\"%_prog%\" \"%dp0%\\node_modules\\missing\\cli.js\" %*\r\n",
        )
        .expect("write broken.cmd");
        assert!(resolve_windows_cmd_shim(&plain_bat).is_none());
        assert!(resolve_windows_cmd_shim(&broken_cmd).is_none());

        let (claude_node, claude_prefix) =
            resolve_windows_cmd_shim(&claude_cmd).expect("unwrap claude.cmd");
        assert_eq!(
            claude_prefix,
            vec![
                OsString::from("--no-warnings"),
                js_path.clone().into_os_string()
            ]
        );
        assert!(!claude_node.as_os_str().is_empty());

        let (node_bin, prefix_args) =
            resolve_windows_cmd_shim(&codex_cmd).expect("unwrap codex.cmd");
        assert_eq!(prefix_args, vec![js_path.into_os_string()]);

        let multiline = "Role: Builder\nLine 2\r\nLine 3 with \"quotes\" & %PATH%";
        let out = std::process::Command::new(&node_bin)
            .args(&prefix_args)
            .arg("--append-system-prompt")
            .arg(multiline)
            .output()
            .expect("spawn unwrapped node shim");
        assert!(
            out.status.success(),
            "node failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let received: Vec<String> =
            serde_json::from_slice(&out.stdout).expect("parse echoed argv JSON");
        assert_eq!(
            received,
            vec!["--append-system-prompt".to_owned(), multiline.to_owned()]
        );

        #[cfg(windows)]
        {
            let win_out = background_std_command(&codex_cmd)
                .arg("--append-system-prompt")
                .arg(multiline)
                .output()
                .expect("spawn codex.cmd via background_std_command with multiline arg");
            assert!(win_out.status.success());
            let win_received: Vec<String> =
                serde_json::from_slice(&win_out.stdout).expect("parse windows argv JSON");
            assert_eq!(
                win_received,
                vec!["--append-system-prompt".to_owned(), multiline.to_owned()]
            );
        }
    }
}
