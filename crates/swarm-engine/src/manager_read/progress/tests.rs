use super::*;
use crate::{EngineOptions, execution::Limit};
use serde_json::json;
use std::{collections::BTreeSet, sync::Arc};
use swarm_core::{
    council::{CouncilRound, CouncilStatus},
    gates::{DecisionCard, ProofKind, ProofRecord},
    ids::{CommitSha, DecisionCardId, MemberName, TreeOid},
    ports::CheckStatus,
    scheduler::RunState,
    types::{ModelFamily, Rigour},
};
use swarm_store::execution::Binding;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

async fn open(path: &Path) -> Result<EngineManager> {
    let mut opts = EngineOptions::new(path);
    opts.resume_runs = false;
    Ok(EngineManager::open(
        opts,
        Arc::new(swarm_drivers::MockDriverExecutor::default()),
        swarm_checks::ProjectCheckRegistry::new(),
    )
    .await?)
}

async fn setup(
    path: &Path,
) -> Result<(
    EngineManager,
    ExecutionSnapshotRequest,
    RunStore,
    RunSnapshot,
)> {
    setup_policy(path, json!({})).await
}

async fn setup_policy(
    path: &Path,
    policy: serde_json::Value,
) -> Result<(
    EngineManager,
    ExecutionSnapshotRequest,
    RunStore,
    RunSnapshot,
)> {
    let m = open(path).await?;
    let context: C = serde_json::from_value(json!({
        "workspace_id":"ws","repo_id":"alpha","issue_uuid":"71a29442-b59a-4508-99cf-0865702f6301",
        "brief_revision":"rev","base_sha":"a".repeat(40),"attempt":1,"correlation_id":"corr","policy_version":"v1"
    }))?;
    let run_id = RunId::parse("run-1")?;
    let b = Binding {
        claim_key: "key".into(),
        identity: to_value(&context)?,
        policy,
        run_id: run_id.clone(),
    };
    m.hub()
        .execution_write(move |w| {
            w.claim(&b, &swarm_store::execution::ExecutionState::default())?;
            w.reserve(&b, "build", 0, i64::MAX)?;
            w.reserve(&b, "expired", 0, 1)?;
            Ok(())
        })
        .await?;
    let store = RunStore::open(m.shared.run_db_dir(&run_id).join("run.db")).await?;
    let mut s = RunSnapshot::new(
        context.repo_id.clone(),
        run_id.clone(),
        Rigour::Standard,
        CommitSha::parse(&"b".repeat(40))?,
        TreeOid::parse(&"c".repeat(40))?,
        vec![ModelFamily::Claude],
        vec![],
        swarm_core::types::BudgetConfig::default(),
    )?;
    s.state = RunState::Running;
    store.save_snapshot(&s).await?;
    store
        .append_event(
            &DomainEvent::RunStateChanged {
                run_id: run_id.clone(),
                state: s.state,
            },
            "now",
        )
        .await?;
    Ok((m, ExecutionSnapshotRequest { context, run_id }, store, s))
}

fn page(r: &ExecutionSnapshotRequest) -> Result<ExecutionEventsRequest> {
    Ok(ExecutionEventsRequest {
        context: r.context.clone(),
        run_id: r.run_id.clone(),
        after_cursor: Cursor::try_from(0)?,
        limit: Limit::try_from(100)?,
    })
}

fn proof(s: &RunSnapshot) -> Result<ProofRecord> {
    Ok(ProofRecord {
        ticket_id: None,
        kind: ProofKind::FullCheck,
        commit_sha: s.run_root_head.clone().ok_or("head")?,
        code_tree_oid: s.code_tree_oid.clone().ok_or("tree")?,
        actor: MemberName::parse("hub")?,
        passed: true,
        status: CheckStatus::Passed,
        summary: "SECRET".into(),
        output: Some("SECRET".into()),
        duration_ms: 1,
        env_keys: vec![],
        inherited_from_baseline: false,
        created_at_utc: "now".into(),
    })
}

