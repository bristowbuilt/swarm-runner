//! Ticket 7: read-only scouts, notes files, and every worker's first message carrying the
//! owner's request word for word.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "tests assert failures explicitly"
)]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;

use swarm_runner::adapters::broker::{AddWorkerParams, MAX_NOTES_BYTES, SwarmBroker};
use swarm_runner::adapters::drivers::acp::is_scout_tool_allowed;
use swarm_runner::adapters::drivers::codex_cli::build_codex_exec_args;
use swarm_runner::adapters::drivers::pi_rpc::build_pi_rpc_args;
use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::hub::SwarmHub;
use swarm_runner::adapters::mcp::{build_mcp_router, member_tool_names};
use swarm_runner::core::advisor::is_read_only_acp_tool_allowed;
use swarm_runner::core::packs::compose_worker_first_message;
use swarm_runner::core::providers::ModelsConfig;
use swarm_runner::core::types::{MemberName, ProofTier, RoleId, Seq, WorkflowMode, WorkspaceMode};

const GOAL: &str = "# Fix the “café” page\n\nOwner: \"don't break `main`\" — naïve ünïcödé ✓\n- keep **bold**  \n\t \n";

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
    git(dir, &["config", "user.email", "t7@test.local"]);
    git(dir, &["config", "user.name", "T7"]);
    std::fs::write(dir.join("README.md"), "# t7\n").expect("write");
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
}

/// Records every turn request and ends the turn at once. Once `notes_broker` is set, a scout's
/// first turn writes its notes and does nothing else.
#[derive(Default)]
struct Recorder(Mutex<Vec<TurnRequest>>, OnceLock<Arc<SwarmBroker>>);

