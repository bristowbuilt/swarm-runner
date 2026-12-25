//! A run that ships leftover P1 findings says so in its pull request.

use std::sync::Arc;

use swarm_app::PrLandRequest;
use swarm_core::controls::Actor::Owner;
use swarm_core::scheduler::RunState;
use swarm_core::types::Rigour;
use swarm_github::MockGithubClient;

use crate::common::{Res, WAIT, register_and_launch};
use crate::review_and_fault_drills::{mock_service, repo_with_origin, two_file_mock};

/// The mock's fix never changes anything, so every fix round is spent and the P1 ships.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pr_body_lists_the_p1s_a_run_completed_with() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, home) = repo_with_origin(tmp.path())?;
    let github = Arc::new(MockGithubClient::new());
    let service = mock_service(
        &home,
        two_file_mock(false, false, true),
        Arc::clone(&github),
    )
    .await?;
    let run = register_and_launch(&service, &repo, true, "pr-open", Rigour::Standard, None)
        .await?
        .run_id;
    let state = service.engine().wait_for_run(&run, WAIT).await?;
    let decisions = service.run_snapshot(&run).await?.snapshot.decisions;
    assert_eq!(state, RunState::Completed, "{decisions:?}");
    let request = PrLandRequest { draft: false };
    let pr = service.land_pr(&run, request, Owner).await?;
    let (_, body) = github.pr_text(pr.number).ok_or("PR body missing")?;
    assert!(
        body.contains("Known issue left open [P1] `src/a.rs`: a() is wrong\n"),
        "{body}"
    );
    service.shutdown().await;
    Ok(())
}
