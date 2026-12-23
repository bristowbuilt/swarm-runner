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
    let m = open(path).await?;
    let context: C = serde_json::from_value(json!({
        "workspace_id":"ws","repo_id":"alpha","issue_uuid":"71a29442-b59a-4508-99cf-0865702f6301",
        "brief_revision":"rev","base_sha":"a".repeat(40),"attempt":1,"correlation_id":"corr","policy_version":"v1"
    }))?;
    let run_id = RunId::parse("run-1")?;
    let b = Binding {
        claim_key: "key".into(),
        identity: to_value(&context)?,
        policy: json!({}),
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
            revision: s.run_root_head.clone().ok_or("head")?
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
    view.receipt = build(&s, base, true);
    assert!(!view.verified_delivery(base, &head));
    let judge = MemberName::parse("judge")?;
    let peer = MemberName::parse("peer")?;
    let mut council = CouncilRound::new(
        "round".into(),
        head.clone(),
        s.code_tree_oid.clone().ok_or("tree")?,
        0,
        1,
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
    council.record_judge_submission(&judge, &ModelFamily::Claude, vec![], Some(coverage))?;
    assert_eq!(council.status, CouncilStatus::Passed);
    s.council = Some(council);
    store.save_snapshot(&s).await?;
    let unlanded = m.execution_snapshot_v1(&r).await?;
    assert!(unlanded.receipt.as_ref().ok_or("receipt")?.approved);
    assert!(!unlanded.verified_delivery(base, &head));
    view.receipt = build(&s, base, true);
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
    view.receipt = build(&s, base, true);
    assert_eq!(
        view.receipt.as_ref().ok_or("receipt")?.checks[1].status,
        "skipped"
    );
    assert!(!view.verified_delivery(base, &head));
    s.required_project_checks.clear();
    s.rigour = Rigour::Formal;
    view.receipt = build(&s, base, true);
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
    view.receipt = build(&s, base, true);
    assert!(!view.verified_delivery(base, &head));
    s.proofs.pop();
    s.state = RunState::Cancelled;
    assert!(build(&s, base, true).is_none());
    s.state = RunState::Completed;
    s.run_root_head = Some(other);
    store.save_snapshot(&s).await?;
    let changed = m.execution_snapshot_v1(&r).await?;
    assert!(changed.receipt.is_none());
    assert!(changed.cursor.get() > stored.cursor.get());
    Ok(())
}