#[tokio::test]
async fn pending_resolution_and_verification() -> Result {
    let dir = tempfile::tempdir()?;
    let (m, r, store, mut s) = setup(dir.path()).await?;
    let id = DecisionCardId::parse("d-1")?;
    let kind = DecisionKind::EnvironmentFault;
    s.decisions.push(DecisionCard {
        id: id.clone(),
        run_id: r.run_id.clone(),
        kind,
        gate_id: None,
        code_tree_oid: s.code_tree_oid.clone(),
        title: "SECRET".into(),
        body: "SECRET".into(),
        options: vec![DecisionChoice::OPTION_RERUN.into()],
        status: DecisionStatus::Pending,
        resolution_choice: None,
        resolution_note: None,
        reruns: vec![],
    });
    store.save_snapshot(&s).await?;
    store
        .append_event(
            &DomainEvent::DecisionOpened {
                run_id: r.run_id.clone(),
                card_id: id.clone(),
                kind,
                title: "SECRET".into(),
                excerpt: "SECRET".into(),
            },
            "now",
        )
        .await?;
    publish(m.hub(), &store, &r.run_id).await?;
    let snap = m.execution_snapshot_v1(&r).await?;
    assert_eq!(snap.leases, ["build"]);
    assert_eq!(
        snap.decisions,
        vec![Pending {
            decision_id: id.clone(),
            action: Action::Retry,
            revision: s.run_root_head.clone().ok_or("head")?,
            private_only: None,
            blocker_reason: Some("environment_fault".into()),
        }]
    );
    assert!(snap.receipt.is_none());
    s.decisions[0].status = DecisionStatus::Approved;
    s.proofs.push(proof(&s)?);
    store.save_snapshot(&s).await?;
    store
        .append_event(
            &DomainEvent::DecisionResolved {
                run_id: r.run_id.clone(),
                card_id: id,
                status: DecisionStatus::Approved,
            },
            "now",
        )
        .await?;
    let snap = m.execution_snapshot_v1(&r).await?;
    assert_eq!(snap.decisions, Vec::<Pending>::new());
    assert_eq!(
        snap.receipt.as_ref().ok_or("proof")?.checks[0].status,
        "passed"
    );
    let rec = lookup(m.hub(), &r.run_id).await?.ok_or("binding")?;
    assert_eq!(rec.state.projection, to_value(&snap)?);
    let events = m.execution_events_v1(&page(&r)?).await?;
    assert_eq!(events.next_cursor, snap.cursor);
    assert_eq!(
        events
            .events
            .iter()
            .map(|e| e.kind.as_str())
            .collect::<Vec<_>>(),
        [
            "progress",
            "decision_opened",
            "decision_resolved",
            "verification"
        ]
    );
    assert!(!serde_json::to_string(&(snap, events))?.contains("SECRET"));
    let mut wrong = r.clone();
    wrong.context.attempt = 2.try_into()?;
    assert!(m.execution_snapshot_v1(&wrong).await.is_err());
    wrong.run_id = RunId::parse("other")?;
    assert!(m.execution_events_v1(&page(&wrong)?).await.is_err());
    Ok(())
}

