//! Ticket 6: workflow modes decide which roles a run may add and which gates apply.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "tests assert failures explicitly"
)]

use std::net::SocketAddr;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use serde_json::{Value, json};
use tempfile::TempDir;

use swarm_runner::adapters::broker::{AddWorkerParams, SwarmBroker};
use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::hub::{AdvisorStore, SwarmHub};
use swarm_runner::adapters::hub_web::build_hub_router;
use swarm_runner::adapters::mcp::build_mcp_router;
use swarm_runner::core::campaign::{CampaignTicket, compose_campaign_goal};
use swarm_runner::core::providers::ModelsConfig;
use swarm_runner::core::types::{MemberName, ProofTier, RoleId, WorkflowMode, WorkspaceMode};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git");
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn init_repo(dir: &Path) {
    std::fs::create_dir_all(dir).expect("mkdir");
    git(dir, &["init", "-q"]);
    git(dir, &["config", "user.email", "t6@test.local"]);
    git(dir, &["config", "user.name", "T6"]);
    std::fs::write(dir.join("README.md"), "# t6\n").expect("write");
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", "init"]);
}

fn params(name: &str, role: RoleId, workspace: WorkspaceMode) -> AddWorkerParams {
    AddWorkerParams {
        name: name.to_owned(),
        role,
        brief: format!("brief for {name}"),
        model: None,
        workspace,
        channels: vec!["main".to_owned()],
        fork: None,
        owned_paths: Vec::new(),
    }
}

fn broker_in_mode(tmp: &TempDir, mode: WorkflowMode) -> SwarmBroker {
    let repo = tmp.path().join("repo");
    init_repo(&repo);
    let (broker, _) = SwarmBroker::open_in_memory_with_models_config(
        repo,
        tmp.path().join("run"),
        ModelsConfig::default(),
    )
    .expect("broker");
    broker.set_workflow_mode(mode).expect("mode");
    broker
        .set_inherit_workspace_consent(true)
        .expect("inherit consent");
    broker
}

#[test]
fn mode_table_lists_roles_and_gates_per_mode() {
    use RoleId::{
        Builder, Challenger, FormalVerifier, Helper, Qa, Reviewer, Scout, SeamReviewer, SpecAuthor,
        SpecChallenger, Tester, VisualCritic,
    };
    assert_eq!(
        WorkflowMode::Standard.allowed_roles(),
        &[
            Scout,
            SpecAuthor,
            SpecChallenger,
            Builder,
            Tester,
            Reviewer,
            SeamReviewer,
            Challenger,
            VisualCritic,
            Qa,
            FormalVerifier,
            Helper
        ]
    );
    assert_eq!(
        WorkflowMode::QuickFix.allowed_roles(),
        &[Builder, Reviewer, Qa]
    );
    assert_eq!(
        WorkflowMode::DesignIteration.allowed_roles(),
        &[Builder, VisualCritic, Reviewer, Qa]
    );

    let std = WorkflowMode::Standard.gates();
    let qf = WorkflowMode::QuickFix.gates();
    let di = WorkflowMode::DesignIteration.gates();
    assert!(std.pdd_specs && !qf.pdd_specs && !di.pdd_specs);
    assert!(!std.always_visual_qa && !qf.always_visual_qa && di.always_visual_qa);
}

