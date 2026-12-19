//! Windows helpers salvaged from v1: `PATHEXT` candidate expansion, `PATH` augmentation,
//! `\\?\` verbatim-prefix stripping, and npm/yarn/pnpm `.cmd`/`.bat` shim unwrapping.
//!
//! Every function here is pure string/filesystem logic, so it compiles and is tested on all
//! hosts. Rust runs `.cmd`/`.bat` through `cmd.exe /c` and rejects arguments containing `\r` or
//! `\n` (CVE-2024-24576); unwrapping shims to the real `.exe` or `node <script>` keeps
//! multi-line prompts intact.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// Default Windows `PATHEXT` used when the environment leaves it unset.
pub const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD;.VBS;.VBE;.JS;.JSE;.WSF;.WSH;.MSC";

/// Expands `name` into ordered executable filenames using `pathext` (default
/// `.EXE;.CMD;.BAT;.COM`). A name that already carries one of the extensions is returned as-is;
/// the bare extensionless name is never returned, so npm bash shims are never preferred.
pub fn windows_executable_candidates(name: &str, pathext: Option<&str>) -> Vec<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut exts: Vec<String> = Vec::new();
    for seg in pathext.unwrap_or("").split(';').map(str::trim) {
        let ext = if seg.starts_with('.') {
            seg.to_owned()
        } else {
            format!(".{seg}")
        };
        if ext.len() > 1 && !exts.iter().any(|e| e.eq_ignore_ascii_case(&ext)) {
            exts.push(ext);
        }
    }
    if exts.is_empty() {
        exts = [".EXE", ".CMD", ".BAT", ".COM"].map(str::to_owned).to_vec();
    }
    let lower = trimmed.to_ascii_lowercase();
    if exts.iter().any(|e| {
        let e = e.to_ascii_lowercase();
        lower.len() > e.len() && lower.ends_with(&e)
    }) {
        return vec![trimmed.to_owned()];
    }
    exts.iter().map(|ext| format!("{trimmed}{ext}")).collect()
}

/// Augments a `;`-separated Windows `PATH`: drops transient temp entries, de-duplicates
/// case-insensitively, then appends `%APPDATA%\npm`, Node, Git (`cmd`, `bin`, and `usr\bin`
/// so `sh.exe` resolves) and `<home>\.bun|.cargo|.local\bin`.
pub fn augment_windows_path(
    current_path: &str,
    home: Option<&str>,
    appdata: Option<&str>,
    program_files: Option<&str>,
) -> String {
    let clean = |s: Option<&str>| {
        s.map(|v| v.trim().trim_end_matches(['\\', '/']).to_owned())
            .filter(|v| !v.is_empty())
    };
    let pf = clean(program_files).unwrap_or_else(|| r"C:\Program Files".to_owned());
    let mut extras = Vec::new();
    if let Some(appdata) = clean(appdata) {
        extras.push(format!(r"{appdata}\npm"));
    }
    extras.push(format!(r"{pf}\nodejs"));
    for rel in [r"Git\cmd", r"Git\bin", r"Git\usr\bin"] {
        extras.push(format!(r"{pf}\{rel}"));
    }
    if let Some(home) = clean(home) {
        for rel in [r".bun\bin", r".cargo\bin", r".local\bin"] {
            extras.push(format!(r"{home}\{rel}"));
        }
    }
    let mut entries: Vec<String> = Vec::new();
    let segments = current_path.split(';').map(str::trim).map(str::to_owned);
    for seg in segments.chain(extras) {
        if !seg.is_empty()
            && !is_transient_windows_path_entry(&seg)
            && !entries.iter().any(|e| e.eq_ignore_ascii_case(&seg))
        {
            entries.push(seg);
        }
    }
    entries.join(";")
}

fn is_transient_windows_path_entry(entry: &str) -> bool {
    let norm = entry.replace('/', "\\").to_ascii_lowercase();
    let trimmed = norm.trim_end_matches('\\');
    trimmed.contains(".t3\\userdata")
        || ["\\appdata\\local\\temp", "\\windows\\temp"]
            .iter()
            .any(|n| trimmed.ends_with(n) || trimmed.contains(&format!("{n}\\")))
}