#[tokio::test]
async fn interrupted_checkpoint_and_gap() -> Result {
    let dir = tempfile::tempdir()?;
    let (m, r, store, _) = setup(dir.path()).await?;
    let event = DomainEvent::StepRerunRequested {
        run_id: r.run_id.clone(),
        step_id: "SECRET".into(),
        actor: "SECRET".into(),
    };
    store.append_event(&event, "now").await?;
    let rec = lookup(m.hub(), &r.run_id).await?.ok_or("binding")?;
    let (_, high, rows) = store.execution_source(0).await?;
    let batch = journal::Batch::new(&rec, empty(m.hub(), &r.run_id).await?, rows, 0, high)?;
    let interrupted = m
        .hub()
        .execution_write(move |w| {
            assert!(batch.commit(w, &rec)?.is_some());
            Err::<(), _>(StoreError::ChannelClosed)
        })
        .await;
    assert!(matches!(interrupted, Err(StoreError::ChannelClosed)));
    assert!(
        lookup(m.hub(), &r.run_id)
            .await?
            .ok_or("binding")?
            .state
            .source_offsets
            .is_empty()
    );
    m.shutdown().await;
    drop(m);
    let m = open(dir.path()).await?;
    let mut req = page(&r)?;
    req.limit = Limit::try_from(1)?;
    let first = m.execution_events_v1(&req).await?;
    assert_eq!(first, m.execution_events_v1(&req).await?);
    req.after_cursor = first.next_cursor;
    let second = m.execution_events_v1(&req).await?;
    assert_eq!(second.events[0].kind.as_str(), "recovery");
    assert_eq!(second.events[0].actor.as_str(), "engine");
    assert_ne!(first.events[0].event_id, second.events[0].event_id);
    assert_eq!(second.next_cursor.get(), 2);
    req.after_cursor = second.next_cursor;
    assert_eq!(
        m.execution_events_v1(&req).await?.events,
        Vec::<Event>::new()
    );
    store.append_event(&event, "now").await?;
    store.append_event(&event, "now").await?;
    let (_, high, mut rows) = store.execution_source(2).await?;
    rows.remove(0);
    let rec = lookup(m.hub(), &r.run_id).await?.ok_or("binding")?;
    let view = serde_json::from_value(rec.state.projection.clone())?;
    let batch = journal::Batch::new(&rec, view, rows, 2, high)?;
    m.hub()
        .execution_write(move |w| batch.commit(w, &rec))
        .await?;
    assert!(m.execution_events_v1(&req).await?.gap);
    req.after_cursor = m.execution_snapshot_v1(&r).await?.cursor;
    store.append_event(&event, "now").await?;
    let resumed = m.execution_events_v1(&req).await?;
    assert!(!resumed.gap);
    assert_eq!(resumed.next_cursor.get(), req.after_cursor.get() + 1);
    assert_eq!(
        [&first, &second, &resumed]
            .map(|p| p.events[0].event_id.as_str())
            .into_iter()
            .collect::<BTreeSet<_>>()
            .len(),
        3
    );
    Ok(())
}

#[tokio::test]
async fn exact_head_delivery() -> Result {
    use crate::final_checks::receipt::build;
    let dir = tempfile::tempdir()?;
    let (m, r, store, mut s) = setup(dir.path()).await?;
    let base = &r.context.base_sha;
    let head = s.run_root_head.clone().ok_or("head")?;
    s.state = RunState::Completed;
    s.proofs.push(proof(&s)?);
    let mut view = empty(m.hub(), &r.run_id).await?;
    view.state = ExecutionState::Completed;
    view.receipt = build(&s, base, true, &std::collections::BTreeMap::new());
    assert!(!view.verified_delivery(base, &head));
    pass_council(&mut s, vec![])?;
    store.save_snapshot(&s).await?;
    let unlanded = m.execution_snapshot_v1(&r).await?;
    assert!(
        to_value(&unlanded)?["receipt"]
            .get("issue_evidence")
            .is_none()
    );
    assert!(unlanded.receipt.as_ref().ok_or("receipt")?.approved);
    assert!(!unlanded.verified_delivery(base, &head));
    view.receipt = build(&s, base, true, &std::collections::BTreeMap::new());
    let rec = lookup(m.hub(), &r.run_id).await?.ok_or("binding")?;
    let batch = journal::Batch::new(&rec, view.clone(), vec![], 1, 1)?;
    m.hub()
        .execution_write(move |w| batch.commit(w, &rec))
        .await?;
    let stored: ExecutionSnapshotReply = serde_json::from_value(
        lookup(m.hub(), &r.run_id)
            .await?
            .ok_or("binding")?
            .state
            .projection,
    )?;
    assert_eq!(stored.receipt, view.receipt);
    assert!(stored.verified_delivery(base, &head));
    let other = CommitSha::parse(&"d".repeat(40))?;
    assert!(!stored.verified_delivery(&other, &head));
    assert!(!stored.verified_delivery(base, &other));
    s.required_project_checks.push("lint".into());
    view.receipt = build(&s, base, true, &std::collections::BTreeMap::new());
    assert_eq!(
        view.receipt.as_ref().ok_or("receipt")?.checks[1].status,
        "skipped"
    );
    assert!(!view.verified_delivery(base, &head));
    s.required_project_checks.clear();
    s.rigour = Rigour::Formal;
    view.receipt = build(&s, base, true, &std::collections::BTreeMap::new());
    let checks = &view.receipt.as_ref().ok_or("formal receipt")?.checks;
    for name in ["spec_tests", "project.formal"] {
        assert!(
            checks
                .iter()
                .any(|v| v.name == name && v.status == "skipped")
        );
    }
    assert!(!view.verified_delivery(base, &head));
    s.rigour = Rigour::Standard;
    let mut failed = proof(&s)?;
    failed.status = CheckStatus::Failed;
    failed.passed = false;
    s.proofs.push(failed);
    view.receipt = build(&s, base, true, &std::collections::BTreeMap::new());
    assert!(!view.verified_delivery(base, &head));
    s.proofs.pop();
    s.state = RunState::Cancelled;
    assert!(build(&s, base, true, &std::collections::BTreeMap::new()).is_none());
    s.state = RunState::Completed;
    s.run_root_head = Some(other);
    store.save_snapshot(&s).await?;
    let changed = m.execution_snapshot_v1(&r).await?;
    assert!(changed.receipt.is_none());
    assert!(changed.cursor.get() > stored.cursor.get());
    Ok(())
}

