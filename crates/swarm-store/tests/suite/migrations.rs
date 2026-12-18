//! Schema version setup, WAL mode, and fail-loud rejection of older or newer databases.

use swarm_store::{HUB_SCHEMA_VERSION, HubStore, RUN_SCHEMA_VERSION, RunStore, StoreError};

use crate::common::{TestResult, hub_store, raw, run_store, temp_db};

fn user_version(path: &std::path::PathBuf) -> crate::common::Res<i64> {
    Ok(raw(path)?.pragma_query_value(None, "user_version", |row| row.get(0))?)
}

#[tokio::test]
async fn fresh_databases_are_at_latest_version_in_wal_mode_and_reopen_cleanly() -> TestResult {
    let (_hd, hub_path, _hub) = hub_store().await?;
    let (_rd, run_path, run) = run_store().await?;
    assert_eq!(user_version(&hub_path)?, i64::try_from(HUB_SCHEMA_VERSION)?);
    assert_eq!(user_version(&run_path)?, i64::try_from(RUN_SCHEMA_VERSION)?);
    for path in [&hub_path, &run_path] {
        let mode: String = raw(path)?.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        assert_eq!(mode, "wal");
    }
    run.post_message("general", "owner", "hello", "t0").await?;
    drop(run);
    let reopened = RunStore::open(&run_path).await?;
    assert_eq!(reopened.list_messages(None, None).await?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn older_run_db_is_rejected_with_delete_instruction() -> TestResult {
    let (_dir, path) = temp_db("old-run.db")?;
    std::fs::create_dir_all(path.parent().ok_or("no parent")?)?;
    raw(&path)?.pragma_update(None, "user_version", 1)?;
    let err = RunStore::open(&path)
        .await
        .err()
        .ok_or("expected MigrationFailed")?;
    assert!(
        matches!(&err, StoreError::MigrationFailed(msg) if msg.contains("delete that run's directory")),
        "{err:?}"
    );
    assert_eq!(user_version(&path)?, 1, "must not touch older run db");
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