/// Strips Windows verbatim prefixes: `\\?\C:\x` -> `C:\x`, `\\?\UNC\srv\share` -> `\\srv\share`.
/// Other verbatim namespaces and Unix paths are returned untouched.
pub fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    let Some(rest) = path.to_str().and_then(|s| s.strip_prefix(r"\\?\")) else {
        return path;
    };
    if let Some(unc) = rest
        .get(..4)
        .filter(|p| p.eq_ignore_ascii_case(r"UNC\"))
        .and_then(|_| rest.get(4..))
        .filter(|t| !t.is_empty())
    {
        return PathBuf::from(format!(r"\\{unc}"));
    }
    let b = rest.as_bytes();
    if b.first().is_some_and(u8::is_ascii_alphabetic) && b.get(1) == Some(&b':') {
        return PathBuf::from(rest);
    }
    path
}

/// `std::fs::canonicalize` without the Windows `\\?\` prefix (`cmd.exe` rejects such a cwd).
pub fn canonicalize(path: &Path) -> std::io::Result<PathBuf> {
    std::fs::canonicalize(path).map(strip_verbatim_prefix)
}

/// Target extracted from one npm/yarn/pnpm `.cmd`/`.bat` shim line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dp0Target {
    /// A Node.js entrypoint (`.js`/`.mjs`/`.cjs`) with leading Node flags.
    NodeScript {
        flags: Vec<String>,
        rel_path: String,
    },
    /// A native `.exe` invoked directly with fixed prefix arguments.
    NativeExe {
        rel_path: String,
        prefix_args: Vec<String>,
    },
}

/// True when `path` ends in `.cmd` or `.bat` (case-insensitive).
pub fn is_windows_batch_script(path: &Path) -> bool {
    path.extension()
        .and_then(OsStr::to_str)
        .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
}

/// Extracts a `%dp0%`/`%~dp0` Node script or `.exe` target from one shim line, ignoring
/// comments, `SET`, `ECHO`, and multi-line `IF EXIST ... (` headers; one-line
/// `@IF EXIST ... (...) ELSE (...)` shims are supported. A Node script wins over an `.exe`.
pub fn extract_dp0_target_from_line(line: &str) -> Option<Dp0Target> {
    if is_ignored_batch_line(line) {
        return None;
    }
    let scan = strip_one_line_if_condition(line);
    let mut native_exe = None;
    let mut pos = 0;
    while let Some(open) = scan.get(pos..).and_then(|s| s.find('"')).map(|i| pos + i) {
        let Some(close) = scan.get(open + 1..).and_then(|s| s.find('"')) else {
            break;
        };
        let close = open + 1 + close;
        let inner = scan.get(open + 1..close).unwrap_or("");
        pos = close + 1;
        let Some(rest) = strip_dp0_prefix(inner).filter(|r| !r.is_empty() && !r.contains('%'))
        else {
            continue;
        };
        let base = rest.rsplit(['\\', '/']).next().unwrap_or(rest);
        let ext = Path::new(base).extension().and_then(OsStr::to_str);
        let ext = ext.map(str::to_ascii_lowercase).unwrap_or_default();
        if matches!(ext.as_str(), "js" | "mjs" | "cjs") {
            return Some(Dp0Target::NodeScript {
                flags: extract_node_flags(scan.get(..open).unwrap_or("")),
                rel_path: rest.to_owned(),
            });
        }
        if ext == "exe" && native_exe.is_none() {
            native_exe = Some(Dp0Target::NativeExe {
                rel_path: rest.to_owned(),
                prefix_args: extract_native_prefix_args(scan.get(close + 1..).unwrap_or("")),
            });
        }
    }
    native_exe
}

/// Unwraps a `.cmd`/`.bat` shim (at most 16 KiB) into `(program, prefix_args)`: the native
/// `.exe`, or `node[.exe] [flags] <script>` preferring a sibling `node.exe` over `find_node`.
pub fn resolve_windows_cmd_shim<F>(shim: &Path, find_node: F) -> Option<(PathBuf, Vec<OsString>)>
where
    F: FnOnce() -> Option<PathBuf>,
{
    const MAX_SHIM_BYTES: u64 = 16 * 1024;
    if !is_windows_batch_script(shim) || std::fs::metadata(shim).ok()?.len() > MAX_SHIM_BYTES {
        return None;
    }
    let contents = std::fs::read_to_string(shim).ok()?;
    let dir = shim.parent()?;
    let mut find_node = Some(find_node);
    for target in contents.lines().filter_map(extract_dp0_target_from_line) {
        match target {
            Dp0Target::NativeExe {
                rel_path,
                prefix_args,
            } => {
                let exe = join_dp0(dir, &rel_path);
                if exe.is_file() {
                    return Some((exe, prefix_args.into_iter().map(OsString::from).collect()));
                }
            }
            Dp0Target::NodeScript { flags, rel_path } => {
                let script = join_dp0(dir, &rel_path);
                if script.is_file() {
                    let local = dir.join("node.exe");
                    let node = if local.is_file() {
                        local
                    } else {
                        find_node
                            .take()
                            .and_then(|f| f())
                            .unwrap_or_else(|| PathBuf::from("node"))
                    };
                    let mut args: Vec<OsString> = flags.into_iter().map(OsString::from).collect();
                    args.push(script.into_os_string());
                    return Some((node, args));
                }
            }
        }
    }
    None
}

fn leading_batch_keyword(line: &str) -> (&str, &str) {
    let trimmed = line.trim_start();
    let stmt = trimmed.strip_prefix('@').map_or(trimmed, str::trim_start);
    let end = stmt
        .find(|c: char| c.is_ascii_whitespace())
        .unwrap_or(stmt.len());
    (stmt, stmt.get(..end).unwrap_or(""))
}

fn is_ignored_batch_line(line: &str) -> bool {
    let (stmt, kw) = leading_batch_keyword(line);
    let is = |k: &str| kw.eq_ignore_ascii_case(k);
    if stmt.is_empty() || stmt.starts_with("::") || is("rem") || is("set") {
        return true;
    }
    if is("echo") || is("setlocal") || is("endlocal") {
        return !stmt.contains('&') && !stmt.contains('|');
    }
    is("if") && stmt.trim_end().ends_with('(')
}

fn strip_one_line_if_condition(line: &str) -> &str {
    let (stmt, kw) = leading_batch_keyword(line);
    if kw.eq_ignore_ascii_case("if")
        && let Some(rest) = stmt.find('(').and_then(|p| stmt.get(p + 1..))
    {
        return rest;
    }
    line
}

fn strip_dp0_prefix(inner: &str) -> Option<&str> {
    let prefix = inner.get(..5)?;
    (prefix.eq_ignore_ascii_case("%dp0%") || prefix.eq_ignore_ascii_case("%~dp0"))
        .then(|| inner.get(5..))
        .flatten()
}

fn join_dp0(dir: &Path, rel: &str) -> PathBuf {
    rel.split(['\\', '/'])
        .filter(|s| !s.is_empty())
        .fold(dir.to_path_buf(), |p, seg| p.join(seg))
}

fn extract_node_flags(before_quote: &str) -> Vec<String> {
    let mut flags: Vec<String> = before_quote
        .split_whitespace()
        .rev()
        .take_while(|t| {
            t.starts_with('-')
                && t.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'=' | b'.'))
        })
        .map(str::to_owned)
        .collect();
    flags.reverse();
    flags
}

