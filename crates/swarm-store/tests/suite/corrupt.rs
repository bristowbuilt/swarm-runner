//! Fail-loud decoding: any undecodable value is `StoreError::CorruptRow`, never a default.

use swarm_core::ports::DomainEvent;
use swarm_core::scheduler::RunState;
use swarm_store::StoreError;

use crate::common::{TestResult, hub_store, populated_snapshot, raw, repo_id, run_id, run_store};

fn assert_corrupt(err: Option<StoreError>, want_table: &str, want_column: &str) -> TestResult {
    match err.ok_or("expected CorruptRow, got Ok")? {
        StoreError::CorruptRow { table, column, .. } => {
            assert_eq!((table, column), (want_table, want_column));
            Ok(())
        }
        other => Err(format!("expected CorruptRow, got {other:?}").into()),
    }
}

/// `(sql planting the corruption, table, column)` — each applied to a fresh, valid run.db.
const SNAPSHOT_CASES: &[(&str, &str, &str)] = &[
    (
        "UPDATE tickets SET state = 'exploded' WHERE id = 'zeta'",
        "tickets",
        "state",
    ),
    (
        "UPDATE tickets SET head_sha = 'NOT-A-SHA' WHERE id = 'zeta'",
        "tickets",
        "head_sha",
    ),
    (
        "UPDATE tickets SET head_sha = 'abc123' WHERE id = 'zeta'",
        "tickets",
        "head_sha",
    ),
    (
        "UPDATE tickets SET owned_paths = '[\"a\",' WHERE id = 'zeta'",
        "tickets",
        "owned_paths",
    ),
    (
        "UPDATE tickets SET depends_on = '[\"Bad Id\"]' WHERE id = 'alpha'",
        "tickets",
        "depends_on",
    ),
    (
        "UPDATE tickets SET acceptance_scenarios_json = '{\"bad\":1}' WHERE id = 'zeta'",
        "tickets",
        "acceptance_scenarios_json",
    ),
    (
        "UPDATE tickets SET revision_count = -1 WHERE id = 'zeta'",
        "tickets",
        "revision_count",
    ),
    (
        "UPDATE tickets SET title = X'FF' WHERE id = 'zeta'",
        "tickets",
        "title",
    ),
    (
        "UPDATE specs SET reviewer = NULL WHERE id = 'spec-z2'",
        "specs",
        "correctness",
    ),
    (
        "UPDATE specs SET correctness = '{\"revise\":' WHERE id = 'spec-z2'",
        "specs",
        "correctness",
    ),
    (
        "UPDATE specs SET state = 'Locked' WHERE id = 'spec-z2'",
        "specs",
        "state",
    ),
    (
        "UPDATE specs SET author = 'UPPER' WHERE id = 'spec-z2'",
        "specs",
        "author",
    ),
    ("UPDATE proofs SET passed = 2", "proofs", "passed"),
    ("UPDATE proofs SET kind = 'mystery_check'", "proofs", "kind"),
    (
        "UPDATE decision_cards SET options_json = '{}' WHERE id = 'dc-1'",
        "decision_cards",
        "options_json",
    ),
    (
        "UPDATE decision_cards SET status = '' WHERE id = 'dc-1'",
        "decision_cards",
        "status",
    ),
    (
        "UPDATE council_rounds SET submitted_judges_json = '[\"ok\", \"Not Ok\"]'",
        "council_rounds",
        "submitted_judges_json",
    ),
    (
        "UPDATE council_findings SET finding_id = 'abc'",
        "council_findings",
        "finding_id",
    ),
    (
        "UPDATE council_findings SET severity = 'p0'",
        "council_findings",
        "severity",
    ),
    (
        "UPDATE council_findings SET judge_family = '{\"other\":'",
        "council_findings",
        "judge_family",
    ),
    (
        "UPDATE run_meta SET budget_json = '[1, 2'",
        "run_meta",
        "budget_json",
    ),
    (
        "UPDATE run_meta SET paused_from = 'napping'",
        "run_meta",
        "paused_from",
    ),
    ("UPDATE run_meta SET run_id = 'Run 1'", "run_meta", "run_id"),
    (
        "UPDATE run_meta SET changed_file_count = 1.5",
        "run_meta",
        "changed_file_count",
    ),
    (
        "UPDATE run_meta SET active_council_id = 'council-404'",
        "run_meta",
        "active_council_id",
    ),
    (
        "UPDATE run_meta SET verify_sandbox_override = 'bogus'",
        "run_meta",
        "verify_sandbox_override",
    ),
    (
        "UPDATE run_meta SET models_override_json = '{bad'",
        "run_meta",
        "models_override_json",
    ),
    (
        "UPDATE run_meta SET models_override_json = '{\"unknown\":1}'",
        "run_meta",
        "models_override_json",
    ),
];

