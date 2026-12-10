#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration tests assert invariants directly"
)]

//! A parked worker is judged on its own: it gets nudged about an unanswered assignment even
//! while other workers are busy, a working member is never nudged, and nudges stay bounded.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use swarm_runner::adapters::broker::{
    AddWorkerParams, BrokerEvent, DesignCheckAnswer, SwarmBroker,
};
use swarm_runner::adapters::drivers::acp::AcpDriver;
use swarm_runner::adapters::drivers::pi_rpc::PiRpcDriver;
use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::hub::SwarmHub;
use swarm_runner::core::board::StallDiagnosis;
use swarm_runner::core::escalation::{EscalationCategory, EscalationStatus};
use swarm_runner::core::providers::ModelsConfig;
use swarm_runner::core::types::{
    MemberName, MemberState, ProofTier, RoleId, Seq, WorkflowMode, WorkspaceMode,
};
use tempfile::TempDir;

fn broker_with_two_builders(tmp: &TempDir) -> (Arc<SwarmBroker>, MemberName, MemberName) {
    let (broker, _token) = SwarmBroker::open_in_memory_with_models_config(
        tmp.path().to_path_buf(),
        tmp.path().to_path_buf(),
        ModelsConfig::default(),
    )
    .expect("broker");
    let mut names = Vec::new();
    for name in ["builder-1", "builder-2"] {
        let added = broker
            .add_worker(
                &MemberName::coordinator(),
                AddWorkerParams {
                    name: name.to_owned(),
                    role: RoleId::Builder,
                    brief: "Implement your slice and report back".to_owned(),
                    model: None,
                    workspace: WorkspaceMode::Inherit,
                    channels: Vec::new(),
                    fork: None,
                    owned_paths: Vec::new(),
                },
            )
            .expect("add worker");
        names.push(added.name);
    }
    let parked = names.pop().expect("builder-2");
    let working = names.pop().expect("builder-1");
    broker
        .set_member_state(&MemberName::coordinator(), MemberState::Waiting, None)
        .expect("park coordinator");
    broker
        .set_member_state(&working, MemberState::Working, None)
        .expect("builder-1 working");
    broker
        .set_member_state(&parked, MemberState::Waiting, None)
        .expect("builder-2 parked");
    (Arc::new(broker), working, parked)
}

fn stall_posts(broker: &SwarmBroker) -> Vec<String> {
    broker
        .read_board(&MemberName::coordinator(), Seq::ZERO, Some("*"), 200)
        .expect("read board")
        .into_iter()
        .filter(|p| p.signals.is_stall())
        .map(|p| p.text)
        .collect()
}

#[test]
fn parked_worker_with_unanswered_assignment_is_diagnosed_while_another_works() {
    let tmp = TempDir::new().expect("tempdir");
    let (broker, working, parked) = broker_with_two_builders(&tmp);

    let diagnosis = broker
        .check_stall_with_window(Duration::from_secs(60))
        .expect("check stall");
    assert!(
        matches!(diagnosis, StallDiagnosis::UnansweredMention { ref target, .. } if target == &parked),
        "parked builder-2 must be diagnosed even though builder-1 is working: {diagnosis:?}"
    );

    // Once the parked worker answers, only the working member is left, and it is never nudged
    // even though its own assignment is still unanswered.
    broker
        .post_message(&parked, Some("main"), "@coordinator [done] slice finished")
        .expect("builder-2 answers");
    assert_eq!(
        broker
            .check_stall_with_window(Duration::from_secs(60))
            .expect("check stall"),
        StallDiagnosis::HealthyActive
    );

    // A heartbeat counts as working too: a Waiting member that is streaming activity is left alone.
    broker
        .set_member_state(&working, MemberState::Waiting, None)
        .expect("builder-1 waiting");
    broker.emit_activity(working, "tool".to_owned(), "cargo test".to_owned());
    assert_eq!(
        broker
            .check_stall_with_window(Duration::from_secs(60))
            .expect("check stall"),
        StallDiagnosis::HealthyActive
    );
}

