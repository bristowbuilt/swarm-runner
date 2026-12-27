//! Lossless `RunSnapshot` round-trips and member-row preservation.

use swarm_core::ids::RunId;
use swarm_core::types::{MemberRecord, MemberState, RoleId, SandboxMode, VerifierLens};
use swarm_store::{MemberSessionRow, RUN_SCHEMA_VERSION, RunStore, StoreError};

use crate::common::{TestResult, council, member, populated_snapshot, run_store, tid};

fn member_row(
    name: &str,
    ticket: Option<&str>,
    token: &str,
) -> crate::common::Res<MemberSessionRow> {
    Ok(MemberSessionRow {
        record: MemberRecord {
            name: member(name)?,
            role: RoleId::Verifier,
            lens: Some(VerifierLens::TraceAudit),
            blinded: true,
            ticket_id: ticket.map(tid).transpose()?,
            provider: "anthropic".to_owned(),
            model: "claude-opus-5-5".to_owned(),
            worktree_path: Some("/tmp/wt".to_owned()),
            state: MemberState::Working,
            session_id: Some(format!("session-{name}")),
            turns_used: 4,
            current_turn_started_at: None,
            last_activity_at: None,
        },
        auth_token: token.to_owned(),
        session_cost_usd: 1.25,
    })
}

#[tokio::test]
async fn empty_run_db_has_no_snapshot() -> TestResult {
    let (_dir, _path, store) = run_store().await?;
    assert_eq!(store.load_snapshot().await?, None);
    Ok(())
}

#[tokio::test]
async fn populated_snapshot_round_trips_exactly() -> TestResult {
    let (_dir, path, store) = run_store().await?;
    let snap = populated_snapshot()?;
    store.save_snapshot(&snap).await?;
    assert_eq!(store.load_snapshot().await?.as_ref(), Some(&snap));

    // Survives closing and reopening the file.
    drop(store);
    let reopened = RunStore::open(&path).await?;
    assert_eq!(reopened.load_snapshot().await?, Some(snap));
    Ok(())
}

#[tokio::test]
async fn resave_replaces_state_and_keeps_council_history() -> TestResult {
    let (_dir, _path, store) = run_store().await?;
    let mut snap = populated_snapshot()?;
    store.save_snapshot(&snap).await?;

    // Drop a ticket (and everything hanging off it), reorder, and move to a new round.
    snap.tickets.retain(|t| t.id.as_str() != "beta");
    snap.tickets.reverse();
    snap.specs.truncate(1);
    let appended = snap.proofs[0].clone();
    snap.proofs.push(appended);
    snap.decisions.pop();
    snap.council = Some(council("council-2", 2)?);
    snap.cli_override_reason = None;
    snap.verify_sandbox_override = Some(SandboxMode::Off);
    snap.paused_from = None;
    snap.pause_reason = None;
    store.save_snapshot(&snap).await?;
    assert_eq!(store.load_snapshot().await?.as_ref(), Some(&snap));

    let rounds = store.list_council_rounds().await?;
    let ids: Vec<&str> = rounds.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, ["council-1", "council-2"]);
    assert_eq!(rounds[0], council("council-1", 1)?);

    // Clearing the active council, verify_sandbox_override, models_override, spec_brief, and
    // prior council scope keeps history and loads `None` / empty.
    snap.council = None;
    snap.verify_sandbox_override = None;
    snap.models_override = None;
    snap.spec_brief = None;
    snap.prev_council_head = None;
    snap.prev_council_findings.clear();
    store.save_snapshot(&snap).await?;
    assert_eq!(store.load_snapshot().await?, Some(snap));
    assert_eq!(store.list_council_rounds().await?.len(), 2);
    Ok(())
}

