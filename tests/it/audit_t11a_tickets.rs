//! Ticket 11-A: tickets in the run's data, a reviewer per ticket, and sign-offs tied to a builder
//! and the commit the broker reads from its worktree.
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

use swarm_runner::adapters::broker::{AddWorkerParams, AddedWorker, SwarmBroker};
use swarm_runner::adapters::mcp::build_mcp_router;
use swarm_runner::core::completion::{ProofKind, QaSignOff};
use swarm_runner::core::providers::ModelsConfig;
use swarm_runner::core::ticket::Ticket;
use swarm_runner::core::types::{MemberName, ProofTier, RoleId, WorkflowMode, WorkspaceMode};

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

fn run(mode: WorkflowMode) -> Run {
    run_with_check(mode, None)
}

/// As [`run`], with `check` as one more command of the project's full check.
fn run_with_check(mode: WorkflowMode, check: Option<&str>) -> Run {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).expect("mkdir");
    git(&repo, &["init", "-q"]);
    std::fs::write(repo.join("README.md"), "# t11\n").expect("write");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    if let Some(cmd) = check {
        std::fs::create_dir_all(repo.join(".swarm")).expect("mkdir");
        let config = format!("[project]\nname = \"t11\"\n\n[oracle]\nextra_checks = [\"{cmd}\"]\n");
        std::fs::write(repo.join(".swarm/project.toml"), config).expect("write");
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

impl Run {
    /// Builders get their own worktree; everyone else works in the main checkout.
    fn add(&self, worker: &str, role: RoleId, ticket: Option<&str>) -> AddedWorker {
        let workspace = if role == RoleId::Builder {
            WorkspaceMode::Share
        } else {
            WorkspaceMode::Inherit
        };
        self.broker
            .add_worker_on_ticket(
                &MemberName::coordinator(),
                AddWorkerParams {
                    name: worker.to_owned(),
                    role,
                    brief: "t11".to_owned(),
                    model: None,
                    workspace,
                    channels: vec!["main".to_owned()],
                    fork: None,
                    owned_paths: Vec::new(),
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
        if let Some(parent) = Path::new(file).parent() {
            std::fs::create_dir_all(dir.join(parent)).unwrap();
        }
        std::fs::write(dir.join(file), body).unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", file]);
        git(&dir, &["rev-parse", "HEAD"])
    }

    fn merge(&self, sha: &str) {
        git(&self.repo, &["merge", "-q", "--no-edit", sha]);
    }

    fn sign(&self, verifier: &str, member: Option<&str>) -> Result<QaSignOff, String> {
        self.broker
            .record_qa_signoff(
                &name(verifier),
                member.map(name).as_ref(),
                true,
                "reviewed",
                "",
                Vec::new(),
            )
            .map_err(|e| e.to_string())
    }

    fn reject(&self, verifier: &str, member: Option<&str>) {
        self.broker
            .record_qa_signoff(
                &name(verifier),
                member.map(name).as_ref(),
                false,
                "not right",
                "",
                Vec::new(),
            )
            .unwrap();
    }

    /// The full check on the main checkout, which the gate needs at HEAD.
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
}

const SIGNOFF: &str = "independent_signoff_required";
/// What a run with several tickets still waits on once every ticket is approved and merged.
const FINAL: &str = "the final review of the whole run";
const UNSIGNED: &str = "(no approved sign-off";

#[test]
fn each_ticket_needs_its_own_signoff_on_the_merged_tip() {
    let r = run(WorkflowMode::Standard);
    r.broker
        .set_tickets(&[
            Ticket::new("t1", "one", WorkflowMode::Standard, Vec::new()),
            Ticket::new("t2", "two", WorkflowMode::Standard, vec!["t1".to_owned()]),
        ])
        .unwrap();
    r.add("b1", RoleId::Builder, Some("t1"));
    r.add("b2", RoleId::Builder, Some("t2"));
    r.add("r1", RoleId::Reviewer, Some("t1"));
    r.add("r2", RoleId::Reviewer, Some("t2"));
    let tickets = r.broker.get_tickets().unwrap();
    assert_eq!(tickets[0].builders, vec![name("b1")]);
    assert_eq!(tickets[0].reviewers, vec![name("r1")]);
    assert_eq!(tickets[1].builders, vec![name("b2")]);
    assert_eq!(tickets[1].depends_on, vec!["t1".to_owned()]);
    // An unknown ticket is refused before anything is made.
    let err = r
        .broker
        .add_worker_on_ticket(
            &MemberName::coordinator(),
            AddWorkerParams {
                name: "b9".to_owned(),
                role: RoleId::Builder,
                brief: "x".to_owned(),
                model: None,
                workspace: WorkspaceMode::Share,
                channels: Vec::new(),
                fork: None,
                owned_paths: Vec::new(),
            },
            Some("t9"),
        )
        .unwrap_err();
    assert!(err.to_string().contains("unknown ticket"), "{err}");

    let s1 = r.commit("b1", "a.txt", "a\n");
    let s2 = r.commit("b2", "b.txt", "b\n");

    // The approval puts b1's commit on the root through the merge queue.
    let signed = r.sign("r1", Some("b1")).unwrap();
    assert_eq!(signed.commit_sha.as_deref(), Some(s1.as_str()));
    assert_eq!(signed.ticket.as_deref(), Some("t1"));
    git(&r.repo, &["merge-base", "--is-ancestor", &s1, "HEAD"]);
    r.check_root();

    // t1 alone is not enough.
    let detail = r.blocked_by(SIGNOFF).expect("t2 unsigned");
    assert!(detail.contains("@b2"), "{detail}");
    assert!(!detail.contains("@b1"), "{detail}");

    // A reviewer on t1 cannot sign a builder of t2, and with two tickets must name the builder.
    let err = r.sign("r1", Some("b2")).unwrap_err();
    assert!(err.contains("not one of its builders"), "{err}");
    assert!(r.sign("r1", None).unwrap_err().contains("member"));

    // The sign-off's own check of b2's worktree does not erase the pass recorded for HEAD.
    r.sign("r2", Some("b2")).unwrap();
    git(&r.repo, &["merge-base", "--is-ancestor", &s2, "HEAD"]);
    r.check_root();
    // Every ticket is approved and merged: with two tickets the whole run still needs a review.
    let detail = r.blocked_by(SIGNOFF).expect("no final review yet");
    assert!(
        detail.contains(FINAL) && detail.contains("whole_run:true"),
        "{detail}"
    );
    assert!(!detail.contains(UNSIGNED), "{detail}");

    // A reviewer taking its approval back blocks again, until it approves again.
    r.reject("r2", Some("b2"));
    let detail = r.blocked_by(SIGNOFF).expect("b2 rejected");
    assert!(
        detail.contains(&format!("@b2 {UNSIGNED}")) && !detail.contains(FINAL),
        "{detail}"
    );
    r.sign("r2", Some("b2")).unwrap();
    let detail = r.blocked_by(SIGNOFF).expect("no final review yet");
    assert!(
        detail.contains(FINAL) && !detail.contains(UNSIGNED),
        "{detail}"
    );

    // A commit after the approval needs its own approval.
    r.commit("b1", "a2.txt", "a2\n");
    let detail = r.blocked_by(SIGNOFF).expect("new commit unsigned");
    assert!(detail.contains(&format!("@b1 {UNSIGNED}")), "{detail}");
    r.sign("r1", Some("b1")).unwrap();
    r.check_root();
    // The final review, by a verifier on no ticket, is what lets the run finish.
    r.add("qa", RoleId::Qa, None);
    r.sign("qa", None).unwrap();
    assert!(r.broker.evaluate_completion_gate(None).unwrap().passed);

    // An untagged verifier signs the whole run at HEAD.
    let s4 = r.commit("b2", "b2.txt", "b2\n");
    r.merge(&s4);
    r.check_root();
    assert!(r.blocked_by(SIGNOFF).is_some());
    let whole = r.sign("qa", None).unwrap();
    assert_eq!(whole.builder, None);
    assert_eq!(
        whole.commit_sha.as_deref(),
        Some(git(&r.repo, &["rev-parse", "HEAD"]).as_str())
    );
    assert!(r.blocked_by(SIGNOFF).is_none());

    // A rejection of the whole run holds even when every builder has its own approval.
    r.sign("r2", Some("b2")).unwrap();
    r.reject("qa", None);
    let detail = r.blocked_by(SIGNOFF).expect("whole run rejected");
    assert!(detail.contains("the whole run"), "{detail}");
    r.sign("qa", None).unwrap();
    assert!(r.blocked_by(SIGNOFF).is_none());

    // Unsigned work merged by hand still blocks once its builder is killed, until the whole
    // run is signed at HEAD.
    let s5 = r.commit("b2", "b3.txt", "b3\n");
    r.merge(&s5);
    r.check_root();
    r.sign("r1", Some("b1")).unwrap();
    assert!(r.blocked_by(SIGNOFF).is_some());
    r.broker
        .kill_worker(&MemberName::coordinator(), "b2")
        .unwrap();
    // The killed builder is no longer waited on; the final review of this HEAD still is.
    let detail = r.blocked_by(SIGNOFF).expect("no final review of this HEAD");
    assert!(
        detail.contains(FINAL) && !detail.contains("@b2 ("),
        "{detail}"
    );
    let detail = r
        .blocked_by("unreviewed_commits")
        .expect("hand merge blocks");
    assert!(detail.contains("outside the merge queue"), "{detail}");
    // With one live builder left, only `whole_run` signs the whole run.
    r.broker
        .record_signoff_and_merge(&name("qa"), None, true, true, "all", "", Vec::new())
        .unwrap();
    assert!(r.broker.evaluate_completion_gate(None).unwrap().passed);
}

#[test]
fn quick_fix_needs_only_one_signoff() {
    let r = run(WorkflowMode::QuickFix);
    r.add("b1", RoleId::Builder, None);
    r.add("rev", RoleId::Reviewer, None);
    let sha = r.commit("b1", "fix.txt", "fixed\n");
    // No member named: the run's only builder is signed, at the commit the broker read.
    let signed = r.sign("rev", None).unwrap();
    assert_eq!(signed.builder, Some(name("b1")));
    assert_eq!(signed.commit_sha.as_deref(), Some(sha.as_str()));
    assert_eq!(signed.ticket.as_deref(), Some("t1"));
    git(&r.repo, &["merge", "-q", "--ff-only", &sha]);
    // Removing a builder whose approved work is merged does not take the approval with it.
    r.broker
        .kill_worker(&MemberName::coordinator(), "b1")
        .unwrap();
    let done = r
        .broker
        .post_message_with_gate(
            &MemberName::coordinator(),
            Some("main"),
            "[done] fixed",
            None,
        )
        .expect("the sign-off's own full check covers HEAD");
    assert!(done.signals.is_done());
}

#[test]
fn approval_needs_a_clean_worktree_and_a_passing_check() {
    let r = run(WorkflowMode::QuickFix);
    r.add("b1", RoleId::Builder, None);
    r.add("rev", RoleId::Reviewer, None);
    std::fs::write(r.worktree("b1").join("wip.txt"), "wip\n").unwrap();
    let err = r.sign("rev", None).unwrap_err();
    assert!(err.contains("uncommitted"), "{err}");
    assert!(err.contains("wip.txt"), "names the file: {err}");
    std::fs::remove_file(r.worktree("b1").join("wip.txt")).unwrap();

    r.commit("b1", "src/lib.rs", "pub fn f() {\n    todo!()\n}\n");
    let err = r.sign("rev", None).unwrap_err();
    assert!(err.contains("full check fails"), "{err}");
    assert_eq!(
        r.broker
            .get_verification_ledger()
            .unwrap()
            .sign_offs()
            .count(),
        0
    );
}

#[test]
fn a_worktree_changed_while_its_check_ran_is_not_approved() {
    // The check itself leaves a file behind, as a builder still editing would.
    let r = run_with_check(WorkflowMode::QuickFix, Some("echo wip > left-behind.txt"));
    r.add("b1", RoleId::Builder, None);
    r.add("rev", RoleId::Reviewer, None);
    r.commit("b1", "fix.txt", "fixed\n");
    let err = r.sign("rev", None).unwrap_err();
    assert!(err.contains("while its check ran"), "{err}");
    assert!(
        err.contains("left-behind.txt") && err.contains(".gitignore"),
        "names the file and what to do about it: {err}"
    );
    let ledger = r.broker.get_verification_ledger().unwrap();
    assert_eq!(ledger.sign_offs().count(), 0);
    assert_eq!(
        ledger.passed_full_check_commits(),
        Vec::<String>::new(),
        "a pass that left the tree changed is not a pass of the commit"
    );
}

#[test]
fn a_check_with_the_projects_checks_switched_off_is_not_a_full_check() {
    let r = run(WorkflowMode::QuickFix);
    let coord = MemberName::coordinator();
    // The second call is answered from the saved result of the first.
    for _ in 0..2 {
        r.broker.run_checks(&coord, None, false, None).unwrap();
        let ledger = r.broker.get_verification_ledger().unwrap();
        assert_eq!(ledger.passed_full_check_commits(), Vec::<String>::new());
    }
    r.check_root();
    let head = git(&r.repo, &["rev-parse", "HEAD"]);
    let ledger = r.broker.get_verification_ledger().unwrap();
    assert_eq!(ledger.passed_full_check_commits().last(), Some(&head));
}

#[test]
fn a_commit_made_while_the_check_ran_gets_no_pass() {
    // The check itself commits, as a builder still working would.
    let commit = "git -c user.name=t -c user.email=t@t commit -q --allow-empty -m moved";
    let r = run_with_check(WorkflowMode::QuickFix, Some(commit));
    r.add("b1", RoleId::Builder, None);
    r.add("rev", RoleId::Reviewer, None);
    r.commit("b1", "fix.txt", "fixed\n");
    let err = r.sign("rev", None).unwrap_err();
    assert!(err.contains("while the check ran"), "{err}");
    // Neither the commit the check started on nor the one it ended on is recorded as passed,
    // so signing again cannot approve the new commit from a saved result.
    let ledger = r.broker.get_verification_ledger().unwrap();
    assert_eq!(ledger.passed_full_check_commits(), Vec::<String>::new());
    assert!(r.sign("rev", None).is_err());
}

#[test]
fn an_uncommitted_check_override_in_a_builders_worktree_counts_as_a_change() {
    let r = run(WorkflowMode::QuickFix);
    r.add("b1", RoleId::Builder, None);
    r.add("rev", RoleId::Reviewer, None);
    // `.swarm` is ignored, so `git status` alone would not show the override.
    let sha = r.commit("b1", ".gitignore", ".swarm/\n");
    let jig = r.worktree("b1").join(".swarm/jigs/rust");
    std::fs::create_dir_all(&jig).unwrap();
    std::fs::write(jig.join("check"), "#!/bin/sh\nexit 0\n").unwrap();

    let err = r.sign("rev", None).unwrap_err();
    assert!(err.contains("uncommitted"), "{err}");
    // A check run there is not added to the commits that passed, nor saved for reuse.
    let coord = MemberName::coordinator();
    r.broker
        .run_checks(&coord, None, true, Some(&name("b1")))
        .unwrap();
    let ledger = r.broker.get_verification_ledger().unwrap();
    assert_eq!(ledger.passed_full_check_commits(), Vec::<String>::new());

    std::fs::remove_dir_all(r.worktree("b1").join(".swarm")).unwrap();
    let signed = r.sign("rev", None).unwrap();
    assert_eq!(signed.commit_sha.as_deref(), Some(sha.as_str()));
    let ledger = r.broker.get_verification_ledger().unwrap();
    assert_eq!(ledger.passed_full_check_commits(), vec![sha]);
}

#[test]
fn a_signoff_in_the_owners_checkout_ignores_their_uncommitted_files() {
    let r = run(WorkflowMode::QuickFix);
    // The builder works in the main checkout, next to a file the owner never committed.
    r.broker.set_inherit_workspace_consent(true).unwrap();
    r.broker
        .add_worker(
            &MemberName::coordinator(),
            AddWorkerParams {
                name: "b1".to_owned(),
                role: RoleId::Builder,
                brief: "t11".to_owned(),
                model: None,
                workspace: WorkspaceMode::Inherit,
                channels: vec!["main".to_owned()],
                fork: None,
                owned_paths: Vec::new(),
            },
        )
        .unwrap();
    r.add("rev", RoleId::Reviewer, None);
    std::fs::write(r.repo.join("owner-notes.txt"), "mine\n").unwrap();
    let signed = r.sign("rev", None).unwrap();
    let head = git(&r.repo, &["rev-parse", "HEAD"]);
    assert_eq!(signed.commit_sha.as_deref(), Some(head.as_str()));
    assert!(r.blocked_by(SIGNOFF).is_none());
    // A commit after the approval still needs a new one.
    git(&r.repo, &["add", "."]);
    git(&r.repo, &["commit", "-q", "-m", "more"]);
    assert!(r.blocked_by(SIGNOFF).is_some());
}

#[test]
fn signoffs_and_checks_recorded_at_the_same_moment_both_survive() {
    let r = run(WorkflowMode::QuickFix);
    r.broker.set_inherit_workspace_consent(true).unwrap();
    r.broker
        .add_worker(
            &MemberName::coordinator(),
            AddWorkerParams {
                name: "b1".to_owned(),
                role: RoleId::Builder,
                brief: "t11".to_owned(),
                model: None,
                workspace: WorkspaceMode::Inherit,
                channels: vec!["main".to_owned()],
                fork: None,
                owned_paths: Vec::new(),
            },
        )
        .unwrap();
    r.add("rev", RoleId::Reviewer, None);
    // With a reviewer per ticket, one reviewer's check finishes while another signs off.
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for _ in 0..40 {
                r.check_root();
            }
        });
        for _ in 0..40 {
            r.sign("rev", None).unwrap();
        }
    });
    let ledger = r.broker.get_verification_ledger().unwrap();
    assert_eq!(ledger.sign_offs().count(), 40, "no sign-off may be lost");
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
async fn workers_cannot_sign_their_own_work_or_pick_the_commit() {
    let r = run(WorkflowMode::Standard);
    let b1 = r.add("b1", RoleId::Builder, None);
    let rev = r.add("rev", RoleId::Reviewer, None);
    let head = r.commit("b1", "a.txt", "a\n");
    let (url, server) = serve(&r.broker).await;
    let client = reqwest::Client::new();
    let is_error = |resp: &Value| resp["result"]["isError"] == true;

    let signoff =
        json!({ "action": "record_signoff", "approved": true, "summary": "ok", "member": "b1" });
    let resp = rpc(&client, &url, &b1.auth_token, "pdd", signoff.clone()).await;
    assert!(is_error(&resp), "{resp}");

    // A helper the builder adds cannot sign for it either.
    let resp = rpc(
        &client,
        &url,
        &b1.auth_token,
        "swarm",
        json!({ "action": "add", "name": "helper-1", "role": "helper", "brief": "help" }),
    )
    .await;
    assert!(!is_error(&resp), "{resp}");
    let helper = token_of(&r, "helper-1");
    let resp = rpc(&client, &url, &helper, "pdd", signoff.clone()).await;
    assert!(is_error(&resp), "{resp}");

    // Only the coordinator puts workers on tickets or assigns spec builders.
    let resp = rpc(
        &client,
        &url,
        &b1.auth_token,
        "swarm",
        json!({ "action": "add", "name": "helper-2", "role": "helper", "brief": "x", "ticket": "t1" }),
    )
    .await;
    assert!(is_error(&resp), "{resp}");
    assert!(resp.to_string().contains("coordinator"), "{resp}");
    let resp = rpc(
        &client,
        &url,
        &b1.auth_token,
        "pdd",
        json!({ "action": "assign_builder", "spec_id": "s1", "builder": "b1" }),
    )
    .await;
    assert!(is_error(&resp), "{resp}");
    assert!(resp.to_string().contains("coordinator"), "{resp}");

    // A reviewer cannot choose the commit: the broker reads the builder's HEAD.
    let mut forged = signoff;
    forged["commit_sha"] = json!("0000000000000000000000000000000000000000");
    let resp = rpc(&client, &url, &rev.auth_token, "pdd", forged).await;
    assert!(!is_error(&resp), "{resp}");
    assert_eq!(
        resp["result"]["structuredContent"]["commit_sha"],
        json!(head)
    );
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn record_verification_runs_in_the_named_members_workspace() {
    let r = run(WorkflowMode::Standard);
    r.broker.set_proof_tier(ProofTier::Standard).unwrap();
    r.add("spec-auth", RoleId::SpecAuthor, None);
    r.add("rev", RoleId::Reviewer, None);
    let qa = r.add("qa-1", RoleId::Qa, None);
    r.add("b1", RoleId::Builder, None);
    r.broker
        .submit_pdd_spec(
            &name("spec-auth"),
            "w".to_owned(),
            vec!["law".to_owned()],
            Vec::new(),
            None,
            Some("test -f built.txt".to_owned()),
            None,
        )
        .unwrap();
    r.broker
        .approve_invariants_as_member(&name("rev"), "w")
        .unwrap();
    r.broker
        .lock_pdd_spec(&MemberName::coordinator(), "w", None)
        .unwrap();
    r.commit("b1", "built.txt", "");
    let (url, server) = serve(&r.broker).await;
    let client = reqwest::Client::new();
    let verify = |member: &str| json!({ "action": "record_verification", "spec_id": "w", "l1": "pass", "member": member });

    // QA's own workspace (the main checkout) has no built work.
    let resp = rpc(&client, &url, &qa.auth_token, "pdd", verify("qa-1")).await;
    assert_eq!(resp["result"]["isError"], true, "{resp}");
    let resp = rpc(&client, &url, &qa.auth_token, "pdd", verify("b1")).await;
    assert_eq!(resp["result"]["isError"], false, "{resp}");
    assert_eq!(resp["result"]["structuredContent"]["spec_id"], "w");
    let ledger = r.broker.get_verification_ledger().unwrap();
    assert!(
        ledger
            .proofs
            .iter()
            .any(|p| { p.kind == ProofKind::SpecTests && p.spec_id() == Some("w") && p.passed })
    );
    server.abort();
}
