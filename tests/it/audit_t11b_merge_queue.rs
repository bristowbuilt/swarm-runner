//! Ticket 11-B: the merge queue merges each approved builder's exact commit into the branch the
//! run started on, and the gate refuses commits on HEAD that no reviewer approved.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "tests assert failures explicitly"
)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use serde_json::{Value, json};
use tempfile::TempDir;

use swarm_runner::adapters::broker::{AddWorkerParams, AddedWorker, MergeReport, SwarmBroker};
use swarm_runner::adapters::git::{
    changed_files_since, merge_branch, merge_would_change, operation_in_progress,
};
use swarm_runner::adapters::mcp::build_mcp_router;
use swarm_runner::core::completion::QaSignOff;
use swarm_runner::core::providers::ModelsConfig;
use swarm_runner::core::ticket::Ticket;
use swarm_runner::core::types::{MemberName, ProofTier, RoleId, Seq, WorkflowMode, WorkspaceMode};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// With a tag of the same name, git shortens branch `main` to `heads/main`.
#[test]
fn a_tag_named_like_the_branch_does_not_stop_the_merge() {
    let r = run(WorkflowMode::QuickFix);
    r.add("b1", RoleId::Builder, None);
    r.add("rev", RoleId::Reviewer, None);
    let sha = r.commit("b1", "fix.txt", "fixed\n");
    git(&r.repo, &["tag", "main"]);
    assert_eq!(
        swarm_runner::adapters::git::current_branch(&r.repo).as_deref(),
        Some("main")
    );
    let (_, report) = r.approve("rev", "b1");
    let (status, detail) = status_of(&report.unwrap(), "b1");
    assert_eq!(status, "merged", "{detail}");
    assert_eq!(r.head(), sha);
}

fn name(raw: &str) -> MemberName {
    MemberName::parse_any(raw).expect("name")
}

struct Run {
    _tmp: TempDir,
    repo: PathBuf,
    broker: Arc<SwarmBroker>,
}

fn run(mode: WorkflowMode) -> Run {
    run_at(mode, false)
}

/// `detached`: the run starts with no branch checked out, at the tip of `main`, one commit past
/// branch `older`.
fn run_at(mode: WorkflowMode, detached: bool) -> Run {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).expect("mkdir");
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("README.md"), "# t11\n").expect("write");
    std::fs::write(repo.join("notes.txt"), "notes\n").expect("write");
    std::fs::create_dir_all(repo.join("docs")).expect("mkdir");
    std::fs::write(repo.join("docs/guide.txt"), "guide\n").expect("write");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    if detached {
        git(&repo, &["branch", "older"]);
        std::fs::write(repo.join("second.txt"), "second\n").expect("write");
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "second"]);
        git(&repo, &["checkout", "-q", "--detach"]);
    }
    let mut models = ModelsConfig::default();
    models.council.enabled = false;
    let (broker, _) = SwarmBroker::open_in_memory_with_models_config(
        repo.clone(),
        tmp.path().join("run"),
        models,
    )
    .unwrap();
    broker.set_workflow_mode(mode).unwrap();
    broker.set_proof_tier(ProofTier::Fast).unwrap();
    Run {
        _tmp: tmp,
        repo,
        broker: Arc::new(broker),
    }
}

/// A run with tickets `t1` and `t2`; `t2` depends on `t1` when `dependent`. Builders b1 and b2,
/// reviewers r1 and r2, one per ticket.
fn two_tickets(dependent: bool) -> Run {
    let r = run(WorkflowMode::Standard);
    let deps = if dependent {
        vec!["t1".to_owned()]
    } else {
        Vec::new()
    };
    r.broker
        .set_tickets(&[
            Ticket::new("t1", "one", WorkflowMode::Standard, Vec::new()),
            Ticket::new("t2", "two", WorkflowMode::Standard, deps),
        ])
        .unwrap();
    r.add("b1", RoleId::Builder, Some("t1"));
    r.add("b2", RoleId::Builder, Some("t2"));
    r.add("r1", RoleId::Reviewer, Some("t1"));
    r.add("r2", RoleId::Reviewer, Some("t2"));
    r
}

impl Run {
    /// Builders get their own worktree; everyone else works in the main checkout.
    fn add(&self, worker: &str, role: RoleId, ticket: Option<&str>) -> AddedWorker {
        let workspace = if role == RoleId::Builder {
            WorkspaceMode::Share
        } else {
            WorkspaceMode::Inherit
        };
        self.add_in(worker, role, ticket, workspace)
    }

    fn add_in(
        &self,
        worker: &str,
        role: RoleId,
        ticket: Option<&str>,
        workspace: WorkspaceMode,
    ) -> AddedWorker {
        self.add_owning(worker, role, ticket, workspace, &[])
    }

    fn add_owning(
        &self,
        worker: &str,
        role: RoleId,
        ticket: Option<&str>,
        workspace: WorkspaceMode,
        owned: &[&str],
    ) -> AddedWorker {
        self.broker
            .add_worker_on_ticket(
                &MemberName::coordinator(),
                AddWorkerParams {
                    name: worker.to_owned(),
                    role,
                    brief: "t11b".to_owned(),
                    model: None,
                    workspace,
                    channels: vec!["main".to_owned()],
                    fork: None,
                    owned_paths: owned.iter().map(|p| (*p).to_owned()).collect(),
                },
                ticket,
            )
            .expect("add worker")
    }

    fn worktree(&self, member: &str) -> PathBuf {
        self.broker.member_workspace_path(&name(member)).unwrap()
    }

    /// Commits `file` in `member`'s worktree and returns the new commit.
    fn commit(&self, member: &str, file: &str, body: &str) -> String {
        let dir = self.worktree(member);
        std::fs::write(dir.join(file), body).unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", file]);
        git(&dir, &["rev-parse", "HEAD"])
    }

    fn head(&self) -> String {
        git(&self.repo, &["rev-parse", "HEAD"])
    }

    fn contains(&self, sha: &str) -> bool {
        Command::new("git")
            .args(["merge-base", "--is-ancestor", sha, "HEAD"])
            .current_dir(&self.repo)
            .status()
            .unwrap()
            .success()
    }

    /// Approves `member` and returns the sign-off with what the merge queue did after it.
    fn approve(&self, verifier: &str, member: &str) -> (QaSignOff, Option<MergeReport>) {
        self.broker
            .record_signoff_and_merge(
                &name(verifier),
                Some(&name(member)),
                false,
                true,
                "reviewed",
                "",
                Vec::new(),
            )
            .expect("approval")
    }

    /// The review a run with several tickets needs last: a verifier on no ticket signs HEAD.
    fn final_review(&self) {
        self.add("qa", RoleId::Qa, None);
        self.broker
            .record_signoff_and_merge(&name("qa"), None, true, true, "all", "", Vec::new())
            .unwrap();
    }

    fn check_root(&self) {
        let coord = MemberName::coordinator();
        self.broker.run_checks(&coord, None, true, None).unwrap();
    }

    fn blocked_by(&self, code: &str) -> Option<String> {
        self.broker
            .evaluate_completion_gate(None)
            .unwrap()
            .blockers
            .into_iter()
            .find(|b| b.code == code)
            .map(|b| b.detail)
    }

    fn queue_posts(&self) -> Vec<String> {
        self.broker
            .read_board(&MemberName::coordinator(), Seq(0), None, 1000)
            .unwrap()
            .into_iter()
            .filter(|p| p.sender.as_str() == "merge-queue")
            .map(|p| p.text)
            .collect()
    }

