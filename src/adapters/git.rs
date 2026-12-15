use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::adapters::config::load_or_detect_project_config;
use crate::adapters::platform::background_std_command;
use crate::adapters::worktree_cache;

/// Fresh working-tree & `HEAD` snapshot returned by [`probe_repo_status`] in one `git` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoStatusProbe {
    pub head_sha: Option<String>,
    pub working_tree_files: Vec<String>,
}

#[derive(Debug, Error)]
pub enum GitError {
    #[error("git command failed ({cmd}): {stderr}")]
    CommandFailed { cmd: String, stderr: String },
    #[error("invalid git revision '{rev}': {reason}")]
    InvalidRevision { rev: String, reason: &'static str },
    #[error("failed to spawn git: {0}")]
    Io(#[from] std::io::Error),
}

pub fn head_sha(repo: &Path) -> Result<String, GitError> {
    let out = run_git(repo, &["rev-parse", "HEAD"])?;
    Ok(out.trim().to_owned())
}

/// Resolves `rev` to its immutable git tree SHA (`<resolved_commit>^{tree}`).
pub fn tree_sha(repo: &Path, rev: &str) -> Result<String, GitError> {
    let commit = resolve_or_accept_hex_sha(repo, rev)?;
    let tree_spec = format!("{commit}^{{tree}}");
    let out = run_git(
        repo,
        &["rev-parse", "--verify", "--end-of-options", &tree_spec],
    )?;
    let sha = out.trim();
    if sha.len() < 7 || sha.len() > 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(GitError::InvalidRevision {
            rev: rev.to_owned(),
            reason: "resolved object is not a hex tree SHA",
        });
    }
    Ok(sha.to_owned())
}

pub fn is_git_repo(repo: &Path) -> bool {
    run_git(repo, &["rev-parse", "--is-inside-work-tree"]).is_ok_and(|s| s.trim() == "true")
}

/// Returns `true` when `s` is an immutable full commit SHA (40 hex chars for SHA-1, up to 64 for SHA-256).
pub fn is_full_hex_sha(s: &str) -> bool {
    (40..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Returns the `HEAD` commit SHA iff `repo` is inside a non-bare git working tree with at least one
/// commit, in a single `git rev-parse` subprocess.
pub fn worktree_head_sha(repo: &Path) -> Option<String> {
    let out = run_git(repo, &["rev-parse", "--is-inside-work-tree", "HEAD"]).ok()?;
    let mut lines = out.lines();
    let inside = lines.next()?.trim();
    if inside != "true" {
        return None;
    }
    let sha = lines.next()?.trim();
    if sha.is_empty() || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(sha.to_owned())
}

/// Probes `HEAD` and all working-tree + index + untracked non-ignored files in a single
/// `git status --porcelain=v2 --branch -z` subprocess.
/// Fails cleanly on non-git directories, bare repositories, or git errors.
pub fn probe_repo_status(repo: &Path) -> Result<RepoStatusProbe, GitError> {
    let out = run_git(
        repo,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v2",
            "--branch",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
    )?;
    Ok(parse_porcelain_v2_status(&out))
}

fn parse_porcelain_v2_status(out: &str) -> RepoStatusProbe {
    let mut head_sha: Option<String> = None;
    let mut files = Vec::new();
    let mut tokens = out.split('\0');
    while let Some(record) = tokens.next() {
        if record.is_empty() {
            continue;
        }
        if let Some(oid) = record.strip_prefix("# branch.oid ") {
            let trimmed = oid.trim();
            if trimmed != "(initial)" && is_full_hex_sha(trimmed) {
                head_sha = Some(trimmed.to_owned());
            }
        } else if record.starts_with("# ") || record.starts_with("! ") {
            // Header and ignored records do not contribute to working-tree file changes.
        } else if record.starts_with("1 ") {
            if let Some(path) = record.splitn(9, ' ').nth(8)
                && !path.is_empty()
            {
                files.push(path.to_owned());
            }
        } else if record.starts_with("2 ") {
            if let Some(path) = record.splitn(10, ' ').nth(9)
                && !path.is_empty()
            {
                files.push(path.to_owned());
            }
            // Consume and skip the NUL-delimited `<origPath>` token emitted after every `2 ` record.
            let _orig_path = tokens.next();
        } else if record.starts_with("u ") {
            if let Some(path) = record.splitn(11, ' ').nth(10)
                && !path.is_empty()
            {
                files.push(path.to_owned());
            }
        } else if let Some(path) = record.strip_prefix("? ")
            && !path.is_empty()
        {
            files.push(path.to_owned());
        }
    }
    files.sort();
    files.dedup();
    RepoStatusProbe {
        head_sha,
        working_tree_files: files,
    }
}

fn resolve_or_accept_hex_sha(repo: &Path, rev: &str) -> Result<String, GitError> {
    if is_full_hex_sha(rev) {
        return Ok(rev.to_owned());
    }
    resolve_commit_sha(repo, rev)
}

/// Files modified, added, or deleted between two commits (`git diff --name-only <base>..<head>`).
pub fn committed_diff_files(repo: &Path, base: &str, head: &str) -> Result<Vec<String>, GitError> {
    committed_diff_files_filtered(repo, base, head, None)
}

/// Files added or modified between two commits (`git diff --diff-filter=AM --name-only <base>..<head>`).
pub fn committed_added_or_modified_files(
    repo: &Path,
    base: &str,
    head: &str,
) -> Result<Vec<String>, GitError> {
    committed_diff_files_filtered(repo, base, head, Some("--diff-filter=AM"))
}

fn committed_diff_files_filtered(
    repo: &Path,
    base: &str,
    head: &str,
    diff_filter: Option<&str>,
) -> Result<Vec<String>, GitError> {
    let resolved_base = resolve_or_accept_hex_sha(repo, base)?;
    let resolved_head = resolve_or_accept_hex_sha(repo, head)?;
    let range = format!("{resolved_base}..{resolved_head}");
    let mut args = vec![
        "diff",
        "--relative",
        "--name-only",
        "--ignore-submodules=none",
    ];
    if let Some(filter) = diff_filter {
        args.push(filter);
    }
    args.extend(["-z", &range, "--", "."]);
    let diff = run_git(repo, &args)?;
    let mut files = nul_separated(&diff);
    files.sort();
    files.dedup();
    Ok(files)
}

/// All tracked repo-relative file paths present at `rev` (`git ls-tree --full-tree -r --name-only -z`).
pub fn list_files_at_rev(repo: &Path, rev: &str) -> Result<Vec<String>, GitError> {
    let resolved_sha = resolve_or_accept_hex_sha(repo, rev)?;
    let out = run_git(
        repo,
        &[
            "ls-tree",
            "--full-tree",
            "-r",
            "--name-only",
            "-z",
            &resolved_sha,
        ],
    )?;
    let mut files = nul_separated(&out);
    files.sort();
    files.dedup();
    Ok(files)
}

/// Validates and resolves `rev` to a strict hex commit SHA so untrusted revision strings can
/// never be interpreted as `git` flags or options.
pub fn resolve_commit_sha(repo: &Path, rev: &str) -> Result<String, GitError> {
    if rev.is_empty() {
        return Err(GitError::InvalidRevision {
            rev: rev.to_owned(),
            reason: "revision must not be empty",
        });
    }
    if rev.starts_with('-') {
        return Err(GitError::InvalidRevision {
            rev: rev.to_owned(),
            reason: "revision must not start with '-'",
        });
    }
    if rev
        .bytes()
        .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(GitError::InvalidRevision {
            rev: rev.to_owned(),
            reason: "revision must not contain control characters or whitespace",
        });
    }

    let commit_spec = format!("{rev}^{{commit}}");
    let resolved = run_git(
        repo,
        &["rev-parse", "--verify", "--end-of-options", &commit_spec],
    )?;
    let sha = resolved.trim();
    if sha.len() < 7 || sha.len() > 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(GitError::InvalidRevision {
            rev: rev.to_owned(),
            reason: "resolved object is not a hex commit SHA",
        });
    }
    Ok(sha.to_owned())
}

/// Files modified, added, or deleted relative to `base_sha` plus untracked non-ignored files.
/// Names are exact (a name may be spaces, or begin or end with one), and a submodule entry is
/// listed whatever the owner's `diff.ignoreSubmodules` says.
pub fn changed_files_since(repo: &Path, base_sha: &str) -> Result<Vec<String>, GitError> {
    let resolved_sha = resolve_commit_sha(repo, base_sha)?;
    let diff = run_git(
        repo,
        &[
            "diff",
            "--relative",
            "--name-only",
            "--ignore-submodules=none",
            "-z",
            &resolved_sha,
            "--",
            ".",
        ],
    )?;
    let untracked = run_git(
        repo,
        &[
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
            ".",
        ],
    )?;
    let mut files = nul_separated(&diff);
    files.extend(nul_separated(&untracked));
    files.sort();
    files.dedup();
    Ok(files)
}

/// Files modified relative to `HEAD` (working tree + index) plus untracked non-ignored files.
pub fn working_tree_changed_files(repo: &Path) -> Result<Vec<String>, GitError> {
    changed_files_since(repo, "HEAD")
}

/// Reads a file's UTF-8 contents at `rev` (`git show <resolved_sha>:<rel_path>`).
/// Returns `None` gracefully for newly added files, invalid revisions/paths, or non-git dirs.
pub fn read_file_at_rev(repo: &Path, rev: &str, rel_path: &str) -> Option<String> {
    if rel_path.is_empty()
        || rel_path.starts_with('/')
        || rel_path.starts_with('\\')
        || rel_path.bytes().any(|b| b.is_ascii_control())
    {
        return None;
    }
    let norm = rel_path.replace('\\', "/");
    let norm = norm.trim_start_matches("./");
    if norm.is_empty()
        || norm.starts_with('-')
        || norm.starts_with('/')
        || norm.split('/').any(|seg| seg == "..")
    {
        return None;
    }

    let resolved_sha = resolve_commit_sha(repo, rev).ok()?;
    let spec = format!("{resolved_sha}:{norm}");
    run_git(repo, &["show", "--end-of-options", &spec]).ok()
}

/// Resolves the git blob OID at `<rev>:<rel_path>`, returning `None` when the file does not
/// exist at `rev` or `rel_path` / `rev` is invalid.
pub fn blob_oid_at(repo: &Path, rev: &str, rel_path: &str) -> Option<String> {
    if rel_path.is_empty()
        || rel_path.starts_with('/')
        || rel_path.starts_with('\\')
        || rel_path.bytes().any(|b| b.is_ascii_control())
    {
        return None;
    }
    let norm = rel_path.replace('\\', "/");
    let norm = norm.trim_start_matches("./");
    if norm.is_empty()
        || norm.starts_with('-')
        || norm.starts_with('/')
        || norm.split('/').any(|seg| seg == "..")
    {
        return None;
    }

    let resolved_sha = resolve_or_accept_hex_sha(repo, rev).ok()?;
    let spec = format!("{resolved_sha}:{norm}");
    let out = run_git(repo, &["rev-parse", "--verify", "--end-of-options", &spec]).ok()?;
    let oid = out.trim();
    if (7..=64).contains(&oid.len()) && oid.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(oid.to_owned())
    } else {
        None
    }
}

