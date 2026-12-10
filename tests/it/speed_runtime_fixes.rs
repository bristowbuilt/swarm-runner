#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration tests assert invariants directly"
)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use swarm_runner::adapters::broker::{AddWorkerParams, SwarmBroker};
use swarm_runner::adapters::drivers::acp::AcpDriver;
use swarm_runner::adapters::drivers::{
    ActivityEvent, BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest,
};
use swarm_runner::adapters::jigs::CheckStatus;
use swarm_runner::adapters::supervisor::{AttachedRunOptions, SwarmSupervisor};
use swarm_runner::core::check_mode::CheckMode;
use swarm_runner::core::providers::ModelsConfig;
use swarm_runner::core::reasoning::ReasoningEffort;
use swarm_runner::core::types::{MemberName, RoleId, WorkspaceMode};
use tempfile::TempDir;
use tokio::sync::{Mutex, watch};

fn write_executable(path: &Path, body: &str) {
    fs::write(path, body).expect("write script");
    let mut perms = fs::metadata(path).expect("stat").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).expect("chmod");
}

fn init_git_repo(dir: &Path) {
    let run = |args: &[&str]| {
        let st = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git");
        assert!(st.success(), "git {args:?} failed");
    };
    run(&["init", "-b", "main"]);
    run(&["config", "user.email", "test@example.com"]);
    run(&["config", "user.name", "Test"]);
}

struct PrematureParkExecutor {
    broker: Arc<SwarmBroker>,
    worker_turns: Arc<AtomicUsize>,
    worker_prompts: Arc<Mutex<Vec<String>>>,
}

impl TurnExecutor for PrematureParkExecutor {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_> {
        let broker = Arc::clone(&self.broker);
        let turns = Arc::clone(&self.worker_turns);
        let prompts = Arc::clone(&self.worker_prompts);
        Box::pin(async move {
            if !req.member.is_coordinator() {
                prompts.lock().await.push(req.user_message.clone());
                let turn = turns.fetch_add(1, Ordering::SeqCst) + 1;
                if turn == 1 {
                    // Simulate running a tool that backgrounds a command and ending turn silently.
                    if let Some(tx) = &req.activity_tx {
                        let _ = tx.send(ActivityEvent {
                            kind: "tool".to_owned(),
                            summary: "running cargo test".to_owned(),
                        });
                    }
                } else if turn == 2 {
                    // Simulate posting a progress-only `[fyi]` and ending turn prematurely.
                    let _ = broker.post_message(
                        &req.member,
                        Some("main"),
                        "[fyi] Re-running full tests now before handing off.",
                    );
                } else if turn == 3 {
                    let _ = broker.post_message(
                        &req.member,
                        Some("main"),
                        "@coordinator [done] Finished synchronously and verified.",
                    );
                }
            }
            Ok(TurnOutcome {
                session_id: Some(format!("sid-{}", req.member)),
                final_text: "end_turn".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

#[tokio::test]
async fn supervisor_auto_continues_silent_and_fyi_premature_worker_parks() {
    let tmp = TempDir::new().expect("tempdir");
    let (broker, coord_token) = SwarmBroker::open_in_memory_with_models_config(
        tmp.path().to_path_buf(),
        tmp.path().to_path_buf(),
        ModelsConfig::default(),
    )
    .expect("broker");
    let broker = Arc::new(broker);
    let coord = MemberName::coordinator();

    let executor = Arc::new(PrematureParkExecutor {
        broker: Arc::clone(&broker),
        worker_turns: Arc::new(AtomicUsize::new(0)),
        worker_prompts: Arc::new(Mutex::new(Vec::new())),
    });
    let supervisor = SwarmSupervisor::new(Arc::clone(&executor));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let broker_for_run = Arc::clone(&broker);
    let run_handle = tokio::spawn(async move {
        supervisor
            .run_attached(
                broker_for_run,
                AttachedRunOptions {
                    goal: "Test auto-continue".to_owned(),
                    mcp_url: "http://127.0.0.1:1/mcp".to_owned(),
                    board_url: "http://127.0.0.1:1".to_owned(),
                    coord_token,
                    driver_override: None,
                    model_override: None,
                    watchdog_interval: Duration::from_secs(120),
                    resume: false,
                },
                shutdown_rx,
            )
            .await
    });

    tokio::time::sleep(Duration::from_millis(60)).await;
    broker
        .add_worker(
            &coord,
            AddWorkerParams {
                name: "builder-1".to_owned(),
                role: RoleId::Builder,
                brief: "Implement feature and post [done]".to_owned(),
                workspace: WorkspaceMode::Inherit,
                model: None,
                channels: Vec::new(),
                fork: None,
                owned_paths: Vec::new(),
            },
        )
        .expect("add builder-1");

    // Default auto-continue delay is 2500ms per continuation; 2 auto-continues take ~5s total.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(9);
    while executor.worker_turns.load(Ordering::SeqCst) < 3 && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let _ = shutdown_tx.send(true);
    let _ = run_handle.await.expect("supervisor join");

    assert_eq!(
        executor.worker_turns.load(Ordering::SeqCst),
        3,
        "worker should auto-continue after silent work park (turn 1) and progress [fyi] park (turn 2), then stop on [done] (turn 3)"
    );
    let prompts = executor.worker_prompts.lock().await.clone();
    assert!(prompts[1].contains("ended without posting"));
    assert!(prompts[2].contains("progress-only `[fyi]`"));
}

#[tokio::test]
async fn acp_reasoning_effort_falls_back_to_antigravity_thought_level() {
    let tmp = TempDir::new().expect("tempdir");
    let log_path = tmp.path().join("acp_rpc.log");
    let script_path = tmp.path().join("fake_acp_thought.sh");
    let script = format!(
        r#"#!/bin/sh
LOG="{}"
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$LOG"
  case "$line" in
    *'"method":"initialize"'*)
      printf '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":1}}}}\n' ;;
    *'"method":"session/new"'*)
      printf '{{"jsonrpc":"2.0","id":3,"result":{{"sessionId":"s-ag-1"}}}}\n' ;;
    *'"configId":"reasoning_effort"'*)
      printf '{{"jsonrpc":"2.0","id":40,"error":{{"code":-32602,"message":"unknown configId reasoning_effort"}}}}\n' ;;
    *'"configId":"thought_level"'*)
      printf '{{"jsonrpc":"2.0","id":41,"result":{{"ok":true}}}}\n' ;;
    *'"method":"session/prompt"'*)
      printf '{{"jsonrpc":"2.0","id":5,"result":{{"stopReason":"end_turn"}}}}\n' ;;
  esac
done
"#,
        log_path.display()
    );
    write_executable(&script_path, &script);

