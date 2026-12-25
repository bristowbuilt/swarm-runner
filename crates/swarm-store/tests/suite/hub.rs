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
        auto_land_pr: false,
        auto_babysit_pr: false,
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
        unreported_cost_turns: 0,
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
        reruns: vec![swarm_core::scheduler::StepRerun::new(
            "turn-3".to_owned(),
            swarm_core::scheduler::SchedulerAction::kickoff(),
        )],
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
    assert_eq!(hub.get_repo_by_path("/src/a").await?, Some(a.clone()));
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

#[tokio::test]
async fn update_repo_persists_toggles_and_keeps_settings_compatible() -> TestResult {
    let (_dir, hub) = seeded().await?;
    let a = repo("repo-a", "/src/a")?;
    assert!(!a.auto_land_pr && !a.auto_babysit_pr);

    // Enable both toggles via update_repo.
    hub.update_repo(&a.id, "release", true, true, true).await?;
    let got = hub.get_repo(&a.id).await?.ok_or("repo")?;
    assert_eq!(
        (
            got.default_base_branch.as_str(),
            got.github_enabled,
            got.auto_land_pr,
            got.auto_babysit_pr
        ),
        ("release", true, true, true)
    );
    let listed = hub
        .list_repos()
        .await?
        .into_iter()
        .find(|r| r.id == a.id)
        .ok_or("listed")?;
    assert_eq!(listed, got);

    // Legacy update_repo_settings updates only branch/github_enabled without clobbering toggles.
    hub.update_repo_settings(&a.id, "develop", true).await?;
    let got = hub.get_repo(&a.id).await?.ok_or("repo")?;
    assert_eq!(
        (
            got.default_base_branch.as_str(),
            got.github_enabled,
            got.auto_land_pr,
            got.auto_babysit_pr
        ),
        ("develop", true, true, true)
    );

    // Disable only auto_land_pr, then both.
    hub.update_repo(&a.id, "main", true, false, true).await?;
    let got = hub.get_repo(&a.id).await?.ok_or("repo")?;
    assert_eq!((got.auto_land_pr, got.auto_babysit_pr), (false, true));
    hub.update_repo(&a.id, "main", false, false, false).await?;
    let got = hub.get_repo(&a.id).await?.ok_or("repo")?;
    assert_eq!(
        (
            got.default_base_branch.as_str(),
            got.github_enabled,
            got.auto_land_pr,
            got.auto_babysit_pr
        ),
        ("main", false, false, false)
    );

    // Non-existent repo returns NotFound.
    let err = hub
        .update_repo(&RepoId::parse("ghost")?, "main", true, true, false)
        .await
        .err()
        .ok_or("missing")?;
    assert!(
        matches!(err, StoreError::NotFound { entity: "repo", .. }),
        "{err:?}"
    );

    // Legacy JSON without auto_land_pr / auto_babysit_pr defaults both to false.
    let legacy = r#"{"id":"legacy","name":"L","path":"/src/l","default_base_branch":"main","github_enabled":true,"created_at_utc":"2026-12-01T00:00:00Z"}"#;
    let decoded: HubRepoEntry = serde_json::from_str(legacy)?;
    assert_eq!(
        (
            decoded.github_enabled,
            decoded.auto_land_pr,
            decoded.auto_babysit_pr,
        ),
        (true, false, false)
    );
    Ok(())
}

