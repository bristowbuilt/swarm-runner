//! Read-only revision queries: SHA resolution, artifact-excluding tree OIDs, spec blob hashes,
//! file reads at a commit, and range diffs. None of these touch a working tree or its index.
//!
//! Every `rev` argument is first resolved to a full [`CommitSha`] by [`rev_parse`], which
//! rejects option-like input, so later commands only ever see validated hex.
//!
//! `repo`/`repo_or_wt` must be the owner's repository or a hub-only checkout: git discovers
//! its git dir from that path, so never pass an agent-writable worktree (its `.git` pointer is
//! untrusted). Run-root and builder worktrees go through `RunWorkspaces` instead.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use swarm_core::ids::{CommitSha, TreeOid};
use swarm_core::paths::normalize_repo_path;

use crate::cmd::{
    TempPath, git, git_bool, git_bytes, git_bytes_with_stdin, git_env, git_output, nul_split, utf8,
};
use crate::error::GitError;

/// Per-file line counts for one changed file between two commits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFileStat {
    pub path: String,
    pub added_lines: Option<u64>,
    pub deleted_lines: Option<u64>,
    pub is_binary: bool,
}

/// Paths whose contents never count toward [`compute_code_tree_oid`]: proof artifacts that
/// checks commit after the code they prove.
pub const CODE_TREE_EXCLUDED: &[&str] = &[".swarm/formal", ".swarm/bench"];

