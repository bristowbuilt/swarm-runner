//! Windows npm/yarn/pnpm `.cmd`/`.bat` shim unwrapping.
//!
//! Rust's `std::process::Command` invokes `.cmd`/`.bat` scripts through `cmd.exe /c` and rejects
//! arguments containing `\r` or `\n` with `InvalidInput` (CVE-2024-24576). Unwrapping npm-style
//! shims directly to `(target.exe, [prefix_args...])` or `(node.exe, [flags..., script.js])`
//! spawns the underlying binary via `CreateProcessW` so multi-line arguments survive intact.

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
/// target from a single `.cmd`/`.bat` shim line, ignoring `REM`/`::` comments, multi-line
/// `IF EXIST ... (` guard headers, and `SET` assignments while supporting one-line
/// `@IF EXIST ... (...) ELSE (...)` shims.
pub fn extract_dp0_target_from_line(line: &str) -> Option<Dp0Target> {
    if is_ignored_batch_line(line) {
        return None;
    }
    let scan = strip_one_line_if_condition(line);
    let bytes = scan.as_bytes();
    let mut i = 0;
    let mut native_exe: Option<Dp0Target> = None;
    while i < bytes.len() {
        if bytes[i] != b'"' {
            i += 1;
            continue;
        }
        let quote_start = i;
        let Some(rel_end) = scan[i + 1..].find('"') else {
            break;
        };
        let quote_end = i + 1 + rel_end;
        let inner = &scan[i + 1..quote_end];
        i = quote_end + 1;

        let Some(rest) = strip_dp0_prefix(inner) else {
            continue;
        };
        if rest.is_empty() || rest.contains('%') || rest.contains('"') {
            continue;
        }
        let basename = rest.rsplit(['\\', '/']).next().unwrap_or(rest);
        let Some(ext) = Path::new(basename).extension().and_then(OsStr::to_str) else {
            continue;
        };
        if ext.eq_ignore_ascii_case("js")
            || ext.eq_ignore_ascii_case("mjs")
            || ext.eq_ignore_ascii_case("cjs")
        {
            return Some(Dp0Target::NodeScript {
                flags: extract_node_flags(&scan[..quote_start]),
                rel_path: rest.to_owned(),
            });
        }
        if ext.eq_ignore_ascii_case("exe") && native_exe.is_none() {
            native_exe = Some(Dp0Target::NativeExe {
                rel_path: rest.to_owned(),
                prefix_args: extract_native_prefix_args(&scan[quote_end + 1..]),
            });
        }
    }
    native_exe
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
    let shim_dir = shim_path.parent()?;
    for line in contents.lines() {
        let Some(target) = extract_dp0_target_from_line(line) else {
            continue;
        };
        match target {
            Dp0Target::NativeExe {
                rel_path,
                prefix_args,
            } => {
                let exe_path = join_dp0_rel_path(shim_dir, &rel_path);
                if exe_path.is_file() {
                    let args = prefix_args.into_iter().map(OsString::from).collect();
                    return Some((exe_path, args));
                }
            }
            Dp0Target::NodeScript { flags, rel_path } => {
                let script_path = join_dp0_rel_path(shim_dir, &rel_path);
                if script_path.is_file() {
                    let local_node = shim_dir.join("node.exe");
                    let node_exe = if local_node.is_file() {
                        local_node
                    } else {
                        find_node().unwrap_or_else(|| PathBuf::from("node"))
                    };
                    let mut args: Vec<OsString> = flags.into_iter().map(OsString::from).collect();
                    args.push(script_path.into_os_string());
                    return Some((node_exe, args));
                }
            }
        }
    }
    None
}

fn leading_batch_keyword(line: &str) -> (&str, &str) {
    let trimmed = line.trim_start();
    let stmt = trimmed.strip_prefix('@').map_or(trimmed, str::trim_start);
    let word_end = stmt
        .find(|c: char| c.is_ascii_whitespace())
        .unwrap_or(stmt.len());
    (stmt, &stmt[..word_end])
}

fn is_ignored_batch_line(line: &str) -> bool {
    let (stmt, kw) = leading_batch_keyword(line);
    if stmt.is_empty() || stmt.starts_with("::") {
        return true;
    }
    if kw.eq_ignore_ascii_case("rem") || kw.eq_ignore_ascii_case("set") {
        return true;
    }
    if kw.eq_ignore_ascii_case("echo")
        || kw.eq_ignore_ascii_case("setlocal")
        || kw.eq_ignore_ascii_case("endlocal")
    {
        return !stmt.contains('&') && !stmt.contains('|');
    }
    // Skip multi-line `IF EXIST ... (` headers that carry no command on the same line,
    // while allowing one-line `@IF EXIST ... (...) ELSE (...)` shims to unwrap.
    kw.eq_ignore_ascii_case("if") && stmt.trim_end().ends_with('(')
}

fn strip_one_line_if_condition(line: &str) -> &str {
    let (stmt, kw) = leading_batch_keyword(line);
    if kw.eq_ignore_ascii_case("if")
        && let Some(paren) = stmt.find('(')
    {
        return &stmt[paren + 1..];
    }
    line
}

fn strip_dp0_prefix(inner: &str) -> Option<&str> {
    let prefix = inner.get(..5)?;
    if prefix.eq_ignore_ascii_case("%dp0%") || prefix.eq_ignore_ascii_case("%~dp0") {
        Some(&inner[5..])
    } else {
        None
    }
}