#[test]
fn campaign_goal_names_only_roles_and_steps_the_mode_has() {
    let goal_for = |modes: [WorkflowMode; 2]| {
        let tickets: Vec<CampaignTicket> = modes
            .iter()
            .enumerate()
            .map(|(i, mode)| CampaignTicket {
                ticket_id: format!("t{}", i + 1),
                brief_id: format!("b{i}"),
                title: format!("Ticket {i}"),
                goal: "do it".to_owned(),
                locked_decisions: Vec::new(),
                channel: format!("t{}", i + 1),
                spec_id: format!("spec-{i}"),
                proof_tier: ProofTier::None,
                workflow_mode: *mode,
                depends_on: Vec::new(),
            })
            .collect();
        compose_campaign_goal("Batch", &tickets)
    };
    let spec_words = [
        "@spec-challenger",
        "@seam-reviewer",
        "PDD verification",
        "`spec` ->",
    ];

    for mode in [WorkflowMode::QuickFix, WorkflowMode::DesignIteration] {
        let goal = goal_for([mode, mode]);
        for word in spec_words {
            assert!(
                !goal.contains(word),
                "{mode:?} goal mentions {word}:\n{goal}"
            );
        }
        assert!(goal.contains("`@reviewer` + `@qa` audit"), "{goal}");
    }
    // All-standard and mixed batches run as standard and keep the spec wording.
    for modes in [
        [WorkflowMode::Standard, WorkflowMode::Standard],
        [WorkflowMode::QuickFix, WorkflowMode::DesignIteration],
    ] {
        let goal = goal_for(modes);
        for word in spec_words {
            assert!(goal.contains(word), "{modes:?} goal lacks {word}:\n{goal}");
        }
    }
}

#[test]
fn design_iteration_refuses_spec_author_without_side_effects_and_allows_builder() {
    let tmp = TempDir::new().expect("tempdir");
    let broker = broker_in_mode(&tmp, WorkflowMode::DesignIteration);
    let coord = MemberName::coordinator();
    let seq_before = broker.latest_seq().expect("seq");
    let members_before = broker.list_members().expect("members").len();

    let err = broker
        .add_worker(
            &coord,
            params("spec-1", RoleId::SpecAuthor, WorkspaceMode::Share),
        )
        .expect_err("spec-author must be refused in design_iteration")
        .to_string();
    assert!(err.contains("design_iteration"), "{err}");
    assert!(
        err.contains("builder, visual-critic, reviewer, qa"),
        "{err}"
    );

    assert_eq!(
        broker.list_members().expect("members").len(),
        members_before
    );
    assert_eq!(broker.latest_seq().expect("seq"), seq_before);
    assert!(!broker.run_dir().join("worktrees").join("spec-1").exists());
    let branches = git(broker.repo_root(), &["branch", "--list", "swarm/*"]);
    assert!(branches.trim().is_empty(), "no branch expected: {branches}");

    broker
        .add_worker(
            &coord,
            params("builder-1", RoleId::Builder, WorkspaceMode::Share),
        )
        .expect("builder allowed in design_iteration");
    assert!(
        broker
            .list_members()
            .expect("members")
            .iter()
            .any(|m| m.name.as_str() == "builder-1")
    );
}

#[test]
fn quick_fix_done_passes_without_spec_once_check_and_signoff_exist() {
    let tmp = TempDir::new().expect("tempdir");
    let broker = broker_in_mode(&tmp, WorkflowMode::QuickFix);
    broker.set_proof_tier(ProofTier::Stateful).expect("tier");
    let coord = MemberName::coordinator();
    for (name, role) in [("builder-1", RoleId::Builder), ("rev-1", RoleId::Reviewer)] {
        broker
            .add_worker(&coord, params(name, role, WorkspaceMode::Inherit))
            .expect("add");
    }
    assert!(
        broker
            .post_message_with_gate(&coord, Some("main"), "[done] too early", None)
            .is_err(),
        "check and sign-off are still required"
    );

    let rev = MemberName::parse_any("rev-1").expect("name");
    broker.run_checks(&rev, None, true, None).expect("check");
    broker
        .record_qa_signoff(
            &rev,
            None,
            true,
            "Verified",
            "logs",
            vec!["run_check".to_owned()],
        )
        .expect("signoff");
    assert_eq!(broker.list_pdd_specs().expect("specs").len(), 0);
    let done = broker
        .post_message_with_gate(&coord, Some("main"), "[done] fixed", None)
        .expect("quick_fix [done] passes with no spec");
    assert!(done.signals.is_done());
}

