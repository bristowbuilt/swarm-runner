//! Shared test harness for the #33 review-fixes PDD Contract suite.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tempfile::TempDir;

use swarm_runner::adapters::broker::{AddWorkerParams, SwarmBroker};
use swarm_runner::adapters::config::save_global_models_config;
use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::hub::{RunRecord, SwarmHub};
use swarm_runner::core::advisor::BriefProposal;
use swarm_runner::core::providers::ModelsConfig;
use swarm_runner::core::types::{
    MemberName, ProofTier, RoleId, SwarmPlan, WorkflowMode, WorkspaceMode,
};

pub(crate) fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=PDD Test",
            "-c",
            "user.email=pdd@test.local",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

pub(crate) fn init_git_repo(dir: &Path) {
    std::fs::create_dir_all(dir).expect("mkdir repo");
    git(dir, &["init", "-q"]);
    std::fs::write(dir.join("README.md"), "# pr33 review fixes spec\n").expect("write readme");
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", "init"]);
}

pub(crate) fn name(raw: &str) -> MemberName {
    MemberName::parse_any(raw).expect("valid member name")
}

pub(crate) fn read_plan(run_dir: &str) -> SwarmPlan {
    let raw = std::fs::read(PathBuf::from(run_dir).join("plan.json")).expect("read plan.json");
    serde_json::from_slice(&raw).expect("parse plan.json")
}

pub(crate) fn assert_no_queue_copy(msg: &str, context: &str) {
    let lower = msg.to_ascii_lowercase();
    assert!(
        !lower.contains("queue"),
        "{context}: mentioned queue: {msg}"
    );
    assert!(
        lower.contains("launch it after this run finishes"),
        "{context}: must say 'launch it after this run finishes': {msg}"
    );
}

#[derive(Debug, Default)]
pub(crate) struct NoopExec {
    recorded: Mutex<Vec<TurnRequest>>,
}

impl NoopExec {
    fn coordinator_turns(&self) -> usize {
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
                session_id: Some("coord-pr33".to_owned()),
                final_text: "end_turn".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

pub(crate) struct LiveHub {
    _tmp: TempDir,
    pub(crate) repo_dir: PathBuf,
    pub(crate) hub: Arc<SwarmHub<NoopExec>>,
    exec: Arc<NoopExec>,
    pub(crate) repo_id: String,
}

impl LiveHub {
    pub(crate) fn open(repo_name: &str) -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let hub_home = tmp.path().join("hub-home");
        let repo_dir = tmp.path().join(repo_name);
        init_git_repo(&repo_dir);
        save_global_models_config(&hub_home, &ModelsConfig::default()).expect("save models");
        let exec = Arc::new(NoopExec::default());
        let hub = Arc::new(SwarmHub::open(hub_home, Arc::clone(&exec)).expect("open hub"));
        let reg = hub.register_repo(&repo_dir).expect("register repo");
        Self {
            _tmp: tmp,
            repo_dir,
            hub,
            exec,
            repo_id: reg.id,
        }
    }

    pub(crate) fn brief(&self, title: &str, goal: &str, tier: ProofTier) -> BriefProposal {
        self.hub
            .create_brief_proposal(&self.repo_id, title, goal, &[], tier)
            .expect("create brief")
    }

    pub(crate) fn brief_with_mode(
        &self,
        title: &str,
        goal: &str,
        tier: ProofTier,
        mode: WorkflowMode,
    ) -> BriefProposal {
        let b = self.brief(title, goal, tier);
        self.hub
            .set_brief_workflow_mode(&self.repo_id, &b.id, mode)
            .expect("set mode")
    }

    pub(crate) fn launch(&self, brief_id: &str) -> RunRecord {
        self.hub
            .launch_brief(&self.repo_id, brief_id, None, None, None)
            .expect("launch")
    }

    pub(crate) fn broker(&self, run_id: &str) -> Arc<SwarmBroker> {
        self.hub
            .resolve_run_broker(&self.repo_id, run_id)
            .expect("broker")
    }

    pub(crate) async fn wait_coordinator_turns(&self, min_turns: usize) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while self.exec.coordinator_turns() < min_turns {
            assert!(tokio::time::Instant::now() < deadline, "coord turn timeout");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    pub(crate) async fn stop(&self) {
        if !self.hub.has_active_swarm(&self.repo_id) {
            return;
        }
        self.hub.stop_active_swarm(&self.repo_id).expect("stop");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while self.hub.has_active_swarm(&self.repo_id) {
            assert!(tokio::time::Instant::now() < deadline, "stop timeout");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}

pub(crate) fn add_worker(broker: &SwarmBroker, worker: &str, role: RoleId, ticket: Option<&str>) {
    let workspace = if role == RoleId::Builder {
        WorkspaceMode::Share
    } else {
        WorkspaceMode::Inherit
    };
    broker
        .add_worker_on_ticket(
            &MemberName::coordinator(),
            AddWorkerParams {
                name: worker.to_owned(),
                role,
                brief: format!("work for {worker}"),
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

pub(crate) fn commit_in_worktree(broker: &SwarmBroker, builder: &str, parts: &[&str], body: &str) {
    let dir = broker.member_workspace_path(&name(builder)).expect("wt");
    let target = parts.iter().fold(dir.clone(), |acc, p| acc.join(p));
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).expect("mkdir parent");
    }
    std::fs::write(&target, body).expect("write file");
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-q", "-m", builder]);
}
