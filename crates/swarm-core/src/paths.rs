use crate::error::CoreError;

/// Normalizes a repo-relative path (`/` separators, no leading `./`), rejecting
/// absolute paths, `..` traversal, NUL bytes, and empty strings.
pub fn normalize_repo_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    let replaced = trimmed.replace('\\', "/");
    let mut norm = replaced.as_str();
    while let Some(rest) = norm.strip_prefix("./") {
        norm = rest;
    }
    if norm.starts_with('/') || has_windows_drive_prefix(norm) {
        return None;
    }
    let stripped = norm.trim_end_matches('/');
    if stripped.is_empty() {
        return None;
    }
    if stripped.split('/').any(|seg| seg == "..") {
        return None;
    }
    Some(stripped.to_owned())
}

fn has_windows_drive_prefix(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn pattern_prefix(norm: &str) -> &str {
    norm.split_once('*')
        .map_or(norm, |(head, _)| head)
        .trim_end_matches('/')
}

fn is_dir_prefix(prefix: &str, path: &str) -> bool {
    !prefix.is_empty()
        && path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Returns `true` when two repo-relative path patterns refer to overlapping files or directories.
pub fn paths_overlap(a: &str, b: &str) -> bool {
    let (Some(na), Some(nb)) = (normalize_repo_path(a), normalize_repo_path(b)) else {
        return false;
    };
    if na.starts_with('*') || nb.starts_with('*') {
        return true;
    }
    let (pa, pb) = (pattern_prefix(&na), pattern_prefix(&nb));
    pa == pb || is_dir_prefix(pa, pb) || is_dir_prefix(pb, pa)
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

fn is_protected_swarm_config(norm_path: &str) -> bool {
    norm_path == ".swarm" || norm_path.starts_with(".swarm/") || norm_path == ".swarm.toml"
}

fn pattern_explicitly_grants_swarm(pattern: &str) -> bool {
    normalize_repo_path(pattern)
        .is_some_and(|p| p == ".swarm" || p.starts_with(".swarm/") || p == ".swarm.toml")
}

/// Validates that every changed file falls inside `owned_paths` and protects `.swarm/**`
/// and `.swarm.toml` unless explicitly named by an owned-path entry.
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
