//! Numbered `user_version` migrations, pragmas, and fail-loud version checks.

use swarm_core::ports::CheckStatus;
use swarm_core::types::SandboxMode;
use swarm_store::{HUB_SCHEMA_VERSION, HubStore, RUN_SCHEMA_VERSION, RunStore, StoreError};

use crate::common::{TestResult, hub_store, raw, run_store, temp_db};

fn user_version(path: &std::path::PathBuf) -> crate::common::Res<i64> {
    Ok(raw(path)?.pragma_query_value(None, "user_version", |row| row.get(0))?)
}

#[tokio::test]
async fn fresh_databases_are_at_latest_version_in_wal_mode() -> TestResult {
    assert_eq!((HUB_SCHEMA_VERSION, RUN_SCHEMA_VERSION), (2, 12));
    let (_hd, hub_path, _hub) = hub_store().await?;
    let (_rd, run_path, _run) = run_store().await?;
    assert_eq!(user_version(&hub_path)?, 2);
    assert_eq!(user_version(&run_path)?, 12);
    for path in [&hub_path, &run_path] {
        let mode: String = raw(path)?.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        assert_eq!(mode, "wal");
    }
    Ok(())
}

fn seed_v1_run_db(v1_path: &std::path::PathBuf) -> TestResult {
    std::fs::create_dir_all(v1_path.parent().ok_or("no parent")?)?;
    let conn = raw(v1_path)?;
    conn.execute_batch(
        "CREATE TABLE run_meta (
            singleton_id INTEGER PRIMARY KEY CHECK (singleton_id = 1),
            run_id TEXT NOT NULL, repo_id TEXT NOT NULL, rigour TEXT NOT NULL, state TEXT NOT NULL,
            paused_from TEXT, pause_reason TEXT, required_project_checks_json TEXT NOT NULL,
            healthy_families_json TEXT NOT NULL, budget_json TEXT NOT NULL, usage_json TEXT NOT NULL,
            run_root_head TEXT, code_tree_oid TEXT, unreviewed_commits INTEGER NOT NULL DEFAULT 0,
            changed_file_count INTEGER NOT NULL DEFAULT 0, cli_override_reason TEXT,
            current_spec_file_hashes_json TEXT NOT NULL, ticket_builders_json TEXT NOT NULL,
            completed_council_fix_rounds INTEGER NOT NULL DEFAULT 0,
            next_decision_seq INTEGER NOT NULL DEFAULT 1, next_council_seq INTEGER NOT NULL DEFAULT 1,
            active_council_id TEXT
        );
        INSERT INTO run_meta (
            singleton_id, run_id, repo_id, rigour, state, required_project_checks_json,
            healthy_families_json, budget_json, usage_json, current_spec_file_hashes_json,
            ticket_builders_json
        ) VALUES (
            1, 'run-1', 'repo-1', 'fast', 'running', '[]', '[]',
            '{\"max_cost_usd\":null,\"max_turns_per_worker\":40,\"max_concurrent_agent_turns\":8,\"max_concurrent_build_jobs\":4}',
            '{\"input_tokens\":0,\"output_tokens\":0,\"cache_read_tokens\":0,\"cost_usd\":null,\"duration_ms\":0}',
            '{}', '{}'
        );
        CREATE TABLE specs (
            id TEXT PRIMARY KEY, ord INTEGER NOT NULL, ticket_id TEXT NOT NULL,
            version INTEGER NOT NULL, author TEXT NOT NULL, commit_sha TEXT NOT NULL,
            test_paths TEXT NOT NULL, non_goals TEXT NOT NULL, red_test_json TEXT,
            locked_hashes TEXT NOT NULL, state TEXT NOT NULL, correctness TEXT,
            simplicity TEXT, scope_fit TEXT, reviewer TEXT, reviewed_at TEXT, updated_at TEXT NOT NULL
        );
        CREATE TABLE proofs (
            id INTEGER PRIMARY KEY AUTOINCREMENT, ticket_id TEXT, kind TEXT NOT NULL,
            commit_sha TEXT NOT NULL, code_tree_oid TEXT NOT NULL, actor TEXT NOT NULL,
            passed INTEGER NOT NULL, summary TEXT NOT NULL, created_at TEXT NOT NULL
        );
        INSERT INTO proofs (kind, commit_sha, code_tree_oid, actor, passed, summary, created_at)
        VALUES ('full_check', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', 'hub', 0, 'rust: failed (exit 1)', 't0'),
               ('full_check', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', 'hub', 1, 'rust: passed', 't1');
        CREATE TABLE turn_usage (
            id INTEGER PRIMARY KEY AUTOINCREMENT, member_name TEXT NOT NULL, ticket_id TEXT,
            provider TEXT NOT NULL, model TEXT NOT NULL,
            input_tokens INTEGER NOT NULL DEFAULT 0, output_tokens INTEGER NOT NULL DEFAULT 0,
            cache_read_tokens INTEGER NOT NULL DEFAULT 0, cost_usd REAL,
            duration_ms INTEGER NOT NULL, outcome TEXT NOT NULL, created_at TEXT NOT NULL
        );
        INSERT INTO turn_usage (member_name, provider, model, duration_ms, outcome, created_at)
        VALUES ('builder-1', 'anthropic', 'claude', 5, 'completed', 't0');
        CREATE TABLE decision_cards (
            id TEXT PRIMARY KEY, ord INTEGER NOT NULL, run_id TEXT NOT NULL, kind TEXT NOT NULL,
            gate_id TEXT, code_tree_oid TEXT, title TEXT NOT NULL, body TEXT NOT NULL,
            options_json TEXT NOT NULL, status TEXT NOT NULL, resolution_choice TEXT, resolution_note TEXT
        );
        CREATE TABLE council_rounds (
            id TEXT PRIMARY KEY, ord INTEGER NOT NULL, head_sha TEXT NOT NULL,
            code_tree_oid TEXT NOT NULL, fix_round INTEGER NOT NULL DEFAULT 0,
            max_fix_rounds INTEGER NOT NULL DEFAULT 1,
            degraded_single_family INTEGER NOT NULL DEFAULT 0, status TEXT NOT NULL,
            expected_judges_json TEXT NOT NULL, submitted_judges_json TEXT NOT NULL,
            created_at TEXT NOT NULL
        );
        CREATE TABLE tickets (
            id TEXT PRIMARY KEY, ord INTEGER NOT NULL, title TEXT NOT NULL, goal TEXT NOT NULL,
            state TEXT NOT NULL, owned_paths TEXT NOT NULL, depends_on TEXT NOT NULL,
            base_sha TEXT, head_sha TEXT, merged_sha TEXT,
            revision_count INTEGER NOT NULL DEFAULT 0, updated_at TEXT NOT NULL
        );
        INSERT INTO tickets (id, ord, title, goal, state, owned_paths, depends_on, updated_at)
        VALUES ('t1', 0, 'T1', 'G1', 'waiting_deps', '[\"src/a.rs\"]', '[]', '2026-01-01T00:00:00Z');
        CREATE TABLE members (
            name TEXT PRIMARY KEY, role TEXT NOT NULL, verifier_lens TEXT,
            blinded INTEGER NOT NULL DEFAULT 0, ticket_id TEXT, provider TEXT NOT NULL,
            model TEXT NOT NULL, worktree_path TEXT, state TEXT NOT NULL, session_id TEXT,
            turns_used INTEGER NOT NULL DEFAULT 0, auth_token TEXT NOT NULL UNIQUE
        );
        INSERT INTO members (name, role, provider, model, state, session_id, turns_used, auth_token)
        VALUES ('builder-1', 'builder', 'anthropic', 'claude', 'waiting', 'sess-1', 2, 'tok-1');",
    )?;
    conn.pragma_update(None, "user_version", 1)?;
    Ok(())
}

#[tokio::test]
async fn reopening_is_idempotent_and_upgrades_v1_run_db() -> TestResult {
    let (_dir, path, store) = run_store().await?;
    store
        .post_message("general", "owner", "hello", "t0")
        .await?;
    drop(store);
    let store = RunStore::open(&path).await?;
    assert_eq!(user_version(&path)?, 12);
    assert_eq!(store.list_messages(None, None).await?.len(), 1);
    drop(store);

    // A shipped v1 `run.db` upgrades cleanly through v2 to v12.
    let (_v1_dir, v1_path) = temp_db("run-v1.db")?;
    seed_v1_run_db(&v1_path)?;
    let upgraded = RunStore::open(&v1_path).await?;
    assert_eq!(user_version(&v1_path)?, 12);
    let members = upgraded.list_members().await?;
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].record.session_id.as_deref(), Some("sess-1"));
    assert_eq!(members[0].session_cost_usd, 0.0);
    let turns = upgraded.list_turn_usage(true).await?;
    assert_eq!((turns[0].role, turns[0].final_text.as_str()), (None, ""));
    let mut loaded = upgraded.load_snapshot().await?.ok_or("missing snapshot")?;
    assert_eq!(loaded.verify_sandbox_override, None);
    let proof = loaded.proofs.first().ok_or("missing proof")?;
    assert_eq!((proof.output.as_deref(), proof.duration_ms), (None, 0));
    // v6 derives each old proof's status from `passed`.
    let statuses: Vec<CheckStatus> = loaded.proofs.iter().map(|p| p.status).collect();
    assert_eq!(statuses, [CheckStatus::Failed, CheckStatus::Passed]);
    assert_eq!(loaded.held, Vec::new());
    loaded.verify_sandbox_override = Some(SandboxMode::Enforced);
    upgraded.save_snapshot(&loaded).await?;
    assert_eq!(
        upgraded
            .load_snapshot()
            .await?
            .and_then(|s| s.verify_sandbox_override),
        Some(SandboxMode::Enforced)
    );
    let scenarios_json: String = raw(&v1_path)?.query_row(
        "SELECT acceptance_scenarios_json FROM tickets WHERE id = 't1'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(scenarios_json, "[]");
    Ok(())
}

