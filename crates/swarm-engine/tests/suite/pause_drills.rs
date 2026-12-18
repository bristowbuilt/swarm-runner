//! Environment-fault drills on the real engine path (real git, checks, scheduler and stores;
//! only the agent is scripted): every fault opens or joins one card that records the step to
//! re-run, results that arrive during the pause are kept, and approving re-runs exactly the
//! failed steps — across a Hub restart too.

use std::io::{Read as _, Write as _};
use std::net::TcpStream;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use swarm_core::controls::Actor;

use swarm_checks::ProjectCheckRegistry;
use swarm_core::gates::{DecisionCard, DecisionKind, DecisionStatus};
use swarm_core::ports::{TurnOutcome, TurnRequest, TurnStatus};
use swarm_core::scheduler::{RunSnapshot, RunState, SchedulerAction};
use swarm_core::spec::SpecState;
use swarm_core::ticket::TicketState;
use swarm_core::types::{Rigour, RoleId, UsageMetrics};
use swarm_drivers::DriverError;
use swarm_engine::{DecisionResolution, EngineManager};

use crate::common::{
    Harness, Res, Script, TEST_CMD, WAIT, commit_all, open_engine, respond, spec, write,
};
use crate::final_exceptions::NeedsFix;

const QUOTA: &str = "Individual quota reached. Please upgrade your subscription. Resets in 6h.";

fn quota(req: &TurnRequest) -> TurnOutcome {
    TurnOutcome {
        session_id: Some(format!("sess-{}", req.member)),
        final_text: QUOTA.to_owned(),
        status: TurnStatus::QuotaExhausted,
        usage: UsageMetrics::default(),
        error: Some(QUOTA.to_owned()),
    }
}

/// The run's one pending card, once it is an environment fault naming `reruns` steps.
async fn card(h: &Harness, run: &swarm_core::ids::RunId, reruns: usize) -> Res<DecisionCard> {
    let snap = h
        .wait_until(run, |s| {
            if s.state == RunState::Completed {
                return true;
            }
            s.pending_card().is_some_and(|c| {
                c.kind == DecisionKind::EnvironmentFault && c.reruns.len() >= reruns
            })
        })
        .await?;
    assert_eq!(snap.state, RunState::Paused);
    assert!(
        snap.tickets.iter().all(|t| t.revision_count == 0),
        "no fix round spent"
    );
    Ok(snap.pending_card().ok_or("no card")?.clone())
}

async fn approve(
    engine: &EngineManager,
    run: &swarm_core::ids::RunId,
    card: &DecisionCard,
) -> Res<()> {
    let ok = DecisionResolution {
        approved: true,
        choice: Some("Approve & Re-run".to_owned()),
        ..DecisionResolution::default()
    };
    engine
        .resolve_decision(run, &card.id, ok, Actor::Owner)
        .await?;
    Ok(())
}

fn count(h: &Harness, member: &str) -> usize {
    h.mock
        .requests()
        .iter()
        .filter(|r| r.member.as_str() == member)
        .count()
}

/// Replaces the repo's jig with `jig` (which may read `$DRILL`, the test's own directory).
fn jig(h: &Harness, dir: &Path, jig: &str) -> Res<()> {
    let body = format!("#!/bin/sh\nDRILL='{}'\n{jig}", dir.display());
    write(&h.repo, ".swarm/jigs/sh/check", &body)?;
    commit_all(&h.repo, "drill jig")
}

