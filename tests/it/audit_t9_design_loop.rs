//! Ticket 9: in a design run a worker shows the owner its screenshots (`request_design_check`),
//! the card skips Advisor triage, and the owner's approval or notes go straight back to that
//! worker. Capture is faked with a project-local Playwright stub; no browser, no model calls.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "test assertions fail loudly"
)]

use crate::isolated;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;

use swarm_runner::adapters::broker::{
    AddWorkerParams, BrokerEvent, DesignCheckAnswer, SwarmBroker,
};
use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnRequest};
use swarm_runner::adapters::hub::SwarmHub;
use swarm_runner::adapters::hub_web::build_hub_router;
use swarm_runner::adapters::mcp::build_mcp_router;
use swarm_runner::core::board::StallDiagnosis;
use swarm_runner::core::escalation::{
    EscalationCategory, EscalationOption, EscalationStatus, SwarmEscalation,
};
use swarm_runner::core::providers::ModelsConfig;
use swarm_runner::core::types::{
    MemberName, MemberState, ProofTier, RoleId, Seq, WorkflowMode, WorkspaceMode,
};

const PLAYWRIGHT_OK: &str = r"
'use strict';
const fs = require('fs');
module.exports = { chromium: { async launch() { return {
  async newContext() { return {
    async addInitScript() {},
    async newPage() { return {
      setDefaultTimeout() {}, setDefaultNavigationTimeout() {}, on() {}, async goto() {},
      async evaluate() { return { brokenImages: [], horizontalOverflowPx: 0, cls: 0.01 }; },
      async screenshot({ path }) { fs.writeFileSync(path, Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a])); },
    }; },
    async close() {},
  }; },
  async close() {},
}; } } };
";

const PLAYWRIGHT_BROKEN: &str =
    "module.exports = { chromium: { async launch() { throw new Error('no browser here'); } } };";

fn write_playwright(dir: &Path, body: &str) {
    let pw = dir.join("node_modules/playwright");
    fs::create_dir_all(&pw).unwrap();
    fs::write(pw.join("index.js"), body).unwrap();
}

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .args(["-c", "user.name=T", "-c", "user.email=t@t.local"])
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?}");
}

fn init_repo(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q"]);
    fs::write(dir.join(".gitignore"), ".swarm/\nnode_modules/\n").unwrap();
    fs::write(dir.join("README.md"), "# t9\n").unwrap();
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", "init"]);
}

fn builder_params(name: &str) -> AddWorkerParams {
    AddWorkerParams {
        name: name.to_owned(),
        role: RoleId::Builder,
        brief: "build the screen".to_owned(),
        model: None,
        workspace: WorkspaceMode::Inherit,
        channels: vec!["main".to_owned()],
        fork: None,
        owned_paths: Vec::new(),
    }
}

fn token(broker: &SwarmBroker, name: &str) -> String {
    broker
        .list_members_with_tokens()
        .unwrap()
        .into_iter()
        .find(|(m, _)| m.name.as_str() == name)
        .map(|(_, t)| t)
        .unwrap()
}

fn member(name: &str) -> MemberName {
    MemberName::parse_any(name).unwrap()
}

fn posts(broker: &SwarmBroker) -> Vec<swarm_runner::core::board::BoardPost> {
    broker
        .read_board(&MemberName::coordinator(), Seq::ZERO, Some("*"), 500)
        .unwrap()
}

async fn mcp(client: &reqwest::Client, url: &str, token: &str, tool: &str, args: Value) -> Value {
    client
        .post(url)
        .bearer_auth(token)
        .json(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": tool, "arguments": args }
        }))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap()["result"]
        .clone()
}

fn check_args() -> Value {
    json!({
        "url": "http://127.0.0.1:5173",
        "title": "Coach dashboard: does this look right?",
        "summary": "Bigger week header and softer card shadows."
    })
}

/// The Hub turns the broker's request into a card on a listener task; wait for it.
async fn awaiting_cards(
    hub: &SwarmHub<ParkedExec>,
    repo_id: &str,
    n: usize,
) -> Vec<swarm_runner::core::escalation::SwarmEscalation> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let escs = hub.repo_snapshot(repo_id).unwrap().escalations;
        let open = escs
            .iter()
            .filter(|e| e.status == EscalationStatus::AwaitingUser)
            .count();
        if open >= n {
            return escs;
        }
        assert!(tokio::time::Instant::now() < deadline, "no card: {escs:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn visual_gate_passes(broker: &SwarmBroker) -> bool {
    let gate = broker.evaluate_completion_gate(None).unwrap();
    !gate.blockers.iter().any(|b| b.code == "visual_qa_required")
}

/// Every turn parks forever; records who ran one, so a test can see no Advisor turn started.
#[derive(Default)]
struct ParkedExec {
    turns: Mutex<Vec<String>>,
}

impl ParkedExec {
    fn advisor_turns(&self) -> usize {
        self.turns
            .lock()
            .unwrap()
            .iter()
            .filter(|m| *m == "advisor")
            .count()
    }
}

impl TurnExecutor for ParkedExec {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_> {
        let who = if req.mcp_url.contains("/advisor-mcp/") {
            "advisor".to_owned()
        } else {
            req.member.to_string()
        };
        self.turns.lock().unwrap().push(who);
        Box::pin(std::future::pending())
    }
}

struct Harness {
    _tmp: TempDir,
    hub_home: PathBuf,
    repo_dir: PathBuf,
    hub: Arc<SwarmHub<ParkedExec>>,
    exec: Arc<ParkedExec>,
    base: String,
    client: reqwest::Client,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Harness {
    async fn start() -> Self {
        let tmp = TempDir::new().unwrap();
        let hub_home = tmp.path().join("hub");
        let repo_dir = tmp.path().join("repo");
        init_repo(&repo_dir);
        write_playwright(&repo_dir, PLAYWRIGHT_OK);
        let exec = Arc::new(ParkedExec::default());
        let hub = Arc::new(
            SwarmHub::open(
                crate::with_saved_models(hub_home.clone()),
                Arc::clone(&exec),
            )
            .unwrap(),
        );
        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        hub.set_base_url(base.clone());
        let app = build_hub_router(Arc::clone(&hub));
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            _tmp: tmp,
            hub_home,
            repo_dir,
            hub,
            exec,
            base,
            client: reqwest::Client::new(),
            server,
        }
    }

    /// Registers the repo and launches a run in `mode`; returns (repo id, run id, broker).
    fn launch(&self, mode: WorkflowMode) -> (String, String, Arc<SwarmBroker>) {
        let repo = self.hub.register_repo(&self.repo_dir).unwrap();
        let brief = self
            .hub
            .create_brief_proposal(
                &repo.id,
                "Design loop",
                "Polish the coach dashboard",
                &[],
                ProofTier::Standard,
            )
            .unwrap();
        self.hub
            .set_brief_workflow_mode(&repo.id, &brief.id, mode)
            .unwrap();
        let rec = self
            .hub
            .launch_brief(&repo.id, &brief.id, None, None, None)
            .unwrap();
        let broker = self.hub.active_swarm(&repo.id).unwrap().broker;
        broker.set_inherit_workspace_consent(true).unwrap();
        (repo.id, rec.run_id, broker)
    }