/// Creates a `workspace: "share"` git worktree on a dedicated branch off `HEAD`,
/// pre-warming git-ignored build caches via APFS Copy-on-Write clones or lockfile-matched symlinks.
///
/// If `git worktree add` fails after creating `branch_name` (e.g. blocked directory or path
/// length error), deletes the newly created orphan branch while preserving any branch that
/// already existed prior to this call.
pub fn create_worktree(
    repo: &Path,
    worktree_dir: &Path,
    branch_name: &str,
) -> Result<PathBuf, GitError> {
    create_worktree_at(repo, worktree_dir, branch_name, "HEAD")
}

/// As [`create_worktree`], basing the new branch on `start_point` (e.g. `"HEAD"` or a ticket's
/// locked PDD spec commit SHA).
pub fn create_worktree_at(
    repo: &Path,
    worktree_dir: &Path,
    branch_name: &str,
    start_point: &str,
) -> Result<PathBuf, GitError> {
    let resolved_start = if start_point == "HEAD" {
        "HEAD".to_owned()
    } else {
        resolve_commit_sha(repo, start_point)?
    };
    let existed_before = branch_exists(repo, branch_name);
    let wt_str = worktree_dir.to_string_lossy().to_string();
    if let Err(err) = run_git(
        repo,
        &[
            "worktree",
            "add",
            "-b",
            branch_name,
            &wt_str,
            &resolved_start,
        ],
    ) {
        if !existed_before
            && branch_exists(repo, branch_name)
            && delete_branch(repo, branch_name).is_err()
        {
            let _ = run_git(repo, &["worktree", "prune"]);
            let _ = delete_branch(repo, branch_name);
        }
        return Err(err);
    }
    let cache_cfg = load_or_detect_project_config(repo).ok().map(|c| c.cache);
    if worktree_cache::is_worktree_warming_enabled(cache_cfg.as_ref()) {
        let _ = worktree_cache::warm_worktree_caches(repo, worktree_dir);
    }
    Ok(worktree_dir.to_path_buf())
}

