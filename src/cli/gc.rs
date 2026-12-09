//! `swarm-runner gc`: a read-only report of the `swarm/*` branches, run worktrees, directories
//! and symlinks that earlier runs left under `.swarm/runs`, each with whether it looks safe to
//! remove and why. It changes nothing; removing anything is left to the person reading it.
//!
//! - It reads the main checkout of the repository `--repo` belongs to, even when `--repo` is a
//!   linked worktree.
//! - Run state comes from the Hub database (`.swarm/advisor.db`) and each run's `run.db`, both
//!   opened read-only. A missing or unreadable Hub database means "no Hub record".
//! - Nothing reached through a symlink is examined: symlinks are listed as symlinks.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use rusqlite::{Connection, OpenFlags};

use crate::adapters::broker::{WORKER_BRANCHES_META_KEY, parse_worker_branches};
use crate::adapters::git;
use crate::adapters::worktree_cache;

/// Command-line arguments for `swarm-runner gc`.
#[derive(Debug, clap::Args)]
pub struct GcArgs {
    /// Repository to report on (any checkout of it; its main checkout is used).
    #[arg(long, default_value = ".")]
    repo: PathBuf,
}

/// One leftover item: what it is, whether it looks safe to remove, and why.
#[derive(Debug, Clone)]
pub struct GcItem {
    pub what: String,
    pub safe: bool,
    pub why: String,
}

/// Everything `gc` found.
#[derive(Debug, Default, Clone)]
pub struct GcReport {
    /// Canonical root of the main checkout.
    pub root: PathBuf,
    /// The main checkout's current branch, which "merged" is measured against; `None` when
    /// detached.
    pub head: Option<String>,
    pub items: Vec<GcItem>,
}

impl GcReport {
    fn keep(&mut self, what: String, why: impl Into<String>) {
        self.items.push(GcItem {
            what,
            safe: false,
            why: why.into(),
        });
    }

    fn safe(&mut self, what: String, why: String) {
        self.items.push(GcItem {
            what,
            safe: true,
            why,
        });
    }
}

const NEVER_FOLLOWED: &str = "a symlink; gc never follows symlinks";

/// Builds the report. Reads only: nothing on disk, in git or in any database is changed.
pub fn report(repo: &Path) -> Result<GcReport, String> {
    if !git::is_git_repo(repo) {
        return Err(format!("{} is not a git repository", repo.display()));
    }
    let root = git::main_worktree_root(repo)
        .map_err(|e| format!("cannot find the main checkout of {}: {e}", repo.display()))?;
    let mut out = GcReport {
        head: git::current_branch(&root),
        root: root.clone(),
        ..GcReport::default()
    };
    let swarm_dir = root.join(".swarm");
    let runs_dir = swarm_dir.join("runs");
    for dir in [&swarm_dir, &runs_dir] {
        if is_symlink(dir) {
            out.keep(
                format!("everything under {}", dir.display()),
                format!("{NEVER_FOLLOWED}, so nothing was examined"),
            );
            return Ok(out);
        }
    }

    let runs = runs_on_disk(&runs_dir, &mut out);
    let mut r = Reporter {
        root: &root,
        runs_dir,
        runs,
        states: hub_run_statuses(&swarm_dir.join("advisor.db")),
        checked_out: HashMap::new(),
        removable_checkouts: HashSet::new(),
        owners: HashMap::new(),
        registered: HashSet::new(),
        out,
    };
    r.report_worktrees()?;
    r.report_untracked_dirs();
    r.report_branches()?;
    Ok(r.out)
}

struct Reporter<'a> {
    root: &'a Path,
    /// Canonical `.swarm/runs` (it may not exist).
    runs_dir: PathBuf,
    /// Real (non-symlink) run directories, with the branches each recorded (`None`: no record).
    runs: BTreeMap<String, Option<Vec<String>>>,
    /// Hub status of each run that has a Hub record.
    states: HashMap<String, String>,
    /// Branches checked out in a worktree that should stay, with where.
    checked_out: HashMap<String, String>,
    /// Branches checked out only in worktrees that look safe to remove.
    removable_checkouts: HashSet<String>,
    /// Runs each branch belongs to, from run records and worktree locations.
    owners: HashMap<String, Vec<String>>,
    /// Resolved paths of every registered worktree.
    registered: HashSet<PathBuf>,
    out: GcReport,
}

