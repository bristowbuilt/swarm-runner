//! Windows npm/yarn/pnpm `.cmd`/`.bat` shim unwrapping.
//!
//! Rust's `std::process::Command` invokes `.cmd`/`.bat` scripts through `cmd.exe /c` and rejects
//! arguments containing `\r` or `\n` with `InvalidInput` (CVE-2024-24576). Unwrapping npm-style
//! shims directly to `(node.exe, [flags..., script.js])` spawns Node via `CreateProcessW` so
//! multi-line prompts survive intact.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};

/// Target extracted from a Windows npm/yarn/pnpm `.cmd`/`.bat` shim line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dp0Target {
    /// A Node.js script entrypoint (`.js`/`.mjs`/`.cjs`) with optional leading Node flags.
    NodeScript {
        flags: Vec<String>,
        rel_path: String,
    },
    /// A native Windows executable (`.exe`) invoked directly without `cmd.exe` or Node.
    NativeExe {
        rel_path: String,
        prefix_args: Vec<String>,
    },
}

/// Returns true when `path` has a Windows batch script extension (`.cmd` or `.bat`).
pub fn is_windows_batch_script(path: &Path) -> bool {
    path.extension()
        .and_then(OsStr::to_str)
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"))
}

/// Extracts a `%dp0%` / `%~dp0` Node script (`.js`/`.mjs`/`.cjs`) or native executable (`.exe`)
/// target from a single `.cmd`/`.bat` shim line, ignoring `REM`/`::` comments and `IF EXIST`
/// guards.
pub fn extract_dp0_target_from_line(_line: &str) -> Option<Dp0Target> {
    todo!("extract %dp0% / %~dp0 .exe or .js/.mjs/.cjs target from Windows cmd shim line")
}

/// If `shim_path` is a Windows npm/yarn/pnpm `.cmd`/`.bat` shim launching either a native `.exe`
/// or a `.js`/`.mjs`/`.cjs` entrypoint via Node, resolves it directly to `(program, prefix_args)`.
pub fn resolve_windows_cmd_shim<F>(
    shim_path: &Path,
    find_node: F,
) -> Option<(PathBuf, Vec<OsString>)>
where
    F: FnOnce() -> Option<PathBuf>,
{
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
        find_node().unwrap_or_else(|| PathBuf::from("node"))
    };
    Some((node_exe, prefix_args))
}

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

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "unit tests assert Windows shim resolution invariants directly"
)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::adapters::platform::find_executable_in_path;

    #[test]
    fn windows_npm_cmd_shim_unwraps_to_node_and_preserves_multiline_args() {
        let tmp = TempDir::new().expect("tempdir");
        let npm_dir = tmp.path().join("npm");
        let js_path = npm_dir.join(
            ["node_modules", "@openai", "codex", "bin", "codex.js"]
                .iter()
                .collect::<PathBuf>(),
        );
        fs::create_dir_all(js_path.parent().expect("parent")).expect("mkdir js dir");
        fs::write(
            &js_path,
            "process.stdout.write(JSON.stringify(process.argv.slice(2)));",
        )
        .expect("write js");

        assert!(is_windows_batch_script(&npm_dir.join("codex.cmd")));
        assert!(is_windows_batch_script(&npm_dir.join("tool.BAT")));
        assert!(!is_windows_batch_script(&npm_dir.join("claude.exe")));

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
        let find_node = || find_executable_in_path("node", &[]);
        assert!(resolve_windows_cmd_shim(&plain_bat, find_node).is_none());
        assert!(resolve_windows_cmd_shim(&broken_cmd, find_node).is_none());

        let (claude_node, claude_prefix) =
            resolve_windows_cmd_shim(&claude_cmd, find_node).expect("unwrap claude.cmd");
        assert_eq!(
            claude_prefix,
            vec![
                OsString::from("--no-warnings"),
                js_path.clone().into_os_string(),
            ]
        );
        assert!(!claude_node.as_os_str().is_empty());

        let (node_bin, prefix_args) =
            resolve_windows_cmd_shim(&codex_cmd, find_node).expect("unwrap codex.cmd");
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
            let win_out = crate::adapters::platform::background_std_command(&codex_cmd)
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