#[tokio::test]
async fn watchdog_nudges_parked_worker_a_bounded_number_of_times_while_others_stream() {
    let tmp = TempDir::new().expect("tempdir");
    let (broker, working, parked) = broker_with_two_builders(&tmp);

    let watchdog = broker.spawn_stall_watchdog(Duration::from_millis(30));
    // builder-1 keeps streaming activity, which used to keep the whole swarm "healthy".
    for _ in 0..40 {
        broker.emit_activity(working.clone(), "tool".to_owned(), "compiling".to_owned());
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    watchdog.abort();

    let stalls = stall_posts(&broker);
    assert!(
        stalls
            .first()
            .is_some_and(|t| t.starts_with(&format!("@{parked} [stall]"))),
        "first nudge goes to the parked worker: {stalls:?}"
    );
    assert!(
        stalls.len() <= 3,
        "nudges per unanswered mention are capped: {stalls:?}"
    );
    assert!(
        !stalls.iter().any(|t| t.contains(&format!("@{working}"))),
        "the working member is never nudged: {stalls:?}"
    );
}

fn open_broker(tmp: &TempDir) -> Arc<SwarmBroker> {
    let (broker, _token) = SwarmBroker::open_in_memory_with_models_config(
        tmp.path().to_path_buf(),
        tmp.path().to_path_buf(),
        ModelsConfig::default(),
    )
    .expect("broker");
    Arc::new(broker)
}

fn add_builder(broker: &SwarmBroker, name: &str) -> MemberName {
    broker
        .add_worker(
            &MemberName::coordinator(),
            AddWorkerParams {
                name: name.to_owned(),
                role: RoleId::Builder,
                brief: "Implement your slice and report back".to_owned(),
                model: None,
                workspace: WorkspaceMode::Inherit,
                channels: Vec::new(),
                fork: None,
                owned_paths: Vec::new(),
            },
        )
        .expect("add worker")
        .name
}

fn set_state(broker: &SwarmBroker, name: &MemberName, state: MemberState) {
    broker.set_member_state(name, state, None).expect("state");
}

/// Runs the watchdog for `ticks` intervals of 30 ms while `busy` keeps streaming activity.
async fn run_watchdog(broker: &Arc<SwarmBroker>, busy: Option<&MemberName>, ticks: u32) {
    let watchdog = broker.spawn_stall_watchdog(Duration::from_millis(30));
    for _ in 0..ticks * 3 {
        if let Some(member) = busy {
            broker.emit_activity(member.clone(), "tool".to_owned(), "compiling".to_owned());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    watchdog.abort();
}

#[tokio::test]
async fn two_parked_workers_are_each_nudged_while_a_third_works() {
    let tmp = TempDir::new().expect("tempdir");
    let broker = open_broker(&tmp);
    let b1 = add_builder(&broker, "builder-1");
    let b2 = add_builder(&broker, "builder-2");
    let b3 = add_builder(&broker, "builder-3");
    set_state(&broker, &MemberName::coordinator(), MemberState::Waiting);
    set_state(&broker, &b1, MemberState::Waiting);
    set_state(&broker, &b2, MemberState::Waiting);
    set_state(&broker, &b3, MemberState::Working);

    run_watchdog(&broker, Some(&b3), 12).await;

    let stalls = stall_posts(&broker);
    for parked in [&b1, &b2] {
        assert_eq!(
            stalls
                .iter()
                .filter(|t| t.starts_with(&format!("@{parked} [stall]")))
                .count(),
            1,
            "@{parked} gets exactly one direct nudge: {stalls:?}"
        );
    }
    assert!(
        !stalls.iter().any(|t| t.contains(&format!("@{b3}"))),
        "the working member is never nudged: {stalls:?}"
    );
    let escalations: Vec<&String> = stalls
        .iter()
        .filter(|t| t.starts_with("@coordinator"))
        .collect();
    assert!(
        escalations
            .iter()
            .any(|t| t.contains("`@builder-1`") && t.contains("`@builder-2`")),
        "one combined escalation names both stuck workers: {escalations:?}"
    );
    // Each mention has its own budget of 3 alerts: 1 nudge + 2 combined escalations.
    assert_eq!(escalations.len(), 2, "{stalls:?}");
    assert_eq!(stalls.len(), 4, "{stalls:?}");
}

#[tokio::test]
async fn ten_workers_parked_on_one_all_post_are_all_nudged() {
    let tmp = TempDir::new().expect("tempdir");
    let broker = open_broker(&tmp);
    let workers: Vec<MemberName> = (1..=10)
        .map(|i| add_builder(&broker, &format!("builder-{i}")))
        .collect();
    for w in &workers {
        broker
            .post_message(
                w,
                Some("main"),
                "@coordinator [done] phase 1 slice finished",
            )
            .expect("phase 1 done");
        set_state(&broker, w, MemberState::Waiting);
    }
    broker
        .post_message(
            &MemberName::coordinator(),
            Some("main"),
            "@all start phase 2",
        )
        .expect("phase 2");
    // The coordinator keeps working, so the swarm as a whole is healthy.
    set_state(&broker, &MemberName::coordinator(), MemberState::Working);

    run_watchdog(&broker, None, 6).await;

    let stalls = stall_posts(&broker);
    for w in &workers {
        assert!(
            stalls
                .iter()
                .any(|t| t.starts_with(&format!("@{w} [stall]"))),
            "@{w} must be nudged: {stalls:?}"
        );
    }
    let escalation = stalls
        .iter()
        .find(|t| t.starts_with("@coordinator"))
        .expect("an escalation");
    for w in &workers {
        assert!(
            escalation.contains(&format!("`@{w}`")),
            "one escalation names every stuck worker: {escalation}"
        );
    }
}

#[tokio::test]
async fn whole_swarm_stall_is_reported_after_a_mention_exhausts_its_alerts() {
    let tmp = TempDir::new().expect("tempdir");
    let broker = open_broker(&tmp);
    let b1 = add_builder(&broker, "builder-1");
    let b2 = add_builder(&broker, "builder-2");
    broker
        .post_message(&b2, Some("main"), "@coordinator [done] slice finished")
        .expect("b2 done");
    set_state(&broker, &MemberName::coordinator(), MemberState::Waiting);
    set_state(&broker, &b1, MemberState::Waiting);
    set_state(&broker, &b2, MemberState::Waiting);

    let report = broker
        .stall_report_with_window(Duration::ZERO)
        .expect("report");
    assert_eq!(report.stuck.len(), 1, "{report:?}");
    assert!(
        matches!(
            report.swarm,
            StallDiagnosis::CoordinatorUnread { .. } | StallDiagnosis::GlobalIdle { .. }
        ),
        "the stuck mention does not shadow the whole-swarm diagnosis: {report:?}"
    );

    run_watchdog(&broker, None, 10).await;

    let stalls = stall_posts(&broker);
    let mention_alerts = stalls.iter().filter(|t| t.contains("`@builder-1`")).count()
        + stalls
            .iter()
            .filter(|t| t.starts_with(&format!("@{b1} [stall]")))
            .count();
    assert_eq!(mention_alerts, 3, "{stalls:?}");
    assert!(
        stalls
            .iter()
            .any(|t| t.starts_with("@coordinator [stall] all workers")),
        "whole-swarm nudge still fires once the mention is exhausted: {stalls:?}"
    );
}

fn driver_req(tmp: &TempDir, script: String, resume: Option<&str>) -> TurnRequest {
    TurnRequest {
        member: MemberName::parse_any("builder-1").expect("member"),
        role: RoleId::Builder,
        driver: String::new(),
        model: String::new(),
        acp_command: vec!["sh".to_owned(), "-c".to_owned(), script],
        billing: None,
        cwd: tmp.path().to_path_buf(),
        run_dir: tmp.path().join("run"),
        system_prompt: "ROLE-PROMPT".to_owned(),
        user_message: "do the next step".to_owned(),
        attachments: Vec::new(),
        mcp_url: String::new(),
        mcp_token: String::new(),
        resume_session_id: resume.map(ToOwned::to_owned),
        fork_session: false,
        read_only: false,
        keep_warm: false,
        reasoning_effort: None,
        activity_tx: None,
    }
}

/// Fake ACP agent whose `session/resume` succeeds or fails, logging every prompt it receives.
fn acp_script(prompt_log: &std::path::Path, resume_ok: bool) -> String {
    let resume_reply = if resume_ok {
        r#"{"jsonrpc":"2.0","id":3,"result":{}}"#
    } else {
        r#"{"jsonrpc":"2.0","id":3,"error":{"code":-32000,"message":"session not found"}}"#
    };
    format!(
        r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":1,"authMethods":[]}}}}\n' ;;
    *'"method":"session/resume"'*)
      printf '%s\n' '{resume_reply}' ;;
    *'"method":"session/new"'*)
      printf '{{"jsonrpc":"2.0","id":3,"result":{{"sessionId":"fresh-session"}}}}\n' ;;
    *'"method":"session/prompt"'*)
      echo "$line" >> "{log}"
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"sessionUpdate":"agent_message_chunk","content":{{"text":"ok"}}}}}}}}\n'
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn"}}}}\n' "$id" ;;
    *'"id":'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id" ;;
  esac
