//! Ticket 12: the Hub's run view shows progress per ticket, worked out from what the run's store
//! and git hold, and reading it changes nothing.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::panic,
    reason = "tests assert failures explicitly"
)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use chrono::{Duration, Utc};
use tempfile::TempDir;

use swarm_runner::adapters::broker::{
    AddWorkerParams, RunProgress, RunState, Stage, SwarmBroker, TicketProgress, TicketStatus,
};
use swarm_runner::core::escalation::{EscalationCategory, EscalationStatus, SwarmEscalation};
use swarm_runner::core::ticket::Ticket;
use swarm_runner::core::types::{
    MemberName, MemberState, ProofTier, RoleId, Seq, WorkflowMode, WorkspaceMode,
};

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

fn name(raw: &str) -> MemberName {
    MemberName::parse_any(raw).expect("name")
}

struct Run {
    _tmp: TempDir,
    repo: PathBuf,
    broker: Arc<SwarmBroker>,
}

fn run_in(is_git: bool) -> Run {
    run_started(is_git, false)
}

/// `detached`: the project folder is not on a branch when the run starts, so none is recorded.
fn run_started(is_git: bool, detached: bool) -> Run {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).expect("mkdir");
    std::fs::write(repo.join("README.md"), "# t12\n").expect("write");
    if is_git {
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "init"]);
    }
    if detached {
        git(&repo, &["switch", "-q", "--detach"]);
    }
    let (broker, _) = SwarmBroker::open_in_memory_with_models_config(
        repo.clone(),
        tmp.path().join("run"),
        swarm_runner::adapters::config::ModelsConfig::default(),
    )
    .unwrap();
    broker.set_workflow_mode(WorkflowMode::QuickFix).unwrap();
    broker.set_proof_tier(ProofTier::Fast).unwrap();
    Run {
        _tmp: tmp,
        repo,
        broker: Arc::new(broker),
    }
}

/// A run with tickets `t1..=tn`, each with the given dependencies.
fn tickets(deps: &[&[&str]]) -> Run {
    let r = run_in(true);
    r.broker.set_workflow_mode(WorkflowMode::Standard).unwrap();
    let list: Vec<Ticket> = deps
        .iter()
        .enumerate()
        .map(|(i, d)| {
            let id = format!("t{}", i + 1);
            let deps = d.iter().map(|s| (*s).to_owned()).collect();
            Ticket::new(&id, &format!("ticket {id}"), WorkflowMode::QuickFix, deps)
        })
        .collect();
    r.broker.set_tickets(&list).unwrap();
    r
}

impl Run {
    /// Builders get their own worktree; everyone else works in the main checkout. Every new
    /// member starts working; `park` sets it waiting.
    fn add(&self, worker: &str, role: RoleId, ticket: Option<&str>) {
        let workspace = if role == RoleId::Builder {
            WorkspaceMode::Share
        } else {
            // A tester in the root of a git repo needs the owner's consent.
            self.broker
                .set_inherit_workspace_consent(true)
                .expect("inherit consent");
            WorkspaceMode::Inherit
        };
        self.broker
            .add_worker_on_ticket(
                &MemberName::coordinator(),
                AddWorkerParams {
                    name: worker.to_owned(),
                    role,
                    brief: "t12".to_owned(),
                    model: None,
                    workspace,
                    channels: vec!["main".to_owned()],
                    fork: None,
                    owned_paths: Vec::new(),
                },
                ticket,
            )
            .expect("add worker");
    }

    fn park(&self, member: &str) {
        self.broker
            .set_member_state(&name(member), MemberState::Waiting, None)
            .unwrap();
    }

    fn commit(&self, member: &str, file: &str, body: &str) -> String {
        let dir = self.broker.member_workspace_path(&name(member)).unwrap();
        std::fs::write(dir.join(file), body).unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", file]);
        git(&dir, &["rev-parse", "HEAD"])
    }

    fn sign(&self, verifier: &str, member: &str, approved: bool) {
        self.broker
            .record_qa_signoff(
                &name(verifier),
                Some(&name(member)),
                approved,
                "reviewed",
                "",
                Vec::new(),
            )
            .expect("sign-off");
    }

    fn post(&self, sender: &str, text: &str) {
        self.broker.post_message(&name(sender), None, text).unwrap();
    }

    fn progress_at(&self, decisions: &[SwarmEscalation], minutes_later: i64) -> RunProgress {
        let now = Utc::now() + Duration::minutes(minutes_later);
        self.broker
            .run_progress(decisions, &RunState::live(), now)
            .unwrap()
    }

    fn progress(&self) -> RunProgress {
        self.progress_at(&[], 0)
    }

    /// The progress of the run once it ended with `status`, read `minutes_later` than now.
    fn ended(&self, status: &str, minutes_later: i64) -> RunProgress {
        let now = Utc::now() + Duration::minutes(minutes_later);
        self.broker
            .run_progress(&[], &RunState::ended(status, None), now)
            .unwrap()
    }

    /// A builder that works directly in the project folder.
    fn add_in_root(&self, worker: &str, ticket: Option<&str>) {
        self.broker
            .set_inherit_workspace_consent(true)
            .expect("inherit consent");
        self.broker
            .add_worker_on_ticket(
                &MemberName::coordinator(),
                AddWorkerParams {
                    name: worker.to_owned(),
                    role: RoleId::Builder,
                    brief: "t12".to_owned(),
                    model: None,
                    workspace: WorkspaceMode::Inherit,
                    channels: vec!["main".to_owned()],
                    fork: None,
                    owned_paths: Vec::new(),
                },
                ticket,
            )
            .expect("add worker");
    }

    /// Merges `member`'s branch into the root by hand, as an owner would.
    fn merge_by_hand(&self, member: &str) {
        let dir = self.broker.member_workspace_path(&name(member)).unwrap();
        let tip = git(&dir, &["rev-parse", "HEAD"]);
        git(&self.repo, &["merge", "-q", "--no-edit", &tip]);
    }

    fn sign_whole_run(&self, verifier: &str) {
        self.broker
            .record_qa_signoff(&name(verifier), None, true, "all good", "", Vec::new())
            .expect("whole-run sign-off");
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
}

fn ticket<'a>(p: &'a RunProgress, id: &str) -> &'a TicketProgress {
    p.tickets.iter().find(|t| t.id == id).expect("ticket")
}

fn decision(channel: &str, waiting_minutes: i64) -> SwarmEscalation {
    let at = (Utc::now() - Duration::minutes(waiting_minutes)).to_rfc3339();
    SwarmEscalation {
        id: "esc-1".to_owned(),
        run_id: "run".to_owned(),
        channel: channel.to_owned(),
        category: EscalationCategory::ProductAmbiguity,
        coordinator_summary: "cart or checkout?".to_owned(),
        coordinator_details: None,
        status: EscalationStatus::AwaitingUser,
        user_title: None,
        user_summary: None,
        options: Vec::new(),
        resolution: None,
        resolved_by: None,
        created_at_utc: at.clone(),
        updated_at_utc: at,
        design_check: None,
    }
}

#[test]
fn each_stage_follows_from_the_stored_facts() {
    // t6 waits on t3, so its approved commit cannot merge yet.
    let r = tickets(&[&[], &[], &[], &[], &[], &["t3"], &[], &[]]);
    // t1: a builder reading the code, nothing committed yet.
    r.add("b1", RoleId::Builder, Some("t1"));
    // t2: the test writer is working; the builder has nothing yet.
    r.add("b2", RoleId::Builder, Some("t2"));
    r.park("b2");
    r.add("w2", RoleId::Qa, Some("t2"));
    // t3: a builder with a commit, still working.
    r.add("b3", RoleId::Builder, Some("t3"));
    r.commit("b3", "c.txt", "c\n");
    // t4: a commit handed off, no review yet.
    r.add("b4", RoleId::Builder, Some("t4"));
    r.add("r4", RoleId::Reviewer, Some("t4"));
    r.commit("b4", "d.txt", "d\n");
    r.park("b4");
    r.park("r4");
    // t5: the reviewer asked for changes; the builder is parked.
    r.add("b5", RoleId::Builder, Some("t5"));
    r.add("r5", RoleId::Reviewer, Some("t5"));
    r.commit("b5", "e.txt", "e\n");
    r.park("b5");
    r.park("r5");
    r.sign("r5", "b5", false);
    // t6: approved, but waiting on t3 before it can merge.
    r.add("b6", RoleId::Builder, Some("t6"));
    r.add("r6", RoleId::Reviewer, Some("t6"));
    let waiting = r.commit("b6", "f.txt", "f\n");
    r.park("b6");
    r.park("r6");
    r.sign("r6", "b6", true);
    // t7: approved and merged.
    r.add("b7", RoleId::Builder, Some("t7"));
    r.add("r7", RoleId::Reviewer, Some("t7"));
    r.commit("b7", "g.txt", "g\n");
    r.park("b7");
    r.sign("r7", "b7", true);
    // t8: no builder yet.

    let p = r.progress();
    let stage = |id: &str| ticket(&p, id).stage;
    assert_eq!(stage("t1"), Stage::ReadingCode);
    assert_eq!(stage("t2"), Stage::WritingChecks);
    assert_eq!(stage("t3"), Stage::Building);
    assert_eq!(stage("t4"), Stage::InReview);
    assert_eq!(stage("t5"), Stage::Building);
    assert_eq!(stage("t6"), Stage::Merging);
    assert_eq!(stage("t7"), Stage::Done);
    assert_eq!(stage("t8"), Stage::ReadingCode);
    assert!(!r.contains(&waiting));

    // Who: whoever is working, else whoever the stage waits on.
    assert_eq!(ticket(&p, "t2").who, vec![name("w2")]);
    assert_eq!(ticket(&p, "t4").who, vec![name("r4")]);
    assert_eq!(ticket(&p, "t5").who, vec![name("b5")]);
    assert_eq!(ticket(&p, "t8").who.len(), 0);

    // Statuses and reasons.
    let t6 = ticket(&p, "t6");
    assert_eq!(t6.status, TicketStatus::Waiting);
    assert_eq!(
        t6.reason.as_deref(),
        Some("Waiting on ticket 3 to finish first")
    );
    assert_eq!(ticket(&p, "t7").status, TicketStatus::Done);
    assert_eq!(ticket(&p, "t3").status, TicketStatus::Working);
    assert_eq!(ticket(&p, "t3").reason, None);
    assert_eq!(p.counts["done"], 1);
    assert_eq!(p.counts["total"], 8);

    // When the builder is working again on an approved commit, the earlier stage wins.
    r.broker
        .set_member_state(&name("b6"), MemberState::Working, None)
        .unwrap();
    assert_eq!(ticket(&r.progress(), "t6").stage, Stage::Building);
}

