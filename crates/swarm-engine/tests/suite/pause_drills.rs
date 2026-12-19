//! Environment-fault drills on the real engine path (real git, checks, scheduler, stores,
//! and Hub restart): sibling verdicts survive a fault pause, merge-queue faults survive a Hub
//! restart, and an accepted MCP submission overrides quota-like sign-off prose.

use std::io::{Read as _, Write as _};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use swarm_checks::ProjectCheckRegistry;
use swarm_core::controls::Actor;
use swarm_core::gates::DecisionStatus;
use swarm_core::ports::{TurnOutcome, TurnRequest, TurnStatus};
use swarm_core::scheduler::{RunSnapshot, RunState, SchedulerAction};
use swarm_core::ticket::TicketState;
use swarm_core::types::{Rigour, RoleId};
use swarm_drivers::DriverError;

use crate::common::{Harness, Res, Script, WAIT, open_engine, respond, spec};
use crate::support::{QUOTA, approve_card, jig, quota, wait_env_card};

fn count(h: &Harness, member: &str) -> usize {
    h.mock
        .requests()
        .iter()
        .filter(|r| r.member.as_str() == member)
        .count()
}

fn only_one_card(snap: &RunSnapshot) {
    assert_eq!(snap.decisions.len(), 1, "{:?}", snap.decisions);
    assert_eq!(snap.decisions[0].status, DecisionStatus::Approved);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_judge_that_faults_reruns_alone_and_its_siblings_verdict_is_kept() -> Res<()> {
    let failed = Arc::new(AtomicUsize::new(0));
    let script = Script::default();
    let handler = move |req: &TurnRequest| {
        match req.member.as_str() {
            "judge-1-1" if failed.fetch_add(1, Ordering::SeqCst) < 2 => return Ok(quota(req)),
            "judge-1-2" => std::thread::sleep(Duration::from_millis(1500)),
            _ => {}
        }
        respond(req, &script)
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    let launch = spec(
        &h.repo_entry.id,
        "judges",
        "tickets: j1",
        Rigour::Standard,
        None,
    );
    let run = h.engine.launch_run(launch, Actor::Owner).await?;
    let card = wait_env_card(&h, &run).await?;
    assert!(card.title.contains("@judge-1-1"), "{}", card.title);
    approve_card(&h.engine, &run, &card, Some("Approve & Re-run")).await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    assert_eq!(count(&h, "judge-1-1"), 3);
    assert_eq!(count(&h, "judge-1-2"), 1);
    only_one_card(&h.engine.snapshot(&run).await?);
    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tool_missing_at_merge_keeps_the_queue_place_across_a_hub_restart() -> Res<()> {
    let h = Harness::new(true, Script::default()).await?;
    let dir = tempfile::tempdir()?;
    jig(
        &h,
        dir.path(),
        "case \"$PWD\" in *merge-tmp*) [ -f \"$DRILL/tool-ok\" ] || { echo 'drill-tool: not found'; exit 2; } ;; esac\n",
    )?;
    let launch = spec(
        &h.repo_entry.id,
        "merge",
        "tickets: q1 q2",
        Rigour::Fast,
        None,
    );
    let run = h.engine.launch_run(launch, Actor::Owner).await?;
    let card = wait_env_card(&h, &run).await?;
    let SchedulerAction::EnqueueMerge { ticket_id, .. } = &card.reruns[0].action else {
        return Err(format!("expected EnqueueMerge, got {:?}", card.reruns).into());
    };
    let snap = h.engine.snapshot(&run).await?;
    let queued = snap
        .tickets
        .iter()
        .find(|t| t.id == *ticket_id)
        .ok_or("no ticket")?;
    assert_eq!(queued.state, TicketState::MergeQueued);
    let reviews = h.requests_of(RoleId::Verifier).len();
    let builds = h.requests_of(RoleId::Builder).len();

    h.engine.shutdown().await;
    let config = h.home.join("owner-config.toml");
    let engine = open_engine(&h.home, &config, Arc::clone(&h.mock)).await?;
    std::fs::write(dir.path().join("tool-ok"), "")?;
    approve_card(&engine, &run, &card, Some("Approve & Re-run")).await?;
    assert_eq!(engine.wait_for_run(&run, WAIT).await?, RunState::Completed);
    let snap = engine.snapshot(&run).await?;
    only_one_card(&snap);
    assert!(
        snap.tickets
            .iter()
            .all(|t| t.state == TicketState::Merged && t.revision_count == 0)
    );
    assert_eq!(h.requests_of(RoleId::Verifier).len(), reviews);
    assert_eq!(h.requests_of(RoleId::Builder).len(), builds);
    engine.shutdown().await;
    Ok(())
}

fn mcp_submit(req: &TurnRequest, tool: &str, args: &serde_json::Value) -> Result<(), DriverError> {
    let fail = DriverError::SpawnFailed;
    let path = req
        .env
        .get(swarm_drivers::mcp::MCP_CONFIG_ENV)
        .ok_or_else(|| fail("no MCP config".to_owned()))?;
    let doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).map_err(|e| fail(e.to_string()))?)
            .map_err(|e| fail(e.to_string()))?;
    let env = &doc["mcpServers"]["swarm"]["env"];
    let (url, token) = (
        env["SWARM_MCP_URL"].as_str().unwrap_or_default(),
        env["SWARM_MCP_TOKEN"].as_str().unwrap_or_default(),
    );
    let (host, route) = url
        .trim_start_matches("http://")
        .split_once('/')
        .ok_or_else(|| fail(format!("bad MCP url {url}")))?;
    let body = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": tool, "arguments": args}
    })
    .to_string();
    let mut stream = TcpStream::connect(host).map_err(|e| fail(e.to_string()))?;
    write!(
        stream,
        "POST /{route} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {token}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .map_err(|e| fail(e.to_string()))?;
    let mut reply = String::new();
    stream
        .read_to_string(&mut reply)
        .map_err(|e| fail(e.to_string()))?;
    if reply.contains("\"error\"") {
        return Err(fail(format!("MCP refused {tool}: {reply}")));
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_accepted_submission_with_quota_like_prose_is_a_completed_turn() -> Res<()> {
    let submitted = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&submitted);
    let script = Script::default();
    let handler = move |req: &TurnRequest| {
        let done = respond(req, &script)?;
        if req.role != RoleId::Builder {
            return Ok(done);
        }
        mcp_submit(
            req,
            "submit_build",
            &serde_json::json!({"summary": "built"}),
        )?;
        seen.fetch_add(1, Ordering::SeqCst);
        Ok(TurnOutcome {
            final_text: format!("Submitted. {QUOTA}"),
            status: TurnStatus::QuotaExhausted,
            ..done
        })
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    let launch = spec(&h.repo_entry.id, "mcp", "tickets: p1", Rigour::Fast, None);
    let run = h.engine.launch_run(launch, Actor::Owner).await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    assert_eq!(submitted.load(Ordering::SeqCst), 1);
    assert_eq!(h.engine.snapshot(&run).await?.decisions.len(), 0);
    let usage = h.engine.list_turn_usage(&run, false).await?;
    let build = usage
        .iter()
        .find(|u| u.member.as_str() == "build-p1")
        .ok_or("no build turn")?;
    assert_eq!(build.outcome, TurnStatus::Completed);
    h.engine.shutdown().await;
    Ok(())
}