/// Creates local branch `branch_name` pointing at `commit_sha` without switching the checkout.
pub fn create_branch_at(repo: &Path, branch_name: &str, commit_sha: &str) -> Result<(), GitError> {
    let resolved = resolve_commit_sha(repo, commit_sha)?;
    let _ = run_git(repo, &["branch", branch_name, &resolved])?;
    Ok(())
}

/// Removes a worker's isolated git worktree cleanly on permanent `kill`.
pub fn remove_worktree(repo: &Path, worktree_dir: &Path) -> Result<(), GitError> {
    worktree_cache::unlink_worktree_cache_symlinks(worktree_dir);
    let wt_str = worktree_dir.to_string_lossy().to_string();
    let _ = run_git(repo, &["worktree", "remove", "--force", &wt_str])?;
    Ok(())
}

/// Returns `true` when `repo` has no modified tracked files or staged changes.
pub fn is_working_tree_clean(repo: &Path) -> Result<bool, GitError> {
    let out = run_git(repo, &["status", "--porcelain", "--untracked-files=no"])?;
    Ok(out.trim().is_empty())
}

/// Stages all changes in `repo` and creates a commit when anything is staged, returning HEAD SHA.
pub fn commit_all(repo: &Path, message: &str) -> Result<String, GitError> {
    let _ = run_git(repo, &["add", "-A"])?;
    let status = run_git(repo, &["status", "--porcelain"])?;
    if !status.trim().is_empty() {
        let _ = run_git(
            repo,
            &[
                "-c",
                "user.name=swarm-mechanic",
                "-c",
                "user.email=mechanic@swarm-runner.local",
                "commit",
                "-m",
                message,
            ],
        )?;
    }
    head_sha(repo)
}