#[tokio::test]
async fn schema_v16_persists_spec_brief_models_override_ticket_and_scoped_council_fields()
-> TestResult {
    assert_eq!(RUN_SCHEMA_VERSION, 21);
    let (_dir, path, store) = run_store().await?;
    let snap = populated_snapshot()?;
    assert!(snap.models_override.is_some());
    assert!(snap.spec_brief.is_some());
    assert!(snap.prev_council_head.is_some());
    assert_eq!(snap.prev_council_findings.len(), 1);
    assert!(
        snap.council
            .as_ref()
            .and_then(|c| c.scope_base_sha.as_ref())
            .is_some()
    );
    store.save_snapshot(&snap).await?;

    let conn = crate::common::raw(&path)?;
    let meta_cols: Vec<String> = conn
        .prepare("PRAGMA table_info(run_meta)")?
        .query_map([], |r| r.get(1))?
        .collect::<Result<_, _>>()?;
    assert!(meta_cols.iter().any(|c| c == "models_override_json"));
    assert!(meta_cols.iter().any(|c| c == "spec_brief_json"));
    assert!(meta_cols.iter().any(|c| c == "prev_council_head"));
    assert!(meta_cols.iter().any(|c| c == "prev_council_findings_json"));

    let round_cols: Vec<String> = conn
        .prepare("PRAGMA table_info(council_rounds)")?
        .query_map([], |r| r.get(1))?
        .collect::<Result<_, _>>()?;
    assert!(round_cols.iter().any(|c| c == "scope_base_sha"));

    let ticket_cols: Vec<String> = conn
        .prepare("PRAGMA table_info(tickets)")?
        .query_map([], |r| r.get(1))?
        .collect::<Result<_, _>>()?;
    for col in [
        "covers_requirements_json",
        "must_haves_json",
        "reference_files_json",
        "wiring_json",
        "handoff_summary",
    ] {
        assert!(ticket_cols.iter().any(|c| c == col), "missing {col}");
    }

    let loaded = store.load_snapshot().await?.ok_or("missing snapshot")?;
    assert_eq!(loaded.models_override, snap.models_override);
    assert_eq!(loaded.spec_brief, snap.spec_brief);
    assert_eq!(loaded.tickets, snap.tickets);
    assert_eq!(loaded.prev_council_head, snap.prev_council_head);
    assert_eq!(loaded.prev_council_findings, snap.prev_council_findings);
    assert_eq!(
        loaded
            .council
            .as_ref()
            .and_then(|c| c.scope_base_sha.as_ref()),
        snap.council
            .as_ref()
            .and_then(|c| c.scope_base_sha.as_ref())
    );
    Ok(())
}

#[tokio::test]
async fn resave_never_wipes_member_sessions_or_tokens() -> TestResult {
    let (_dir, _path, store) = run_store().await?;
    let mut snap = populated_snapshot()?;
    store.save_snapshot(&snap).await?;
    let on_alpha = member_row("auditor", Some("alpha"), "tok-auditor")?;
    let on_beta = member_row("builder-9", Some("beta"), "tok-builder")?;
    store.upsert_member(&on_alpha).await?;
    store.upsert_member(&on_beta).await?;

    snap.unreviewed_commits = 9;
    store.save_snapshot(&snap).await?;
    assert_eq!(
        store.list_members().await?,
        vec![on_alpha.clone(), on_beta.clone()]
    );

    // Removing `beta` only unlinks its member; session and token survive.
    snap.tickets.retain(|t| t.id.as_str() != "beta");
    store.save_snapshot(&snap).await?;
    let mut expected_beta = on_beta;
    expected_beta.record.ticket_id = None;
    assert_eq!(store.list_members().await?, vec![on_alpha, expected_beta]);
    Ok(())
}

#[tokio::test]
async fn refuses_snapshot_of_a_different_run() -> TestResult {
    let (_dir, _path, store) = run_store().await?;
    let mut snap = populated_snapshot()?;
    store.save_snapshot(&snap).await?;
    snap.run_id = RunId::parse("other-run")?;
    let err = store
        .save_snapshot(&snap)
        .await
        .err()
        .ok_or("expected error")?;
    assert!(matches!(err, StoreError::ConstraintViolation(_)), "{err:?}");
    Ok(())
}

#[tokio::test]
async fn refuses_non_finite_cost_instead_of_storing_null() -> TestResult {
    let (_dir, _path, store) = run_store().await?;
    let mut snap = populated_snapshot()?;
    snap.usage.cost_usd = Some(f64::NAN);
    let err = store
        .save_snapshot(&snap)
        .await
        .err()
        .ok_or("expected error")?;
    assert!(matches!(err, StoreError::ConstraintViolation(_)), "{err:?}");
    assert_eq!(
        store.load_snapshot().await?,
        None,
        "failed save must roll back"
    );
    Ok(())
}