#[test]
fn needs_you_and_stalled_come_first_then_working_then_done() {
    let r = tickets(&[&[], &[], &[], &[]]);
    // t1 working; t2 stalls on an unanswered question; t3 asks the owner; t4 done.
    r.add("b1", RoleId::Builder, Some("t1"));
    r.add("b2", RoleId::Builder, Some("t2"));
    r.post("b2", "found two shopping lists");
    r.park("b2");
    r.post("coordinator", "@b2 which list do you build on?");
    r.add("b3", RoleId::Builder, Some("t3"));
    r.add("b4", RoleId::Builder, Some("t4"));
    r.add("r4", RoleId::Reviewer, Some("t4"));
    r.commit("b4", "d.txt", "d\n");
    r.park("b4");
    r.park("r4");
    r.sign("r4", "b4", true);

    // Soon after the question, t2 is not stalled yet.
    let early = r.progress_at(&[], 2);
    assert_eq!(ticket(&early, "t2").status, TicketStatus::Working);

    let asked = decision("t3-discount-code", 6);
    let p = r.progress_at(std::slice::from_ref(&asked), 15);
    let order: Vec<&str> = p.tickets.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(order, ["t3", "t2", "t1", "t4"]);

    let t3 = ticket(&p, "t3");
    assert_eq!(t3.status, TicketStatus::NeedsYou);
    assert_eq!(
        t3.reason.as_deref(),
        Some("Paused until you answer the question above")
    );
    assert_eq!(p.decisions.len(), 1);
    assert_eq!(p.decisions[0].ticket.as_deref(), Some("t3"));
    assert!((20 * 60..22 * 60).contains(&p.decisions[0].waiting_secs));

    let t2 = ticket(&p, "t2");
    assert_eq!(t2.status, TicketStatus::Stalled);
    assert_eq!(t2.reason.as_deref(), Some("Nobody has posted for 15 min"));
    let last: Vec<&str> = t2.last_posts.iter().map(|p| p.text.as_str()).collect();
    assert_eq!(last.len(), 3, "{last:?}");
    assert_eq!(last[2], "@b2 which list do you build on?");
    // Only a stalled ticket carries its last posts.
    assert_eq!(ticket(&p, "t1").last_posts.len(), 0);
    assert_eq!(ticket(&p, "t1").status, TicketStatus::Working);
    assert_eq!(ticket(&p, "t4").status, TicketStatus::Done);
    assert_eq!(p.counts["needs_you"], 1);
    assert_eq!(p.counts["stalled"], 1);

    // A decision from the design check of a ticket's member also marks that ticket.
    let mut check = decision("main", 1);
    check.design_check = Some(swarm_runner::core::escalation::DesignCheck {
        target_member: "b1".to_owned(),
        post_seq: 1,
        captions: Vec::new(),
        round: 1,
        channel: "main".to_owned(),
        title: String::new(),
        summary: String::new(),
    });
    let p = r.progress_at(&[check], 0);
    assert_eq!(p.decisions[0].ticket.as_deref(), Some("t1"));
    assert_eq!(ticket(&p, "t1").status, TicketStatus::NeedsYou);

    // An answered decision marks nothing.
    let mut answered = decision("t3-discount-code", 6);
    answered.status = EscalationStatus::ResolvedByUser;
    let p = r.progress_at(&[answered], 0);
    assert!(p.decisions.is_empty());
    assert_ne!(ticket(&p, "t3").status, TicketStatus::NeedsYou);
}

#[test]
fn a_run_stored_before_tickets_has_one_row_for_the_whole_run() {
    let r = run_in(true);
    r.broker
        .set_title(&MemberName::coordinator(), "Shop website")
        .unwrap();
    r.add("b1", RoleId::Builder, None);
    r.add("rev", RoleId::Reviewer, None);
    let p = r.progress();
    assert_eq!(p.tickets.len(), 1);
    assert_eq!(p.tickets[0].id, "t1");
    assert_eq!(p.tickets[0].title, "Shop website");
    assert_eq!(p.tickets[0].stage, Stage::ReadingCode);

    let sha = r.commit("b1", "a.txt", "a\n");
    r.park("b1");
    r.park("rev");
    assert_eq!(r.progress().tickets[0].stage, Stage::InReview);
    r.sign("rev", "b1", true);
    assert!(r.contains(&sha));
    let p = r.progress();
    assert_eq!(p.tickets[0].stage, Stage::Done);
    assert_eq!(p.tickets[0].status, TicketStatus::Done);
    // A ticket that does not list its builders (stored before tickets did) is done by the same
    // rule over every builder.
    let bare = Ticket::new("t1", "", WorkflowMode::QuickFix, Vec::new());
    r.broker.set_tickets(&[bare]).unwrap();
    assert_eq!(r.progress().tickets[0].stage, Stage::Done);
    // A decision on any channel belongs to the one ticket.
    let p = r.progress_at(&[decision("main", 1)], 0);
    assert_eq!(p.decisions[0].ticket.as_deref(), Some("t1"));
}

#[test]
fn a_commit_that_did_not_merge_says_why() {
    let r = run_in(true);
    r.add("b1", RoleId::Builder, None);
    r.add("rev", RoleId::Reviewer, None);
    r.commit("b1", "README.md", "# from the builder\n");
    r.park("b1");
    r.park("rev");
    std::fs::write(r.repo.join("README.md"), "# from the owner\n").unwrap();
    git(&r.repo, &["commit", "-qam", "owner"]);
    r.sign("rev", "b1", true);
    let t = &r.progress().tickets[0];
    assert_eq!(t.stage, Stage::Merging);
    assert_eq!(t.status, TicketStatus::NotMerged);
    assert_eq!(
        t.reason.as_deref(),
        Some(
            "Approved, but it clashes with work added before it; the builder has been asked to fix that"
        )
    );
}

#[test]
fn a_killed_builder_is_left_out_and_its_replacement_shown() {
    let r = tickets(&[&[], &[]]);
    r.add("b1", RoleId::Builder, Some("t1"));
    r.commit("b1", "a.txt", "a\n");
    r.broker
        .kill_worker(&MemberName::coordinator(), "b1")
        .unwrap();
    r.add("b1x", RoleId::Builder, Some("t1"));
    let t = ticket(&r.progress(), "t1").clone();
    assert_eq!(t.stage, Stage::ReadingCode);
    assert_eq!(t.who, vec![name("b1x")]);
    // With nobody working, the stage names the live builder only.
    r.park("b1x");
    assert_eq!(ticket(&r.progress(), "t1").who, vec![name("b1x")]);
}

#[test]
fn a_folder_that_is_not_a_git_repository_still_shows_progress() {
    let r = run_in(false);
    r.add("b1", RoleId::Builder, None);
    r.add("rev", RoleId::Reviewer, None);
    assert_eq!(r.progress().tickets[0].stage, Stage::ReadingCode);
    r.sign("rev", "b1", true);
    assert_eq!(r.progress().tickets[0].stage, Stage::Done);
}

#[test]
fn reading_progress_changes_nothing() {
    let r = tickets(&[&[], &["t1"]]);
    r.add("b1", RoleId::Builder, Some("t1"));
    r.add("b2", RoleId::Builder, Some("t2"));
    r.add("r2", RoleId::Reviewer, Some("t2"));
    r.commit("b1", "a.txt", "a\n");
    let approved = r.commit("b2", "b.txt", "b\n");
    r.park("b2");
    r.park("r2");
    r.sign("r2", "b2", true);
    r.post("b1", "@coordinator still working");
    assert!(!r.contains(&approved), "t2 waits on t1");

    let snapshot = |r: &Run| {
        let refs = git(
            &r.repo,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        );
        let ledger = serde_json::to_string(&r.broker.get_verification_ledger().unwrap()).unwrap();
        let tickets = serde_json::to_string(&r.broker.get_tickets().unwrap()).unwrap();
        let members = serde_json::to_string(&r.broker.list_members().unwrap()).unwrap();
        let posts = r
            .broker
            .read_board(&name("nobody"), Seq::ZERO, Some("*"), 500)
            .unwrap()
            .len();
        (r.head(), refs, ledger, tickets, members, posts)
    };
    let before = snapshot(&r);
    let progress = r.progress_at(&[decision("t1-x", 1)], 30);
    assert_eq!(ticket(&progress, "t2").stage, Stage::Merging);
    for _ in 0..3 {
        r.progress();
    }
    assert_eq!(snapshot(&r), before);
    assert!(!r.contains(&approved), "still unmerged after reading");

    // A run that is no longer running: unfinished tickets say it ended.
    let p = r.ended("stopped", 0);
    let t1 = ticket(&p, "t1");
    assert_eq!(t1.status, TicketStatus::Stopped);
    assert_eq!(
        t1.reason.as_deref(),
        Some("The run ended before this ticket was finished")
    );
}

/// The reviewer's cost case: 16 tickets, 16 builders in worktrees, 3,000 posts. Run alone with a
/// `git` wrapper first on `PATH` that appends a line to `$T12_GIT_LOG` per call:
/// `PATH=<shim>:$PATH T12_GIT_LOG=<file> cargo test --test it audit_t12_run_view::cost -- --ignored --nocapture`
#[test]
#[ignore = "a measurement, not a check"]
fn cost_of_one_progress_call() {
    let deps: Vec<&[&str]> = vec![&[]; 16];
    let r = tickets(&deps);
    for i in 1..=16 {
        let (b, rv, t) = (format!("b{i}"), format!("r{i}"), format!("t{i}"));
        r.add(&b, RoleId::Builder, Some(&t));
        r.add(&rv, RoleId::Reviewer, Some(&t));
        r.commit(&b, &format!("f{i}.txt"), "x\n");
        if i % 2 == 0 {
            r.sign(&rv, &b, true);
        }
    }
    for i in 0..3000 {
        let who = format!("b{}", i % 16 + 1);
        r.post(&who, &format!("@r{} progress note {i}", i % 16 + 1));
    }
    let log = std::env::var("T12_GIT_LOG").ok();
    let mut times = Vec::new();
    let mut calls = 0;
    for _ in 0..5 {
        if let Some(l) = &log {
            std::fs::write(l, "").unwrap();
        }
        let start = std::time::Instant::now();
        r.progress();
        times.push(start.elapsed().as_millis());
        if let Some(l) = &log {
            calls = std::fs::read_to_string(l).unwrap().lines().count();
        }
    }
    println!("progress call ms: {times:?}; git processes in the last call: {calls}");
}

