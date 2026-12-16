//! Numbered `user_version` migrations, pragmas, and fail-loud version checks.

use swarm_store::{HUB_SCHEMA_VERSION, HubStore, RUN_SCHEMA_VERSION, RunStore, StoreError};

use crate::common::{TestResult, hub_store, raw, run_store, temp_db};

fn user_version(path: &std::path::PathBuf) -> crate::common::Res<i64> {
    Ok(raw(path)?.pragma_query_value(None, "user_version", |row| row.get(0))?)
}

#[tokio::test]
async fn fresh_databases_are_v1_in_wal_mode() -> TestResult {
    assert_eq!((HUB_SCHEMA_VERSION, RUN_SCHEMA_VERSION), (1, 1));
    let (_hd, hub_path, _hub) = hub_store().await?;
    let (_rd, run_path, _run) = run_store().await?;
    for path in [&hub_path, &run_path] {
        assert_eq!(user_version(path)?, 1);
        let mode: String = raw(path)?.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        assert_eq!(mode, "wal");
    }
    Ok(())
}

#[tokio::test]
async fn reopening_is_idempotent() -> TestResult {
    let (_dir, path, store) = run_store().await?;
    store
        .post_message("general", "owner", "hello", "t0")
        .await?;
    drop(store);
    let store = RunStore::open(&path).await?;
    assert_eq!(user_version(&path)?, 1);
    assert_eq!(store.list_messages(None, None).await?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn newer_user_version_is_rejected_loudly() -> TestResult {
    for file in ["hub.db", "run.db"] {
        let (_dir, path) = temp_db(file)?;
        std::fs::create_dir_all(path.parent().ok_or("no parent")?)?;
        raw(&path)?.pragma_update(None, "user_version", 2)?;
        let err = if file == "hub.db" {
            HubStore::open(&path).await.err()
        } else {
            RunStore::open(&path).await.err()
        }
        .ok_or("expected MigrationFailed")?;
        assert!(matches!(err, StoreError::MigrationFailed(_)), "{err:?}");
        assert_eq!(user_version(&path)?, 2, "must not touch a newer db");
    }
    Ok(())
}
