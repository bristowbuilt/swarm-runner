//! Read-only, export-confined `search_export` and `list_export_files` MCP tools for blind judges.
//!
//! Pure `std` + `swarm_core::paths::matches_owned_path` only. Every path is strictly confined to
//! the canonicalized `record.worktree_path`; `.git`, `.swarm`, `.swarm.toml` (ASCII
//! case-insensitive), escaping symlinks, binary files (NUL byte in prefix), and files `> 2 MiB`
//! are always skipped.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Path, PathBuf};

use serde_json::Value;
use swarm_core::paths::{matches_owned_path, normalize_repo_path};

pub(crate) const SEARCH_EXPORT: &str = "search_export";
pub(crate) const LIST_EXPORT_FILES: &str = "list_export_files";

pub(crate) const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
pub(crate) const MAX_OUTPUT_BYTES: usize = 32 * 1024;
const BINARY_PREFIX_BYTES: usize = 8 * 1024;
const MAX_SNIPPET_CHARS: usize = 240;
const TRUNCATION_RESERVE: usize = 128;

const SEARCH_DEFAULT_MAX_RESULTS: usize = 100;
const SEARCH_HARD_MAX_RESULTS: usize = 250;
const LIST_DEFAULT_MAX_RESULTS: usize = 200;
const LIST_HARD_MAX_RESULTS: usize = 500;

type RpcErr = (i64, String);

fn invalid_params(msg: impl Into<String>) -> RpcErr {
    (-32602, msg.into())
}

/// Handles `search_export`: deterministic path-sorted `path:line: <snippet>` search confined to
/// `worktree_path`.
pub(crate) fn search_export(worktree_path: Option<&str>, args: &Value) -> Result<String, RpcErr> {
    let obj = args
        .as_object()
        .ok_or_else(|| invalid_params("arguments must be a JSON object"))?;
    let query = obj
        .get("query")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_params("missing required string field `query`"))?;
    if query.trim().is_empty() {
        return Err(invalid_params("`query` must not be empty or whitespace"));
    }
    let literal = parse_opt_bool(obj, "literal", false)?;
    let case_insensitive = parse_opt_bool(obj, "case_insensitive", false)?;
    let max_results =
        parse_opt_max_results(obj, SEARCH_DEFAULT_MAX_RESULTS, SEARCH_HARD_MAX_RESULTS)?;
    let glob = parse_opt_glob(obj)?;
    let terms = build_search_terms(query, literal, case_insensitive)?;

    let root = canonical_export_root(worktree_path)?;
    let scope = resolve_scope(&root, parse_opt_path(obj)?)?;
    let files = collect_export_files(&root, &scope, glob.as_deref());

    Ok(run_search(&files, &terms, case_insensitive, max_results))
}

/// Handles `list_export_files`: deterministic sorted file listing confined to `worktree_path`.
pub(crate) fn list_export_files(
    worktree_path: Option<&str>,
    args: &Value,
) -> Result<String, RpcErr> {
    let obj = args
        .as_object()
        .ok_or_else(|| invalid_params("arguments must be a JSON object"))?;
    let max_results = parse_opt_max_results(obj, LIST_DEFAULT_MAX_RESULTS, LIST_HARD_MAX_RESULTS)?;
    let glob = parse_opt_glob(obj)?;

    let root = canonical_export_root(worktree_path)?;
    let scope = resolve_scope(&root, parse_opt_path(obj)?)?;
    let files = collect_export_files(&root, &scope, glob.as_deref());

    Ok(format_file_list(&files, max_results))
}

fn parse_opt_bool(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    default: bool,
) -> Result<bool, RpcErr> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(invalid_params(format!("field `{key}` must be a boolean"))),
    }
}

fn parse_opt_max_results(
    obj: &serde_json::Map<String, Value>,
    default: usize,
    hard_cap: usize,
) -> Result<usize, RpcErr> {
    match obj.get("max_results") {
        None | Some(Value::Null) => Ok(default),
        Some(v) => {
            let Some(n) = v.as_u64() else {
                return Err(invalid_params(
                    "field `max_results` must be a positive integer",
                ));
            };
            if n == 0 {
                return Err(invalid_params("field `max_results` must be >= 1"));
            }
            let capped = usize::try_from(n).unwrap_or(hard_cap).min(hard_cap);
            Ok(capped)
        }
    }
}

fn parse_opt_glob(obj: &serde_json::Map<String, Value>) -> Result<Option<String>, RpcErr> {
    match obj.get("glob") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => {
            let norm = normalize_repo_path(raw)
                .ok_or_else(|| invalid_params(format!("invalid `glob` pattern: {raw}")))?;
            Ok(Some(norm))
        }
        Some(_) => Err(invalid_params("field `glob` must be a string")),
    }
}

fn parse_opt_path(obj: &serde_json::Map<String, Value>) -> Result<Option<&str>, RpcErr> {
    match obj.get("path") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => Ok(Some(raw.as_str())),
        Some(_) => Err(invalid_params("field `path` must be a string")),
    }
}