done
"#,
        log = prompt_log.display(),
    )
}

#[cfg(unix)]
#[tokio::test]
async fn acp_new_session_after_failed_resume_receives_the_role_prompt() {
    let tmp = TempDir::new().expect("tempdir");
    std::fs::create_dir_all(tmp.path().join("run")).expect("run dir");
    let driver = AcpDriver::with_hub_home(tmp.path().join("hub"));

    let failed_log = tmp.path().join("failed.log");
    let out = driver
        .run_turn(driver_req(
            &tmp,
            acp_script(&failed_log, false),
            Some("old-session"),
        ))
        .await
        .expect("turn after failed resume");
    assert_eq!(out.session_id.as_deref(), Some("fresh-session"));
    let prompt = std::fs::read_to_string(&failed_log).expect("prompt log");
    assert!(
        prompt.contains("ROLE-PROMPT"),
        "a new session gets the role prompt: {prompt}"
    );

    let resumed_log = tmp.path().join("resumed.log");
    driver
        .run_turn(driver_req(
            &tmp,
            acp_script(&resumed_log, true),
            Some("old-session"),
        ))
        .await
        .expect("resumed turn");
    let prompt = std::fs::read_to_string(&resumed_log).expect("prompt log");
    assert!(
        !prompt.contains("ROLE-PROMPT"),
        "a resumed session already has it: {prompt}"
    );
    driver.shutdown_run(&tmp.path().join("run")).await;
}

/// Fake pi agent that reports `session` from `get_state` and logs every prompt it receives.
fn pi_script(prompt_log: &std::path::Path, session: &str) -> String {
    format!(
        r#"
while IFS= read -r line; do
  case "$line" in
    *'"type":"get_state"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
      printf '{{"id":"%s","type":"response","command":"get_state","success":true,"data":{{"sessionId":"{session}"}}}}\n' "$id" ;;
    *'"type":"prompt"'*)
      echo "$line" >> "{log}"
      printf '{{"id":"prompt-1","type":"response","command":"prompt","success":true}}\n'
      printf '{{"type":"message_update","assistantMessageEvent":{{"type":"text_delta","delta":"ok"}}}}\n'
      printf '{{"type":"agent_end","messages":[]}}\n' ;;
  esac
done
"#,
        log = prompt_log.display(),
    )
}

