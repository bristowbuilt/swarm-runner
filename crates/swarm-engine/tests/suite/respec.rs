//! `@coordinator` answers `ReviewRoundsExceeded` with `respec_ticket`: the defective spec is
//! superseded, the worktree goes back to the prior spec commit, both members are told, and
//! the ticket completes against the v2 spec.

use swarm_core::scheduler::RunState;
use swarm_core::spec::SpecState;
use swarm_core::types::{Rigour, RoleId};

use crate::common::{Harness, Res, Script, WAIT, git, spec};

const REASON: &str = "locked stub cannot be overridden";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn respec_ticket_resets_the_worktree_and_completes_on_a_new_spec() -> Res<()> {
    let script = Script {
        respec_reason: Some(REASON),
        ..Script::default()
    };
    let views = std::sync::Arc::clone(&script.spec_views);
    let h = Harness::new(true, script).await?;
    let goal = "tickets: t1";
    let run = h
        .engine
        .launch_run(spec(
            &h.repo_entry.id,
            "respec",
            goal,
            Rigour::Standard,
            None,
        ))
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );

    let seen = views.lock().map_err(|e| e.to_string())?.clone();
    assert_eq!(
        seen,
        vec![(false, false), (true, false)],
        "the respec turn sees the prior spec file but no builder edits"
    );
    let snap = h.engine.snapshot(&run).await?;
    let states: Vec<SpecState> = snap.specs.iter().map(|s| s.state).collect();
    assert_eq!(states, vec![SpecState::Superseded, SpecState::Locked]);
    let coordinator = h.requests_of(RoleId::Coordinator);
    assert!(
        coordinator
            .iter()
            .any(|r| r.prompt.contains("review_rounds_exceeded")),
        "the exception woke @coordinator"
    );

    let spec_board = h.engine.list_messages(&run, Some("spec-t1"), None).await?;
    assert!(
        spec_board
            .iter()
            .any(|m| m.body == format!("respec requested: {REASON}")),
        "{spec_board:?}"
    );
    let build_board = h.engine.list_messages(&run, Some("build-t1"), None).await?;
    assert!(
        build_board
            .iter()
            .any(|m| m.body.contains("ticket 't1' was re-specced")),
        "{build_board:?}"
    );

    let builder = h.requests_of(RoleId::Builder);
    let last = builder.last().ok_or("no builder turn")?;
    assert!(last.prompt.contains("was re-specced"), "{}", last.prompt);
    let head = snap.run_root_head.ok_or("no run-root head")?;
    let merged_spec = git(&h.repo, &["show", &format!("{head}:tests/t1.sh")])?;
    assert!(merged_spec.starts_with("# v2"), "{merged_spec}");
    let built = git(&h.repo, &["show", &format!("{head}:src/t1.txt")])?;
    assert_eq!(built, "done-t1");
    Ok(())
}