    fn done(&self) -> Result<(), String> {
        self.broker
            .post_message_with_gate(&MemberName::coordinator(), Some("main"), "[done] ok", None)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

fn status_of(report: &MergeReport, member: &str) -> (String, String) {
    let b = report
        .builders
        .iter()
        .find(|b| b.builder.as_str() == member)
        .expect("builder in the report");
    (b.status.to_owned(), b.detail.clone())
}

const UNREVIEWED: &str = "unreviewed_commits";

#[test]
fn a_quick_fix_goes_from_signoff_to_done_with_no_other_step() {
    let r = run(WorkflowMode::QuickFix);
    r.add("b1", RoleId::Builder, None);
    r.add("rev", RoleId::Reviewer, None);
    let sha = r.commit("b1", "fix.txt", "fixed\n");
    let (_, report) = r.approve("rev", "b1");
    // A fast-forward: the root is now at the approved commit itself.
    assert_eq!(r.head(), sha);
    let (status, _) = status_of(&report.unwrap(), "b1");
    assert_eq!(status, "merged");
    let posts = r.queue_posts();
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert!(
        posts[0].contains("b1") && posts[0].contains("t1"),
        "{posts:?}"
    );
    assert!(posts[0].contains(&sha[..8]), "{posts:?}");
    assert_eq!(
        r.broker.get_tickets().unwrap()[0].merged_sha.as_deref(),
        Some(sha.as_str())
    );
    r.done()
        .expect("the sign-off's full check covers the merged HEAD");
}

#[test]
fn dependent_tickets_merge_in_order_and_only_the_approved_commit() {
    let r = two_tickets(true);
    let s1 = r.commit("b1", "a.txt", "a\n");
    let s2 = r.commit("b2", "b.txt", "b\n");
    let base = r.head();

    // t2 is approved first and waits on t1.
    let (_, report) = r.approve("r2", "b2");
    let (status, detail) = status_of(&report.unwrap(), "b2");
    assert_eq!(status, "waiting", "{detail}");
    assert!(detail.contains("t1"), "{detail}");
    assert_eq!(r.head(), base);

    // When t1 is approved both merge in that one call, t1 first.
    let (_, report) = r.approve("r1", "b1");
    let report = report.unwrap();
    assert_eq!(status_of(&report, "b1").0, "merged");
    assert_eq!(status_of(&report, "b2").0, "merged");
    // b1 fast-forwards first; b2 is then merged on top of it.
    assert_eq!(git(&r.repo, &["rev-parse", "HEAD^2"]), s2);
    assert_eq!(git(&r.repo, &["rev-parse", "HEAD^1"]), s1);
    let tickets = r.broker.get_tickets().unwrap();
    assert_eq!(tickets[0].merged_sha.as_deref(), Some(s1.as_str()));
    assert_eq!(tickets[1].merged_sha, Some(r.head()));

    // The queue's own merge commit does not block the gate.
    r.check_root();
    assert!(r.blocked_by(UNREVIEWED).is_none());
    // Two tickets, approved and merged, are not finished until the whole run is reviewed.
    let err = r.done().expect_err("no final review yet");
    assert!(err.contains("the final review of the whole run"), "{err}");
    r.final_review();
    r.done()
        .expect("both tickets merged and the whole run approved");
}

#[test]
fn a_commit_or_a_rejection_after_the_approval_is_not_merged() {
    // b2 commits after its approval; b3's approval is withdrawn by a rejection.
    let r = two_tickets(true);
    r.broker
        .set_tickets(&{
            let mut t = r.broker.get_tickets().unwrap();
            t[1].builders.push(name("b3"));
            t
        })
        .unwrap();
    r.add("b3", RoleId::Builder, Some("t2"));
    r.commit("b1", "a.txt", "a\n");
    r.commit("b2", "b.txt", "b\n");
    let s3 = r.commit("b3", "c.txt", "c\n");
    r.approve("r2", "b2");
    r.approve("r2", "b3");
    let later = r.commit("b2", "b2.txt", "more\n");
    r.broker
        .record_qa_signoff(&name("r2"), Some(&name("b3")), false, "no", "", Vec::new())
        .unwrap();

    let (_, report) = r.approve("r1", "b1");
    let report = report.unwrap();
    assert_eq!(status_of(&report, "b1").0, "merged");
    assert_eq!(status_of(&report, "b2").0, "not_approved");
    assert_eq!(status_of(&report, "b3").0, "not_approved");
    assert!(!r.contains(&later));
    assert!(!r.contains(&s3));
    assert_eq!(r.broker.get_tickets().unwrap()[1].merged_sha, None);
}

#[test]
fn a_conflict_leaves_the_root_and_the_owners_files_exactly_as_they_were() {
    let r = run(WorkflowMode::QuickFix);
    r.add("b1", RoleId::Builder, None);
    r.add("rev", RoleId::Reviewer, None);
    r.commit("b1", "README.md", "# from the builder\n");
    // The owner changes the same line on the root, and has unrelated work in progress.
    std::fs::write(r.repo.join("README.md"), "# from the owner\n").unwrap();
    git(&r.repo, &["commit", "-qam", "owner"]);
    std::fs::write(r.repo.join("notes.txt"), "owner edits\n").unwrap();
    std::fs::write(r.repo.join("scratch.txt"), "untracked\n").unwrap();
    let before = r.head();
    let status_before = git(&r.repo, &["status", "--porcelain"]);

    let (signed, report) = r.approve("rev", "b1");
    assert!(signed.approved, "the sign-off stands");
    let (status, detail) = status_of(&report.unwrap(), "b1");
    assert_eq!(status, "failed");
    assert!(detail.contains("CONFLICT"), "{detail}");
    assert_eq!(r.head(), before);
    assert_eq!(operation_in_progress(&r.repo).unwrap(), None);
    assert_eq!(git(&r.repo, &["status", "--porcelain"]), status_before);
    assert_eq!(
        std::fs::read_to_string(r.repo.join("notes.txt")).unwrap(),
        "owner edits\n"
    );
    assert_eq!(
        std::fs::read_to_string(r.repo.join("scratch.txt")).unwrap(),
        "untracked\n"
    );
    assert_eq!(
        std::fs::read_to_string(r.repo.join("README.md")).unwrap(),
        "# from the owner\n"
    );

    // One line to the builder, however often the queue runs again.
    r.broker.merge_ready().unwrap();
    r.broker.merge_ready().unwrap();
    let posts = r.queue_posts();
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert!(posts[0].starts_with("@b1"), "{posts:?}");
    assert!(
        posts[0].contains("main") && posts[0].contains("Rebase"),
        "{posts:?}"
    );
}

#[test]
fn the_owners_uncommitted_change_to_a_merged_file_stops_the_merge() {
    let r = run(WorkflowMode::QuickFix);
    r.add("b1", RoleId::Builder, None);
    r.add("rev", RoleId::Reviewer, None);
    r.commit("b1", "README.md", "# from the builder\n");
    std::fs::write(r.repo.join("README.md"), "# owner, not committed\n").unwrap();
    // Even when the owner has told git to stash their changes around a merge.
    git(&r.repo, &["config", "merge.autoStash", "true"]);
    let before = r.head();
    let (_, report) = r.approve("rev", "b1");
    let (status, detail) = status_of(&report.unwrap(), "b1");
    assert_eq!(status, "failed");
    assert!(detail.contains("local changes"), "{detail}");
    assert_eq!(r.head(), before);
    assert_eq!(operation_in_progress(&r.repo).unwrap(), None);
    assert_eq!(git(&r.repo, &["stash", "list"]), "");
    assert_eq!(
        std::fs::read_to_string(r.repo.join("README.md")).unwrap(),
        "# owner, not committed\n"
    );
}

#[test]
fn unrelated_owner_files_do_not_stop_a_merge_and_are_left_alone() {
    let r = run(WorkflowMode::QuickFix);
    r.add("b1", RoleId::Builder, None);
    r.add("rev", RoleId::Reviewer, None);
    let sha = r.commit("b1", "new.txt", "new\n");
    std::fs::write(r.repo.join("notes.txt"), "owner edits\n").unwrap();
    std::fs::write(r.repo.join("scratch.txt"), "untracked\n").unwrap();
    r.approve("rev", "b1");
    assert_eq!(r.head(), sha);
    assert_eq!(
        std::fs::read_to_string(r.repo.join("notes.txt")).unwrap(),
        "owner edits\n"
    );
    assert_eq!(
        std::fs::read_to_string(r.repo.join("scratch.txt")).unwrap(),
        "untracked\n"
    );
}

#[test]
fn an_operation_in_progress_or_another_branch_on_the_root_is_not_touched() {
    let r = run(WorkflowMode::QuickFix);
    r.add("b1", RoleId::Builder, None);
    r.add("rev", RoleId::Reviewer, None);
    let sha = r.commit("b1", "new.txt", "new\n");
    // The owner is in the middle of a conflicted merge of their own.
    git(&r.repo, &["checkout", "-q", "-b", "side"]);
    std::fs::write(r.repo.join("notes.txt"), "side\n").unwrap();
    git(&r.repo, &["commit", "-qam", "side"]);
    git(&r.repo, &["checkout", "-q", "main"]);
    std::fs::write(r.repo.join("notes.txt"), "main\n").unwrap();
    git(&r.repo, &["commit", "-qam", "main"]);
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "merge", "side"])
        .current_dir(&r.repo)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let before = r.head();
    let conflicted = std::fs::read_to_string(r.repo.join("notes.txt")).unwrap();