/// Each ticket's status, by id.
fn statuses(p: &RunProgress) -> Vec<(String, TicketStatus)> {
    let mut out: Vec<(String, TicketStatus)> =
        p.tickets.iter().map(|t| (t.id.clone(), t.status)).collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

#[test]
fn a_finished_run_is_done_from_what_is_stored_after_its_worktrees_are_gone() {
    let r = tickets(&[&[], &[], &[]]);
    // t1: approved and added by the merge queue.
    r.add("b1", RoleId::Builder, Some("t1"));
    r.add("r1", RoleId::Reviewer, Some("t1"));
    let sha = r.commit("b1", "a.txt", "a\n");
    r.park("b1");
    r.park("r1");
    r.sign("r1", "b1", true);
    assert!(r.contains(&sha));
    // t2: a commit nobody approved. t3: nobody ever worked on it.
    r.add("b2", RoleId::Builder, Some("t2"));
    r.commit("b2", "b.txt", "b\n");
    r.park("b2");
    // A run stored before the merge queue recorded `merged_sha`, its worktrees removed at the end.
    let mut list = r.broker.get_tickets().unwrap();
    for t in &mut list {
        t.merged_sha = None;
    }
    r.broker.set_tickets(&list).unwrap();
    r.broker.prune_run_worktrees();

    // Stopped: the approved commit in the root's history finishes t1; nothing else does.
    let p = r.ended("stopped", 0);
    assert_eq!(ticket(&p, "t1").status, TicketStatus::Done);
    assert_eq!(ticket(&p, "t1").stage, Stage::Done);
    assert_eq!(ticket(&p, "t2").status, TicketStatus::Stopped);
    assert_eq!(ticket(&p, "t3").status, TicketStatus::Stopped);
    assert_eq!(p.counts["done"], 1);

    // Completed: the finish gate passed (with an override, or with no builders at all on t3), so
    // every ticket is done.
    let p = r.ended("completed", 0);
    assert!(
        p.tickets
            .iter()
            .all(|t| t.status == TicketStatus::Done && t.stage == Stage::Done)
    );
    assert_eq!(p.counts["done"], 3);
}

#[test]
fn a_whole_run_approval_finishes_every_ticket() {
    let r = tickets(&[&[], &[]]);
    r.add("b1", RoleId::Builder, Some("t1"));
    r.add("b2", RoleId::Builder, Some("t2"));
    r.add("qa", RoleId::Reviewer, None);
    r.commit("b1", "a.txt", "a\n");
    r.commit("b2", "b.txt", "b\n");
    r.park("b1");
    r.park("b2");
    r.park("qa");
    r.merge_by_hand("b1");
    r.merge_by_hand("b2");
    r.sign_whole_run("qa");

    // Live: the standing whole-run approval of the root's HEAD lands every ticket.
    let p = r.progress();
    assert_eq!(p.counts["done"], 2, "{:?}", statuses(&p));

    // Ended, worktrees gone, and a later commit in the root: still done, from the ledger.
    r.broker.prune_run_worktrees();
    std::fs::write(r.repo.join("later.txt"), "later\n").unwrap();
    git(&r.repo, &["add", "."]);
    git(&r.repo, &["commit", "-qm", "later"]);
    let p = r.ended("stopped", 0);
    assert_eq!(p.counts["done"], 2, "{:?}", statuses(&p));
}

/// A live 10-ticket batch showed every row "took 8 min", the length of the run: the final review
/// of the whole batch was taken as the moment each ticket was done.
#[test]
fn a_final_review_of_the_batch_does_not_restart_a_finished_tickets_clock() {
    let r = tickets(&[&[], &[]]);
    r.add("b1", RoleId::Builder, Some("t1"));
    r.add("r1", RoleId::Reviewer, Some("t1"));
    r.add("b2", RoleId::Builder, Some("t2"));
    r.add("qa", RoleId::Reviewer, None);
    // t1 is approved on its own and added by the merge queue.
    let sha = r.commit("b1", "a.txt", "a\n");
    r.sign("r1", "b1", true);
    assert!(r.contains(&sha));
    // t2 has no approval of its own: only the final review covers it.
    r.commit("b2", "b.txt", "b\n");
    r.merge_by_hand("b2");
    for m in ["b1", "r1", "b2", "qa"] {
        r.park(m);
    }
    std::thread::sleep(std::time::Duration::from_millis(1100));
    r.sign_whole_run("qa");

    let p = r.progress_at(&[], 10);
    assert_eq!(p.counts["done"], 2, "{:?}", statuses(&p));
    let (t1, t2) = (ticket(&p, "t1"), ticket(&p, "t2"));
    assert!(
        t1.stage_secs > t2.stage_secs,
        "t1 was done before the final review: {} vs {}",
        t1.stage_secs,
        t2.stage_secs
    );
    // The ticket with no approval of its own is done since the final review.
    assert!((600..660).contains(&t2.stage_secs), "{}", t2.stage_secs);
}

#[test]
fn a_builder_in_the_project_folder_stays_done_after_later_commits() {
    let r = tickets(&[&[], &[]]);
    r.add_in_root("b1", Some("t1"));
    r.add("r1", RoleId::Reviewer, Some("t1"));
    r.commit("b1", "a.txt", "a\n");
    r.park("b1");
    r.park("r1");
    r.sign("r1", "b1", true);
    let p = r.progress();
    assert_eq!(ticket(&p, "t1").status, TicketStatus::Done);
    assert!(p.builders_in_project && p.is_git);

    // The owner commits on top; the run has ended.
    std::fs::write(r.repo.join("owner.txt"), "o\n").unwrap();
    git(&r.repo, &["add", "."]);
    git(&r.repo, &["commit", "-qm", "owner"]);
    let p = r.ended("stopped", 0);
    assert_eq!(ticket(&p, "t1").status, TicketStatus::Done);
    assert_eq!(ticket(&p, "t2").status, TicketStatus::Stopped);
}

#[test]
fn a_stopped_run_shows_stages_from_stored_facts_and_its_clock_stops() {
    let r = tickets(&[&[], &[], &[], &["t1"]]);
    // t1: never committed. t2: committed, never reviewed. t3: changes asked for. t4: approved,
    // waiting on t1 so never added.
    r.add("b1", RoleId::Builder, Some("t1"));
    r.add("b2", RoleId::Builder, Some("t2"));
    r.commit("b2", "b.txt", "b\n");
    r.add("b3", RoleId::Builder, Some("t3"));
    r.add("r3", RoleId::Reviewer, Some("t3"));
    r.commit("b3", "c.txt", "c\n");
    r.park("b3");
    r.sign("r3", "b3", false);
    r.add("b4", RoleId::Builder, Some("t4"));
    r.add("r4", RoleId::Reviewer, Some("t4"));
    let unmerged = r.commit("b4", "d.txt", "d\n");
    r.park("b4");
    r.sign("r4", "b4", true);
    r.post("b1", "@coordinator reading the code");
    r.broker.prune_run_worktrees();
    assert!(!r.contains(&unmerged));

    let p = r.ended("stopped", 60);
    let stage = |id: &str| ticket(&p, id).stage;
    // A missing worktree is no evidence of work.
    assert_eq!(stage("t1"), Stage::ReadingCode);
    assert_eq!(stage("t2"), Stage::ReadingCode);
    assert_eq!(stage("t3"), Stage::Building);
    assert_eq!(stage("t4"), Stage::Merging);
    assert!(p.tickets.iter().all(|t| t.status == TicketStatus::Stopped));
    assert_eq!(
        ticket(&p, "t1").reason.as_deref(),
        Some("The run ended before this ticket was finished")
    );
    // Nobody works on an ended run: the stage names who it waited on.
    assert_eq!(ticket(&p, "t1").who, vec![name("b1")]);

    // The clock stopped at the run's last post: an hour later reads the same.
    let later = r.ended("stopped", 120);
    for (a, b) in p.tickets.iter().zip(&later.tickets) {
        assert_eq!(
            (a.stage_secs, a.ticket_secs, a.quiet_secs),
            (b.stage_secs, b.ticket_secs, b.quiet_secs),
            "{}",
            a.id
        );
        assert!(
            a.quiet_secs < 60,
            "frozen at the end, not now: {}",
            a.quiet_secs
        );
    }
    // Or at the end the run record gives.
    let end = Utc::now() + Duration::minutes(30);
    let p = r
        .broker
        .run_progress(
            &[],
            &RunState::ended("stopped", Some(end)),
            end + Duration::hours(5),
        )
        .unwrap();
    assert!((29 * 60..=31 * 60).contains(&ticket(&p, "t1").quiet_secs));

    let p = r.ended("interrupted", 0);
    assert_eq!(
        ticket(&p, "t1").reason.as_deref(),
        Some("The run was interrupted before this ticket was finished; you can resume it")
    );
}

#[test]
fn a_live_builder_with_no_commit_holds_its_ticket_at_building() {
    let r = tickets(&[&[], &["t1"], &[]]);
    r.add("b1", RoleId::Builder, Some("t1"));
    // t2: one builder approved but waiting on t1; another still working with no commit.
    r.add("b2a", RoleId::Builder, Some("t2"));
    r.add("r2", RoleId::Reviewer, Some("t2"));
    let waiting = r.commit("b2a", "a.txt", "a\n");
    r.park("b2a");
    r.park("r2");
    r.sign("r2", "b2a", true);
    r.add("b2b", RoleId::Builder, Some("t2"));
    // t3: one builder approved and added; another with no commit yet (the last rule).
    r.add("b3a", RoleId::Builder, Some("t3"));
    r.add("b3b", RoleId::Builder, Some("t3"));
    r.add("r3", RoleId::Reviewer, Some("t3"));
    let added = r.commit("b3a", "c.txt", "c\n");
    r.park("b3a");
    r.park("b3b");
    r.park("r3");
    r.sign("r3", "b3a", true);
    assert!(!r.contains(&waiting) && r.contains(&added));

    let p = r.progress();
    assert_eq!(ticket(&p, "t2").stage, Stage::Building);
    assert_eq!(ticket(&p, "t2").who, vec![name("b2b")]);
    assert_eq!(ticket(&p, "t3").stage, Stage::Building);
    assert_eq!(ticket(&p, "t3").who, vec![name("b3a"), name("b3b")]);
    assert_ne!(ticket(&p, "t3").status, TicketStatus::Done);
}

#[test]
fn a_reviewer_at_work_holds_approved_commits_in_review() {
    let r = tickets(&[&[], &["t1"]]);
    r.add("b1", RoleId::Builder, Some("t1"));
    r.add("b2", RoleId::Builder, Some("t2"));
    r.add("r2", RoleId::Reviewer, Some("t2"));
    let sha = r.commit("b2", "a.txt", "a\n");
    r.park("b2");
    r.sign("r2", "b2", true);
    assert!(!r.contains(&sha));
    // The reviewer is still working (a second look): in review, not adding to the project.
    assert_eq!(ticket(&r.progress(), "t2").stage, Stage::InReview);
    r.park("r2");
    assert_eq!(ticket(&r.progress(), "t2").stage, Stage::Merging);
}

#[test]
fn merge_status_agrees_with_merge_ready_and_says_why_nothing_was_added() {
    // A run that started on a detached HEAD has no branch recorded; reading the status while the
    // root is on another branch must not record that branch.
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
    git(&repo, &["switch", "-q", "--detach"]);
    let (detached, _) = SwarmBroker::open_in_memory_with_models_config(
        repo.clone(),
        tmp.path().join("run"),
        swarm_runner::adapters::config::ModelsConfig::default(),
    )
    .unwrap();
    git(&repo, &["switch", "-qc", "other"]);
    detached.merge_status().unwrap();
    git(&repo, &["switch", "-q", "main"]);
    assert_eq!(detached.merge_ready().unwrap().stopped, None);

    let r = tickets(&[&[], &["t1"]]);

    // Not approved, and approved but waiting: nothing for the queue to do, so both agree.
    r.add("b1", RoleId::Builder, Some("t1"));
    r.add("b2", RoleId::Builder, Some("t2"));
    r.add("r2", RoleId::Reviewer, Some("t2"));
    r.commit("b1", "a.txt", "a\n");
    r.commit("b2", "b.txt", "b\n");
    r.park("b2");
    r.park("r2");
    r.sign("r2", "b2", true);
    let status = r.broker.merge_status().unwrap();
    let words: Vec<&str> = status.builders.iter().map(|s| s.status).collect();
    assert_eq!(words, ["not_approved", "waiting"]);
    assert_eq!(status, r.broker.merge_ready().unwrap());

    // The root on another branch: the queue stops, and the page says why in plain words.
    let r = tickets(&[&[]]);
    r.broker.merge_ready().unwrap();
    r.add("b1", RoleId::Builder, Some("t1"));
    r.add("r1", RoleId::Reviewer, Some("t1"));
    let sha = r.commit("b1", "a.txt", "a\n");
    r.park("b1");
    r.park("r1");
    git(&r.repo, &["switch", "-qc", "other"]);
    r.sign("r1", "b1", true);
    assert!(!r.contains(&sha));
    let status = r.broker.merge_status().unwrap();
    assert!(status.stopped.is_some());
    assert_eq!(status.builders[0].status, "failed");
    assert_eq!(status, r.broker.merge_ready().unwrap());
    let t = &r.progress().tickets[0];
    assert_eq!(
        (t.stage, t.status),
        (Stage::Merging, TicketStatus::NotMerged)
    );
    assert_eq!(
        t.reason.as_deref(),
        Some(
            "Approved, but nothing can be added to your project while its folder is on branch 'other' instead of branch 'main', where this run started. Switch the project folder back to branch 'main'; the app you use for git, such as GitHub Desktop or your code editor, can do that. Then ask the team lead to add the work"
        )
    );

    // A detached HEAD.
    git(&r.repo, &["switch", "-q", "--detach", "main"]);
    assert_eq!(
        r.broker.merge_status().unwrap(),
        r.broker.merge_ready().unwrap()
    );
    assert_eq!(
        r.progress().tickets[0].reason.as_deref(),
        Some(
            "Approved, but nothing can be added to your project while its folder is not on a branch. Switch the project folder back to branch 'main', the one this run started on; the app you use for git, such as GitHub Desktop or your code editor, can do that. Then ask the team lead to add the work"
        )
    );
}

#[test]
fn a_merge_queue_post_to_b10_is_not_about_b1() {
    let r = tickets(&[&[], &[]]);
    r.add("b1", RoleId::Builder, Some("t1"));
    r.add("r1", RoleId::Reviewer, Some("t1"));
    r.add("b10", RoleId::Builder, Some("t2"));
    r.add("r10", RoleId::Reviewer, Some("t2"));
    // b1's file is in the way as an untracked file in the root: not a clash.
    r.commit("b1", "x.txt", "builder\n");
    std::fs::write(r.repo.join("x.txt"), "owner's own\n").unwrap();
    // b10 clashes with the owner's edit.
    r.commit("b10", "README.md", "# from b10\n");
    std::fs::write(r.repo.join("README.md"), "# from the owner\n").unwrap();
    git(&r.repo, &["commit", "-qm", "owner", "README.md"]);
    for m in ["b1", "r1", "b10", "r10"] {
        r.park(m);
    }
    r.sign("r1", "b1", true);
    r.sign("r10", "b10", true);

    let p = r.progress();
    assert_eq!(ticket(&p, "t1").status, TicketStatus::NotMerged);
    assert_eq!(
        ticket(&p, "t1").reason.as_deref(),
        Some(
            "Approved, but something in your project folder is in the way of adding it; the team lead has been told and may ask you to move a file"
        )
    );
    assert_eq!(
        ticket(&p, "t2").reason.as_deref(),
        Some(
            "Approved, but it clashes with work added before it; the builder has been asked to fix that"
        )
    );
}

#[test]
fn a_waiting_ticket_whose_builder_is_stuck_is_stalled() {
    let r = tickets(&[&[], &["t1"]]);
    r.add("b1", RoleId::Builder, Some("t1"));
    r.add("b2", RoleId::Builder, Some("t2"));
    r.post("b2", "found two shopping lists");
    r.park("b2");
    r.post("coordinator", "@b2 which list do you build on?");
    let p = r.progress_at(&[], 15);
    assert_eq!(ticket(&p, "t2").status, TicketStatus::Stalled);
    assert_eq!(ticket(&p, "t1").status, TicketStatus::Working);
}

#[test]
fn a_whole_run_gone_quiet_stalls_its_tickets() {
    let r = tickets(&[&[], &[]]);
    r.add("b1", RoleId::Builder, Some("t1"));
    r.add("b2", RoleId::Builder, Some("t2"));
    r.park("b1");
    r.park("b2");
    r.broker
        .set_member_state(&MemberName::coordinator(), MemberState::Waiting, None)
        .unwrap();
    // The team lead has not read b1's post: the run waits on it.
    r.post("b1", "done for now");
    let p = r.progress_at(&[], 15);
    assert!(
        p.tickets.iter().all(|t| t.status == TicketStatus::Stalled),
        "{:?}",
        statuses(&p)
    );
    // Read, and still nobody moves: the whole run is idle.
    r.broker
        .read_board(&MemberName::coordinator(), Seq::ZERO, Some("*"), 500)
        .unwrap();
    let p = r.progress_at(&[], 15);
    assert!(
        p.tickets.iter().all(|t| t.status == TicketStatus::Stalled),
        "{:?}",
        statuses(&p)
    );
    // Soon after, not yet.
    let p = r.progress_at(&[], 1);
    assert!(
        p.tickets.iter().all(|t| t.status == TicketStatus::Working),
        "{:?}",
        statuses(&p)
    );
}

#[test]
fn latest_posts_are_the_newest_oldest_first_and_read_nothing() {
    let r = run_in(true);
    r.add("b1", RoleId::Builder, None);
    for i in 1..=5 {
        r.post("b1", &format!("@coordinator note {i}"));
    }
    let read = |r: &Run| -> Vec<(String, u64)> {
        r.broker
            .list_members()
            .unwrap()
            .into_iter()
            .map(|m| (m.name.to_string(), m.last_read_seq.as_u64()))
            .collect()
    };
    let before = read(&r);
    let texts: Vec<String> = r
        .broker
        .latest_posts(3)
        .unwrap()
        .into_iter()
        .map(|p| p.text)
        .collect();
    assert_eq!(
        texts,
        [
            "@coordinator note 3",
            "@coordinator note 4",
            "@coordinator note 5"
        ]
    );
    let all = r.broker.latest_posts(500).unwrap();
    assert_eq!(all.last().unwrap().text, "@coordinator note 5");
    assert!(all.windows(2).all(|w| w[0].seq < w[1].seq));
    assert_eq!(read(&r), before);
}

#[tokio::test]
async fn viewing_a_screenshot_moves_no_read_position() {
    let r = run_in(false);
    r.add("b1", RoleId::Builder, None);
    let png = r.repo.join("shot.png");
    std::fs::write(&png, b"\x89PNG\r\n\x1a\nT12").unwrap();
    let post = r
        .broker
        .post_message(
            &name("b1"),
            None,
            &format!(
                "@coordinator look\nScreenshot: {} | the page",
                png.display()
            ),
        )
        .unwrap();
    let app = swarm_runner::adapters::mcp::build_mcp_router(Arc::clone(&r.broker));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let read_at = || {
        r.broker
            .list_members()
            .unwrap()
            .into_iter()
            .find(|m| m.name.is_coordinator())
            .unwrap()
            .last_read_seq
    };
    let before = read_at();
    let url = format!("http://{addr}/api/screenshot/{}/0", post.seq.as_u64());
    let resp = reqwest::get(&url).await.unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert_eq!(read_at(), before);
    server.abort();
}

struct NoTurns;

impl swarm_runner::adapters::drivers::TurnExecutor for NoTurns {
    fn execute_turn(
        &self,
        _req: swarm_runner::adapters::drivers::TurnRequest,
    ) -> swarm_runner::adapters::drivers::BoxTurnFuture<'_> {
        Box::pin(std::future::pending())
    }
}

