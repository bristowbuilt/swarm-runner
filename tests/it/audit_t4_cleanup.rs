//! Run-end cleanup of worker worktrees/branches and `swarm-runner gc`, against throwaway repos.
//!
//! Every test builds its own repository under a fresh temp directory and asserts on what exists
//! afterwards. The rule under test: cleanup never destroys work nobody has seen.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration test assertions fail tests explicitly"
)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use swarm_runner::adapters::broker::{AddWorkerParams, SwarmBroker};
use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::hub::{AdvisorStore, RunRecord, SwarmHub};
use swarm_runner::cli::gc;
use swarm_runner::core::types::{MemberName, ProofTier, RoleId, WorkflowMode, WorkspaceMode};
use tempfile::TempDir;

fn git_try(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .expect("spawn git")
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = git_try(dir, args);
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A temp repo on `main` with one commit holding `a.txt`. `.swarm/` is ignored, as in real
/// projects. The repo path is canonical and always inside the temp directory.
fn temp_repo() -> (TempDir, PathBuf) {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().canonicalize().unwrap().join("repo");
    assert!(repo.starts_with(std::env::temp_dir().canonicalize().unwrap()));
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join(".gitignore"), ".swarm/\n").unwrap();
    std::fs::write(repo.join("a.txt"), "original\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    (tmp, repo)
}

fn commit_file(dir: &Path, name: &str) {
    std::fs::write(dir.join(name), name).unwrap();
    git(dir, &["add", name]);
    git(dir, &["commit", "-q", "-m", name]);
}

fn branches(repo: &Path) -> Vec<String> {
    git(
        repo,
        &["for-each-ref", "--format=%(refname:short)", "refs/heads/"],
    )
    .lines()
    .map(ToOwned::to_owned)
    .collect()
}

fn has_branch(repo: &Path, branch: &str) -> bool {
    branches(repo).iter().any(|b| b == branch)
}

fn current_branch(dir: &Path) -> String {
    git(dir, &["symbolic-ref", "--short", "HEAD"])
        .trim()
        .to_owned()
}

fn open_broker(tmp: &TempDir, repo: &Path, run_id: &str) -> SwarmBroker {
    let run_dir = repo.join(".swarm/runs").join(run_id);
    let hub_home = crate::with_saved_models(tmp.path().join("hub-home"));
    SwarmBroker::open_for_hub(repo.to_path_buf(), run_dir, &hub_home)
        .expect("open broker")
        .0
}

/// Adds a `workspace: "share"` worker and returns its worktree and the branch created for it.
fn add_share_worker(broker: &SwarmBroker, name: &str) -> (PathBuf, String) {
    broker
        .add_worker(
            &MemberName::coordinator(),
            AddWorkerParams {
                name: name.to_owned(),
                role: RoleId::Builder,
                brief: "cleanup test".to_owned(),
                model: None,
                workspace: WorkspaceMode::Share,
                channels: vec![],
                fork: None,
                owned_paths: vec![],
            },
        )
        .expect("add worker");
    let member = broker
        .list_members()
        .unwrap()
        .into_iter()
        .find(|m| m.name.as_str() == name)
        .unwrap();
    let wt = PathBuf::from(member.workspace_path);
    let branch = current_branch(&wt);
    (wt, branch)
}

fn record(repo: &Path, run_id: &str, status: &str) {
    let store = AdvisorStore::open(repo).unwrap();
    store
        .upsert_run_record(&RunRecord {
            run_id: run_id.to_owned(),
            title: run_id.to_owned(),
            goal: String::new(),
            run_dir: repo
                .join(".swarm/runs")
                .join(run_id)
                .to_string_lossy()
                .into_owned(),
            proof_tier: ProofTier::Stateful,
            workflow_mode: WorkflowMode::default(),
            status: status.to_owned(),
            started_at_utc: String::new(),
            finished_at_utc: None,
            summary: String::new(),
        })
        .unwrap();
}

/// Builds the `gc` report for `repo` (always a temp repo).
fn gc_report(repo: &Path) -> gc::GcReport {
    assert!(repo.starts_with(std::env::temp_dir().canonicalize().unwrap()));
    let report = gc::report(repo).unwrap();
    gc::print_report(&report);
    report
}

/// The item whose description contains `what`, as `(safe, why)`.
fn item<'a>(report: &'a gc::GcReport, what: &str) -> (bool, &'a str) {
    let found: Vec<_> = report
        .items
        .iter()
        .filter(|i| i.what.contains(what))
        .collect();
    assert_eq!(
        found.len(),
        1,
        "{what} listed {} times: {report:#?}",
        found.len()
    );
    (found[0].safe, found[0].why.as_str())
}