fn pass_council(
    s: &mut RunSnapshot,
    findings: Vec<swarm_core::council::JudgeFindingInput>,
) -> Result {
    let judge = MemberName::parse("judge")?;
    let peer = MemberName::parse("peer")?;
    let mut council = CouncilRound::new(
        "round".into(),
        s.run_root_head.clone().ok_or("head")?,
        s.code_tree_oid.clone().ok_or("tree")?,
        3,
        3,
        vec![
            (judge.clone(), ModelFamily::Claude),
            (peer.clone(), ModelFamily::OpenAi),
        ],
        false,
    )?;
    let coverage = swarm_core::council::ReviewCoverage::from_submission(
        vec!["lib.rs".into()],
        vec![],
        &["lib.rs".into()],
    );
    council.record_judge_submission(&peer, &ModelFamily::OpenAi, vec![], Some(coverage.clone()))?;
    council.record_judge_submission(&judge, &ModelFamily::Claude, findings, Some(coverage))?;
    if council.status == CouncilStatus::Auditing {
        council.record_audit_verdict(
            1,
            &MemberName::parse("audit")?,
            &[],
            swarm_core::council::AuditVerdict::Confirmed,
            None,
        )?;
    }
    assert_eq!(council.status, CouncilStatus::Passed);
    s.council = Some(council);
    Ok(())
}

#[tokio::test]
async fn passed_with_confirmed_followup_blocks_delivery() -> Result {
    use swarm_core::council::{FindingSeverity, JudgeFindingInput};
    let dir = tempfile::tempdir()?;
    let (m, r, store, mut s) = setup_policy(dir.path(), json!({"issue_requirements":{}})).await?;
    s.state = RunState::Completed;
    s.proofs.push(proof(&s)?);
    pass_council(
        &mut s,
        vec![JudgeFindingInput {
            severity: FindingSeverity::P1,
            file_path: "lib.rs".into(),
            summary: "SECRET".into(),
        }],
    )?;
    store.save_snapshot(&s).await?;
    let mut view = m.execution_snapshot_v1(&r).await?;
    let receipt = view.receipt.as_mut().ok_or("receipt")?;
    assert!(!receipt.approved);
    assert_eq!(receipt.verdicts[0].status, "unapproved");
    assert_eq!(receipt.unresolved_blockers, ["P1:1"]);
    assert_eq!(
        receipt.issue_evidence,
        Vec::<crate::execution::IssueEvidence>::new()
    );
    assert!(to_value(&*receipt)?.get("issue_evidence").is_none());
    receipt.landed = true;
    let head = s.run_root_head.as_ref().ok_or("head")?;
    assert!(!view.verified_delivery(&r.context.base_sha, head));
    let receipt = view.receipt.as_mut().ok_or("receipt")?;
    receipt.approved = true;
    receipt.verdicts[0].status = "approved".into();
    assert!(!view.verified_delivery(&r.context.base_sha, head));
    Ok(())
}