    let (_, report) = r.approve("rev", "b1");
    let (status, detail) = status_of(&report.unwrap(), "b1");
    assert_eq!(status, "failed");
    assert!(detail.contains("in progress"), "{detail}");
    assert_eq!(r.head(), before);
    assert!(operation_in_progress(&r.repo).unwrap().is_some());
    assert_eq!(
        std::fs::read_to_string(r.repo.join("notes.txt")).unwrap(),
        conflicted
    );
    git(&r.repo, &["merge", "--abort"]);

    // On another branch the queue merges nothing and says so.
    git(&r.repo, &["checkout", "-q", "side"]);
    let report = r.broker.merge_ready().unwrap();
    let stopped = report.stopped.expect("stopped");
    assert!(
        stopped.contains("'side'") && stopped.contains("'main'"),
        "{stopped}"
    );
    assert!(!r.contains(&sha));
    git(&r.repo, &["checkout", "-q", "main"]);
    assert!(r.broker.merge_ready().unwrap().stopped.is_none());
    assert!(r.contains(&sha));
}

#[test]
fn two_approvals_at_the_same_moment_both_merge() {
    let r = two_tickets(false);
    let s1 = r.commit("b1", "a.txt", "a\n");
    let s2 = r.commit("b2", "b.txt", "b\n");
    std::thread::scope(|scope| {
        scope.spawn(|| r.approve("r1", "b1"));
        scope.spawn(|| r.approve("r2", "b2"));
    });
    assert!(r.contains(&s1) && r.contains(&s2));
    assert_eq!(
        r.broker
            .get_verification_ledger()
            .unwrap()
            .sign_offs()
            .count(),
        2
    );
    let tickets = r.broker.get_tickets().unwrap();
    assert!(
        tickets.iter().all(|t| t.merged_sha.is_some()),
        "{tickets:?}"
    );
}

#[test]
fn a_merge_never_overwrites_a_file_the_owner_keeps_out_of_git() {
    let r = run(WorkflowMode::QuickFix);
    r.add("b1", RoleId::Builder, None);
    r.add("rev", RoleId::Reviewer, None);
    // Git replaces an ignored file without asking when a merge brings a file of that name.
    std::fs::create_dir_all(r.repo.join(".git/info")).unwrap();
    std::fs::write(r.repo.join(".git/info/exclude"), "local.env\n").unwrap();
    std::fs::write(r.repo.join("local.env"), "SECRET=owner\n").unwrap();
    let dir = r.worktree("b1");
    std::fs::write(dir.join("local.env"), "DUMMY=builder\n").unwrap();
    git(&dir, &["add", "-f", "local.env"]);
    git(&dir, &["commit", "-q", "-m", "env"]);
    let sha = git(&dir, &["rev-parse", "HEAD"]);
    let before = r.head();

    let (_, report) = r.approve("rev", "b1");
    let (status, detail) = status_of(&report.unwrap(), "b1");
    assert_eq!(status, "failed");
    assert!(detail.contains("local.env"), "{detail}");
    assert_eq!(r.head(), before);
    assert!(!r.contains(&sha));
    assert_eq!(
        std::fs::read_to_string(r.repo.join("local.env")).unwrap(),
        "SECRET=owner\n"
    );
    // Rebasing cannot move the owner's file, so the builder is not sent to rebase.
    let posts = r.queue_posts();
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert!(
        posts[0].contains("Rebasing will not fix this") && !posts[0].contains("Rebase your"),
        "{posts:?}"
    );
    // The coordinator is addressed, on a line of its own, so the post wakes it.
    let told = r
        .broker
        .read_board(&MemberName::coordinator(), Seq(0), None, 1000)
        .unwrap()
        .into_iter()
        .find(|p| p.sender.as_str() == "merge-queue")
        .expect("post");
    let addressed = &told.signals.addressed_members;
    assert!(
        addressed.iter().any(|m| m == "coordinator") && addressed.iter().any(|m| m == "b1"),
        "{addressed:?}"
    );
    // Once the owner has moved the file, the same commit merges with no new sign-off.
    std::fs::rename(r.repo.join("local.env"), r.repo.join("mine.env")).unwrap();
    let report = r.broker.merge_ready().unwrap();
    assert_eq!(status_of(&report, "b1").0, "merged");
    assert!(r.contains(&sha));

    // The same when the owner's file is spelled in other letter case. On a disk that ignores
    // case the two names are one file; on a disk that does not, the merge leaves it alone.
    let r = run(WorkflowMode::QuickFix);
    r.add("b1", RoleId::Builder, None);
    r.add("rev", RoleId::Reviewer, None);
    std::fs::create_dir_all(r.repo.join(".git/info")).unwrap();
    std::fs::write(r.repo.join(".git/info/exclude"), "local.env\nLOCAL.ENV\n").unwrap();
    std::fs::write(r.repo.join("LOCAL.ENV"), "SECRET=owner\n").unwrap();
    let dir = r.worktree("b1");
    std::fs::write(dir.join("local.env"), "DUMMY=builder\n").unwrap();
    git(&dir, &["add", "-f", "local.env"]);
    git(&dir, &["commit", "-q", "-m", "env"]);
    r.approve("rev", "b1");
    assert_eq!(
        std::fs::read_to_string(r.repo.join("LOCAL.ENV")).unwrap(),
        "SECRET=owner\n"
    );
}

#[cfg(unix)]
#[test]
fn a_merge_never_replaces_the_owners_link_to_a_folder() {
    let r = run(WorkflowMode::QuickFix);
    r.add("b1", RoleId::Builder, None);
    r.add("rev", RoleId::Reviewer, None);
    // The owner keeps an ignored link named `cache` to a folder outside the repository.
    let outside = r.repo.parent().unwrap().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("data.txt"), "owner data\n").unwrap();
    std::fs::create_dir_all(r.repo.join(".git/info")).unwrap();
    std::fs::write(r.repo.join(".git/info/exclude"), "cache\n").unwrap();
    std::os::unix::fs::symlink(&outside, r.repo.join("cache")).unwrap();
    let dir = r.worktree("b1");
    std::fs::create_dir_all(dir.join("cache")).unwrap();
    std::fs::write(dir.join("cache/data.txt"), "builder\n").unwrap();
    git(&dir, &["add", "-f", "cache/data.txt"]);
    git(&dir, &["commit", "-q", "-m", "cache folder"]);

    let (_, report) = r.approve("rev", "b1");
    let (status, detail) = status_of(&report.unwrap(), "b1");
    assert_eq!(status, "failed", "{detail}");
    assert!(
        r.repo
            .join("cache")
            .symlink_metadata()
            .unwrap()
            .is_symlink(),
        "the link is still a link"
    );
    assert_eq!(
        std::fs::read_to_string(outside.join("data.txt")).unwrap(),
        "owner data\n"
    );
}

#[test]
fn a_merge_never_replaces_the_owners_file_or_folder_of_files() {
    let exclude = |r: &Run| {
        std::fs::create_dir_all(r.repo.join(".git/info")).unwrap();
        std::fs::write(
            r.repo.join(".git/info/exclude"),
            "cache\ndocs/private.txt\n",
        )
        .unwrap();
    };
    let refused = |r: &Run, sha: &str, names: &str| {
        let before = r.head();
        let (_, report) = r.approve("rev", "b1");
        let (status, detail) = status_of(&report.unwrap(), "b1");
        assert_eq!(status, "failed", "{detail}");
        assert!(detail.contains(names), "{detail}");
        assert_eq!(r.head(), before);
        assert!(!r.contains(sha));
    };

    // The owner's ignored file sits where the merge needs a folder.
    let r = run(WorkflowMode::QuickFix);
    r.add("b1", RoleId::Builder, None);
    r.add("rev", RoleId::Reviewer, None);
    exclude(&r);
    std::fs::write(r.repo.join("cache"), "owner cache\n").unwrap();
    let dir = r.worktree("b1");
    std::fs::create_dir_all(dir.join("cache")).unwrap();
    std::fs::write(dir.join("cache/data.txt"), "builder\n").unwrap();
    git(&dir, &["add", "-f", "cache/data.txt"]);
    git(&dir, &["commit", "-q", "-m", "cache folder"]);
    refused(&r, &git(&dir, &["rev-parse", "HEAD"]), "cache");
    assert_eq!(
        std::fs::read_to_string(r.repo.join("cache")).unwrap(),
        "owner cache\n"
    );

    // The merge turns a folder into a file, and the owner keeps an ignored file in that folder.
    let r = run(WorkflowMode::QuickFix);
    r.add("b1", RoleId::Builder, None);
    r.add("rev", RoleId::Reviewer, None);
    exclude(&r);
    std::fs::write(r.repo.join("docs/private.txt"), "owner notes\n").unwrap();
    let dir = r.worktree("b1");
    git(&dir, &["rm", "-qr", "docs"]);
    std::fs::write(dir.join("docs"), "now a file\n").unwrap();
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "docs file"]);
    // Git names the folder that holds the file, not the file.
    refused(
        &r,
        &git(&dir, &["rev-parse", "HEAD"]),
        "lose untracked files in them: docs",
    );
    assert_eq!(
        std::fs::read_to_string(r.repo.join("docs/private.txt")).unwrap(),
        "owner notes\n"
    );
}