// ---------------------------------------------------------------------------------------------
// Run-end cleanup
// ---------------------------------------------------------------------------------------------

#[test]
fn run_end_removes_worktrees_deletes_merged_branch_and_keeps_unmerged_branch() {
    let (tmp, repo) = temp_repo();
    let broker = open_broker(&tmp, &repo, "run-1");
    let (merged_wt, merged_branch) = add_share_worker(&broker, "alpha");
    let (unmerged_wt, unmerged_branch) = add_share_worker(&broker, "beta");
    commit_file(&merged_wt, "m.txt");
    commit_file(&unmerged_wt, "u.txt");
    git(&repo, &["merge", "-q", "--no-edit", &merged_branch]);

    let report = broker.prune_run_worktrees();

    assert!(!merged_wt.exists() && !unmerged_wt.exists());
    assert!(!has_branch(&repo, &merged_branch));
    assert!(has_branch(&repo, &unmerged_branch));
    assert_eq!(report.deleted_branches, vec![merged_branch]);
    assert_eq!(report.kept_unmerged_branches, vec![unmerged_branch.clone()]);
    assert!(report.failed.is_empty(), "{report:?}");
    assert!(report.notice().unwrap().contains(&unmerged_branch));
}

#[test]
fn run_end_saves_uncommitted_edit_and_new_file_on_worker_branch() {
    let (tmp, repo) = temp_repo();
    let broker = open_broker(&tmp, &repo, "run-1");
    let (wt, branch) = add_share_worker(&broker, "alpha");
    std::fs::write(wt.join("a.txt"), "edited by worker\n").unwrap();
    std::fs::write(wt.join("new.txt"), "brand new\n").unwrap();

    let report = broker.prune_run_worktrees();

    assert!(!wt.exists(), "worktree removed after saving: {report:?}");
    assert!(has_branch(&repo, &branch));
    assert_eq!(
        git(&repo, &["show", &format!("{branch}:a.txt")]),
        "edited by worker\n"
    );
    assert_eq!(
        git(&repo, &["show", &format!("{branch}:new.txt")]),
        "brand new\n"
    );
    let author = git(&repo, &["log", "-1", "--format=%an %s", &branch]);
    assert!(author.starts_with("swarm-runner "), "{author}");
    assert_eq!(report.saved_work_branches, vec![branch.clone()]);
    assert_eq!(report.kept_unmerged_branches, vec![branch]);
}

#[test]
fn run_end_keeps_worktree_in_the_middle_of_a_merge() {
    let (tmp, repo) = temp_repo();
    let broker = open_broker(&tmp, &repo, "run-1");
    let (wt, branch) = add_share_worker(&broker, "alpha");
    // A conflicting change on main, merged into the worker's branch and left unresolved.
    std::fs::write(repo.join("a.txt"), "main side\n").unwrap();
    git(&repo, &["commit", "-q", "-am", "main side"]);
    std::fs::write(wt.join("a.txt"), "worker side\n").unwrap();
    git(&wt, &["commit", "-q", "-am", "worker side"]);
    let worker_tip = git(&wt, &["rev-parse", "HEAD"]);
    let merge = git_try(&wt, &["merge", "main"]);
    assert!(!merge.status.success(), "merge must conflict");

    let report = broker.prune_run_worktrees();

    assert!(wt.join("a.txt").exists(), "worktree kept");
    let merge_head = git(&wt, &["rev-parse", "--git-path", "MERGE_HEAD"]);
    assert!(
        wt.join(merge_head.trim()).exists(),
        "merge still in progress"
    );
    assert_eq!(
        git(&wt, &["rev-parse", "HEAD"]),
        worker_tip,
        "nothing committed"
    );
    assert!(has_branch(&repo, &branch));
    let notice = report.notice().unwrap();
    assert!(
        notice.contains(&wt.display().to_string()) && notice.contains("merge"),
        "{notice}"
    );
}