#[tokio::test]
async fn newer_user_version_is_rejected_loudly() -> TestResult {
    let hub_newer = i64::try_from(HUB_SCHEMA_VERSION)? + 1;
    let run_newer = i64::try_from(RUN_SCHEMA_VERSION)? + 1;
    for (file, newer) in [("hub.db", hub_newer), ("run.db", run_newer)] {
        let (_dir, path) = temp_db(file)?;
        std::fs::create_dir_all(path.parent().ok_or("no parent")?)?;
        raw(&path)?.pragma_update(None, "user_version", newer)?;
        let err = if file == "hub.db" {
            HubStore::open(&path).await.err()
        } else {
            RunStore::open(&path).await.err()
        }
        .ok_or("expected MigrationFailed")?;
        assert!(matches!(err, StoreError::MigrationFailed(_)), "{err:?}");
        assert_eq!(user_version(&path)?, newer, "must not touch a newer db");
    }
    Ok(())
}

#[tokio::test]
async fn pre_r3_v10_run_db_opens_cleanly_and_fails_closed_on_legacy_overrides() -> TestResult {
    use swarm_core::gates::evaluate_completion_gate;

    let (_dir, path, store) = run_store().await?;
    drop(store);
    let conn = raw(&path)?;
    // Craft pre-r3 v10 rows:
    // - baseline_json with FailureSignature lacking `failed_stages` and `truncated`
    // - held_json with RunFinalChecks lacking `force_kind`
    // - approved GateOverride card using legacy `required_project_checks` gate id
    // - DomainEvent::ModelReassigned in `events` table
    let sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let tree = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    conn.execute(
        "INSERT INTO run_meta (
            singleton_id, run_id, repo_id, rigour, state, required_project_checks_json,
            healthy_families_json, budget_json, usage_json, run_root_head, code_tree_oid,
            current_spec_file_hashes_json, ticket_builders_json, held_json, step_reruns_json,
            baseline_json
        ) VALUES (
            1, 'run-legacy', 'repo-1', 'fast', 'final_verification', '[\"visual\",\"verify\"]',
            '[\"claude\",\"gemini\"]',
            '{\"max_cost_usd\":null,\"max_turns_per_worker\":40,\"max_concurrent_agent_turns\":8,\"max_concurrent_build_jobs\":4}',
            '{\"input_tokens\":0,\"output_tokens\":0,\"cache_read_tokens\":0,\"cost_usd\":null,\"duration_ms\":0}',
            ?1, ?2, '{}', '{}',
            '[{\"action\":\"run_final_checks\",\"head_sha\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\"code_tree_oid\":\"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\",\"required_project_checks\":[\"visual\"]}]',
            '{}',
            '{\"status\":\"proceeded\",\"failures\":[{\"step\":\"proof-1\",\"signature\":{\"kind\":\"full_check\",\"failed_commands\":[\"rust\"],\"failed_tests\":[\"old_test\"],\"output_lines\":[]},\"summary\":\"rust failed\"}]}'
        )",
        [sha, tree],
    )?;
    conn.execute(
        "INSERT INTO tickets (id, ord, title, goal, state, owned_paths, depends_on, acceptance_scenarios_json, head_sha, merged_sha, revision_count, updated_at)
         VALUES ('t1', 0, 'T1', 'G1', 'merged', '[\"src/a.rs\"]', '[]', '[]', ?1, ?1, 0, 't0')",
        [sha],
    )?;
    conn.execute(
        "INSERT INTO proofs (ticket_id, kind, commit_sha, code_tree_oid, actor, passed, summary, created_at, status)
         VALUES (NULL, 'full_check', ?1, ?2, 'hub', 1, 'ok', 't0', 'passed'),
                ('t1', 'diff_signoff', ?1, ?2, 'review-t1', 1, 'ok', 't0', 'passed')",
        [sha, tree],
    )?;
    conn.execute(
        "INSERT INTO decision_cards (id, ord, run_id, kind, gate_id, code_tree_oid, title, body, options_json, status, resolution_choice, resolution_note, reruns_json)
         VALUES ('dc-1', 0, 'run-legacy', 'gate_override', 'required_project_checks', ?1, 'legacy override', 'old note', '[\"Waive Gate & Resume\",\"Cancel Run\"]', 'approved', 'waive', 'old', '[]')",
        [tree],
    )?;
    conn.execute(
        "INSERT INTO events (kind, payload_json, created_at)
         VALUES ('model_reassigned', '{\"event\":\"model_reassigned\",\"run_id\":\"run-legacy\",\"reassignment\":{\"target\":{\"kind\":\"role\",\"name\":\"builder\"},\"driver\":\"claude_cli\",\"provider\":\"anthropic\",\"model\":\"sonnet\",\"family\":\"claude\",\"actor\":\"owner\",\"created_at_utc\":\"t0\"}}', 't0')",
        [],
    )?;
    drop(conn);

    let reopened = RunStore::open(&path).await?;
    assert_eq!(user_version(&path)?, 12);
    let snap = reopened.load_snapshot().await?.ok_or("missing snapshot")?;
    assert_eq!(snap.known_baseline_failures().len(), 1);
    assert_eq!(
        snap.known_baseline_failures()[0].signature.failed_stages,
        Vec::<String>::new()
    );
    assert!(!snap.known_baseline_failures()[0].signature.truncated);
    assert_eq!(snap.held.len(), 1);
    assert_eq!(reopened.list_events(None).await?.len(), 1);

    // Legacy blanket `required_project_checks` override does NOT silently waive individual
    // `project_check:<id>` gates (fails closed).
    let gate = evaluate_completion_gate(&snap.gate_input());
    assert!(!gate.passed);
    let codes: Vec<&str> = gate.blockers.iter().map(|b| b.code.as_str()).collect();
    assert!(codes.contains(&"project_check:visual"), "{codes:?}");
    assert!(codes.contains(&"project_check:verify"), "{codes:?}");
    Ok(())
}