#[tokio::test]
async fn spec_for_unknown_ticket_is_a_constraint_violation() -> TestResult {
    let (_dir, _path, store) = run_store().await?;
    let mut snap = populated_snapshot()?;
    snap.specs[0].ticket_id = tid("ghost")?;
    let err = store
        .save_snapshot(&snap)
        .await
        .err()
        .ok_or("expected error")?;
    assert!(matches!(err, StoreError::ConstraintViolation(_)), "{err:?}");
    Ok(())
}

#[tokio::test]
async fn proofs_are_appended_not_rewritten() -> TestResult {
    let (_dir, path, store) = run_store().await?;
    let mut snap = populated_snapshot()?;
    store.save_snapshot(&snap).await?;
    let rows = |conn: &rusqlite::Connection| -> crate::common::Res<Vec<(i64, String)>> {
        let mut stmt = conn.prepare("SELECT id, summary FROM proofs ORDER BY id")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    };
    let before = rows(&crate::common::raw(&path)?)?;

    let mut added = snap.proofs[0].clone();
    added.summary = "appended".to_owned();
    snap.proofs.push(added);
    store.save_snapshot(&snap).await?;
    let after = rows(&crate::common::raw(&path)?)?;
    assert_eq!(
        after[..before.len()],
        before[..],
        "stored rows keep id and content"
    );
    assert_eq!(after.len(), before.len() + 1);
    assert_eq!(store.load_snapshot().await?, Some(snap.clone()));

    snap.proofs.pop();
    let err = store
        .save_snapshot(&snap)
        .await
        .err()
        .ok_or("expected error")?;
    assert!(matches!(err, StoreError::ConstraintViolation(_)), "{err:?}");
    Ok(())
}

#[tokio::test]
async fn proof_output_stays_in_run_db_and_tickets_with_proofs_are_never_dropped() -> TestResult {
    let (_dir, _path, store) = run_store().await?;
    let mut snap = populated_snapshot()?;
    let ticket = snap
        .proofs
        .iter()
        .find_map(|p| p.ticket_id.clone())
        .ok_or("no ticket proof")?;
    let mut passed = snap.proofs[0].clone();
    (passed.passed, passed.status) = (true, swarm_core::ports::CheckStatus::Passed);
    passed.output = Some("x".repeat(20_000));
    snap.proofs.push(passed);
    store.save_snapshot(&snap).await?;

    let loaded = store.load_snapshot().await?.ok_or("missing snapshot")?;
    assert_eq!(loaded.proofs.last().and_then(|p| p.output.clone()), None);
    let id = i64::try_from(snap.proofs.len())?;
    let full = store.get_proof(id).await?.ok_or("missing proof")?;
    assert_eq!(full.output.map(|o| o.len()), Some(20_000));
    let listed = store.list_proofs(false).await?;
    assert_eq!(listed.len(), snap.proofs.len());
    assert!(listed.iter().all(|(_, p)| p.output.is_none()));

    snap.tickets.retain(|t| t.id != ticket);
    snap.specs.retain(|s| s.ticket_id != ticket);
    let err = store
        .save_snapshot(&snap)
        .await
        .err()
        .ok_or("expected refusal")?;
    assert!(matches!(err, StoreError::ConstraintViolation(_)), "{err:?}");
    assert_eq!(store.list_proofs(false).await?.len(), snap.proofs.len());
    Ok(())
}

#[tokio::test]
async fn duplicate_and_historical_false_positive_round_trip() -> TestResult {
    use swarm_core::council::AuditVerdict;
    let (_dir, path, store) = run_store().await?;
    let mut snap = populated_snapshot()?;
    let mut round = council("council-1", 1)?;
    let mut duplicate = round.findings[2].clone();
    assert_eq!(duplicate.audit_verdict, Some(AuditVerdict::FalsePositive));
    duplicate.id = 4;
    duplicate.audit_verdict = Some(AuditVerdict::Duplicate);
    duplicate.audit_note = Some("duplicate of finding #3".into());
    round.findings[2]
        .audit_note
        .clone_from(&duplicate.audit_note);
    round.findings.push(duplicate);
    snap.council = Some(round.clone());
    store.save_snapshot(&snap).await?;
    drop(store);
    let db = rusqlite::Connection::open(&path)?;
    let mut stmt = db.prepare("SELECT audit_verdict FROM council_findings WHERE audit_note = 'duplicate of finding #3' ORDER BY row_id")?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(rows, ["false_positive", "duplicate"]);
    assert_eq!(RUN_SCHEMA_VERSION, 21);
    let reopened = RunStore::open(&path).await?;
    assert_eq!(reopened.load_snapshot().await?, Some(snap));
    assert_eq!(reopened.list_council_rounds().await?, [round]);
    Ok(())
}

