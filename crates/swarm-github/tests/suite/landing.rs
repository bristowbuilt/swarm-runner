//! `PrLandingService` against a real repo, a bare `origin`, `RunWorkspaces` and `hub.db`.

use std::sync::Arc;

use swarm_core::ids::RunId;
use swarm_core::ports::DomainEvent;
use swarm_core::scheduler::RunState;
use swarm_core::types::Rigour;
use swarm_git::{RunWorkspaces, WorkspaceRoot};
use swarm_github::{GithubError, MockGithubClient, PrLandingService, RunPrSummary, render_pr_body};
use swarm_store::HubRunEntry;

use crate::common::{Fixture, Res, TestResult, commit_all, path_str, write};

/// A completed run whose `swarm/run-1` branch carries one commit past `main`.
async fn completed_run(fx: &Fixture) -> Res<HubRunEntry> {
    let run_id = RunId::parse("run-1")?;
    let layout = WorkspaceRoot::from_path(fx.tmp.path().join("ws"));
    let ws = RunWorkspaces::init_run_root(layout, &fx.repo, &fx.repo_id, &run_id, "main").await?;
    write(
        ws.run_root_path(),
        "src/feature.rs",
        "pub fn feature() {}\n",
    )?;
    commit_all(ws.run_root_path(), "feature")?;
    let run = HubRunEntry {
        id: run_id,
        repo_id: fx.repo_id.clone(),
        title: "Add feature".to_owned(),
        goal: "Add a feature function".to_owned(),
        rigour: Rigour::Standard,
        state: RunState::Completed,
        base_branch: "main".to_owned(),
        base_sha: ws.base_sha().clone(),
        run_branch: ws.run_branch().to_owned(),
        run_root_path: path_str(ws.run_root_path())?.to_owned(),
        max_cost_usd: None,
        max_turns_per_worker: 40,
        total_input_tokens: 1200,
        total_output_tokens: 340,
        total_cost_usd: Some(0.5),
        unreported_cost_turns: 0,
        created_at_utc: "2026-01-01T00:00:00Z".to_owned(),
        updated_at_utc: "2026-01-01T00:00:00Z".to_owned(),
        finished_at_utc: None,
        applied_at_utc: None,
    };
    fx.hub.create_run(&run).await?;
    Ok(run)
}

fn service(fx: &Fixture, mock: &Arc<MockGithubClient>) -> PrLandingService {
    PrLandingService::new(fx.hub.clone(), Arc::clone(mock) as _)
}

#[test]
fn body_reports_spend_badge_and_waived_gates() {
    let mut summary = RunPrSummary {
        goal: "Ship it".to_owned(),
        rigour: Rigour::Formal,
        ticket_count: 4,
        input_tokens: 10,
        output_tokens: 20,
        cost_usd: Some(1.234),
        degraded_single_family: false,
        council_notes: Vec::new(),
        waived_gates: Vec::new(),
        council_coverage: Vec::new(),
        generated_files: Vec::new(),
        inherited_baseline_failures: Vec::new(),
        delivery_refusal: None,
    };
    let plain = render_pr_body(&summary);
    assert!(plain.contains("**Goal:** Ship it"));
    assert!(plain.contains("| formal | 4 | 10 / 20 | $1.23 |"));
    assert!(!plain.contains("Single-Family") && !plain.contains("Waived"));
    summary.degraded_single_family = true;
    summary.waived_gates = vec!["council.blind".to_owned()];
    summary.cost_usd = None;
    let flagged = render_pr_body(&summary);
    assert!(flagged.contains("**Single-Family Blind Review**"));
    assert!(flagged.contains("### Waived gates\n\n- `council.blind`"));
    assert!(flagged.contains("| unknown |"));
}

fn summary_with_goal(goal: String) -> RunPrSummary {
    RunPrSummary {
        goal,
        rigour: Rigour::Standard,
        ticket_count: 1,
        input_tokens: 10,
        output_tokens: 20,
        cost_usd: Some(0.1),
        degraded_single_family: false,
        council_notes: Vec::new(),
        waived_gates: Vec::new(),
        council_coverage: Vec::new(),
        generated_files: Vec::new(),
        inherited_baseline_failures: Vec::new(),
        delivery_refusal: None,
    }
}