fn build_search_terms(
    query: &str,
    literal: bool,
    case_insensitive: bool,
) -> Result<Vec<String>, RpcErr> {
    let raw_terms: Vec<&str> = if literal {
        vec![query]
    } else {
        query.split('|').filter(|part| !part.is_empty()).collect()
    };
    if raw_terms.is_empty() {
        return Err(invalid_params("`query` contains no non-empty search terms"));
    }
    let terms = if case_insensitive {
        raw_terms.into_iter().map(str::to_lowercase).collect()
    } else {
        raw_terms.into_iter().map(str::to_owned).collect()
    };
    Ok(terms)
}

fn canonical_export_root(worktree_path: Option<&str>) -> Result<PathBuf, RpcErr> {
    let raw = worktree_path
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .ok_or_else(|| invalid_params("member has no export worktree_path configured"))?;
    let canon = fs::canonicalize(raw)
        .map_err(|e| invalid_params(format!("invalid export worktree_path: {e}")))?;
    if !canon.is_dir() {
        return Err(invalid_params("export worktree_path is not a directory"));
    }
    Ok(canon)
}

enum ResolvedScope {
    Empty,
    Dir { rel_prefix: String, abs: PathBuf },
    File { rel_path: String, abs: PathBuf },
}

fn resolve_scope(canonical_root: &Path, raw_path: Option<&str>) -> Result<ResolvedScope, RpcErr> {
    let Some(raw) = raw_path else {
        return Ok(ResolvedScope::Dir {
            rel_prefix: String::new(),
            abs: canonical_root.to_path_buf(),
        });
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(invalid_params("`path` must be a non-empty relative path"));
    }
    if trimmed == "." || trimmed == "./" {
        return Ok(ResolvedScope::Dir {
            rel_prefix: String::new(),
            abs: canonical_root.to_path_buf(),
        });
    }
    let norm = normalize_repo_path(trimmed)
        .ok_or_else(|| invalid_params(format!("invalid or escaping `path`: {raw}")))?;
    if has_skipped_segment(&norm) {
        return Ok(ResolvedScope::Empty);
    }
    let candidate = canonical_root.join(&norm);
    let canon = fs::canonicalize(&candidate)
        .map_err(|e| invalid_params(format!("`path` not accessible in export: {e}")))?;
    if !canon.starts_with(canonical_root) {
        return Err(invalid_params("`path` escapes export root"));
    }
    if is_canonical_skipped(canonical_root, &canon) {
        return Ok(ResolvedScope::Empty);
    }
    if canon.is_dir() {
        Ok(ResolvedScope::Dir {
            rel_prefix: norm,
            abs: canon,
        })
    } else if canon.is_file() {
        Ok(ResolvedScope::File {
            rel_path: norm,
            abs: canon,
        })
    } else {
        Ok(ResolvedScope::Empty)
    }
}

fn is_skipped_name(name: &str) -> bool {
    name.eq_ignore_ascii_case(".git")
        || name.eq_ignore_ascii_case(".swarm")
        || name.eq_ignore_ascii_case(".swarm.toml")
}

fn has_skipped_segment(norm_path: &str) -> bool {
    norm_path.split('/').any(is_skipped_name)
}

fn is_canonical_skipped(canonical_root: &Path, canon: &Path) -> bool {
    canon.strip_prefix(canonical_root).is_ok_and(|rel| {
        rel.components()
            .any(|c| c.as_os_str().to_str().is_some_and(is_skipped_name))
    })
}

