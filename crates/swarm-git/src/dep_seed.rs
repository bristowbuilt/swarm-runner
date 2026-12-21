//! Copy-on-write dependency-seed reuse for isolated check `CARGO_TARGET_DIR`s.
//!
//! Clones compiled third-party dependencies from `<run_dir>/check-dep-seed` (or an ignored
//! `<repo_root>/target`) and strips every workspace crate's build outputs, fingerprints,
//! `deps/` entries, lock files, `examples/`, and `incremental/` caches so workspace code
//! always compiles fresh against the check worktree.

use std::path::Path;
use std::process::Stdio;

use crate::cache::strip_incremental;
use crate::cmd::{git_bool, remove_path};
use crate::error::GitError;

/// Resolves Cargo package names for a repo's root package and `[workspace].members`.
/// Fails closed (`None`) on missing manifests, unreadable files, non-`/*` globs, or parent paths.
pub(crate) fn workspace_package_names(repo_root: &Path) -> Option<Vec<String>> {
    let root_text = std::fs::read_to_string(repo_root.join("Cargo.toml")).ok()?;
    let mut names = Vec::new();
    if let Some(pkg) = parse_toml_package_name(&root_text) {
        names.push(pkg);
    }
    let members = parse_toml_workspace_members(&root_text)?;
    for pat in members {
        if pat.is_empty()
            || Path::new(&pat).is_absolute()
            || Path::new(&pat)
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return None;
        }
        if let Some(prefix) = pat.strip_suffix("/*") {
            if prefix.is_empty() || prefix.contains(['*', '?', '[']) {
                return None;
            }
            for entry in std::fs::read_dir(repo_root.join(prefix)).ok()? {
                let path = entry.ok()?.path();
                if path.is_dir() && path.join("Cargo.toml").is_file() {
                    let text = std::fs::read_to_string(path.join("Cargo.toml")).ok()?;
                    names.push(parse_toml_package_name(&text)?);
                }
            }
        } else if pat.contains(['*', '?', '[']) {
            return None;
        } else {
            let text = std::fs::read_to_string(repo_root.join(&pat).join("Cargo.toml")).ok()?;
            names.push(parse_toml_package_name(&text)?);
        }
    }
    names.sort();
    names.dedup();
    (!names.is_empty()).then_some(names)
}

fn strip_toml_comment(line: &str) -> &str {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        match quote {
            Some('"') if escaped => escaped = false,
            Some('"') if ch == '\\' => escaped = true,
            Some(q) if ch == q => quote = None,
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch == '#' => return &line[..idx],
            Some(_) | None => {}
        }
    }
    line
}

fn parse_toml_str(raw: &str) -> Option<String> {
    let s = raw.trim();
    if let Some(inner) = s.strip_prefix('"').and_then(|r| r.strip_suffix('"')) {
        Some(inner.to_owned())
    } else {
        s.strip_prefix('\'')
            .and_then(|r| r.strip_suffix('\''))
            .map(str::to_owned)
    }
}

fn parse_toml_package_name(text: &str) -> Option<String> {
    let mut in_package = false;
    for raw in text.lines() {
        let line = strip_toml_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_package = line[1..line.len() - 1].trim() == "package";
            continue;
        }
        if in_package
            && let Some((k, v)) = line.split_once('=')
            && k.trim() == "name"
        {
            return parse_toml_str(v);
        }
    }
    None
}

fn parse_toml_workspace_members(text: &str) -> Option<Vec<String>> {
    let (mut in_ws, mut collecting, mut buf) = (false, false, String::new());
    for raw in text.lines() {
        let line = strip_toml_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if collecting {
            buf.push(' ');
            buf.push_str(line);
        } else {
            if line.starts_with('[') && line.ends_with(']') {
                in_ws = line[1..line.len() - 1].trim() == "workspace";
                continue;
            }
            if in_ws
                && let Some((k, v)) = line.split_once('=')
                && k.trim() == "members"
            {
                let rest = v.trim();
                let after = rest.strip_prefix('[')?;
                collecting = true;
                buf.push_str(after);
            }
        }
        if collecting && let Some((inside, _)) = buf.split_once(']') {
            let mut out = Vec::new();
            for item in inside.split(',') {
                let item = item.trim();
                if !item.is_empty() {
                    out.push(parse_toml_str(item)?);
                }
            }
            return Some(out);
        }
    }
    (!collecting).then(Vec::new)
}