    let driver = AcpDriver::with_hub_home(tmp.path().join("hub"));
    let req = TurnRequest {
        member: MemberName::parse_any("coordinator").expect("member"),
        role: RoleId::Coordinator,
        driver: "acp".to_owned(),
        model: String::new(),
        acp_command: vec![script_path.to_string_lossy().into_owned()],
        billing: None,
        cwd: tmp.path().to_path_buf(),
        run_dir: tmp.path().to_path_buf(),
        system_prompt: String::new(),
        user_message: "hi".to_owned(),
        attachments: Vec::new(),
        mcp_url: String::new(),
        mcp_token: String::new(),
        resume_session_id: None,
        fork_session: false,
        read_only: false,
        keep_warm: false,
        reasoning_effort: Some(ReasoningEffort::Low),
        activity_tx: None,
    };

    let out = driver.run_turn(req).await.expect("acp turn");
    assert_eq!(out.session_id.as_deref(), Some("s-ag-1"));
    let rpc_log = fs::read_to_string(&log_path).expect("read rpc log");
    assert!(rpc_log.contains(r#""configId":"reasoning_effort""#));
    assert!(
        rpc_log.contains(r#""configId":"thought_level""#) && rpc_log.contains(r#""value":"low""#),
        "must fall back to Antigravity thought_level=low on reasoning_effort error, log:\n{rpc_log}"
    );
}

#[tokio::test]
async fn acp_warm_pool_evicts_oldest_idle_worker_above_capacity() {
    let tmp = TempDir::new().expect("tempdir");
    let pid_log = tmp.path().join("pids.log");
    let script_path = tmp.path().join("fake_acp_lru.sh");
    let script = format!(
        r#"#!/bin/sh
LOG="{}"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":1}}}}\n' ;;
    *'"method":"session/new"'*)
      printf '{{"jsonrpc":"2.0","id":3,"result":{{"sessionId":"s-lru-'"$$"'"}}}}\n' ;;
    *'"method":"session/resume"'*)
      printf '{{"jsonrpc":"2.0","id":3,"result":{{"sessionId":"s-lru-'"$$"'"}}}}\n' ;;
    *'"method":"session/prompt"'*)
      ID=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '%s\n' "$$" >> "$LOG"
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn"}}}}\n' "$ID" ;;
  esac
done
"#,
        pid_log.display()
    );
    write_executable(&script_path, &script);

    let driver = AcpDriver::with_hub_home(tmp.path().join("hub"));
    let make_req = |name: &str| TurnRequest {
        member: MemberName::parse_any(name).expect("member"),
        role: RoleId::Builder,
        driver: "acp".to_owned(),
        model: String::new(),
        acp_command: vec![script_path.to_string_lossy().into_owned()],
        billing: None,
        cwd: tmp.path().to_path_buf(),
        run_dir: tmp.path().to_path_buf(),
        system_prompt: String::new(),
        user_message: "ping".to_owned(),
        attachments: Vec::new(),
        mcp_url: String::new(),
        mcp_token: String::new(),
        resume_session_id: None,
        fork_session: false,
        read_only: false,
        keep_warm: true,
        reasoning_effort: None,
        activity_tx: None,
    };