fn collect_export_files(
    canonical_root: &Path,
    scope: &ResolvedScope,
    glob: Option<&str>,
) -> Vec<(String, PathBuf)> {
    let mut files = Vec::new();
    match scope {
        ResolvedScope::Empty => return files,
        ResolvedScope::File { rel_path, abs } => {
            if matches_glob(rel_path, glob) && is_eligible_text_file(abs) {
                files.push((rel_path.clone(), abs.clone()));
            }
            return files;
        }
        ResolvedScope::Dir { rel_prefix, abs } => {
            let mut visited_dirs = HashSet::new();
            visited_dirs.insert(abs.clone());
            walk_dir(
                canonical_root,
                abs,
                rel_prefix,
                glob,
                &mut visited_dirs,
                &mut files,
            );
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files
}

fn walk_dir(
    canonical_root: &Path,
    dir: &Path,
    rel_prefix: &str,
    glob: Option<&str>,
    visited_dirs: &mut HashSet<PathBuf>,
    out: &mut Vec<(String, PathBuf)>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut sorted: Vec<(bool, String, PathBuf, fs::FileType)> = Vec::new();
    for entry in entries.flatten() {
        let os_name = entry.file_name();
        let Some(name) = os_name.to_str() else {
            continue;
        };
        if is_skipped_name(name) {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        sorted.push((ft.is_symlink(), name.to_owned(), entry.path(), ft));
    }
    // Walk real entries before symlinks and in sorted name order so duplicate canonical dirs
    // resolve deterministically to the real directory path across filesystems.
    sorted.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    for (_, name, entry_path, ft) in sorted {
        let rel = if rel_prefix.is_empty() {
            name
        } else {
            format!("{rel_prefix}/{name}")
        };
        if ft.is_symlink() {
            let Ok(canon) = fs::canonicalize(&entry_path) else {
                continue;
            };
            if !canon.starts_with(canonical_root) || is_canonical_skipped(canonical_root, &canon) {
                continue;
            }
            if canon.is_dir() {
                if visited_dirs.insert(canon.clone()) {
                    walk_dir(canonical_root, &canon, &rel, glob, visited_dirs, out);
                }
            } else if canon.is_file() && matches_glob(&rel, glob) && is_eligible_text_file(&canon) {
                out.push((rel, canon));
            }
        } else if ft.is_dir() {
            let Ok(canon) = fs::canonicalize(&entry_path) else {
                continue;
            };
            if canon.starts_with(canonical_root)
                && !is_canonical_skipped(canonical_root, &canon)
                && visited_dirs.insert(canon.clone())
            {
                walk_dir(canonical_root, &canon, &rel, glob, visited_dirs, out);
            }
        } else if ft.is_file() && matches_glob(&rel, glob) && is_eligible_text_file(&entry_path) {
            out.push((rel, entry_path));
        }
    }
}

fn matches_glob(rel_path: &str, glob: Option<&str>) -> bool {
    match glob {
        None => true,
        Some(pattern) => matches_owned_path(rel_path, pattern),
    }
}

fn is_eligible_text_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
        return false;
    }
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut prefix = [0u8; BINARY_PREFIX_BYTES];
    let Ok(n) = file.read(&mut prefix) else {
        return false;
    };
    !prefix[..n].contains(&0)
}

fn read_text_file(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return None;
    }
    let check_len = bytes.len().min(BINARY_PREFIX_BYTES);
    if bytes[..check_len].contains(&0) {
        return None;
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn run_search(
    files: &[(String, PathBuf)],
    terms: &[String],
    case_insensitive: bool,
    max_results: usize,
) -> String {
    let body_budget = MAX_OUTPUT_BYTES.saturating_sub(TRUNCATION_RESERVE);
    let mut out = String::new();
    let mut count = 0usize;
    let mut truncation_note: Option<String> = None;

    'outer: for (rel_path, full_path) in files {
        let Some(text) = read_text_file(full_path) else {
            continue;
        };
        for (idx, raw_line) in text.lines().enumerate() {
            let matched = if case_insensitive {
                let lower = raw_line.to_lowercase();
                terms.iter().any(|t| lower.contains(t.as_str()))
            } else {
                terms.iter().any(|t| raw_line.contains(t.as_str()))
            };
            if !matched {
                continue;
            }
            if count >= max_results {
                truncation_note = Some(format!(
                    "... (truncated: reached max_results={max_results})"
                ));
                break 'outer;
            }
            let snippet = truncate_snippet(raw_line, MAX_SNIPPET_CHARS);
            let formatted = format!("{rel_path}:{}: {snippet}", idx + 1);
            let sep = usize::from(!out.is_empty());
            if out.len() + sep + formatted.len() > body_budget {
                truncation_note = Some("... (truncated: reached 32 KiB output limit)".to_owned());
                break 'outer;
            }
            if sep == 1 {
                out.push('\n');
            }
            out.push_str(&formatted);
            count += 1;
        }
    }

    append_truncation_note(&mut out, truncation_note.as_deref());
    out
}

fn format_file_list(files: &[(String, PathBuf)], max_results: usize) -> String {
    let body_budget = MAX_OUTPUT_BYTES.saturating_sub(TRUNCATION_RESERVE);
    let mut out = String::new();
    let mut truncation_note: Option<String> = None;

    for (idx, (rel_path, _)) in files.iter().enumerate() {
        if idx >= max_results {
            truncation_note = Some(format!(
                "... (truncated: showing {max_results} of {} files)",
                files.len()
            ));
            break;
        }
        let sep = usize::from(!out.is_empty());
        if out.len() + sep + rel_path.len() > body_budget {
            truncation_note = Some("... (truncated: reached 32 KiB output limit)".to_owned());
            break;
        }
        if sep == 1 {
            out.push('\n');
        }
        out.push_str(rel_path);
    }

    append_truncation_note(&mut out, truncation_note.as_deref());
    out
}

fn append_truncation_note(out: &mut String, note: Option<&str>) {
    let Some(note) = note else {
        return;
    };
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(note);
}

fn truncate_snippet(line: &str, max_chars: usize) -> String {
    let trimmed = line.trim_end_matches('\r');
    match trimmed.char_indices().nth(max_chars) {
        Some((idx, _)) => format!("{}...", &trimmed[..idx]),
        None => trimmed.to_owned(),
    }
}