#[test]
fn a_merge_that_replaces_only_files_git_tracks_goes_through() {
    // Each adds a path whose place on disk is already taken, by something git tracks.
    type Change = fn(&Path);
    let cases: [(&str, Change); 3] = [
        ("a rename that changes only letter case", |d| {
            git(d, &["mv", "-f", "README.md", "readme.md"]);
        }),
        ("a file that becomes a folder", |d| {
            git(d, &["rm", "-q", "notes.txt"]);
            std::fs::create_dir(d.join("notes.txt")).unwrap();
            std::fs::write(d.join("notes.txt/child.txt"), "child\n").unwrap();
        }),
        ("a folder that becomes a file", |d| {
            git(d, &["rm", "-qr", "docs"]);
            std::fs::write(d.join("docs"), "now a file\n").unwrap();
        }),
    ];
    for (what, change) in cases {
        let r = run(WorkflowMode::QuickFix);
        r.add("b1", RoleId::Builder, None);
        r.add("rev", RoleId::Reviewer, None);
        let dir = r.worktree("b1");
        change(&dir);
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", what]);
        let sha = git(&dir, &["rev-parse", "HEAD"]);
        let (_, report) = r.approve("rev", "b1");
        let (status, detail) = status_of(&report.unwrap(), "b1");
        assert_eq!(status, "merged", "{what}: {detail}");
        assert!(r.contains(&sha), "{what}");
    }
}

#[test]
fn a_file_another_ticket_stopped_tracking_does_not_block_later_merges() {
    let r = two_tickets(false);
    // Ticket one stops tracking notes.txt and ignores it.
    let d1 = r.worktree("b1");
    git(&d1, &["rm", "-q", "notes.txt"]);
    std::fs::write(d1.join(".gitignore"), "notes.txt\n").unwrap();
    git(&d1, &["add", "-A"]);
    git(&d1, &["commit", "-q", "-m", "stop tracking notes"]);
    r.approve("r1", "b1");
    // The owner keeps a copy of their own, now ignored.
    std::fs::write(r.repo.join("notes.txt"), "the owner's copy\n").unwrap();
    // Ticket two started while notes.txt was tracked and never touched it.
    let s2 = r.commit("b2", "b.txt", "b\n");
    let (_, report) = r.approve("r2", "b2");
    let (status, detail) = status_of(&report.unwrap(), "b2");
    assert_eq!(status, "merged", "{detail}");
    assert!(r.contains(&s2));
    assert_eq!(
        std::fs::read_to_string(r.repo.join("notes.txt")).unwrap(),
        "the owner's copy\n"
    );
}

#[test]
fn a_fenced_builder_that_rebased_after_a_conflict_can_be_signed_off() {
    let r = run(WorkflowMode::Standard);
    r.broker
        .set_tickets(&[
            Ticket::new("t1", "one", WorkflowMode::Standard, Vec::new()),
            Ticket::new("t2", "two", WorkflowMode::Standard, Vec::new()),
        ])
        .unwrap();
    let share = WorkspaceMode::Share;
    r.add_owning(
        "b1",
        RoleId::Builder,
        Some("t1"),
        share,
        &["a.txt", "notes.txt"],
    );
    r.add_owning(
        "b2",
        RoleId::Builder,
        Some("t2"),
        share,
        &["b.txt", "notes.txt"],
    );
    r.add("r1", RoleId::Reviewer, Some("t1"));
    r.add("r2", RoleId::Reviewer, Some("t2"));
    // Both change notes.txt; ticket one lands first, so ticket two conflicts.
    r.commit("b1", "a.txt", "a\n");
    r.commit("b1", "notes.txt", "from b1\n");
    r.commit("b2", "b.txt", "b\n");
    r.commit("b2", "notes.txt", "from b2\n");
    r.approve("r1", "b1");
    let (_, report) = r.approve("r2", "b2");
    assert_eq!(status_of(&report.unwrap(), "b2").0, "failed");
    // b2 does what the queue asks: its work again, on top of the root's HEAD, which holds a.txt.
    let d2 = r.worktree("b2");
    git(&d2, &["reset", "-q", "--hard", &r.head()]);
    r.commit("b2", "b.txt", "b\n");
    let rebased = r.commit("b2", "notes.txt", "from b1 and b2\n");
    let (_, report) = r.approve("r2", "b2");
    let (status, detail) = status_of(&report.unwrap(), "b2");
    assert_eq!(status, "merged", "{detail}");
    assert!(r.contains(&rebased));
}

#[test]
fn a_crafted_history_cannot_undo_another_tickets_merged_files() {
    // A fenced builder joins the two sides of a merge on the root with `-s ours`, keeping one
    // side's files. Its own diff shows only its file, yet merging it would undo the other side.
    for keep_first in [true, false] {
        let r = run(WorkflowMode::Standard);
        let ticket = |id: &str| Ticket::new(id, id, WorkflowMode::Standard, Vec::new());
        r.broker
            .set_tickets(&[ticket("t1"), ticket("t2"), ticket("t3")])
            .unwrap();
        let share = WorkspaceMode::Share;
        r.add_owning("b1", RoleId::Builder, Some("t1"), share, &["a.txt"]);
        r.add_owning("b2", RoleId::Builder, Some("t2"), share, &["b.txt"]);
        r.add_owning("b3", RoleId::Builder, Some("t3"), share, &["c.txt"]);
        for (reviewer, t) in [("r1", "t1"), ("r2", "t2"), ("r3", "t3")] {
            r.add(reviewer, RoleId::Reviewer, Some(t));
        }
        let m1 = r.commit("b1", "a.txt", "a\n");
        let m2 = r.commit("b3", "c.txt", "c\n");
        r.approve("r1", "b1");
        r.approve("r3", "b3");
        assert!(r.contains(&m1) && r.contains(&m2));

        let (kept, dropped) = if keep_first { (&m1, &m2) } else { (&m2, &m1) };
        let d2 = r.worktree("b2");
        git(&d2, &["reset", "-q", "--hard", kept]);
        git(&d2, &["merge", "-q", "-s", "ours", "-m", "ours", dropped]);
        let crafted = r.commit("b2", "b.txt", "b\n");

        // Refused at the sign-off or at the merge: either way it must not land.
        let signed = r.broker.record_signoff_and_merge(
            &name("r2"),
            Some(&name("b2")),
            false,
            true,
            "reviewed",
            "",
            Vec::new(),
        );
        if let Ok((_, report)) = signed {
            let (status, detail) = status_of(&report.unwrap(), "b2");
            assert_eq!(status, "failed", "{detail}");
            assert!(detail.contains("owned paths"), "{detail}");
            let posts = r.queue_posts();
            let told = posts.iter().find(|p| p.starts_with("@b2")).expect("told");
            assert!(
                told.contains("\n@coordinator add those paths") && !told.contains("Rebase"),
                "{told}"
            );
        }
        assert!(!r.contains(&crafted), "keep_first={keep_first}");
        for (file, body) in [("a.txt", "a\n"), ("c.txt", "c\n")] {
            assert_eq!(
                std::fs::read_to_string(r.repo.join(file)).unwrap(),
                body,
                "keep_first={keep_first}"
            );
        }
    }
}

#[test]
fn a_root_on_an_older_branch_does_not_blame_a_builder_for_earlier_commits() {
    // The run starts one commit (second.txt) past branch `older`.
    let r = run_at(WorkflowMode::QuickFix, true);
    r.add_owning(
        "b1",
        RoleId::Builder,
        None,
        WorkspaceMode::Share,
        &["b.txt"],
    );
    r.commit("b1", "b.txt", "b\n");
    git(&r.repo, &["checkout", "-q", "older"]);
    let report = r
        .broker
        .run_checks(&MemberName::coordinator(), None, true, Some(&name("b1")))
        .unwrap();
    assert_eq!(
        report.blast_radius.ownership_violations,
        Vec::<String>::new()
    );
}

