//! Budget pause: a `DecisionCard`, the parked turn's session kept; raising the cap resumes the
//! same member warm.

use std::sync::Arc;

use swarm_checks::ProjectCheckRegistry;
use swarm_core::gates::{DecisionKind, DecisionStatus};
use swarm_core::ids::MemberName;
use swarm_core::scheduler::{PauseReason, RunState};
use swarm_core::ticket::TicketState;
use swarm_core::types::{Rigour, RoleId};
use swarm_drivers::LiveDriverExecutor;
use swarm_engine::{DecisionResolution, EngineManager};
use swarm_store::RunStore;

use crate::common::{Harness, Res, Script, WAIT, commit_all, engine_options, git, spec, write};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn budget_pause_keeps_session_and_resumes_warm() -> Res<()> {
    let script = Script {
        cost_per_turn: 1.0,
        ..Script::default()
    };
    let h = Harness::new(true, script).await?;
    let run = h
        .engine
        .launch_run(spec(
            &h.repo_entry.id,
            "budget",
            "tickets: a1",
            Rigour::Fast,
            Some(1.5),
        ))
        .await?;
    // Kickoff spends 1.0, the builder's turn reaches 2.0 >= 1.5: paused mid-ticket.
    assert_eq!(h.engine.wait_for_run(&run, WAIT).await?, RunState::Paused);
    let snap = h.engine.snapshot(&run).await?;
    assert_eq!(snap.pause_reason, Some(PauseReason::BudgetExceeded));
    let ticket = &snap.tickets[0];
    assert_eq!(ticket.state, TicketState::Building);
    assert!(
        ticket.head_sha.is_none(),
        "the parked turn's output was not acted on"
    );
    let card = snap.decisions.last().ok_or("no decision card")?;
    assert_eq!(card.kind, DecisionKind::BudgetPause);
    assert_eq!(card.status, DecisionStatus::Pending);
    let hub_cards = h.engine.list_decisions(Some(&run)).await?;
    assert_eq!(hub_cards.len(), 1);
    assert_eq!(hub_cards[0].card.status, DecisionStatus::Pending);
    assert_eq!(h.engine.get_run(&run).await?.state, RunState::Paused);

    let store = RunStore::open(h.home.join("runs").join(run.as_str()).join("run.db")).await?;
    let builder = MemberName::parse("build-a1")?;
    let row = store
        .get_member(&builder)
        .await?
        .ok_or("builder not persisted")?;
    assert_eq!(row.record.session_id.as_deref(), Some("sess-build-a1"));
    assert_eq!(row.session_cost_usd, 1.0);

    // An owner resume cannot bypass the budget card.
    assert!(h.engine.resume_run(&run).await.is_err());
    let raise = DecisionResolution {
        approved: true,
        choice: Some("Raise cap".to_owned()),
        new_max_cost_usd: Some(100.0),
        ..DecisionResolution::default()
    };
    h.engine.resolve_decision(&run, &card.id, raise).await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );

    let turns: Vec<_> = h
        .requests_of(RoleId::Builder)
        .into_iter()
        .filter(|r| r.member == builder)
        .collect();
    assert_eq!(turns.len(), 2, "the parked turn, then the resumed one");
    assert_eq!(turns[0].session_id, None);
    assert_eq!(turns[0].prior_session_cost_micros, None);
    assert_eq!(turns[1].session_id.as_deref(), Some("sess-build-a1"));
    assert_eq!(turns[1].prior_session_cost_micros, Some(1_000_000));
    let final_row = store
        .get_member(&builder)
        .await?
        .ok_or("builder not persisted")?;
    assert_eq!(final_row.session_cost_usd, 2.0);
    let entry = h.engine.get_run(&run).await?;
    assert_eq!(entry.max_cost_usd, Some(100.0));
    let resolved = h.engine.list_decisions(Some(&run)).await?;
    assert_eq!(resolved[0].card.status, DecisionStatus::Approved);
    h.engine.shutdown().await;
    Ok(())
}