#[test]
fn run_end_never_deletes_a_branch_the_worker_checked_out() {
    let (tmp, repo) = temp_repo();
    git(&repo, &["branch", "release-v1"]); // fully merged into main
    let broker = open_broker(&tmp, &repo, "run-1");
    let (wt, own_branch) = add_share_worker(&broker, "alpha");
    git(&wt, &["checkout", "-q", "release-v1"]);

    let report = broker.prune_run_worktrees();

    assert!(has_branch(&repo, "release-v1"), "{report:?}");
    assert!(wt.exists(), "worktree not on its own branch is kept");
    // The worker's own recorded branch is merged and checked out nowhere: deleted.
    assert!(!has_branch(&repo, &own_branch), "{report:?}");
    assert!(report.notice().unwrap().contains("release-v1"));
}

#[test]
fn run_end_on_detached_main_checkout_deletes_no_branch() {
    let (tmp, repo) = temp_repo();
    let broker = open_broker(&tmp, &repo, "run-1");
    let (wt, branch) = add_share_worker(&broker, "alpha");
    commit_file(&wt, "w.txt");
    // The owner sits on a detached HEAD at a commit that exists only on the worker's branch.
    let tip = git(&wt, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "-q", "--detach", tip.trim()]);

    let report = broker.prune_run_worktrees();

    assert!(!wt.exists());
    assert!(has_branch(&repo, &branch), "{report:?}");
    assert_eq!(report.deleted_branches, Vec::<String>::new());
    assert!(report.notice().unwrap().contains("detached HEAD"));
}

#[test]
fn killed_worker_is_left_alone_until_run_end_then_saved_and_cleaned() {
    let (tmp, repo) = temp_repo();
    let broker = open_broker(&tmp, &repo, "run-1");
    let (wt, branch) = add_share_worker(&broker, "gamma");
    let (clean_wt, merged) = add_share_worker(&broker, "delta");
    std::fs::write(wt.join("wip.txt"), "unsaved\n").unwrap();
    let tip = git(&repo, &["rev-parse", &branch]);

    broker
        .kill_worker(&MemberName::coordinator(), "gamma")
        .unwrap();
    broker
        .kill_worker(&MemberName::coordinator(), "delta")
        .unwrap();

    // Killing touches neither the worktree nor the branch: the agent may still be writing.
    assert_eq!(
        std::fs::read_to_string(wt.join("wip.txt")).unwrap(),
        "unsaved\n"
    );
    assert!(git(&wt, &["status", "--porcelain"]).contains("wip.txt"));
    assert_eq!(git(&repo, &["rev-parse", &branch]), tip);
    assert!(clean_wt.exists());

    let report = broker.prune_run_worktrees();
    assert!(!wt.exists() && !clean_wt.exists(), "{report:?}");
    assert_eq!(
        git(&repo, &["show", &format!("{branch}:wip.txt")]),
        "unsaved\n"
    );
    assert_eq!(report.saved_work_branches, vec![branch.clone()]);
    assert_eq!(report.kept_unmerged_branches, vec![branch]);
    assert_eq!(report.deleted_branches, vec![merged.clone()]);
    assert!(!has_branch(&repo, &merged));
}

#[test]
fn run_end_keeps_tracked_and_worker_made_symlinks_as_work() {
    let (tmp, repo) = temp_repo();
    // The repository itself tracks `node_modules -> vendor`.
    std::fs::create_dir_all(repo.join("vendor")).unwrap();
    std::fs::write(repo.join("vendor/lib.js"), "lib").unwrap();
    std::os::unix::fs::symlink("vendor", repo.join("node_modules")).unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "vendored"]);
    let broker = open_broker(&tmp, &repo, "run-1");
    let (wt, branch) = add_share_worker(&broker, "alpha");
    commit_file(&wt, "w.txt");
    // The worker made an uncommitted symlink of its own.
    std::os::unix::fs::symlink("vendor", wt.join(".venv")).unwrap();

    let report = broker.prune_run_worktrees();

    assert!(!wt.exists(), "{report:?}");
    let tree = git(&repo, &["ls-tree", &branch]);
    assert!(
        tree.contains("120000") && tree.contains("\tnode_modules\n"),
        "{tree}"
    );
    assert!(tree.contains("\t.venv\n"), "worker's symlink saved: {tree}");
    assert_eq!(report.saved_work_branches, vec![branch]);
}