fn run_status_protection(run_id: &str, status: Option<&str>) -> Option<String> {
    match status {
        Some("completed" | "stopped") => None,
        Some("running") => Some(format!("run {run_id} is running")),
        Some("interrupted") => Some(format!("run {run_id} was interrupted and can be resumed")),
        Some("paused") => Some(format!("run {run_id} is paused and can be resumed")),
        Some(other) => Some(format!(
            "run {run_id} has Hub status '{other}', which gc does not recognise"
        )),
        None => Some(format!(
            "run {run_id} has no Hub record, so gc cannot tell whether it is still running"
        )),
    }
}

impl Reporter<'_> {
    /// Why a run's leftovers must stay, or `None` when the run has ended.
    fn protection(&self, run_id: &str) -> Option<String> {
        run_status_protection(run_id, self.states.get(run_id).map(String::as_str))
    }

    fn report_worktrees(&mut self) -> Result<(), String> {
        for (id, branches) in &self.runs {
            for branch in branches.iter().flatten() {
                self.owners
                    .entry(branch.clone())
                    .or_default()
                    .push(id.clone());
            }
        }
        for wt in git::list_worktrees(self.root).map_err(|e| e.to_string())? {
            let resolved = resolve(&wt.path);
            self.registered.insert(resolved.clone());
            let (what, verdict) = self.judge_worktree(&wt, &resolved);
            if let Some(branch) = wt.branch {
                let at = format!("it is checked out at {}", wt.path.display());
                match verdict {
                    // The branch's own verdict applies once this worktree is gone.
                    Ok(_) => self.removable_checkouts.insert(branch),
                    Err(_) => self.checked_out.insert(branch, at).is_none(),
                };
            }
            match verdict {
                Ok(why) => self.out.safe(what, why),
                Err(why) => self.out.keep(what, why),
            }
        }
        Ok(())
    }

    /// `Ok(why)` when a registered worktree looks safe to remove, `Err(why)` when it must stay.
    fn judge_worktree(
        &mut self,
        wt: &git::WorktreeEntry,
        resolved: &Path,
    ) -> (String, Result<String, String>) {
        let shown = format!("worktree {}", wt.path.display());
        if is_symlink(&wt.path) || is_symlink(resolved) {
            return (
                format!("symlink {}", wt.path.display()),
                Err(format!("registered as a worktree but {NEVER_FOLLOWED}")),
            );
        }
        let Some(run_id) = run_of_worktree(&self.runs_dir, resolved) else {
            return (
                shown,
                Err("not a run worktree under .swarm/runs (main checkout or made by hand)".into()),
            );
        };
        if let Some(branch) = &wt.branch {
            self.owners
                .entry(branch.clone())
                .or_default()
                .push(run_id.clone());
        }
        let verdict = if let Some(why) = self.protection(&run_id) {
            Err(why)
        } else if !resolved.exists() {
            Ok(format!(
                "run {run_id} ended and the directory is already gone"
            ))
        } else if wt.branch.is_none() {
            Err("its HEAD is detached, so commits made there may exist on no branch".into())
        } else if let Ok(Some(what)) = git::operation_in_progress(resolved) {
            Err(what.into())
        } else {
            let skip = worktree_cache::warmer_links(self.root, resolved);
            match git::is_worktree_pristine(resolved, &skip) {
                Ok(true) => Ok(format!("clean worktree of a run that ended ({run_id})")),
                Ok(false) => Err("it has uncommitted changes or untracked files".into()),
                Err(e) => Err(format!("could not read its status: {e}")),
            }
        };
        (shown, verdict)
    }

    /// Lists entries under `.swarm/runs/<run>/worktrees/` that git does not track.
    fn report_untracked_dirs(&mut self) {
        for run_id in self.runs.keys() {
            let worktrees_dir = self.runs_dir.join(run_id).join("worktrees");
            if is_symlink(&worktrees_dir) {
                self.out.keep(
                    format!("symlink {}", worktrees_dir.display()),
                    NEVER_FOLLOWED,
                );
                continue;
            }
            let Ok(entries) = std::fs::read_dir(&worktrees_dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if self.registered.contains(&path) {
                    continue; // Already reported as a worktree.
                }
                if entry.file_type().is_ok_and(|t| t.is_symlink()) {
                    self.out
                        .keep(format!("symlink {}", path.display()), NEVER_FOLLOWED);
                } else {
                    self.out.keep(
                        format!("directory {}", path.display()),
                        "git does not track it as a worktree, so gc cannot check it for \
                         uncommitted work; look inside before deleting it by hand",
                    );
                }
            }
        }
    }

    fn report_branches(&mut self) -> Result<(), String> {
        // Unprotected-looking branches may belong to a protected run that has no branch record.
        let unrecorded_protected: Vec<&str> = self
            .runs
            .iter()
            .filter(|(id, branches)| branches.is_none() && self.protection(id).is_some())
            .map(|(id, _)| id.as_str())
            .collect();
        let branches =
            git::list_local_branches(self.root, "refs/heads/swarm/").map_err(|e| e.to_string())?;
        for branch in branches {
            let owners = self.owners.get(&branch);
            let protected = owners.and_then(|o| o.iter().find_map(|run| self.protection(run)));
            let keep = if let Some(why) = protected {
                Some(why)
            } else if let Some(why) = self.checked_out.get(&branch) {
                Some(why.clone())
            } else if owners.is_none() && !unrecorded_protected.is_empty() {
                Some(format!(
                    "no run records it, and run(s) {} have no branch record and are not known \
                     to have ended, so it may belong to one of them",
                    unrecorded_protected.join(", ")
                ))
            } else {
                None
            };
            let keep = keep.or_else(|| match &self.out.head {
                None => Some(
                    "the main checkout is on a detached HEAD, so gc cannot tell \
                              whether it is merged"
                        .to_owned(),
                ),
                Some(head) if !git::is_branch_merged_into(self.root, &branch, head) => {
                    Some(format!("it has commits that are not on {head}"))
                }
                Some(_) => None,
            });
            let what = format!("branch {branch}");
            if let Some(why) = keep {
                self.out.keep(what, why);
                continue;
            }
            let head = self.out.head.clone().unwrap_or_default();
            let mut why = format!("fully merged into {head}");
            if owners.is_none() {
                why.push_str("; no run records it");
            }
            if self.removable_checkouts.contains(&branch) {
                why.push_str("; remove its worktree first");
            }
            self.out.safe(what, why);
        }
        Ok(())
    }
}