/// A clean round on the very code an earlier review faulted is a second opinion, not a fix.
#[tokio::test]
async fn a_defect_of_an_earlier_round_blocks_a_receipt_with_a_clean_council() -> Result {
    let dir = tempfile::tempdir()?;
    let (m, r, store, mut s) = setup_policy(dir.path(), json!({"issue_requirements":{}})).await?;
    s.state = RunState::Completed;
    s.proofs.push(proof(&s)?);
    pass_council(&mut s, vec![])?;
    s.unresolved_defects = vec![serde_json::from_value(json!({
        "origin_run_id":"prior","round_id":"council-2","finding_id":4,"severity":"P0",
        "file_path":"lib.rs","summary":"SECRET","code_tree_oid":s.code_tree_oid
    }))?];
    store.save_snapshot(&s).await?;
    let mut view = m.execution_snapshot_v1(&r).await?;
    assert!(!to_value(&view)?.to_string().contains("SECRET"));
    let receipt = view.receipt.as_mut().ok_or("receipt")?;
    assert!(!receipt.approved);
    assert_eq!(receipt.unresolved_blockers, ["P0:council-2:4"]);
    receipt.landed = true;
    let head = s.run_root_head.as_ref().ok_or("head")?;
    assert!(!view.verified_delivery(&r.context.base_sha, head));
    Ok(())
}

#[tokio::test]
async fn batch_delivery_requires_all_merged_requirements() -> Result {
    let first = "12345678-1234-4321-8123-123456789abc";
    let second = "71a29442-b59a-4508-99cf-0865702f6301";
    for (ids, state, sha, covered) in [
        (json!(["B"]), "merged", true, true),
        (json!(["B", "C"]), "merged", true, false),
        (json!([]), "merged", true, false),
        (json!([" "]), "merged", true, false),
        (json!(["B"]), "building", true, false),
        (json!(["B"]), "merged", false, false),
    ] {
        let dir = tempfile::tempdir()?;
        let policy = json!({"issue_requirements":{(first):[" A ","A"],(second):ids}});
        let (m, r, store, mut s) = setup_policy(dir.path(), policy).await?;
        s.state = RunState::Completed;
        s.proofs.push(proof(&s)?);
        pass_council(&mut s, vec![])?;
        for (id, req, state, sha) in [("one", "A", "merged", true), ("two", "B", state, sha)] {
            s.tickets.push(serde_json::from_value(json!({
                "id":id,"title":"build","goal":"goal","owned_paths":[id],"depends_on":[],
                "state":state,"revision_count":0,"covers_requirements":[req],
                "merged_sha":sha.then_some(s.run_root_head.as_ref())
            }))?);
        }
        store.save_snapshot(&s).await?;
        let mut view = m.execution_snapshot_v1(&r).await?;
        let receipt = view.receipt.as_mut().ok_or("receipt")?;
        receipt.landed = true;
        let head = s.run_root_head.as_ref().ok_or("head")?;
        let evidence = &receipt.issue_evidence;
        assert_eq!(evidence.len(), 2);
        assert_eq!(evidence[0].issue_uuid.as_str(), first);
        assert_eq!(evidence[0].requirement_ids, ["A"]);
        assert_eq!(to_value(&evidence[0].ticket_ids)?, json!(["one"]));
        assert_eq!(
            evidence[0].merged_shas.as_slice(),
            std::slice::from_ref(head)
        );
        assert!(evidence[0].covered);
        assert_eq!(evidence[1].issue_uuid.as_str(), second);
        assert_eq!(evidence[1].covered, covered);
        assert!(evidence.iter().all(|e| e.checks == receipt.checks));
        assert_eq!(view.verified_delivery(&r.context.base_sha, head), covered);
    }
    Ok(())
}

