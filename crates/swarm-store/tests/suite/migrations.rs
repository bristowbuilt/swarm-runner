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
    assert_eq!((HUB_SCHEMA_VERSION, RUN_SCHEMA_VERSION), (2, 11));
    let (_hd, hub_path, _hub) = hub_store().await?;
    let (_rd, run_path, _run) = run_store().await?;
    assert_eq!(user_version(&hub_path)?, 2);
    assert_eq!(user_version(&run_path)?, 11);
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
    assert_eq!(user_version(&path)?, 11);
    assert_eq!(store.list_messages(None, None).await?.len(), 1);
    drop(store);

    // A shipped v1 `run.db` upgrades cleanly through v2 to v10.
    let (_v1_dir, v1_path) = temp_db("run-v1.db")?;
    seed_v1_run_db(&v1_path)?;
    let upgraded = RunStore::open(&v1_path).await?;
    assert_eq!(user_version(&v1_path)?, 11);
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
    for (file, newer) in [("hub.db", 3_i64), ("run.db", 12_i64)] {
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
    assert_eq!(user_version(&path)?, 11);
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
