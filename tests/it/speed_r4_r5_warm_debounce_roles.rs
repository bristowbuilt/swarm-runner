#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "integration tests use expect/unwrap for explicit failure diagnostics"
)]

use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tempfile::TempDir;
use tokio::sync::{Mutex, watch};

use swarm_runner::adapters::broker::{AddWorkerParams, SwarmBroker};
use swarm_runner::adapters::drivers::acp::AcpDriver;
use swarm_runner::adapters::drivers::pi_rpc::PiRpcDriver;
use swarm_runner::adapters::drivers::{
    BoxTurnFuture, BoxUnitFuture, TurnExecutor, TurnOutcome, TurnRequest,
};
use swarm_runner::adapters::supervisor::{AttachedRunOptions, SwarmSupervisor};
use swarm_runner::core::packs::compose_coordinator_kickoff_prompt;
use swarm_runner::core::providers::ModelsConfig;
use swarm_runner::core::reasoning::ReasoningEffort;
use swarm_runner::core::types::{MemberName, RoleId, WorkflowMode, WorkspaceMode};

#[cfg(unix)]
#[tokio::test]
async fn warm_acp_worker_reuses_subprocess_across_turns_and_tears_down_on_release() {
    let tmp = TempDir::new().expect("tempdir");
    let run_dir = tmp.path().join("run");
    fs::create_dir_all(&run_dir).expect("mkdir run");
    let init_log = tmp.path().join("acp_init.log");
    let effort_log = tmp.path().join("acp_effort.log");

    let script = format!(
        r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      echo "$$" >> "{init_log}"
      printf '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":1,"authMethods":[]}}}}\n'
      ;;
    *'"method":"session/new"'*)
      printf '{{"jsonrpc":"2.0","id":3,"result":{{"sessionId":"warm-acp-sess"}}}}\n'
      ;;
    *'"configId":"reasoning_effort"'*)
      echo "$line" >> "{effort_log}"
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
      ;;
    *'"method":"session/set_config_option"'*|*'"method":"session/set_model"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"sessionUpdate":"agent_message_chunk","content":{{"text":"pid=%s id=%s"}}}}}}}}\n' "$$" "$id"
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn"}}}}\n' "$id"
      ;;
  esac
done
"#,
        init_log = init_log.display(),
        effort_log = effort_log.display(),
    );

    let driver = AcpDriver::with_hub_home(tmp.path().join("hub"));
    let member = MemberName::parse_any("builder-1").expect("member");
    let make_req = |msg: &str, sid: Option<String>| TurnRequest {
        member: member.clone(),
        role: RoleId::Builder,
        driver: "acp".to_owned(),
        model: "neon".to_owned(),
        acp_command: vec!["sh".to_owned(), "-c".to_owned(), script.clone()],
        billing: None,
        cwd: tmp.path().to_path_buf(),
        run_dir: run_dir.clone(),
        system_prompt: "sys".to_owned(),
        user_message: msg.to_owned(),
        attachments: Vec::new(),
        mcp_url: String::new(),
        mcp_token: String::new(),
        resume_session_id: sid,
        fork_session: false,
        read_only: false,
        keep_warm: true,
        reasoning_effort: Some(ReasoningEffort::High),
        activity_tx: None,
    };

    let t1 = driver
        .run_turn(make_req("turn 1", None))
        .await
        .expect("turn 1");
    assert_eq!(t1.session_id.as_deref(), Some("warm-acp-sess"));
    assert!(t1.final_text.contains("id=5"), "turn 1: {}", t1.final_text);

    // Turn 2 reuses the exact same warm subprocess (same PID, monotonic id=6, no second initialize!).
    let t2 = driver
        .run_turn(make_req("turn 2", t1.session_id.clone()))
        .await
        .expect("turn 2");
    assert!(t2.final_text.contains("id=6"), "turn 2: {}", t2.final_text);

    let pid1 = t1.final_text.split_whitespace().next().expect("pid1");
    let pid2 = t2.final_text.split_whitespace().next().expect("pid2");
    assert_eq!(pid1, pid2, "warm ACP worker must reuse the same PID");

    let inits: Vec<String> = fs::read_to_string(&init_log)
        .expect("read init log")
        .lines()
        .map(ToOwned::to_owned)
        .collect();
    assert_eq!(
        inits.len(),
        1,
        "initialize must only run once across warm turns: {inits:?}"
    );
    let effort_seen = fs::read_to_string(&effort_log).expect("effort log");
    assert!(
        effort_seen.contains("\"value\":\"high\""),
        "ACP effort: {effort_seen}"
    );

    // Release worker tears down the warm child cleanly so Turn 3 spawns a fresh PID.
    driver.release_worker(&run_dir, &member).await;
    let t3 = driver
        .run_turn(make_req("turn 3", None))
        .await
        .expect("turn 3");
    let pid3 = t3.final_text.split_whitespace().next().expect("pid3");
    assert_ne!(pid1, pid3, "release_worker must terminate warm process");

    driver.shutdown_run(&run_dir).await;
}