#[cfg(unix)]
#[test]
fn the_branch_is_checked_again_before_every_merge() {
    use std::os::unix::fs::PermissionsExt;
    let r = two_tickets(false);
    let s1 = r.commit("b1", "a.txt", "a\n");
    let s2 = r.commit("b2", "b.txt", "b\n");
    // Both are approved while the root is on another branch, so both are queued.
    git(&r.repo, &["checkout", "-q", "-b", "elsewhere"]);
    r.approve("r1", "b1");
    r.approve("r2", "b2");
    git(&r.repo, &["checkout", "-q", "main"]);
    // The owner switches branch straight after the first merge.
    let hook = r.repo.join(".git/hooks/post-merge");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, "#!/bin/sh\ngit checkout -q elsewhere\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    git(&r.repo, &["config", "core.hooksPath", ".git/hooks"]);

    let report = r.broker.merge_ready().unwrap();
    assert!(report.stopped.is_some(), "{report:?}");
    let on = |branch: &str, sha: &str| {
        Command::new("git")
            .args(["merge-base", "--is-ancestor", sha, branch])
            .current_dir(&r.repo)
            .status()
            .unwrap()
            .success()
    };
    assert!(on("main", &s1) && !on("main", &s2));
    assert!(!on("elsewhere", &s1) && !on("elsewhere", &s2));
    // The first commit did land on main; nobody is told it did not.
    let posts = r.queue_posts();
    assert!(
        posts.iter().all(|p| !p.contains("did not merge")),
        "{posts:?}"
    );
    // The report and the ticket say so too, though the root's HEAD is elsewhere by now.
    let (status, detail) = status_of(&report, "b1");
    assert_eq!(status, "merged", "{detail}");
    assert!(detail.contains("already merged"), "{detail}");
    assert_eq!(status_of(&report, "b2").0, "failed");
    let tickets = r.broker.get_tickets().unwrap();
    let merged = |id: &str| {
        tickets
            .iter()
            .find(|t| t.id == id)
            .unwrap()
            .merged_sha
            .clone()
    };
    assert_eq!(merged("t1"), Some(s1));
    assert_eq!(merged("t2"), None);
    assert_eq!(r.broker.merge_status().unwrap().builders, report.builders);
}

/// The queue records the commit it merged, not one the owner's hook has put on top since: the
/// gate takes the recorded commits as reviewed, and the Mechanic's Undo reverts the recorded one.
#[cfg(unix)]
#[test]
fn a_commit_the_owners_hook_adds_is_not_taken_for_the_merge() {
    use std::os::unix::fs::PermissionsExt;
    let r = two_tickets(false);
    let s1 = r.commit("b1", "a.txt", "a\n");
    let s2 = r.commit("b2", "b.txt", "b\n");
    let hook = r.repo.join(".git/hooks/post-merge");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    let script =
        "#!/bin/sh\ngit -c user.name=o -c user.email=o@o commit -q --allow-empty -m hook\n";
    std::fs::write(&hook, script).unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    git(&r.repo, &["config", "core.hooksPath", ".git/hooks"]);

    // A fast-forward to b1's commit, then a merge commit for b2; the hook commits after each.
    r.approve("r1", "b1");
    r.approve("r2", "b2");
    assert_eq!(git(&r.repo, &["log", "-1", "--format=%s"]), "hook");
    let merge = git(&r.repo, &["rev-parse", "HEAD^"]);
    assert_eq!(git(&r.repo, &["rev-parse", "HEAD^^2"]), s2);
    let ledger = r.broker.get_verification_ledger().unwrap();
    assert_eq!(ledger.queue_merges, vec![merge.clone()]);
    let tickets = r.broker.get_tickets().unwrap();
    let merged = |id: &str| {
        tickets
            .iter()
            .find(|t| t.id == id)
            .unwrap()
            .merged_sha
            .clone()
    };
    assert_eq!(merged("t1"), Some(s1));
    assert_eq!(merged("t2"), Some(merge));
}

/// Git prints a clash between two submodule entries on one stream and its hints on the other; the
/// builder is still told it is a clash that a rebase fixes.
#[test]
fn a_clash_git_reports_beside_other_output_still_gets_the_rebase_advice() {
    let r = two_tickets(false);
    let entry = |member: &str, sha: &str| {
        let dir = r.worktree(member);
        std::fs::create_dir(dir.join("sub")).unwrap();
        let entry = format!("160000,{sha},sub");
        git(&dir, &["update-index", "--add", "--cacheinfo", &entry]);
        git(&dir, &["commit", "-q", "-m", "a submodule entry"]);
        assert_eq!(
            git(&dir, &["status", "--porcelain"]),
            "",
            "a clean worktree"
        );
    };
    entry("b1", &"1".repeat(40));
    entry("b2", &"2".repeat(40));
    r.approve("r1", "b1");
    let before = r.head();
    let (_, report) = r.approve("r2", "b2");
    let (status, detail) = status_of(&report.unwrap(), "b2");
    assert_eq!(status, "failed", "{detail}");
    assert!(detail.contains("CONFLICT (submodule)"), "{detail}");
    assert_eq!(r.head(), before);
    let posts = r.queue_posts();
    let told = posts.iter().find(|p| p.starts_with("@b2")).expect("told");
    assert!(told.contains("Rebase your branch"), "{told}");
}