fn extract_goal(body: &str) -> Option<&str> {
    let after = body.split_once("**Goal:** ")?.1;
    Some(after.split_once("\n\n| Rigour |")?.0)
}

#[test]
fn body_preserves_goal_up_to_1500_chars_without_truncation() -> TestResult {
    let exact_ascii = "a".repeat(1_500);
    let body = render_pr_body(&summary_with_goal(format!("  {exact_ascii}\n  ")));
    let rendered = extract_goal(&body).ok_or("missing goal section")?;
    assert_eq!(rendered, exact_ascii);
    assert!(!rendered.contains("… [truncated]"));

    let exact_utf8: String = ['é', '漢', '🚀'].into_iter().cycle().take(1_500).collect();
    let utf8_body = render_pr_body(&summary_with_goal(exact_utf8.clone()));
    let rendered_utf8 = extract_goal(&utf8_body).ok_or("missing goal section")?;
    assert_eq!(rendered_utf8, exact_utf8);
    assert!(!rendered_utf8.contains("… [truncated]"));
    Ok(())
}

#[test]
fn body_truncates_ascii_goal_exceeding_1500_chars() -> TestResult {
    let mut goal = "x".repeat(1_499);
    goal.push(' ');
    goal.push_str(&"y".repeat(250));
    let expected_prefix = goal.chars().take(1_500).collect::<String>();
    assert_eq!(expected_prefix.chars().count(), 1_500);

    let body = render_pr_body(&summary_with_goal(goal));
    let rendered = extract_goal(&body).ok_or("missing goal section")?;
    assert_eq!(rendered, format!("{expected_prefix}\n\n… [truncated]"));
    Ok(())
}

#[test]
fn body_truncates_multibyte_utf8_goal_on_char_boundary() -> TestResult {
    let goal: String = ['漢', '🚀', 'é', '界']
        .into_iter()
        .cycle()
        .take(1_650)
        .collect();
    assert!(goal.len() > 1_650);
    let expected_prefix: String = goal.chars().take(1_500).collect();
    assert_eq!(expected_prefix.chars().count(), 1_500);

    let body = render_pr_body(&summary_with_goal(goal));
    let rendered = extract_goal(&body).ok_or("missing goal section")?;
    let (prefix, marker) = rendered
        .split_once("\n\n… [truncated]")
        .ok_or("missing truncation marker")?;
    assert_eq!(marker, "");
    assert_eq!(prefix, expected_prefix);
    assert_eq!(prefix.chars().count(), 1_500);
    Ok(())
}

#[tokio::test]
async fn lands_pushes_and_updates_one_pr_idempotently() -> TestResult {
    let fx = Fixture::new().await?;
    let run = completed_run(&fx).await?;
    let mock = Arc::new(MockGithubClient::new());
    let svc = service(&fx, &mock);
    let mut summary = RunPrSummary::from_run(&run, 3, true);
    summary.waived_gates = vec!["spec.lock".to_owned()];

    let pr = svc.land_run_as_pr(&fx.repo, &run, &summary, true).await?;
    assert_eq!((pr.number, pr.head_ref.as_str()), (1, "swarm/run-1"));
    assert!(pr.is_draft);
    let tip = crate::common::sh_git(&fx.repo, &["rev-parse", "refs/heads/swarm/run-1"])?;
    assert_eq!(fx.origin_head("swarm/run-1"), Some(tip));
    let (title, body) = mock.pr_text(1).ok_or("no PR text")?;
    assert_eq!(title, "Add feature");
    assert!(body.contains("Single-Family Blind Review"));
    assert!(body.contains("`spec.lock`"));
    assert!(body.contains("| standard | 3 | 1200 / 340 | $0.50 |"));
    let stored = fx.hub.get_run(&run.id).await?.ok_or("run missing")?;
    assert!(
        stored.applied_at_utc.is_none(),
        "opening a PR does not apply the run"
    );

    summary.degraded_single_family = false;
    summary.waived_gates.clear();
    let again = svc
        .land_run_as_pr(&fx.repo, &stored, &summary, true)
        .await?;
    assert_eq!(again.number, 1);
    assert_eq!(mock.pr_count(), 1);
    let (_, body) = mock.pr_text(1).ok_or("no PR text")?;
    assert!(!body.contains("Single-Family") && !body.contains("spec.lock"));
    let calls = mock.calls();
    assert_eq!(
        calls.iter().filter(|c| c.starts_with("create_pr")).count(),
        1
    );
    assert!(calls.contains(&"update_pr_body #1".to_owned()));
    assert!(calls.iter().all(|c| !c.contains("merge")));
    let restored = fx.hub.get_run(&run.id).await?.ok_or("run missing")?;
    assert_eq!(restored.applied_at_utc, None);
    Ok(())
}

