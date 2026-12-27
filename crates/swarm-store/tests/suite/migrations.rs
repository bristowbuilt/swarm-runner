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
async fn unsupported_run_schema_preserves_the_run_and_explains_safe_inspection() -> TestResult {
    let (_dir, path) = temp_db("old-run.db")?;
    std::fs::create_dir_all(path.parent().ok_or("no parent")?)?;
    raw(&path)?.execute_batch(
        "CREATE TABLE evidence(marker TEXT);
         INSERT INTO evidence VALUES('keep');
         PRAGMA user_version = 1;",
    )?;
    let err = RunStore::open(&path)
        .await
        .err()
        .ok_or("expected MigrationFailed")?;
    assert!(
        matches!(&err, StoreError::MigrationFailed(msg)
            if msg.contains("preserve the run directory")
                && msg.contains("copy")
                && msg.contains("compatible build")
                && !msg.contains("delete")),
        "{err:?}"
    );
    assert_eq!(user_version(&path)?, 1, "must not touch older run db");
    let marker: String = raw(&path)?.query_row("SELECT marker FROM evidence", [], |r| r.get(0))?;
    assert_eq!(marker, "keep");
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

use serde_json::json;
use swarm_core::ids::RunId;
use swarm_store::execution::{Binding, ExecutionState};

fn binding(key: &str, id: &str) -> crate::common::Res<Binding> {
    Ok(Binding {
        claim_key: key.into(),
        run_id: RunId::parse(id)?,
        identity: json!({"repo":"alpha"}),
        policy: json!({"max_retries":3}),
    })
}

#[tokio::test]
async fn upgrade_reopen_and_rollback_execution() -> TestResult {
    let (_dir, path, hub) = hub_store().await?;
    drop(hub);
    raw(&path)?.execute_batch("DROP TABLE execution_reservations;
    DROP TABLE execution_events; DROP TABLE execution_claims; DROP TABLE execution_schema;
    PRAGMA user_version=4;
    INSERT INTO repos(id,name,path,default_base_branch,created_at) VALUES('alpha','A','/a','main','t');
    INSERT INTO runs(id,repo_id,title,goal,rigour,state,base_branch,base_sha,run_branch,run_root_path,max_turns_per_worker,created_at,updated_at)
    VALUES('old','alpha','Existing','goal','standard','planning','main','aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa','branch','/run',10,'t','t');")?;
    let hub = HubStore::open(&path).await?;
    let failed = binding("key", "aborted")?;
    let result = hub
        .execution_write(move |w| {
            w.claim(&failed, &ExecutionState::default())?;
            w.append(&failed, &json!("lost"))?;
            w.claim(&failed, &ExecutionState::default())
        })
        .await;
    assert!(matches!(result, Err(StoreError::ConstraintViolation(_))));
    assert!(hub.execution_read(|r| r.by_key("key")).await?.is_none());
    let b = binding("key", "new")?;
    hub.execution_write(move |w| {
        w.claim(&b, &ExecutionState::default())?;
        w.update(&b, |s| {
            s.source_offsets.insert("runtime".into(), 7);
            s.projection = json!("running");
            Ok(())
        })?;
        w.append(&b, &json!("start"))?;
        w.append(&b, &json!("progress"))
    })
    .await?;
    drop(hub);
    for _ in 0..2 {
        let hub = HubStore::open(&path).await?;
        assert_eq!(
            hub.get_run(&RunId::parse("old")?)
                .await?
                .ok_or("old run")?
                .title,
            "Existing"
        );
        let b = binding("key", "new")?;
        let (s, page) = hub
            .execution_read(move |r| Ok((r.checked(&b)?, r.replay(&b, 1, 1)?)))
            .await?;
        assert_eq!(s.source_offsets.get("runtime"), Some(&7));
        assert_eq!(s.projection, "running");
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].seq, 2);
        assert_eq!(page[0].event, "progress");
    }
    Ok(())
}