#[tokio::test]
async fn pending_policy_and_journal_identity() -> Result {
    for (recovery, retry, reassign) in [
        (json!(null), None, None),
        (json!({}), Some(false), Some(false)),
        (json!({"private_only":["retry"]}), Some(true), Some(false)),
    ] {
        let dir = tempfile::tempdir()?;
        let (m, r, store, mut s) = setup_policy(dir.path(), json!({"recovery":recovery})).await?;
        s.decisions.push(DecisionCard {
            id: DecisionCardId::parse("card")?,
            run_id: r.run_id.clone(),
            kind: DecisionKind::EnvironmentFault,
            gate_id: Some("runtime_halt".into()),
            code_tree_oid: s.code_tree_oid.clone(),
            title: "SECRET".into(),
            body: "SECRET".into(),
            options: vec![
                DecisionChoice::OPTION_RERUN.into(),
                DecisionChoice::OPTION_REASSIGN.into(),
            ],
            status: DecisionStatus::Pending,
            resolution_choice: None,
            resolution_note: None,
            reruns: vec![],
        });
        store.save_snapshot(&s).await?;
        let view = m.execution_snapshot_v1(&r).await?;
        assert_eq!(view.decisions[0].private_only, retry);
        assert_eq!(view.decisions[1].private_only, reassign);
        assert_eq!(
            view.decisions[0].blocker_reason.as_deref(),
            Some("runtime_halt")
        );
        assert!(!to_value(&view)?.to_string().contains("SECRET"));
        let b = lookup(m.hub(), &r.run_id).await?.ok_or("record")?.binding;
        m.hub()
            .execution_write(move |w| {
                w.update(&b, |state| {
                    state.pending.insert(
                        "card".into(),
                        json!({"pending":view.decisions[0].identity()}),
                    );
                    Ok(())
                })
            })
            .await?;
        s.decisions[0].gate_id = None;
        store.save_snapshot(&s).await?;
        let refreshed = m.execution_snapshot_v1(&r).await?;
        assert_eq!(
            refreshed.decisions[0].blocker_reason.as_deref(),
            Some("environment_fault")
        );
        assert_eq!(
            lookup(m.hub(), &r.run_id)
                .await?
                .ok_or("record")?
                .state
                .pending
                .len(),
            1
        );
    }
    Ok(())
}

use swarm_core::rigour_contract::{BoundRigourMetadata, FormalProofSpec};

fn formal_tla_spec(name: &str) -> FormalProofSpec {
    FormalProofSpec::TlaPair {
        tla_path: format!(".swarm/formal/{name}.tla"),
        cfg_path: format!(".swarm/formal/{name}.cfg"),
    }
}

fn complete_formal(s: &mut RunSnapshot, formal_summary: Option<&str>) -> Result {
    s.state = RunState::Completed;
    let mut add = |kind, summary: &str| -> Result {
        let mut p = proof(s)?;
        (p.kind, p.summary) = (kind, summary.into());
        s.proofs.push(p);
        Ok(())
    };
    add(ProofKind::FullCheck, "full: passed")?;
    add(ProofKind::SpecTests, "spec: passed")?;
    if let Some(summary) = formal_summary {
        add(ProofKind::ProjectCheck("formal".into()), summary)?;
    }
    pass_council(s, vec![])
}

fn assert_inconsistent(res: &std::result::Result<ExecutionSnapshotReply, EngineError>) {
    assert!(
        matches!(res, Err(EngineError::Conflict(msg)) if msg == "inconsistent execution evidence"),
        "expected Conflict('inconsistent execution evidence'), got {res:?}"
    );
}

