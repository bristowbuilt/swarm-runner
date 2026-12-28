//! A run can finish its work and still not be deliverable: with confirmed P0/P1 findings
//! unresolved, no path applies it or publishes it.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use swarm_app::{AppService, PrLandRequest, ResolveDecisionRequest, UpdateRepoRequest};
use swarm_core::controls::Actor::Owner;
use swarm_core::delivery::DeliveryState;
use swarm_core::gates::DecisionKind;
use swarm_core::ids::RunId;
use swarm_core::scheduler::RunState;
use swarm_core::types::Rigour;
use swarm_github::MockGithubClient;

use crate::common::{Res, WAIT, git, register_and_launch};
use crate::review_and_fault_drills::{mock_service, repo_with_origin, two_file_mock};

/// What left the machine for `run`: its remote branch and the number of PRs.
fn published(repo: &Path, github: &MockGithubClient, run: &RunId) -> Res<(String, usize)> {
    let remote = git(repo, &["ls-remote", "origin", &format!("*{run}*")])?;
    Ok((remote, github.pr_count()))
}

async fn assert_blocked(
    service: &AppService,
    repo: &Path,
    github: &MockGithubClient,
    run: &RunId,
) -> Res<()> {
    let view = service.run_snapshot(run).await?;
    let delivery = view.delivery.ok_or("no delivery status")?;
    assert_eq!(delivery.execution, RunState::Completed);
    assert_eq!(delivery.state, DeliveryState::Blocked);
    assert_eq!(delivery.blockers.len(), 1);
    assert_eq!(delivery.blockers[0].file_path, "src/a.rs");

    let request = PrLandRequest { draft: true };
    let pr = service
        .land_pr(run, request, Owner)
        .await
        .err()
        .ok_or("PR opened")?;
    let apply = service.apply_run(run, Owner).await.err().ok_or("applied")?;
    for refused in [pr.to_string(), apply.to_string()] {
        assert!(refused.contains("a() is\nwrong"), "{refused}");
        assert!(refused.contains("[P1] src/a.rs"), "{refused}");
    }
    assert_eq!(published(repo, github, run)?, (String::new(), 0));
    assert!(!repo.join("src/a.rs").exists());
    Ok(())
}

/// Every fix lands but none cures the P1, so the fix rounds run out and execution ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_exhausted_review_with_an_open_p1_completes_but_is_never_delivered() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, home) = repo_with_origin(tmp.path())?;
    let github = Arc::new(MockGithubClient::new());
    let mock = two_file_mock(false, false, true);
    let service = mock_service(&home, mock, Arc::clone(&github)).await?;
    // The lander listens from the start: a first run registers the repo with auto-land on.
    let run = register_and_launch(&service, &repo, true, "p1-open", Rigour::Standard, None)
        .await?
        .run_id;
    let repo_id = service.engine().get_run(&run).await?.repo_id;
    let auto_land = UpdateRepoRequest {
        auto_land_pr: Some(true),
        ..UpdateRepoRequest::default()
    };
    service.update_repo(&repo_id, auto_land, Owner).await?;
    let state = service.engine().wait_for_run(&run, WAIT).await?;
    let snap = service.run_snapshot(&run).await?.snapshot;
    assert_eq!(state, RunState::Completed, "{:?}", snap.decisions);
    assert_eq!(snap.completed_council_fix_rounds, 3);
    // Time for the unattended lander to act on the finished run, were it to.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_blocked(&service, &repo, &github, &run).await?;

    // It can never be applied, so it does not pin its repo.
    assert!(service.delete_repo(&repo_id, Owner).await?.deleted);
    service.shutdown().await;
    Ok(())
}

/// One model family is a degraded review: the owner may waive it, not the P1 it confirmed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn waiving_a_degraded_review_does_not_deliver_its_open_p1() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, home) = repo_with_origin(tmp.path())?;
    let github = Arc::new(MockGithubClient::new());
    let mock = two_file_mock(false, false, true);
    let service = mock_service(&home, mock, Arc::clone(&github)).await?;
    let config = home.join("owner-config.toml");
    let families = std::fs::read_to_string(&config)?;
    let (one_family, _) = families
        .split_once("[models.roles.verifier]")
        .ok_or("config")?;
    std::fs::write(&config, one_family)?;
    let run = register_and_launch(&service, &repo, true, "degraded", Rigour::Standard, None)
        .await?
        .run_id;
    assert_eq!(
        service.engine().wait_for_run(&run, WAIT).await?,
        RunState::Paused
    );
    let snap = service.run_snapshot(&run).await?.snapshot;
    let card = snap.pending_card().ok_or("no card")?.clone();
    assert_eq!(card.kind, DecisionKind::CouncilEscalation, "{card:?}");
    let waive = ResolveDecisionRequest {
        approved: true,
        choice: Some("Waive Blind Council".to_owned()),
        ..ResolveDecisionRequest::default()
    };
    service
        .resolve_decision(&run, &card.id, waive, Owner)
        .await?;
    assert_eq!(
        service.engine().wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    let round = service
        .run_snapshot(&run)
        .await?
        .snapshot
        .council
        .ok_or("round")?;
    assert!(round.degraded_single_family);
    assert_blocked(&service, &repo, &github, &run).await?;
    service.shutdown().await;
    Ok(())
}