#[tokio::test]
async fn unique_claim_isolated_decisions_and_fences() -> TestResult {
    let (_dir, path, hub) = hub_store().await?;
    let other = HubStore::open(path).await?;
    let a = binding("same", "first")?;
    let b = binding("same", "second")?;
    let (x, y) = tokio::join!(
        hub.execution_write(move |w| w.claim(&a, &ExecutionState::default())),
        other.execution_write(move |w| w.claim(&b, &ExecutionState::default()))
    );
    assert!(matches!(
        (x, y),
        (Ok(()), Err(StoreError::ConstraintViolation(_)))
            | (Err(StoreError::ConstraintViolation(_)), Ok(()))
    ));
    let first = hub
        .execution_read(|r| r.by_key("same"))
        .await?
        .ok_or("winner")?
        .binding;
    let second = binding("other", "third")?;
    let (a, b) = (first.clone(), second.clone());
    hub.execution_write(move |w| {
        w.claim(&b, &ExecutionState::default())?;
        for owner in [&a, &b] {
            w.update(owner, |s| {
                s.pending.insert("local".into(), json!(owner.run_id));
                Ok(())
            })?;
        }
        let old = w.reserve(&a, "slot", 0, 10)?;
        assert!(w.reserve(&b, "slot", 9, 15).is_err());
        let new = w.reserve(&b, "slot", 10, 20)?;
        assert!(new.fence > old.fence);
        assert!(w.release(&old).is_err());
        w.revalidate(&new, 11)?;
        w.release(&new)
    })
    .await?;
    for mut owner in [first, second] {
        hub.execution_read(move |r| {
            assert_eq!(
                r.checked(&owner)?.pending.get("local"),
                Some(&json!(owner.run_id))
            );
            owner.policy = json!({});
            assert!(matches!(
                r.checked(&owner),
                Err(StoreError::ConstraintViolation(_))
            ));
            Ok(())
        })
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn upgrade_distinguishes_both_preview_layouts_and_preserves_history() -> TestResult {
    let repairs = "ALTER TABLE run_meta DROP COLUMN spec_exceptions_json;
                   ALTER TABLE run_meta DROP COLUMN repair_attempts_json;
                   ALTER TABLE run_meta DROP COLUMN carried_findings_json;";
    let rigour = "ALTER TABLE run_meta DROP COLUMN minimum_rigour;
                  ALTER TABLE run_meta DROP COLUMN approval_ref;
                  ALTER TABLE run_meta DROP COLUMN formal_proof_json;";
    for (n, ddl) in [(17, repairs), (17, rigour), (18, repairs), (19, "")] {
        let (_dir, path, store) = run_store().await?;
        let mut snapshot = crate::common::populated_snapshot()?;
        if ddl == rigour {
            snapshot.minimum_rigour = None;
            snapshot.approval_ref = None;
            snapshot.formal_proof = None;
            snapshot.repair_attempts = vec![serde_json::from_value(json!({
                "round_id":"r1", "attempt":1, "fix_round":0, "finding_ids":[2],
                "file_paths":["a.rs"], "failure":"validation", "reason":"fence",
                "head":null,"recovery_ref":null
            }))?];
        } else {
            snapshot.minimum_rigour = Some(swarm_core::types::Rigour::Standard);
            snapshot.approval_ref = Some(String::from("apr-upgrade").try_into()?);
        }
        store.save_snapshot(&snapshot).await?;
        drop(store);
        let delivery = if n == 17 {
            "ALTER TABLE run_meta DROP COLUMN delivery_scope_json;"
        } else {
            ""
        };
        raw(&path)?.execute_batch(&format!("{ddl}{delivery}ALTER TABLE run_meta DROP COLUMN rigour_upgrade_pending;PRAGMA user_version={n};"))?;
        let migrated = RunStore::open(&path).await?;
        assert_eq!(migrated.load_snapshot().await?.as_ref(), Some(&snapshot));
        assert_eq!(user_version(&path)?, i64::try_from(RUN_SCHEMA_VERSION)?);
        drop(migrated);
        assert_eq!(
            RunStore::open(&path).await?.load_snapshot().await?,
            Some(snapshot)
        );
    }
    Ok(())
}

#[tokio::test]
async fn ambiguous_or_incomplete_layout_keeps_its_previous_version() -> TestResult {
    for (version, drop_column) in [(17, "minimum_rigour"), (18, "spec_exceptions_json")] {
        let (_dir, path, store) = run_store().await?;
        store
            .save_snapshot(&crate::common::populated_snapshot()?)
            .await?;
        drop(store);
        raw(&path)?.execute_batch(&format!(
            "ALTER TABLE run_meta DROP COLUMN {drop_column};PRAGMA user_version={version};"
        ))?;
        assert!(matches!(
            RunStore::open(&path).await,
            Err(StoreError::MigrationFailed(_))
        ));
        assert_eq!(user_version(&path)?, version);
        let exists: i64 = raw(&path)?.query_row(
            "SELECT count(*) FROM pragma_table_info('run_meta') WHERE name=?1",
            [drop_column],
            |r| r.get(0),
        )?;
        assert_eq!(exists, 0, "partial upgrade survived rollback");
    }
    Ok(())
}

#[tokio::test]
async fn run_db_upgrades_additively_from_v15_and_v16() -> TestResult {
    use swarm_core::scheduler::RunSnapshot;

    assert_eq!(RUN_SCHEMA_VERSION, 21);
    let baseline = crate::common::populated_snapshot()?;

    // Additive v16 -> v17 upgrade.
    let (_d16, path16, store16) = run_store().await?;
    store16.save_snapshot(&baseline).await?;
    drop(store16);
    raw(&path16)?.execute_batch(
        "ALTER TABLE run_meta DROP COLUMN minimum_rigour;
         ALTER TABLE run_meta DROP COLUMN approval_ref;
         ALTER TABLE run_meta DROP COLUMN formal_proof_json;
         ALTER TABLE run_meta DROP COLUMN delivery_scope_json;
         ALTER TABLE run_meta DROP COLUMN spec_exceptions_json;
         ALTER TABLE run_meta DROP COLUMN repair_attempts_json;
         ALTER TABLE run_meta DROP COLUMN carried_findings_json;
         ALTER TABLE run_meta DROP COLUMN rigour_upgrade_pending;
         DROP TABLE approved_design;
         PRAGMA user_version = 16;",
    )?;
    let upgraded16 = RunStore::open(&path16).await?;
    assert_eq!(user_version(&path16)?, 21);
    assert_eq!(upgraded16.load_snapshot().await?.as_ref(), Some(&baseline));

    let mut raw_ext = serde_json::to_value(&baseline)?;
    raw_ext["minimum_rigour"] = json!("formal");
    raw_ext["approval_ref"] = json!("apr-v16-upgrade");
    raw_ext["formal_proof"] = json!({
        "kind": "tla_pair",
        "tla_path": ".swarm/formal/RigourFloor.tla",
        "cfg_path": ".swarm/formal/RigourFloor.cfg"
    });
    let ext_snap: RunSnapshot = serde_json::from_value(raw_ext)?;
    upgraded16.save_snapshot(&ext_snap).await?;
    drop(upgraded16);
    assert_eq!(
        RunStore::open(&path16).await?.load_snapshot().await?,
        Some(ext_snap.clone())
    );

    // Additive v15 -> v17 upgrade preserves v15 data and adds both v16 and v17 columns.
    let (_d15, path15, store15) = run_store().await?;
    store15.save_snapshot(&baseline).await?;
    drop(store15);
    raw(&path15)?.execute_batch(
        "ALTER TABLE run_meta DROP COLUMN unresolved_defects_json;
         ALTER TABLE council_rounds DROP COLUMN scope_disposition;
         ALTER TABLE run_meta DROP COLUMN minimum_rigour;
         ALTER TABLE run_meta DROP COLUMN approval_ref;
         ALTER TABLE run_meta DROP COLUMN formal_proof_json;
         ALTER TABLE run_meta DROP COLUMN delivery_scope_json;
         ALTER TABLE run_meta DROP COLUMN spec_exceptions_json;
         ALTER TABLE run_meta DROP COLUMN repair_attempts_json;
         ALTER TABLE run_meta DROP COLUMN carried_findings_json;
         ALTER TABLE run_meta DROP COLUMN rigour_upgrade_pending;
         DROP TABLE approved_design;
         PRAGMA user_version = 15;",
    )?;
    let upgraded15 = RunStore::open(&path15).await?;
    assert_eq!(user_version(&path15)?, 21);
    assert_eq!(upgraded15.load_snapshot().await?.as_ref(), Some(&baseline));
    upgraded15.save_snapshot(&ext_snap).await?;
    drop(upgraded15);
    assert_eq!(
        RunStore::open(&path15).await?.load_snapshot().await?,
        Some(ext_snap)
    );

    // Pre-v15 run databases remain rejected.
    let (_d14, path14) = temp_db("v14-run.db")?;
    std::fs::create_dir_all(path14.parent().ok_or("no parent")?)?;
    raw(&path14)?.pragma_update(None, "user_version", 14)?;
    let err = RunStore::open(&path14)
        .await
        .err()
        .ok_or("expected v14 rejection")?;
    assert!(matches!(err, StoreError::MigrationFailed(_)), "{err:?}");
    assert_eq!(user_version(&path14)?, 14);
    Ok(())
}