async fn setup_bound_run(
    path: &Path,
    policy: serde_json::Value,
    bound: Option<&BoundRigourMetadata>,
    hub_rigour: Rigour,
) -> Result<(
    EngineManager,
    ExecutionSnapshotRequest,
    RunStore,
    RunSnapshot,
)> {
    let m = open(path).await?;
    let context: C = serde_json::from_value(json!({
        "workspace_id":"ws","repo_id":"alpha","issue_uuid":"71a29442-b59a-4508-99cf-0865702f6301",
        "brief_revision":"rev","base_sha":"a".repeat(40),"attempt":1,"correlation_id":"corr","policy_version":"v1"
    }))?;
    let run_id = RunId::parse("run-1")?;
    let mut b = Binding {
        claim_key: "key".into(),
        identity: to_value(&context)?,
        policy,
        run_id: run_id.clone(),
    };
    if let Some(meta) = bound {
        b.set_rigour_binding(meta)?;
    }
    m.hub()
        .execution_write(move |w| w.claim(&b, &swarm_store::execution::ExecutionState::default()))
        .await?;
    let repo: swarm_store::HubRepoEntry = serde_json::from_value(
        json!({"id":"alpha","name":"alpha","path":path,"default_base_branch":"main","github_enabled":false,"created_at_utc":"now"}),
    )?;
    m.hub().register_repo(&repo).await?;
    let entry: swarm_store::HubRunEntry = serde_json::from_value(
        json!({"id":run_id,"repo_id":"alpha","title":"t","goal":"g","rigour":hub_rigour,"state":"running","base_branch":"main","base_sha":context.base_sha,"run_branch":"swarm/run-1","run_root_path":path,"max_cost_usd":10.0,"max_turns_per_worker":10,"total_input_tokens":0,"total_output_tokens":0,"created_at_utc":"now","updated_at_utc":"now"}),
    )?;
    m.hub().create_run(&entry).await?;
    let store = RunStore::open(m.shared.run_db_dir(&run_id).join("run.db")).await?;
    let mut s = RunSnapshot::new(
        context.repo_id.clone(),
        run_id.clone(),
        bound.map_or(Rigour::Standard, |meta| meta.actual_rigour),
        CommitSha::parse(&"b".repeat(40))?,
        TreeOid::parse(&"c".repeat(40))?,
        vec![ModelFamily::Claude, ModelFamily::OpenAi],
        vec![],
        swarm_core::types::BudgetConfig::default(),
    )?;
    if let Some(meta) = bound {
        s.minimum_rigour = Some(meta.minimum_rigour);
        s.approval_ref.clone_from(&meta.approval_ref);
        s.formal_proof.clone_from(&meta.formal_proof);
    }
    s.state = RunState::Running;
    store.save_snapshot(&s).await?;
    Ok((m, ExecutionSnapshotRequest { context, run_id }, store, s))
}

#[tokio::test]
async fn reconcile_rejects_inconsistent_rigour_approval_and_formal_evidence() -> Result {
    let (pf, other_pf) = (formal_tla_spec("Model"), formal_tla_spec("Other"));
    let bound: BoundRigourMetadata = serde_json::from_value(json!({
        "minimum_rigour":"formal","actual_rigour":"formal","approval_ref":"apr-1",
        "design_revision":"rev-1","formal_proof":pf
    }))?;
    let fpol = json!({"resource":"scope","policy":{"policy_version":"v1","max_retries":1,"minimum_rigour":"formal","formal_proof":pf,"default_approval_ref":"apr-1","require_approval_ref":true,"actions":["retry"],"max_concurrent":1}});

    for bad_pol in [
        fpol.clone(),
        json!({"policy":fpol["policy"],"rigour_binding":{"minimum_rigour":"formal","actual_rigour":"standard","approval_ref":"apr-1","design_revision":"rev-1"}}),
    ] {
        let dir = tempfile::tempdir()?;
        let (m, r, _, _) = setup_bound_run(dir.path(), bad_pol, None, Rigour::Formal).await?;
        assert_inconsistent(&m.execution_snapshot_v1(&r).await);
    }
    let hm = tempfile::tempdir()?;
    let (m, r, _, _) =
        setup_bound_run(hm.path(), fpol.clone(), Some(&bound), Rigour::Standard).await?;
    assert_inconsistent(&m.execution_snapshot_v1(&r).await);

    let ldir = tempfile::tempdir()?;
    let (lm, lr, lstore, mut ls) =
        setup_bound_run(ldir.path(), json!({}), None, Rigour::Standard).await?;
    for (rigour, floor) in [(Rigour::Fast, None), (Rigour::Standard, Some(Rigour::Fast))] {
        (ls.rigour, ls.minimum_rigour) = (rigour, floor);
        lstore.save_snapshot(&ls).await?;
        assert_inconsistent(&lm.execution_snapshot_v1(&lr).await);
    }

    let dir = tempfile::tempdir()?;
    let (m, r, store, orig) =
        setup_bound_run(dir.path(), fpol, Some(&bound), Rigour::Formal).await?;
    for idx in 0..7 {
        let mut bad = orig.clone();
        match idx {
            0 => bad.rigour = Rigour::Standard,
            1 => bad.minimum_rigour = Some(Rigour::Standard),
            2 => bad.minimum_rigour = None,
            3 => bad.approval_ref = None,
            4 => bad.approval_ref = Some("apr-2".to_owned().try_into()?),
            5 => bad.formal_proof = None,
            _ => bad.formal_proof = Some(other_pf.clone()),
        }
        store.save_snapshot(&bad).await?;
        assert_inconsistent(&m.execution_snapshot_v1(&r).await);
    }

    for summary in [
        None,
        Some("formal: .swarm/formal/Other.tla (.swarm/formal/Other.cfg): passed"),
    ] {
        let mut bad = orig.clone();
        complete_formal(&mut bad, summary)?;
        store.save_snapshot(&bad).await?;
        assert_inconsistent(&m.execution_snapshot_v1(&r).await);
    }
    let mut ok = orig;
    complete_formal(
        &mut ok,
        Some("formal: .swarm/formal/Model.tla (.swarm/formal/Model.cfg): passed"),
    )?;
    store.save_snapshot(&ok).await?;
    assert_eq!(
        m.execution_snapshot_v1(&r).await?.state,
        ExecutionState::Completed
    );
    Ok(())
}

