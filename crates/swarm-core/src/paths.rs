use std::collections::BTreeSet;

use crate::config::ChecksConfig;
use crate::error::CoreError;

pub(crate) fn is_concrete_path(path: &str) -> bool {
    normalize_repo_path(path).as_deref() == Some(path)
        // Brackets are literal in the ownership matcher and approved file sets.
        && !path.chars().any(|c| "*?:\\".contains(c) || c.is_control())
        && !path.split('/').any(|p| p.eq_ignore_ascii_case(".git"))
        && !path.split("#L").skip(1).any(|n| n.starts_with(|c: char| c.is_ascii_digit()))
}

/// Normalizes a repo-relative path (`/` separators, collapsing `.` and `//`),
/// rejecting empty paths, `.` itself, absolute paths, Windows drives, `..`, and NUL bytes.
pub fn normalize_repo_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    let replaced = trimmed.replace('\\', "/");
    if replaced.starts_with('/') || has_windows_drive_prefix(&replaced) {
        return None;
    }
    let mut parts = Vec::new();
    for seg in replaced.split('/') {
        match seg {
            "" | "." => {}
            ".." => return None,
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

fn has_windows_drive_prefix(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn is_dir_prefix(prefix: &str, path: &str) -> bool {
    !prefix.is_empty()
        && path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Returns `true` when two repo-relative path patterns can match a common file path.
pub fn paths_overlap(a: &str, b: &str) -> bool {
    let (Some(na), Some(nb)) = (normalize_repo_path(a), normalize_repo_path(b)) else {
        return false;
    };
    let segs_a = expand_pattern_segments(&na);
    let segs_b = expand_pattern_segments(&nb);
    segs_overlap(&segs_a, &segs_b)
}

fn expand_pattern_segments(norm: &str) -> Vec<&str> {
    let mut segs: Vec<&str> = Vec::new();
    for seg in norm.split('/') {
        if seg == "**" && segs.last() == Some(&"**") {
            continue;
        }
        segs.push(seg);
    }
    if !norm.contains('*') && segs.last() != Some(&"**") {
        segs.push("**");
    }
    segs
}

fn segs_overlap(a: &[&str], b: &[&str]) -> bool {
    let cols = b.len() + 1;
    let mut memo = vec![None; (a.len() + 1) * cols];
    segs_overlap_dp(a, b, 0, 0, cols, &mut memo)
}

fn segs_overlap_dp(
    a: &[&str],
    b: &[&str],
    i: usize,
    j: usize,
    cols: usize,
    memo: &mut [Option<bool>],
) -> bool {
    let slot = i * cols + j;
    if let Some(cached) = memo[slot] {
        return cached;
    }
    let res = match (a.get(i), b.get(j)) {
        (None, None) => true,
        (Some(&"**"), Some(&"**")) => {
            segs_overlap_dp(a, b, i + 1, j, cols, memo)
                || segs_overlap_dp(a, b, i, j + 1, cols, memo)
        }
        (_, Some(&"**")) => {
            segs_overlap_dp(a, b, i, j + 1, cols, memo)
                || (i < a.len() && segs_overlap_dp(a, b, i + 1, j, cols, memo))
        }
        (Some(&"**"), _) => {
            segs_overlap_dp(a, b, i + 1, j, cols, memo)
                || (j < b.len() && segs_overlap_dp(a, b, i, j + 1, cols, memo))
        }
        (Some(&sa), Some(&sb)) => {
            single_seg_overlap(sa, sb) && segs_overlap_dp(a, b, i + 1, j + 1, cols, memo)
        }
        _ => false,
    };
    memo[slot] = Some(res);
    res
}

fn single_seg_overlap(sa: &str, sb: &str) -> bool {
    if !sa.contains('*') {
        return match_glob_part(sa, sb);
    }
    if !sb.contains('*') {
        return match_glob_part(sb, sa);
    }
    let (pre_a, suf_a) = split_glob_edges(sa);
    let (pre_b, suf_b) = split_glob_edges(sb);
    let prefix_ok = pre_a.starts_with(pre_b) || pre_b.starts_with(pre_a);
    let suffix_ok = suf_a.ends_with(suf_b) || suf_b.ends_with(suf_a);
    prefix_ok && suffix_ok
}

fn split_glob_edges(pat: &str) -> (&str, &str) {
    let first = pat.find('*').unwrap_or(pat.len());
    let last = pat.rfind('*').unwrap_or(0);
    let pre = &pat[..first];
    let suf = if last < pat.len() {
        &pat[(last + 1)..]
    } else {
        ""
    };
    (pre, suf)
}

/// Returns `true` if a normalized repo-relative `changed` path is covered by `pattern`.
pub fn matches_owned_path(changed: &str, pattern: &str) -> bool {
    let (Some(path), Some(pat)) = (normalize_repo_path(changed), normalize_repo_path(pattern))
    else {
        return false;
    };
    if !pat.contains('*') {
        return path == pat || is_dir_prefix(&pat, &path);
    }
    let target_segs: Vec<&str> = path.split('/').collect();
    let glob_segs: Vec<&str> = pat.split('/').collect();
    match_segments(&target_segs, &glob_segs)
}

fn match_segments(path: &[&str], pat: &[&str]) -> bool {
    match (path.first(), pat.first()) {
        (None, None) => true,
        (_, Some(&"**")) => {
            match_segments(path, &pat[1..]) || (!path.is_empty() && match_segments(&path[1..], pat))
        }
        (Some(p_seg), Some(g_seg)) => {
            match_glob_part(p_seg, g_seg) && match_segments(&path[1..], &pat[1..])
        }
        _ => false,
    }
}

fn match_glob_part(text: &str, pat: &str) -> bool {
    let t = text.as_bytes();
    let p = pat.as_bytes();
    let (mut ti, mut pi) = (0usize, 0usize);
    let (mut wildcard_idx, mut text_backtrack) = (None::<usize>, 0usize);

    while ti < t.len() {
        if pi < p.len() && p[pi] == t[ti] {
            ti += 1;
            pi += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            wildcard_idx = Some(pi);
            text_backtrack = ti;
            pi += 1;
        } else if let Some(sp) = wildcard_idx {
            text_backtrack += 1;
            ti = text_backtrack;
            pi = sp + 1;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

/// `.swarm`, `.swarm/**` or `.swarm.toml` (of a normalized path). ASCII-case-insensitive so
/// `.SWARM.TOML` / `.Swarm/x` cannot slip past on case-insensitive filesystems (macOS, Windows).
pub fn is_protected_swarm_config(norm_path: &str) -> bool {
    let lower = norm_path.to_ascii_lowercase();
    lower == ".swarm" || lower.starts_with(".swarm/") || lower == ".swarm.toml"
}

fn pattern_explicitly_grants_swarm(pattern: &str) -> bool {
    normalize_repo_path(pattern).is_some_and(|p| is_protected_swarm_config(&p))
}

/// Returns `true` when any path segment is `.gitattributes` (ASCII-case-insensitive so
/// `.GitAttributes` cannot slip past on case-insensitive filesystems).
pub fn is_protected_gitattributes(norm_path: &str) -> bool {
    norm_path
        .split('/')
        .any(|seg| seg.eq_ignore_ascii_case(".gitattributes"))
}

fn pattern_explicitly_grants_gitattributes(pattern: &str) -> bool {
    normalize_repo_path(pattern).is_some_and(|p| {
        p.split('/')
            .next_back()
            .is_some_and(|seg| seg.eq_ignore_ascii_case(".gitattributes"))
    })
}

/// Validates that every changed file falls inside `owned_paths` and protects `.swarm/**`,
/// `.swarm.toml`, and `.gitattributes` unless explicitly named by an owned-path entry.
pub fn verify_owned_paths(
    changed_files: &[String],
    owned_paths: &[String],
) -> Result<(), Vec<CoreError>> {
    if changed_files.is_empty() {
        return Ok(());
    }
    let mut errors = Vec::new();
    if owned_paths.is_empty() {
        for file in changed_files {
            errors.push(CoreError::OwnedPathViolation {
                path: file.clone(),
                reason: "worker has no owned_paths configured".to_owned(),
            });
        }
        return Err(errors);
    }

    for raw in changed_files {
        let Some(norm) = normalize_repo_path(raw) else {
            errors.push(CoreError::OwnedPathViolation {
                path: raw.clone(),
                reason: "invalid or non-repo-relative path".to_owned(),
            });
            continue;
        };
        if is_protected_swarm_config(&norm) {
            let explicit_ok = owned_paths
                .iter()
                .any(|pat| pattern_explicitly_grants_swarm(pat) && matches_owned_path(&norm, pat));
            if !explicit_ok {
                errors.push(CoreError::OwnedPathViolation {
                    path: norm,
                    reason:
                        ".swarm/** and .swarm.toml cannot be modified without explicit ownership"
                            .to_owned(),
                });
            }
            continue;
        }
        if is_protected_gitattributes(&norm) {
            let explicit_ok = owned_paths.iter().any(|pat| {
                pattern_explicitly_grants_gitattributes(pat) && matches_owned_path(&norm, pat)
            });
            if !explicit_ok {
                errors.push(CoreError::OwnedPathViolation {
                    path: norm,
                    reason: ".gitattributes cannot be modified without explicit ownership"
                        .to_owned(),
                });
            }
            continue;
        }
        if !owned_paths.iter().any(|pat| matches_owned_path(&norm, pat)) {
            errors.push(CoreError::OwnedPathViolation {
                path: norm,
                reason: "file is outside worker's owned_paths".to_owned(),
            });
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// Validates builder changes against both `owned_paths` and locked spec test files.
///
/// `changed_files` MUST be diffed across `spec.commit_sha..builder_commit_sha` (not
/// `base_sha..builder_commit_sha`), so the spec author's own test-file commit is never
/// mistaken for a builder edit of a locked spec file.
pub fn verify_builder_paths(
    changed_files: &[String],
    owned_paths: &[String],
    locked_spec_paths: &[String],
) -> Result<(), Vec<CoreError>> {
    let mut errors = verify_owned_paths(changed_files, owned_paths)
        .err()
        .unwrap_or_default();
    for raw in changed_files {
        if let Some(norm) = normalize_repo_path(raw)
            && locked_spec_paths
                .iter()
                .filter_map(|p| normalize_repo_path(p))
                .any(|locked| locked == norm)
        {
            errors.push(CoreError::OwnedPathViolation {
                path: norm,
                reason: "cannot modify locked PDD spec test file".to_owned(),
            });
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// Returns `true` for paths excluded from `code_tree_oid` so adding formal or benchmark
/// artifacts does not invalidate passing code proofs.
pub fn is_code_tree_excluded(path: &str) -> bool {
    normalize_repo_path(path).is_some_and(|norm| {
        norm == ".swarm/formal"
            || norm.starts_with(".swarm/formal/")
            || norm == ".swarm/bench"
            || norm.starts_with(".swarm/bench/")
    })
}

const EDITABLE_MANIFEST_BASENAMES: &[&str] = &[
    "Cargo.toml",
    "Cargo.lock",
    "package.json",
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "tsconfig.json",
    "pyproject.toml",
    "requirements.txt",
    "setup.py",
    "Package.swift",
    "Package.resolved",
    "project.yml",
    "Makefile",
];

fn is_editable_project_manifest(norm_path: &str) -> bool {
    let basename = norm_path.rsplit('/').next().unwrap_or(norm_path);
    EDITABLE_MANIFEST_BASENAMES.contains(&basename)
        || norm_path
            .split('/')
            .any(|seg| seg.ends_with(".xcodeproj") || seg.ends_with(".xcworkspace"))
}

fn cargo_test_args_start(cmd: &[String]) -> Option<usize> {
    let bin = cmd.first()?.rsplit(['/', '\\']).next()?;
    if bin != "cargo" && bin != "cargo.exe" {
        return None;
    }
    let mut i = 1;
    while cmd.get(i).is_some_and(|arg| arg.starts_with('+')) {
        i += 1;
    }
    match (
        cmd.get(i).map(String::as_str),
        cmd.get(i + 1).map(String::as_str),
    ) {
        (Some("test"), _) => Some(i + 1),
        (Some("nextest"), Some("run")) => Some(i + 2),
        _ => None,
    }
}

fn is_valid_test_target(target: &str) -> bool {
    !target.is_empty()
        && !target.starts_with('-')
        && !target.contains(['/', '\\', '\0'])
        && target != "."
        && target != ".."
}

fn collect_cargo_test_targets<'a>(cmd: &'a [String], targets: &mut BTreeSet<&'a str>) {
    let Some(mut i) = cargo_test_args_start(cmd) else {
        return;
    };
    while let Some(arg) = cmd.get(i) {
        if arg == "--" {
            break;
        }
        if arg == "--test"
            && let Some(target) = cmd.get(i + 1).map(String::as_str)
            && is_valid_test_target(target)
        {
            targets.insert(target);
            i += 2;
            continue;
        }
        if let Some(t) = arg
            .strip_prefix("--test=")
            .filter(|s| is_valid_test_target(s))
        {
            targets.insert(t);
        }
        i += 1;
    }
}

/// Sorted, deduplicated normalized repo-relative files referenced in `checks.fast` or
/// `checks.full` argv tokens that exist in `base_files`, excluding standard editable manifests.
/// Also protects committed `tests/<target>.rs` and `**/tests/<target>.rs` files referenced
/// via `cargo test` or `cargo nextest run` `--test <target>` / `--test=<target>`.
pub fn protected_check_paths(checks: &ChecksConfig, base_files: &[String]) -> Vec<String> {
    let base_set: BTreeSet<String> = base_files
        .iter()
        .filter_map(|p| normalize_repo_path(p))
        .collect();
    if base_set.is_empty() {
        return Vec::new();
    }
    let mut protected = BTreeSet::new();
    let mut test_targets = BTreeSet::new();
    for cmd in checks.fast.iter().chain(&checks.full) {
        for arg in cmd {
            if let Some(norm) = normalize_repo_path(arg)
                && base_set.contains(&norm)
                && !is_editable_project_manifest(&norm)
            {
                protected.insert(norm);
            }
        }
        collect_cargo_test_targets(cmd, &mut test_targets);
    }
    if !test_targets.is_empty() {
        let patterns: Vec<(String, String)> = test_targets
            .into_iter()
            .map(|t| (format!("tests/{t}.rs"), format!("/tests/{t}.rs")))
            .collect();
        for file in &base_set {
            if !is_editable_project_manifest(file)
                && patterns
                    .iter()
                    .any(|(exact, suffix)| file == exact || file.ends_with(suffix))
            {
                protected.insert(file.clone());
            }
        }
    }
    protected.into_iter().collect()
}

/// Rejects edits to `[checks]` script files committed at `base_sha` (ASCII case-insensitive).
pub fn verify_protected_check_paths(
    changed_files: &[String],
    protected_paths: &[String],
) -> Result<(), Vec<CoreError>> {
    if changed_files.is_empty() || protected_paths.is_empty() {
        return Ok(());
    }
    let protected_lower: BTreeSet<String> = protected_paths
        .iter()
        .filter_map(|p| normalize_repo_path(p))
        .map(|p| p.to_ascii_lowercase())
        .collect();
    if protected_lower.is_empty() {
        return Ok(());
    }
    let mut errors = Vec::new();
    for raw in changed_files {
        if let Some(norm) = normalize_repo_path(raw)
            && protected_lower.contains(&norm.to_ascii_lowercase())
        {
            errors.push(CoreError::OwnedPathViolation {
                path: norm,
                reason: "cannot modify protected [checks] file from base commit".to_owned(),
            });
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}