#[test]
fn only_coordinator_adds_non_helper_roles_and_helpers_follow_the_mode() {
    for (mode, helper_ok) in [
        (WorkflowMode::Standard, true),
        (WorkflowMode::QuickFix, false),
        (WorkflowMode::DesignIteration, false),
    ] {
        let tmp = TempDir::new().expect("tempdir");
        let broker = broker_in_mode(&tmp, mode);
        for (name, role) in [
            ("boss-2", RoleId::Coordinator),
            ("fixer-1", RoleId::Mechanic),
        ] {
            let refused = broker.add_worker(
                &MemberName::coordinator(),
                params(name, role, WorkspaceMode::Inherit),
            );
            assert!(refused.is_err(), "{mode:?}: {role:?} must never be addable");
        }
        broker
            .add_worker(
                &MemberName::coordinator(),
                params("builder-1", RoleId::Builder, WorkspaceMode::Inherit),
            )
            .expect("coordinator adds builder");
        let builder = MemberName::parse_any("builder-1").expect("name");

        let err = broker
            .add_worker(
                &builder,
                params("rev-1", RoleId::Reviewer, WorkspaceMode::Inherit),
            )
            .expect_err("builder must not add a reviewer")
            .to_string();
        assert!(err.contains("only the coordinator"), "{mode:?}: {err}");

        let helper = broker.add_worker(
            &builder,
            params("helper-1", RoleId::Helper, WorkspaceMode::Inherit),
        );
        assert_eq!(helper.is_ok(), helper_ok, "{mode:?}: {helper:?}");
        let names: Vec<String> = broker
            .list_members()
            .expect("members")
            .into_iter()
            .map(|m| m.name.to_string())
            .collect();
        assert!(!names.iter().any(|n| n.contains("rev-1")), "{names:?}");
        assert_eq!(
            names.iter().any(|n| n.contains("helper-1")),
            helper_ok,
            "{names:?}"
        );
    }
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

async fn serve(app: axum::Router) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (addr, server)
}

#[tokio::test]
async fn mcp_add_rejects_unknown_or_missing_role() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    init_repo(&repo);
    let (broker, coord_token) =
        SwarmBroker::open_with_models_config(repo, tmp.path().join("run"), ModelsConfig::default())
            .expect("broker");
    let broker = Arc::new(broker);
    let (addr, server) = serve(build_mcp_router(Arc::clone(&broker))).await;
    let url = format!("http://{addr}/mcp");
    let client = reqwest::Client::new();

    for args in [
        json!({ "action": "add", "name": "x-1", "role": "wizard", "brief": "b" }),
        json!({ "action": "add", "name": "x-2", "brief": "b" }),
    ] {
        let resp = rpc(&client, &url, &coord_token, "swarm", args).await;
        assert_eq!(resp["result"]["isError"], true, "{resp}");
        assert!(
            resp.to_string().contains("spec-author, spec-challenger"),
            "{resp}"
        );
    }
    // A worker is told what a worker may add, not the coordinator's list.
    broker
        .set_inherit_workspace_consent(true)
        .expect("inherit consent");
    let worker = broker
        .add_worker(
            &MemberName::coordinator(),
            params("builder-1", RoleId::Builder, WorkspaceMode::Inherit),
        )
        .expect("coordinator adds builder");
    let args = json!({ "action": "add", "name": "x-3", "role": "wizard", "brief": "b" });
    let resp = rpc(&client, &url, &worker.auth_token, "swarm", args)
        .await
        .to_string();
    assert!(resp.contains("only 'helper'"), "{resp}");
    assert!(!resp.contains("spec-author"), "{resp}");

    let names: Vec<String> = broker
        .list_members()
        .expect("members")
        .into_iter()
        .map(|m| m.name.to_string())
        .collect();
    assert!(!names.iter().any(|n| n.starts_with("x-")), "{names:?}");
    server.abort();
}

