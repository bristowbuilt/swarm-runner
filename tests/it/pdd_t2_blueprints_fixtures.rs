#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "PDD proof suite fixture builders fail loudly on invalid setup"
)]

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Barrier, broadcast};
use tokio::task::JoinHandle;

use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::hub::{HubEvent, SwarmHub};
use swarm_runner::adapters::hub_mcp::HubMcpServer;
use swarm_runner::adapters::hub_web::build_hub_router;
use swarm_runner::adapters::provider::ProviderError;
use swarm_runner::core::blueprint::{
    BlueprintKind, BlueprintLayer, BlueprintRulesDraft, BlueprintSpec, BlueprintTicketDraft,
};
use swarm_runner::core::types::{ProofTier, RepoPosture, WorkflowMode};

pub(super) const TIMEOUT: Duration = Duration::from_secs(5);

pub(super) struct ScriptedTurn {
    pub entered: Option<Arc<Barrier>>,
    pub release: Option<Arc<Barrier>>,
    pub fail_with: Option<String>,
    pub final_text: String,
}

impl ScriptedTurn {
    pub(super) fn gated(entered: Arc<Barrier>, release: Arc<Barrier>, final_text: &str) -> Self {
        Self {
            entered: Some(entered),
            release: Some(release),
            fail_with: None,
            final_text: final_text.to_owned(),
        }
    }

    pub(super) fn failing(entered: Arc<Barrier>, release: Arc<Barrier>, reason: &str) -> Self {
        Self {
            entered: Some(entered),
            release: Some(release),
            fail_with: Some(reason.to_owned()),
            final_text: String::new(),
        }
    }

    pub(super) fn immediate(final_text: &str) -> Self {
        Self {
            entered: None,
            release: None,
            fail_with: None,
            final_text: final_text.to_owned(),
        }
    }
}

#[derive(Default)]
pub(super) struct BarrierExecutor {
    captured: Arc<Mutex<Vec<TurnRequest>>>,
    script: Arc<Mutex<VecDeque<ScriptedTurn>>>,
}

impl std::fmt::Debug for BarrierExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BarrierExecutor").finish_non_exhaustive()
    }
}

impl BarrierExecutor {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn push(&self, turn: ScriptedTurn) {
        self.script.lock().expect("lock script").push_back(turn);
    }

    pub(super) fn captured(&self) -> Vec<TurnRequest> {
        self.captured.lock().expect("lock captured").clone()
    }

    pub(super) fn clear_captured(&self) {
        self.captured.lock().expect("lock captured").clear();
    }
}

impl TurnExecutor for BarrierExecutor {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_> {
        let captured = Arc::clone(&self.captured);
        let script = Arc::clone(&self.script);
        Box::pin(async move {
            let member = req.member.as_str().to_owned();
            captured.lock().expect("lock captured").push(req);
            let step = script
                .lock()
                .expect("lock script")
                .pop_front()
                .unwrap_or_else(|| ScriptedTurn::immediate("ok"));

            if let Some(entered) = step.entered {
                tokio::time::timeout(TIMEOUT, entered.wait())
                    .await
                    .expect("executor entered barrier timed out");
            }
            if let Some(release) = step.release {
                tokio::time::timeout(TIMEOUT, release.wait())
                    .await
                    .expect("executor release barrier timed out");
            }
            if let Some(reason) = step.fail_with {
                return Err(ProviderError::Transport { member, reason });
            }
            Ok(TurnOutcome {
                session_id: Some("mock-turn-session".to_owned()),
                final_text: step.final_text,
                quota_exhausted: false,
            })
        })
    }
}

pub(super) async fn start_hub_server(
    hub: Arc<SwarmHub<BarrierExecutor>>,
) -> (String, JoinHandle<()>) {
    let router = build_hub_router(Arc::clone(&hub));
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback port");
    let addr = listener.local_addr().expect("local_addr");
    let base_url = format!("http://{addr}");
    hub.set_base_url(base_url.clone());
    let handle = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });
    (base_url, handle)
}

pub(super) async fn wait_for_challenge_done(
    rx: &mut broadcast::Receiver<HubEvent>,
    target_bp_id: &str,
) -> Option<String> {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            match rx.recv().await {
                Ok(HubEvent::BlueprintChallengeState {
                    blueprint_id,
                    busy: false,
                    error,
                    ..
                }) if blueprint_id == target_bp_id => return error,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => {
                    unreachable!("hub event channel closed before challenge finished");
                }
            }
        }
    })
    .await
    .expect("timed out waiting for BlueprintChallengeState(busy=false)")
}