/// Fast-forwards or merges `branch` cleanly into `repo`'s current branch. A conflict, the
/// owner's uncommitted change to a merged file, or a file of theirs that git does not track
/// (ignored or not) standing where the merge writes: each fails with the checkout as it was.
/// Refuses without touching anything when a merge, rebase or similar is already in progress.
pub fn merge_branch(repo: &Path, branch: &str, commit_msg: &str) -> Result<String, GitError> {
    refuse_if_operation_in_progress(repo)?;
    let head = head_sha(repo)?;
    let rev = run_git(
        repo,
        &["rev-parse", "--verify", &format!("{branch}^{{commit}}")],
    )?
    .trim()
    .to_owned();
    if is_ancestor(repo, &rev, &head) {
        return Ok(head);
    }
    // `merge.ff` is the owner's choice of history and is kept: a false value always makes a
    // merge commit, `only` never does (the builder rebases first). Git itself says which values
    // are false (`no`, `off`, `0`, an empty one) and which true (a name with no value); it reads
    // `only` in any letter case.
    let ff = run_git(repo, &["config", "--type=bool-or-str", "--get", "merge.ff"])
        .ok()
        .map(|v| v.trim().to_ascii_lowercase());
    let never_ff = ff.as_deref() == Some("false");
    let target = if is_ancestor(repo, &head, &rev) && !never_ff {
        rev.clone()
    } else if ff.as_deref() == Some("only") {
        return Err(GitError::CommandFailed {
            cmd: "git merge".to_owned(),
            stderr: "fatal: Not possible to fast-forward, and this checkout takes fast-forward merges only (merge.ff=only)".to_owned(),
        });
    } else {
        // The merge commit is made without touching the checkout; a conflict stops here.
        let tree = merged_tree(repo, &head, &rev)?;
        run_git(
            repo,
            &[
                "-c",
                "user.name=swarm-mechanic",
                "-c",
                "user.email=mechanic@swarm-runner.local",
                "commit-tree",
                &tree,
                "-p",
                &head,
                "-p",
                &rev,
                "-m",
                commit_msg,
            ],
        )?
        .trim()
        .to_owned()
    };
    // The checkout then moves as a fast-forward, the one kind of merge where git itself refuses
    // to replace a file it does not track, ignored ones included (in a true merge it replaces an
    // ignored file without asking). The owner's `branch.<name>.mergeoptions` are emptied and
    // `merge.autoStash` is off for this one command: they could squash, pick another strategy,
    // leave the move half done or shift the owner's uncommitted files. `--no-stat`: the summary
    // git prints afterwards reads the owner's diff settings, and a bad one stops git before
    // their post-merge hook.
    // The emptied options go in through the environment, where git takes a key whole: `-c` cuts
    // it at the first `=`, and a branch may be named `a=b`. Settings already passed that way are
    // kept.
    let on = current_branch(repo);
    let n: usize = std::env::var("GIT_CONFIG_COUNT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let no_options: Vec<(String, String)> = on
        .iter()
        .flat_map(|b| {
            [
                ("GIT_CONFIG_COUNT".to_owned(), (n + 1).to_string()),
                (
                    format!("GIT_CONFIG_KEY_{n}"),
                    format!("branch.{b}.mergeoptions"),
                ),
                (format!("GIT_CONFIG_VALUE_{n}"), String::new()),
            ]
        })
        .collect();
    let moved = run_git_env(
        repo,
        &[
            "-c",
            "merge.autoStash=false",
            "merge",
            "--ff-only",
            "--no-autostash",
            "--no-overwrite-ignore",
            "--no-squash",
            "--no-stat",
            &target,
        ],
        &no_options,
    );
    // It landed if, and only if, the branch now holds the commit: whatever git's exit code says
    // and wherever a hook of the owner's has left HEAD since.
    let tip = on.map_or_else(|| "HEAD".to_owned(), |b| format!("refs/heads/{b}"));
    if is_ancestor(repo, &rev, &tip) {
        // The commit this call put there, not one a hook of the owner's has added on top since.
        if is_ancestor(repo, &target, &tip) {
            return Ok(target);
        }
        return run_git(repo, &["rev-parse", "--verify", &tip]).map(|sha| sha.trim().to_owned());
    }
    moved?;
    Err(GitError::CommandFailed {
        cmd: "git merge".to_owned(),
        stderr:
            "error: git reported the merge done, but the commit is not in this checkout's history"
                .to_owned(),
    })
}

/// The tree merging `rev` into `onto` gives, worked out without touching the checkout. A conflict
/// fails here with git's own lines and nothing to undo.
/// ponytail: needs git 2.38 or newer (`merge-tree --write-tree`).
fn merged_tree(repo: &Path, onto: &str, rev: &str) -> Result<String, GitError> {
    let merged = run_git(repo, &["merge-tree", "--write-tree", onto, rev])?;
    Ok(merged.lines().next().unwrap_or_default().to_owned())
}

/// The files merging `rev` into `repo`'s HEAD would change, whatever history `rev` carries.
/// Read with plumbing, so no `diff.*` setting of the owner's can hide an entry or fail the read.
pub fn merge_would_change(repo: &Path, rev: &str) -> Result<Vec<String>, GitError> {
    let tree = merged_tree(repo, "HEAD", rev)?;
    let changed = run_git(
        repo,
        &[
            "diff-tree",
            "-r",
            "--name-only",
            "--no-renames",
            "-z",
            "HEAD",
            &tree,
        ],
    )?;
    Ok(nul_separated(&changed))
}

fn nul_separated(out: &str) -> Vec<String> {
    out.split('\0')
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Deletes a temporary local branch (`git branch -D`).
pub fn delete_branch(repo: &Path, branch: &str) -> Result<(), GitError> {
    let _ = run_git(repo, &["branch", "-D", branch])?;
    Ok(())
}

/// Deletes local `branch` only when every commit on it is reachable from local branch `target`
/// (the main checkout's current branch). Returns `Ok(false)` and keeps the branch when it carries
/// commits not on `target`. Never force-deletes: `git branch -d` re-checks the merge against
/// `HEAD` and refuses a branch checked out in any worktree.
pub fn delete_branch_if_merged(repo: &Path, branch: &str, target: &str) -> Result<bool, GitError> {
    if !is_branch_merged_into(repo, branch, target) {
        return Ok(false);
    }
    run_git(repo, &["branch", "-d", "--", branch])?;
    Ok(true)
}

/// Returns `true` when every commit on local `branch` is reachable from local branch `target`.
pub fn is_branch_merged_into(repo: &Path, branch: &str, target: &str) -> bool {
    is_ancestor(
        repo,
        &format!("refs/heads/{branch}"),
        &format!("refs/heads/{target}"),
    )
}

/// The newest commit reachable from both revisions, when there is one.
pub fn merge_base(repo: &Path, a: &str, b: &str) -> Option<String> {
    run_git(repo, &["merge-base", a, b])
        .ok()
        .map(|out| out.trim().to_owned())
        .filter(|sha| !sha.is_empty())
}

/// Returns `true` when revision `ancestor` is reachable from revision `descendant`.
pub fn is_ancestor(repo: &Path, ancestor: &str, descendant: &str) -> bool {
    run_git(repo, &["merge-base", "--is-ancestor", ancestor, descendant]).is_ok()
}

/// Returns `true` when `commit` (not an ancestor of `onto`) has an equivalent patch-id commit
/// cherry-picked into `onto`'s history (`git cherry <onto> <commit>` marks it with `- `).
pub fn is_cherry_picked(repo: &Path, commit: &str, onto: &str) -> bool {
    let Ok(resolved_commit) = resolve_or_accept_hex_sha(repo, commit) else {
        return false;
    };
    let Ok(resolved_onto) = resolve_or_accept_hex_sha(repo, onto) else {
        return false;
    };
    let Ok(out) = run_git(repo, &["cherry", &resolved_onto, &resolved_commit]) else {
        return false;
    };
    let lines: Vec<&str> = out
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return false;
    }
    let commit_marker = format!("- {resolved_commit}");
    lines.iter().all(|l| l.starts_with("- ")) || lines.iter().any(|l| *l == commit_marker)
}

/// Commits reachable from `head` but from neither `base` nor any of `covered`, newest first. A
/// `covered` commit the repository does not have covers nothing and is skipped.
pub fn commits_not_covered(
    repo: &Path,
    base: &str,
    head: &str,
    covered: &[String],
) -> Result<Vec<String>, GitError> {
    let mut args = vec![
        "rev-list".to_owned(),
        "--ignore-missing".to_owned(),
        "--end-of-options".to_owned(),
        head.to_owned(),
        format!("^{base}"),
    ];
    args.extend(covered.iter().map(|c| format!("^{c}")));
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    Ok(run_git(repo, &args)?
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(ToOwned::to_owned)
        .collect())
}

/// The canonical root of the main checkout of the repository containing `path`, which may be
/// the main checkout itself, a linked worktree, or a directory inside either.
pub fn main_worktree_root(path: &Path) -> Result<PathBuf, GitError> {
    let canonical = crate::adapters::platform::canonicalize(path)?;
    let main = list_worktrees(&canonical)?
        .into_iter()
        .next()
        .ok_or_else(|| GitError::CommandFailed {
            cmd: "git worktree list".to_owned(),
            stderr: "no worktrees listed".to_owned(),
        })?;
    Ok(crate::adapters::platform::canonicalize(main.path)?)
}

/// Short name of the branch checked out in `worktree`, or `None` when detached or not a repo.
pub fn current_branch(worktree: &Path) -> Option<String> {
    // Not `--short`: with a tag of the same name git shortens `main` to `heads/main`.
    let out = run_git(worktree, &["symbolic-ref", "--quiet", "HEAD"]).ok()?;
    let branch = out.trim().strip_prefix("refs/heads/")?;
    Some(branch.to_owned()).filter(|b| !b.is_empty())
}

/// Returns `true` when local branch `branch` exists in `repo`.
pub fn branch_exists(repo: &Path, branch: &str) -> bool {
    let branch_ref = format!("refs/heads/{branch}");
    run_git(repo, &["show-ref", "--verify", "--quiet", &branch_ref]).is_ok()
}

/// Lists local branch names matching a `git for-each-ref` pattern such as `refs/heads/swarm/`.
pub fn list_local_branches(repo: &Path, ref_prefix: &str) -> Result<Vec<String>, GitError> {
    let out = run_git(
        repo,
        &["for-each-ref", "--format=%(refname:short)", ref_prefix],
    )?;
    Ok(out
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(ToOwned::to_owned)
        .collect())
}

/// One entry of `git worktree list --porcelain`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeEntry {
    pub path: PathBuf,
    /// Short branch name checked out there (`None` when detached).
    pub branch: Option<String>,
}

