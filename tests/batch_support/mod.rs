//! Shared helpers and proptest generators for `pdd_every_launch_is_batch` and `pdd_add_ticket_mid_run`.

#![allow(
    dead_code,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "shared test harness helpers across multiple integration test binaries"
)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use proptest::prelude::*;
use serde_json::{Value, json};
use tempfile::TempDir;

use swarm_runner::adapters::broker::{AddWorkerParams, AddedWorker, SwarmBroker};
use swarm_runner::adapters::config::save_global_models_config;
use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::hub::SwarmHub;
use swarm_runner::adapters::hub_web::build_hub_router;
use swarm_runner::core::advisor::{BriefProposal, BriefStatus};
use swarm_runner::core::providers::ModelsConfig;
use swarm_runner::core::types::{
    MemberName, ProofTier, RoleId, Seq, SwarmPlan, WorkflowMode, WorkspaceMode,
};

pub(crate) fn git(dir: &Path, args: &[&str]) {
    let st = Command::new("git")
        .args([
            "-c",
            "user.name=PDD Test",
            "-c",
            "user.email=pdd@test.local",
        ])
        .args(args)
        .current_dir(dir)
        .status()
        .expect("run git");
    assert!(st.success(), "git {args:?} failed");
}

pub(crate) fn init_git_repo(dir: &Path) {
    std::fs::create_dir_all(dir).expect("mkdir repo");
    git(dir, &["init", "-q"]);
    std::fs::write(dir.join("README.md"), "# batch test\n").expect("write readme");
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", "init"]);
}

pub(crate) fn make_brief(
    id: &str,
    title: &str,
    goal: &str,
    decisions: Vec<String>,
    tier: ProofTier,
    mode: WorkflowMode,
    status: BriefStatus,
) -> BriefProposal {
    BriefProposal {
        id: id.to_owned(),
        title: title.to_owned(),
        goal: goal.to_owned(),
        locked_decisions: decisions,
        proof_tier: tier,
        workflow_mode: mode,
        benchmark_required: false,
        status,
        launched_run_id: None,
        created_at_utc: "2026-12-08T00:00:00Z".to_owned(),
    }
}

pub(crate) fn arb_tier() -> impl Strategy<Value = ProofTier> {
    prop_oneof![
        Just(ProofTier::Fast),
        Just(ProofTier::Standard),
        Just(ProofTier::Formal),
    ]
}

pub(crate) fn arb_mode() -> impl Strategy<Value = WorkflowMode> {
    prop_oneof![
        Just(WorkflowMode::Standard),
        Just(WorkflowMode::DesignIteration),
        Just(WorkflowMode::QuickFix),
    ]
}

pub(crate) fn arb_title() -> impl Strategy<Value = String> {
    prop_oneof![
        "[A-Za-z][A-Za-z0-9 _:/.-]{1,40}",
        "  [A-Za-z][A-Za-z0-9 -]{1,24}  ",
        "[!@#$%^&*()_+=\\[\\]{}|;:',.<>?/~` -]{2,18}",
        Just("🚀 日本語 タイトル ✨".to_owned()),
        "[A-Za-z0-9 ]{45,80}",
    ]
}

#[derive(Debug, Default)]
pub(crate) struct NoopExec {
    pub(crate) recorded: Mutex<Vec<TurnRequest>>,
}

impl NoopExec {
    pub(crate) fn coordinator_turns(&self) -> usize {
        self.recorded
            .lock()
            .expect("lock")
            .iter()
            .filter(|r| r.member.is_coordinator())
            .count()
    }
}