#[tokio::test]
async fn v2_hub_migrates_to_v3_preserving_rows_with_false_toggles() -> TestResult {
    let (_dir, path) = crate::common::temp_db("hub-v2.db")?;
    std::fs::create_dir_all(path.parent().ok_or("no parent")?)?;
    {
        let conn = crate::common::raw(&path)?;
        conn.execute_batch(
            "CREATE TABLE repos (id TEXT PRIMARY KEY, name TEXT NOT NULL, path TEXT NOT NULL UNIQUE, \
             default_base_branch TEXT NOT NULL, github_enabled INTEGER NOT NULL DEFAULT 0, created_at TEXT NOT NULL); \
             CREATE TABLE runs (id TEXT PRIMARY KEY, repo_id TEXT NOT NULL REFERENCES repos(id) ON DELETE CASCADE, \
             title TEXT NOT NULL, goal TEXT NOT NULL, rigour TEXT NOT NULL, state TEXT NOT NULL, \
             base_branch TEXT NOT NULL, base_sha TEXT NOT NULL, run_branch TEXT NOT NULL, run_root_path TEXT NOT NULL, \
             max_cost_usd REAL, max_turns_per_worker INTEGER NOT NULL, total_input_tokens INTEGER NOT NULL DEFAULT 0, \
             total_output_tokens INTEGER NOT NULL DEFAULT 0, total_cost_usd REAL, created_at TEXT NOT NULL, \
             updated_at TEXT NOT NULL, finished_at TEXT, applied_at TEXT); \
             CREATE INDEX idx_runs_repo ON runs(repo_id); \
             CREATE TABLE decision_cards (run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE, id TEXT NOT NULL, \
             kind TEXT NOT NULL, gate_id TEXT, code_tree_oid TEXT, title TEXT NOT NULL, body TEXT NOT NULL, \
             options_json TEXT NOT NULL, status TEXT NOT NULL, resolution_choice TEXT, resolution_note TEXT, \
             created_at TEXT NOT NULL, resolved_at TEXT, reruns_json TEXT NOT NULL DEFAULT '[]', PRIMARY KEY (run_id, id)); \
             CREATE TABLE pr_babysitters (id TEXT PRIMARY KEY, repo_id TEXT NOT NULL REFERENCES repos(id) ON DELETE CASCADE, \
             run_id TEXT REFERENCES runs(id) ON DELETE SET NULL, pr_number INTEGER NOT NULL, head_sha TEXT NOT NULL, \
             base_branch TEXT NOT NULL, state TEXT NOT NULL, fix_rounds_used INTEGER NOT NULL DEFAULT 0, \
             max_fix_rounds INTEGER NOT NULL, last_error TEXT, updated_at TEXT NOT NULL); \
             PRAGMA user_version = 2;",
        )?;
        conn.execute(
            "INSERT INTO repos (id, name, path, default_base_branch, github_enabled, created_at) \
             VALUES ('repo-v2', 'Repo V2', '/src/v2', 'main', 1, '2026-12-01T00:00:00Z')",
            [],
        )?;
        let sha_hex = sha(1)?;
        conn.execute(
            "INSERT INTO runs (id, repo_id, title, goal, rigour, state, base_branch, base_sha, \
             run_branch, run_root_path, max_cost_usd, max_turns_per_worker, total_input_tokens, \
             total_output_tokens, total_cost_usd, created_at, updated_at, finished_at, applied_at) \
             VALUES ('run-v2', 'repo-v2', 'Existing run', 'Preserve me', 'standard', 'running', \
             'main', ?1, 'swarm/run-v2', '/runs/v2', NULL, 20, 0, 0, NULL, \
             '2026-12-01T00:00:00Z', '2026-12-01T00:00:00Z', NULL, NULL)",
            rusqlite::params![sha_hex.as_str()],
        )?;
    }

    let hub = HubStore::open(&path).await?;
    let ver: i64 =
        crate::common::raw(&path)?.pragma_query_value(None, "user_version", |r| r.get(0))?;
    assert_eq!(ver, 4);
    assert_eq!(ver, i64::try_from(swarm_store::HUB_SCHEMA_VERSION)?);

    let repos = hub.list_repos().await?;
    assert_eq!(repos.len(), 1);
    assert_eq!(
        (
            repos[0].id.as_str(),
            repos[0].github_enabled,
            repos[0].auto_land_pr,
            repos[0].auto_babysit_pr
        ),
        ("repo-v2", true, false, false)
    );
    let runs = hub.list_runs(Some(&repos[0].id)).await?;
    assert_eq!(runs.len(), 1);
    assert_eq!(
        (
            runs[0].id.as_str(),
            runs[0].title.as_str(),
            runs[0].unreported_cost_turns
        ),
        ("run-v2", "Existing run", 0)
    );
    assert_eq!(hub.count_active_runs().await?, 1);
    hub.update_run_unreported_cost_turns(&runs[0].id, 3, "2026-12-01T00:01:00Z")
        .await?;
    let updated = hub.get_run(&runs[0].id).await?.ok_or("missing run")?;
    assert_eq!(updated.unreported_cost_turns, 3);
    hub.update_run_state(&runs[0].id, RunState::Completed, "2026-12-01T00:02:00Z")
        .await?;
    assert_eq!(hub.count_active_runs().await?, 0);
    let mut legacy_run = serde_json::to_value(&runs[0])?;
    legacy_run
        .as_object_mut()
        .ok_or("run object")?
        .remove("unreported_cost_turns");
    let decoded: HubRunEntry = serde_json::from_value(legacy_run)?;
    assert_eq!(decoded.unreported_cost_turns, 0);
    Ok(())
}