/// Lists every worktree registered with `repo` (including the main checkout).
pub fn list_worktrees(repo: &Path) -> Result<Vec<WorktreeEntry>, GitError> {
    let out = run_git(repo, &["worktree", "list", "--porcelain"])?;
    let mut entries = Vec::new();
    for line in out.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            entries.push(WorktreeEntry {
                path: PathBuf::from(path),
                branch: None,
            });
        } else if let Some(branch_ref) = line.strip_prefix("branch ") {
            if let Some(last) = entries.last_mut() {
                let short = branch_ref.strip_prefix("refs/heads/").unwrap_or(branch_ref);
                last.branch = Some(short.to_owned());
            }
        }
    }
    Ok(entries)
}

/// Lists every registered worktree path (canonicalized when present on disk) mapped to its
/// current `HEAD` commit SHA (`None` for bare, unborn, or prunable/missing worktrees) in one
/// `git worktree list --porcelain` call.
pub fn list_worktree_heads(repo: &Path) -> Result<BTreeMap<PathBuf, Option<String>>, GitError> {
    let out = run_git(repo, &["worktree", "list", "--porcelain"])?;
    Ok(parse_worktree_heads(&out))
}

fn parse_worktree_heads(out: &str) -> BTreeMap<PathBuf, Option<String>> {
    let mut heads = BTreeMap::new();
    let mut current_path: Option<PathBuf> = None;
    let mut current_head: Option<String> = None;
    let mut is_prunable = false;

    let flush = |heads: &mut BTreeMap<PathBuf, Option<String>>,
                 path: &mut Option<PathBuf>,
                 head: &mut Option<String>,
                 prunable: &mut bool| {
        if let Some(p) = path.take() {
            let value = if *prunable { None } else { head.take() };
            heads.insert(p, value);
        }
        *head = None;
        *prunable = false;
    };

    for line in out.lines() {
        if line.trim().is_empty() {
            flush(
                &mut heads,
                &mut current_path,
                &mut current_head,
                &mut is_prunable,
            );
            continue;
        }
        if let Some(raw_path) = line.strip_prefix("worktree ") {
            flush(
                &mut heads,
                &mut current_path,
                &mut current_head,
                &mut is_prunable,
            );
            let canonical = crate::adapters::platform::canonicalize(raw_path)
                .unwrap_or_else(|_| PathBuf::from(raw_path));
            current_path = Some(canonical);
        } else if let Some(raw_head) = line.strip_prefix("HEAD ") {
            let sha = raw_head.trim();
            if is_full_hex_sha(sha) && !sha.bytes().all(|b| b == b'0') {
                current_head = Some(sha.to_owned());
            }
        } else if line == "prunable" || line.starts_with("prunable ") {
            is_prunable = true;
        }
    }
    flush(
        &mut heads,
        &mut current_path,
        &mut current_head,
        &mut is_prunable,
    );
    heads
}