/// Real v10 (`user_version = 10`, pre-round-4 schema without v11 columns) upgrades cleanly to
/// v11, loads pre-r4 serialized fields safely, and fails safe on pre-upgrade untagged halt and
/// baseline-fault cards (`gate_id: None`).
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end real v10-to-v11 schema upgrade and untagged card drill"
)]
#[tokio::test]
async fn real_v10_upgrade_to_v11_loads_old_rows_and_untagged_cards_fail_safe() -> TestResult {
    use swarm_core::baseline::BASELINE_PROCEED_CHOICE;
    use swarm_core::gates::DecisionStatus;
    use swarm_core::ids::{DecisionCardId, MemberName, TicketId};
    use swarm_core::ports::TurnStatus;
    use swarm_core::scheduler::{
        PauseReason, RunState, SchedulerAction, SchedulerEvent, WorkflowScheduler,
    };

    let (_dir, path) = temp_db("run-v10-upgrade.db")?;
    seed_v1_run_db(&path)?;
    {
        let conn = raw(&path)?;
        // Apply v2..v10 schema columns manually so the DB is genuinely at user_version = 10.
        conn.execute_batch(
            "ALTER TABLE members ADD COLUMN session_cost_usd REAL NOT NULL DEFAULT 0.0;
             ALTER TABLE tickets ADD COLUMN acceptance_scenarios_json TEXT NOT NULL DEFAULT '[]';
             ALTER TABLE run_meta ADD COLUMN verify_sandbox_override TEXT;
             ALTER TABLE proofs ADD COLUMN output TEXT;
             ALTER TABLE proofs ADD COLUMN duration_ms INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE turn_usage ADD COLUMN role TEXT;
             ALTER TABLE turn_usage ADD COLUMN final_text TEXT NOT NULL DEFAULT '';
             ALTER TABLE proofs ADD COLUMN status TEXT NOT NULL DEFAULT 'failed';
             ALTER TABLE run_meta ADD COLUMN held_json TEXT NOT NULL DEFAULT '[]';
             ALTER TABLE decision_cards ADD COLUMN reruns_json TEXT NOT NULL DEFAULT '[]';
             ALTER TABLE run_meta ADD COLUMN step_reruns_json TEXT NOT NULL DEFAULT '{}';
             ALTER TABLE run_meta ADD COLUMN model_reassignments_json TEXT NOT NULL DEFAULT '[]';
             ALTER TABLE run_meta ADD COLUMN reduced_councils_json TEXT NOT NULL DEFAULT '[]';
             ALTER TABLE council_rounds ADD COLUMN dropped_judges_json TEXT NOT NULL DEFAULT '[]';
             ALTER TABLE proofs ADD COLUMN env_keys_json TEXT NOT NULL DEFAULT '[]';
             ALTER TABLE proofs ADD COLUMN inherited_from_baseline INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE run_meta ADD COLUMN baseline_json TEXT NOT NULL DEFAULT '{\"status\":\"pending\"}';
             ALTER TABLE run_meta ADD COLUMN pre_split_tickets_json TEXT;
             ALTER TABLE council_rounds ADD COLUMN judge_coverage_json TEXT NOT NULL DEFAULT '{}';
             ALTER TABLE turn_usage ADD COLUMN error_message TEXT;
             ALTER TABLE turn_usage ADD COLUMN review_coverage_json TEXT;
             UPDATE run_meta SET state = 'paused', paused_from = 'running', pause_reason = 'environment_fault',
                 run_root_head = 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
                 code_tree_oid = 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb',
                 next_decision_seq = 3,
                 baseline_json = '{\"status\":\"proceeded\",\"failures\":[{\"step\":\"proof-1\",\"signature\":{\"kind\":\"full_check\",\"failed_commands\":[\"rust\"],\"failed_stages\":[\"rust:test\"],\"failed_tests\":[\"t_old\"],\"output_lines\":[],\"truncated\":false},\"summary\":\"rust failed\"}]}';
             UPDATE tickets SET state = 'building' WHERE id = 't1';
             UPDATE turn_usage SET review_coverage_json = '{\"files_to_review\":[\"src/a.rs\"],\"reviewed_files\":[\"src/a.rs\"],\"generated_files\":[]}';
             INSERT INTO decision_cards (id, ord, run_id, kind, gate_id, code_tree_oid, title, body, options_json, status, resolution_choice, resolution_note, reruns_json)
             VALUES ('dc-1', 0, 'run-1', 'environment_fault', NULL, 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb',
                     'Run halted: old untagged halt', 'old halt body', '[\"Approve & Resume\",\"Cancel Run\"]',
                     'pending', NULL, NULL, '[]'),
                    ('dc-2', 1, 'run-1', 'environment_fault', NULL, 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb',
                     'Old untagged baseline fault', 'old baseline body', '[\"Re-run Step\",\"Cancel Run\"]',
                     'pending', NULL, NULL,
                     '[{\"step\":\"proof-1\",\"action\":{\"action\":\"run_baseline_check\",\"head_sha\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\"code_tree_oid\":\"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\"}}]');",
        )?;
        conn.pragma_update(None, "user_version", 10)?;
    }
    assert_eq!(user_version(&path)?, 10);

    let upgraded = RunStore::open(&path).await?;
    assert_eq!(user_version(&path)?, 12);
    let snap = upgraded.load_snapshot().await?.ok_or("missing snapshot")?;
    assert_eq!(snap.initial_max_turns_per_worker, None);
    assert_eq!(snap.peak_member_turns, 2);
    assert_eq!(snap.unreported_cost_turns, 1);
    assert!(!snap.known_baseline_failures()[0].signature.unparsed);
    assert_eq!(snap.decisions[1].reruns[0].title, None);
    assert_eq!(snap.decisions[1].reruns[0].detail, None);
    let turns = upgraded.list_turn_usage(false).await?;
    assert_eq!(
        turns[0]
            .review_coverage
            .as_ref()
            .ok_or("missing coverage")?
            .ignored_unshown_claims,
        Vec::<String>::new()
    );

    // 1. Untagged old halt card (`dc-1`, gate_id=None, reruns=[]): a new TurnFailed must NOT
    //    hijack/overwrite it, and cancelling ticket t1 must NOT auto-resolve it.
    let mut halt_snap = snap.clone();
    halt_snap.decisions.retain(|c| c.id.as_str() == "dc-1");
    WorkflowScheduler::advance(
        &mut halt_snap,
        SchedulerEvent::TurnFailed {
            member: MemberName::parse("build-t1")?,
            step: "turn-5".to_owned(),
            model: "a/b".to_owned(),
            status: TurnStatus::TimedOut,
            error: "late fault".to_owned(),
            rerun: SchedulerAction::DispatchBuilder {
                ticket_id: TicketId::parse("t1")?,
            },
        },
    )?;
    assert_eq!(
        halt_snap.decisions.len(),
        2,
        "step fault must open its own card instead of hijacking untagged halt card"
    );
    assert_eq!(
        halt_snap.decisions[0].title,
        "Run halted: old untagged halt"
    );
    assert_eq!(halt_snap.decisions[0].reruns.len(), 0);
    // Cancel ticket t1 -> auto-resolves the new step-fault card only, leaving dc-1 Pending & Paused!
    let mut cancel_snap = halt_snap.clone();
    cancel_snap.tickets.push(cancel_snap.tickets[0].clone());
    cancel_snap.tickets[1].id = TicketId::parse("t2")?;
    WorkflowScheduler::advance(
        &mut cancel_snap,
        SchedulerEvent::TicketCancelled {
            ticket_id: TicketId::parse("t1")?,
            actor: "owner".to_owned(),
        },
    )?;
    assert_eq!(cancel_snap.state, RunState::Paused);
    assert_eq!(
        cancel_snap.pause_reason,
        Some(PauseReason::EnvironmentFault)
    );
    assert_eq!(
        cancel_snap.pending_card().map(|c| c.id.as_str()),
        Some("dc-1")
    );

    // 2. Untagged old baseline-fault card (`dc-2`, gate_id=None, reruns=[RunBaselineCheck]):
    //    refuses Proceed with Known Failures, waive, and agent; owner re-run dispatches RunBaselineCheck.
    let mut base_snap = snap;
    base_snap.decisions.retain(|c| c.id.as_str() == "dc-2");
    base_snap.paused_from = Some(RunState::Planning);
    let dc2 = DecisionCardId::parse("dc-2")?;
    for (actor, choice) in [
        ("agent", None),
        ("owner", Some(BASELINE_PROCEED_CHOICE)),
        ("owner", Some("waive")),
    ] {
        assert!(
            WorkflowScheduler::advance(
                &mut base_snap.clone(),
                SchedulerEvent::DecisionResolved {
                    card_id: dc2.clone(),
                    status: DecisionStatus::Approved,
                    choice: choice.map(str::to_owned),
                    note: None,
                    new_max_cost_usd: None,
                    new_max_turns_per_worker: None,
                    reassignment: None,
                    drop_judge: None,
                    actor: actor.to_owned(),
                },
            )
            .is_err(),
            "expected refusal for ({actor}, {choice:?})"
        );
    }
    let actions = WorkflowScheduler::advance(
        &mut base_snap,
        SchedulerEvent::DecisionResolved {
            card_id: dc2,
            status: DecisionStatus::Approved,
            choice: None,
            note: None,
            new_max_cost_usd: None,
            new_max_turns_per_worker: None,
            reassignment: None,
            drop_judge: None,
            actor: "owner".to_owned(),
        },
    )?;
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, SchedulerAction::RunBaselineCheck { .. }))
    );
    Ok(())
}
