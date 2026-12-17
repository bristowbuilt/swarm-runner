//! `HubStore`: repos, runs, `(run_id, card_id)`-scoped decision cards, PR babysitters.

use swarm_core::gates::{DecisionCard, DecisionKind, DecisionStatus};
use swarm_core::ids::{DecisionCardId, RepoId, RunId};
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, UsageMetrics};
use swarm_store::{
    HubRepoEntry, HubRunEntry, HubStore, PrBabysitterRecord, PrBabysitterState, StoreError,
};

use crate::common::{Res, TestResult, hub_store, sha, tree};

fn repo(id: &str, path: &str) -> Res<HubRepoEntry> {
    Ok(HubRepoEntry {
        id: RepoId::parse(id)?,
        name: format!("Repo {id}"),
        path: path.to_owned(),
        default_base_branch: "main".to_owned(),
        github_enabled: false,
        created_at_utc: format!("2026-12-0{}T00:00:00Z", path.len() % 9),
    })
}

fn run(id: &str, repo: &str) -> Res<HubRunEntry> {
    Ok(HubRunEntry {
        id: RunId::parse(id)?,
        repo_id: RepoId::parse(repo)?,
        title: format!("Run {id}"),
        goal: "Ship it".to_owned(),
        rigour: Rigour::Standard,
        state: RunState::Planning,
        base_branch: "main".to_owned(),
        base_sha: sha(1)?,
        run_branch: format!("swarm/{id}"),
        run_root_path: format!("/runs/{id}"),
        max_cost_usd: Some(25.5),
        max_turns_per_worker: 40,
        total_input_tokens: 0,
        total_output_tokens: 0,
        total_cost_usd: None,
        created_at_utc: format!("2026-12-10T00:00:0{}Z", id.len() % 10),
        updated_at_utc: "2026-12-10T00:00:00Z".to_owned(),
        finished_at_utc: None,
        applied_at_utc: None,
    })
}

fn card(run: &str, id: &str, title: &str) -> Res<DecisionCard> {
    Ok(DecisionCard {
        id: DecisionCardId::parse(id)?,
        run_id: RunId::parse(run)?,
        kind: DecisionKind::GateOverride,
        gate_id: Some("full_check_on_head".to_owned()),
        code_tree_oid: Some(tree(2)?),
        title: title.to_owned(),
        body: "body".to_owned(),
        options: vec!["approve".to_owned()],
        status: DecisionStatus::Pending,
        resolution_choice: None,
        resolution_note: None,
        reruns: vec![swarm_core::scheduler::StepRerun {
            step: "turn-3".to_owned(),
            action: swarm_core::scheduler::SchedulerAction::kickoff(),
        }],
    })
}

async fn seeded() -> Res<(tempfile::TempDir, HubStore)> {
    let (dir, _path, hub) = hub_store().await?;
    hub.register_repo(&repo("repo-a", "/src/a")?).await?;
    hub.register_repo(&repo("repo-b", "/src/bb")?).await?;
    hub.create_run(&run("run-a1", "repo-a")?).await?;
    hub.create_run(&run("run-a22", "repo-a")?).await?;
    hub.create_run(&run("run-b1", "repo-b")?).await?;
    Ok((dir, hub))
}

#[tokio::test]
async fn repo_crud() -> TestResult {
    let (_dir, hub) = seeded().await?;
    let a = repo("repo-a", "/src/a")?;
    assert_eq!(hub.get_repo(&a.id).await?, Some(a.clone()));
    assert_eq!(
        hub.get_repo_by_path("/src/a")
            .await?
            .map(|r| r.to_repo_record()),
        Some(a.to_repo_record())
    );
    assert_eq!(hub.list_repos().await?.len(), 2);

    let dup = hub
        .register_repo(&repo("repo-c", "/src/a")?)
        .await
        .err()
        .ok_or("dup path")?;
    assert!(matches!(dup, StoreError::ConstraintViolation(_)), "{dup:?}");

    hub.update_repo_settings(&a.id, "develop", true).await?;
    let updated = hub.get_repo(&a.id).await?.ok_or("repo")?;
    assert_eq!(
        (updated.default_base_branch.as_str(), updated.github_enabled),
        ("develop", true)
    );

    let ghost = RepoId::parse("ghost")?;
    let err = hub
        .update_repo_settings(&ghost, "x", false)
        .await
        .err()
        .ok_or("missing")?;
    assert!(
        matches!(err, StoreError::NotFound { entity: "repo", .. }),
        "{err:?}"
    );

    hub.delete_repo(&a.id).await?;
    assert_eq!(hub.get_repo(&a.id).await?, None);
    assert_eq!(
        hub.list_runs(None).await?.len(),
        1,
        "runs cascade with their repo"
    );
    assert!(matches!(
        hub.delete_repo(&a.id).await,
        Err(StoreError::NotFound { .. })
    ));
    Ok(())
}