/// Returns `true` when the worktree at `dir` has no tracked changes and no untracked,
/// non-ignored files, ignoring the root-level paths in `skip` (cache links made by
/// [`worktree_cache::warmer_links`]). Files git ignores are not looked at: removing the worktree
/// deletes them, and they are treated as disposable (build output, caches, `.env` copies).
pub fn is_worktree_pristine(dir: &Path, skip: &[&str]) -> Result<bool, GitError> {
    Ok(uncommitted_paths(dir, skip)?.is_empty())
}

/// The paths that keep [`is_worktree_pristine`] from holding, as `git status` names them.
pub fn uncommitted_paths(dir: &Path, skip: &[&str]) -> Result<Vec<String>, GitError> {
    status_paths(dir, skip, "--untracked-files=all")
}

/// As [`uncommitted_paths`], counting only tracked files: untracked files are left out.
pub fn uncommitted_tracked_paths(dir: &Path, skip: &[&str]) -> Result<Vec<String>, GitError> {
    status_paths(dir, skip, "--untracked-files=no")
}

fn status_paths(dir: &Path, skip: &[&str], untracked: &str) -> Result<Vec<String>, GitError> {
    // `--no-optional-locks`: a plain `git status` rewrites the index file to refresh it.
    let mut args = vec![
        "--no-optional-locks",
        "status",
        "--porcelain",
        untracked,
        "--ignore-submodules=none",
    ];
    let excludes = exclude_pathspecs(skip);
    args.extend(excludes.iter().map(String::as_str));
    Ok(run_git(dir, &args)?
        .lines()
        .filter_map(|line| line.get(3..))
        .map(str::to_owned)
        .collect())
}

/// Whether anything under `path` in worktree `dir` differs from HEAD, counting ignored files,
/// which `git status` leaves out by default. A git failure counts as a difference.
pub fn has_uncommitted_under(dir: &Path, path: &str) -> bool {
    let args = [
        "--no-optional-locks",
        "status",
        "--porcelain",
        "--ignored",
        "--untracked-files=all",
        "--",
        path,
    ];
    run_git(dir, &args).map_or(true, |out| !out.trim().is_empty())
}

/// Whether worktree `dir` holds an untracked nested git repository or a submodule with changes.
/// Committing either would record a commit id whose objects exist only inside that worktree.
/// git never lists the files of another repository, so with every untracked file listed one by
/// one the only untracked entries ending in `/` are nested repositories.
fn has_nested_repository_changes(dir: &Path) -> Result<bool, GitError> {
    let status = run_git(
        dir,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v2",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
    )?;
    Ok(status.lines().any(|line| {
        let mut fields = line.split(' ');
        match fields.next() {
            Some("?") => line.trim_end_matches('"').ends_with('/'),
            // `1 <XY> <sub> ...` / `2 <XY> <sub> ...`: `<sub>` starts with `S` for a submodule.
            Some("1" | "2") => fields.nth(1).is_some_and(|sub| sub.starts_with('S')),
            _ => false,
        }
    }))
}

/// `-- . :(top,exclude)<p>...` for `skip`, or nothing when `skip` is empty.
fn exclude_pathspecs(skip: &[&str]) -> Vec<String> {
    if skip.is_empty() {
        return Vec::new();
    }
    let mut out = vec!["--".to_owned(), ".".to_owned()];
    out.extend(skip.iter().map(|p| format!(":(top,exclude){p}")));
    out
}

/// Names the merge, rebase, cherry-pick, revert or bisect in progress in `dir`, or reports
/// unmerged index entries; `None` when the worktree is in a plain state.
pub fn operation_in_progress(dir: &Path) -> Result<Option<&'static str>, GitError> {
    let markers = [
        ("MERGE_HEAD", "a merge is in progress"),
        ("rebase-merge", "a rebase is in progress"),
        ("rebase-apply", "a rebase or am is in progress"),
        ("CHERRY_PICK_HEAD", "a cherry-pick is in progress"),
        ("REVERT_HEAD", "a revert is in progress"),
        ("BISECT_LOG", "a bisect is in progress"),
    ];
    for (name, what) in markers {
        let rel = run_git(dir, &["rev-parse", "--git-path", name])?;
        if dir.join(rel.trim()).exists() {
            return Ok(Some(what));
        }
    }
    if !run_git(dir, &["ls-files", "--unmerged"])?.trim().is_empty() {
        return Ok(Some("the index has unmerged paths"));
    }
    Ok(None)
}