/// Real (non-symlink) run directories under `runs_dir`, with their branch records. Symlinks are
/// reported and skipped.
fn runs_on_disk(runs_dir: &Path, out: &mut GcReport) -> BTreeMap<String, Option<Vec<String>>> {
    let mut runs = BTreeMap::new();
    let Ok(entries) = std::fs::read_dir(runs_dir) else {
        return runs;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            out.keep(
                format!("symlink {}", entry.path().display()),
                NEVER_FOLLOWED,
            );
        } else if file_type.is_dir() {
            runs.insert(
                entry.file_name().to_string_lossy().into_owned(),
                recorded_branches(&entry.path().join("run.db")),
            );
        }
    }
    runs
}

/// Opens `db` for reading. With no `-wal` file beside it (nobody has it open), it is opened
/// `immutable`, because even a read-only open of a WAL database creates `-wal` and `-shm` files.
/// With a `-wal` file (the Hub is live, or stopped uncleanly), a plain read-only open sees the
/// latest writes; SQLite then creates or updates the `-shm` file beside it, which is its own
/// lock bookkeeping and holds no data. Reading a stale copy instead could call a live run ended.
fn open_read_only(db: &Path) -> Option<Connection> {
    if !std::fs::symlink_metadata(db).is_ok_and(|m| m.is_file()) {
        return None;
    }
    let mut wal = db.as_os_str().to_owned();
    wal.push("-wal");
    if Path::new(&wal).exists() {
        return Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).ok();
    }
    let path = db
        .to_str()?
        .replace('%', "%25")
        .replace('?', "%3f")
        .replace('#', "%23");
    Connection::open_with_flags(
        format!("file:{path}?immutable=1"),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .ok()
}