#[cfg(unix)]
fn write_cumulative_fake_claude(
    tmp: &std::path::Path,
) -> Res<(std::path::PathBuf, std::path::PathBuf, std::path::PathBuf)> {
    use std::os::unix::fs::PermissionsExt;

    let repo = tmp.join("repo");
    let home = tmp.join("hub");
    let state_dir = tmp.join("claude-state");
    std::fs::create_dir_all(&repo)?;
    std::fs::create_dir_all(&state_dir)?;
    git(&repo, &["init", "-q", "-b", "main"])?;
    for (k, v) in [
        ("user.name", "Owner"),
        ("user.email", "owner@example.com"),
        ("commit.gpgsign", "false"),
    ] {
        git(&repo, &["config", k, v])?;
    }
    write(&repo, ".swarm.toml", "[project]\njigs = [\"sh\"]\n")?;
    write(&repo, ".swarm/jigs/sh/check", "#!/bin/sh\nexit 0\n")?;
    write(&repo, "src/base.txt", "base\n")?;
    commit_all(&repo, "initial")?;

    let fake_claude = tmp.join("fake-claude.sh");
    let script_body = r##"#!/bin/sh
set -u
state_dir='__STATE_DIR__'
resume=""; prev=""; seq_file="$state_dir/seq"
for a in "$@"; do
  [ "$prev" = "--resume" ] && resume="$a"
  prev="$a"
done
prompt=$(cat)
if [ -n "$resume" ]; then
  sid="$resume"
else
  n=0
  [ -f "$seq_file" ] && n=$(cat "$seq_file")
  n=$((n + 1))
  printf '%s' "$n" > "$seq_file"
  sid="claude-live-$n"
fi
turns=0
[ -f "$state_dir/$sid" ] && turns=$(cat "$state_dir/$sid")
turns=$((turns + 1))
printf '%s' "$turns" > "$state_dir/$sid"
cost=$(awk -v t="$turns" 'BEGIN { printf "%.2f", t * 0.60 }')
case "$prompt" in
  *"# Kickoff"*)
    escaped='{\"tickets\":[{\"id\":\"c1\",\"title\":\"C1\",\"goal\":\"build c1\",\"owned_paths\":[\"src/c1.*\"]}]}'
    ;;
  *"Commit under review"*)
    if [ "$turns" -eq 1 ]; then
      escaped='{\"approved\":false,\"summary\":\"needs a second pass\"}'
    else
      escaped='{\"approved\":true,\"summary\":\"ship it\"}'
    fi
    ;;
  *)
    mkdir -p "$PWD/src"
    printf 'pass-%s\n' "$turns" > "$PWD/src/c1.txt"
    escaped='{\"summary\":\"built c1\"}'
    ;;
esac
printf '{"type":"system","subtype":"init","session_id":"%s"}\n' "$sid"
printf '{"type":"result","subtype":"success","is_error":false,"result":"%s","session_id":"%s","total_cost_usd":%s,"usage":{"input_tokens":10,"output_tokens":5}}\n' "$escaped" "$sid" "$cost"
"##
    .replace("__STATE_DIR__", &state_dir.to_string_lossy());
    std::fs::write(&fake_claude, script_body)?;
    std::fs::set_permissions(&fake_claude, std::fs::Permissions::from_mode(0o755))?;

    let cfg = home.join("owner-config.toml");
    write(
        &home,
        "owner-config.toml",
        &format!(
            "[sandbox]\nmode = \"off\"\n\n\
             [models.default]\ndriver = \"claude_cli\"\nprovider = \"anthropic\"\nmodel = \"claude-sonnet\"\ncommand = [\"{}\"]\n\n\
             [models.roles.verifier]\ndriver = \"claude_cli\"\nprovider = \"other\"\nmodel = \"gemini-via-claude\"\ncommand = [\"{}\"]\n",
            fake_claude.display(),
            fake_claude.display()
        ),
    )?;
    Ok((repo, home, cfg))
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_claude_cli_session_cost_is_not_inflated_across_turns_or_hub_restarts() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, home, cfg) = write_cumulative_fake_claude(tmp.path())?;

    // Cap at $1.00 so kickoff ($0.60) + first builder turn ($0.60 = $1.20) pauses mid-run.
    let opts = engine_options(&home, &cfg);
    let live1: Arc<dyn swarm_drivers::DriverExecutor> = Arc::new(LiveDriverExecutor::default());
    let engine = EngineManager::open(opts, live1, ProjectCheckRegistry::new()).await?;
    let repo_entry = engine.register_repo(&repo, None).await?;
    let run = engine
        .launch_run(spec(
            &repo_entry.id,
            "claude-dedup",
            "tickets: c1",
            Rigour::Fast,
            Some(1.0),
        ))
        .await?;
    assert_eq!(engine.wait_for_run(&run, WAIT).await?, RunState::Paused);
    let card = engine
        .snapshot(&run)
        .await?
        .decisions
        .last()
        .cloned()
        .ok_or("no budget card")?;
    engine.shutdown().await;

    // Reopen with a brand-new LiveDriverExecutor (empty in-memory cost map = simulated restart).
    let opts2 = engine_options(&home, &cfg);
    let live2: Arc<dyn swarm_drivers::DriverExecutor> = Arc::new(LiveDriverExecutor::default());
    let engine2 = EngineManager::open(opts2, live2, ProjectCheckRegistry::new()).await?;
    engine2
        .resolve_decision(
            &run,
            &card.id,
            DecisionResolution {
                approved: true,
                new_max_cost_usd: Some(20.0),
                ..DecisionResolution::default()
            },
        )
        .await?;
    assert_eq!(engine2.wait_for_run(&run, WAIT).await?, RunState::Completed);

    // 1 kickoff turn + 3 resumed builder turns + 2 resumed reviewer turns = 6 turns * $0.60 = $3.60
    // (un-deduplicated raw sum would have been $0.60 + ($0.60+$1.20+$1.80) + ($0.60+$1.20) = $6.00).
    let snap = engine2.snapshot(&run).await?;
    let snap_cost = snap.usage.cost_usd.ok_or("missing snapshot cost")?;
    assert!(
        (snap_cost - 3.60).abs() < 1e-6,
        "expected true $3.60 spend in snapshot, got {snap_cost}"
    );
    let hub_cost = engine2
        .get_run(&run)
        .await?
        .total_cost_usd
        .ok_or("missing hub cost")?;
    assert!(
        (hub_cost - 3.60).abs() < 1e-6,
        "expected true $3.60 spend in hub.db, got {hub_cost}"
    );
    engine2.shutdown().await;
    Ok(())
}