/// Commits every uncommitted change and untracked (non-ignored) file in worktree `dir`, except
/// the root-level paths in `skip`, to the branch checked out there, as one commit by a
/// swarm-runner identity with all hooks skipped. Refuses when an operation such as a merge or
/// rebase is in progress, so it never creates a merge commit or finishes someone else's
/// operation, and refuses before staging anything when the commit would record a nested git
/// repository or submodule commit, whose objects would exist nowhere else. If the commit itself
/// fails the work is left staged in the worktree, which the caller keeps.
pub fn save_uncommitted_work(dir: &Path, message: &str, skip: &[&str]) -> Result<(), GitError> {
    let refuse = |why: &str| GitError::CommandFailed {
        cmd: "save uncommitted work".to_owned(),
        stderr: why.to_owned(),
    };
    if let Some(what) = operation_in_progress(dir)? {
        return Err(refuse(what));
    }
    if has_nested_repository_changes(dir)? {
        return Err(refuse("contains a nested git repository"));
    }
    let mut add = vec!["add", "--all"];
    let excludes = exclude_pathspecs(skip);
    if excludes.is_empty() {
        add.extend(["--", "."]);
    }
    add.extend(excludes.iter().map(String::as_str));
    run_git(dir, &add)?;
    run_git(
        dir,
        &[
            "-c",
            "user.name=swarm-runner",
            "-c",
            "user.email=swarm-runner@swarm-runner.local",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "--no-verify",
            "--quiet",
            "-m",
            message,
        ],
    )?;
    Ok(())
}

/// Removes a worktree with plain `git worktree remove` (no `--force`), so git itself refuses
/// when the worktree has modified or untracked files, or is locked. Files git ignores are deleted
/// with it: they are treated as disposable. Symlinks inside are unlinked, never followed. Also
/// clears the registration of a worktree whose directory is already gone.
pub fn remove_clean_worktree(repo: &Path, worktree_dir: &Path) -> Result<(), GitError> {
    let wt_str = worktree_dir.to_string_lossy().to_string();
    run_git(repo, &["worktree", "remove", "--", &wt_str])?;
    Ok(())
}

/// The unified patch between two commits (`git diff --no-color --no-ext-diff <base> <head>`).
pub fn diff_patch_between(repo: &Path, base: &str, head: &str) -> Result<String, GitError> {
    let base = resolve_or_accept_hex_sha(repo, base)?;
    let head = resolve_or_accept_hex_sha(repo, head)?;
    run_git(repo, &["diff", "--no-color", "--no-ext-diff", &base, &head])
}

/// Computes total `(added_lines, removed_lines)` between `base_sha` and `head_rev`.
pub fn diff_numstat_between(
    repo: &Path,
    base_sha: &str,
    head_rev: &str,
) -> Result<(usize, usize), GitError> {
    let base = resolve_commit_sha(repo, base_sha)?;
    let head = resolve_commit_sha(repo, head_rev)?;
    let out = run_git(repo, &["diff", "--numstat", &base, &head])?;
    let mut added = 0usize;
    let mut removed = 0usize;
    for line in out.lines() {
        let mut parts = line.split('\t');
        let a = parts
            .next()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(0);
        let r = parts
            .next()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(0);
        added = added.saturating_add(a);
        removed = removed.saturating_add(r);
    }
    Ok((added, removed))
}

/// Cleanly reverts a single commit SHA on `repo` via `git revert --no-edit`; aborts on conflict.
/// A merge commit is reverted against its first parent (the branch it was merged into).
pub fn revert_commit(repo: &Path, commit_sha: &str) -> Result<String, GitError> {
    let resolved = resolve_commit_sha(repo, commit_sha)?;
    refuse_if_operation_in_progress(repo)?;
    let parents = run_git(repo, &["rev-list", "--parents", "-n", "1", &resolved])?;
    let is_merge = parents.split_whitespace().count() > 2;
    let mut args = vec![
        "-c",
        "user.name=swarm-mechanic",
        "-c",
        "user.email=mechanic@swarm-runner.local",
        "revert",
        "--no-edit",
    ];
    if is_merge {
        args.extend(["-m", "1"]);
    }
    args.push(&resolved);
    let res = run_git(repo, &args);
    if let Err(err) = res {
        let _ = run_git(repo, &["revert", "--abort"]);
        return Err(err);
    }
    head_sha(repo)
}

fn refuse_if_operation_in_progress(repo: &Path) -> Result<(), GitError> {
    match operation_in_progress(repo)? {
        Some(what) => Err(GitError::CommandFailed {
            cmd: "git merge/revert".to_owned(),
            stderr: format!("{what} in this checkout; finish or abort it first"),
        }),
        None => Ok(()),
    }
}

fn run_git(repo: &Path, args: &[&str]) -> Result<String, GitError> {
    run_git_env(repo, args, &[])
}