/// Makes the link the cache warmer makes: `<wt>/node_modules -> <main>/node_modules`, where the
/// main checkout ignores `node_modules/` (so in the worktree git sees the link as untracked).
fn warmer_link(repo: &Path, wt: &Path) -> PathBuf {
    std::fs::write(repo.join(".git/info/exclude"), "node_modules/\n").unwrap();
    let cache = repo.join("node_modules");
    std::fs::create_dir_all(cache.join("pkg")).unwrap();
    std::fs::write(cache.join("pkg/index.js"), "cached").unwrap();
    std::os::unix::fs::symlink(cache.canonicalize().unwrap(), wt.join("node_modules")).unwrap();
    cache
}

#[test]
fn run_end_removes_warmer_link_without_saving_it_or_touching_the_cache() {
    let (tmp, repo) = temp_repo();
    let broker = open_broker(&tmp, &repo, "run-1");
    let (wt, branch) = add_share_worker(&broker, "alpha");
    let cache = warmer_link(&repo, &wt);
    assert!(git(&wt, &["status", "--porcelain"]).contains("node_modules"));

    let report = broker.prune_run_worktrees();

    assert!(!wt.exists(), "{report:?}");
    assert!(report.saved_work_branches.is_empty(), "{report:?}");
    assert!(!has_branch(&repo, &branch), "clean merged branch deleted");
    assert_eq!(
        std::fs::read_to_string(cache.join("pkg/index.js")).unwrap(),
        "cached"
    );
}

#[test]
fn git_worktree_remove_unlinks_an_ignored_symlink_without_following_it() {
    let (_tmp, repo) = temp_repo();
    std::fs::write(repo.join(".git/info/exclude"), "node_modules\n").unwrap();
    let cache = repo.join("node_modules");
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::write(cache.join("f.js"), "cached").unwrap();
    let wt = repo.join("../wt");
    git(
        &repo,
        &["worktree", "add", "-q", "-b", "x", &wt.to_string_lossy()],
    );
    std::os::unix::fs::symlink(&cache, wt.join("node_modules")).unwrap();

    git(&repo, &["worktree", "remove", "--", &wt.to_string_lossy()]);

    assert!(!wt.exists());
    assert_eq!(
        std::fs::read_to_string(cache.join("f.js")).unwrap(),
        "cached"
    );
}

#[test]
fn run_end_keeps_worktree_with_nested_repository_exactly_as_found() {
    let (tmp, repo) = temp_repo();
    let broker = open_broker(&tmp, &repo, "run-1");
    let (wt, branch) = add_share_worker(&broker, "alpha");
    warmer_link(&repo, &wt);
    std::fs::write(wt.join("a.txt"), "edited\n").unwrap();
    let nested = wt.join("nested");
    std::fs::create_dir_all(&nested).unwrap();
    git(&nested, &["init", "-q"]);
    commit_file(&nested, "n.txt");
    let index = wt.join(git(&wt, &["rev-parse", "--git-path", "index"]).trim());
    let index_before = std::fs::read(&index).unwrap();
    let tip = git(&repo, &["rev-parse", &branch]);

    let report = broker.prune_run_worktrees();

    assert_eq!(
        git(&repo, &["rev-parse", &branch]),
        tip,
        "nothing committed"
    );
    assert_eq!(
        std::fs::read(&index).unwrap(),
        index_before,
        "index untouched"
    );
    assert!(
        wt.join("node_modules").symlink_metadata().is_ok(),
        "link kept"
    );
    assert_eq!(
        std::fs::read_to_string(wt.join("a.txt")).unwrap(),
        "edited\n"
    );
    assert_eq!(report.saved_work_branches, Vec::<String>::new());
    let notice = report.notice().unwrap();
    assert!(notice.contains("nested git repository"), "{notice}");
}

#[test]
fn run_end_reports_failed_removal_and_still_names_the_saved_branch() {
    let (tmp, repo) = temp_repo();
    let broker = open_broker(&tmp, &repo, "run-1");
    let (wt, branch) = add_share_worker(&broker, "alpha");
    std::fs::write(wt.join("wip.txt"), "wip\n").unwrap();
    git(&repo, &["worktree", "lock", &wt.to_string_lossy()]);

    let report = broker.prune_run_worktrees();

    assert!(wt.exists());
    assert_eq!(git(&repo, &["show", &format!("{branch}:wip.txt")]), "wip\n");
    assert_eq!(report.saved_work_branches, vec![branch]);
    assert_eq!(report.failed.len(), 1, "{report:?}");
    assert!(report.notice().unwrap().contains("Could not remove"));
}