/// `-c branch.<name>.mergeoptions=` is cut at the first `=`: on such a branch the owner's options
/// stayed in force, and `ours` reported the work merged while leaving all of it out.
#[test]
fn a_branch_with_an_equals_sign_in_its_name_still_merges() {
    for branch in ["feat/a=b", "a=b"] {
        for setting in ["", "--strategy=ours --no-edit", "--autostash"] {
            let why = format!("{branch} with '{setting}'");
            let tmp = TempDir::new().unwrap();
            let repo = tmp.path();
            git(repo, &["init", "-q", "-b", branch]);
            std::fs::write(repo.join("a.txt"), "a\n").unwrap();
            git(repo, &["add", "."]);
            git(repo, &["commit", "-q", "-m", "init"]);
            git(repo, &["checkout", "-q", "-b", "work"]);
            std::fs::write(repo.join("b.txt"), "b\n").unwrap();
            git(repo, &["add", "."]);
            git(repo, &["commit", "-q", "-m", "work"]);
            let tip = git(repo, &["rev-parse", "HEAD"]);
            git(repo, &["checkout", "-q", branch]);
            if !setting.is_empty() {
                let key = format!("branch.{branch}.mergeoptions");
                git(repo, &["config", &key, setting]);
            }
            // The owner's unsaved edit is left exactly where it is, never stashed and put back.
            std::fs::write(repo.join("a.txt"), "the owner's edit\n").unwrap();
            assert_eq!(merge_branch(repo, "work", "merge").unwrap(), tip, "{why}");
            assert!(repo.join("b.txt").is_file(), "{why}");
            assert_eq!(operation_in_progress(repo).unwrap(), None, "{why}");
            assert_eq!(git(repo, &["stash", "list"]), "", "{why}");
            assert_eq!(
                std::fs::read_to_string(repo.join("a.txt")).unwrap(),
                "the owner's edit\n",
                "{why}"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn a_merge_that_did_not_land_is_reported_failed_and_the_queue_returns() {
    use std::os::unix::fs::PermissionsExt;
    let r = run(WorkflowMode::QuickFix);
    r.add("b1", RoleId::Builder, None);
    r.add("rev", RoleId::Reviewer, None);
    let sha = r.commit("b1", "fix.txt", "fixed\n");
    // The owner's hook puts the branch back where it was after every merge.
    let hook = r.repo.join(".git/hooks/post-merge");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, "#!/bin/sh\ngit reset -q --hard ORIG_HEAD\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    git(&r.repo, &["config", "core.hooksPath", ".git/hooks"]);

    let (_, report) = r.approve("rev", "b1");
    let (status, detail) = status_of(&report.unwrap(), "b1");
    assert_eq!(status, "failed", "{detail}");
    assert!(
        detail.contains("not in this checkout's history"),
        "{detail}"
    );
    assert!(!r.contains(&sha));
}

#[test]
fn the_owners_merge_settings_cannot_leave_a_merge_half_done() {
    for setting in ["--no-commit", "--squash", "-s ours"] {
        let r = two_tickets(false);
        let s1 = r.commit("b1", "a.txt", "a\n");
        let s2 = r.commit("b2", "b.txt", "b\n");
        git(&r.repo, &["config", "branch.main.mergeoptions", setting]);
        r.approve("r1", "b1");
        // A true merge: main has moved past the commit b2 started from.
        r.approve("r2", "b2");
        assert!(r.contains(&s1) && r.contains(&s2), "{setting}");
        assert!(
            r.repo.join("a.txt").is_file() && r.repo.join("b.txt").is_file(),
            "{setting}: both builders' files are in the root"
        );
        assert_eq!(operation_in_progress(&r.repo).unwrap(), None, "{setting}");
        assert_eq!(git(&r.repo, &["status", "--porcelain"]), "", "{setting}");
    }
}

/// A fenced builder `b1` that owns only `b.txt`, and its reviewer, on one ticket.
fn fenced() -> Run {
    let r = run(WorkflowMode::Standard);
    r.broker
        .set_tickets(&[Ticket::new("t1", "t1", WorkflowMode::Standard, Vec::new())])
        .unwrap();
    r.add_owning(
        "b1",
        RoleId::Builder,
        Some("t1"),
        WorkspaceMode::Share,
        &["b.txt"],
    );
    r.add("rev", RoleId::Reviewer, Some("t1"));
    r
}

/// Asks for b1's approval; whether it is refused at the sign-off or at the merge, the commit
/// must not be in the root.
fn must_not_land(r: &Run, why: &str) {
    let sha = git(&r.worktree("b1"), &["rev-parse", "HEAD"]);
    let _ = r.broker.record_signoff_and_merge(
        &name("rev"),
        Some(&name("b1")),
        false,
        true,
        "reviewed",
        "",
        Vec::new(),
    );
    assert!(!r.contains(&sha), "{why}");
}

#[test]
fn a_file_name_of_spaces_or_with_a_space_at_either_end_does_not_pass_the_fence() {
    for odd in [" ", "b.txt ", " b.txt"] {
        let r = fenced();
        r.commit("b1", "b.txt", "b\n");
        let dir = r.worktree("b1");
        std::fs::write(dir.join(odd), "outside\n").unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", "an odd name"]);
        must_not_land(&r, &format!("{odd:?}"));
        assert!(!r.repo.join(odd).exists(), "{odd:?}");
    }
}

#[test]
fn a_submodule_entry_outside_the_fence_is_seen_whatever_the_owners_diff_settings() {
    let r = fenced();
    git(&r.repo, &["config", "diff.ignoreSubmodules", "all"]);
    let dir = r.worktree("b1");
    let base = git(&dir, &["rev-parse", "HEAD"]);
    std::fs::write(dir.join("b.txt"), "b\n").unwrap();
    git(&dir, &["add", "b.txt"]);
    // The entry has its folder, as a real submodule does, so the worktree is clean and only
    // the fence stands between this commit and the root.
    std::fs::create_dir(dir.join("vendored")).unwrap();
    let entry = format!("160000,{base},vendored");
    git(&dir, &["update-index", "--add", "--cacheinfo", &entry]);
    git(&dir, &["commit", "-q", "-m", "b and a submodule entry"]);
    assert_eq!(
        git(&dir, &["status", "--porcelain"]),
        "",
        "a clean worktree"
    );
    let tip = git(&dir, &["rev-parse", "HEAD"]);
    let seen = |files: Vec<String>| files.iter().any(|f| f == "vendored");
    assert!(
        seen(changed_files_since(&dir, &base).unwrap()),
        "at sign-off"
    );
    assert!(seen(merge_would_change(&r.repo, &tip).unwrap()), "at merge");
    must_not_land(&r, "submodule entry");
}

#[test]
fn the_owners_diff_settings_do_not_blind_the_fence() {
    // The repository's diff setting names a file only the builder's worktree has, which makes
    // a plain `git diff` fail in the root. The fence still reads what the merge would change,
    // and a crafted history that deletes another ticket's file does not get through.
    let r = run(WorkflowMode::Standard);
    let ticket = |id: &str| Ticket::new(id, id, WorkflowMode::Standard, Vec::new());
    r.broker
        .set_tickets(&[ticket("t1"), ticket("t2"), ticket("t3")])
        .unwrap();
    let share = WorkspaceMode::Share;
    r.add_owning("b1", RoleId::Builder, Some("t1"), share, &["a.txt"]);
    r.add_owning("b2", RoleId::Builder, Some("t2"), share, &["b.txt"]);
    r.add_owning("b3", RoleId::Builder, Some("t3"), share, &["c.txt"]);
    for (reviewer, t) in [("r1", "t1"), ("r2", "t2"), ("r3", "t3")] {
        r.add(reviewer, RoleId::Reviewer, Some(t));
    }
    let m1 = r.commit("b1", "a.txt", "a\n");
    let m2 = r.commit("b3", "c.txt", "c\n");
    r.approve("r1", "b1");
    r.approve("r3", "b3");
    git(&r.repo, &["config", "diff.orderFile", "b.txt"]);
    git(&r.repo, &["config", "merge.stat", "false"]);

    let d2 = r.worktree("b2");
    git(&d2, &["reset", "-q", "--hard", &m1]);
    git(&d2, &["merge", "-q", "-s", "ours", "-m", "ours", &m2]);
    let crafted = r.commit("b2", "b.txt", "b\n");
    let would = merge_would_change(&r.repo, &crafted).expect("the fence reads");
    assert!(would.iter().any(|f| f == "c.txt"), "{would:?}");
    let _ = r.broker.record_signoff_and_merge(
        &name("r2"),
        Some(&name("b2")),
        false,
        true,
        "reviewed",
        "",
        Vec::new(),
    );
    assert!(!r.contains(&crafted));
    assert!(r.repo.join("c.txt").is_file(), "the other ticket's file");
}

#[cfg(unix)]
#[test]
fn the_owners_hook_still_runs_when_their_diff_setting_cannot_be_read() {
    use std::os::unix::fs::PermissionsExt;
    let r = run(WorkflowMode::QuickFix);
    r.add("b1", RoleId::Builder, None);
    r.add("rev", RoleId::Reviewer, None);
    // The diff setting names a file only the builder's worktree has. After a merge git prints
    // a summary of the changed files; asked for it in the root, git stops there, before the
    // owner's hook.
    std::fs::create_dir_all(r.repo.join(".git/info")).unwrap();
    std::fs::write(r.repo.join(".git/info/exclude"), "order\n").unwrap();
    std::fs::write(r.worktree("b1").join("order"), "fix.txt\n").unwrap();
    git(&r.repo, &["config", "diff.orderFile", "order"]);
    let hook = r.repo.join(".git/hooks/post-merge");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, "#!/bin/sh\n: > .git/hook-ran\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    git(&r.repo, &["config", "core.hooksPath", ".git/hooks"]);

    let sha = r.commit("b1", "fix.txt", "fixed\n");
    r.approve("rev", "b1");
    assert!(r.contains(&sha));
    assert!(r.repo.join(".git/hook-ran").is_file(), "the owner's hook");
}

#[test]
fn advice_goes_by_gits_words_and_not_by_a_file_name() {
    // The owner's ignored file is named like the words that mean "rebase".
    let r = run(WorkflowMode::QuickFix);
    r.add("b1", RoleId::Builder, None);
    r.add("rev", RoleId::Reviewer, None);
    std::fs::create_dir_all(r.repo.join(".git/info")).unwrap();
    std::fs::write(r.repo.join(".git/info/exclude"), "fast-forward.txt\n").unwrap();
    std::fs::write(r.repo.join("fast-forward.txt"), "owner\n").unwrap();
    let dir = r.worktree("b1");
    std::fs::write(dir.join("fast-forward.txt"), "builder\n").unwrap();
    git(&dir, &["add", "-f", "fast-forward.txt"]);
    git(&dir, &["commit", "-q", "-m", "a file"]);
    r.approve("rev", "b1");
    let posts = r.queue_posts();
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert!(
        posts[0].contains("Rebasing will not fix this") && !posts[0].contains("Rebase your"),
        "{posts:?}"
    );
}

#[test]
fn a_merge_that_needs_a_merge_commit_does_not_replace_the_owners_ignored_file_either() {
    let r = two_tickets(false);
    r.commit("b1", "a.txt", "a\n");
    std::fs::create_dir_all(r.repo.join(".git/info")).unwrap();
    std::fs::write(r.repo.join(".git/info/exclude"), "local.env\n").unwrap();
    std::fs::write(r.repo.join("local.env"), "SECRET=owner\n").unwrap();
    let dir = r.worktree("b2");
    std::fs::write(dir.join("local.env"), "DUMMY=builder\n").unwrap();
    git(&dir, &["add", "-f", "local.env"]);
    git(&dir, &["commit", "-q", "-m", "env"]);
    let s2 = git(&dir, &["rev-parse", "HEAD"]);
    r.approve("r1", "b1");
    let before = r.head();
    let (_, report) = r.approve("r2", "b2");
    assert_eq!(status_of(&report.unwrap(), "b2").0, "failed");
    assert_eq!(r.head(), before);
    assert!(!r.contains(&s2));
    assert_eq!(
        std::fs::read_to_string(r.repo.join("local.env")).unwrap(),
        "SECRET=owner\n"
    );
    assert_eq!(operation_in_progress(&r.repo).unwrap(), None);
}

#[test]
fn the_owners_fast_forward_setting_is_kept() {
    // Always a merge commit: even a commit that could fast-forward lands under one. Git reads
    // the setting in any letter case, and an empty value as false.
    for never in ["false", "False", ""] {
        let r = two_tickets(false);
        let s1 = r.commit("b1", "a.txt", "a\n");
        git(&r.repo, &["config", "merge.ff", never]);
        let base = r.head();
        r.approve("r1", "b1");
        assert_eq!(git(&r.repo, &["rev-parse", "HEAD^1"]), base, "{never:?}");
        assert_eq!(git(&r.repo, &["rev-parse", "HEAD^2"]), s1, "{never:?}");
        assert_eq!(git(&r.repo, &["status", "--porcelain"]), "", "{never:?}");
    }

    // A setting written with no value at all is git's way of saying true: a plain fast-forward.
    let r = two_tickets(false);
    let s1 = r.commit("b1", "a.txt", "a\n");
    let config = r.repo.join(".git/config");
    let mut text = std::fs::read_to_string(&config).unwrap();
    text.push_str("[merge]\n\tff\n");
    std::fs::write(&config, text).unwrap();
    r.approve("r1", "b1");
    assert_eq!(r.head(), s1);

    // Fast-forward only: a commit that needs a merge commit is refused and nothing moves.
    let r = two_tickets(false);
    let s1 = r.commit("b1", "a.txt", "a\n");
    let s2 = r.commit("b2", "b.txt", "b\n");
    git(&r.repo, &["config", "merge.ff", "only"]);
    r.approve("r1", "b1");
    assert_eq!(r.head(), s1);
    let (_, report) = r.approve("r2", "b2");
    let (status, detail) = status_of(&report.unwrap(), "b2");
    assert_eq!(status, "failed", "{detail}");
    assert!(detail.contains("fast-forward"), "{detail}");
    assert_eq!(r.head(), s1);
    assert!(!r.contains(&s2));
    let posts = r.queue_posts();
    let told = posts.iter().find(|p| p.starts_with("@b2")).expect("told");
    assert!(told.contains("Rebase your branch"), "{told}");
}

#[test]
fn a_run_started_with_no_branch_merges_only_into_history_that_holds_its_start() {
    let r = run_at(WorkflowMode::QuickFix, true);
    r.add("b1", RoleId::Builder, None);
    r.add("rev", RoleId::Reviewer, None);
    let sha = r.commit("b1", "new.txt", "new\n");
    // The owner checks out a branch that is behind the commit the run started from.
    git(&r.repo, &["checkout", "-q", "older"]);
    let older = r.head();
    let (_, report) = r.approve("rev", "b1");
    let stopped = report.unwrap().stopped.expect("stopped");
    assert!(stopped.contains("does not contain"), "{stopped}");
    assert_eq!(r.head(), older);
    // On a branch that holds the run's start, the queue takes that branch.
    git(&r.repo, &["checkout", "-q", "main"]);
    assert_eq!(r.broker.merge_ready().unwrap().stopped, None);
    assert!(r.contains(&sha));
    git(&r.repo, &["checkout", "-q", "-b", "later"]);
    let stopped = r.broker.merge_ready().unwrap().stopped.expect("stopped");
    assert!(stopped.contains("'main'"), "{stopped}");
}

#[test]
fn a_dependent_ticket_waits_until_the_other_tickets_work_is_approved_and_merged() {
    let r = two_tickets(true);
    let s2 = r.commit("b2", "b.txt", "b\n");
    // b1 has committed nothing, so its tip is in HEAD already; that lands nothing.
    let (_, report) = r.approve("r2", "b2");
    assert_eq!(status_of(&report.unwrap(), "b2").0, "waiting");
    // Killing b1 with nothing merged does not finish its ticket either.
    r.broker
        .kill_worker(&MemberName::coordinator(), "b1")
        .unwrap();
    let report = r.broker.merge_ready().unwrap();
    assert_eq!(status_of(&report, "b2").0, "waiting");
    assert!(!r.contains(&s2));
    let tickets = r.broker.get_tickets().unwrap();
    assert!(
        tickets.iter().all(|t| t.merged_sha.is_none()),
        "{tickets:?}"
    );
    // A replacement builder lands ticket one; ticket two follows at once.
    r.add("b1b", RoleId::Builder, Some("t1"));
    let s1 = r.commit("b1b", "a.txt", "a\n");
    r.approve("r1", "b1b");
    assert!(r.contains(&s1) && r.contains(&s2));
    // A later commit on ticket one does not hold up anything that depends on it.
    r.commit("b1b", "a2.txt", "more\n");
    let s2b = r.commit("b2", "b2.txt", "more\n");
    r.approve("r2", "b2");
    assert!(r.contains(&s2b));
}

#[test]
fn a_whole_run_approval_leaves_head_where_it_was_approved() {
    let r = two_tickets(false);
    r.add("qa", RoleId::Qa, None);
    let s1 = r.commit("b1", "a.txt", "a\n");
    // b1 is approved while the root is on another branch, so it stays queued.
    git(&r.repo, &["checkout", "-q", "-b", "elsewhere"]);
    r.approve("r1", "b1");
    git(&r.repo, &["checkout", "-q", "main"]);
    let before = r.head();
    let (whole, report) = r
        .broker
        .record_signoff_and_merge(&name("qa"), None, true, true, "all", "", Vec::new())
        .unwrap();
    assert_eq!(report, None);
    assert_eq!(whole.commit_sha, Some(before.clone()));
    assert_eq!(r.head(), before);
    assert!(!r.contains(&s1));
}

#[test]
fn a_whole_run_rejection_is_cleared_by_a_later_whole_run_approval() {
    let r = run(WorkflowMode::QuickFix);
    r.add("b1", RoleId::Builder, None);
    r.add("rev", RoleId::Reviewer, None);
    r.add("qa", RoleId::Qa, None);
    r.commit("b1", "fix.txt", "fixed\n");
    r.approve("rev", "b1");
    r.check_root();
    let whole = |approved: bool| {
        r.broker
            .record_signoff_and_merge(&name("qa"), None, true, approved, "all", "", Vec::new())
            .unwrap();
    };
    whole(false);
    assert!(r.done().is_err(), "a rejected run does not finish");
    // With one builder an untagged sign-off signs that builder, so it cannot lift the rejection.
    r.approve("rev", "b1");
    assert!(r.done().is_err());
    whole(true);
    r.done().expect("approved at HEAD");
}

#[test]
fn a_killed_builder_is_never_merged() {
    let r = two_tickets(true);
    r.commit("b1", "a.txt", "a\n");
    let s2 = r.commit("b2", "b.txt", "b\n");
    r.approve("r2", "b2");
    r.broker
        .kill_worker(&MemberName::coordinator(), "b2")
        .unwrap();
    let (_, report) = r.approve("r1", "b1");
    let report = report.unwrap();
    assert!(!r.contains(&s2));
    assert!(report.builders.iter().all(|b| b.builder.as_str() != "b2"));
}

#[test]
fn a_builder_in_the_repository_root_has_nothing_to_merge() {
    let r = run(WorkflowMode::QuickFix);
    r.broker.set_inherit_workspace_consent(true).unwrap();
    r.add_in("b1", RoleId::Builder, None, WorkspaceMode::Inherit);
    r.add("rev", RoleId::Reviewer, None);
    std::fs::write(r.repo.join("fix.txt"), "fixed\n").unwrap();
    git(&r.repo, &["add", "."]);
    git(&r.repo, &["commit", "-qm", "fix"]);
    let (_, report) = r.approve("rev", "b1");
    assert_eq!(report.unwrap().builders, Vec::new());
    assert_eq!(r.queue_posts(), Vec::<String>::new());
    // Approved at HEAD, so the commit on the root is reviewed.
    r.check_root();
    r.done().expect("approved at HEAD");
}

#[test]
fn outside_git_the_queue_does_nothing_and_signoffs_work() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("plain");
    std::fs::create_dir_all(&dir).unwrap();
    let (broker, _) = SwarmBroker::open_in_memory_with_models_config(
        dir,
        tmp.path().join("run"),
        ModelsConfig::default(),
    )
    .unwrap();
    broker.set_proof_tier(ProofTier::Fast).unwrap();
    let r = Run {
        _tmp: tmp,
        repo: PathBuf::new(),
        broker: Arc::new(broker),
    };
    r.add("b1", RoleId::Builder, None);
    r.add("rev", RoleId::Reviewer, None);
    let (signed, report) = r.approve("rev", "b1");
    assert!(signed.approved && signed.commit_sha.is_none());
    assert_eq!(report.unwrap(), MergeReport::default());
    assert_eq!(r.queue_posts(), Vec::<String>::new());
}

#[test]
fn the_gate_refuses_commits_no_reviewer_approved() {
    // A commit made by hand on the root blocks; a whole-run approval at HEAD clears it.
    let r = run(WorkflowMode::QuickFix);
    r.add("b1", RoleId::Builder, None);
    r.add("rev", RoleId::Reviewer, None);
    r.commit("b1", "fix.txt", "fixed\n");
    r.approve("rev", "b1");
    std::fs::write(r.repo.join("hand.txt"), "by hand\n").unwrap();
    git(&r.repo, &["add", "."]);
    git(&r.repo, &["commit", "-qm", "by hand"]);
    let hand = r.head();
    r.check_root();
    let detail = r.blocked_by(UNREVIEWED).expect("hand commit blocks");
    assert!(detail.contains(&hand[..8]), "{detail}");
    assert!(detail.contains("whole_run"), "{detail}");
    // With one builder, an untagged sign-off signs that builder, not the run.
    r.add("qa", RoleId::Qa, None);
    r.broker
        .record_qa_signoff(&name("qa"), None, true, "ok", "", Vec::new())
        .unwrap();
    assert!(r.blocked_by(UNREVIEWED).is_some());
    let (whole, _) = r
        .broker
        .record_signoff_and_merge(&name("qa"), None, true, true, "all", "", Vec::new())
        .unwrap();
    assert_eq!(whole.builder, None);
    assert_eq!(whole.commit_sha, Some(hand));
    assert!(r.blocked_by(UNREVIEWED).is_none());
    r.done().expect("whole run approved at HEAD");
}

#[test]
fn many_queue_runs_at_once_merge_each_builder_once() {
    let r = two_tickets(false);
    let s1 = r.commit("b1", "a.txt", "a\n");
    let s2 = r.commit("b2", "b.txt", "b\n");
    // Both are approved while the root is on another branch, so neither merges yet.
    git(&r.repo, &["checkout", "-q", "-b", "elsewhere"]);
    r.approve("r1", "b1");
    r.approve("r2", "b2");
    git(&r.repo, &["checkout", "-q", "main"]);
    let together = std::sync::Barrier::new(8);
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                together.wait();
                r.broker.merge_ready().unwrap()
            });
        }
    });
    assert!(r.contains(&s1) && r.contains(&s2));
    let posts = r.queue_posts();
    assert_eq!(posts.len(), 2, "one merge line per builder: {posts:?}");
    assert!(
        posts
            .iter()
            .all(|p| p.starts_with("@coordinator Merge queue: merged")),
        "{posts:?}"
    );
}