#[tokio::test]
async fn the_progress_route_describes_a_completed_and_a_stopped_run() {
    use swarm_runner::adapters::hub::{AdvisorStore, RunRecord, SwarmHub};
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().canonicalize().unwrap().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join(".gitignore"), ".swarm/\n").unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    let hub_home = crate::with_saved_models(tmp.path().join("hub"));
    let start = Utc::now() - Duration::minutes(30);
    let end = Utc::now() - Duration::minutes(10);
    for (run_id, status) in [("run-done", "completed"), ("run-stopped", "stopped")] {
        let (broker, _) = SwarmBroker::open_for_hub(
            repo.clone(),
            repo.join(".swarm/runs").join(run_id),
            &hub_home,
        )
        .unwrap();
        broker
            .set_tickets(&[
                Ticket::new("t1", "Cart", WorkflowMode::QuickFix, Vec::new()),
                Ticket::new("t2", "Checkout", WorkflowMode::QuickFix, Vec::new()),
            ])
            .unwrap();
        let r = Run {
            _tmp: TempDir::new().unwrap(),
            repo: repo.clone(),
            broker: Arc::new(broker),
        };
        r.add(&format!("{run_id}-b1"), RoleId::Builder, Some("t1"));
        r.commit(&format!("{run_id}-b1"), &format!("{run_id}.txt"), "x\n");
        r.add(&format!("{run_id}-b2"), RoleId::Builder, Some("t2"));
        r.broker.prune_run_worktrees();
        AdvisorStore::open(&repo)
            .unwrap()
            .upsert_run_record(&RunRecord {
                run_id: run_id.to_owned(),
                title: run_id.to_owned(),
                goal: String::new(),
                run_dir: repo
                    .join(".swarm/runs")
                    .join(run_id)
                    .to_string_lossy()
                    .into_owned(),
                proof_tier: ProofTier::Fast,
                workflow_mode: WorkflowMode::QuickFix,
                status: status.to_owned(),
                started_at_utc: start.to_rfc3339(),
                finished_at_utc: Some(end.to_rfc3339()),
                summary: String::new(),
            })
            .unwrap();
    }
    let hub = Arc::new(SwarmHub::open(hub_home, Arc::new(NoTurns)).unwrap());
    let repo_id = hub.register_repo(&repo).unwrap().id;
    let app = swarm_runner::adapters::hub_web::build_hub_router(Arc::clone(&hub));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let get = |run: &str| {
        let url = format!("http://{addr}/api/repos/{repo_id}/runs/{run}/progress");
        async move {
            let resp = reqwest::get(&url).await.unwrap();
            assert_eq!(resp.status(), reqwest::StatusCode::OK);
            resp.json::<serde_json::Value>().await.unwrap()
        }
    };

    let done = get("run-done").await;
    assert_eq!(done["status"], "completed");
    assert_eq!(done["live"], false);
    assert_eq!(done["counts"]["done"], 2, "{done}");
    assert_eq!(done["elapsed_secs"], 20 * 60);
    assert_eq!(done["is_git"], true);

    let stopped = get("run-stopped").await;
    assert_eq!(stopped["status"], "stopped");
    assert_eq!(stopped["counts"]["stopped"], 2, "{stopped}");
    for t in stopped["tickets"].as_array().unwrap() {
        assert_eq!(t["stage"], "reading_code", "{t}");
        assert_eq!(t["reason"], "The run ended before this ticket was finished");
    }
    server.abort();
}

// ---------------------------------------------------------------------------------------------
// The page, run in Node with the Hub's own scripts (the harness of `pdd_advisor_chat_markdown`).
// ---------------------------------------------------------------------------------------------