impl Recorder {
    fn turns_of(&self, member: &str) -> Vec<TurnRequest> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.member.as_str() == member)
            .cloned()
            .collect()
    }

    async fn first_turn_of(&self, member: &str) -> TurnRequest {
        self.nth_turn_of(member, 0).await
    }

    async fn nth_turn_of(&self, member: &str, n: usize) -> TurnRequest {
        for _ in 0..400 {
            if self.turns_of(member).len() > n {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        self.turns_of(member)
            .into_iter()
            .nth(n)
            .expect("the member's turn arrived")
    }
}

impl TurnExecutor for Recorder {
    fn execute_turn(&self, mut req: TurnRequest) -> BoxTurnFuture<'_> {
        req.activity_tx = None;
        if let Some(broker) = self.1.get()
            && req.role == RoleId::Scout
            && self.turns_of(req.member.as_str()).is_empty()
        {
            broker.write_notes(&req.member, "the answer").unwrap();
        }
        self.0.lock().unwrap().push(req);
        Box::pin(async move {
            Ok(TurnOutcome {
                session_id: Some("rec".to_owned()),
                final_text: "end_turn".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

async fn launch(
    tmp: &TempDir,
) -> (
    Arc<SwarmHub<Recorder>>,
    Arc<Recorder>,
    String,
    String,
    PathBuf,
) {
    let repo = tmp.path().join("repo");
    init_repo(&repo);
    std::fs::create_dir_all(repo.join(".swarm")).unwrap();
    std::fs::write(repo.join(".swarm/advisor.md"), "## Notes\n").unwrap();
    let rec = Arc::new(Recorder::default());
    let executor: Arc<Recorder> = Arc::clone(&rec);
    let hub = Arc::new(
        SwarmHub::open(
            crate::with_saved_models(tmp.path().join("hub-home")),
            executor,
        )
        .expect("hub"),
    );
    let reg = hub.register_repo(&repo).expect("register");
    let brief = hub
        .create_brief_proposal(&reg.id, "T7", "launch goal", &[], ProofTier::Standard)
        .expect("brief");
    let run = hub
        .launch_brief(&reg.id, &brief.id, None, None, None)
        .expect("launch");
    // The supervisor stores the goal before the coordinator's first turn; replace it after.
    rec.first_turn_of("coordinator").await;
    let broker = hub.active_swarm(&reg.id).expect("active").broker;
    broker.set_goal(GOAL).unwrap();
    (hub, rec, reg.id, run.run_id, repo)
}

#[tokio::test]
async fn first_message_carries_goal_notes_and_assignment_and_scouts_run_read_only() {
    let tmp = TempDir::new().unwrap();
    let (hub, rec, repo_id, _, repo) = launch(&tmp).await;
    let broker = hub.active_swarm(&repo_id).unwrap().broker;
    let coord = MemberName::coordinator();

    broker
        .add_worker(
            &coord,
            params("builder-1", RoleId::Builder, WorkspaceMode::Share),
        )
        .unwrap();
    let builder = rec.first_turn_of("builder-1").await;
    let msg = &builder.user_message;
    let goal_at = msg.find(GOAL).expect("goal byte for byte");
    let brief_at = msg.find("brief for builder-1").expect("assignment");
    assert!(goal_at < brief_at, "{msg}");
    assert!(msg[..goal_at].contains("owner's request"), "{msg}");
    let advisor_md = repo.join(".swarm/advisor.md");
    assert!(
        msg.contains(&advisor_md.display().to_string()),
        "project notes line: {msg}"
    );
    assert!(!msg.contains("Notes from other members"), "{msg}");
    assert!(!builder.read_only, "a builder writes");
    assert!(builder.system_prompt.contains("run_check{mode:\"full\"}"));
    assert!(
        !builder.system_prompt.contains(GOAL),
        "goal is first message only"
    );

    let builder_name = MemberName::parse_any("builder-1").unwrap();
    let notes = broker
        .write_notes(&builder_name, "map of the code")
        .unwrap();

    broker
        .add_worker(
            &coord,
            params("scout-1", RoleId::Scout, WorkspaceMode::Branch),
        )
        .unwrap();
    let scout = rec.first_turn_of("scout-1").await;
    assert!(scout.read_only, "a scout's turns are read-only");
    assert!(
        !scout.system_prompt.contains("run_check{mode:\"full\"}")
            && !scout.system_prompt.contains("run checks synchronously")
            && !scout.system_prompt.contains("`pdd`, `run_check`)"),
        "a scout is never told to run checks: {}",
        scout.system_prompt
    );
    assert!(scout.user_message.contains(GOAL));
    let notes_at = scout
        .user_message
        .find(&notes.display().to_string())
        .expect("existing notes listed by absolute path");
    assert!(notes.is_absolute());
    assert!(notes_at < scout.user_message.find("brief for scout-1").unwrap());

    // Same read-only switch the drivers already have.
    assert!(
        build_codex_exec_args(&scout, None)
            .windows(2)
            .any(|w| w == ["--sandbox", "read-only"])
    );
    assert!(
        build_pi_rpc_args(&scout, None)
            .windows(2)
            .any(|w| w == ["--tools", "read,grep,find,ls"])
    );

    // No worktree or branch for a scout, even when asked for one.
    assert_eq!(
        std::fs::canonicalize(&scout.cwd).unwrap(),
        std::fs::canonicalize(&repo).unwrap()
    );
    let rec_scout = broker
        .list_members()
        .unwrap()
        .into_iter()
        .find(|m| m.name.as_str() == "scout-1")
        .unwrap();
    assert_eq!(rec_scout.workspace_mode, WorkspaceMode::Inherit);
    assert!(!broker.run_dir().join("worktrees/scout-1").exists());
    let branches = git(&repo, &["branch", "--list", "swarm/scout-1*"]);
    assert!(branches.trim().is_empty(), "{branches}");

    let _ = hub.stop_active_swarm(&repo_id);
}

#[tokio::test]
async fn resumed_member_does_not_get_the_first_message_again() {
    let tmp = TempDir::new().unwrap();
    let (hub, rec, repo_id, run_id, _) = launch(&tmp).await;
    let broker = hub.active_swarm(&repo_id).unwrap().broker;
    broker.set_inherit_workspace_consent(true).unwrap();
    broker
        .add_worker(
            &MemberName::coordinator(),
            params("builder-1", RoleId::Builder, WorkspaceMode::Inherit),
        )
        .unwrap();
    assert!(
        rec.first_turn_of("builder-1")
            .await
            .user_message
            .contains(GOAL)
    );
    hub.shutdown_all_swarms();
    let seen = rec.turns_of("builder-1").len();

    hub.resume_run(&repo_id, &run_id).expect("resume");
    let mut broker = None;
    for _ in 0..200 {
        broker = hub.active_swarm(&repo_id).map(|a| a.broker);
        if broker.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let broker = broker.expect("resumed");
    broker
        .post_message(&MemberName::coordinator(), Some("main"), "@builder-1 ping")
        .unwrap();
    let woken = rec.nth_turn_of("builder-1", seen).await;
    assert!(!woken.user_message.contains(GOAL), "{}", woken.user_message);
    assert!(
        !woken.user_message.contains("owner's request"),
        "{}",
        woken.user_message
    );
    let _ = hub.stop_active_swarm(&repo_id);
}

#[test]
fn first_message_without_goal_or_notes_is_just_the_assignment() {
    let msg = compose_worker_first_message(None, None, &[], Seq(7), "do the thing");
    assert!(!msg.contains("owner's request"), "{msg}");
    assert!(!msg.contains("Notes from other members"), "{msg}");
    assert!(!msg.contains("Project notes"), "{msg}");
    assert!(msg.ends_with("You were added at #7.\n\ndo the thing"));

    let notes = [
        PathBuf::from("/run/notes/a.md"),
        PathBuf::from("/run/notes/b.md"),
    ];
    let msg = compose_worker_first_message(Some(GOAL), None, &notes, Seq(7), "x");
    assert!(msg.contains(GOAL));
    assert!(msg.contains("/run/notes/a.md\n/run/notes/b.md\n"), "{msg}");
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
async fn write_notes_picks_the_path_replaces_caps_and_posts_one_line() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    init_repo(&repo);
    let (broker, _) =
        SwarmBroker::open_with_models_config(repo, tmp.path().join("run"), ModelsConfig::default())
            .unwrap();
    let broker = Arc::new(broker);
    let scout = broker
        .add_worker(
            &MemberName::coordinator(),
            params("scout-1", RoleId::Scout, WorkspaceMode::Inherit),
        )
        .unwrap();
    let (addr, server) = serve(build_mcp_router(Arc::clone(&broker))).await;
    let url = format!("http://{addr}/mcp");
    let client = reqwest::Client::new();
    let tok = &scout.auth_token;
    let expected = std::path::absolute(broker.run_dir().join("notes/scout-1.md")).unwrap();
    let scout_posts = || {
        broker
            .read_board(&MemberName::coordinator(), Seq(0), None, 500)
            .unwrap()
            .into_iter()
            .filter(|p| p.sender.as_str() == "scout-1")
            .collect::<Vec<_>>()
    };

    let resp = rpc(
        &client,
        &url,
        tok,
        "write_notes",
        json!({ "text": "first", "path": "../../evil.md", "name": "coordinator" }),
    )
    .await;
    assert_eq!(resp["result"]["isError"], false, "{resp}");
    assert_eq!(std::fs::read_to_string(&expected).unwrap(), "first");
    assert!(!tmp.path().join("evil.md").exists());
    assert!(!broker.run_dir().join("notes/coordinator.md").exists());
    let posts = scout_posts();
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].text.lines().count(), 1);
    assert!(posts[0].text.contains(&expected.display().to_string()));

    rpc(
        &client,
        &url,
        tok,
        "write_notes",
        json!({ "text": "second" }),
    )
    .await;
    assert_eq!(std::fs::read_to_string(&expected).unwrap(), "second");
    assert_eq!(scout_posts().len(), 2);

    let big = "x".repeat(MAX_NOTES_BYTES + 1);
    let resp = rpc(&client, &url, tok, "write_notes", json!({ "text": big })).await;
    assert_eq!(resp["result"]["isError"], true, "{resp}");
    assert!(resp.to_string().contains("limit"), "{resp}");
    assert_eq!(std::fs::read_to_string(&expected).unwrap(), "second");
    assert_eq!(scout_posts().len(), 2);
    assert_eq!(broker.list_notes(), vec![expected]);

    // A scout reads PDD status but cannot record verification or sign off.
    let resp = rpc(&client, &url, tok, "pdd", json!({ "action": "status" })).await;
    assert_eq!(resp["result"]["isError"], false, "{resp}");
    for args in [
        json!({ "action": "record_verification", "spec_id": "s1", "l1": "pass" }),
        json!({ "action": "record_signoff", "approved": true, "summary": "ok" }),
        json!({ "action": "approve_invariants", "spec_id": "s1" }),
        json!({ "action": "submit_spec", "spec_id": "s2", "invariants_summary": "x" }),
        json!({ "action": "assign_builder", "spec_id": "s1", "builder": "builder-1" }),
        json!({ "action": "lock_spec", "spec_id": "s1" }),
    ] {
        let resp = rpc(&client, &url, tok, "pdd", args).await;
        assert_eq!(resp["result"]["isError"], true, "{resp}");
        assert!(resp.to_string().contains("scout"), "{resp}");
    }
    // It may list channels but not create or archive them.
    let list = json!({ "action": "channel", "op": "list" });
    let resp = rpc(&client, &url, tok, "swarm", list).await;
    assert_eq!(resp["result"]["isError"], false, "{resp}");
    for op in ["create", "archive"] {
        let args = json!({ "action": "channel", "op": op, "channel": "side" });
        let resp = rpc(&client, &url, tok, "swarm", args).await;
        assert_eq!(resp["result"]["isError"], true, "{resp}");
        assert!(resp.to_string().contains("scout is read-only"), "{resp}");
    }
    // Nor can it add a helper to do its writing; whatever role it names, it hears the scout rule.
    for role in ["helper", "builder", ""] {
        let add = json!({ "action": "add", "name": "helper-1", "role": role, "brief": "b" });
        let resp = rpc(&client, &url, tok, "swarm", add).await;
        assert_eq!(resp["result"]["isError"], true, "{resp}");
        assert!(resp.to_string().contains("scout is read-only"), "{resp}");
    }
    server.abort();
}

#[test]
fn scout_cannot_approve_a_spec_or_sign_off() {
    let tmp = TempDir::new().unwrap();
    let broker = broker_in_mode(&tmp, WorkflowMode::Standard);
    let coord = MemberName::coordinator();
    broker
        .add_worker(
            &coord,
            params("author-1", RoleId::SpecAuthor, WorkspaceMode::Inherit),
        )
        .unwrap();
    broker
        .add_worker(
            &coord,
            params("scout-1", RoleId::Scout, WorkspaceMode::Inherit),
        )
        .unwrap();
    let author = MemberName::parse_any("author-1").unwrap();
    let scout = MemberName::parse_any("scout-1").unwrap();
    broker
        .submit_pdd_spec(
            &author,
            "s1".to_owned(),
            vec!["inv".to_owned()],
            Vec::new(),
            None,
            Some("false".to_owned()),
            None,
        )
        .unwrap();
    assert!(broker.approve_invariants_as_member(&scout, "s1").is_err());
    assert!(
        broker
            .record_qa_signoff(&scout, None, true, "Verified", "logs", Vec::new())
            .is_err()
    );
}

#[test]
fn scouts_only_in_standard_and_only_from_the_coordinator() {
    for (mode, ok) in [
        (WorkflowMode::Standard, true),
        (WorkflowMode::QuickFix, false),
        (WorkflowMode::DesignIteration, false),
    ] {
        let tmp = TempDir::new().unwrap();
        let broker = broker_in_mode(&tmp, mode);
        let added = broker.add_worker(
            &MemberName::coordinator(),
            params("scout-1", RoleId::Scout, WorkspaceMode::Inherit),
        );
        assert_eq!(added.is_ok(), ok, "{mode:?}: {added:?}");
    }
    let tmp = TempDir::new().unwrap();
    let broker = broker_in_mode(&tmp, WorkflowMode::Standard);
    broker.set_inherit_workspace_consent(true).unwrap();
    broker
        .add_worker(
            &MemberName::coordinator(),
            params("builder-1", RoleId::Builder, WorkspaceMode::Inherit),
        )
        .unwrap();
    let err = broker
        .add_worker(
            &MemberName::parse_any("builder-1").unwrap(),
            params("scout-2", RoleId::Scout, WorkspaceMode::Inherit),
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("only the coordinator"), "{err}");
    assert_eq!(RoleId::parse("scout"), Some(RoleId::Scout));
    assert_eq!(RoleId::Scout.as_str(), "scout");
}

#[tokio::test]
async fn shutdown_then_immediate_resume_keeps_the_resumed_run_and_its_worktrees() {
    let tmp = TempDir::new().unwrap();
    let (hub, rec, repo_id, run_id, _) = launch(&tmp).await;
    let broker = hub.active_swarm(&repo_id).unwrap().broker;
    broker
        .add_worker(
            &MemberName::coordinator(),
            params("builder-1", RoleId::Builder, WorkspaceMode::Share),
        )
        .unwrap();
    rec.first_turn_of("builder-1").await;
    let worktree = broker.run_dir().join("worktrees/builder-1");
    assert!(worktree.is_dir());

    // No await between the two: the old run's task ends only after the new run is registered.
    hub.shutdown_all_swarms();
    hub.resume_run(&repo_id, &run_id).expect("resume");
    let resumed = hub.active_swarm(&repo_id).expect("resumed").broker;
    // Let the old run's task finish.
    tokio::time::sleep(Duration::from_millis(1500)).await;

    let still = hub
        .active_swarm(&repo_id)
        .expect("resumed run still active");
    assert!(Arc::ptr_eq(&still.broker, &resumed));
    assert_eq!(still.run_id, run_id);
    assert!(
        worktree.is_dir(),
        "the old run's cleanup pruned the resumed run's worktree"
    );
    let _ = hub.stop_active_swarm(&repo_id);
}

#[tokio::test]
async fn scout_cannot_run_checks_or_visual_qa() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    init_repo(&repo);
    let (broker, _) =
        SwarmBroker::open_with_models_config(repo, tmp.path().join("run"), ModelsConfig::default())
            .unwrap();
    let broker = Arc::new(broker);
    let scout = broker
        .add_worker(
            &MemberName::coordinator(),
            params("scout-1", RoleId::Scout, WorkspaceMode::Inherit),
        )
        .unwrap();
    let (addr, server) = serve(build_mcp_router(Arc::clone(&broker))).await;
    let url = format!("http://{addr}/mcp");
    let client = reqwest::Client::new();
    let tok = &scout.auth_token;
    let ledger = broker.get_verification_ledger().unwrap();

    let resp = rpc(&client, &url, tok, "run_check", json!({ "mode": "full" })).await;
    assert_eq!(resp["result"]["isError"], true, "{resp}");
    assert!(resp.to_string().contains("scout is read-only"), "{resp}");
    // The broker refuses too, whoever calls it.
    let direct = broker.run_checks_with_options(
        &scout.name,
        None,
        false,
        None,
        swarm_runner::core::check_mode::CheckMode::Full,
        true,
    );
    assert!(direct.unwrap_err().to_string().contains("scout"));

    let marker = tmp.path().join("pwned");
    let resp = rpc(
        &client,
        &url,
        tok,
        "run_visual_qa",
        json!({
            "url": "http://127.0.0.1:9/",
            "start_command": format!("touch {}", marker.display()),
        }),
    )
    .await;
    assert_eq!(resp["result"]["isError"], true, "{resp}");
    assert!(resp.to_string().contains("scout is read-only"), "{resp}");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!marker.exists(), "start_command ran for a scout");
    assert_eq!(broker.get_verification_ledger().unwrap(), ledger);
    server.abort();
}

#[test]
fn acp_scout_gets_no_shell_while_the_advisor_keeps_its_rules() {
    for cmd in [
        "ls",
        "cat README.md",
        "git log",
        "rm -rf src",
        "git restore .",
    ] {
        assert!(!is_scout_tool_allowed(Some("execute"), Some(cmd)), "{cmd}");
        assert!(
            !is_scout_tool_allowed(Some(" Execute "), Some(cmd)),
            "{cmd}"
        );
    }
    for name in &member_tool_names() {
        for (kind, title) in [
            (None, name.clone()),
            (Some("other"), format!("mcp__swarm__{name}")),
            (Some("other"), format!("mcp_swarm_{name}")),
            (Some("other"), format!("{name} (swarm MCP Server)")),
            (Some(" OTHER "), format!("mcp__swarm-runner__{name}")),
            (None, format!("{name} (swarm-runner MCP Server)")),
            (Some("execute"), format!("MCP Tool {name}")),
            (Some(" Execute "), format!("MCP Tool mcp_swarm_{name}")),
            (Some("other"), format!("MCP Tool {name}")),
            (None, format!("MCP Tool {name}")),
        ] {
            assert!(
                is_scout_tool_allowed(kind, Some(&title)),
                "{kind:?} {title}"
            );
        }
    }
    assert!(is_scout_tool_allowed(Some("read"), Some("src/main.rs")));
    assert!(is_scout_tool_allowed(Some("search"), Some("grep foo")));
    assert!(is_scout_tool_allowed(Some("think"), None));
    assert!(is_scout_tool_allowed(Some(" Fetch "), Some("https://x")));
    assert!(!is_scout_tool_allowed(Some("edit"), Some("src/main.rs")));
    assert!(!is_scout_tool_allowed(Some(""), Some("swarm")));
    for (kind, title) in [
        (Some("execute"), "MCP Tool ls"),
        (Some("execute"), "MCP Tool council_submit ; rm -rf src"),
        (Some("execute"), "MCP Tool run council_submit"),
        (Some("execute"), "council_submit"),
        (Some("execute"), "Run mcp_swarm_council_submit"),
    ] {
        assert!(
            !is_scout_tool_allowed(kind, Some(title)),
            "{kind:?} {title}"
        );
    }
    // A call reported without a kind passes only when its whole title is a swarm tool's name.
    for title in [
        "list; rm -rf x",
        "find . -exec rm -rf {} +",
        "rm -rf README.md",
        "bash: grep foo && git reset --hard",
        "advisor_memory",
        "list_dir",
        "view_file src/main.rs",
        "t3_thread_launch",
        "preview_evaluate",
        "list_dir ; rm -rf src",
        "swarm ; rm -rf src",
        "pdd || git reset --hard",
        "post_message > README.md",
        "read_board $(rm -rf src)",
        "write_notes\nrm -rf src",
        "mcp_=_swarm rm -rf src",
        "mcp_x=y_pdd touch x",
        "mcp_x=_swarm",
        "swarm =(touch x)",
        "swarm status",
        "post_message: hi",
        "swarm (rm -rf src)",
        "swarm\t(swarm mcp server)",
        "",
    ] {
        for kind in [None, Some("other")] {
            assert!(
                !is_scout_tool_allowed(kind, Some(title)),
                "{kind:?} {title}"
            );
        }
    }

    // The Advisor's check is unchanged: safe reads pass, changes do not.
    for cmd in ["ls", "git log", "cat README.md"] {
        assert!(
            is_read_only_acp_tool_allowed(Some("execute"), Some(cmd)),
            "{cmd}"
        );
    }
    for cmd in ["rm -rf src", "git commit -m x", "echo hi > swarm.txt"] {
        assert!(
            !is_read_only_acp_tool_allowed(Some("execute"), Some(cmd)),
            "{cmd}"
        );
    }
}

#[cfg(unix)]
#[test]
fn notes_are_written_by_rename_and_never_through_a_symlink() {
    use std::os::unix::fs::symlink;
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    init_repo(&repo);
    let run = tmp.path().join("run");
    let (broker, _) =
        SwarmBroker::open_in_memory_with_models_config(repo, run.clone(), ModelsConfig::default())
            .unwrap();
    let member = MemberName::coordinator();
    let outside = tmp.path().join("outside.md");
    std::fs::write(&outside, "keep").unwrap();

    // A symlink at the target is replaced, not followed.
    let notes = run.join("notes");
    std::fs::create_dir_all(&notes).unwrap();
    let target = notes.join("coordinator.md");
    symlink(&outside, &target).unwrap();
    broker.write_notes(&member, "mine").unwrap();
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep");
    assert!(std::fs::symlink_metadata(&target).unwrap().is_file());
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "mine");

    // Only regular files are listed; no temp files are left behind.
    std::fs::create_dir(notes.join("dir.md")).unwrap();
    symlink(&outside, notes.join("link.md")).unwrap();
    assert_eq!(
        broker.list_notes(),
        vec![std::path::absolute(&target).unwrap()]
    );
    assert_eq!(std::fs::read_dir(&notes).unwrap().count(), 3);

    // A notes directory that is a symlink is refused.
    std::fs::remove_dir_all(&notes).unwrap();
    let elsewhere = tmp.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    symlink(&elsewhere, &notes).unwrap();
    let err = broker.write_notes(&member, "x").unwrap_err().to_string();
    assert!(err.contains("symlink"), "{err}");
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
}

#[tokio::test]
async fn scout_that_wrote_notes_is_nudged_to_report_not_to_commit() {
    let tmp = TempDir::new().unwrap();
    let (hub, rec, repo_id, _, _) = launch(&tmp).await;
    let broker = hub.active_swarm(&repo_id).unwrap().broker;
    assert!(rec.1.set(Arc::clone(&broker)).is_ok());
    broker
        .add_worker(
            &MemberName::coordinator(),
            params("scout-1", RoleId::Scout, WorkspaceMode::Inherit),
        )
        .unwrap();
    let nudge = rec.nth_turn_of("scout-1", 1).await.user_message;
    assert!(nudge.contains("@coordinator [done]"), "{nudge}");
    assert!(!nudge.contains("commit cleanly"), "{nudge}");
    assert!(!nudge.contains("checks synchronously"), "{nudge}");
    let _ = hub.stop_active_swarm(&repo_id);
}