struct IdleExecutor;

impl TurnExecutor for IdleExecutor {
    fn execute_turn(&self, _req: TurnRequest) -> BoxTurnFuture<'_> {
        Box::pin(async move {
            Ok(TurnOutcome {
                session_id: Some("idle".to_owned()),
                final_text: "end_turn".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

#[tokio::test]
async fn campaign_runs_in_shared_ticket_mode_else_standard() {
    for (modes, expected) in [
        (
            [WorkflowMode::QuickFix, WorkflowMode::QuickFix],
            WorkflowMode::QuickFix,
        ),
        (
            [WorkflowMode::QuickFix, WorkflowMode::DesignIteration],
            WorkflowMode::Standard,
        ),
    ] {
        let tmp = TempDir::new().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        let hub = Arc::new(
            SwarmHub::open(
                crate::with_saved_models(tmp.path().join("hub-home")),
                Arc::new(IdleExecutor),
            )
            .expect("hub"),
        );
        let reg = hub.register_repo(&repo).expect("register");
        let mut ids = Vec::new();
        for (i, mode) in modes.into_iter().enumerate() {
            let b = hub
                .create_brief_proposal(
                    &reg.id,
                    &format!("Ticket {i}"),
                    &format!("Do thing {i}"),
                    &[],
                    ProofTier::Stateful,
                )
                .expect("brief");
            hub.set_brief_workflow_mode(&reg.id, &b.id, mode)
                .expect("set mode");
            ids.push(b.id);
        }
        let rec = hub
            .launch_brief_group(&reg.id, &ids, None, None)
            .expect("launch campaign");
        assert_eq!(rec.workflow_mode, expected, "{modes:?}");
        let active = hub.active_swarm(&reg.id).expect("active");
        assert_eq!(
            active.broker.get_workflow_mode().expect("mode"),
            expected,
            "{modes:?}"
        );
        for mode in modes {
            assert!(
                rec.goal.contains(&format!("- Mode: `{}`", mode.as_str())),
                "{}",
                rec.goal
            );
        }
        hub.stop_active_swarm(&reg.id).expect("stop");
    }
}

#[tokio::test]
async fn propose_brief_rejects_unknown_tier_and_mode() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    init_repo(&repo);
    let hub = Arc::new(
        SwarmHub::open(
            crate::with_saved_models(tmp.path().join("hub-home")),
            Arc::new(IdleExecutor),
        )
        .expect("hub"),
    );
    let reg = hub.register_repo(&repo).expect("register");
    let (addr, server) = serve(build_hub_router(Arc::clone(&hub))).await;
    hub.set_base_url(format!("http://{addr}"));
    let url = format!("http://{addr}/advisor-mcp/{}", reg.id);
    let token = hub.advisor_token(&reg.id).expect("token");
    let client = reqwest::Client::new();

    for (args, expect) in [
        (
            json!({ "title": "T", "goal": "G", "proof_tier": "bogus" }),
            "stateful, formal, contract, or none",
        ),
        (
            json!({ "title": "T", "goal": "G", "workflow_mode": "bogus" }),
            "standard, design_iteration, or quick_fix",
        ),
    ] {
        let resp = rpc(&client, &url, &token, "propose_swarm_brief", args).await;
        assert_eq!(resp["result"]["isError"], true, "{resp}");
        assert!(resp.to_string().contains(expect), "{resp}");
    }
    let ok = rpc(
        &client,
        &url,
        &token,
        "propose_swarm_brief",
        json!({ "title": "T", "goal": "G" }),
    )
    .await;
    assert_eq!(ok["result"]["isError"], false, "{ok}");
    let briefs = AdvisorStore::open(&repo)
        .expect("store")
        .list_brief_proposals()
        .expect("briefs");
    assert_eq!(briefs.len(), 1, "rejected calls must create no brief");
    server.abort();
}
