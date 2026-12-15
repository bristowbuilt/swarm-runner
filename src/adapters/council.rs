//! Council runtime adapters: detached `.swarm/`-free blind snapshot materialization.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use thiserror::Error;
use uuid::Uuid;

/// Maximum size of `.council-diff/DIFF.patch` before clean line-boundary truncation with footer.
const MAX_COUNCIL_DIFF_PATCH_BYTES: usize = 512 * 1024;

/// Largest changed file copied, as it was at the base commit, into `.council-diff/base/`.
const MAX_COUNCIL_BASE_FILE_BYTES: usize = 256 * 1024;

/// Pathspecs excluding top-level and nested `.swarm/**` paths from blind council diff artifacts.
const SWARM_DIFF_EXCLUDE_PATHSPECS: &[&str] = &[
    "--",
    ".",
    ":(exclude).swarm",
    ":(exclude).swarm/**",
    ":(glob,exclude)**/.swarm",
    ":(glob,exclude)**/.swarm/**",
];

/// Errors raised while preparing blind council snapshots or running council adapter steps.
#[derive(Debug, Error)]
pub enum CouncilAdapterError {
    #[error("I/O error in council adapter: {0}")]
    Io(#[from] std::io::Error),
    #[error("git error in council adapter: {0}")]
    Git(String),
}

/// Detached read-only snapshot of `commit_ref` with `.swarm/` physically excluded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlindSnapshot {
    pub root: PathBuf,
    pub commit_sha: String,
}

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn run_git_capture(
    repo_root: &Path,
    args: &[&str],
    index_file: Option<&Path>,
) -> Result<String, CouncilAdapterError> {
    let mut cmd = Command::new("git");
    cmd.args(args).current_dir(repo_root);
    if let Some(idx) = index_file {
        cmd.env("GIT_INDEX_FILE", idx);
    }
    let output = cmd.output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(CouncilAdapterError::Git(format!(
            "git {} failed (exit {:?}): {stderr}",
            args.join(" "),
            output.status.code()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn strip_forbidden_dirs_recursive(dir: &Path) -> Result<(), std::io::Error> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let meta = fs::symlink_metadata(&path)?;
        if name_str.eq_ignore_ascii_case(".swarm") || name_str.eq_ignore_ascii_case(".git") {
            if meta.is_dir() && !meta.file_type().is_symlink() {
                fs::remove_dir_all(&path)?;
            } else {
                fs::remove_file(&path)?;
            }
            continue;
        }
        if meta.is_dir() && !meta.file_type().is_symlink() {
            strip_forbidden_dirs_recursive(&path)?;
        }
    }
    Ok(())
}

fn run_git_capture_raw(repo_root: &Path, args: &[&str]) -> Result<String, CouncilAdapterError> {
    Ok(String::from_utf8_lossy(&run_git_capture_bytes(repo_root, args)?).into_owned())
}

fn run_git_capture_bytes(repo_root: &Path, args: &[&str]) -> Result<Vec<u8>, CouncilAdapterError> {
    let output = Command::new("git")
        .args(args)
        .current_dir(repo_root)
        .output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(CouncilAdapterError::Git(format!(
            "git {} failed (exit {:?}): {stderr}",
            args.join(" "),
            output.status.code()
        )));
    }
    Ok(output.stdout)
}

/// `raw` (a `git diff` patch) with every dependency lockfile's file diff moved after the others,
/// so the size cap cuts lockfiles first.
fn order_lockfiles_last(raw: &str) -> String {
    let mut chunks: Vec<&str> = Vec::new();
    let mut start = 0;
    for (idx, _) in raw.match_indices("diff --git ") {
        if idx > start && raw[..idx].ends_with('\n') {
            chunks.push(&raw[start..idx]);
            start = idx;
        }
    }
    chunks.push(&raw[start..]);
    let is_lockfile = |chunk: &str| {
        chunk
            .lines()
            .next()
            .and_then(|header| header.rsplit_once(" b/"))
            .is_some_and(|(_, path)| {
                crate::core::council::is_council_lockfile_path(path.trim_matches('"'))
            })
    };
    let (locks, rest): (Vec<&str>, Vec<&str>) = chunks.into_iter().partition(|c| is_lockfile(c));
    let mut out = rest.concat();
    out.push_str(&locks.concat());
    out
}

/// Writes `.council-diff/base/<path>` for each of `changed` that existed at `base_sha`, is safe
/// to write, is UTF-8 text without NUL bytes and is at most 256 KB.
fn write_council_base_files(
    repo_root: &Path,
    base_sha: &str,
    changed: &[&str],
    base_dir: &Path,
) -> Result<(), CouncilAdapterError> {
    fs::create_dir_all(base_dir)?;
    // ponytail: one `git cat-file` per changed file; batch with `--batch` if huge diffs get slow.
    for rel in changed {
        if !crate::core::council::is_safe_council_base_rel_path(rel) {
            continue;
        }
        let Ok(bytes) = run_git_capture_bytes(
            repo_root,
            &["cat-file", "blob", &format!("{base_sha}:{rel}")],
        ) else {
            continue;
        };
        if bytes.len() > MAX_COUNCIL_BASE_FILE_BYTES || bytes.contains(&0) {
            continue;
        }
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        let dest = base_dir.join(rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(dest, text)?;
    }
    Ok(())
}

fn truncate_diff_patch(raw: &str, max_bytes: usize) -> String {
    if raw.len() <= max_bytes {
        return raw.to_owned();
    }
    let mut end = max_bytes.min(raw.len());
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    if let Some(last_nl) = raw[..end].rfind('\n') {
        end = last_nl + 1;
    }
    let prefix = &raw[..end];
    format!(
        "{prefix}\n... [DIFF.patch truncated at {} of {} bytes; inspect `.council-diff/CHANGED_FILES.txt` and read individual files in the snapshot for full contents.]\n",
        prefix.len(),
        raw.len()
    )
}

fn write_council_diff_artifacts(
    repo_root: &Path,
    base_ref: &str,
    commit_sha: &str,
    dest_dir: &Path,
    check_results: Option<&str>,
) -> Result<(), CouncilAdapterError> {
    let trimmed_base = base_ref.trim();
    if trimmed_base.is_empty() {
        return Ok(());
    }
    let base_rev_spec = format!("{trimmed_base}^{{commit}}");
    let base_sha =
        match run_git_capture(repo_root, &["rev-parse", "--verify", &base_rev_spec], None) {
            Ok(sha) if !sha.is_empty() => sha,
            Ok(_) => {
                tracing::warn!(
                    base_ref = %trimmed_base,
                    "skipping .council-diff artifact because base_ref resolved to an empty SHA"
                );
                return Ok(());
            }
            Err(err) => {
                tracing::warn!(
                    base_ref = %trimmed_base,
                    error = %err,
                    "skipping .council-diff artifact because base_ref could not be resolved"
                );
                return Ok(());
            }
        };

    let range = format!("{base_sha}..{commit_sha}");
    let mut name_status_args = vec![
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--name-status",
        range.as_str(),
    ];
    name_status_args.extend_from_slice(SWARM_DIFF_EXCLUDE_PATHSPECS);
    let changed_files = run_git_capture_raw(repo_root, &name_status_args)?;

    let mut patch_args = vec!["diff", "--no-color", "--no-ext-diff", range.as_str()];
    patch_args.extend_from_slice(SWARM_DIFF_EXCLUDE_PATHSPECS);
    let raw_patch = run_git_capture_raw(repo_root, &patch_args)?;
    let bounded_patch = truncate_diff_patch(
        &order_lockfiles_last(&raw_patch),
        MAX_COUNCIL_DIFF_PATCH_BYTES,
    );

    let mut stat_args = vec![
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--stat=1000",
        range.as_str(),
    ];
    stat_args.extend_from_slice(SWARM_DIFF_EXCLUDE_PATHSPECS);
    let diff_stat = run_git_capture_raw(repo_root, &stat_args)?;

    let mut names_args = vec![
        "diff",
        "--no-color",
        "--name-only",
        "--no-renames",
        "-z",
        range.as_str(),
    ];
    names_args.extend_from_slice(SWARM_DIFF_EXCLUDE_PATHSPECS);
    let names = run_git_capture_raw(repo_root, &names_args)?;
    let changed: Vec<&str> = names.split('\0').filter(|p| !p.is_empty()).collect();

    let diff_dir = dest_dir.join(".council-diff");
    fs::create_dir_all(&diff_dir)?;
    fs::write(diff_dir.join("CHANGED_FILES.txt"), changed_files.as_bytes())?;
    fs::write(diff_dir.join("DIFF.patch"), bounded_patch.as_bytes())?;
    fs::write(diff_dir.join("DIFF_STAT.txt"), diff_stat.as_bytes())?;
    write_council_base_files(repo_root, &base_sha, &changed, &diff_dir.join("base"))?;
    if let Some(results) = check_results {
        fs::write(diff_dir.join("CHECK_RESULTS.txt"), results.as_bytes())?;
    }
    Ok(())
}

/// Materializes a clean detached snapshot of `commit_ref` into `dest_dir` with `.swarm/`
/// physically excluded/removed so blind judges cannot access `run.db`, `plan.json`,
/// `notes/*.md`, `.swarm/advisor.md`, or board chatter.
pub fn materialize_blind_snapshot(
    repo_root: &Path,
    commit_ref: &str,
    dest_dir: &Path,
) -> Result<BlindSnapshot, CouncilAdapterError> {
    materialize_blind_snapshot_with_base(repo_root, None, commit_ref, dest_dir)
}

/// Materializes a clean detached snapshot of `commit_ref` into `dest_dir` with `.swarm/`
/// physically excluded, and when `base_ref` is `Some(base)` and valid, emits
/// `.council-diff/CHANGED_FILES.txt`, `DIFF.patch`, `DIFF_STAT.txt` and `base/` for
/// `base..commit_sha` strictly excluding `.swarm/**` (see
/// [`materialize_blind_snapshot_with_artifacts`], which also writes `CHECK_RESULTS.txt`).
pub fn materialize_blind_snapshot_with_base(
    repo_root: &Path,
    base_ref: Option<&str>,
    commit_ref: &str,
    dest_dir: &Path,
) -> Result<BlindSnapshot, CouncilAdapterError> {
    materialize_snapshot(repo_root, base_ref, commit_ref, dest_dir, None)
}

fn materialize_snapshot(
    repo_root: &Path,
    base_ref: Option<&str>,
    commit_ref: &str,
    dest_dir: &Path,
    check_results: Option<&str>,
) -> Result<BlindSnapshot, CouncilAdapterError> {
    let trimmed_ref = commit_ref.trim();
    if trimmed_ref.is_empty() {
        return Err(CouncilAdapterError::Git(
            "commit_ref must not be empty".to_owned(),
        ));
    }
    let rev_spec = format!("{trimmed_ref}^{{commit}}");
    let commit_sha = run_git_capture(repo_root, &["rev-parse", "--verify", &rev_spec], None)?;
    if commit_sha.is_empty() {
        return Err(CouncilAdapterError::Git(format!(
            "failed to resolve commit_ref '{trimmed_ref}'"
        )));
    }

    if dest_dir.exists() {
        fs::remove_dir_all(dest_dir)?;
    }
    fs::create_dir_all(dest_dir)?;

    let abs_dest = crate::adapters::platform::canonicalize(dest_dir)
        .unwrap_or_else(|_| dest_dir.to_path_buf());
    let mut prefix = abs_dest.to_string_lossy().replace('\\', "/");
    if !prefix.ends_with('/') {
        prefix.push('/');
    }

    let tmp_idx = std::env::temp_dir().join(format!(
        "swarm-blind-index-{}-{}.idx",
        std::process::id(),
        Uuid::new_v4()
    ));
    let _idx_guard = TempFileGuard(tmp_idx.clone());

    let extract_res = (|| -> Result<(), CouncilAdapterError> {
        run_git_capture(repo_root, &["read-tree", &commit_sha], Some(&tmp_idx))?;
        let prefix_arg = format!("--prefix={prefix}");
        run_git_capture(
            repo_root,
            &["checkout-index", "-a", "-f", &prefix_arg],
            Some(&tmp_idx),
        )?;
        strip_forbidden_dirs_recursive(dest_dir)?;
        if let Some(base) = base_ref.map(str::trim).filter(|s| !s.is_empty()) {
            write_council_diff_artifacts(repo_root, base, &commit_sha, dest_dir, check_results)?;
        }
        Ok(())
    })();

    if let Err(err) = extract_res {
        let _ = fs::remove_dir_all(dest_dir);
        return Err(err);
    }

    Ok(BlindSnapshot {
        root: dest_dir.to_path_buf(),
        commit_sha,
    })
}

/// As [`materialize_blind_snapshot_with_base`], and writes `.council-diff/CHECK_RESULTS.txt` with
/// `check_results` (the broker's summary of the checks recorded on `commit_ref`) when it is
/// `Some` and a diff base resolved. For `base..commit_sha`, `.council-diff/` then holds:
///
/// - `CHANGED_FILES.txt` and `DIFF.patch`, as before, with the hunks of dependency lockfiles
///   ([`crate::core::council::is_council_lockfile_path`]) placed after every other file's so the
///   512 KB cap cuts lockfiles first;
/// - `DIFF_STAT.txt`: `git diff --stat --no-color`, without `.swarm/**`;
/// - `base/<rel-path>`: each changed file as it was at the base commit, for files that existed
///   there, are text (no NUL byte, valid UTF-8), are at most 256 KB and whose path passes
///   [`crate::core::council::is_safe_council_base_rel_path`];
/// - `CHECK_RESULTS.txt`, only when `check_results` is `Some`.
///
/// [`materialize_blind_snapshot_with_base`] writes the same files except `CHECK_RESULTS.txt`.
pub fn materialize_blind_snapshot_with_artifacts(
    repo_root: &Path,
    base_ref: Option<&str>,
    commit_ref: &str,
    dest_dir: &Path,
    check_results: Option<&str>,
) -> Result<BlindSnapshot, CouncilAdapterError> {
    materialize_snapshot(repo_root, base_ref, commit_ref, dest_dir, check_results)
}

/// Allocates a fresh blind-snapshot directory strictly OUTSIDE `repo_root` (under the OS temp
/// directory's `swarm-runner-council-snapshots/` folder) so walking up from the snapshot can never
/// reach `repo_root/.git` or `<repo>/.swarm/runs/.../run.db`.
pub fn allocate_blind_snapshot_dir(
    repo_root: &Path,
    run_dir: &Path,
    label: &str,
) -> Result<PathBuf, CouncilAdapterError> {
    let base = std::env::temp_dir().join("swarm-runner-council-snapshots");
    fs::create_dir_all(&base)?;
    let run_slug: String = run_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("run")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let dir_name = format!("{run_slug}-{label}-{}", Uuid::new_v4().simple());
    let candidate = base.join(dir_name);
    let canon_repo = crate::adapters::platform::canonicalize(repo_root)
        .unwrap_or_else(|_| repo_root.to_path_buf());
    let canon_base =
        crate::adapters::platform::canonicalize(&base).unwrap_or_else(|_| base.clone());
    if canon_base.starts_with(&canon_repo) {
        return Err(CouncilAdapterError::Git(format!(
            "refusing to create blind snapshot inside repo_root '{}'",
            canon_repo.display()
        )));
    }
    Ok(candidate)
}

fn clear_dir_children(dir: &Path) -> Result<(), std::io::Error> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.is_dir() && !meta.file_type().is_symlink() {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

/// Refreshes an existing blind snapshot directory **in place** (preserving the directory path and
/// inode so an already-spawned judge actor whose `cwd` is `existing_dir` immediately sees the
/// updated fixed files). Materializes into a sibling staging directory first so a git failure
/// never corrupts or empties `existing_dir`.
pub fn refresh_blind_snapshot_in_place(
    repo_root: &Path,
    commit_ref: &str,
    existing_dir: &Path,
) -> Result<BlindSnapshot, CouncilAdapterError> {
    refresh_blind_snapshot_with_base_in_place(repo_root, None, commit_ref, existing_dir)
}

/// Refreshes an existing blind snapshot directory **in place** while regenerating the
/// `.council-diff/` files [`materialize_blind_snapshot_with_base`] writes against `base_ref`
/// (strictly excluding `.swarm/**`).
pub fn refresh_blind_snapshot_with_base_in_place(
    repo_root: &Path,
    base_ref: Option<&str>,
    commit_ref: &str,
    existing_dir: &Path,
) -> Result<BlindSnapshot, CouncilAdapterError> {
    refresh_snapshot_in_place(repo_root, base_ref, commit_ref, existing_dir, None)
}

fn refresh_snapshot_in_place(
    repo_root: &Path,
    base_ref: Option<&str>,
    commit_ref: &str,
    existing_dir: &Path,
    check_results: Option<&str>,
) -> Result<BlindSnapshot, CouncilAdapterError> {
    if !existing_dir.is_dir() {
        return materialize_snapshot(repo_root, base_ref, commit_ref, existing_dir, check_results);
    }
    let parent = existing_dir.parent().ok_or_else(|| {
        CouncilAdapterError::Git(format!(
            "blind snapshot '{}' has no parent directory",
            existing_dir.display()
        ))
    })?;
    let staging = parent.join(format!(".council-staging-{}", Uuid::new_v4().simple()));
    let staged = materialize_snapshot(repo_root, base_ref, commit_ref, &staging, check_results)?;

    let swap_res = (|| -> Result<(), std::io::Error> {
        clear_dir_children(existing_dir)?;
        for entry in fs::read_dir(&staging)? {
            let entry = entry?;
            let dest = existing_dir.join(entry.file_name());
            fs::rename(entry.path(), dest)?;
        }
        Ok(())
    })();

    let _ = fs::remove_dir_all(&staging);
    swap_res?;

    Ok(BlindSnapshot {
        root: existing_dir.to_path_buf(),
        commit_sha: staged.commit_sha,
    })
}

/// As [`refresh_blind_snapshot_with_base_in_place`], and the refreshed `.council-diff/` holds
/// every file [`materialize_blind_snapshot_with_artifacts`] writes for `base_ref..commit_ref`:
/// `DIFF_STAT.txt`, `base/` and, when `check_results` is `Some`, `CHECK_RESULTS.txt`. A fix
/// round uses it, so the judges verifying a fix see the checks recorded on the fix `HEAD` and
/// never the results of the round before.
pub fn refresh_blind_snapshot_with_artifacts_in_place(
    repo_root: &Path,
    base_ref: Option<&str>,
    commit_ref: &str,
    existing_dir: &Path,
    check_results: Option<&str>,
) -> Result<BlindSnapshot, CouncilAdapterError> {
    refresh_snapshot_in_place(repo_root, base_ref, commit_ref, existing_dir, check_results)
}

#[cfg(test)]
mod tests {
    use super::truncate_diff_patch;

    #[test]
    fn truncate_diff_patch_handles_utf8_boundaries_and_missing_newlines() {
        assert_eq!(truncate_diff_patch("short\n", 100), "short\n");
        let multi_byte = "é".repeat(20); // 40 bytes, no newlines
        let truncated = truncate_diff_patch(&multi_byte, 15);
        assert!(truncated.starts_with(&"é".repeat(7)));
        assert!(truncated.contains("DIFF.patch truncated"));
        assert!(truncated.contains("14 of 40 bytes"));

        let lined = "line1\nline2\nline3\n";
        let line_bounded = truncate_diff_patch(lined, 14);
        assert!(line_bounded.starts_with("line1\nline2\n"));
        assert!(line_bounded.contains("12 of 18 bytes"));
    }
}