fn only_one_card(snap: &RunSnapshot) {
    assert_eq!(snap.decisions.len(), 1, "{:?}", snap.decisions);
    assert_eq!(snap.decisions[0].status, DecisionStatus::Approved);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_judge_that_faults_reruns_alone_and_its_siblings_verdict_is_kept() -> Res<()> {
    // Quota gets one same-model retry (`RecoveryPolicy`), so the fault outlasts it.
    let failed = Arc::new(AtomicUsize::new(0));
    let script = Script::default();
    let handler = move |req: &TurnRequest| {
        match req.member.as_str() {
            "judge-1-1" if failed.fetch_add(1, Ordering::SeqCst) < 2 => return Ok(quota(req)),
            // Still running when the owner approves the card.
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
    let card = card(&h, &run, 1).await?;
    assert!(card.title.contains("@judge-1-1"), "{}", card.title);
    approve(&h.engine, &run, &card).await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    assert_eq!(
        count(&h, "judge-1-1"),
        3,
        "the failed judge (and its retry), then its re-run"
    );
    assert_eq!(count(&h, "judge-1-2"), 1, "its sibling's verdict was kept");
    only_one_card(&h.engine.snapshot(&run).await?);
    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_checks_missing_the_same_tool_share_one_card_and_both_rerun() -> Res<()> {
    let h = Harness::new(true, Script::default()).await?;
    let dir = tempfile::tempdir()?;
    // Both fast checks are in flight before either reports the missing tool.
    jig(
        &h,
        dir.path(),
        "[ \"$SWARM_CHECK_MODE\" = fast ] && [ ! -f \"$DRILL/tool-ok\" ] || exit 0\n\
         touch \"$DRILL/fast-$$\"; i=0\n\
         while [ \"$(ls \"$DRILL\" | grep -c fast-)\" -lt 2 ] && [ $i -lt 100 ]; do sleep 0.1; i=$((i+1)); done\n\
         echo 'drill-tool: command not found'; exit 2\n",
    )?;
    let launch = spec(
        &h.repo_entry.id,
        "tool",
        "tickets: m1 m2",
        Rigour::Fast,
        None,
    );
    let run = h.engine.launch_run(launch, Actor::Owner).await?;
    let card = card(&h, &run, 2).await?;
    assert!(card.body.contains("Also failed"), "{}", card.body);
    assert!(
        card.reruns
            .iter()
            .all(|r| matches!(r.action, SchedulerAction::RunFastCheck { .. })),
        "{:?}",
        card.reruns
    );
    std::fs::write(dir.path().join("tool-ok"), "")?;
    approve(&h.engine, &run, &card).await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    let snap = h.engine.snapshot(&run).await?;
    only_one_card(&snap);
    assert!(snap.tickets.iter().all(|t| t.state == TicketState::Merged));
    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tool_missing_at_merge_keeps_the_queue_place_across_a_hub_restart() -> Res<()> {
    let h = Harness::new(true, Script::default()).await?;
    let dir = tempfile::tempdir()?;
    // Every fast check passes but a speculative merge's (in `merge-tmp`), which finds no
    // tool. The first merge's tree is its ticket's own, already checked; the second is new.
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
    let card = card(&h, &run, 1).await?;
    assert!(
        matches!(card.reruns[0].action, SchedulerAction::EnqueueMerge { .. }),
        "{:?}",
        card.reruns
    );
    let SchedulerAction::EnqueueMerge { ticket_id, .. } = &card.reruns[0].action else {
        return Err("not a merge step".into());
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

    // The Hub stops with the card open; the reopened Hub re-runs the recorded step.
    h.engine.shutdown().await;
    let config = h.home.join("owner-config.toml");
    let engine = open_engine(&h.home, &config, Arc::clone(&h.mock)).await?;
    std::fs::write(dir.path().join("tool-ok"), "")?;
    approve(&engine, &run, &card).await?;
    assert_eq!(engine.wait_for_run(&run, WAIT).await?, RunState::Completed);
    let snap = engine.snapshot(&run).await?;
    only_one_card(&snap);
    assert!(
        snap.tickets
            .iter()
            .all(|t| t.state == TicketState::Merged && t.revision_count == 0)
    );
    assert_eq!(
        h.requests_of(RoleId::Verifier).len(),
        reviews,
        "sign-off kept"
    );
    assert_eq!(
        h.requests_of(RoleId::Builder).len(),
        builds,
        "nothing rebuilt"
    );
    engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_coordinator_exception_turn_on_quota_reruns_with_the_same_exception() -> Res<()> {
    let mut checks = ProjectCheckRegistry::new();
    checks.register(Arc::new(NeedsFix("gate-q")))?;
    // Quota gets one same-model retry (`RecoveryPolicy`), so the fault outlasts it.
    let failed = Arc::new(AtomicUsize::new(0));
    let script = Script {
        final_fix: Some("fix"),
        ..Script::default()
    };
    let handler = move |req: &TurnRequest| {
        if req.role == RoleId::Coordinator
            && req.prompt.contains("final_check_failed")
            && failed.fetch_add(1, Ordering::SeqCst) < 2
        {
            return Ok(quota(req));
        }
        respond(req, &script)
    };
    let h = Harness::with_handler(true, checks, handler, |_| {}).await?;
    let launch = spec(&h.repo_entry.id, "exc", "tickets: t1", Rigour::Fast, None);
    let run = h.engine.launch_run(launch, Actor::Owner).await?;
    let card = card(&h, &run, 1).await?;
    assert!(
        matches!(
            card.reruns[0].action,
            SchedulerAction::WakeCoordinatorException(_)
        ),
        "{:?}",
        card.reruns
    );
    approve(&h.engine, &run, &card).await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    let exceptions: Vec<String> = h
        .requests_of(RoleId::Coordinator)
        .into_iter()
        .filter(|r| r.prompt.contains("final_check_failed"))
        .map(|r| {
            r.prompt
                .split("Run state")
                .next()
                .unwrap_or_default()
                .to_owned()
        })
        .collect();
    assert_eq!(
        exceptions.len(),
        3,
        "the exception turn (and its retry), then its re-run"
    );
    assert!(
        exceptions.iter().all(|e| *e == exceptions[0]),
        "with the same exception"
    );
    let snap = h.engine.snapshot(&run).await?;
    only_one_card(&snap);
    assert!(snap.tickets.iter().any(|t| t.id.as_str() == "fix"));
    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_red_test_that_cannot_start_pauses_and_keeps_the_draft() -> Res<()> {
    let dir = tempfile::tempdir()?;
    let shell = dir.path().join("drill-sh");
    let program = shell.to_string_lossy().into_owned();
    let script = Script::default();
    let handler = move |req: &TurnRequest| respond(req, &script);
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |opts| {
        opts.spec_test_command = Some(vec![program, "-c".to_owned(), TEST_CMD.to_owned()]);
    })
    .await?;
    let launch = spec(&h.repo_entry.id, "red", "tickets: r1", Rigour::Formal, None);
    let run = h.engine.launch_run(launch, Actor::Owner).await?;
    let card = card(&h, &run, 1).await?;
    assert!(
        matches!(
            card.reruns[0].action,
            SchedulerAction::RunRedTestCheck { .. }
        ),
        "{:?}",
        card.reruns
    );
    let snap = h.engine.snapshot(&run).await?;
    assert!(snap.specs.iter().all(|s| s.state == SpecState::Draft));

    std::os::unix::fs::symlink("/bin/sh", &shell)?;
    approve(&h.engine, &run, &card).await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    let snap = h.engine.snapshot(&run).await?;
    only_one_card(&snap);
    assert!(snap.specs.iter().all(|s| s.state == SpecState::Locked));
    h.engine.shutdown().await;
    Ok(())
}

/// Calls `tool` on the run's MCP endpoint as the turn's member (from its MCP config).
fn mcp_submit(req: &TurnRequest, tool: &str, args: &serde_json::Value) -> Result<(), DriverError> {
    let fail = |e: String| DriverError::SpawnFailed(e);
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
    let body = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": tool, "arguments": args}})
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
        // The agent signs off with prose a quota detector matches.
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
    assert_eq!(submitted.load(Ordering::SeqCst), 1, "built once, no re-run");
    let snap = h.engine.snapshot(&run).await?;
    assert!(snap.decisions.is_empty(), "{:?}", snap.decisions);
    let usage = h.engine.list_turn_usage(&run, false).await?;
    let build = usage
        .iter()
        .find(|u| u.member.as_str() == "build-p1")
        .ok_or("no build turn")?;
    assert_eq!(build.outcome, TurnStatus::Completed);
    h.engine.shutdown().await;
    Ok(())
}

/// Real-engine drill (Cause group 2 item 2): when two tickets hit `MissingTool` on one card
/// and one ticket is cancelled, the card's title and body are rebuilt from the remaining step
/// so the pruned step vanishes from the card prose, and approving completes the remaining ticket.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelling_one_faulted_ticket_rebuilds_card_body_without_pruned_step() -> Res<()> {
    let h = Harness::new(true, Script::default()).await?;
    let dir = tempfile::tempdir()?;
    jig(
        &h,
        dir.path(),
        "[ \"$SWARM_CHECK_MODE\" = fast ] && [ ! -f \"$DRILL/tool-ok\" ] || exit 0\n\
         touch \"$DRILL/fast-$$\"; i=0\n\
         while [ \"$(ls \"$DRILL\" | grep -c fast-)\" -lt 2 ] && [ $i -lt 100 ]; do sleep 0.1; i=$((i+1)); done\n\
         echo 'drill-tool: command not found'; exit 2\n",
    )?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "prune-body",
                "tickets: c1 c2",
                Rigour::Fast,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    let before = card(&h, &run, 2).await?;
    let SchedulerAction::RunFastCheck {
        ticket_id: dropped_tid,
        ..
    } = &before.reruns[0].action
    else {
        return Err("expected RunFastCheck".into());
    };
    let dropped_step = before.reruns[0].step.clone();
    let kept_step = before.reruns[1].step.clone();
    h.engine
        .cancel_ticket(&run, dropped_tid, Actor::Owner)
        .await?;
    let after = h
        .engine
        .snapshot(&run)
        .await?
        .pending_card()
        .ok_or("card must remain open for second ticket")?
        .clone();
    assert_eq!(after.reruns.len(), 1);
    assert!(
        !after.body.contains(&dropped_step),
        "pruned step {dropped_step} must not remain in card body:\n{}",
        after.body
    );
    assert!(
        after.body.contains(&kept_step),
        "remaining step {kept_step} must stay in card body:\n{}",
        after.body
    );
    std::fs::write(dir.path().join("tool-ok"), "")?;
    approve(&h.engine, &run, &after).await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    h.engine.shutdown().await;
    Ok(())
}