/// The branches a run recorded in its `run.db`; `None` when the run has no record.
fn recorded_branches(db: &Path) -> Option<Vec<String>> {
    let raw: String = open_read_only(db)?
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            [WORKER_BRANCHES_META_KEY],
            |row| row.get(0),
        )
        .ok()?;
    Some(
        parse_worker_branches(Some(&raw))
            .into_iter()
            .map(|(_, branch)| branch)
            .collect(),
    )
}

/// Hub run statuses keyed by run directory name. A missing or unreadable database gives none.
fn hub_run_statuses(db: &Path) -> HashMap<String, String> {
    let Some(conn) = open_read_only(db) else {
        return HashMap::new();
    };
    let Ok(mut stmt) = conn.prepare("SELECT run_dir, status FROM run_records") else {
        return HashMap::new();
    };
    let Ok(rows) = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    }) else {
        return HashMap::new();
    };
    rows.flatten()
        .filter_map(|(dir, status)| {
            let id = Path::new(&dir).file_name()?.to_string_lossy().into_owned();
            Some((id, status))
        })
        .collect()
}

fn is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

/// `path` with every symlink resolved, for paths whose tail may no longer exist: the longest
/// existing ancestor is canonicalised and the missing components are appended.
fn resolve(path: &Path) -> PathBuf {
    let mut missing = Vec::new();
    let mut current = path;
    loop {
        if let Ok(canonical) = crate::adapters::platform::canonicalize(current) {
            return missing
                .iter()
                .rev()
                .fold(canonical, |acc: PathBuf, part| acc.join(part));
        }
        match (current.parent(), current.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name.to_owned());
                current = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// If resolved `path` is `<runs_dir>/<run_id>/worktrees/<name>`, returns `run_id`.
fn run_of_worktree(runs_dir: &Path, path: &Path) -> Option<String> {
    let rest = path.strip_prefix(runs_dir).ok()?;
    let parts: Vec<_> = rest.components().collect();
    match parts.as_slice() {
        [
            Component::Normal(run),
            Component::Normal(dir),
            Component::Normal(_),
        ] if *dir == "worktrees" => Some(run.to_string_lossy().into_owned()),
        _ => None,
    }
}

/// Prints one line per item.
pub fn print_report(report: &GcReport) {
    println!("Repository: {}", report.root.display());
    println!("This is a report only: gc changes nothing.");
    for item in &report.items {
        let verdict = if item.safe {
            "looks safe to remove"
        } else {
            "keep"
        };
        println!("{}: {verdict}: {}", item.what, item.why);
    }
    if report.items.is_empty() {
        println!("Nothing left over.");
    }
}

/// Entry point for `swarm-runner gc`.
pub fn cmd_gc(args: &GcArgs) -> std::process::ExitCode {
    match report(&args.repo) {
        Ok(report) => {
            print_report(&report);
            std::process::ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error: {e}");
            std::process::ExitCode::from(1)
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "unit test assertions fail loudly")]
mod tests {
    use super::*;

    #[test]
    fn protection_treats_paused_like_interrupted() {
        for status in ["paused", "interrupted"] {
            let why = run_status_protection("run-1", Some(status)).expect("resumable protected");
            assert!(
                why.contains("can be resumed") && !why.contains("recognise"),
                "{status}: {why}"
            );
        }
        assert!(run_status_protection("run-1", Some("completed")).is_none());
    }
}