#[test]
fn rejected_add_worker_leaves_no_worktree_or_branch() {
    let (tmp, repo) = temp_repo();
    let broker = open_broker(&tmp, &repo, "run-1");
    add_share_worker(&broker, "alpha");
    let before = (branches(&repo), git(&repo, &["worktree", "list"]));
    for (name, fork) in [("beta", Some("not a name!".to_owned())), ("alpha", None)] {
        let added = broker.add_worker(
            &MemberName::coordinator(),
            AddWorkerParams {
                name: name.to_owned(),
                role: RoleId::Builder,
                brief: "rejected".to_owned(),
                model: None,
                workspace: WorkspaceMode::Share,
                channels: vec![],
                fork,
                owned_paths: vec![],
            },
        );
        assert!(added.is_err(), "{name} must be rejected");
    }
    assert_eq!((branches(&repo), git(&repo, &["worktree", "list"])), before);
}

/// A coordinator that parks immediately and workers that do nothing, so a Hub run stays
/// active until it is stopped.
#[derive(Default)]
struct IdleExecutor;

impl TurnExecutor for IdleExecutor {
    fn execute_turn(&self, _req: TurnRequest) -> BoxTurnFuture<'_> {
        Box::pin(async {
            Ok(TurnOutcome {
                session_id: None,
                final_text: "end_turn".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hub_stop_saves_uncommitted_edit_and_new_file_on_worker_branch() {
    let (tmp, repo) = temp_repo();
    let hub = Arc::new(
        SwarmHub::open(
            crate::with_saved_models(tmp.path().join("hub-home")),
            Arc::new(IdleExecutor),
        )
        .unwrap(),
    );
    let reg = hub.register_repo(&repo).unwrap();
    let brief = hub
        .create_brief_proposal(&reg.id, "stop test", "do nothing", &[], ProofTier::None)
        .unwrap();
    let run = hub
        .launch_brief(&reg.id, &brief.id, None, None, None)
        .unwrap();
    let broker = hub.resolve_run_broker(&reg.id, &run.run_id).unwrap();
    let (wt, branch) = add_share_worker(&broker, "alpha");
    std::fs::write(wt.join("a.txt"), "edited before stop\n").unwrap();
    std::fs::write(wt.join("new.txt"), "new before stop\n").unwrap();

    hub.stop_active_swarm(&reg.id).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let finished = loop {
        let rec = AdvisorStore::open(&repo)
            .unwrap()
            .list_run_records()
            .unwrap()
            .into_iter()
            .find(|r| r.run_id == run.run_id)
            .unwrap();
        if rec.status == "stopped" {
            break rec;
        }
        assert!(tokio::time::Instant::now() < deadline, "run never stopped");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    assert!(!wt.exists(), "worktree removed after saving");
    assert!(has_branch(&repo, &branch));
    assert_eq!(
        git(&repo, &["show", &format!("{branch}:a.txt")]),
        "edited before stop\n"
    );
    assert_eq!(
        git(&repo, &["show", &format!("{branch}:new.txt")]),
        "new before stop\n"
    );
    assert!(finished.summary.contains(&branch), "{}", finished.summary);
}

// ---------------------------------------------------------------------------------------------
// gc (a read-only report)
// ---------------------------------------------------------------------------------------------

#[test]
fn gc_changes_nothing_on_disk() {
    let (tmp, repo) = temp_repo();
    let broker = open_broker(&tmp, &repo, "ended");
    let (wt, _) = add_share_worker(&broker, "w1");
    std::fs::write(wt.join("wip.txt"), "x").unwrap();
    drop(broker);
    record(&repo, "ended", "completed");
    let advisor = repo.join(".swarm/advisor.db");
    let run_db = repo.join(".swarm/runs/ended/run.db");
    // The worktree's own index file: a plain `git status` would rewrite it.
    let index = PathBuf::from(git(&wt, &["rev-parse", "--git-path", "index"]).trim());
    let snapshot = || {
        let mut files: Vec<_> = [repo.join(".swarm"), repo.join(".swarm/runs/ended")]
            .iter()
            .flat_map(|d| std::fs::read_dir(d).unwrap())
            .map(|e| e.unwrap().path())
            .collect();
        files.sort();
        (
            std::fs::read(&advisor).unwrap(),
            std::fs::read(&run_db).unwrap(),
            files,
            branches(&repo),
            git(&repo, &["worktree", "list", "--porcelain"]),
            (
                std::fs::read(&index).unwrap(),
                std::fs::metadata(&index).unwrap().modified().unwrap(),
            ),
        )
    };
    let before = snapshot();

    let out = Command::new(env!("CARGO_BIN_EXE_swarm-runner"))
        .args(["gc", "--repo"])
        .arg(&repo)
        .output()
        .unwrap();

    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("changes nothing"), "{stdout}");
    assert!(
        stdout.contains("uncommitted changes"),
        "Hub record was read: {stdout}"
    );
    let after = snapshot();
    assert!(after.0 == before.0, "advisor.db changed");
    assert!(after.1 == before.1, "run.db changed");
    assert_eq!(after.2, before.2);
    assert_eq!(after.3, before.3);
    assert_eq!(after.4, before.4);
    assert!(after.5 == before.5, "the worktree's index was rewritten");
}

#[test]
fn gc_reports_unreadable_hub_database_as_no_record() {
    let (tmp, repo) = temp_repo();
    let broker = open_broker(&tmp, &repo, "ended");
    let (wt, _) = add_share_worker(&broker, "w1");
    std::fs::write(repo.join(".swarm/advisor.db"), "not a database").unwrap();

    let report = gc_report(&repo);

    let (safe, why) = item(&report, &wt.display().to_string());
    assert!(!safe && why.contains("no Hub record"), "{why}");
}

#[test]
fn gc_explains_each_item() {
    let (tmp, repo) = temp_repo();
    let broker = open_broker(&tmp, &repo, "ended");
    let (merged_wt, merged) = add_share_worker(&broker, "w1");
    let (unmerged_wt, unmerged) = add_share_worker(&broker, "w2");
    let (dirty_wt, _) = add_share_worker(&broker, "w3");
    commit_file(&merged_wt, "w1.txt");
    commit_file(&unmerged_wt, "w2.txt");
    git(&repo, &["merge", "-q", "--no-edit", &merged]);
    std::fs::write(dirty_wt.join("wip.txt"), "x").unwrap();
    record(&repo, "ended", "completed");

    let report = gc_report(&repo);

    assert_eq!(report.head.as_deref(), Some("main"));
    let (safe, why) = item(&report, &format!("worktree {}", merged_wt.display()));
    assert!(safe && why.contains("clean worktree"), "{why}");
    let (safe, why) = item(&report, &format!("branch {merged}"));
    assert!(safe && why.contains("fully merged into main"), "{why}");
    let (safe, why) = item(&report, &format!("branch {unmerged}"));
    assert!(
        !safe && why.contains("commits that are not on main"),
        "{why}"
    );
    let (safe, why) = item(&report, &format!("worktree {}", dirty_wt.display()));
    assert!(!safe && why.contains("uncommitted"), "{why}");
    let main = format!("worktree {}", repo.display());
    assert!(report.items.iter().any(|i| i.what == main && !i.safe));
}

#[test]
fn gc_never_describes_anything_behind_a_symlinked_run_directory() {
    let (tmp, repo) = temp_repo();
    let outside = tmp.path().canonicalize().unwrap().join("outside");
    std::fs::create_dir_all(outside.join("worktrees/w1")).unwrap();
    std::fs::write(outside.join("worktrees/w1/precious.txt"), "only copy").unwrap();
    std::fs::create_dir_all(repo.join(".swarm/runs/ended")).unwrap();
    std::os::unix::fs::symlink(&outside, repo.join(".swarm/runs/ended/worktrees")).unwrap();
    std::os::unix::fs::symlink(&outside, repo.join(".swarm/runs/linked-run")).unwrap();
    record(&repo, "ended", "completed");
    record(&repo, "linked-run", "completed");

    let report = gc_report(&repo);

    assert!(outside.join("worktrees/w1/precious.txt").exists());
    assert!(
        report
            .items
            .iter()
            .all(|i| !i.what.contains("outside") && !i.why.contains("outside")),
        "{report:#?}"
    );
    // Match the path segment, not bare "w1": random temp dir names (".tmpI6PHw1") contain it.
    assert!(
        report
            .items
            .iter()
            .all(|i| !i.what.contains("worktrees/w1")),
        "{report:#?}"
    );
    for name in ["runs/linked-run", "ended/worktrees"] {
        let (safe, why) = item(&report, name);
        assert!(!safe && why.contains("never follows symlinks"), "{why}");
    }
}

#[test]
fn gc_reports_broken_symlink_worktree_once() {
    let (tmp, repo) = temp_repo();
    let broker = open_broker(&tmp, &repo, "ended");
    let (wt, _) = add_share_worker(&broker, "w1");
    drop(broker);
    record(&repo, "ended", "completed");
    let moved = tmp.path().join("moved");
    std::fs::rename(&wt, &moved).unwrap();
    std::os::unix::fs::symlink(tmp.path().join("nowhere"), &wt).unwrap();

    let report = gc_report(&repo);

    let (safe, why) = item(&report, &wt.display().to_string());
    assert!(!safe && why.contains("symlink"), "{why}");
}

#[test]
fn gc_keeps_orphaned_directory() {
    let (_tmp, repo) = temp_repo();
    let orphan = repo.join(".swarm/runs/ended/worktrees/w3");
    std::fs::create_dir_all(&orphan).unwrap();
    std::fs::write(orphan.join("only-copy.txt"), "exists nowhere else").unwrap();
    record(&repo, "ended", "completed");

    let report = gc_report(&repo);

    let (safe, why) = item(&report, "worktrees/w3");
    assert!(!safe && why.contains("does not track"), "{why}");
}

#[test]
fn gc_on_detached_main_checkout_calls_no_branch_safe() {
    let (tmp, repo) = temp_repo();
    let broker = open_broker(&tmp, &repo, "ended");
    let (wt, branch) = add_share_worker(&broker, "w1");
    commit_file(&wt, "w1.txt");
    let tip = git(&wt, &["rev-parse", "HEAD"]);
    broker.prune_run_worktrees(); // removes the worktree; branch kept as unmerged
    record(&repo, "ended", "completed");
    git(&repo, &["checkout", "-q", "--detach", tip.trim()]);

    let report = gc_report(&repo);

    let (safe, why) = item(&report, &branch);
    assert!(!safe && why.contains("detached HEAD"), "{why}");
}

#[test]
fn gc_from_linked_worktree_uses_main_checkout_and_keeps_running_and_interrupted_runs() {
    let (tmp, repo) = temp_repo();
    let live = open_broker(&tmp, &repo, "live");
    let (live_wt, _) = add_share_worker(&live, "w1");
    let paused = open_broker(&tmp, &repo, "paused");
    let (paused_wt, paused_branch) = add_share_worker(&paused, "w2");
    // Only the branch is left (this is a throwaway repo).
    git(
        &repo,
        &["worktree", "remove", "--", &paused_wt.to_string_lossy()],
    );
    record(&repo, "live", "running");
    record(&repo, "paused", "interrupted");
    let linked = tmp.path().canonicalize().unwrap().join("linked");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feature",
            &linked.to_string_lossy(),
        ],
    );
    commit_file(&linked, "feature.txt");

    let report = gc_report(&linked);

    assert_eq!(report.root, repo);
    let (safe, why) = item(&report, &live_wt.display().to_string());
    assert!(!safe && why.contains("is running"), "{why}");
    let (safe, why) = item(&report, &paused_branch);
    assert!(
        !safe && why.contains("interrupted and can be resumed"),
        "{why}"
    );
}

#[test]
fn gc_keeps_unrecorded_branches_while_a_run_without_hub_record_exists() {
    let (_tmp, repo) = temp_repo();
    std::fs::create_dir_all(repo.join(".swarm/runs/old-run")).unwrap();
    git(&repo, &["branch", "swarm/w9-0123abcd"]);

    let report = gc_report(&repo);

    let (safe, why) = item(&report, "swarm/w9-0123abcd");
    assert!(!safe && why.contains("old-run"), "{why}");
}

#[test]
fn gc_reports_stale_registration_when_runs_dir_is_gone_and_repo_path_is_a_symlink() {
    let (tmp, repo) = temp_repo();
    let broker = open_broker(&tmp, &repo, "ended");
    let (wt, _) = add_share_worker(&broker, "w1");
    drop(broker);
    record(&repo, "ended", "completed");
    std::fs::remove_dir_all(repo.join(".swarm/runs")).unwrap();
    let link = tmp.path().canonicalize().unwrap().join("repo-link");
    std::os::unix::fs::symlink(&repo, &link).unwrap();

    let report = gc_report(&link);

    let (safe, why) = item(&report, &wt.display().to_string());
    assert!(safe && why.contains("already gone"), "{why}");
}