#[tokio::test]
async fn reconcile_emits_bound_receipt_metadata_omits_legacy_and_preserves_delivery() -> Result {
    let pf = formal_tla_spec("Model");
    let bound: BoundRigourMetadata = serde_json::from_value(json!({
        "minimum_rigour":"standard","actual_rigour":"formal","approval_ref":"apr-1",
        "design_revision":"rev-1","formal_proof":pf
    }))?;
    let pol = json!({"resource":"scope","policy":{"policy_version":"v1","max_retries":1,"minimum_rigour":"standard","formal_proof":pf,"default_approval_ref":"apr-1","require_approval_ref":true,"actions":["retry"],"max_concurrent":1}});
    let dir = tempfile::tempdir()?;
    let (m, r, store, mut s) =
        setup_bound_run(dir.path(), pol, Some(&bound), Rigour::Formal).await?;
    s.state = RunState::Running;
    assert_eq!(
        m.execution_snapshot_v1(&r).await?.state,
        ExecutionState::Running
    );
    complete_formal(
        &mut s,
        Some("formal: .swarm/formal/Model.tla (.swarm/formal/Model.cfg): passed"),
    )?;
    let mut forged = s.clone();
    forged.approval_ref = Some("apr-forged".to_owned().try_into()?);
    store.save_snapshot(&forged).await?;
    assert_inconsistent(&m.execution_snapshot_v1(&r).await);
    store.save_snapshot(&s).await?;
    let mut bview = m.execution_snapshot_v1(&r).await?;
    let head = s.run_root_head.clone().ok_or("head")?;
    assert!(!bview.verified_delivery(&r.context.base_sha, &head));
    let rec = bview.receipt.as_mut().ok_or("bound receipt")?;
    assert_eq!(
        (rec.minimum_rigour, rec.actual_rigour),
        (Some(Rigour::Standard), Some(Rigour::Formal))
    );
    assert_eq!(
        rec.approval_ref.as_ref().map(Identifier::as_str),
        Some("apr-1")
    );
    assert!(
        rec.approved
            && rec
                .checks
                .iter()
                .any(|c| c.name == "project.formal" && c.status == "passed")
    );
    rec.landed = true;
    assert!(bview.verified_delivery(&r.context.base_sha, &head));

    let ldir = tempfile::tempdir()?;
    let (lm, lr, lstore, mut ls) =
        setup_bound_run(ldir.path(), json!({}), None, Rigour::Standard).await?;
    ls.state = RunState::Completed;
    ls.proofs.push(proof(&ls)?);
    pass_council(&mut ls, vec![])?;
    lstore.save_snapshot(&ls).await?;
    let mut lview = lm.execution_snapshot_v1(&lr).await?;
    let lhead = ls.run_root_head.clone().ok_or("legacy head")?;
    let lrec = lview.receipt.as_mut().ok_or("legacy receipt")?;
    assert_eq!(
        (lrec.minimum_rigour, lrec.actual_rigour, &lrec.approval_ref),
        (None, None, &None)
    );
    let raw = to_value(&*lrec)?;
    assert!(
        raw.get("minimum_rigour").is_none()
            && raw.get("actual_rigour").is_none()
            && raw.get("approval_ref").is_none()
    );
    lrec.landed = true;
    assert!(lview.verified_delivery(&lr.context.base_sha, &lhead));
    Ok(())
}
