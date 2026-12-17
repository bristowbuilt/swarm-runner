//! Numbered `user_version` migrations, pragmas, and fail-loud version checks.

use swarm_store::{HUB_SCHEMA_VERSION, HubStore, RUN_SCHEMA_VERSION, RunStore, StoreError};

use crate::common::{TestResult, hub_store, raw, run_store, temp_db};

fn user_version(path: &std::path::PathBuf) -> crate::common::Res<i64> {
    Ok(raw(path)?.pragma_query_value(None, "user_version", |row| row.get(0))?)
}

#[tokio::test]
async fn fresh_databases_are_at_latest_version_in_wal_mode() -> TestResult {
    assert_eq!((HUB_SCHEMA_VERSION, RUN_SCHEMA_VERSION), (1, 3));
    let (_hd, hub_path, _hub) = hub_store().await?;
    let (_rd, run_path, _run) = run_store().await?;
    assert_eq!(user_version(&hub_path)?, 1);
    assert_eq!(user_version(&run_path)?, 3);
    for path in [&hub_path, &run_path] {
        let mode: String = raw(path)?.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        assert_eq!(mode, "wal");
    }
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
    assert_eq!(user_version(&path)?, 3);
    assert_eq!(store.list_messages(None, None).await?.len(), 1);
    drop(store);

    // A shipped v1 `run.db` (no `session_cost_usd` or `acceptance_scenarios_json`) upgrades to v3.
    let (_v1_dir, v1_path) = temp_db("run-v1.db")?;
    std::fs::create_dir_all(v1_path.parent().ok_or("no parent")?)?;
    {
        let conn = raw(&v1_path)?;
        conn.execute_batch(
            "CREATE TABLE tickets (
                id TEXT PRIMARY KEY,
                ord INTEGER NOT NULL,
                title TEXT NOT NULL,
                goal TEXT NOT NULL,
                state TEXT NOT NULL,
                owned_paths TEXT NOT NULL,
                depends_on TEXT NOT NULL,
                base_sha TEXT,
                head_sha TEXT,
                merged_sha TEXT,
                revision_count INTEGER NOT NULL DEFAULT 0,
                updated_at TEXT NOT NULL
            );
            INSERT INTO tickets (id, ord, title, goal, state, owned_paths, depends_on, updated_at)
            VALUES ('t1', 0, 'T1', 'G1', 'waiting_deps', '[\"src/a.rs\"]', '[]', '2026-01-01T00:00:00Z');
            CREATE TABLE members (
                name TEXT PRIMARY KEY,
                role TEXT NOT NULL,
                verifier_lens TEXT,
                blinded INTEGER NOT NULL DEFAULT 0,
                ticket_id TEXT,
                provider TEXT NOT NULL,
                model TEXT NOT NULL,
                worktree_path TEXT,
                state TEXT NOT NULL,
                session_id TEXT,
                turns_used INTEGER NOT NULL DEFAULT 0,
                auth_token TEXT NOT NULL UNIQUE
            );
            INSERT INTO members (name, role, provider, model, state, session_id, turns_used, auth_token)
            VALUES ('builder-1', 'builder', 'anthropic', 'claude', 'waiting', 'sess-1', 2, 'tok-1');",
        )?;
        conn.pragma_update(None, "user_version", 1)?;
    }
    let upgraded = RunStore::open(&v1_path).await?;
    assert_eq!(user_version(&v1_path)?, 3);
    let members = upgraded.list_members().await?;
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].record.session_id.as_deref(), Some("sess-1"));
    assert_eq!(members[0].session_cost_usd, 0.0);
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
    for (file, newer) in [("hub.db", 2_i64), ("run.db", 4_i64)] {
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