    async fn post(&self, path: &str, body: Value) -> reqwest::Response {
        self.client
            .post(format!("{}{path}", self.base))
            .json(&body)
            .send()
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn design_check_goes_straight_to_the_owner_and_the_answer_straight_back() {
    let h = Harness::start().await;
    let (repo_id, run_id, broker) = h.launch(WorkflowMode::DesignIteration);
    broker
        .add_worker(&MemberName::coordinator(), builder_params("builder-1"))
        .unwrap();
    let mcp_url = format!("{}/runs/{repo_id}/{run_id}/mcp", h.base);
    let tok = token(&broker, "builder-1");

    // Missing fields are refused before anything is captured.
    let res = mcp(
        &h.client,
        &mcp_url,
        &tok,
        "request_design_check",
        json!({ "url": "http://127.0.0.1:5173" }),
    )
    .await;
    assert_eq!(res["isError"], json!(true), "{res}");

    let res = mcp(
        &h.client,
        &mcp_url,
        &tok,
        "request_design_check",
        check_args(),
    )
    .await;
    assert_eq!(res["isError"], json!(false), "{res}");
    assert_eq!(res["structuredContent"]["round"], json!(1));

    // One board post from the builder with the screenshot lines.
    let shots_posts: Vec<_> = posts(&broker)
        .into_iter()
        .filter(|p| p.sender.as_str() == "builder-1" && !p.signals.screenshots.is_empty())
        .collect();
    assert_eq!(shots_posts.len(), 1);
    let shot_post = &shots_posts[0];
    assert_eq!(shot_post.signals.screenshots.len(), 4);
    assert!(
        shot_post
            .text
            .contains("Coach dashboard: does this look right?")
    );

    // One card, waiting on the owner, carrying member, round and images; no Advisor turn.
    let escs = awaiting_cards(&h.hub, &repo_id, 1).await;
    assert_eq!(escs.len(), 1);
    let card = &escs[0];
    assert_eq!(card.status, EscalationStatus::AwaitingUser);
    assert_eq!(card.category, EscalationCategory::VisualCheckpoint);
    assert_eq!(
        card.user_title.as_deref(),
        Some("Coach dashboard: does this look right?")
    );
    let dc = card.design_check.clone().unwrap();
    assert_eq!(dc.target_member, "builder-1");
    assert_eq!(dc.round, 1);
    assert_eq!(dc.post_seq, shot_post.seq.as_u64());
    assert_eq!(dc.captions.len(), 4);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(h.exec.advisor_turns(), 0);

    // The image URL the card builds is served through the Hub.
    let img = h
        .client
        .get(format!(
            "{}/runs/{repo_id}/{run_id}/api/screenshot/{}/0",
            h.base, dc.post_seq
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(img.status(), reqwest::StatusCode::OK);
    assert_eq!(img.headers()["content-type"], "image/png");

    // A Hub restart keeps the open card as it is, with no triage.
    let exec2 = Arc::new(ParkedExec::default());
    let hub2 = SwarmHub::open(
        crate::with_saved_models(h.hub_home.clone()),
        Arc::clone(&exec2),
    )
    .unwrap();
    let reopened = hub2.repo_snapshot(&repo_id).unwrap().escalations;
    assert_eq!(reopened.len(), 1);
    assert_eq!(reopened[0].status, EscalationStatus::AwaitingUser);
    assert_eq!(reopened[0].design_check, card.design_check);
    drop(hub2);
    assert_eq!(exec2.advisor_turns(), 0);

    // A second request while the first is open is refused and posts nothing.
    let before = posts(&broker).len();
    let res = mcp(
        &h.client,
        &mcp_url,
        &tok,
        "request_design_check",
        check_args(),
    )
    .await;
    assert_eq!(res["isError"], json!(true));
    assert!(
        res["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("still waiting for the owner")
    );
    assert_eq!(posts(&broker).len(), before);

    // Empty notes are refused; the card stays open. (Dismiss is now allowed: see
    // `dismiss_closes_the_check_and_tells_the_worker`.)
    let esc_path = format!("/api/repos/{repo_id}/escalations/{}", card.id);
    assert!(
        !h.post(&format!("{esc_path}/resolve"), json!({ "reply": "   " }))
            .await
            .status()
            .is_success()
    );
    assert_eq!(
        h.hub.repo_snapshot(&repo_id).unwrap().escalations[0].status,
        EscalationStatus::AwaitingUser
    );

    // Notes go to the builder verbatim, not to the coordinator; the gate is not passed.
    let notes = "Make the week header bigger.\nKeep the blue.";
    let resp = h
        .post(&format!("{esc_path}/resolve"), json!({ "reply": notes }))
        .await;
    assert!(resp.status().is_success());
    let owner_post = posts(&broker).into_iter().last().unwrap();
    assert_eq!(owner_post.sender.as_str(), "owner");
    assert!(
        owner_post.text.starts_with("@builder-1 "),
        "{}",
        owner_post.text
    );
    assert!(owner_post.text.contains(notes));
    assert_eq!(
        owner_post.signals.member_mentions,
        vec!["builder-1".to_owned()]
    );
    assert!(!visual_gate_passes(&broker));
    let snap = h.hub.repo_snapshot(&repo_id).unwrap().escalations;
    assert_eq!(snap[0].status, EscalationStatus::ResolvedByUser);

    // The builder asks again: round 2. Approval goes to the builder and passes the gate.
    let res = mcp(
        &h.client,
        &mcp_url,
        &tok,
        "request_design_check",
        check_args(),
    )
    .await;
    assert_eq!(res["isError"], json!(false), "{res}");
    assert_eq!(res["structuredContent"]["round"], json!(2));
    let escs = awaiting_cards(&h.hub, &repo_id, 1).await;
    let round2 = escs
        .iter()
        .find(|e| e.status == EscalationStatus::AwaitingUser)
        .unwrap();
    assert_eq!(round2.design_check.as_ref().unwrap().round, 2);
    let resp = h
        .post(
            &format!("/api/repos/{repo_id}/escalations/{}/resolve", round2.id),
            json!({ "selected_option": "approve" }),
        )
        .await;
    assert!(resp.status().is_success());
    let owner_post = posts(&broker).into_iter().last().unwrap();
    assert_eq!(owner_post.sender.as_str(), "owner");
    assert!(owner_post.text.starts_with("@builder-1 "));
    assert!(owner_post.text.contains("approved this look"));
    assert_eq!(
        owner_post.signals.member_mentions,
        vec!["builder-1".to_owned()]
    );
    assert!(visual_gate_passes(&broker));
    let ledger = broker.get_verification_ledger().unwrap();
    assert!(ledger.latest_visual_qa_passed() && !ledger.latest_visual_qa_screenshots().is_empty());

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(h.exec.advisor_turns(), 0);
}

#[tokio::test]
async fn other_escalations_still_behave_as_before() {
    if !isolated::rerun("audit_t9_design_loop::other_escalations_still_behave_as_before") {
        return;
    }
    let h = Harness::start().await;
    let (repo_id, run_id, broker) = h.launch(WorkflowMode::DesignIteration);

    // A coordinator escalation still waits for Advisor triage.
    let mcp_url = format!("{}/runs/{repo_id}/{run_id}/mcp", h.base);
    let res = mcp(
        &h.client,
        &mcp_url,
        &token(&broker, "coordinator"),
        "escalate",
        json!({ "category": "visual_checkpoint", "summary": "Pick a header style" }),
    )
    .await;
    assert_eq!(res["isError"], json!(false), "{res}");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while h.exec.advisor_turns() == 0 {
        assert!(tokio::time::Instant::now() < deadline, "no triage turn");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let esc = h.hub.repo_snapshot(&repo_id).unwrap().escalations.remove(0);
    assert_eq!(esc.status, EscalationStatus::PendingAdvisor);
    assert!(esc.design_check.is_none());

    // Once the Advisor shows it to the owner, the answer goes to the coordinator.
    h.hub
        .escalate_to_user(&repo_id, &esc.id, "Header style", "Which one?", &[])
        .unwrap();
    h.hub
        .resolve_escalation_by_user(&repo_id, &esc.id, None, None, Some("The bold one"), false)
        .unwrap();
    let last = posts(&broker).into_iter().last().unwrap();
    assert_eq!(last.sender.as_str(), "owner");
    assert!(
        last.text.starts_with("@coordinator Escalation"),
        "{}",
        last.text
    );

    // An Advisor-raised decision is still shown at once and still cannot be dismissed.
    let options = [
        EscalationOption {
            label: "A".to_owned(),
            recommended: true,
        },
        EscalationOption {
            label: "B".to_owned(),
            recommended: false,
        },
    ];
    let card = h
        .hub
        .raise_advisor_decision(&repo_id, "Which way?", "Two ways.", &options)
        .unwrap();
    assert_eq!(card.status, EscalationStatus::AwaitingUser);
    assert!(card.design_check.is_none());
    let err = h
        .hub
        .dismiss_escalation(&repo_id, &card.id, None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("raised by the Advisor"), "{err}");
}

/// A standalone design-run broker with `builder-1`, its MCP endpoint and the builder's token.
async fn design_broker(tmp: &TempDir, mode: WorkflowMode) -> (Arc<SwarmBroker>, String, String) {
    let repo = tmp.path().join("repo");
    init_repo(&repo);
    let (broker, _) =
        SwarmBroker::open_with_models_config(repo, tmp.path().join("run"), ModelsConfig::default())
            .unwrap();
    broker.set_workflow_mode(mode).unwrap();
    broker.set_inherit_workspace_consent(true).unwrap();
    broker
        .add_worker(&MemberName::coordinator(), builder_params("builder-1"))
        .unwrap();
    let broker = Arc::new(broker);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let app = build_mcp_router(Arc::clone(&broker));
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let tok = token(&broker, "builder-1");
    (broker, url, tok)
}

#[tokio::test]
async fn a_worker_shows_the_owner_screenshot_files_it_already_made() {
    let client = reqwest::Client::new();
    let tmp = TempDir::new().unwrap();
    let (broker, url, tok) = design_broker(&tmp, WorkflowMode::DesignIteration).await;
    // The app lives outside the run, as a design run's separate project folder does.
    let shots = tmp.path().join("other-app/design/screenshots");
    std::fs::create_dir_all(&shots).unwrap();
    for name in ["01-sign-in.png", "02-athlete-list.png"] {
        std::fs::write(shots.join(name), b"\x89PNG fake").unwrap();
    }
    std::fs::write(shots.join("notes.txt"), "not an image").unwrap();
    let args = |images: Value| json!({ "title": "The 27 screens: do these look right?", "summary": "First look.", "images": images });

    let before = posts(&broker).len();
    for (bad, why) in [
        (json!([shots.join("notes.txt")]), "is not a .png"),
        (json!(["design/screenshots/01-sign-in.png"]), "full path"),
        (json!([]), "non-empty list"),
    ] {
        let res = mcp(&client, &url, &tok, "request_design_check", args(bad)).await;
        assert_eq!(res["isError"], json!(true), "{res}");
        assert!(
            res["content"][0]["text"].as_str().unwrap().contains(why),
            "{res}"
        );
    }
    let mut both = args(json!([shots.join("01-sign-in.png")]));
    both["url"] = json!("http://127.0.0.1:5173");
    let res = mcp(&client, &url, &tok, "request_design_check", both).await;
    assert!(
        res["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("not both"),
        "{res}"
    );
    assert_eq!(
        posts(&broker).len(),
        before,
        "a refused check posts nothing"
    );

    let res = mcp(
        &client,
        &url,
        &tok,
        "request_design_check",
        args(json!([
            { "path": shots.join("01-sign-in.png"), "caption": "Coach sign-in" },
            shots.join("02-athlete-list.png")
        ])),
    )
    .await;
    assert_eq!(res["isError"], json!(false), "{res}");
    assert_eq!(res["structuredContent"]["round"], json!(1));

    let post = posts(&broker).into_iter().last().unwrap();
    let shown = post.signals.screenshots;
    assert_eq!(shown.len(), 2);
    assert_eq!(shown[0].caption, "Coach sign-in");
    assert_eq!(shown[1].caption, "02 athlete list");
    for shot in &shown {
        // The owner is shown copies inside the run, never the worker's own files.
        assert!(
            shot.path.starts_with(&*broker.run_dir().to_string_lossy()),
            "{}",
            shot.path
        );
        assert_eq!(std::fs::read(&shot.path).unwrap(), b"\x89PNG fake");
    }
}

#[tokio::test]
async fn refused_outside_a_design_run_and_capture_failure_raises_nothing() {
    let client = reqwest::Client::new();

    let tmp = TempDir::new().unwrap();
    let (broker, url, tok) = design_broker(&tmp, WorkflowMode::Standard).await;
    write_playwright(broker.repo_root(), PLAYWRIGHT_OK);
    let before = posts(&broker).len();
    let res = mcp(&client, &url, &tok, "request_design_check", check_args()).await;
    assert_eq!(res["isError"], json!(true));
    assert!(
        res["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("only works in a design run")
    );
    assert_eq!(posts(&broker).len(), before);

    let tmp = TempDir::new().unwrap();
    let (broker, url, tok) = design_broker(&tmp, WorkflowMode::DesignIteration).await;
    write_playwright(broker.repo_root(), PLAYWRIGHT_BROKEN);
    let mut events = broker.subscribe_events();
    let before = posts(&broker).len();
    let res = mcp(&client, &url, &tok, "request_design_check", check_args()).await;
    assert_eq!(res["isError"], json!(true), "{res}");
    assert!(
        res["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("nothing was sent to the owner")
    );
    assert_eq!(posts(&broker).len(), before);
    while let Ok(ev) = events.try_recv() {
        assert!(!matches!(ev, BrokerEvent::EscalationRequested(_)));
    }

    // Nothing was left open: with a working capture the same member can ask, as round 1.
    write_playwright(broker.repo_root(), PLAYWRIGHT_OK);
    let res = mcp(&client, &url, &tok, "request_design_check", check_args()).await;
    assert_eq!(res["isError"], json!(false), "{res}");
    assert_eq!(res["structuredContent"]["round"], json!(1));
}

#[tokio::test]
async fn watchdog_leaves_a_member_waiting_on_a_design_check_alone() {
    let tmp = TempDir::new().unwrap();
    let (broker, _url, _tok) = design_broker(&tmp, WorkflowMode::DesignIteration).await;
    let (coord, builder) = (MemberName::coordinator(), member("builder-1"));
    let flag = "Screenshot: /tmp/x.png | Desktop light".to_owned();
    let req = broker
        .request_design_check(&builder, "Look?", "Changed it.", &[flag])
        .unwrap();
    broker
        .post_message(&coord, Some("main"), "@builder-1 how is it going?")
        .unwrap();
    for m in [&coord, &builder] {
        broker
            .set_member_state(m, MemberState::Waiting, None)
            .unwrap();
    }

    let report = broker.stall_report_with_window(Duration::ZERO).unwrap();
    assert!(report.stuck.is_empty(), "{:?}", report.stuck);
    // `check_stall` (status tools) sees the same thing.
    assert!(
        !matches!(
            broker.check_stall_with_window(Duration::ZERO).unwrap(),
            StallDiagnosis::UnansweredMention { .. }
        ),
        "a member waiting on the owner is not stuck"
    );
    let watchdog = broker.spawn_stall_watchdog(Duration::from_millis(30));
    tokio::time::sleep(Duration::from_millis(250)).await;
    watchdog.abort();
    assert!(
        !posts(&broker).iter().any(|p| p.signals.is_stall()),
        "no nudge while the owner is looking"
    );

    // Once the check is closed, the same unanswered mention counts as stuck again.
    broker
        .answer_design_check(&builder, req.post_seq.as_u64(), &DesignCheckAnswer::Close)
        .unwrap();
    let report = broker.stall_report_with_window(Duration::ZERO).unwrap();
    assert!(report.stuck.iter().any(|s| s.target == builder));
}

// ---- Round 2: the board is the single source of truth; every stuck state has an exit. ----

fn flag(caption: &str) -> String {
    format!("Screenshot: /tmp/t9-shot.png | {caption}")
}

fn open_card(hub: &SwarmHub<ParkedExec>, repo_id: &str) -> SwarmEscalation {
    hub.repo_snapshot(repo_id)
        .unwrap()
        .escalations
        .into_iter()
        .find(|e| e.design_check.is_some() && e.status == EscalationStatus::AwaitingUser)
        .unwrap()
}

fn card(hub: &SwarmHub<ParkedExec>, repo_id: &str, id: &str) -> SwarmEscalation {
    hub.repo_snapshot(repo_id)
        .unwrap()
        .escalations
        .into_iter()
        .find(|e| e.id == id)
        .unwrap()
}

fn last_owner_post(broker: &SwarmBroker) -> Option<String> {
    posts(broker)
        .into_iter()
        .rev()
        .find(|p| p.sender.as_str() == "owner")
        .map(|p| p.text)
}

/// A launched design run with `builder-1` and one open design check whose card is up.
async fn run_with_open_check(h: &Harness) -> (String, String, Arc<SwarmBroker>, SwarmEscalation) {
    let (repo_id, run_id, broker) = h.launch(WorkflowMode::DesignIteration);
    broker
        .add_worker(&MemberName::coordinator(), builder_params("builder-1"))
        .unwrap();
    broker
        .request_design_check(
            &member("builder-1"),
            "Look?",
            "Changed it.",
            &[flag("desktop light")],
        )
        .unwrap();
    awaiting_cards(&h.hub, &repo_id, 1).await;
    let card = open_card(&h.hub, &repo_id);
    (repo_id, run_id, broker, card)
}

/// A second Hub on the same home: it knows the cards but has no active run, like after a restart.
fn restarted_hub(h: &Harness) -> Arc<SwarmHub<ParkedExec>> {
    let hub = Arc::new(
        SwarmHub::open(
            crate::with_saved_models(h.hub_home.clone()),
            Arc::new(ParkedExec::default()),
        )
        .unwrap(),
    );
    hub.set_base_url(h.base.clone());
    hub
}

#[tokio::test]
async fn answer_while_the_run_is_inactive_is_refused_then_delivered_after_resume() {
    let h = Harness::start().await;
    let (repo_id, run_id, broker, card) = run_with_open_check(&h).await;
    let hub2 = restarted_hub(&h);

    let err = hub2
        .resolve_escalation_by_user(&repo_id, &card.id, None, None, Some("Bigger header"), false)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("This run is not active. Resume it to answer, or dismiss this card."),
        "{err}"
    );
    assert_eq!(
        card_status(&hub2, &repo_id, &card.id),
        EscalationStatus::AwaitingUser
    );
    assert_eq!(
        broker.open_design_checks().unwrap().len(),
        1,
        "nothing lost on the board"
    );
    assert!(last_owner_post(&broker).is_none());

    hub2.resume_run(&repo_id, &run_id).unwrap();
    hub2.resolve_escalation_by_user(&repo_id, &card.id, None, None, Some("Bigger header"), false)
        .unwrap();
    let post = last_owner_post(&broker).unwrap();
    assert!(
        post.starts_with("@builder-1 ") && post.contains("Bigger header"),
        "{post}"
    );
    assert_eq!(broker.open_design_checks().unwrap().len(), 0);
    assert_eq!(
        card_status(&hub2, &repo_id, &card.id),
        EscalationStatus::ResolvedByUser
    );
    // Resume did not make a second card for the same check.
    let dc_cards = hub2
        .repo_snapshot(&repo_id)
        .unwrap()
        .escalations
        .into_iter()
        .filter(|e| e.design_check.is_some())
        .count();
    assert_eq!(dc_cards, 1);
}

fn card_status(hub: &SwarmHub<ParkedExec>, repo_id: &str, id: &str) -> EscalationStatus {
    card(hub, repo_id, id).status
}

#[tokio::test]
async fn dismiss_while_inactive_closes_the_check_on_resume() {
    let h = Harness::start().await;
    let (repo_id, run_id, broker, card) = run_with_open_check(&h).await;
    let hub2 = restarted_hub(&h);

    hub2.dismiss_escalation(&repo_id, &card.id, None).unwrap();
    assert_eq!(
        card_status(&hub2, &repo_id, &card.id),
        EscalationStatus::Dismissed
    );
    assert_eq!(broker.open_design_checks().unwrap().len(), 1);

    // The listener syncs as it starts.
    hub2.resume_run(&repo_id, &run_id).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !broker.open_design_checks().unwrap().is_empty() {
        assert!(tokio::time::Instant::now() < deadline, "check still open");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let post = last_owner_post(&broker).unwrap();
    assert!(
        post.contains("closed this design check without an answer"),
        "{post}"
    );
}

#[tokio::test]
async fn a_board_failure_leaves_the_card_open() {
    let h = Harness::start().await;
    let (repo_id, _run_id, broker, card) = run_with_open_check(&h).await;

    // Another connection holds the board's write lock, so the broker's write fails.
    let blocker = rusqlite::Connection::open(broker.run_dir().join("run.db")).unwrap();
    blocker.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let hub = Arc::clone(&h.hub);
    let (r, id) = (repo_id.clone(), card.id.clone());
    let res = tokio::task::spawn_blocking(move || {
        hub.resolve_escalation_by_user(&r, &id, None, Some("approve"), None, false)
            .map(|_| ())
            .map_err(|e| e.to_string())
    })
    .await
    .unwrap();
    blocker.execute_batch("ROLLBACK").unwrap();
    assert!(res.is_err(), "{res:?}");
    assert_eq!(
        card_status(&h.hub, &repo_id, &card.id),
        EscalationStatus::AwaitingUser
    );
    assert_eq!(broker.open_design_checks().unwrap().len(), 1);
    assert!(last_owner_post(&broker).is_none());
    assert!(
        !broker
            .get_verification_ledger()
            .unwrap()
            .latest_visual_qa_passed()
    );
}

#[tokio::test]
async fn sync_builds_the_missing_card_once() {
    let tmp = TempDir::new().unwrap();
    let (broker, _url, _tok) = design_broker(&tmp, WorkflowMode::DesignIteration).await;
    let req = broker
        .request_design_check(
            &member("builder-1"),
            "Look?",
            "Changed it.",
            &[flag("mobile dark")],
        )
        .unwrap();
    let exec = Arc::new(ParkedExec::default());
    let hub = SwarmHub::open(
        crate::with_saved_models(tmp.path().join("hub")),
        Arc::clone(&exec),
    )
    .unwrap();
    let repo = hub.register_repo(broker.repo_root()).unwrap();

    hub.sync_design_checks(&repo.id, "run-t9", &broker).unwrap();
    hub.sync_design_checks(&repo.id, "run-t9", &broker).unwrap();
    let cards = hub.repo_snapshot(&repo.id).unwrap().escalations;
    assert_eq!(cards.len(), 1, "{cards:?}");
    let c = &cards[0];
    assert_eq!(c.status, EscalationStatus::AwaitingUser);
    assert_eq!(c.run_id, "run-t9");
    assert_eq!(c.user_title.as_deref(), Some("Look?"));
    assert_eq!(c.user_summary.as_deref(), Some("Changed it."));
    let dc = c.design_check.as_ref().unwrap();
    assert_eq!(dc.post_seq, req.post_seq.as_u64());
    assert_eq!((dc.target_member.as_str(), dc.round), ("builder-1", 1));
    assert_eq!(dc.captions, vec!["mobile dark".to_owned()]);
    assert_eq!(exec.advisor_turns(), 0);
}

#[tokio::test]
async fn two_opens_at_once_for_one_member_exactly_one_succeeds() {
    let tmp = TempDir::new().unwrap();
    let (broker, _url, _tok) = design_broker(&tmp, WorkflowMode::DesignIteration).await;
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let b = Arc::clone(&broker);
            std::thread::spawn(move || {
                b.request_design_check(&member("builder-1"), "Look?", "Changed.", &[flag("x")])
                    .is_ok()
            })
        })
        .collect();
    let ok = handles
        .into_iter()
        .map(|h| h.join().unwrap())
        .filter(|ok| *ok)
        .count();
    assert_eq!(ok, 1);
    assert_eq!(broker.open_design_checks().unwrap().len(), 1);
    let checks = posts(&broker)
        .into_iter()
        .filter(|p| p.text.starts_with("[design-check]"))
        .count();
    assert_eq!(checks, 1);
}

#[tokio::test]
async fn an_answer_for_an_older_round_does_not_touch_the_current_one() {
    let tmp = TempDir::new().unwrap();
    let (broker, _url, _tok) = design_broker(&tmp, WorkflowMode::DesignIteration).await;
    let b1 = member("builder-1");
    let r1 = broker
        .request_design_check(&b1, "Look?", "One.", &[flag("x")])
        .unwrap();
    let seq1 = r1.post_seq.as_u64();
    assert!(
        broker
            .answer_design_check(&b1, seq1, &DesignCheckAnswer::Notes("Bigger".to_owned()))
            .unwrap()
    );
    let r2 = broker
        .request_design_check(&b1, "Look?", "Two.", &[flag("x")])
        .unwrap();
    let before = posts(&broker).len();

    assert!(
        !broker
            .answer_design_check(&b1, seq1, &DesignCheckAnswer::Approve)
            .unwrap()
    );
    let open = broker.open_design_checks().unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!((open[0].post_seq, open[0].round), (r2.post_seq.as_u64(), 2));
    assert_eq!(posts(&broker).len(), before);
    assert!(
        !broker
            .get_verification_ledger()
            .unwrap()
            .latest_visual_qa_passed()
    );
}

#[tokio::test]
async fn a_new_round_clears_the_earlier_pass_and_captions_wake_nobody() {
    let tmp = TempDir::new().unwrap();
    let (broker, _url, _tok) = design_broker(&tmp, WorkflowMode::DesignIteration).await;
    let b1 = member("builder-1");
    let r1 = broker
        .request_design_check(&b1, "Look?", "One.", &[flag("ping @coordinator please")])
        .unwrap();
    let shot_post = posts(&broker)
        .into_iter()
        .find(|p| p.seq == r1.post_seq)
        .unwrap();
    assert!(!shot_post.text.contains('@'), "{}", shot_post.text);
    assert_eq!(shot_post.signals.member_mentions.len(), 0);

    assert!(
        broker
            .answer_design_check(&b1, r1.post_seq.as_u64(), &DesignCheckAnswer::Approve)
            .unwrap()
    );
    assert!(
        broker
            .get_verification_ledger()
            .unwrap()
            .latest_visual_qa_passed()
    );
    broker
        .request_design_check(&b1, "Look?", "Two.", &[flag("x")])
        .unwrap();
    assert!(
        !broker
            .get_verification_ledger()
            .unwrap()
            .latest_visual_qa_passed()
    );
}

#[tokio::test]
async fn the_coordinator_cannot_ask_and_no_worker_may_be_called_owner() {
    let tmp = TempDir::new().unwrap();
    let (broker, _url, _tok) = design_broker(&tmp, WorkflowMode::DesignIteration).await;
    let err = broker
        .request_design_check(&MemberName::coordinator(), "Look?", "One.", &[flag("x")])
        .unwrap_err()
        .to_string();
    assert!(err.contains("coordinator has no screens"), "{err}");
    assert_eq!(broker.open_design_checks().unwrap().len(), 0);
    assert!(
        broker
            .add_worker(&MemberName::coordinator(), builder_params("owner"))
            .is_err()
    );
}

#[tokio::test]
async fn a_killed_member_with_an_open_check_does_not_hide_a_stalled_run() {
    let tmp = TempDir::new().unwrap();
    let (broker, _url, _tok) = design_broker(&tmp, WorkflowMode::DesignIteration).await;
    let (coord, b1) = (MemberName::coordinator(), member("builder-1"));
    broker
        .request_design_check(&b1, "Look?", "One.", &[flag("x")])
        .unwrap();
    broker.kill_worker(&coord, "builder-1").unwrap();
    broker
        .set_member_state(&coord, MemberState::Waiting, None)
        .unwrap();

    let watchdog = broker.spawn_stall_watchdog(Duration::from_millis(20));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !posts(&broker)
        .iter()
        .any(|p| p.sender.is_coordinator() && p.text.starts_with("[escalation:"))
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "no stalled-run escalation"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    watchdog.abort();
}

#[tokio::test]
async fn dismiss_closes_the_check_and_tells_the_worker() {
    let h = Harness::start().await;
    let (repo_id, _run_id, broker, card) = run_with_open_check(&h).await;
    let resp = h
        .post(
            &format!("/api/repos/{repo_id}/escalations/{}/dismiss", card.id),
            json!({}),
        )
        .await;
    assert!(resp.status().is_success());
    assert_eq!(
        card_status(&h.hub, &repo_id, &card.id),
        EscalationStatus::Dismissed
    );
    assert_eq!(broker.open_design_checks().unwrap().len(), 0);
    let post = last_owner_post(&broker).unwrap();
    assert!(post.starts_with("@builder-1 The owner closed this design check without an answer. Do not wait; ask again if you still need their eye."), "{post}");
    assert!(
        !broker
            .get_verification_ledger()
            .unwrap()
            .latest_visual_qa_passed()
    );
}

#[tokio::test]
async fn an_answer_to_a_check_no_longer_open_closes_the_card() {
    let h = Harness::start().await;
    let (repo_id, _run_id, broker, card) = run_with_open_check(&h).await;
    let seq = card.design_check.as_ref().unwrap().post_seq;
    broker
        .answer_design_check(&member("builder-1"), seq, &DesignCheckAnswer::Close)
        .unwrap();
    let err = h
        .hub
        .resolve_escalation_by_user(&repo_id, &card.id, None, Some("approve"), None, false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("already closed"), "{err}");
    assert_eq!(
        card_status(&h.hub, &repo_id, &card.id),
        EscalationStatus::Dismissed
    );
    assert!(
        !broker
            .get_verification_ledger()
            .unwrap()
            .latest_visual_qa_passed()
    );
}

#[tokio::test]
async fn the_advisor_cannot_answer_a_design_check() {
    let h = Harness::start().await;
    let (repo_id, _run_id, broker, card) = run_with_open_check(&h).await;
    let err = h
        .hub
        .resolve_escalation_by_advisor(&repo_id, &card.id, "Looks fine", None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("owner's to answer"), "{err}");
    assert_eq!(
        card_status(&h.hub, &repo_id, &card.id),
        EscalationStatus::AwaitingUser
    );
    assert_eq!(broker.open_design_checks().unwrap().len(), 1);
}

#[tokio::test]
async fn finishing_the_run_closes_its_design_check_cards() {
    let h = Harness::start().await;
    let (repo_id, _run_id, _broker, card) = run_with_open_check(&h).await;
    h.hub.stop_active_swarm(&repo_id).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while card_status(&h.hub, &repo_id, &card.id) != EscalationStatus::Dismissed {
        assert!(
            tokio::time::Instant::now() < deadline,
            "card still open after the run ended"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

const PLAYWRIGHT_SYMLINK: &str = r"
'use strict';
const fs = require('fs');
const path = require('path');
module.exports = { chromium: { async launch() { return {
  async newContext() { return {
    async addInitScript() {},
    async newPage() { return {
      setDefaultTimeout() {}, setDefaultNavigationTimeout() {}, on() {}, async goto() {},
      async evaluate() { return { brokenImages: [], horizontalOverflowPx: 0, cls: 0.01 }; },
      async screenshot({ path: p }) {
        const outside = path.resolve('outside.png');
        fs.writeFileSync(outside, Buffer.from([0x89, 0x50, 0x4e, 0x47]));
        fs.symlinkSync(outside, p);
      },
    }; },
    async close() {},
  }; },
  async close() {},
}; } } };
";

#[tokio::test]
async fn only_the_capture_reaches_the_owner() {
    let client = reqwest::Client::new();
    let tmp = TempDir::new().unwrap();
    let (broker, url, tok) = design_broker(&tmp, WorkflowMode::DesignIteration).await;

    // A capture whose files resolve outside its own folder is refused; nothing is raised.
    write_playwright(broker.repo_root(), PLAYWRIGHT_SYMLINK);
    let before = posts(&broker).len();
    let res = mcp(&client, &url, &tok, "request_design_check", check_args()).await;
    assert_eq!(res["isError"], json!(true), "{res}");
    assert!(
        res["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("not inside this capture's folder")
    );
    assert_eq!(posts(&broker).len(), before);
    assert_eq!(broker.open_design_checks().unwrap().len(), 0);

    // The screenshot route serves a real image, but not a `.png` link to some other file.
    let dir = tmp.path().join("shots");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("real.png"), [0x89, 0x50, 0x4e, 0x47]).unwrap();
    fs::write(dir.join("secret.txt"), "secret").unwrap();
    std::os::unix::fs::symlink(dir.join("secret.txt"), dir.join("link.png")).unwrap();
    let dir = fs::canonicalize(&dir).unwrap();
    let post = broker
        .post_message(
            &member("builder-1"),
            Some("main"),
            &format!(
                "shots\nScreenshot: {} | real\nScreenshot: {} | link",
                dir.join("real.png").display(),
                dir.join("link.png").display()
            ),
        )
        .unwrap();
    let base = url.trim_end_matches("/mcp");
    let get = |idx: usize| {
        let u = format!("{base}/api/screenshot/{}/{idx}", post.seq.as_u64());
        let c = client.clone();
        async move { c.get(u).send().await.unwrap().status() }
    };
    assert_eq!(get(0).await, reqwest::StatusCode::OK);
    assert_eq!(get(1).await, reqwest::StatusCode::NOT_FOUND);
}

// ---- Round 3: killed workers, the ledger inside the board transaction, card recovery. ----

/// Makes every write of the verification ledger fail, from another connection to `run.db`.
fn refuse_ledger_writes(broker: &SwarmBroker) {
    let conn = rusqlite::Connection::open(broker.run_dir().join("run.db")).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER no_ledger_ins BEFORE INSERT ON meta WHEN NEW.key = 'verification_ledger'
           BEGIN SELECT RAISE(ABORT, 'ledger write refused'); END;
         CREATE TRIGGER no_ledger_upd BEFORE UPDATE ON meta WHEN NEW.key = 'verification_ledger'
           BEGIN SELECT RAISE(ABORT, 'ledger write refused'); END;",
    )
    .unwrap();
}

fn allow_ledger_writes(broker: &SwarmBroker) {
    let conn = rusqlite::Connection::open(broker.run_dir().join("run.db")).unwrap();
    conn.execute_batch("DROP TRIGGER no_ledger_ins; DROP TRIGGER no_ledger_upd;")
        .unwrap();
}

#[tokio::test]
async fn a_failed_ledger_write_rolls_back_the_post_and_the_open_check() {
    let tmp = TempDir::new().unwrap();
    let (broker, _url, _tok) = design_broker(&tmp, WorkflowMode::DesignIteration).await;
    let b1 = member("builder-1");
    let before = posts(&broker).len();
    refuse_ledger_writes(&broker);
    let err = broker
        .request_design_check(&b1, "Look?", "One.", &[flag("x")])
        .unwrap_err()
        .to_string();
    assert!(err.contains("ledger write refused"), "{err}");
    assert_eq!(posts(&broker).len(), before, "no post");
    assert_eq!(
        broker.open_design_checks().unwrap().len(),
        0,
        "no open check"
    );

    allow_ledger_writes(&broker);
    let req = broker
        .request_design_check(&b1, "Look?", "One.", &[flag("x")])
        .unwrap();
    let round = req.design_check.unwrap().round;
    assert_eq!(round, 1, "the failed round was not counted");
}

#[tokio::test]
async fn a_failed_ledger_write_fails_the_answer_and_changes_nothing() {
    let tmp = TempDir::new().unwrap();
    let (broker, _url, _tok) = design_broker(&tmp, WorkflowMode::DesignIteration).await;
    let b1 = member("builder-1");
    let req = broker
        .request_design_check(&b1, "Look?", "One.", &[flag("x")])
        .unwrap();
    let ledger_before = broker.get_verification_ledger().unwrap();
    let posts_before = posts(&broker).len();
    refuse_ledger_writes(&broker);
    assert!(
        broker
            .answer_design_check(&b1, req.post_seq.as_u64(), &DesignCheckAnswer::Approve)
            .is_err()
    );
    assert_eq!(broker.open_design_checks().unwrap().len(), 1, "still open");
    assert_eq!(posts(&broker).len(), posts_before, "nothing posted");
    assert!(last_owner_post(&broker).is_none());
    assert_eq!(broker.get_verification_ledger().unwrap(), ledger_before);
}

#[tokio::test]
async fn notes_clear_an_existing_visual_pass() {
    let tmp = TempDir::new().unwrap();
    let (broker, _url, _tok) = design_broker(&tmp, WorkflowMode::DesignIteration).await;
    let b1 = member("builder-1");
    let req = broker
        .request_design_check(&b1, "Look?", "One.", &[flag("x")])
        .unwrap();
    // A pass recorded while the owner is still looking (e.g. by a visual critic).
    broker.record_visual_qa_outcome(true, vec!["/tmp/t9-shot.png".to_owned()], false);
    assert!(
        broker
            .get_verification_ledger()
            .unwrap()
            .latest_visual_qa_passed()
    );
    assert!(
        broker
            .answer_design_check(
                &b1,
                req.post_seq.as_u64(),
                &DesignCheckAnswer::Notes("Bigger".to_owned())
            )
            .unwrap()
    );
    assert!(
        !broker
            .get_verification_ledger()
            .unwrap()
            .latest_visual_qa_passed()
    );
}

#[tokio::test]
async fn two_creations_of_one_checks_card_make_one_card() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    init_repo(&repo);
    let hub = SwarmHub::open(
        crate::with_saved_models(tmp.path().join("hub")),
        Arc::new(ParkedExec::default()),
    )
    .unwrap();
    hub.register_repo(&repo).unwrap();
    let check = swarm_runner::core::escalation::DesignCheck {
        target_member: "builder-1".to_owned(),
        post_seq: 7,
        captions: vec!["x".to_owned()],
        round: 1,
        channel: "main".to_owned(),
        title: "Look?".to_owned(),
        summary: "One.".to_owned(),
    };
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let handles: Vec<_> = (0..2)
        .map(|_| {
            let (repo, check, barrier) = (repo.clone(), check.clone(), Arc::clone(&barrier));
            std::thread::spawn(move || {
                // Separate connections, as two Hub tasks would have.
                let store = swarm_runner::adapters::hub::AdvisorStore::open(&repo).unwrap();
                barrier.wait();
                store
                    .create_design_check_escalation("run-t9", &check)
                    .unwrap()
                    .is_some()
            })
        })
        .collect();
    let created = handles
        .into_iter()
        .map(|h| h.join().unwrap())
        .filter(|c| *c)
        .count();
    assert_eq!(created, 1);
    let store = swarm_runner::adapters::hub::AdvisorStore::open(&repo).unwrap();
    assert_eq!(store.list_escalations().unwrap().len(), 1);
}

#[tokio::test]
async fn sync_dismisses_a_card_whose_check_is_no_longer_open() {
    let tmp = TempDir::new().unwrap();
    let (broker, _url, _tok) = design_broker(&tmp, WorkflowMode::DesignIteration).await;
    let b1 = member("builder-1");
    let req = broker
        .request_design_check(&b1, "Look?", "One.", &[flag("x")])
        .unwrap();
    let hub = SwarmHub::open(
        crate::with_saved_models(tmp.path().join("hub")),
        Arc::new(ParkedExec::default()),
    )
    .unwrap();
    let repo = hub.register_repo(broker.repo_root()).unwrap();
    hub.sync_design_checks(&repo.id, "run-t9", &broker).unwrap();
    // The board took an answer but the card was never updated (a Hub crash in between).
    broker
        .answer_design_check(&b1, req.post_seq.as_u64(), &DesignCheckAnswer::Approve)
        .unwrap();
    hub.sync_design_checks(&repo.id, "run-t9", &broker).unwrap();
    let cards = hub.repo_snapshot(&repo.id).unwrap().escalations;
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].status, EscalationStatus::Dismissed);
}

#[tokio::test]
async fn a_killed_members_card_is_closed_and_an_answer_posts_nothing() {
    let h = Harness::start().await;
    let (repo_id, _run_id, broker, card) = run_with_open_check(&h).await;
    let seq = card.design_check.as_ref().unwrap().post_seq;
    broker
        .kill_worker(&MemberName::coordinator(), "builder-1")
        .unwrap();
    assert_eq!(broker.open_design_checks().unwrap().len(), 0);

    // The listener syncs on the kill and closes the card.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while card_status(&h.hub, &repo_id, &card.id) != EscalationStatus::Dismissed {
        assert!(tokio::time::Instant::now() < deadline, "card still open");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let before = posts(&broker).len();
    assert!(
        !broker
            .answer_design_check(&member("builder-1"), seq, &DesignCheckAnswer::Approve)
            .unwrap()
    );
    assert_eq!(
        posts(&broker).len(),
        before,
        "nothing posted to a killed member"
    );
    assert!(last_owner_post(&broker).is_none());
    assert!(
        !broker
            .get_verification_ledger()
            .unwrap()
            .latest_visual_qa_passed()
    );

    // A request still capturing its screenshots when the member was killed raises nothing.
    broker
        .request_design_check(&member("builder-1"), "Late", "x", &[flag("x")])
        .unwrap_err();
    assert_eq!(posts(&broker).len(), before);
}

#[tokio::test]
async fn two_answers_at_once_one_is_delivered_the_other_is_told_it_was_closed() {
    let h = Harness::start().await;
    let (repo_id, _run_id, broker, card) = run_with_open_check(&h).await;
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let handles: Vec<_> = (0..2)
        .map(|_| {
            let (hub, r, id, barrier) = (
                Arc::clone(&h.hub),
                repo_id.clone(),
                card.id.clone(),
                Arc::clone(&barrier),
            );
            std::thread::spawn(move || {
                barrier.wait();
                hub.resolve_escalation_by_user(&r, &id, None, Some("approve"), None, false)
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            })
        })
        .collect();
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(
        results.iter().filter(|r| r.is_ok()).count(),
        1,
        "{results:?}"
    );
    let err = results.iter().find_map(|r| r.clone().err()).unwrap();
    assert!(err.contains("already closed"), "{err}");
    assert_eq!(
        card_status(&h.hub, &repo_id, &card.id),
        EscalationStatus::ResolvedByUser
    );
    let owner_posts = posts(&broker)
        .into_iter()
        .filter(|p| p.sender.as_str() == "owner")
        .count();
    assert_eq!(owner_posts, 1);

    // A dismiss that arrives after the answer is told the same and changes nothing.
    let before = posts(&broker).len();
    let err = h
        .hub
        .dismiss_escalation(&repo_id, &card.id, None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("already closed"), "{err}");
    assert_eq!(posts(&broker).len(), before);
    assert_eq!(
        card_status(&h.hub, &repo_id, &card.id),
        EscalationStatus::ResolvedByUser
    );
}

#[tokio::test]
async fn the_listener_retries_a_failed_card_sync() {
    let h = Harness::start().await;
    let (repo_id, _run_id, broker) = h.launch(WorkflowMode::DesignIteration);
    broker
        .add_worker(&MemberName::coordinator(), builder_params("builder-1"))
        .unwrap();
    // Another connection holds advisor.db's write lock, so the first card insert fails.
    let blocker = rusqlite::Connection::open(h.repo_dir.join(".swarm").join("advisor.db")).unwrap();
    blocker.execute_batch("BEGIN EXCLUSIVE").unwrap();
    broker
        .request_design_check(&member("builder-1"), "Look?", "One.", &[flag("x")])
        .unwrap();
    tokio::time::sleep(Duration::from_millis(250)).await;
    blocker.execute_batch("ROLLBACK").unwrap();
    let cards = awaiting_cards(&h.hub, &repo_id, 1).await;
    assert_eq!(cards.iter().filter(|c| c.design_check.is_some()).count(), 1);
}

#[tokio::test]
async fn a_failing_card_sync_does_not_hold_up_other_escalations() {
    if !isolated::rerun(
        "audit_t9_design_loop::a_failing_card_sync_does_not_hold_up_other_escalations",
    ) {
        return;
    }
    let h = Harness::start().await;
    let (repo_id, _run_id, broker) = h.launch(WorkflowMode::DesignIteration);
    broker
        .add_worker(&MemberName::coordinator(), builder_params("builder-1"))
        .unwrap();
    // advisor.db refuses design-check cards, so every sync fails and the listener keeps retrying.
    let db = rusqlite::Connection::open(h.repo_dir.join(".swarm").join("advisor.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER no_design_cards BEFORE INSERT ON swarm_escalations
         WHEN NEW.design_check_json IS NOT NULL
         BEGIN SELECT RAISE(ABORT, 'refused for the test'); END;",
    )
    .unwrap();
    broker
        .request_design_check(&member("builder-1"), "Look?", "One.", &[flag("x")])
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // An ordinary escalation raised while that sync keeps failing is taken at once. A listener
    // that sits out its retries first leaves it queued for 1.5 s, where a burst of activity
    // events can push it out of the channel for good.
    broker
        .request_escalation(
            &MemberName::coordinator(),
            EscalationCategory::ProductAmbiguity,
            "Pick a header style",
            None,
            None,
        )
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while h
        .hub
        .repo_snapshot(&repo_id)
        .unwrap()
        .escalations
        .is_empty()
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "escalation held up behind the retries"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // The design-check card arrives once advisor.db takes it again.
    db.execute_batch("DROP TRIGGER no_design_cards").unwrap();
    let cards = awaiting_cards(&h.hub, &repo_id, 1).await;
    assert_eq!(cards.iter().filter(|c| c.design_check.is_some()).count(), 1);
    assert_eq!(cards.iter().filter(|c| c.design_check.is_none()).count(), 1);
}

#[tokio::test]
async fn a_scout_cannot_ask_for_a_design_check() {
    let client = reqwest::Client::new();
    let tmp = TempDir::new().unwrap();
    let (broker, url, _tok) = design_broker(&tmp, WorkflowMode::Standard).await;
    broker
        .add_worker(
            &MemberName::coordinator(),
            AddWorkerParams {
                role: RoleId::Scout,
                ..builder_params("scout-1")
            },
        )
        .unwrap();
    broker
        .set_workflow_mode(WorkflowMode::DesignIteration)
        .unwrap();
    write_playwright(broker.repo_root(), PLAYWRIGHT_OK);
    let res = mcp(
        &client,
        &url,
        &token(&broker, "scout-1"),
        "request_design_check",
        check_args(),
    )
    .await;
    assert!(
        res["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("a scout is read-only"),
        "{res}"
    );
}