#[test]
fn an_approved_commit_that_no_longer_exists_does_not_break_the_gate() {
    let r = two_tickets(true);
    r.commit("b1", "a.txt", "a\n");
    let gone = r.commit("b2", "b.txt", "b\n");
    r.approve("r2", "b2");
    // b2 throws its approved commit away, and git forgets it.
    let wt = r.worktree("b2");
    git(&wt, &["reset", "-q", "--hard", "HEAD~1"]);
    git(&r.repo, &["reflog", "expire", "--expire=now", "--all"]);
    git(&r.repo, &["gc", "-q", "--prune=now"]);
    assert_ne!(
        Command::new("git")
            .args(["cat-file", "-e", &format!("{gone}^{{commit}}")])
            .current_dir(&r.repo)
            .status()
            .unwrap()
            .code(),
        Some(0)
    );
    r.commit("b2", "c.txt", "c\n");
    r.approve("r2", "b2");
    // b1 fast-forwards and b2 merges on top: HEAD is the queue's own merge commit.
    r.approve("r1", "b1");
    assert_eq!(
        git(&r.repo, &["rev-list", "--count", "--merges", "-1", "HEAD"]),
        "1"
    );
    r.check_root();
    // Nothing blocks but the final review two tickets need.
    let gate = r.broker.evaluate_completion_gate(None).unwrap();
    let codes: Vec<&str> = gate.blockers.iter().map(|b| b.code.as_str()).collect();
    assert_eq!(codes, ["independent_signoff_required"], "{gate:?}");
    r.final_review();
    let gate = r.broker.evaluate_completion_gate(None).unwrap();
    assert!(gate.passed, "{gate:?}");
}