#[cfg(unix)]
#[tokio::test]
async fn pi_new_session_after_failed_resume_receives_the_role_prompt() {
    let tmp = TempDir::new().expect("tempdir");
    std::fs::create_dir_all(tmp.path().join("run")).expect("run dir");

    let failed_log = tmp.path().join("pi-failed.log");
    let out = PiRpcDriver::with_hub_home(tmp.path().join("hub"))
        .run_turn(driver_req(
            &tmp,
            pi_script(&failed_log, "brand-new"),
            Some("old-session"),
        ))
        .await
        .expect("pi turn");
    let prompt = std::fs::read_to_string(&failed_log).expect("prompt log");
    assert!(prompt.contains("ROLE-PROMPT"), "{prompt}");
    assert_eq!(
        out.session_id.as_deref(),
        Some("brand-new"),
        "the session pi opened is handed back, not the stale one"
    );

    let resumed_log = tmp.path().join("pi-resumed.log");
    PiRpcDriver::with_hub_home(tmp.path().join("hub"))
        .run_turn(driver_req(
            &tmp,
            pi_script(&resumed_log, "old-session"),
            Some("old-session"),
        ))
        .await
        .expect("pi turn");
    let prompt = std::fs::read_to_string(&resumed_log).expect("prompt log");
    assert!(!prompt.contains("ROLE-PROMPT"), "{prompt}");
}

fn whole_swarm_nudges(broker: &SwarmBroker) -> usize {
    stall_posts(broker)
        .iter()
        .filter(|t| t.starts_with("@coordinator [stall]") && !t.contains("did not respond"))
        .count()
}

/// Two builders that finished and parked, and a parked coordinator.
fn finished_workers(broker: &SwarmBroker) -> Vec<MemberName> {
    let workers: Vec<MemberName> = ["builder-1", "builder-2"]
        .iter()
        .map(|n| add_builder(broker, n))
        .collect();
    for w in &workers {
        broker
            .post_message(w, Some("main"), "@coordinator [done] slice finished")
            .expect("done");
        set_state(broker, w, MemberState::Waiting);
    }
    set_state(broker, &MemberName::coordinator(), MemberState::Waiting);
    workers
}

#[tokio::test]
async fn whole_swarm_nudges_stay_bounded_when_the_coordinator_wakes_and_parks_again() {
    let tmp = TempDir::new().expect("tempdir");
    let broker = open_broker(&tmp);
    finished_workers(&broker);

    // A live coordinator that wakes on every mention, runs a short turn that changes nothing
    // (completion gate failing), and parks again.
    let coordinator = {
        let broker = Arc::clone(&broker);
        tokio::spawn(async move {
            let me = MemberName::coordinator();
            let mut cursor = broker.latest_seq().expect("head");
            loop {
                let Ok(posts) = broker.swarm_wait(&me, cursor, true, None).await else {
                    return;
                };
                if let Some(last) = posts.last() {
                    cursor = last.seq;
                }
                broker.begin_active_turn(&me);
                tokio::time::sleep(Duration::from_millis(5)).await;
                broker.end_active_turn(&me);
            }
        })
    };
    run_watchdog(&broker, None, 40).await;
    coordinator.abort();

    let nudges = whole_swarm_nudges(&broker);
    assert!(
        (1..=3).contains(&nudges),
        "the coordinator's own turns must not restore the budget: {:?}",
        stall_posts(&broker)
    );
}

#[tokio::test]
async fn whole_swarm_budget_is_restored_by_worker_progress_not_by_a_killed_member() {
    let tmp = TempDir::new().expect("tempdir");
    let broker = open_broker(&tmp);
    let workers = finished_workers(&broker);
    let killed = add_builder(&broker, "builder-3");
    broker
        .post_message(&killed, Some("main"), "@coordinator [done] ok")
        .expect("post");
    set_state(&broker, &killed, MemberState::Killed);
    // A tool call left running by the killed member keeps heartbeating.
    let _ghost = broker.tool_call_heartbeat_every(
        &killed,
        Duration::from_millis(5),
        Duration::from_secs(60),
    );

    run_watchdog(&broker, None, 20).await;
    assert_eq!(whole_swarm_nudges(&broker), 3, "{:?}", stall_posts(&broker));

    // A worker posting is real progress and restores the budget.
    broker
        .post_message(
            &workers[0],
            Some("main"),
            "@coordinator found one more thing, fixed it",
        )
        .expect("post");
    run_watchdog(&broker, None, 20).await;
    assert_eq!(whole_swarm_nudges(&broker), 6, "{:?}", stall_posts(&broker));
}

#[tokio::test]
async fn stalled_run_is_handed_to_the_owner_once_when_the_nudges_are_used_up() {
    let tmp = TempDir::new().expect("tempdir");
    let broker = open_broker(&tmp);
    finished_workers(&broker);
    let mut events = broker.subscribe_events();

    // One watchdog for the whole test, as in a run.
    let watchdog = broker.spawn_stall_watchdog(Duration::from_millis(30));
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(whole_swarm_nudges(&broker), 3, "{:?}", stall_posts(&broker));

    // An answer that changes nothing restores the nudges but is not escalated a second time.
    let owner = MemberName::parse_any("owner").expect("owner");
    broker
        .post_message(&owner, Some("main"), "@coordinator carry on")
        .expect("answer");
    tokio::time::sleep(Duration::from_millis(600)).await;
    watchdog.abort();
    assert_eq!(whole_swarm_nudges(&broker), 6, "{:?}", stall_posts(&broker));

    let mut escalations = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let BrokerEvent::EscalationRequested(req) = event {
            escalations.push(req);
        }
    }
    assert_eq!(escalations.len(), 1, "{escalations:?}");
    assert_eq!(
        escalations[0].category,
        swarm_runner::core::escalation::EscalationCategory::UnrecoverableFailure
    );
    assert!(
        escalations[0].summary.contains("stopped making progress"),
        "{escalations:?}"
    );
}