fn extract_native_prefix_args(after_quote: &str) -> Vec<String> {
    after_quote
        .split_whitespace()
        .take_while(|t| !t.contains('%') && !t.contains('>') && !t.starts_with(['&', '|', ')']))
        .map(|t| t.trim_matches('"').to_owned())
        .filter(|t| !t.is_empty())
        .collect()
}

/// Extra Windows tool directories searched after `PATH`: `%APPDATA%\npm`,
/// `%LOCALAPPDATA%\Programs\*\{,cmd,bin}` and `<home>\.cargo|.bun|.local\bin`.
#[cfg(windows)]
pub(crate) fn windows_fallback_dirs(home: Option<&Path>) -> Vec<PathBuf> {
    let env_dir = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let mut dirs = Vec::new();
    if let Some(appdata) = env_dir("APPDATA") {
        dirs.push(appdata.join("npm"));
    }
    if let Some(local) = env_dir("LOCALAPPDATA") {
        let programs = local.join("Programs");
        for entry in std::fs::read_dir(&programs).into_iter().flatten().flatten() {
            let p = entry.path();
            if p.is_dir() {
                dirs.extend([p.join("cmd"), p.join("bin"), p]);
            }
        }
        dirs.push(programs);
    }
    let pf = env_dir("ProgramFiles").unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
    dirs.extend([r"Git\cmd", r"Git\bin", r"Git\usr\bin"].map(|rel| pf.join(rel)));
    if let Some(home) = home {
        dirs.extend([".cargo", ".bun", ".local"].map(|d| home.join(d).join("bin")));
    }
    dirs
}