/// Runs `scenario` (the body of an async function that fills `out`) against the Hub's scripts.
/// It has `run(code)` to evaluate in the page, fake `timers`, the `fetched` URLs, `key(k, shift)`
/// to press a key on the document, and `doc`, `El`.
pub(crate) fn page(scenario: &str) -> serde_json::Value {
    use crate::pdd_advisor_chat_markdown::{NODE_HARNESS_JS, extract_tag_blocks};
    let tmp = TempDir::new().unwrap();
    let scripts = extract_tag_blocks(swarm_runner::adapters::hub_web::HUB_HTML, "script");
    let bundle = tmp.path().join("hub.js");
    std::fs::write(&bundle, scripts.join("\n")).unwrap();
    let prefix = NODE_HARNESS_JS.split("rl.createInterface(").next().unwrap();
    let harness = format!(
        r"{prefix}
(async () => {{
  const run = code => vm.runInContext(code, ctx);
  booting = true;
  El.prototype.focus = function () {{ doc.activeElement = this; }};
  // As a browser does: a listener added with capture is only removed with capture.
  doc.removeEventListener = (t, fn, cap) => {{ const l = docL.get(t) || []; const i = l.indexOf(fn); if (i >= 0 && !!fn.capture === !!cap) l.splice(i, 1); }};
  const timers = [];
  ctx.setTimeout = (fn, ms) => {{ timers.push({{ fn, ms, live: true }}); return timers.length; }};
  ctx.clearTimeout = id => {{ if (timers[id - 1]) timers[id - 1].live = false; }};
  const fetched = [];
  ctx.fetch = async url => {{ fetched.push(String(url)); return {{ ok: true, status: 200, json: async () => ctx.__progress, text: async () => '' }}; }};
  const before = (docL.get('keydown') || []).slice();
  // As a browser does: listeners added with capture first, and nothing after one that stops it.
  const addL = doc.addEventListener;
  doc.addEventListener = (t, fn, cap) => {{ if (cap) fn.capture = true; addL(t, fn); }};
  const key = (k, shift) => {{
    const ev = {{ key: k, shiftKey: !!shift, stopped: false, preventDefault() {{}}, stopImmediatePropagation() {{ this.stopped = true; }} }};
    const all = docL.get('keydown') || [];
    for (const fn of [...all.filter(f => f.capture), ...all.filter(f => !f.capture)]) {{ if (ev.stopped) break; fn(ev); }}
  }};
  Object.defineProperty(El.prototype, 'isConnected', {{ get() {{ let c = this; while (c.parentNode) c = c.parentNode; return [...els.values()].includes(c); }} }});
  El.prototype.getAttributeNames = function () {{ return [...this.attrs.keys()]; }};
  const html = Object.getOwnPropertyDescriptor(El.prototype, 'innerHTML');
  Object.defineProperty(El.prototype, 'innerHTML', {{ get: html.get, set(h) {{ this.children.forEach(c => {{ c.parentNode = null; }}); html.set.call(this, h); }} }});
  doc.querySelector = s => {{ for (const e of els.values()) {{ if (e.matches(s)) return e; const f = e.querySelector(s); if (f) return f; }} return null; }};
  const out = {{}};
  try {{ {scenario} }} catch (e) {{ out.error = String(e && e.stack || e); }}
  out.ownKeyListeners = (docL.get('keydown') || []).filter(f => !before.includes(f)).length;
  process.stdout.write(JSON.stringify(out) + '\n');
  process.exit(0);
}})();
"
    );
    let path = tmp.path().join("harness.js");
    std::fs::write(&path, harness).unwrap();
    let res = Command::new("node")
        .arg(&path)
        .arg(&bundle)
        .output()
        .expect("node");
    let text = String::from_utf8_lossy(&res.stdout);
    let out: serde_json::Value = serde_json::from_str(text.trim())
        .unwrap_or_else(|_| panic!("node said: {text} {}", String::from_utf8_lossy(&res.stderr)));
    assert!(out.get("error").is_none(), "{}", out["error"]);
    out
}