#[tokio::test]
async fn refuses_unauthenticated_and_unfinished_runs_without_pushing() -> TestResult {
    let fx = Fixture::new().await?;
    let mut run = completed_run(&fx).await?;
    let mock = Arc::new(MockGithubClient::new());
    let svc = service(&fx, &mock);
    let summary = RunPrSummary::from_run(&run, 1, false);

    mock.set_auth_error(Some("not logged in"));
    let err = svc.land_run_as_pr(&fx.repo, &run, &summary, false).await;
    assert!(
        matches!(err, Err(GithubError::NotAuthenticated(_))),
        "{err:?}"
    );
    assert_eq!(fx.origin_head("swarm/run-1"), None);

    mock.set_auth_error(None);
    run.state = RunState::Running;
    let err = svc.land_run_as_pr(&fx.repo, &run, &summary, false).await;
    assert!(matches!(err, Err(GithubError::InvalidState(_))), "{err:?}");
    assert_eq!(fx.origin_head("swarm/run-1"), None);
    assert_eq!(mock.pr_count(), 0);
    Ok(())
}

#[tokio::test]
async fn run_completed_event_lands_only_github_repos_at_the_reported_head() -> TestResult {
    let fx = Fixture::new().await?;
    let run = completed_run(&fx).await?;
    let mock = Arc::new(MockGithubClient::new());
    let svc = service(&fx, &mock);
    let summary = RunPrSummary::from_run(&run, 2, false);
    let tip = crate::common::sh_git(&fx.repo, &["rev-parse", "refs/heads/swarm/run-1"])?;
    let event = |head: &str| -> Res<DomainEvent> {
        Ok(DomainEvent::RunCompleted {
            run_id: run.id.clone(),
            repo_id: fx.repo_id.clone(),
            head_sha: swarm_core::ids::CommitSha::parse(head)?,
            waived_gates: vec!["owner.waiver".to_owned()],
        })
    };

    let other = DomainEvent::RunError {
        run_id: run.id.clone(),
        error: "boom".to_owned(),
    };
    assert_eq!(
        svc.handle_domain_event(&other, &summary, false).await?,
        None
    );

    let stale = svc
        .handle_domain_event(&event(run.base_sha.as_str())?, &summary, false)
        .await;
    assert!(
        matches!(stale, Err(GithubError::InvalidState(_))),
        "{stale:?}"
    );
    assert_eq!(fx.origin_head("swarm/run-1"), None);

    fx.hub
        .update_repo_settings(&fx.repo_id, "main", false)
        .await?;
    assert_eq!(
        svc.handle_domain_event(&event(&tip)?, &summary, false)
            .await?,
        None
    );
    assert_eq!(mock.pr_count(), 0);

    fx.hub
        .update_repo_settings(&fx.repo_id, "main", true)
        .await?;
    let pr = svc
        .handle_domain_event(&event(&tip)?, &summary, false)
        .await?
        .ok_or("expected a PR")?;
    assert_eq!(pr.number, 1);
    assert_eq!(fx.origin_head("swarm/run-1"), Some(tip));
    let (_, body) = mock.pr_text(1).ok_or("no PR text")?;
    assert!(body.contains("`owner.waiver`"));
    Ok(())
}