async fn strip_profile_dir(profile: &Path, ws_packages: &[String]) -> Result<(), GitError> {
    for rel in [
        ".cargo-lock",
        ".cargo-build-lock",
        ".cargo-artifact-lock",
        "examples",
    ] {
        remove_path(&profile.join(rel)).await?;
    }
    let mut names = Vec::new();
    for pkg in ws_packages {
        names.push(pkg.clone());
        let under = pkg.replace('-', "_");
        if under != *pkg {
            names.push(under);
        }
    }
    let build_dir = profile.join("build");
    if build_dir.is_dir() {
        for name in &names {
            remove_path(&build_dir.join(name)).await?;
        }
    }
    let fp_dir = profile.join(".fingerprint");
    if fp_dir.is_dir() {
        let mut entries = tokio::fs::read_dir(&fp_dir).await?;
        while let Some(e) = entries.next_entry().await? {
            let fname = e.file_name();
            let s = fname.to_string_lossy();
            if names
                .iter()
                .any(|n| s.starts_with(n.as_str()) && s.as_bytes().get(n.len()) == Some(&b'-'))
            {
                remove_path(&e.path()).await?;
            }
        }
    }
    let deps_dir = profile.join("deps");
    if deps_dir.is_dir() {
        let mut entries = tokio::fs::read_dir(&deps_dir).await?;
        while let Some(e) = entries.next_entry().await? {
            let fname = e.file_name();
            let s = fname.to_string_lossy();
            let stem = s.strip_prefix("lib").unwrap_or(&s);
            if names.iter().any(|n| {
                stem.starts_with(n.as_str()) && stem.as_bytes().get(n.len()) == Some(&b'-')
            }) {
                remove_path(&e.path()).await?;
            }
        }
    }
    Ok(())
}

async fn strip_workspace_artifacts(target: &Path, ws_packages: &[String]) -> Result<(), GitError> {
    strip_incremental(target).await?;
    let mut level1 = tokio::fs::read_dir(target).await?;
    while let Some(a) = level1.next_entry().await? {
        if !a.file_type().await?.is_dir() {
            continue;
        }
        strip_profile_dir(&a.path(), ws_packages).await?;
        let mut level2 = tokio::fs::read_dir(a.path()).await?;
        while let Some(b) = level2.next_entry().await? {
            let skip = matches!(
                b.file_name().to_str(),
                Some("build" | "deps" | "incremental" | ".fingerprint" | "examples")
            );
            if !skip && b.file_type().await?.is_dir() {
                strip_profile_dir(&b.path(), ws_packages).await?;
            }
        }
    }
    Ok(())
}

/// CoW-clones third-party dependency artifacts from `seed_dir` (preferred) or ignored
/// `<repo_root>/target` into `target_dir` and strips all workspace crate artifacts and
/// incremental caches so every workspace crate compiles fresh against the check worktree.
pub async fn warm_check_target_dir(
    repo_root: &Path,
    target_dir: &Path,
    seed_dir: &Path,
) -> Result<bool, GitError> {
    if !cfg!(target_os = "macos") || tokio::fs::symlink_metadata(target_dir).await.is_ok() {
        return Ok(false);
    }
    let Some(ws_packages) = workspace_package_names(repo_root) else {
        return Ok(false);
    };
    let src = if seed_dir.is_dir() {
        seed_dir.to_path_buf()
    } else {
        let repo_target = repo_root.join("target");
        if repo_target.is_dir()
            && git_bool(repo_root, &["check-ignore", "-q", "--", "target"]).await?
        {
            repo_target
        } else {
            return Ok(false);
        }
    };
    let status = swarm_sandbox::platform::command_with_path("cp")
        .arg("-cR")
        .arg("--")
        .arg(&src)
        .arg(target_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status()
        .await?;
    if !status.success() {
        remove_path(target_dir).await?;
        return Ok(false);
    }
    strip_workspace_artifacts(target_dir, &ws_packages).await?;
    Ok(true)
}

/// Strips workspace crate artifacts from `target_dir` and promotes it atomically to `seed_dir`
/// if no seed exists yet, so later checks reuse compiled third-party dependencies.
pub async fn promote_check_dep_seed(
    repo_root: &Path,
    target_dir: &Path,
    seed_dir: &Path,
) -> Result<bool, GitError> {
    if !cfg!(target_os = "macos") || seed_dir.exists() || !target_dir.is_dir() {
        return Ok(false);
    }
    let Some(ws_packages) = workspace_package_names(repo_root) else {
        return Ok(false);
    };
    strip_workspace_artifacts(target_dir, &ws_packages).await?;
    Ok(tokio::fs::rename(target_dir, seed_dir).await.is_ok())
}