/// [`run_git`] with `env` set for this one command.
fn run_git_env(repo: &Path, args: &[&str], env: &[(String, String)]) -> Result<String, GitError> {
    let output = background_std_command("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .output()?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    } else {
        // A merge conflict is reported on stdout only.
        let err = String::from_utf8_lossy(&output.stderr);
        let out = String::from_utf8_lossy(&output.stdout);
        let stderr = if err.trim().is_empty() {
            out.trim().to_owned()
        } else if out.contains("CONFLICT") {
            format!("{}\n{}", out.trim(), err.trim())
        } else {
            err.trim().to_owned()
        };
        Err(GitError::CommandFailed {
            cmd: format!("git {}", args.join(" ")),
            stderr,
        })
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "unit tests assert git probe invariants directly"
)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    use tempfile::TempDir;

    use super::{
        changed_files_since, committed_diff_files, head_sha, is_full_hex_sha, list_worktree_heads,
        probe_repo_status, worktree_head_sha,
    };

    fn run_git_test(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args(["-c", "user.name=test", "-c", "user.email=test@test.local"])
            .args(args)
            .current_dir(dir)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn init_repo_with_commit(dir: &Path) -> String {
        run_git_test(dir, &["init", "-q"]);
        fs::write(dir.join("a.txt"), "alpha\n").expect("write a.txt");
        fs::write(dir.join("keep.txt"), "keep\n").expect("write keep.txt");
        run_git_test(dir, &["add", "."]);
        run_git_test(dir, &["commit", "-q", "-m", "initial"]);
        head_sha(dir).expect("head_sha")
    }

    #[test]
    fn probe_repo_status_handles_unborn_non_git_clean_and_detached() {
        let non_git = TempDir::new().expect("tempdir");
        assert!(probe_repo_status(non_git.path()).is_err());
        assert_eq!(worktree_head_sha(non_git.path()), None);

        let repo = TempDir::new().expect("tempdir");
        run_git_test(repo.path(), &["init", "-q"]);
        let unborn = probe_repo_status(repo.path()).expect("probe unborn");
        assert_eq!(unborn.head_sha, None);
        assert_eq!(unborn.working_tree_files, Vec::<String>::new());
        assert_eq!(worktree_head_sha(repo.path()), None);

        let sha = init_repo_with_commit(repo.path());
        assert!(is_full_hex_sha(&sha));
        assert!(!is_full_hex_sha("HEAD"));
        assert!(!is_full_hex_sha(&sha[..12]));
        assert_eq!(
            worktree_head_sha(repo.path()).as_deref(),
            Some(sha.as_str())
        );

        let clean = probe_repo_status(repo.path()).expect("probe clean");
        assert_eq!(clean.head_sha.as_deref(), Some(sha.as_str()));
        assert_eq!(clean.working_tree_files, Vec::<String>::new());

        run_git_test(repo.path(), &["checkout", "-q", "--detach", &sha]);
        let detached = probe_repo_status(repo.path()).expect("probe detached");
        assert_eq!(detached.head_sha.as_deref(), Some(sha.as_str()));
        assert_eq!(detached.working_tree_files, Vec::<String>::new());
    }

    #[test]
    fn probe_repo_status_matches_changed_files_for_edits_untracked_and_renames() {
        let repo = TempDir::new().expect("tempdir");
        let sha = init_repo_with_commit(repo.path());

        // Staged rename (`2 ` record with NUL `<origPath>`), unstaged edit, and nested untracked file.
        run_git_test(repo.path(), &["mv", "a.txt", "renamed with space.txt"]);
        fs::write(repo.path().join("keep.txt"), "modified\n").expect("edit keep.txt");
        fs::create_dir_all(repo.path().join("ui/nested")).expect("mkdir ui/nested");
        fs::write(repo.path().join("ui/nested/panel.tsx"), "export {};\n").expect("write panel");

        let probe = probe_repo_status(repo.path()).expect("probe dirty");
        assert_eq!(probe.head_sha.as_deref(), Some(sha.as_str()));
        let expected = changed_files_since(repo.path(), "HEAD").expect("changed_files_since");
        assert_eq!(probe.working_tree_files, expected);
        assert!(
            !probe.working_tree_files.iter().any(|p| p == "a.txt"),
            "NUL-separated rename origPath must be consumed, not leaked: {:?}",
            probe.working_tree_files
        );
        assert!(
            probe
                .working_tree_files
                .contains(&"renamed with space.txt".to_owned())
        );
        assert!(probe.working_tree_files.contains(&"keep.txt".to_owned()));
        assert!(
            probe
                .working_tree_files
                .contains(&"ui/nested/panel.tsx".to_owned())
        );
    }

    #[test]
    fn committed_diff_files_reports_exact_commit_range_delta() {
        let repo = TempDir::new().expect("tempdir");
        let base = init_repo_with_commit(repo.path());
        assert_eq!(
            committed_diff_files(repo.path(), &base, &base).expect("self diff"),
            Vec::<String>::new()
        );

        fs::write(repo.path().join("added.rs"), "pub fn x() {}\n").expect("write added");
        fs::write(repo.path().join("a.txt"), "updated\n").expect("edit a.txt");
        run_git_test(repo.path(), &["add", "."]);
        run_git_test(repo.path(), &["commit", "-q", "-m", "second"]);
        let head = head_sha(repo.path()).expect("head");

        let diff = committed_diff_files(repo.path(), &base, &head).expect("committed diff");
        assert_eq!(diff, vec!["a.txt".to_owned(), "added.rs".to_owned()]);
    }

    #[test]
    fn list_worktree_heads_maps_canonical_paths_for_main_and_linked_worktrees() {
        let tmp = TempDir::new().expect("tempdir");
        let main_dir = tmp.path().join("main");
        fs::create_dir_all(&main_dir).expect("mkdir main");
        let main_sha = init_repo_with_commit(&main_dir);

        let wt_dir = tmp.path().join("wt-builder");
        run_git_test(
            &main_dir,
            &[
                "worktree",
                "add",
                "-b",
                "swarm/builder-1",
                wt_dir.to_str().expect("utf8 path"),
                "HEAD",
            ],
        );
        fs::write(wt_dir.join("builder.txt"), "work\n").expect("write builder.txt");
        run_git_test(&wt_dir, &["add", "."]);
        run_git_test(&wt_dir, &["commit", "-q", "-m", "builder commit"]);
        let wt_sha = head_sha(&wt_dir).expect("wt head");
        assert_ne!(wt_sha, main_sha);

        let heads = list_worktree_heads(&main_dir).expect("list_worktree_heads");
        let canon_main = crate::adapters::platform::canonicalize(&main_dir).expect("canon main");
        let canon_wt = crate::adapters::platform::canonicalize(&wt_dir).expect("canon wt");
        assert_eq!(heads.get(&canon_main), Some(&Some(main_sha)));
        assert_eq!(heads.get(&canon_wt), Some(&Some(wt_sha)));
    }
}