fn join_dp0_rel_path(shim_dir: &Path, rel: &str) -> PathBuf {
    let mut path = shim_dir.to_path_buf();
    for seg in rel
        .trim_start_matches(['\\', '/'])
        .split(['\\', '/'])
        .filter(|s| !s.is_empty())
    {
        path.push(seg);
    }
    path
}

fn extract_node_flags(before_quote: &str) -> Vec<String> {
    let mut flags: Vec<String> = before_quote
        .split_whitespace()
        .rev()
        .take_while(|tok| {
            tok.starts_with('-')
                && tok
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'=' | b'.'))
        })
        .map(ToOwned::to_owned)
        .collect();
    flags.reverse();
    flags
}

fn extract_native_prefix_args(after_quote: &str) -> Vec<String> {
    let mut args = Vec::new();
    for tok in after_quote.split_whitespace() {
        if tok == "%*"
            || tok.contains('%')
            || tok.starts_with('&')
            || tok.starts_with('|')
            || tok.starts_with(')')
            || tok.contains('>')
        {
            break;
        }
        let cleaned = tok.trim_matches('"');
        if !cleaned.is_empty() {
            args.push(cleaned.to_owned());
        }
    }
    args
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

    #[test]
    fn windows_claude_exe_cmd_shim_unwraps_directly_without_node() {
        const REAL_CLAUDE_CMD_SHIM: &str = "@ECHO off\r\nGOTO start\r\n:find_dp0\r\n\
            SET dp0=%~dp0\r\nEXIT /b\r\n:start\r\nSETLOCAL\r\nCALL :find_dp0\r\n\
            endLocal & goto #_undefined_# 2>NUL || title %COMSPEC% & \
            \"%dp0%\\node_modules\\@anthropic-ai\\claude-code\\bin\\claude.exe\" %*\r\n";

        let tmp = TempDir::new().expect("tempdir");
        let npm_dir = tmp.path().join("npm");
        let exe_path = npm_dir.join(
            [
                "node_modules",
                "@anthropic-ai",
                "claude-code",
                "bin",
                "claude.exe",
            ]
            .iter()
            .collect::<PathBuf>(),
        );
        fs::create_dir_all(exe_path.parent().expect("parent")).expect("mkdir exe dir");
        fs::write(&exe_path, b"MZ").expect("write claude.exe");
        fs::write(npm_dir.join("node.exe"), b"MZ").expect("write sibling node.exe");

        let claude_cmd = npm_dir.join("claude.cmd");
        fs::write(&claude_cmd, REAL_CLAUDE_CMD_SHIM).expect("write claude.cmd");

        let mut node_lookup_called = false;
        let resolved = resolve_windows_cmd_shim(&claude_cmd, || {
            node_lookup_called = true;
            Some(PathBuf::from("node.exe"))
        });
        assert_eq!(resolved, Some((exe_path, Vec::new())));
        assert!(!node_lookup_called);
    }

    #[test]
    fn windows_one_line_if_exist_else_shims_unwrap_cleanly() {
        let tmp = TempDir::new().expect("tempdir");
        let npm_dir = tmp.path().join("npm");
        // Build with join per component: Windows reports `\` separators, not `/`.
        let js_path = ["node_modules", "@openai", "codex", "bin", "codex.js"]
            .iter()
            .fold(npm_dir.clone(), |p, c| p.join(c));
        let exe_path = [
            "node_modules",
            "@anthropic-ai",
            "claude-code",
            "bin",
            "claude.exe",
        ]
        .iter()
        .fold(npm_dir.clone(), |p, c| p.join(c));
        let node_exe = npm_dir.join("node.exe");
        fs::create_dir_all(js_path.parent().expect("js parent")).expect("mkdir js");
        fs::create_dir_all(exe_path.parent().expect("exe parent")).expect("mkdir exe");
        fs::write(&js_path, "console.log('ok');").expect("write js");
        fs::write(&exe_path, b"MZ").expect("write exe");
        fs::write(&node_exe, b"MZ").expect("write node");

        let one_line_js = npm_dir.join("codex-oneline.cmd");
        fs::write(
            &one_line_js,
            "@IF EXIST \"%~dp0\\node.exe\" (\"%~dp0\\node.exe\" --no-warnings \"%~dp0\\node_modules\\@openai\\codex\\bin\\codex.js\" %*) ELSE (node --no-warnings \"%~dp0\\node_modules\\@openai\\codex\\bin\\codex.js\" %*)\r\n",
        )
        .expect("write one-line js shim");
        assert_eq!(
            resolve_windows_cmd_shim(&one_line_js, || None),
            Some((
                node_exe,
                vec![OsString::from("--no-warnings"), js_path.into_os_string(),]
            ))
        );

        let one_line_exe = npm_dir.join("claude-oneline.cmd");
        fs::write(
            &one_line_exe,
            "@IF EXIST \"%~dp0\\node_modules\\@anthropic-ai\\claude-code\\bin\\claude.exe\" (\"%~dp0\\node_modules\\@anthropic-ai\\claude-code\\bin\\claude.exe\" %*) ELSE (exit /b 1)\r\n",
        )
        .expect("write one-line exe shim");
        assert_eq!(
            resolve_windows_cmd_shim(&one_line_exe, || None),
            Some((exe_path, Vec::new()))
        );

        // Multi-line `IF EXIST ... (` headers still stay ignored.
        assert_eq!(
            extract_dp0_target_from_line("IF EXIST \"%dp0%\\node.exe\" ("),
            None
        );
    }
}