/// Resolves `rev` in `repo` to a full lowercase commit SHA.
pub async fn rev_parse(repo: &Path, rev: &str) -> Result<CommitSha, GitError> {
    if rev.is_empty() || rev.starts_with('-') || rev.contains('\0') {
        return Err(GitError::InvalidRef(format!("{rev:?}")));
    }
    let spec = format!("{rev}^{{commit}}");
    let args = ["rev-parse", "--verify", "--quiet", spec.as_str()];
    let out = git_output(repo, &args, &[], false).await?;
    if !out.status.success() {
        if is_work_tree(repo).await? {
            return Err(GitError::InvalidRef(format!("{rev:?} is not a commit")));
        }
        return Err(GitError::NotARepo(repo.to_path_buf()));
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    CommitSha::parse(raw.trim()).map_err(|e| GitError::InvalidRef(e.to_string()))
}

/// `HEAD` of the work tree at `path`.
pub async fn rev_parse_head(path: &Path) -> Result<CommitSha, GitError> {
    rev_parse(path, "HEAD").await
}

/// `true` when `path` is inside a git work tree.
pub(crate) async fn is_work_tree(path: &Path) -> Result<bool, GitError> {
    if !path.is_dir() {
        return Ok(false);
    }
    let out = git_output(path, &["rev-parse", "--is-inside-work-tree"], &[], false).await?;
    Ok(out.status.success() && out.stdout.starts_with(b"true"))
}

/// `true` when `ancestor` is reachable from `descendant` (equal counts).
pub(crate) async fn is_ancestor(
    repo: &Path,
    ancestor: &CommitSha,
    descendant: &CommitSha,
) -> Result<bool, GitError> {
    let args = [
        "merge-base",
        "--is-ancestor",
        ancestor.as_str(),
        descendant.as_str(),
    ];
    git_bool(repo, &args).await
}

/// `true` when the work tree has no staged, unstaged or untracked (non-ignored) changes.
pub async fn is_clean_worktree(path: &Path) -> Result<bool, GitError> {
    Ok(status_paths(path).await?.is_empty())
}

/// Paths `git status` reports (tracked changes and untracked, non-ignored files).
pub(crate) async fn status_paths(path: &Path) -> Result<Vec<String>, GitError> {
    let args = [
        "status",
        "--porcelain=v1",
        "-z",
        "--untracked-files=all",
        "--ignore-submodules=none",
    ];
    let out = git_output(path, &args, &[], false).await?;
    if !out.status.success() {
        if is_work_tree(path).await? {
            return Err(crate::cmd::failure(&args, &out));
        }
        return Err(GitError::NotARepo(path.to_path_buf()));
    }
    // Entries are `XY path`; a rename adds its source as one more NUL-separated field.
    let mut paths = Vec::new();
    let mut fields = nul_split(&out.stdout).into_iter();
    while let Some(entry) = fields.next() {
        if entry.starts_with('R') || entry.starts_with('C') {
            fields.next();
        }
        paths.push(entry.get(3..).unwrap_or_default().to_owned());
    }
    Ok(paths)
}

/// The tree OID of `rev` with every [`CODE_TREE_EXCLUDED`] subtree removed.
///
/// Built in a throwaway `GIT_INDEX_FILE` (`read-tree`, `rm --cached`, `write-tree`), so neither
/// a work tree nor the repository's own index is touched. Committing only files under the
/// excluded paths therefore never changes the result.
pub async fn compute_code_tree_oid(repo_or_wt: &Path, rev: &str) -> Result<TreeOid, GitError> {
    let sha = rev_parse(repo_or_wt, rev).await?;
    let index = TempPath::new("code-index")?;
    let env = [("GIT_INDEX_FILE", utf8(index.path())?)];
    git_env(repo_or_wt, &["read-tree", sha.as_str()], &env).await?;
    let mut rm = vec![
        "rm",
        "--cached",
        "--sparse",
        "-r",
        "-f",
        "-q",
        "--ignore-unmatch",
        "--",
    ];
    rm.extend_from_slice(CODE_TREE_EXCLUDED);
    git_env(repo_or_wt, &rm, &env).await?;
    let tree = git_env(repo_or_wt, &["write-tree"], &env).await?;
    TreeOid::parse(tree.trim()).map_err(|e| GitError::InvalidRef(e.to_string()))
}

/// Blob OIDs on `rev` for each path in `paths` (normalized with [`normalize_repo_path`]).
///
/// Paths that are missing on `rev` or are not regular blobs are omitted, so a caller comparing
/// against a locked set fails closed. Any un-normalizable path is an error.
pub async fn hash_spec_files(
    repo_or_wt: &Path,
    rev: &str,
    paths: &[String],
) -> Result<BTreeMap<String, CommitSha>, GitError> {
    let normalized = paths
        .iter()
        .map(|p| normalize_repo_path(p).ok_or_else(|| GitError::InvalidPath(format!("{p:?}"))))
        .collect::<Result<Vec<_>, _>>()?;
    let sha = rev_parse(repo_or_wt, rev).await?;
    if normalized.is_empty() {
        return Ok(BTreeMap::new());
    }
    let entries = ls_tree(repo_or_wt, &sha, &normalized, false).await?;
    let mut out = BTreeMap::new();
    for (kind, oid, path) in entries {
        if kind == "blob" && normalized.contains(&path) {
            let oid = CommitSha::parse(&oid).map_err(|e| GitError::InvalidRef(e.to_string()))?;
            out.insert(path, oid);
        }
    }
    Ok(out)
}

/// `(type, oid, path)` for each `ls-tree` entry of `sha` under literal `paths`.
async fn ls_tree(
    repo: &Path,
    sha: &CommitSha,
    paths: &[String],
    recursive: bool,
) -> Result<Vec<(String, String, String)>, GitError> {
    let mut args = vec!["--literal-pathspecs", "ls-tree", "-z", "--full-tree"];
    if recursive {
        args.push("-r");
    }
    args.extend([sha.as_str(), "--"]);
    args.extend(paths.iter().map(String::as_str));
    let raw = git_bytes(repo, &args, &[]).await?;
    Ok(nul_split(&raw)
        .into_iter()
        .filter_map(|entry| {
            let (meta, path) = entry.split_once('\t')?;
            let mut meta = meta.split(' ');
            let (_mode, kind, oid) = (meta.next()?, meta.next()?, meta.next()?);
            Some((kind.to_owned(), oid.to_owned(), path.to_owned()))
        })
        .collect())
}

/// Bytes of `rel_path` on `rev`, or `None` when it is absent or not a regular blob.
pub async fn read_file_at_commit(
    repo: &Path,
    rev: &str,
    rel_path: &str,
) -> Result<Option<Vec<u8>>, GitError> {
    let path = normalize_repo_path(rel_path)
        .ok_or_else(|| GitError::InvalidPath(format!("{rel_path:?}")))?;
    let sha = rev_parse(repo, rev).await?;
    let hit = ls_tree(repo, &sha, std::slice::from_ref(&path), false)
        .await?
        .into_iter()
        .find(|(kind, _, p)| kind == "blob" && *p == path);
    match hit {
        Some((_, oid, _)) => Ok(Some(
            git_bytes(repo, &["cat-file", "blob", &oid], &[]).await?,
        )),
        None => Ok(None),
    }
}

/// Every blob path on `rev` under `prefix` (`""` lists the whole tree), sorted.
pub async fn list_files_at_commit(
    repo: &Path,
    rev: &str,
    prefix: &str,
) -> Result<Vec<String>, GitError> {
    let filter = if prefix.trim().is_empty() {
        Vec::new()
    } else {
        vec![
            normalize_repo_path(prefix)
                .ok_or_else(|| GitError::InvalidPath(format!("{prefix:?}")))?,
        ]
    };
    let sha = rev_parse(repo, rev).await?;
    let mut files: Vec<String> = ls_tree(repo, &sha, &filter, true)
        .await?
        .into_iter()
        .filter(|(kind, _, _)| kind == "blob")
        .map(|(_, _, path)| path)
        .collect();
    files.sort();
    Ok(files)
}

/// Paths whose content differs between `from` and `to` (no rename pairing), sorted.
pub async fn changed_files_between(
    repo_or_wt: &Path,
    from: &str,
    to: &str,
) -> Result<Vec<String>, GitError> {
    let (a, b) = resolve_pair(repo_or_wt, from, to).await?;
    let args = [
        "diff-tree",
        "-r",
        "-z",
        "--name-only",
        "--no-renames",
        a.as_str(),
        b.as_str(),
    ];
    let mut files = nul_split(&git_bytes(repo_or_wt, &args, &[]).await?);
    files.sort();
    files.dedup();
    Ok(files)
}

/// Unified diff `from..to` from plumbing, so no owner `diff.*` setting can change it.
pub async fn unified_diff(repo_or_wt: &Path, from: &str, to: &str) -> Result<String, GitError> {
    let (a, b) = resolve_pair(repo_or_wt, from, to).await?;
    let args = [
        "diff-tree",
        "-p",
        "-r",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        a.as_str(),
        b.as_str(),
    ];
    git(repo_or_wt, &args).await
}

/// Per-file line stats (`from..to`, `--no-renames`), sorted by path.
pub async fn changed_file_stats(
    repo_or_wt: &Path,
    from: &str,
    to: &str,
) -> Result<Vec<ChangedFileStat>, GitError> {
    let (a, b) = resolve_pair(repo_or_wt, from, to).await?;
    let args = [
        "diff-tree",
        "-r",
        "-z",
        "--numstat",
        "--no-renames",
        a.as_str(),
        b.as_str(),
    ];
    let raw = git_bytes(repo_or_wt, &args, &[]).await?;
    let mut stats = Vec::new();
    for entry in nul_split(&raw) {
        let mut parts = entry.splitn(3, '\t');
        let (Some(add), Some(del), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let is_binary = add == "-" || del == "-";
        stats.push(ChangedFileStat {
            path: path.to_owned(),
            added_lines: (!is_binary).then(|| add.parse().ok()).flatten(),
            deleted_lines: (!is_binary).then(|| del.parse().ok()).flatten(),
            is_binary,
        });
    }
    stats.sort_by(|x, y| x.path.cmp(&y.path));
    Ok(stats)
}

/// Unified diff `from..to` restricted to literal `paths` (`--no-renames`, plumbing-only).
pub async fn unified_diff_for_paths(
    repo_or_wt: &Path,
    from: &str,
    to: &str,
    paths: &[String],
) -> Result<String, GitError> {
    if paths.is_empty() {
        return Ok(String::new());
    }
    let (a, b) = resolve_pair(repo_or_wt, from, to).await?;
    let mut args = vec![
        "--literal-pathspecs",
        "diff-tree",
        "-p",
        "-r",
        "--no-renames",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        a.as_str(),
        b.as_str(),
        "--",
    ];
    args.extend(paths.iter().map(String::as_str));
    git(repo_or_wt, &args).await
}

/// Subset of `paths` marked `linguist-generated` (`set` or `true`) by `.gitattributes` at `rev`.
pub async fn linguist_generated_paths(
    repo_or_wt: &Path,
    rev: &str,
    paths: &[String],
) -> Result<BTreeSet<String>, GitError> {
    if paths.is_empty() {
        return Ok(BTreeSet::new());
    }
    let sha = rev_parse(repo_or_wt, rev).await?;
    let source = format!("--source={sha}");
    let mut stdin = Vec::new();
    for path in paths {
        stdin.extend_from_slice(path.as_bytes());
        stdin.push(0);
    }
    let args = [
        "check-attr",
        source.as_str(),
        "--stdin",
        "-z",
        "linguist-generated",
    ];
    let raw = git_bytes_with_stdin(repo_or_wt, &args, &stdin).await?;
    // With `-z`, each record is 3 NUL-terminated fields: <path> <attr> <info>.
    let fields: Vec<String> = raw
        .split(|b| *b == 0)
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    let mut out = BTreeSet::new();
    for [path, attr, info] in fields.as_chunks::<3>().0 {
        if attr == "linguist-generated"
            && (info == "set" || info.eq_ignore_ascii_case("true"))
            && !path.is_empty()
        {
            out.insert(path.clone());
        }
    }
    Ok(out)
}

/// Commits reachable from `to` but not `from`, oldest first.
pub async fn list_commits_between(
    repo_or_wt: &Path,
    from: &str,
    to: &str,
) -> Result<Vec<CommitSha>, GitError> {
    let (a, b) = resolve_pair(repo_or_wt, from, to).await?;
    let exclude = format!("^{a}");
    git(
        repo_or_wt,
        &["rev-list", "--reverse", b.as_str(), exclude.as_str()],
    )
    .await?
    .lines()
    .map(|l| CommitSha::parse(l.trim()).map_err(|e| GitError::InvalidRef(e.to_string())))
    .collect()
}

async fn resolve_pair(
    repo: &Path,
    from: &str,
    to: &str,
) -> Result<(CommitSha, CommitSha), GitError> {
    Ok((rev_parse(repo, from).await?, rev_parse(repo, to).await?))
}