#[tokio::test]
async fn run_waiting_on_the_human_after_an_escalation_is_not_nudged() {
    let tmp = TempDir::new().expect("tempdir");
    let broker = open_broker(&tmp);
    finished_workers(&broker);
    broker
        .request_escalation(
            &MemberName::coordinator(),
            swarm_runner::core::escalation::EscalationCategory::ProductAmbiguity,
            "Which login provider should we ship first?",
            None,
            None,
        )
        .expect("escalate");

    run_watchdog(&broker, None, 10).await;
    assert_eq!(whole_swarm_nudges(&broker), 0, "{:?}", stall_posts(&broker));
}

#[tokio::test]
async fn nothing_is_nudged_once_the_run_is_complete() {
    let tmp = TempDir::new().expect("tempdir");
    let broker = open_broker(&tmp);
    let worker = add_builder(&broker, "builder-1");
    set_state(&broker, &worker, MemberState::Waiting);
    set_state(&broker, &MemberName::coordinator(), MemberState::Waiting);
    // The worker never answered its brief, but the coordinator closed the run anyway.
    broker
        .post_message(&MemberName::coordinator(), Some("main"), "[done] shipped")
        .expect("done");

    let report = broker
        .stall_report_with_window(Duration::ZERO)
        .expect("report");
    assert_eq!(report.swarm, StallDiagnosis::Completed);
    assert!(report.stuck.is_empty(), "{report:?}");

    run_watchdog(&broker, None, 6).await;
    assert!(
        stall_posts(&broker).is_empty(),
        "{:?}",
        stall_posts(&broker)
    );
}

#[tokio::test]
async fn run_with_no_workers_and_a_parked_coordinator_is_nudged_a_bounded_number_of_times() {
    let tmp = TempDir::new().expect("tempdir");
    let broker = open_broker(&tmp);
    // Every coordinator attempt failed at kickoff before it added anyone.
    set_state(&broker, &MemberName::coordinator(), MemberState::Waiting);

    run_watchdog(&broker, None, 15).await;
    assert_eq!(whole_swarm_nudges(&broker), 3, "{:?}", stall_posts(&broker));
}

async fn mcp_call(url: &str, token: &str, tool: &str, arguments: serde_json::Value) {
    let resp = reqwest::Client::new()
        .post(url)
        .bearer_auth(token)
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": tool, "arguments": arguments },
        }))
        .send()
        .await
        .expect("mcp call");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
}

#[tokio::test]
async fn mcp_tool_calls_count_as_activity_but_parking_in_swarm_wait_does_not() {
    let tmp = TempDir::new().expect("tempdir");
    let (broker, token) = SwarmBroker::open_in_memory_with_models_config(
        tmp.path().to_path_buf(),
        tmp.path().to_path_buf(),
        ModelsConfig::default(),
    )
    .expect("broker");
    let broker = Arc::new(broker);
    let app = swarm_runner::adapters::mcp::build_mcp_router(Arc::clone(&broker));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let url = format!("http://{}/mcp", listener.local_addr().expect("addr"));
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let me = MemberName::coordinator();

    mcp_call(
        &url,
        &token,
        "swarm_wait",
        serde_json::json!({ "timeout_ms": 50 }),
    )
    .await;
    assert_eq!(
        broker.last_member_activity(&me),
        None,
        "a member parked in swarm_wait is not busy"
    );

    mcp_call(&url, &token, "read_board", serde_json::json!({})).await;
    assert!(
        broker.last_member_activity(&me).is_some(),
        "every other MCP tool call records a heartbeat"
    );
    server.abort();
}

/// Fake pi agent that answers the `state-0` session probe only after `state_delay_secs`, with a
/// failure, and answers later `get_state` calls with `session` at once.
fn slow_pi_script(prompt_log: &std::path::Path, session: &str, state_delay_secs: u32) -> String {
    format!(
        r#"
while IFS= read -r line; do
  case "$line" in
    *'"id":"state-0"'*)
      sleep {state_delay_secs}
      printf '{{"id":"state-0","type":"response","command":"get_state","success":false,"error":"not ready"}}\n' ;;
    *'"type":"get_state"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
      printf '{{"id":"%s","type":"response","command":"get_state","success":true,"data":{{"sessionId":"{session}"}}}}\n' "$id" ;;
    *'"type":"prompt"'*)
      echo "$line" >> "{log}"
      printf '{{"id":"prompt-1","type":"response","command":"prompt","success":true}}\n'
      printf '{{"type":"message_update","assistantMessageEvent":{{"type":"text_delta","delta":"ok"}}}}\n'
      printf '{{"type":"agent_end","messages":[]}}\n' ;;
  esac
done
"#,
        log = prompt_log.display(),
    )
}