impl TurnExecutor for NoopExec {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_> {
        self.recorded.lock().expect("lock").push(req);
        Box::pin(async move {
            Ok(TurnOutcome {
                session_id: Some("coord-batch".to_owned()),
                final_text: "end_turn".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

pub(crate) struct BatchHubHarness {
    pub(crate) _tmp: TempDir,
    pub(crate) hub_home: PathBuf,
    pub(crate) repo_dir: PathBuf,
    pub(crate) repo_b: PathBuf,
    pub(crate) hub: Arc<SwarmHub<NoopExec>>,
    pub(crate) exec: Arc<NoopExec>,
    pub(crate) base_url: String,
    pub(crate) client: reqwest::Client,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for BatchHubHarness {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl BatchHubHarness {
    pub(crate) async fn start(two_repos: bool) -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let (hub_home, repo_dir, repo_b) = (
            tmp.path().join("hub-home"),
            tmp.path().join("repo-a"),
            tmp.path().join("repo-b"),
        );
        init_git_repo(&repo_dir);
        if two_repos {
            init_git_repo(&repo_b);
        }
        save_global_models_config(&hub_home, &ModelsConfig::default()).expect("save models");
        let exec = Arc::new(NoopExec::default());
        let hub = Arc::new(SwarmHub::open(hub_home.clone(), Arc::clone(&exec)).expect("open hub"));
        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("bind");
        let base_url = format!("http://{}", listener.local_addr().expect("addr"));
        hub.set_base_url(base_url.clone());
        let app = build_hub_router(Arc::clone(&hub));
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            _tmp: tmp,
            hub_home,
            repo_dir,
            repo_b,
            hub,
            exec,
            base_url,
            client: reqwest::Client::new(),
            server,
        }
    }

    pub(crate) fn url(&self, p: &str) -> String {
        format!("{}{p}", self.base_url)
    }

    pub(crate) async fn post(&self, path: &str, body: &Value) -> reqwest::Response {
        self.client
            .post(self.url(path))
            .json(body)
            .send()
            .await
            .expect("http post")
    }

    pub(crate) async fn register_path(&self, path: &Path) -> String {
        let r = self.post("/api/repos", &json!({ "path": path })).await;
        assert_eq!(r.status(), 200);
        r.json::<Value>().await.expect("json")["id"]
            .as_str()
            .expect("id")
            .to_owned()
    }

    pub(crate) fn brief(
        &self,
        repo_id: &str,
        title: &str,
        goal: &str,
        tier: ProofTier,
    ) -> BriefProposal {
        self.hub
            .create_brief_proposal(repo_id, title, goal, &[], tier)
            .expect("create brief")
    }

    pub(crate) async fn wait_coordinator_turns(&self, min_turns: usize) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while self.exec.coordinator_turns() < min_turns {
            assert!(tokio::time::Instant::now() < deadline, "coord turn timeout");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    pub(crate) async fn stop_and_wait(&self, repo_id: &str) {
        if !self.hub.has_active_swarm(repo_id) {
            return;
        }
        self.hub.stop_active_swarm(repo_id).expect("stop");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while self.hub.has_active_swarm(repo_id) {
            assert!(tokio::time::Instant::now() < deadline, "stop timeout");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}

pub(crate) fn add_worker(
    broker: &SwarmBroker,
    name: &str,
    role: RoleId,
    channel: &str,
    owned_paths: Vec<String>,
    ticket: Option<&str>,
) -> AddedWorker {
    broker
        .add_worker_on_ticket(
            &MemberName::coordinator(),
            AddWorkerParams {
                name: name.to_owned(),
                role,
                brief: format!("Work for {name}"),
                model: None,
                workspace: if role == RoleId::Builder {
                    WorkspaceMode::Share
                } else {
                    WorkspaceMode::Inherit
                },
                channels: vec![channel.to_owned()],
                fork: None,
                owned_paths,
            },
            ticket,
        )
        .expect("add worker")
}

pub(crate) fn read_plan(run_dir: &str) -> SwarmPlan {
    serde_json::from_slice(&std::fs::read(PathBuf::from(run_dir).join("plan.json")).expect("read"))
        .expect("parse plan.json")
}

pub(crate) fn channels_map(broker: &SwarmBroker) -> BTreeMap<String, String> {
    broker
        .list_channels()
        .expect("channels")
        .into_iter()
        .map(|c| (c.name.as_str().to_owned(), c.topic))
        .collect()
}

pub(crate) fn main_post_count(broker: &SwarmBroker) -> usize {
    let owner = MemberName::parse_any("owner").expect("owner");
    broker
        .read_board(&owner, Seq::ZERO, Some("main"), 500)
        .expect("read main")
        .len()
}