async fn rpc(client: &reqwest::Client, url: &str, token: &str, tool: &str, args: Value) -> Value {
    client
        .post(url)
        .bearer_auth(token)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": tool, "arguments": args },
        }))
        .send()
        .await
        .expect("request")
        .json::<Value>()
        .await
        .expect("json")
}

async fn serve(broker: &Arc<SwarmBroker>) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = build_mcp_router(Arc::clone(broker));
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}/mcp"), server)
}

fn token_of(r: &Run, member: &str) -> String {
    r.broker
        .list_members_with_tokens()
        .unwrap()
        .into_iter()
        .find(|(m, _)| m.name.as_str() == member)
        .map(|(_, t)| t)
        .expect("member token")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_coordinator_runs_the_queue_and_a_ticket_reviewer_cannot_sign_the_run() {
    let r = two_tickets(false);
    r.add("scout-1", RoleId::Scout, None);
    r.add("helper-1", RoleId::Helper, None);
    let s1 = r.commit("b1", "a.txt", "a\n");
    r.commit("b2", "b.txt", "b\n");
    let (url, server) = serve(&r.broker).await;
    let client = reqwest::Client::new();
    let is_error = |resp: &Value| resp["result"]["isError"] == true;
    let merge = json!({ "action": "merge" });

    for worker in ["b1", "r1", "helper-1", "scout-1"] {
        let resp = rpc(&client, &url, &token_of(&r, worker), "swarm", merge.clone()).await;
        assert!(is_error(&resp), "{worker}: {resp}");
        assert!(resp.to_string().contains("coordinator"), "{resp}");
    }
    let whole =
        json!({ "action": "record_signoff", "approved": true, "summary": "ok", "whole_run": true });
    let resp = rpc(&client, &url, &token_of(&r, "r1"), "pdd", whole).await;
    assert!(is_error(&resp), "{resp}");
    assert_eq!(
        r.broker
            .get_verification_ledger()
            .unwrap()
            .sign_offs()
            .count(),
        0,
        "refused"
    );

    // The reviewer's result says what happened to the builder it signed.
    let sign =
        json!({ "action": "record_signoff", "approved": true, "summary": "ok", "member": "b1" });
    let resp = rpc(&client, &url, &token_of(&r, "r1"), "pdd", sign).await;
    assert!(!is_error(&resp), "{resp}");
    let merged = &resp["result"]["structuredContent"]["merge"];
    assert_eq!(merged["status"], "merged", "{resp}");
    assert!(
        merged["detail"].as_str().unwrap().contains(&s1[..8]),
        "{resp}"
    );

    let coord = token_of(&r, "coordinator");
    let resp = rpc(&client, &url, &coord, "swarm", merge).await;
    assert!(!is_error(&resp), "{resp}");
    let builders = resp["result"]["structuredContent"]["builders"].to_string();
    assert!(
        builders.contains("\"merged\"") && builders.contains("not_approved"),
        "{builders}"
    );
    server.abort();
}