    // Default cap is 4 warm workers: spawn 5 distinct workers -> w1 (LRU) must be evicted while w5 stays warm.
    for name in ["w1", "w2", "w3", "w4", "w5"] {
        driver.run_turn(make_req(name)).await.expect("initial turn");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Re-running w5 must reuse its warm PID; re-running w1 must spawn a fresh PID because w1 was evicted.
    driver.run_turn(make_req("w5")).await.expect("w5 warm turn");
    driver
        .run_turn(make_req("w1"))
        .await
        .expect("w1 respawned turn");
    driver.shutdown_run(tmp.path()).await;

    let pids: Vec<String> = fs::read_to_string(&pid_log)
        .expect("pids")
        .lines()
        .map(ToOwned::to_owned)
        .collect();
    assert_eq!(pids.len(), 7, "expected 7 turns logged: {pids:?}");
    assert_eq!(pids[4], pids[5], "w5 should stay warm with identical PID");
    assert_ne!(
        pids[0], pids[6],
        "w1 should have been LRU-evicted and respawned with a new PID"
    );
}

#[test]
fn clean_commit_full_check_cache_reuses_pass_for_qa_and_invalidates_on_dirty_or_force() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join(".swarm/jigs/counter")).expect("mkdir");
    init_git_repo(&repo);

    let count_file = tmp.path().join("jig_runs.count");
    let jig_script = format!(
        "#!/bin/sh\necho x >> \"{}\"\nexit 0\n",
        count_file.display()
    );
    write_executable(&repo.join(".swarm/jigs/counter/check"), &jig_script);
    fs::write(
        repo.join(".swarm.toml"),
        "[project]\nname = \"cache-test\"\njigs = [\"counter\"]\n",
    )
    .expect("write .swarm.toml");
    fs::write(repo.join("README.md"), "hello\n").expect("write readme");
    Command::new("git")
        .args(["add", "-A"])
        .current_dir(&repo)
        .status()
        .expect("git add");
    Command::new("git")
        .args(["commit", "-m", "init"])
        .current_dir(&repo)
        .status()
        .expect("git commit");

    let run_dir = tmp.path().join("run");
    fs::create_dir_all(&run_dir).expect("run dir");
    let (broker, _tok) =
        SwarmBroker::open_with_models_config(repo.clone(), run_dir, ModelsConfig::default())
            .expect("open broker");
    broker
        .set_inherit_workspace_consent(true)
        .expect("inherit consent");
    let coord = MemberName::coordinator();

    broker
        .add_worker(
            &coord,
            AddWorkerParams {
                name: "builder-1".to_owned(),
                role: RoleId::Builder,
                brief: "build".to_owned(),
                workspace: WorkspaceMode::Inherit,
                model: None,
                channels: Vec::new(),
                fork: None,
                owned_paths: Vec::new(),
            },
        )
        .expect("add builder");
    broker
        .add_worker(
            &coord,
            AddWorkerParams {
                name: "qa-1".to_owned(),
                role: RoleId::Qa,
                brief: "verify".to_owned(),
                workspace: WorkspaceMode::Inherit,
                model: None,
                channels: Vec::new(),
                fork: None,
                owned_paths: Vec::new(),
            },
        )
        .expect("add qa");

    let builder = MemberName::parse_any("builder-1").expect("builder");
    let qa = MemberName::parse_any("qa-1").expect("qa");
    let runs = || fs::read_to_string(&count_file).map_or(0, |s| s.lines().count());

    // 1. Builder runs full check on clean commit -> jig executes once.
    let r1 = broker
        .run_checks_with_options(&builder, None, true, None, CheckMode::Full, false)
        .expect("builder full check");
    assert_eq!(r1.status, CheckStatus::Pass);
    assert_eq!(runs(), 1);

    // 2. QA targets builder-1 on the exact same clean commit -> permitted AND instant cache hit!
    let r2 = broker
        .run_checks_with_options(&qa, None, true, Some(&builder), CheckMode::Full, false)
        .expect("qa targeted full check");
    assert_eq!(r2.status, CheckStatus::Pass);
    assert_eq!(
        runs(),
        1,
        "QA full check on identical clean commit must hit cache instead of re-running jig"
    );

    // 3. Explicit force=true bypasses cache and re-runs jig.
    let r3 = broker
        .run_checks_with_options(&qa, None, true, Some(&builder), CheckMode::Full, true)
        .expect("qa forced full check");
    assert_eq!(r3.status, CheckStatus::Pass);
    assert_eq!(runs(), 2, "force=true must bypass full-check cache");

    // 4. Adding an untracked file invalidates cache and runs jig fresh.
    fs::write(repo.join("untracked.txt"), "dirty\n").expect("write dirty");
    let r4 = broker
        .run_checks_with_options(&qa, None, true, Some(&builder), CheckMode::Full, false)
        .expect("qa dirty full check");
    assert_eq!(r4.status, CheckStatus::Pass);
    assert_eq!(
        runs(),
        3,
        "dirty/untracked file must bypass full-check cache"
    );
}