#[cfg(unix)]
#[tokio::test]
async fn warm_pi_rpc_worker_reuses_subprocess_across_turns_and_shuts_down_cleanly() {
    let tmp = TempDir::new().expect("tempdir");
    let run_dir = tmp.path().join("run");
    fs::create_dir_all(&run_dir).expect("mkdir run");
    let spawn_log = tmp.path().join("pi_spawn.log");

    let script = format!(
        r#"
echo "$$" >> "{spawn_log}"
while IFS= read -r line; do
  case "$line" in
    *'"type":"prompt"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
      printf '{{"id":"%s","type":"response","command":"prompt","success":true,"data":{{"sessionId":"warm-pi-sess"}}}}\n' "$id"
      printf '{{"type":"message_update","assistantMessageEvent":{{"type":"text_delta","delta":"pid=%s prompt=%s"}}}}\n' "$$" "$id"
      printf '{{"type":"agent_end","messages":[]}}\n'
      ;;
  esac
done
"#,
        spawn_log = spawn_log.display(),
    );

    let driver = PiRpcDriver::with_hub_home(tmp.path().join("hub"));
    let member = MemberName::parse_any("reviewer").expect("member");
    let make_req = |msg: &str| TurnRequest {
        member: member.clone(),
        role: RoleId::Reviewer,
        driver: "pi".to_owned(),
        model: "anthropic/claude-sonnet-4".to_owned(),
        acp_command: vec!["sh".to_owned(), "-c".to_owned(), script.clone()],
        billing: None,
        cwd: tmp.path().to_path_buf(),
        run_dir: run_dir.clone(),
        system_prompt: "sys".to_owned(),
        user_message: msg.to_owned(),
        attachments: Vec::new(),
        mcp_url: String::new(),
        mcp_token: String::new(),
        resume_session_id: None,
        fork_session: false,
        read_only: false,
        keep_warm: true,
        reasoning_effort: Some(ReasoningEffort::High),
        activity_tx: None,
    };

    let t1 = driver.run_turn(make_req("first")).await.expect("pi turn 1");
    assert!(
        t1.final_text.contains("prompt=prompt-1"),
        "t1: {}",
        t1.final_text
    );

    let t2 = driver
        .run_turn(make_req("second"))
        .await
        .expect("pi turn 2");
    assert!(
        t2.final_text.contains("prompt=prompt-2"),
        "t2: {}",
        t2.final_text
    );

    let pid1 = t1.final_text.split_whitespace().next().expect("pid1");
    let pid2 = t2.final_text.split_whitespace().next().expect("pid2");
    assert_eq!(pid1, pid2, "warm Pi worker must reuse the same PID");

    let spawns: Vec<String> = fs::read_to_string(&spawn_log)
        .expect("spawn log")
        .lines()
        .map(ToOwned::to_owned)
        .collect();
    assert_eq!(
        spawns.len(),
        1,
        "Pi subprocess must spawn only once: {spawns:?}"
    );

    driver.shutdown_run(&run_dir).await;
    let t3 = driver.run_turn(make_req("third")).await.expect("pi turn 3");
    let pid3 = t3.final_text.split_whitespace().next().expect("pid3");
    assert_ne!(pid1, pid3, "shutdown_run must terminate warm Pi worker");
    driver.shutdown_run(&run_dir).await;
}

#[derive(Debug, Default)]
struct DebounceProbeExecutor {
    worker_messages: Arc<Mutex<Vec<String>>>,
    shutdown_calls: Arc<AtomicUsize>,
    coord_done: Arc<AtomicUsize>,
}