#[tokio::test]
async fn scope_and_defect_lineage_survive_reopen() -> TestResult {
    use swarm_core::council::{CouncilScopeDisposition, FindingSeverity, UnresolvedDefectRef};
    let (_dir, path, store) = run_store().await?;
    let mut snap = populated_snapshot()?;
    let historical = snap.council.clone().ok_or("round")?;
    let historical_run = RunId::parse("prior-run")?;
    store.save_snapshot(&snap).await?;
    drop(store);
    crate::common::raw(&path)?.execute_batch(
        "ALTER TABLE run_meta DROP COLUMN unresolved_defects_json;
         ALTER TABLE run_meta DROP COLUMN spec_exceptions_json;
         ALTER TABLE run_meta DROP COLUMN repair_attempts_json;
         ALTER TABLE run_meta DROP COLUMN carried_findings_json;
         ALTER TABLE council_rounds DROP COLUMN scope_disposition;
         ALTER TABLE run_meta DROP COLUMN minimum_rigour;
         ALTER TABLE run_meta DROP COLUMN approval_ref;
         ALTER TABLE run_meta DROP COLUMN formal_proof_json;
         ALTER TABLE run_meta DROP COLUMN delivery_scope_json;
         ALTER TABLE run_meta DROP COLUMN rigour_upgrade_pending;
         DROP TABLE approved_design;
         PRAGMA user_version=15;",
    )?;
    let store = RunStore::open(&path).await?;
    assert_eq!(store.load_snapshot().await?.as_ref(), Some(&snap));
    assert_eq!(
        store.list_council_rounds().await?,
        std::slice::from_ref(&historical)
    );
    let mut active = council("council-2", 2)?;
    active.scope_disposition = Some(CouncilScopeDisposition::Scoped);
    snap.council = Some(active.clone());
    snap.unresolved_defects = (1..=21)
        .map(|finding_id| UnresolvedDefectRef {
            origin_run_id: historical_run.clone(),
            round_id: "council-4".into(),
            finding_id,
            severity: FindingSeverity::P1,
            file_path: "src/a.rs".into(),
            summary: "β".repeat(501),
            code_tree_oid: (finding_id > 1).then(|| historical.code_tree_oid.clone()),
        })
        .collect();
    store.save_snapshot(&snap).await?;
    drop(store);
    let scopes = crate::common::raw(&path)?
        .prepare("SELECT scope_disposition FROM council_rounds ORDER BY ord")?
        .query_map([], |row| row.get::<_, Option<String>>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(scopes, [None, Some("scoped".to_owned())]);
    let reopened = RunStore::open(&path).await?;
    assert_eq!(reopened.load_snapshot().await?, Some(snap));
    assert_eq!(reopened.list_council_rounds().await?, [historical, active]);
    Ok(())
}

#[tokio::test]
async fn schema_v17_persists_rigour_approval_and_formal_proof_across_reopen() -> TestResult {
    use serde_json::json;
    use swarm_core::scheduler::RunSnapshot;

    assert_eq!(RUN_SCHEMA_VERSION, 21);
    let (_dir, path, store) = run_store().await?;
    let conn = crate::common::raw(&path)?;
    let meta_cols: Vec<String> = conn
        .prepare("PRAGMA table_info(run_meta)")?
        .query_map([], |r| r.get(1))?
        .collect::<Result<_, _>>()?;
    for col in ["minimum_rigour", "approval_ref", "formal_proof_json"] {
        assert!(meta_cols.iter().any(|c| c == col), "missing column {col}");
    }
    drop(conn);

    let tla_proof = json!({
        "kind": "tla_pair",
        "tla_path": ".swarm/formal/RigourFloor.tla",
        "cfg_path": ".swarm/formal/RigourFloor.cfg"
    });
    let mut raw_snap = serde_json::to_value(populated_snapshot()?)?;
    raw_snap["minimum_rigour"] = json!("formal");
    raw_snap["approval_ref"] = json!("apr-2026-01");
    raw_snap["formal_proof"] = tla_proof.clone();
    let snap: RunSnapshot = serde_json::from_value(raw_snap)?;

    let encoded = serde_json::to_value(&snap)?;
    assert_eq!(encoded["minimum_rigour"], json!("formal"));
    assert_eq!(encoded["approval_ref"], json!("apr-2026-01"));
    assert_eq!(encoded["formal_proof"], tla_proof);

    store.save_snapshot(&snap).await?;
    drop(store);

    let reopened = RunStore::open(&path).await?;
    let loaded = reopened
        .load_snapshot()
        .await?
        .ok_or("missing reopened snapshot")?;
    assert_eq!(loaded, snap);
    let loaded_json = serde_json::to_value(&loaded)?;
    assert_eq!(loaded_json["minimum_rigour"], json!("formal"));
    assert_eq!(loaded_json["approval_ref"], json!("apr-2026-01"));
    assert_eq!(loaded_json["formal_proof"], tla_proof);

    // BaseScript formal proof also survives close and reopen.
    let script_proof = json!({
        "kind": "base_script",
        "script_path": ".swarm/formal/check"
    });
    let mut raw_script = serde_json::to_value(&loaded)?;
    raw_script["formal_proof"] = script_proof.clone();
    let script_snap: RunSnapshot = serde_json::from_value(raw_script)?;
    reopened.save_snapshot(&script_snap).await?;
    drop(reopened);

    let reopened2 = RunStore::open(&path).await?;
    let loaded2 = reopened2
        .load_snapshot()
        .await?
        .ok_or("missing base_script snapshot")?;
    assert_eq!(
        serde_json::to_value(&loaded2)?["formal_proof"],
        script_proof
    );

    // Clearing optional v17 fields stores NULL and omits them from JSON.
    let mut cleared_json = serde_json::to_value(&loaded2)?;
    if let Some(obj) = cleared_json.as_object_mut() {
        obj.remove("minimum_rigour");
        obj.remove("approval_ref");
        obj.remove("formal_proof");
    }
    let cleared: RunSnapshot = serde_json::from_value(cleared_json)?;
    reopened2.save_snapshot(&cleared).await?;
    drop(reopened2);

    let conn = crate::common::raw(&path)?;
    let (min_col, apr_col, proof_col): (Option<String>, Option<String>, Option<String>) = conn
        .query_row(
            "SELECT minimum_rigour, approval_ref, formal_proof_json FROM run_meta WHERE singleton_id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
    assert_eq!((min_col, apr_col, proof_col), (None, None, None));

    // Corrupt persisted v17 columns fail closed as CorruptRow on load.
    conn.execute(
        "UPDATE run_meta SET formal_proof_json = ?1 WHERE singleton_id = 1",
        [r#"{"kind":"base_script","script_path":"scripts/evil"}"#],
    )?;
    drop(conn);
    let reopened3 = RunStore::open(&path).await?;
    let err = reopened3
        .load_snapshot()
        .await
        .err()
        .ok_or("expected CorruptRow on invalid formal_proof_json")?;
    assert!(matches!(err, StoreError::CorruptRow { .. }), "{err:?}");
    Ok(())
}

#[tokio::test]
async fn terminal_snapshot_preserves_predecessor_rigour_contract_across_reopen() -> TestResult {
    use serde_json::json;
    use swarm_core::scheduler::{RunSnapshot, RunState};
    use swarm_core::types::Rigour;

    let (_dir, formal_path, formal_store) = run_store().await?;
    let mut formal_snap = populated_snapshot()?;
    formal_snap.rigour = Rigour::Formal;
    formal_snap.state = RunState::Completed;
    formal_snap.paused_from = None;
    formal_snap.pause_reason = None;
    let tla_proof = json!({
        "kind": "tla_pair",
        "tla_path": ".swarm/formal/RigourFloor.tla",
        "cfg_path": ".swarm/formal/RigourFloor.cfg"
    });
    let mut raw_formal = serde_json::to_value(&formal_snap)?;
    raw_formal["minimum_rigour"] = json!("formal");
    raw_formal["approval_ref"] = json!("apr-2026-01");
    raw_formal["formal_proof"] = tla_proof.clone();
    let formal_snap: RunSnapshot = serde_json::from_value(raw_formal)?;
    formal_store.save_snapshot(&formal_snap).await?;
    drop(formal_store);

    let reopened_formal = RunStore::open(&formal_path)
        .await?
        .load_snapshot()
        .await?
        .ok_or("missing formal predecessor snapshot")?;
    assert_eq!(reopened_formal.state, RunState::Completed);
    assert_eq!(reopened_formal.rigour, Rigour::Formal);
    let reopened_formal_json = serde_json::to_value(&reopened_formal)?;
    assert_eq!(reopened_formal_json["minimum_rigour"], json!("formal"));
    assert_eq!(reopened_formal_json["approval_ref"], json!("apr-2026-01"));
    assert_eq!(reopened_formal_json["formal_proof"], tla_proof);

    // Legacy Standard terminal snapshot preserves Standard rigour without optional metadata.
    let (_dir2, std_path, std_store) = run_store().await?;
    let mut std_snap = populated_snapshot()?;
    std_snap.rigour = Rigour::Standard;
    std_snap.state = RunState::Completed;
    std_snap.paused_from = None;
    std_snap.pause_reason = None;
    std_store.save_snapshot(&std_snap).await?;
    drop(std_store);

    let reopened_std = RunStore::open(&std_path)
        .await?
        .load_snapshot()
        .await?
        .ok_or("missing standard predecessor snapshot")?;
    assert_eq!(reopened_std.state, RunState::Completed);
    assert_eq!(reopened_std.rigour, Rigour::Standard);
    let reopened_std_json = serde_json::to_value(&reopened_std)?;
    assert!(reopened_std_json.get("minimum_rigour").is_none());
    assert!(reopened_std_json.get("approval_ref").is_none());
    assert!(reopened_std_json.get("formal_proof").is_none());
    Ok(())
}

#[tokio::test]
async fn approvals_and_rejected_repairs_survive_a_v16_upgrade_and_reopen() -> TestResult {
    use swarm_core::council::{RepairAttempt, RepairFailure};
    use swarm_core::spec::SpecException;
    let (_dir, path, store) = run_store().await?;
    let mut snap = populated_snapshot()?;
    store.save_snapshot(&snap).await?;
    drop(store);
    crate::common::raw(&path)?.execute_batch(
        "ALTER TABLE run_meta DROP COLUMN spec_exceptions_json;
         ALTER TABLE run_meta DROP COLUMN repair_attempts_json;
         ALTER TABLE run_meta DROP COLUMN carried_findings_json;
         ALTER TABLE run_meta DROP COLUMN minimum_rigour;
         ALTER TABLE run_meta DROP COLUMN approval_ref;
         ALTER TABLE run_meta DROP COLUMN formal_proof_json;
         ALTER TABLE run_meta DROP COLUMN delivery_scope_json;
         ALTER TABLE run_meta DROP COLUMN rigour_upgrade_pending;
         DROP TABLE approved_design;
         PRAGMA user_version=16;",
    )?;
    let store = RunStore::open(&path).await?;
    assert_eq!(store.load_snapshot().await?.as_ref(), Some(&snap));

    let round = snap.council.clone().ok_or("round")?;
    let card_id = snap.decisions.first().ok_or("card")?.id.clone();
    let spec_id = snap.specs.first().ok_or("spec")?.id.clone();
    snap.spec_exceptions = [Some("a".repeat(40)), None]
        .map(|approved_oid| SpecException {
            run_id: snap.run_id.clone(),
            card_id: card_id.clone(),
            spec_id: spec_id.clone(),
            path: "tests/a.sh".into(),
            head_sha: round.head_sha.clone(),
            code_tree_oid: round.code_tree_oid.clone(),
            approved_oid,
        })
        .into();
    snap.repair_attempts = vec![RepairAttempt {
        predecessor: None,
        round_id: round.id.clone(),
        attempt: 1,
        fix_round: 0,
        finding_ids: vec![1],
        file_paths: vec!["src/a.rs".into()],
        failure: RepairFailure::RepeatedDeterministic,
        reason: "the fix changed nothing".into(),
        head: Some(round.head_sha.clone()),
        recovery_ref: Some("refs/swarm/rejected/r/council-1/a".into()),
    }];
    snap.carried_findings.clone_from(&round.findings);
    store.save_snapshot(&snap).await?;
    drop(store);
    let reopened = RunStore::open(&path).await?;
    assert_eq!(reopened.load_snapshot().await?, Some(snap));
    Ok(())
}
