//! Opening an old snapshot may fill an absent commitment once, never manufacture an approval.
use super::{Actor, Mode, Res, Rig, Rigour, RunId, RunState, json};
use crate::common::spec;

async fn paused() -> Res<(Rig, RunId)> {
    let rig = Rig::open("standard", Mode::Block).await?;
    let request = spec(
        &rig.repo_entry.id,
        "legacy",
        "tickets: pin",
        Rigour::Standard,
        None,
    );
    let id = rig.engine.launch_run(request, Actor::Owner).await?;
    rig.driver.wait_started(1).await?;
    rig.engine.pause_run(&id, Actor::Agent).await?;
    assert_eq!(rig.snap(&id).await?.state, RunState::Paused);
    rig.engine.shutdown().await;
    Ok((rig, id))
}

fn downgrade(rig: &Rig, id: &RunId, version: u8) -> Res<()> {
    let db = rusqlite::Connection::open(rig.run_db(id))?;
    for column in [
        "minimum_rigour",
        "approval_ref",
        "formal_proof_json",
        "delivery_scope_json",
        "spec_exceptions_json",
        "repair_attempts_json",
        "carried_findings_json",
        "rigour_upgrade_pending",
    ] {
        db.execute_batch(&format!("ALTER TABLE run_meta DROP COLUMN {column};"))?;
    }
    if version == 15 {
        db.execute_batch(
            "ALTER TABLE run_meta DROP COLUMN unresolved_defects_json;
                          ALTER TABLE council_rounds DROP COLUMN scope_disposition;",
        )?;
    }
    db.pragma_update(None, "user_version", version)?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn legacy_ordinary_restart_rebinds_without_waking_the_owner_pause() -> Res<()> {
    for version in [15, 16] {
        let (mut rig, id) = paused().await?;
        downgrade(&rig, &id, version)?;
        // A tighter floor still denies recovery. This must not consume the migration.
        rig.write_inv(&Rig::policy(Some("formal"), false)?, &json!({}), 1)?;
        rig.restart(Mode::Block).await?;
        assert!(rig.resume(&id).await.is_err());
        assert_eq!(rig.driver.count(), 0);
        std::fs::remove_file(rig.inv_path())?;
        rig.restart(Mode::Block).await?;
        let restored = rig.snap(&id).await?;
        assert_eq!(restored.state, RunState::Paused);
        assert_eq!(rig.driver.count(), 0);
        assert_eq!(restored.minimum_rigour, Some(Rigour::Standard));
        assert_eq!(restored.approval_ref, None);
        rig.restart(Mode::Block).await?;
        rig.resume(&id).await?;
        rig.driver.wait_started(1).await?;
        rig.engine.shutdown().await;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_modern_missing_commitment_is_not_a_legacy_ordinary_run() -> Res<()> {
    let (mut rig, id) = paused().await?;
    rusqlite::Connection::open(rig.run_db(&id))?
        .execute_batch("UPDATE run_meta SET minimum_rigour = NULL;")?;
    rig.restart(Mode::Block).await?;
    assert!(rig.resume(&id).await.is_err());
    assert_eq!(rig.driver.count(), 0);
    rig.engine.shutdown().await;
    Ok(())
}