impl TurnExecutor for DebounceProbeExecutor {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_> {
        let msgs = Arc::clone(&self.worker_messages);
        let coord_done = Arc::clone(&self.coord_done);
        Box::pin(async move {
            if req.member.is_coordinator() {
                coord_done.fetch_add(1, Ordering::SeqCst);
            } else {
                msgs.lock().await.push(req.user_message);
            }
            Ok(TurnOutcome {
                session_id: Some(format!("sid-{}", req.member)),
                final_text: "ok".to_owned(),
                quota_exhausted: false,
            })
        })
    }

    fn shutdown_run<'a>(&'a self, _run_dir: &'a std::path::Path) -> BoxUnitFuture<'a> {
        let count = Arc::clone(&self.shutdown_calls);
        Box::pin(async move {
            count.fetch_add(1, Ordering::SeqCst);
        })
    }
}

#[tokio::test]
async fn supervisor_debounces_rapid_back_to_back_mentions_into_single_turn_and_calls_shutdown() {
    let tmp = TempDir::new().expect("tempdir");
    let (broker, coord_token) = SwarmBroker::open_in_memory_with_models_config(
        tmp.path().to_path_buf(),
        tmp.path().to_path_buf(),
        ModelsConfig::default(),
    )
    .expect("broker");
    let broker = Arc::new(broker);
    let coord = MemberName::coordinator();

    let executor = Arc::new(DebounceProbeExecutor::default());
    let supervisor = SwarmSupervisor::new(Arc::clone(&executor));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let broker_for_run = Arc::clone(&broker);
    let run_handle = tokio::spawn(async move {
        supervisor
            .run_attached(
                broker_for_run,
                AttachedRunOptions {
                    goal: "Test debounce".to_owned(),
                    mcp_url: "http://127.0.0.1:1/mcp".to_owned(),
                    board_url: "http://127.0.0.1:1".to_owned(),
                    coord_token,
                    driver_override: None,
                    model_override: None,
                    watchdog_interval: Duration::from_secs(60),
                    resume: false,
                },
                shutdown_rx,
            )
            .await
    });

    // Wait briefly for supervisor event loop to start.
    tokio::time::sleep(Duration::from_millis(60)).await;

    let added = broker
        .add_worker(
            &coord,
            AddWorkerParams {
                name: "builder-1".to_owned(),
                role: RoleId::Builder,
                brief: "Initial assignment".to_owned(),
                workspace: WorkspaceMode::Inherit,
                model: None,
                channels: Vec::new(),
                fork: None,
                owned_paths: Vec::new(),
            },
        )
        .expect("add builder-1");

    // Wait for builder-1 to finish its initial turn and park in Waiting.
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(executor.worker_messages.lock().await.len(), 1);

    // Fire 3 rapid back-to-back mentions within ~30ms -> must collapse into ONE wakeup turn!
    for idx in 1..=3 {
        broker
            .post_message(
                &coord,
                Some("main"),
                &format!("@{} rapid update #{idx}", added.name),
            )
            .expect("post rapid mention");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Wait past the 1200ms default debounce window so the batched wakeup executes.
    tokio::time::sleep(Duration::from_millis(1500)).await;

    let captured = executor.worker_messages.lock().await.clone();
    assert_eq!(
        captured.len(),
        2,
        "3 rapid mentions must collapse into 1 batched wakeup turn (total 2 incl. initial), got: {captured:?}"
    );
    assert!(captured[1].contains("rapid update #1"));
    assert!(captured[1].contains("rapid update #2"));
    assert!(captured[1].contains("rapid update #3"));

    let _ = shutdown_tx.send(true);
    let _ = run_handle.await.expect("supervisor join");
    assert!(
        executor.shutdown_calls.load(Ordering::SeqCst) >= 1,
        "supervisor must call executor.shutdown_run on exit"
    );
}

#[test]
fn r5_role_packs_and_kickoff_enforce_vertical_slices_and_fast_routing() {
    // The kickoff names the roles the mode allows, taken from the mode table.
    for mode in [
        WorkflowMode::Standard,
        WorkflowMode::DesignIteration,
        WorkflowMode::QuickFix,
    ] {
        let kickoff = compose_coordinator_kickoff_prompt(mode, "Do the thing");
        assert!(kickoff.contains(mode.as_str()));
        assert!(kickoff.contains(&mode.allowed_roles_list()), "{kickoff}");
    }
    let kickoff_qf = compose_coordinator_kickoff_prompt(WorkflowMode::QuickFix, "Fix crash");
    assert!(!kickoff_qf.contains("spec-author"), "{kickoff_qf}");
}