#[tokio::test]
async fn concurrent_replacements_bind_one_successor() -> TestResult {
    use serde_json::json;
    use swarm_store::execution::Binding;
    let (_dir, path, hub) = hub_store().await?;
    let other = HubStore::open(path).await?;
    hub.register_repo(&repo("repo-a", "/src/a")?).await?;
    let mut prior = run("previous", "repo-a")?;
    let binding = Binding {
        claim_key: "original".into(),
        run_id: prior.id.clone(),
        identity: json!({"workspace_id":"ws","repo_id":"repo-a","issue_uuid":"issue"}),
        policy: json!({}),
    };
    hub.claim_admission(binding.clone()).await?;
    let owner = binding.clone();
    hub.execution_write(move |w| {
        w.reserve(&owner, "execution-request:recovery", 0, i64::MAX)?;
        Ok(())
    })
    .await?;
    prior.state = RunState::Cancelled;
    hub.create_run(&prior).await?;
    let explicit = Binding {
        claim_key: "explicit".into(),
        run_id: RunId::parse("explicit")?,
        policy: json!({"predecessor_run_id":prior.id}),
        ..binding.clone()
    };
    let inferred = Binding {
        claim_key: "inferred".into(),
        run_id: RunId::parse("inferred")?,
        ..binding
    };
    let (a, b) = tokio::join!(
        hub.claim_admission(explicit.clone()),
        other.claim_admission(inferred.clone())
    );
    let (winner, loser, request) = match (a, b) {
        (Ok((winner, true)), Err(StoreError::ConstraintViolation(_))) => {
            (winner, inferred, explicit)
        }
        (Err(StoreError::ConstraintViolation(_)), Ok((winner, true))) => {
            (winner, explicit, inferred)
        }
        result => return Err(format!("unexpected results {result:?}").into()),
    };
    assert_eq!(winner.policy["predecessor_run_id"], json!(prior.id));
    assert_eq!(hub.claim_admission(request).await?, (winner, false));
    assert!(
        hub.execution_read(move |reader| reader.by_key(&loser.claim_key))
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn released_initial_launch_allows_new_attempt() -> TestResult {
    use serde_json::json;
    use swarm_store::execution::Binding;
    let (_dir, _path, hub) = hub_store().await?;
    let first = Binding {
        claim_key: "first".into(),
        run_id: RunId::parse("first")?,
        identity: json!({"workspace_id":"ws","repo_id":"repo-a","issue_uuid":"issue"}),
        policy: json!({"resource":"scope"}),
    };
    let next = Binding {
        claim_key: "next".into(),
        run_id: RunId::parse("next")?,
        ..first.clone()
    };
    hub.claim_admission(first.clone()).await?;
    assert!(matches!(
        hub.claim_admission(next.clone()).await,
        Err(StoreError::ConstraintViolation(_))
    ));
    let denied = first.clone();
    hub.execution_write(move |w| {
        let lease = w.reserve(&denied, "scope:first", 0, i64::MAX)?;
        w.release(&lease)?;
        w.update(&denied, |state| {
            state
                .outcomes
                .insert("admission:denied".into(), json!(true));
            Ok(())
        })
    })
    .await?;
    assert!(hub.claim_admission(first.clone()).await?.1);
    // The previous release must not let another writer skip a retry before reserve.
    assert!(matches!(
        hub.claim_admission(next.clone()).await,
        Err(StoreError::ConstraintViolation(_))
    ));
    let lease = hub
        .execution_write(move |w| w.reserve(&first, "scope:first", 0, i64::MAX))
        .await?;
    assert!(matches!(
        hub.claim_admission(next.clone()).await,
        Err(StoreError::ConstraintViolation(_))
    ));
    hub.execution_write(move |w| w.release(&lease)).await?;
    assert_eq!(hub.claim_admission(next.clone()).await?, (next, true));
    Ok(())
}

#[tokio::test]
async fn released_replacements_leave_terminal_predecessor_available() -> TestResult {
    use serde_json::json;
    use swarm_store::execution::Binding;
    let (_dir, _path, hub) = hub_store().await?;
    hub.register_repo(&repo("repo-a", "/src/a")?).await?;
    let mut prior = run("previous", "repo-a")?;
    prior.state = RunState::Cancelled;
    let original = Binding {
        claim_key: "original".into(),
        run_id: prior.id.clone(),
        identity: json!({"workspace_id":"ws","repo_id":"repo-a","issue_uuid":"issue"}),
        policy: json!({"resource":"scope"}),
    };
    hub.claim_admission(original.clone()).await?;
    hub.create_run(&prior).await?;
    for key in ["explicit", "inferred", "retry"] {
        let mut request = Binding {
            claim_key: key.into(),
            run_id: RunId::parse(key)?,
            ..original.clone()
        };
        if key == "explicit" {
            request.policy["predecessor_run_id"] = json!(prior.id);
        }
        let (binding, fresh) = hub.claim_admission(request).await?;
        assert!(fresh);
        assert_eq!(binding.policy["predecessor_run_id"], json!(prior.id));
        hub.execution_write(move |w| {
            let lease = w.reserve(&binding, &format!("scope:{key}"), 0, i64::MAX)?;
            w.release(&lease)
        })
        .await?;
    }
    Ok(())
}