/// A live run with one ticket that was not added and one open decision with a text box.
const LIVE_RUN: &str = r"run(`selectedRepoId = 'r'; selectedRunId = 'run1'; activeTab = 'overview';
  runBoard = { members: [], posts: [], activity: {} };
  repoSnap = { runs: [], escalations: [{ id: 'esc-1', run_id: 'run1', status: 'awaiting_user', category: 'product_ambiguity',
    coordinator_summary: 'cart or checkout?', options: [], channel: 'main', created_at_utc: '', updated_at_utc: '' }] };
  runProgress = { live: true, status: 'running', title: 'Shop', elapsed_secs: 60, is_git: true,
    tickets: [{ id: 't1', title: 'Cart', stage: 'merging', status: 'not_merged', who: [], members: [], stage_secs: 0, ticket_secs: 0, quiet_secs: 0 }],
    counts: { total: 1, not_merged: 1 }, decisions: [{ id: 'esc-1', waiting_secs: 60 }] };
  runProgressKey = 'r/run1'; renderOverview();`);
  const el = doc.getElementById('overview-content');
  const box = el.querySelector('[data-rv-decisions]');";

#[test]
fn a_newly_selected_run_fetches_its_progress_at_once() {
    let out = page(
        r"run(`viewMode = 'repo'; activeTab = 'overview'; selectedRepoId = 'r'; selectedRunId = 'live'; runProgressKey = 'r/live';`);
  run(`loadRunProgress('r', 'live')`);
  out.firstDelay = timers[0].ms;
  // Within 2 s the owner opens a finished run, which sends no more events.
  run(`selectedRunId = 'done'; loadRunProgress('r', 'done')`);
  out.oldCleared = !timers[0].live;
  out.newDelay = timers[1] ? timers[1].ms : null;
  ctx.__progress = { live: false, status: 'completed', title: 'Done', tickets: [], counts: { total: 0 }, decisions: [] };
  if (timers[1]) await timers[1].fn();
  out.fetched = fetched;
  out.key = run('runProgressKey');",
    );
    assert_eq!(out["firstDelay"], 2000);
    assert_eq!(out["oldCleared"], true);
    assert_eq!(out["newDelay"], 0);
    assert_eq!(out["fetched"][0], "/api/repos/r/runs/done/progress");
    assert_eq!(out["key"], "r/done");
}

#[test]
fn typing_in_a_decision_survives_activity_and_progress_ticks() {
    let out = page(&format!(
        r"{LIVE_RUN}
  const input = box.querySelector('input');
  out.hasInput = Boolean(input);
  input.focus();
  input.value = 'half typed';
  const tickets = el.querySelector('[data-rv-tickets]').children[0];
  run('renderOverview(true)');
  out.ticketsKeptOnActivity = el.querySelector('[data-rv-tickets]').children[0] === tickets;
  run('renderOverview()');
  out.inputKept = box.querySelector('input') === input && input.value === 'half typed';
  out.ticketsRedrawn = el.querySelector('[data-rv-tickets]').children[0] !== tickets;
  out.text = el.textContent;
  doc.activeElement = null;
  run('renderOverview()');
  out.redrawnWhenNotTyping = box.querySelector('input') !== input;"
    ));
    assert_eq!(out["hasInput"], true);
    assert_eq!(out["ticketsKeptOnActivity"], true);
    assert_eq!(out["inputKept"], true);
    assert_eq!(out["ticketsRedrawn"], true);
    assert_eq!(out["redrawnWhenNotTyping"], true);
    let text = out["text"].as_str().unwrap();
    assert!(
        text.contains("Adding to project") && text.contains("Not added"),
        "{text}"
    );
    assert!(
        !text.contains("Merging") && !text.contains("Did not merge"),
        "{text}"
    );
}

#[test]
fn an_answered_decision_is_not_shown_as_needing_you() {
    let out = page(&format!(
        r"{LIVE_RUN}
  out.openShown = box.textContent.includes('Needs you');
  // Answered a moment ago; the progress still lists it until its next tick.
  run(`repoSnap.escalations[0].status = 'resolved_by_user'; renderOverview();`);
  out.answeredShown = box.textContent.includes('Needs you') || Boolean(box.querySelector('input'));"
    ));
    assert_eq!(out["openShown"], true);
    assert_eq!(out["answeredShown"], false);
}

#[test]
fn the_confirm_dialog_keeps_and_returns_focus() {
    let out = page(
        r"const opener = doc.createElement('button');
  doc.getElementById('overview-content').appendChild(opener);
  opener.focus();
  const answer = run(`confirmDialog({ title: 'Stop this run?', body: '<p>x</p>', keepLabel: 'Keep running', actLabel: 'Stop the run' })`);
  const cancel = doc.getElementById('confirm-cancel');
  const ok = doc.getElementById('confirm-ok');
  const overlay = doc.getElementById('confirm-overlay');
  out.opened = overlay.classList.contains('open');
  out.onCancel = doc.activeElement === cancel;
  key('Tab'); out.tab1 = doc.activeElement === ok;
  key('Tab'); out.tab2 = doc.activeElement === cancel;
  key('Tab', true); out.shiftTab = doc.activeElement === ok;
  // Focus somewhere outside the dialog: Escape still closes it.
  doc.activeElement = doc.createElement('div');
  key('Tab'); out.tabFromOutside = doc.activeElement === cancel;
  doc.activeElement = doc.createElement('div');
  key('Escape');
  out.answer = await answer;
  out.closed = !overlay.classList.contains('open');
  out.focusBack = doc.activeElement === opener;",
    );
    for k in [
        "opened",
        "onCancel",
        "tab1",
        "tab2",
        "shiftTab",
        "tabFromOutside",
        "closed",
        "focusBack",
    ] {
        assert_eq!(out[k], true, "{k}: {out}");
    }
    assert_eq!(out["answer"], false);
    assert_eq!(
        out["ownKeyListeners"], 0,
        "the dialog's key listener is removed"
    );
}

#[test]
fn the_stop_dialog_says_what_happens_to_unfinished_work() {
    let out = page(
        r"const body = p => run(`stopRunBody(${JSON.stringify(p)})`);
  out.git = body({ live: true, is_git: true, builders_in_project: false, counts: { total: 3, done: 1 } });
  out.notGit = body({ live: true, is_git: false, builders_in_project: false, counts: { total: 3, done: 0 } });
  out.inFolder = body({ live: true, is_git: true, builders_in_project: true, counts: { total: 2, done: 1 } });
  out.allDone = body({ live: true, is_git: true, builders_in_project: false, counts: { total: 2, done: 2 } });
  out.unknown = body(null);",
    );
    let s = |k: &str| out[k].as_str().unwrap().to_owned();
    assert!(s("git").contains("the 2 unfinished tickets"));
    assert!(s("git").contains("Unfinished work is saved to the side"));
    assert!(s("git").contains("unfinished work is not added to your project"));
    for k in ["notGit", "inFolder"] {
        assert!(s(k).contains("already there"), "{k}: {}", s(k));
        assert!(
            !s(k).contains("unfinished work is not added"),
            "{k}: {}",
            s(k)
        );
    }
    assert!(!s("notGit").contains("saved to the side"));
    assert!(s("notGit").contains(
        "This project has no version history, so the team works directly in your project folder"
    ));
    assert!(!s("notGit").contains("git repository"));
    assert!(s("inFolder").contains(
        "Unfinished changes made directly in your project folder are already there and stay there"
    ));
    assert!(!s("allDone").contains("0 unfinished"));
    assert!(!s("unknown").contains("saved to the side"));
}

#[test]
fn the_post_history_filter_does_not_take_b10_for_b1() {
    let out = page(
        r"run(`selectedRepoId = 'r'; selectedRunId = 'run1'; runProgressKey = 'r/run1';
    runProgress = { tickets: [{ id: 't1', members: ['b1'] }, { id: 't2', members: ['b10'] }] };`);
  const post = { sender: 'coordinator', channel: 'main', text: '@b10 please rebase', signals: { member_mentions: ['b10'] } };
  ctx.__post = post;
  out.t1 = run('postOnTicket(__post, \'t1\')');
  out.t2 = run('postOnTicket(__post, \'t2\')');",
    );
    assert_eq!(out["t1"], false);
    assert_eq!(out["t2"], true);
}

// ---------------------------------------------------------------------------------------------
// Second review: an ended run is Done by the live rule, and the other findings.
// ---------------------------------------------------------------------------------------------

impl Run {
    fn sign_run(&self, verifier: &str, approved: bool) {
        self.broker
            .record_qa_signoff(&name(verifier), None, approved, "whole run", "", Vec::new())
            .expect("whole-run sign-off");
    }

    fn owner_commit(&self, file: &str) {
        std::fs::write(self.repo.join(file), "owner\n").unwrap();
        git(&self.repo, &["add", "."]);
        git(&self.repo, &["commit", "-qm", file]);
    }

    /// As a run stored before the merge queue recorded `merged_sha`, its worktrees removed.
    fn forget_merges(&self) {
        let mut list = self.broker.get_tickets().unwrap();
        for t in &mut list {
            t.merged_sha = None;
        }
        self.broker.set_tickets(&list).unwrap();
        self.broker.prune_run_worktrees();
    }
}

#[test]
fn a_second_builder_with_no_commit_keeps_an_ended_ticket_unfinished() {
    let r = tickets(&[&[], &[]]);
    // t1: b1a approved and added; b1b, never killed, never committed.
    r.add("b1a", RoleId::Builder, Some("t1"));
    r.add("b1b", RoleId::Builder, Some("t1"));
    r.add("r1", RoleId::Reviewer, Some("t1"));
    let added = r.commit("b1a", "a.txt", "a\n");
    // t2: its only builder approved and added.
    r.add("b2", RoleId::Builder, Some("t2"));
    r.add("r2", RoleId::Reviewer, Some("t2"));
    let only = r.commit("b2", "b.txt", "b\n");
    for m in ["b1a", "b1b", "r1", "b2", "r2"] {
        r.park(m);
    }
    r.sign("r1", "b1a", true);
    r.sign("r2", "b2", true);
    assert!(r.contains(&added) && r.contains(&only));

    let live = r.progress();
    assert_eq!(ticket(&live, "t1").stage, Stage::Building);
    assert_eq!(ticket(&live, "t2").status, TicketStatus::Done);
    r.forget_merges();
    let ended = r.ended("stopped", 0);
    assert_eq!(ticket(&ended, "t1").status, TicketStatus::Stopped);
    assert_eq!(ticket(&ended, "t2").status, TicketStatus::Done);
}

#[test]
fn a_rejected_newer_commit_in_the_project_folder_is_not_done_once_ended() {
    let r = tickets(&[&[], &[]]);
    r.add_in_root("b1", Some("t1"));
    r.add("r1", RoleId::Reviewer, Some("t1"));
    r.park("r1");
    r.commit("b1", "a.txt", "a\n");
    r.park("b1");
    r.sign("r1", "b1", true);
    r.commit("b1", "a.txt", "a2\n");
    r.sign("r1", "b1", false);

    assert_ne!(ticket(&r.progress(), "t1").status, TicketStatus::Done);
    assert_eq!(
        ticket(&r.ended("stopped", 0), "t1").status,
        TicketStatus::Stopped
    );
}

#[test]
fn a_withdrawn_approval_is_not_done_once_ended() {
    let r = tickets(&[&[], &[]]);
    r.add_in_root("b1", Some("t1"));
    r.add("r1", RoleId::Reviewer, Some("t1"));
    r.park("r1");
    r.commit("b1", "a.txt", "a\n");
    r.park("b1");
    r.sign("r1", "b1", true);
    assert_eq!(
        ticket(&r.ended("stopped", 0), "t1").status,
        TicketStatus::Done
    );
    // The same commit, approval withdrawn.
    r.sign("r1", "b1", false);
    assert_ne!(ticket(&r.progress(), "t1").status, TicketStatus::Done);
    assert_eq!(
        ticket(&r.ended("stopped", 0), "t1").status,
        TicketStatus::Stopped
    );
}

#[test]
fn only_the_latest_whole_run_word_counts_once_ended() {
    let r = tickets(&[&[], &[]]);
    r.add("b1", RoleId::Builder, Some("t1"));
    r.add("b2", RoleId::Builder, Some("t2"));
    r.add("qa", RoleId::Reviewer, None);
    r.commit("b1", "a.txt", "a\n");
    r.commit("b2", "b.txt", "b\n");
    for m in ["b1", "b2", "qa"] {
        r.park(m);
    }
    r.merge_by_hand("b1");
    r.merge_by_hand("b2");
    r.sign_run("qa", true);
    assert_eq!(r.progress().counts["done"], 2);
    // A newer commit, and the whole run rejected at it.
    r.owner_commit("later.txt");
    r.sign_run("qa", false);

    let live = r.progress();
    assert_eq!(live.counts.get("done"), None, "{:?}", statuses(&live));
    r.broker.prune_run_worktrees();
    let ended = r.ended("stopped", 0);
    assert_eq!(ended.counts.get("done"), None, "{:?}", statuses(&ended));
}

#[test]
fn a_live_whole_run_approval_of_an_old_head_does_not_count() {
    let r = tickets(&[&[], &[]]);
    r.add("b1", RoleId::Builder, Some("t1"));
    r.add("b2", RoleId::Builder, Some("t2"));
    r.add("qa", RoleId::Reviewer, None);
    r.commit("b1", "a.txt", "a\n");
    r.commit("b2", "b.txt", "b\n");
    for m in ["b1", "b2", "qa"] {
        r.park(m);
    }
    r.merge_by_hand("b1");
    r.merge_by_hand("b2");
    r.sign_run("qa", true);
    r.owner_commit("later.txt");
    let p = r.progress();
    assert_eq!(p.counts.get("done"), None, "{:?}", statuses(&p));
}

#[test]
fn an_ended_run_outside_git_is_done_when_approved() {
    let r = run_in(false);
    r.add("b1", RoleId::Builder, None);
    r.add("rev", RoleId::Reviewer, None);
    assert_eq!(
        r.ended("stopped", 0).tickets[0].status,
        TicketStatus::Stopped
    );
    r.sign("rev", "b1", true);
    let p = r.ended("stopped", 0);
    assert_eq!(p.tickets[0].status, TicketStatus::Done);
    assert!(!p.is_git);
}

#[test]
fn a_killed_builder_in_the_project_folder_is_not_counted_as_working_there() {
    let r = tickets(&[&[], &[]]);
    r.add_in_root("b1", Some("t1"));
    assert!(r.progress().builders_in_project);
    r.broker
        .kill_worker(&MemberName::coordinator(), "b1")
        .unwrap();
    assert!(!r.progress().builders_in_project);
}

#[test]
fn a_member_name_is_never_on_two_tickets() {
    let r = tickets(&[&[], &[]]);
    r.add("b1", RoleId::Builder, Some("t1"));
    r.broker
        .kill_worker(&MemberName::coordinator(), "b1")
        .unwrap();
    let again = r.broker.add_worker_on_ticket(
        &MemberName::coordinator(),
        AddWorkerParams {
            name: "b1".to_owned(),
            role: RoleId::Builder,
            brief: "t12".to_owned(),
            model: None,
            workspace: WorkspaceMode::Share,
            channels: vec!["main".to_owned()],
            fork: None,
            owned_paths: Vec::new(),
        },
        Some("t2"),
    );
    assert!(again.is_err());
    let t2 = r.broker.get_tickets().unwrap().remove(1);
    assert_eq!(t2.builders, Vec::<MemberName>::new());
}

/// A run in a git repository with one ticket and an approved builder whose commit is not added.
fn approved_not_added() -> Run {
    let r = tickets(&[&[]]);
    r.broker.merge_ready().unwrap();
    r.add("b1", RoleId::Builder, Some("t1"));
    r.add("r1", RoleId::Reviewer, Some("t1"));
    r.commit("b1", "README.md", "# from b1\n");
    std::fs::write(r.repo.join("README.md"), "# from the owner\n").unwrap();
    git(&r.repo, &["commit", "-qm", "owner", "README.md"]);
    r.park("b1");
    r.park("r1");
    r
}

#[test]
fn a_changed_history_says_so() {
    let r = approved_not_added();
    // The run's starting commit rewritten on the same branch.
    git(&r.repo, &["reset", "-q", "--hard", "HEAD~1"]);
    git(&r.repo, &["commit", "-q", "--amend", "-m", "rewritten"]);
    r.sign("r1", "b1", true);
    let status = r.broker.merge_status().unwrap();
    assert_eq!(
        status.stop_reason,
        Some(swarm_runner::adapters::broker::StopReason::HistoryChanged)
    );
    assert!(
        status
            .stopped
            .as_deref()
            .unwrap()
            .starts_with("branch 'main' in the repository root does not contain commit")
    );
    assert_eq!(
        r.progress().tickets[0].reason.as_deref(),
        Some(
            "Approved, but nothing can be added to your project: the saved history of its folder was changed after this run started (for example, saved changes were undone or rewritten), so it no longer holds the point this run started from. Put that history back as it was (or ask whoever changed it to) and then ask the team lead to add the work; otherwise stop this run and start a new one"
        )
    );
}

#[test]
fn merge_status_agrees_with_merge_ready_for_a_failed_commit_once_stopped() {
    let r = approved_not_added();
    r.sign("r1", "b1", true);
    let failed = r.broker.merge_status().unwrap();
    assert_eq!(failed.builders[0].status, "failed");
    assert!(failed.stopped.is_none());
    git(&r.repo, &["switch", "-qc", "other"]);
    let status = r.broker.merge_status().unwrap();
    assert!(status.stopped.is_some());
    assert_eq!(status.builders[0].detail, *status.stopped.as_ref().unwrap());
    assert_eq!(status, r.broker.merge_ready().unwrap());
}

#[tokio::test]
async fn looking_at_a_run_whose_folder_is_gone_creates_nothing_and_its_clock_is_fixed() {
    use swarm_runner::adapters::hub::{AdvisorStore, HubError, RunRecord, SwarmHub};
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().canonicalize().unwrap().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join(".gitignore"), ".swarm/\n").unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    let hub_home = crate::with_saved_models(tmp.path().join("hub"));
    let run_dir = repo.join(".swarm/runs/run-old");
    let (broker, _) = SwarmBroker::open_for_hub(repo.clone(), run_dir.clone(), &hub_home).unwrap();
    broker
        .post_message(&MemberName::coordinator(), None, "last words")
        .unwrap();
    let last = broker.latest_posts(1).unwrap()[0].timestamp_utc.clone();
    let start = chrono::DateTime::parse_from_rfc3339(&last).unwrap() - Duration::minutes(10);
    AdvisorStore::open(&repo)
        .unwrap()
        .upsert_run_record(&RunRecord {
            run_id: "run-old".to_owned(),
            title: "old".to_owned(),
            goal: String::new(),
            run_dir: run_dir.to_string_lossy().into_owned(),
            proof_tier: ProofTier::Fast,
            workflow_mode: WorkflowMode::QuickFix,
            status: "stopped".to_owned(),
            started_at_utc: start.to_rfc3339(),
            finished_at_utc: None,
            summary: String::new(),
        })
        .unwrap();
    drop(broker);
    let hub = Arc::new(SwarmHub::open(hub_home, Arc::new(NoTurns)).unwrap());
    let repo_id = hub.register_repo(&repo).unwrap().id;

    // No end time: the run ended at its last post, however late it is looked at.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let view = hub.run_view(&repo_id, "run-old").unwrap();
    assert_eq!(view.elapsed_secs, 600);

    std::fs::remove_dir_all(&repo).unwrap();
    let again = hub.run_view(&repo_id, "run-old");
    assert!(again.is_err_and(|e| matches!(e, HubError::RunNotFound(_))));
    assert!(!repo.exists(), "looking recreated the project folder");
}

#[test]
fn a_late_board_for_another_run_does_not_replace_the_open_one() {
    let out = page(
        r"run(`viewMode = 'repo'; selectedRepoId = 'r'; selectedRunId = 'A'; activeTab = 'overview';`);
  const held = [];
  const answer = body => ({ ok: true, status: 200, json: async () => body, text: async () => '' });
  ctx.fetch = url => {
    url = String(url); fetched.push(url);
    if (url.includes('/A/')) return new Promise(res => held.push(() => res(answer({ run: 'A', members: [], posts: [] }))));
    return Promise.resolve(answer({ run: 'B', members: [], posts: [] }));
  };
  const slowA = run(`loadRunBoard('r', 'A')`);
  run(`selectedRunId = 'B'`);
  await run(`loadRunBoard('r', 'B')`);
  const bTimer = timers.length - 1;
  held.forEach(f => f());
  await slowA;
  out.board = run('runBoard.run');
  out.bTimerLive = timers[bTimer].live;
  out.timerKey = run('runProgressTimerKey');
  out.timers = timers.filter(t => t.live).length;",
    );
    assert_eq!(out["board"], "B");
    assert_eq!(out["bTimerLive"], true);
    assert_eq!(out["timerKey"], "r/B");
    assert_eq!(out["timers"], 1);
}

#[test]
fn a_failed_progress_call_says_so_and_can_be_tried_again() {
    let out = page(
        r"run(`viewMode = 'repo'; selectedRepoId = 'r'; selectedRunId = 'run1'; activeTab = 'overview';
    runBoard = { members: [], posts: [], activity: {} }; repoSnap = { runs: [], escalations: [] }; renderOverview();`);
  const el = doc.getElementById('overview-content');
  let ok = false;
  ctx.fetch = async url => { fetched.push(String(url)); return ok
    ? { ok: true, status: 200, json: async () => ({ live: false, status: 'stopped', title: 'Shop', elapsed_secs: 60, tickets: [], counts: { total: 0 }, decisions: [] }) }
    : { ok: false, status: 404, json: async () => ({}), text: async () => 'run not found' }; };
  run(`loadRunProgress('r', 'run1')`);
  await timers[0].fn();
  const head = el.querySelector('[data-rv-head]');
  out.failedText = head.textContent;
  const retry = head.querySelector('[data-rv-retry]');
  out.hasRetry = Boolean(retry);
  ok = true;
  await clickEl(retry);
  const next = timers[timers.length - 1];
  out.retryDelay = next.ms;
  await next.fn();
  out.afterText = el.querySelector('[data-rv-head]').textContent;
  out.fetched = fetched.length;",
    );
    assert!(
        out["failedText"]
            .as_str()
            .unwrap()
            .contains("This run’s progress could not be loaded."),
        "{out}"
    );
    assert!(!out["failedText"].as_str().unwrap().contains("Loading"));
    assert_eq!(out["hasRetry"], true);
    assert_eq!(out["retryDelay"], 0);
    assert_eq!(out["fetched"], 2);
    assert!(out["afterText"].as_str().unwrap().contains("Shop"), "{out}");
}

#[test]
fn progress_calls_never_overlap_and_stop_when_the_owner_leaves() {
    let out = page(
        r"run(`viewMode = 'repo'; selectedRepoId = 'r'; selectedRunId = 'run1'; activeTab = 'overview';
    runBoard = { members: [], posts: [], activity: {} }; repoSnap = { runs: [], escalations: [] };`);
  const held = [];
  ctx.fetch = url => { fetched.push(String(url)); return new Promise(res => held.push(() => res({ ok: true, status: 200,
    json: async () => ({ live: true, status: 'running', title: 'Shop', tickets: [], counts: { total: 0 }, decisions: [] }) }))); };
  run(`loadRunProgress('r', 'run1')`);
  const first = timers[0].fn();
  // Two updates while the first call is out: no second call, no new timer.
  run(`loadRunProgress('r', 'run1')`);
  run(`loadRunProgress('r', 'run1')`);
  out.timersWhileBusy = timers.length;
  out.fetchedWhileBusy = fetched.length;
  held.shift()();
  await first;
  out.timersAfter = timers.length;
  out.againDelay = timers[timers.length - 1].ms;
  // Without an update meanwhile, nothing more is asked for.
  const second = timers[timers.length - 1].fn();
  held.shift()();
  await second;
  out.timersAfterQuiet = timers.length;
  // Leaving for the Board clears the waiting call.
  run(`loadRunProgress('r', 'run1')`);
  const waiting = timers[timers.length - 1];
  run(`setViewMode('board')`);
  out.clearedOnLeaving = !waiting.live;",
    );
    assert_eq!(out["timersWhileBusy"], 1);
    assert_eq!(out["fetchedWhileBusy"], 1);
    assert_eq!(out["timersAfter"], 2);
    assert_eq!(out["againDelay"], 2000);
    assert_eq!(out["timersAfterQuiet"], 2);
    assert_eq!(out["clearedOnLeaving"], true);
}

#[test]
fn a_decision_answered_elsewhere_is_taken_away_even_while_typed_in() {
    let out = page(&format!(
        r"{LIVE_RUN}
  const input = box.querySelector('input');
  input.focus();
  input.value = 'half typed';
  run(`repoSnap.escalations[0].status = 'resolved_by_user'; renderOverview();`);
  out.stillThere = box.querySelector('input') === input;"
    ));
    assert_eq!(out["stillThere"], false);
}

#[test]
fn one_confirm_dialog_at_a_time_and_its_keys_reach_nothing_behind_it() {
    let out = page(&format!(
        r"{LIVE_RUN}
  const ask = t => run(`confirmDialog({{ title: '${{t}}', body: '<p>x</p>', keepLabel: 'Keep', actLabel: 'Go' }})`);
  const stop = el.querySelector('[data-rv-stop]');
  stop.focus();
  const first = ask('First');
  out.second = await ask('Second');
  out.title = doc.getElementById('confirm-title').textContent;
  out.listeners = (docL.get('keydown') || []).filter(f => !before.includes(f)).length;
  key('Tab');
  out.tabInside = doc.activeElement === doc.getElementById('confirm-ok');
  // A lightbox open behind the dialog: Escape closes the dialog only.
  run(`$('lightbox').classList.add('open')`);
  // The button that opened it is redrawn meanwhile.
  run('renderOverview()');
  key('Escape');
  out.first = await first;
  out.lightboxOpen = doc.getElementById('lightbox').classList.contains('open');
  const redrawn = el.querySelector('[data-rv-stop]');
  out.redrawn = redrawn !== stop;
  out.focusOnRedrawn = doc.activeElement === redrawn;
  out.third = ask('Third');
  out.reopened = doc.getElementById('confirm-title').textContent === 'Third';
  key('Escape');
  out.third = await out.third;"
    ));
    assert_eq!(out["second"], false);
    assert_eq!(out["title"], "First");
    assert_eq!(out["listeners"], 1);
    assert_eq!(out["tabInside"], true);
    assert_eq!(out["first"], false);
    assert_eq!(out["lightboxOpen"], true);
    assert_eq!(out["redrawn"], true);
    assert_eq!(out["focusOnRedrawn"], true);
    assert_eq!(out["reopened"], true);
    assert_eq!(out["third"], false);
    assert_eq!(out["ownKeyListeners"], 0);
}

#[test]
fn a_run_with_no_branch_recorded_is_not_told_its_history_changed() {
    use swarm_runner::adapters::broker::StopReason;
    const END: &str = "Switch the project folder to the branch this run's work belongs on; the app you use for git, such as GitHub Desktop or your code editor, can do that. Then ask the team lead to add the work";
    let r = run_started(true, true);
    r.broker
        .set_tickets(&[Ticket::new(
            "t1",
            "Cart",
            WorkflowMode::QuickFix,
            Vec::new(),
        )])
        .unwrap();
    r.add("b1", RoleId::Builder, Some("t1"));
    r.add("r1", RoleId::Reviewer, Some("t1"));
    r.commit("b1", "a.txt", "a\n");
    r.park("b1");
    r.park("r1");
    r.sign("r1", "b1", true);

    // Still not on a branch: there is no branch to name.
    assert_eq!(
        r.broker.merge_status().unwrap().stop_reason,
        Some(StopReason::Detached { base: None })
    );
    assert_eq!(
        r.progress().tickets[0].reason.as_deref(),
        Some(format!("Approved, but nothing can be added to your project while its folder is not on a branch. {END}").as_str())
    );

    // On a branch that never held the run's start: nobody changed any history.
    git(&r.repo, &["switch", "-q", "--orphan", "other"]);
    git(&r.repo, &["commit", "-q", "--allow-empty", "-m", "other"]);
    let status = r.broker.merge_status().unwrap();
    assert_eq!(
        status.stop_reason,
        Some(StopReason::StartNotHere {
            current: "other".to_owned()
        })
    );
    assert!(
        status
            .stopped
            .as_deref()
            .unwrap()
            .starts_with("branch 'other' in the repository root does not contain commit")
    );
    assert_eq!(
        r.progress().tickets[0].reason.as_deref(),
        Some(format!("Approved, but nothing can be added to your project while its folder is on branch 'other', which does not hold the point this run started from. {END}").as_str())
    );
}

/// A project with one stored run, `run-old`, started ten minutes ago with no end time, its store
/// in `run_dir` (the usual place when `None`), and a Hub that knows the project.
fn hub_with_run(
    tmp: &TempDir,
    run_dir: Option<PathBuf>,
    status: &str,
) -> (
    Arc<swarm_runner::adapters::hub::SwarmHub<NoTurns>>,
    String,
    PathBuf,
) {
    use swarm_runner::adapters::hub::{AdvisorStore, RunRecord, SwarmHub};
    let repo = tmp.path().canonicalize().unwrap().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join(".gitignore"), ".swarm/\n").unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    let hub_home = crate::with_saved_models(tmp.path().join("hub"));
    let run_dir = run_dir.unwrap_or_else(|| repo.join(".swarm/runs/run-old"));
    drop(SwarmBroker::open_for_hub(repo.clone(), run_dir.clone(), &hub_home).unwrap());
    AdvisorStore::open(&repo)
        .unwrap()
        .upsert_run_record(&RunRecord {
            run_id: "run-old".to_owned(),
            title: "old".to_owned(),
            goal: String::new(),
            run_dir: run_dir.to_string_lossy().into_owned(),
            proof_tier: ProofTier::Fast,
            workflow_mode: WorkflowMode::QuickFix,
            status: status.to_owned(),
            started_at_utc: (Utc::now() - Duration::minutes(10)).to_rfc3339(),
            finished_at_utc: None,
            summary: String::new(),
        })
        .unwrap();
    let hub = Arc::new(SwarmHub::open(hub_home, Arc::new(NoTurns)).unwrap());
    let repo_id = hub.register_repo(&repo).unwrap().id;
    (hub, repo_id, run_dir)
}

#[tokio::test]
async fn a_resumed_run_stored_outside_the_project_folder_can_be_looked_at() {
    let tmp = TempDir::new().unwrap();
    let elsewhere = tmp.path().canonicalize().unwrap().join("elsewhere/run-old");
    let (hub, repo_id, _) = hub_with_run(&tmp, Some(elsewhere), "interrupted");
    hub.resume_run(&repo_id, "run-old").unwrap();
    let view = hub.run_view(&repo_id, "run-old").unwrap();
    assert!(view.live);
    assert!(view.elapsed_secs >= 600);
    let _ = hub.stop_active_swarm(&repo_id);
}

#[tokio::test]
async fn a_past_run_whose_store_was_deleted_after_a_look_is_gone() {
    use swarm_runner::adapters::hub::HubError;
    let tmp = TempDir::new().unwrap();
    let (hub, repo_id, run_dir) = hub_with_run(&tmp, None, "stopped");
    // Nothing was posted and no end time was stored: how long it ran is not known.
    assert_eq!(hub.run_view(&repo_id, "run-old").unwrap().elapsed_secs, 0);

    // Only the store goes; its folder stays. The first look left the store open in memory.
    std::fs::remove_file(run_dir.join("run.db")).unwrap();
    for _ in 0..2 {
        let again = hub.run_view(&repo_id, "run-old");
        assert!(again.is_err_and(|e| matches!(e, HubError::RunNotFound(_))));
    }
    assert!(
        !run_dir.join("run.db").exists(),
        "looking recreated the store"
    );

    // A store put back is read from the file, not from what was open before it went.
    let repo = run_dir.ancestors().nth(3).unwrap().to_path_buf();
    let (back, _) = SwarmBroker::open_for_hub(repo, run_dir, hub.hub_home()).unwrap();
    back.post_message(&MemberName::coordinator(), None, "back")
        .unwrap();
    drop(back);
    assert!(hub.run_view(&repo_id, "run-old").unwrap().elapsed_secs >= 600);
}

#[tokio::test]
async fn looking_at_a_past_run_changes_nothing_in_its_store() {
    let tmp = TempDir::new().unwrap();
    let (hub, repo_id, run_dir) = hub_with_run(&tmp, None, "stopped");
    // `data_version` moves when any other connection commits a change to the file. (Opening
    // stores the project's path again; SQLite leaves the file alone when the value is the same.)
    let db = rusqlite::Connection::open(run_dir.join("run.db")).unwrap();
    let version = || -> i64 {
        db.query_row("PRAGMA data_version", [], |r| r.get(0))
            .unwrap()
    };
    let before = version();
    hub.run_view(&repo_id, "run-old").unwrap();
    assert_eq!(version(), before);
}

#[test]
fn nothing_is_asked_for_on_another_tab_and_coming_back_asks_at_once() {
    let out = page(
        r"run(`viewMode = 'repo'; selectedRepoId = 'r'; selectedRunId = 'run1'; activeTab = 'overview'; runProgressKey = 'r/run1';
    runBoard = { members: [], posts: [], activity: {} }; repoSnap = { runs: [], escalations: [] };`);
  ctx.__progress = { live: true, status: 'running', title: 'Shop', tickets: [], counts: { total: 0 }, decisions: [] };
  run(`loadRunProgress('r', 'run1')`);
  out.waitDelay = timers[0].ms;
  // The owner goes to the Advisor: the waiting call asks for nothing, and updates start none.
  run(`activeTab = 'advisor'`);
  await timers[0].fn();
  run(`loadRunProgress('r', 'run1')`);
  out.fetchedAway = fetched.length;
  out.timersAway = timers.length;
  // Back on the run, on its other tab: what was missed is asked for at once.
  run(`activeTab = 'activity'; loadRunProgress('r', 'run1')`);
  out.backDelay = timers[1].ms;
  await timers[1].fn();
  out.fetched = fetched;
  // And the next update waits its 2 s again.
  run(`loadRunProgress('r', 'run1')`);
  out.nextDelay = timers[2].ms;
  // Leaving for the Board stops the waiting call; coming back asks at once.
  run(`stopRunProgress(); loadRunProgress('r', 'run1')`);
  out.waitingStopped = !timers[2].live;
  out.afterBoardDelay = timers[3].ms;",
    );
    assert_eq!(out["waitDelay"], 2000);
    assert_eq!(out["fetchedAway"], 0);
    assert_eq!(out["timersAway"], 1);
    assert_eq!(out["backDelay"], 0);
    assert_eq!(
        out["fetched"],
        serde_json::json!(["/api/repos/r/runs/run1/progress"])
    );
    assert_eq!(out["nextDelay"], 2000);
    assert_eq!(out["waitingStopped"], true);
    assert_eq!(out["afterBoardDelay"], 0);
}

#[test]
fn a_newly_opened_run_is_not_held_behind_another_runs_call() {
    let out = page(
        r"run(`viewMode = 'repo'; selectedRepoId = 'r'; selectedRunId = 'A'; activeTab = 'overview';
    runBoard = { members: [], posts: [], activity: {} }; repoSnap = { runs: [], escalations: [] };`);
  const held = [];
  ctx.fetch = url => { fetched.push(String(url)); return new Promise(res => held.push(() => res({ ok: true, status: 200,
    json: async () => ({ live: true, status: 'running', title: String(url), tickets: [], counts: { total: 0 }, decisions: [] }) }))); };
  run(`loadRunProgress('r', 'A')`);
  const a = timers[0].fn();
  // A's call is still out when the owner opens B.
  run(`selectedRunId = 'B'; loadRunProgress('r', 'B')`);
  out.bDelay = timers[1] ? timers[1].ms : null;
  const b = timers[1] ? timers[1].fn() : null;
  out.fetched = fetched.slice();
  // A's late answer is not shown, and does not let a second call for B start beside the first.
  held[0]();
  await a;
  run(`loadRunProgress('r', 'B')`);
  out.timersWhileBIsOut = timers.length;
  if (held[1]) held[1]();
  await b;
  out.key = run('runProgressKey');
  out.title = run('runProgress && runProgress.title');
  out.askedAgain = timers.length;",
    );
    assert_eq!(out["bDelay"], 0);
    assert_eq!(
        out["fetched"],
        serde_json::json!([
            "/api/repos/r/runs/A/progress",
            "/api/repos/r/runs/B/progress"
        ])
    );
    assert_eq!(out["timersWhileBIsOut"], 2);
    assert_eq!(out["key"], "r/B");
    assert_eq!(out["title"], "/api/repos/r/runs/B/progress");
    assert_eq!(out["askedAgain"], 3);
}

#[test]
fn an_ended_run_with_no_known_length_shows_no_time() {
    let head = |secs: u32| {
        let out = page(&format!(
            r"run(`viewMode = 'repo'; selectedRepoId = 'r'; selectedRunId = 'run1'; activeTab = 'overview';
    runBoard = {{ members: [], posts: [], activity: {{}} }}; repoSnap = {{ runs: [], escalations: [] }};
    runProgress = {{ live: false, status: 'stopped', title: 'Shop', elapsed_secs: {secs}, tickets: [], counts: {{ total: 0 }}, decisions: [] }};
    runProgressKey = 'r/run1'; renderOverview();`);
  out.text = doc.getElementById('overview-content').querySelector('[data-rv-head]').textContent;"
        ));
        out["text"].as_str().unwrap().to_owned()
    };
    assert!(head(60).contains("Ran for"), "{}", head(60));
    assert!(!head(0).contains("Ran for"), "{}", head(0));
}

/// A ticket the final review finished ends at the final review, whatever approval one of its
/// builders had earlier (one since withdrawn, or one of two builders only). A removed builder
/// that was never approved does not hold its ticket back to the final review.
#[test]
fn a_ticket_the_final_review_finished_ends_at_the_final_review() {
    let r = tickets(&[&[], &[], &[], &[]]);
    for (m, role, t) in [
        ("b1", RoleId::Builder, Some("t1")),
        ("r1", RoleId::Reviewer, Some("t1")),
        ("b2", RoleId::Builder, Some("t2")),
        ("r2", RoleId::Reviewer, Some("t2")),
        ("b3", RoleId::Builder, Some("t3")),
        ("b3b", RoleId::Builder, Some("t3")),
        ("r3", RoleId::Reviewer, Some("t3")),
        ("b4", RoleId::Builder, Some("t4")),
        ("r4", RoleId::Reviewer, Some("t4")),
        ("qa", RoleId::Reviewer, None),
    ] {
        r.add(m, role, t);
    }
    // t1: approved on its own, and that stands.
    r.commit("b1", "1.txt", "1\n");
    r.sign("r1", "b1", true);
    // t2: approved, then the approval is withdrawn.
    r.commit("b2", "2.txt", "2\n");
    r.sign("r2", "b2", true);
    r.sign("r2", "b2", false);
    // t3: one of its two builders approved, the other never.
    r.commit("b3", "3.txt", "3\n");
    r.sign("r3", "b3", true);
    r.commit("b3b", "3b.txt", "3b\n");
    r.merge_by_hand("b3b");
    // t4: its first builder is removed unapproved; the one after it is approved on its own.
    r.commit("b4", "4.txt", "4\n");
    r.broker
        .kill_worker(&MemberName::coordinator(), "b4")
        .unwrap();
    r.add("b4b", RoleId::Builder, Some("t4"));
    r.commit("b4b", "4b.txt", "4b\n");
    r.sign("r4", "b4b", true);
    for m in ["b1", "r1", "b2", "r2", "b3", "b3b", "r3", "b4b", "r4", "qa"] {
        r.park(m);
    }
    std::thread::sleep(std::time::Duration::from_millis(1100));
    r.sign_whole_run("qa");

    // Each ticket has been done since exactly one stored approval: its builder's, or the run's.
    let ledger = r.broker.get_verification_ledger().unwrap();
    let now = Utc::now() + Duration::minutes(10);
    let since = |builder: Option<&str>| {
        let approval = ledger
            .sign_offs()
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .find(|s| s.passed && s.signoff_builder().map(MemberName::as_str) == builder)
            .unwrap();
        let at = chrono::DateTime::parse_from_rfc3339(&approval.recorded_at_utc).unwrap();
        (now - at.with_timezone(&Utc)).num_seconds()
    };
    assert!(
        since(Some("b3")) > since(None),
        "the final review came a second later"
    );
    let p = r.broker.run_progress(&[], &RunState::live(), now).unwrap();
    assert_eq!(p.counts["done"], 4, "{:?}", statuses(&p));
    for (id, done_since) in [
        ("t1", since(Some("b1"))),
        ("t2", since(None)),
        ("t3", since(None)),
        ("t4", since(Some("b4b"))),
    ] {
        assert_eq!(ticket(&p, id).stage_secs, done_since, "{id}");
    }
}

/// The run view reads what has landed from the folder's HEAD, the merge queue from the run's
/// branch. With the folder left on another branch they differ for work already on the run's
/// branch; the owner's row then still says what to do, and turns done once they have done it.
#[test]
fn with_the_folder_on_another_branch_the_owner_is_told_to_switch_back() {
    let r = tickets(&[&[]]);
    let start = r.head();
    r.add("b1", RoleId::Builder, Some("t1"));
    r.add("r1", RoleId::Reviewer, Some("t1"));
    r.commit("b1", "a.txt", "a\n");
    r.park("b1");
    r.park("r1");
    // The owner merges it by hand, then leaves the folder on another branch that lacks it.
    r.merge_by_hand("b1");
    git(&r.repo, &["switch", "-qc", "other", &start]);
    r.sign("r1", "b1", true);

    let status = r.broker.merge_status().unwrap();
    assert!(status.stopped.is_some());
    assert_eq!(status.builders[0].status, "merged", "{status:?}");
    let t = r.progress().tickets[0].clone();
    assert_eq!(t.status, TicketStatus::NotMerged);
    assert!(
        t.reason
            .as_deref()
            .unwrap()
            .contains("Switch the project folder back to branch 'main'"),
        "{:?}",
        t.reason
    );
    git(&r.repo, &["switch", "-q", "main"]);
    assert_eq!(r.progress().tickets[0].status, TicketStatus::Done);
}

#[test]
fn a_renamed_run_branch_does_not_turn_merged_work_into_failed() {
    let r = tickets(&[&[]]);
    r.add("b1", RoleId::Builder, Some("t1"));
    r.add("r1", RoleId::Reviewer, Some("t1"));
    let sha = r.commit("b1", "a.txt", "a\n");
    r.park("b1");
    r.park("r1");
    r.sign("r1", "b1", true);
    assert!(r.contains(&sha));
    git(&r.repo, &["branch", "-m", "main", "trunk"]);
    let status = r.broker.merge_status().unwrap();
    assert_eq!(status.builders[0].status, "merged", "{status:?}");
    assert_eq!(status, r.broker.merge_ready().unwrap());
}