#[tokio::test]
async fn corrupt_snapshot_rows_fail_loud() -> TestResult {
    for (sql, table, column) in SNAPSHOT_CASES {
        let (_dir, path, store) = run_store().await?;
        store.save_snapshot(&populated_snapshot()?).await?;
        raw(&path)?.execute_batch(sql)?;
        let result = store.load_snapshot().await;
        assert_corrupt(result.err(), table, column).map_err(|e| format!("{sql}: {e}"))?;
    }
    Ok(())
}

#[tokio::test]
async fn corrupt_operational_rows_fail_loud() -> TestResult {
    let (_dir, path, store) = run_store().await?;
    let event = DomainEvent::RunStateChanged {
        run_id: run_id()?,
        state: RunState::Running,
    };
    store.append_event(&event, "t0").await?;
    raw(&path)?.execute_batch("UPDATE events SET kind = 'run_error'")?;
    assert_corrupt(store.list_events(None).await.err(), "events", "kind")?;
    raw(&path)?
        .execute_batch("UPDATE events SET kind = 'x', payload_json = '{\"event\":\"nope\"}'")?;
    assert_corrupt(
        store.list_events(None).await.err(),
        "events",
        "payload_json",
    )?;

    raw(&path)?.execute_batch(
        "INSERT INTO members (name, role, provider, model, state, auth_token) \
         VALUES ('Bad Name', 'builder', 'p', 'm', 'working', 't')",
    )?;
    assert_corrupt(store.list_members().await.err(), "members", "name")?;
    assert_corrupt(
        store.get_member_by_token("t").await.err(),
        "members",
        "name",
    )?;

    raw(&path)?.execute_batch(
        "INSERT INTO turn_usage (member_name, provider, model, input_tokens, duration_ms, outcome, created_at) \
         VALUES ('m', 'p', 'm', -5, 1, 'completed', 't')",
    )?;
    assert_corrupt(
        store.list_turn_usage(true).await.err(),
        "turn_usage",
        "input_tokens",
    )?;
    Ok(())
}

#[tokio::test]
async fn corrupt_hub_rows_fail_loud() -> TestResult {
    let (_dir, path, hub) = hub_store().await?;
    let conn = raw(&path)?;
    conn.execute_batch(
        "INSERT INTO repos (id, name, path, default_base_branch, github_enabled, created_at) \
         VALUES ('repo-1', 'r', '/r', 'main', 7, 't')",
    )?;
    assert_corrupt(
        hub.get_repo(&repo_id()?).await.err(),
        "repos",
        "github_enabled",
    )?;
    conn.execute_batch(
        "INSERT INTO runs (id, repo_id, title, goal, rigour, state, base_branch, base_sha, \
           run_branch, run_root_path, max_turns_per_worker, created_at, updated_at) \
         VALUES ('run-1', 'repo-1', 't', 'g', 'extreme', 'running', 'main', \
           '0101010101010101010101010101010101010101', 'swarm/run-1', '/x', 40, 't', 't')",
    )?;
    assert_corrupt(hub.list_repos().await.err(), "repos", "github_enabled")?;
    assert_corrupt(hub.list_runs(None).await.err(), "runs", "rigour")?;
    Ok(())
}
