//! Shared live Hub & git repository harness for T2 stateful tests.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;

use swarm_runner::adapters::broker::SwarmBroker;
use swarm_runner::adapters::config::save_global_models_config;
use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::hub::SwarmHub;
use swarm_runner::adapters::hub_web::build_hub_router;
use swarm_runner::core::providers::ModelsConfig;
use swarm_runner::core::types::{MemberName, Seq, SwarmPlan};

pub(crate) fn init_git_repo(dir: &Path) {
    std::fs::create_dir_all(dir).expect("mkdir repo");
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "pdd@test.local"][..],
        &["config", "user.name", "PDD Test"][..],
    ] {
        let st = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git init");
        assert!(st.success());
    }
    std::fs::write(dir.join("README.md"), "# mid-run add ticket test\n").expect("write readme");
    for args in [&["add", "."][..], &["commit", "-q", "-m", "init"][..]] {
        let st = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git commit");
        assert!(st.success());
    }
}

#[derive(Debug, Default)]
pub(crate) struct NoopExec {
    recorded: Mutex<Vec<TurnRequest>>,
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
                session_id: Some("coord-mid-run".to_owned()),
                final_text: "end_turn".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

pub(crate) struct MidRunHarness {
    pub(crate) _tmp: TempDir,
    pub(crate) hub_home: PathBuf,
    pub(crate) repo_dir: PathBuf,
    pub(crate) hub: Arc<SwarmHub<NoopExec>>,
    pub(crate) exec: Arc<NoopExec>,
    pub(crate) base_url: String,
    pub(crate) client: reqwest::Client,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for MidRunHarness {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl MidRunHarness {
    pub(crate) async fn start() -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let hub_home = tmp.path().join("hub-home");
        let repo_dir = tmp.path().join("repo-midrun");
        init_git_repo(&repo_dir);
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

    pub(crate) async fn register(&self) -> String {
        let r = self
            .client
            .post(self.url("/api/repos"))
            .json(&json!({ "path": self.repo_dir }))
            .send()
            .await
            .expect("register");
        assert_eq!(r.status(), 200);
        let v: Value = r.json().await.expect("json");
        v["id"].as_str().expect("id").to_owned()
    }

    pub(crate) async fn wait_coordinator_turns(&self, min_turns: usize) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while self.exec.coordinator_turns() < min_turns {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for coordinator turns >= {min_turns}"
            );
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

pub(crate) fn read_plan(run_dir: &str) -> SwarmPlan {
    let raw = std::fs::read(PathBuf::from(run_dir).join("plan.json")).expect("read plan.json");
    serde_json::from_slice(&raw).expect("parse plan.json")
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
    broker
        .read_board(&MemberName::coordinator(), Seq::ZERO, Some("main"), 500)
        .expect("read main")
        .len()
}