#[cfg(unix)]
#[tokio::test]
async fn late_failed_session_probe_does_not_abort_the_prompt_turn() {
    let tmp = TempDir::new().expect("tempdir");
    std::fs::create_dir_all(tmp.path().join("run")).expect("run dir");
    let log = tmp.path().join("pi-slow.log");
    // pi answers the 2 s probe only after 5 s, and with a failure, while the prompt is running.
    let out = PiRpcDriver::with_hub_home(tmp.path().join("hub"))
        .run_turn(driver_req(
            &tmp,
            slow_pi_script(&log, "late-session", 5),
            Some("old-session"),
        ))
        .await
        .expect("the late probe answer must not fail the prompt turn");
    assert_eq!(out.final_text, "ok");
    let prompt = std::fs::read_to_string(&log).expect("prompt log");
    assert!(
        prompt.contains("ROLE-PROMPT"),
        "an unconfirmed resume gets the role prompt: {prompt}"
    );
}

#[derive(Debug, Default)]
struct Gh42NoopExecutor {
    turns: Arc<AtomicUsize>,
}

impl TurnExecutor for Gh42NoopExecutor {
    fn execute_turn(&self, _req: TurnRequest) -> BoxTurnFuture<'_> {
        let turns = Arc::clone(&self.turns);
        Box::pin(async move {
            turns.fetch_add(1, Ordering::SeqCst);
            Ok(TurnOutcome {
                session_id: Some("gh42-coord-session".to_owned()),
                final_text: "end_turn".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

fn gh42_init_git_repo(dir: &Path) {
    std::fs::create_dir_all(dir).expect("mkdir repo");
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "gh42@test.local"][..],
        &["config", "user.name", "GH42 Test"][..],
    ] {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git init");
        assert!(status.success(), "git {args:?} failed");
    }
    std::fs::write(dir.join("README.md"), "# gh42 test repo\n").expect("write README");
    assert!(
        Command::new("git")
            .args(["add", "."])
            .current_dir(dir)
            .status()
            .expect("git add")
            .success()
    );
    assert!(
        Command::new("git")
            .args(["commit", "-q", "-m", "initial"])
            .current_dir(dir)
            .status()
            .expect("git commit")
            .success()
    );
}

fn drain_unrecoverable_escalations(
    events: &mut tokio::sync::broadcast::Receiver<BrokerEvent>,
) -> usize {
    let mut count = 0usize;
    while let Ok(event) = events.try_recv() {
        if let BrokerEvent::EscalationRequested(req) = event
            && req.category == EscalationCategory::UnrecoverableFailure
        {
            count += 1;
        }
    }
    count
}

fn unrecoverable_escalation_posts(broker: &SwarmBroker) -> Vec<String> {
    broker
        .read_board(&MemberName::coordinator(), Seq::ZERO, Some("*"), 200)
        .expect("read board")
        .into_iter()
        .filter(|p| {
            p.sender.is_coordinator()
                && p.text
                    .trim_start()
                    .starts_with("[escalation:unrecoverable_failure]")
        })
        .map(|p| p.text)
        .collect()
}

async fn wait_for_coordinator_parked(broker: &SwarmBroker, turns: &AtomicUsize, min_turns: usize) {
    let mut parked = false;
    for _ in 0..250 {
        parked = turns.load(Ordering::SeqCst) >= min_turns
            && broker
                .list_members()
                .expect("list members")
                .into_iter()
                .any(|m| m.name.is_coordinator() && m.state == MemberState::Waiting);
        if parked {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        parked,
        "coordinator did not finish its turn and park in time"
    );
}

fn create_awaiting_user_escalation(
    store: &swarm_runner::adapters::hub::AdvisorStore,
    run_id: &str,
    coord_summary: &str,
    user_title: &str,
    user_summary: &str,
) -> String {
    let esc = store
        .create_escalation(
            run_id,
            "main",
            EscalationCategory::ProductAmbiguity,
            coord_summary,
            None,
        )
        .expect("create escalation");
    let promoted = store
        .escalate_to_user(&esc.id, user_title, user_summary, &[])
        .expect("escalate to user");
    assert_eq!(promoted.status, EscalationStatus::AwaitingUser);
    esc.id
}

#[tokio::test]
async fn gh42_awaiting_user_hook_suppresses_stall_nudges_and_false_escalation_after_fyi() {
    let tmp = TempDir::new().expect("tempdir");
    let broker = open_broker(&tmp);
    finished_workers(&broker);

    let awaiting_user = Arc::new(AtomicBool::new(true));
    let flag = Arc::clone(&awaiting_user);
    broker.set_awaiting_user_check(move || flag.load(Ordering::SeqCst));

    // Coordinator escalates to the owner, then posts an `[fyi]` note so the last board post
    // is no longer `[escalation:...]` (GH #42 root cause).
    broker
        .request_escalation(
            &MemberName::coordinator(),
            EscalationCategory::ProductAmbiguity,
            "Which deployment region should we target?",
            None,
            None,
        )
        .expect("escalate");
    broker
        .post_message(
            &MemberName::coordinator(),
            Some("main"),
            "[fyi] Waiting for owner decision before proceeding.",
        )
        .expect("fyi post");

    let mut events = broker.subscribe_events();
    run_watchdog(&broker, None, 15).await;

    assert_eq!(
        whole_swarm_nudges(&broker),
        0,
        "active AwaitingUser escalation must suppress [stall] nudges even after [fyi]: {:?}",
        stall_posts(&broker)
    );
    assert_eq!(
        drain_unrecoverable_escalations(&mut events),
        0,
        "active AwaitingUser escalation must never raise UnrecoverableFailure"
    );
    assert!(
        unrecoverable_escalation_posts(&broker).is_empty(),
        "no [escalation:unrecoverable_failure] post may appear while awaiting user: {:?}",
        unrecoverable_escalation_posts(&broker)
    );

    // Once the AwaitingUser escalation is resolved/cleared (and no open design checks or
    // trailing `[escalation:` post remain), normal stall detection must resume.
    awaiting_user.store(false, Ordering::SeqCst);
    run_watchdog(&broker, None, 20).await;

    assert_eq!(
        whole_swarm_nudges(&broker),
        3,
        "stall nudges must resume once AwaitingUser is cleared: {:?}",
        stall_posts(&broker)
    );
    assert_eq!(
        drain_unrecoverable_escalations(&mut events),
        1,
        "normal UnrecoverableFailure escalation must resume after 3 fruitless nudges"
    );
}

#[tokio::test]
async fn gh42_hub_fresh_launch_and_resume_wire_advisor_store_awaiting_user_check() {
    let tmp = TempDir::new().expect("tempdir");
    let repo_dir = tmp.path().join("repo-gh42");
    gh42_init_git_repo(&repo_dir);

    let executor = Arc::new(Gh42NoopExecutor::default());
    let turns = Arc::clone(&executor.turns);
    let hub = Arc::new(
        SwarmHub::open(
            crate::with_saved_models(tmp.path().join("hub-home")),
            executor,
        )
        .expect("open hub"),
    );
    let reg = hub.register_repo(&repo_dir).expect("register repo");
    let brief = hub
        .create_brief_proposal(
            &reg.id,
            "GH #42 Watchdog Wiring",
            "Verify Hub wires AdvisorStore AwaitingUser check on launch and resume.",
            &[],
            ProofTier::Standard,
        )
        .expect("create brief");

    // 1. Fresh launch: wire must suppress nudges/escalations while this run has AwaitingUser.
    let rec = hub
        .launch_brief(&reg.id, &brief.id, None, None, None)
        .expect("launch brief");
    let broker = hub.active_swarm(&reg.id).expect("active swarm").broker;
    wait_for_coordinator_parked(&broker, &turns, 1).await;

    let (_, store) = hub.open_store(&reg.id).expect("open store");
    let esc_id = create_awaiting_user_escalation(
        &store,
        &rec.run_id,
        "Need owner choice on rollout strategy",
        "Choose rollout strategy",
        "Pick staged or direct rollout.",
    );

    // Also persist an AwaitingUser escalation for a DIFFERENT run in the same repo so we prove
    // the store check is scoped to this run_id.
    let _other_esc_id = create_awaiting_user_escalation(
        &store,
        "run-other-unrelated",
        "Unrelated run question",
        "Unrelated run decision",
        "Belongs to another run.",
    );

    // Coordinator posts `[fyi]` so `last_post` is NOT `[escalation:`.
    broker
        .post_message(
            &MemberName::coordinator(),
            Some("main"),
            "[fyi] Waiting for owner response on the Decision Card.",
        )
        .expect("fyi post");

    let mut events = broker.subscribe_events();
    run_watchdog(&broker, None, 15).await;
    assert_eq!(
        whole_swarm_nudges(&broker),
        0,
        "fresh Hub launch must suppress [stall] nudges while AwaitingUser is open: {:?}",
        stall_posts(&broker)
    );
    assert_eq!(
        drain_unrecoverable_escalations(&mut events),
        0,
        "fresh Hub launch must not raise UnrecoverableFailure while AwaitingUser is open"
    );

    // 2. Run resume: re-opened broker must ALSO have the store-backed AwaitingUser check wired.
    hub.shutdown_all_swarms();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let turns_before_resume = turns.load(Ordering::SeqCst);
    hub.resume_run(&reg.id, &rec.run_id).expect("resume run");
    let resumed_broker = hub.active_swarm(&reg.id).expect("resumed swarm").broker;
    wait_for_coordinator_parked(&resumed_broker, &turns, turns_before_resume + 1).await;

    let mut resumed_events = resumed_broker.subscribe_events();
    run_watchdog(&resumed_broker, None, 15).await;
    assert_eq!(
        whole_swarm_nudges(&resumed_broker),
        0,
        "resumed Hub run must suppress [stall] nudges while AwaitingUser is open: {:?}",
        stall_posts(&resumed_broker)
    );
    assert_eq!(
        drain_unrecoverable_escalations(&mut resumed_events),
        0,
        "resumed Hub run must not raise UnrecoverableFailure while AwaitingUser is open"
    );

    // 3. Dismissing this run's AwaitingUser escalation resumes normal stall detection even though
    //    `run-other-unrelated` still has an AwaitingUser escalation in the same AdvisorStore.
    store
        .dismiss_escalation(&esc_id, Some("resolved in test"))
        .expect("dismiss escalation");
    run_watchdog(&resumed_broker, None, 20).await;

    assert_eq!(
        whole_swarm_nudges(&resumed_broker),
        3,
        "stall nudges must resume for this run once its AwaitingUser escalation is dismissed: {:?}",
        stall_posts(&resumed_broker)
    );
    assert_eq!(
        drain_unrecoverable_escalations(&mut resumed_events),
        1,
        "normal UnrecoverableFailure escalation must resume once this run's AwaitingUser clears"
    );

    hub.shutdown_all_swarms();
}

#[tokio::test]
async fn gh42_pending_advisor_triage_window_still_suppressed_by_last_post_fallback() {
    let tmp = TempDir::new().expect("tempdir");
    let broker = open_broker(&tmp);
    finished_workers(&broker);

    // Simulate Hub store during PendingAdvisor triage: hook returns false (not AwaitingUser yet),
    // while the board's last non-stall post is the coordinator's `[escalation:...]` note.
    broker.set_awaiting_user_check(|| false);
    broker
        .request_escalation(
            &MemberName::coordinator(),
            EscalationCategory::ProductAmbiguity,
            "Pending Advisor triage before AwaitingUser promotion",
            None,
            None,
        )
        .expect("escalate");

    let mut events = broker.subscribe_events();
    run_watchdog(&broker, None, 15).await;
    assert_eq!(
        whole_swarm_nudges(&broker),
        0,
        "last-post [escalation: fallback must suppress nudges during PendingAdvisor triage: {:?}",
        stall_posts(&broker)
    );
    assert_eq!(
        drain_unrecoverable_escalations(&mut events),
        0,
        "must not raise UnrecoverableFailure during PendingAdvisor triage"
    );

    // Once a non-escalation post follows and no AwaitingUser escalation exists, monitoring resumes.
    broker
        .post_message(
            &MemberName::coordinator(),
            Some("main"),
            "[fyi] Escalation no longer pending user action.",
        )
        .expect("fyi post");
    run_watchdog(&broker, None, 20).await;
    assert_eq!(
        whole_swarm_nudges(&broker),
        3,
        "monitoring must resume when hook is false and last_post is not [escalation:: {:?}",
        stall_posts(&broker)
    );
    assert_eq!(drain_unrecoverable_escalations(&mut events), 1);
}

#[tokio::test]
async fn gh42_standalone_broker_fallbacks_remain_intact() {
    // Part A: standalone broker (no awaiting_user hook) suppresses nudges on trailing `[escalation:`.
    let tmp_a = TempDir::new().expect("tempdir a");
    let broker_a = open_broker(&tmp_a);
    finished_workers(&broker_a);
    broker_a
        .request_escalation(
            &MemberName::coordinator(),
            EscalationCategory::ProductAmbiguity,
            "Standalone escalation awaiting human",
            None,
            None,
        )
        .expect("escalate");
    let mut events_a = broker_a.subscribe_events();
    run_watchdog(&broker_a, None, 15).await;
    assert_eq!(
        whole_swarm_nudges(&broker_a),
        0,
        "standalone last_post [escalation: fallback must suppress nudges: {:?}",
        stall_posts(&broker_a)
    );
    assert_eq!(drain_unrecoverable_escalations(&mut events_a), 0);

    // Part B: standalone broker suppresses nudges while an open design check awaits the owner,
    // even when followed by a coordinator `[fyi]` post, and resumes once closed.
    let tmp_b = TempDir::new().expect("tempdir b");
    let broker_b = open_broker(&tmp_b);
    broker_b
        .set_workflow_mode(WorkflowMode::DesignIteration)
        .expect("design mode");
    let worker = add_builder(&broker_b, "builder-1");
    broker_b
        .post_message(&worker, Some("main"), "@coordinator [done] screen ready")
        .expect("worker done");
    set_state(&broker_b, &worker, MemberState::Waiting);
    set_state(&broker_b, &MemberName::coordinator(), MemberState::Waiting);

    let req = broker_b
        .request_design_check(
            &worker,
            "Header layout",
            "Check visual alignment",
            &["Screenshot: /tmp/header.png | desktop header".to_owned()],
        )
        .expect("request design check");
    broker_b
        .post_message(
            &MemberName::coordinator(),
            Some("main"),
            "[fyi] Waiting for owner visual sign-off.",
        )
        .expect("fyi post");

    let mut events_b = broker_b.subscribe_events();
    run_watchdog(&broker_b, None, 15).await;
    assert_eq!(
        whole_swarm_nudges(&broker_b),
        0,
        "open design check fallback must suppress nudges even after [fyi]: {:?}",
        stall_posts(&broker_b)
    );
    assert_eq!(drain_unrecoverable_escalations(&mut events_b), 0);

    broker_b
        .answer_design_check(&worker, req.post_seq.as_u64(), &DesignCheckAnswer::Close)
        .expect("close design check");
    broker_b
        .post_message(&worker, Some("main"), "@coordinator [done] acknowledged")
        .expect("worker ack");
    broker_b
        .post_message(
            &MemberName::coordinator(),
            Some("main"),
            "[fyi] Design check closed.",
        )
        .expect("fyi post after close");
    set_state(&broker_b, &worker, MemberState::Waiting);
    set_state(&broker_b, &MemberName::coordinator(), MemberState::Waiting);

    run_watchdog(&broker_b, None, 20).await;
    assert_eq!(
        whole_swarm_nudges(&broker_b),
        3,
        "standalone stall detection must resume once design check is closed: {:?}",
        stall_posts(&broker_b)
    );
    assert_eq!(drain_unrecoverable_escalations(&mut events_b), 1);
}