#[tokio::test]
async fn run_crud() -> TestResult {
    let (_dir, hub) = seeded().await?;
    let a1 = run("run-a1", "repo-a")?;
    assert_eq!(hub.get_run(&a1.id).await?, Some(a1.clone()));
    let in_a: Vec<String> = hub
        .list_runs(Some(&a1.repo_id))
        .await?
        .iter()
        .map(|r| r.id.to_string())
        .collect();
    assert_eq!(in_a, ["run-a1", "run-a22"]);
    assert_eq!(hub.list_runs(None).await?.len(), 3);

    let orphan = hub
        .create_run(&run("run-x", "no-repo")?)
        .await
        .err()
        .ok_or("fk")?;
    assert!(
        matches!(orphan, StoreError::ConstraintViolation(_)),
        "{orphan:?}"
    );

    hub.update_run_state(&a1.id, RunState::Running, "t1")
        .await?;
    assert_eq!(
        hub.get_run(&a1.id).await?.ok_or("run")?.finished_at_utc,
        None
    );
    hub.update_run_state(&a1.id, RunState::Completed, "t2")
        .await?;
    let usage = UsageMetrics {
        input_tokens: 7,
        output_tokens: 9,
        cost_usd: Some(0.1 + 0.2),
        ..UsageMetrics::default()
    };
    hub.update_run_usage(&a1.id, &usage, "t3").await?;
    hub.mark_run_applied(&a1.id, "t3a").await?;
    hub.update_run_budget(&a1.id, None, 99, "t4").await?;
    let got = hub.get_run(&a1.id).await?.ok_or("run")?;
    let mut want = a1;
    want.state = RunState::Completed;
    want.finished_at_utc = Some("t2".to_owned());
    want.applied_at_utc = Some("t3a".to_owned());
    (
        want.total_input_tokens,
        want.total_output_tokens,
        want.total_cost_usd,
    ) = (7, 9, Some(0.1 + 0.2));
    (
        want.max_cost_usd,
        want.max_turns_per_worker,
        want.updated_at_utc,
    ) = (None, 99, "t4".to_owned());
    assert_eq!(got, want);
    assert_eq!(got.to_run_record().state, RunState::Completed);

    let bad = hub
        .update_run_budget(&want.id, Some(-1.0), 1, "t5")
        .await
        .err()
        .ok_or("bad cap")?;
    assert!(matches!(bad, StoreError::ConstraintViolation(_)), "{bad:?}");
    let ghost = RunId::parse("ghost")?;
    assert!(matches!(
        hub.update_run_state(&ghost, RunState::Running, "t").await,
        Err(StoreError::NotFound { .. })
    ));
    Ok(())
}

#[tokio::test]
async fn decision_cards_are_isolated_per_run() -> TestResult {
    let (_dir, hub) = seeded().await?;
    let (ra, rb) = (RunId::parse("run-a1")?, RunId::parse("run-b1")?);
    let id = DecisionCardId::parse("dc-1")?;
    hub.upsert_decision_card(&card("run-a1", "dc-1", "A")?, "t1")
        .await?;
    hub.upsert_decision_card(&card("run-b1", "dc-1", "B")?, "t2")
        .await?;
    hub.upsert_decision_card(&card("run-a1", "dc-1", "A2")?, "t9")
        .await?;

    hub.resolve_decision_card(
        &ra,
        &id,
        DecisionStatus::Approved,
        Some("approve"),
        Some("ok"),
        "t3",
    )
    .await?;
    let a = hub.get_decision(&ra, &id).await?.ok_or("card a")?;
    let b = hub.get_decision(&rb, &id).await?.ok_or("card b")?;
    assert_eq!(
        (a.card.title.as_str(), a.created_at_utc.as_str()),
        ("A2", "t1"),
        "upsert keeps created_at"
    );
    assert_eq!(a.card.status, DecisionStatus::Approved);
    assert_eq!(a.card.resolution_note.as_deref(), Some("ok"));
    assert_eq!(a.resolved_at_utc.as_deref(), Some("t3"));
    assert_eq!(
        (b.card.status, b.resolved_at_utc),
        (DecisionStatus::Pending, None)
    );
    assert_eq!(b.card, card("run-b1", "dc-1", "B")?);

    assert_eq!(hub.list_decisions(Some(&rb)).await?.len(), 1);
    assert_eq!(hub.list_decisions(None).await?.len(), 2);

    let again = hub
        .resolve_decision_card(&ra, &id, DecisionStatus::Rejected, None, None, "t4")
        .await;
    assert!(
        matches!(again, Err(StoreError::ConstraintViolation(_))),
        "{again:?}"
    );
    let pending = hub
        .resolve_decision_card(&rb, &id, DecisionStatus::Pending, None, None, "t4")
        .await;
    assert!(
        matches!(pending, Err(StoreError::ConstraintViolation(_))),
        "{pending:?}"
    );
    let missing = hub
        .resolve_decision_card(
            &rb,
            &DecisionCardId::parse("dc-9")?,
            DecisionStatus::Approved,
            None,
            None,
            "t",
        )
        .await;
    assert!(
        matches!(missing, Err(StoreError::NotFound { .. })),
        "{missing:?}"
    );
    Ok(())
}

#[tokio::test]
async fn pr_babysitter_crud() -> TestResult {
    let (_dir, hub) = seeded().await?;
    let mut rec = PrBabysitterRecord {
        id: "pr-42".to_owned(),
        repo_id: RepoId::parse("repo-a")?,
        run_id: Some(RunId::parse("run-a1")?),
        pr_number: 42,
        head_sha: sha(3)?,
        base_branch: "main".to_owned(),
        state: PrBabysitterState::Watching,
        fix_rounds_used: 0,
        max_fix_rounds: 3,
        last_error: None,
        updated_at_utc: "t1".to_owned(),
    };
    hub.upsert_pr_babysitter(&rec).await?;
    rec.state = PrBabysitterState::Fixing;
    rec.fix_rounds_used = 1;
    rec.last_error = Some("ci red".to_owned());
    hub.upsert_pr_babysitter(&rec).await?;
    assert_eq!(hub.get_pr_babysitter("pr-42").await?, Some(rec.clone()));
    assert_eq!(hub.list_pr_babysitters().await?, vec![rec.clone()]);

    hub.delete_pr_babysitter("pr-42").await?;
    assert_eq!(hub.get_pr_babysitter("pr-42").await?, None);
    assert!(matches!(
        hub.delete_pr_babysitter("pr-42").await,
        Err(StoreError::NotFound { .. })
    ));
    Ok(())
}