pub(super) async fn wait_for_advisor_idle(rx: &mut broadcast::Receiver<HubEvent>, repo_id: &str) {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            match rx.recv().await {
                Ok(HubEvent::AdvisorTurnState {
                    repo_id: rid,
                    busy: false,
                    ..
                }) if rid == repo_id => return,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => {
                    unreachable!("hub event channel closed before advisor idle");
                }
            }
        }
    })
    .await
    .expect("timed out waiting for AdvisorTurnState(busy=false)");
}

pub(super) async fn mcp_http_post(
    client: &reqwest::Client,
    url: &str,
    bearer: Option<&str>,
    body: &Value,
) -> (reqwest::StatusCode, String) {
    let mut req = client.post(url).json(body);
    if let Some(tok) = bearer {
        req = req.header("authorization", format!("Bearer {tok}"));
    }
    let resp = tokio::time::timeout(TIMEOUT, req.send())
        .await
        .expect("mcp post timed out")
        .expect("mcp post send");
    let status = resp.status();
    let text = resp.text().await.expect("mcp response text");
    (status, text)
}

pub(super) async fn call_stdio_mcp(server: &HubMcpServer, req: &Value) -> Value {
    let line = serde_json::to_string(req).expect("serialize jsonrpc");
    let reply = tokio::time::timeout(TIMEOUT, server.handle_line(&line))
        .await
        .expect("handle_line timed out")
        .expect("expected jsonrpc response");
    serde_json::from_str(&reply).expect("valid jsonrpc reply")
}

pub(super) async fn call_stdio_tool(
    server: &HubMcpServer,
    id: u64,
    name: &str,
    args: Value,
) -> (bool, Value) {
    let resp = call_stdio_mcp(
        server,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": name, "arguments": args }
        }),
    )
    .await;
    assert!(resp.get("error").is_none(), "jsonrpc error: {resp}");
    let res = &resp["result"];
    let is_err = res["isError"].as_bool().unwrap_or(false);
    let payload = res
        .get("structuredContent")
        .cloned()
        .or_else(|| {
            res["content"][0]["text"]
                .as_str()
                .and_then(|t| serde_json::from_str(t).ok())
        })
        .unwrap_or_else(|| json!({ "raw": res["content"][0]["text"] }));
    (is_err, payload)
}

pub(super) fn git_out(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

pub(super) fn sample_spec(slug: &str, kind: BlueprintKind) -> BlueprintSpec {
    let s = |v: &str| v.to_owned();
    let mk_ticket = |key: &str, wave: u32, path: &str, deps: &[&str]| BlueprintTicketDraft {
        key: s(key),
        wave,
        title: format!("Ticket {key}"),
        goal: format!("Implement {key} cleanly."),
        owned_paths: vec![s(path)],
        depends_on: deps.iter().map(|d| s(d)).collect(),
        locked_decisions: vec![format!("Keep {key} focused")],
        proof_tier: ProofTier::Standard,
        workflow_mode: WorkflowMode::Standard,
    };
    BlueprintSpec {
        title: s("Ledger Blueprint"),
        slug: s(slug),
        kind,
        summary: s("Deterministic ledger core and adapter."),
        problem: s("Need auditable double-entry ledger with strict purity."),
        goals: vec![s("Pure core domain"), s("Atomic SQLite persistence")],
        non_goals: vec![s("Distributed consensus")],
        architecture_overview: s("Adapters depend inward on pure core."),
        contracts: vec![s("LedgerEntry v1 JSON contract")],
        invariants: vec![s("Double-entry ledger balances to zero")],
        verification_plan: s("Property tests and cold-reopen SQLite tests."),
        rules: BlueprintRulesDraft {
            posture: if kind == BlueprintKind::Greenfield {
                RepoPosture::Greenfield
            } else {
                RepoPosture::Brownfield
            },
            proof_tier: ProofTier::Standard,
            domains: vec![s("cli-devtools")],
            architecture: Some(s("cli-library")),
            jigs: vec![s("rust")],
            layers: vec![
                BlueprintLayer {
                    name: s("core"),
                    paths: vec![s("src/core/**")],
                    pure: true,
                    responsibility: s("Pure domain rules"),
                },
                BlueprintLayer {
                    name: s("adapters"),
                    paths: vec![s("src/adapters/**")],
                    pure: false,
                    responsibility: s("SQLite and HTTP adapters"),
                },
            ],
            allowed_edges: vec![[s("adapters"), s("core")]],
            forbidden_edges: vec![[s("core"), s("adapters")]],
            forbidden_core_imports: vec![s("std::fs"), s("rusqlite")],
            max_file_lines: Some(500),
            max_files_per_worker: Some(15),
        },
        tickets: vec![
            mk_ticket("t1", 1, "src/core/ledger.rs", &[]),
            mk_ticket("t2", 1, "src/core/rules.rs", &[]),
            mk_ticket("t3", 2, "src/adapters/store.rs", &["t1"]),
        ],
    }
}
