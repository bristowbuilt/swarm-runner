use super::{
    ledger::{self, Operation},
    recovery,
};
use crate::execution::{
    Action, AuthenticatedScope, ExecutionState, RecoverRunRequest, RelayDecisionRequest,
};
use serde_json::json;
use swarm_core::{
    controls::{Actor, ModelReassignment, ModelTarget},
    council::{AuditVerdict, CouncilFinding, CouncilRound, CouncilStatus, FindingSeverity},
    gates::{DecisionCard, DecisionKind, DecisionStatus},
    ids::{MemberName, RunId, TreeOid},
    ports::{DriverKind, TurnStatus},
    scheduler::{
        PauseReason, RunSnapshot, RunState, SchedulerAction, SchedulerEvent, WorkflowScheduler,
    },
    types::{BudgetConfig, ModelFamily, Rigour},
};
use swarm_drivers::recovery::FailureClass;
use swarm_store::{HubStore, RunStore, execution::Binding};
type Res<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn fixture(action: Action) -> Res<(Binding, RecoverRunRequest, RunSnapshot)> {
    let r: RecoverRunRequest = serde_json::from_value(json!({
        "workspace_id":"ws","repo_id":"repo","issue_uuid":"71a29442-b59a-4508-99cf-0865702f6301",
        "brief_revision":"rev","base_sha":"a".repeat(40),"attempt":1,"correlation_id":"corr","policy_version":"v1",
        "run_id":"run","request_id":"12345678-1234-4321-8123-123456789abc","decision_id":"card","action":action,"revision":"b".repeat(40)
    }))?;
    let b = Binding {
        claim_key: "claim".into(),
        run_id: r.run_id.clone(),
        identity: json!(r.context),
        policy: json!({"actions":[action],"max_retries":1,"policy_version":"v1","max_concurrent":1,
        "recovery":{"models":["openai/gpt","openai/new"],"owned_paths":["src/**"],"max_cost_usd":10,
        "direct_principal":"service","private_inbound":"dm-in","private_outbound":"dm-out","reassign_to":"openai/new"}}),
    };
    let tree = TreeOid::parse(&"c".repeat(40))?;
    let mut s = RunSnapshot::new(
        r.context.repo_id.clone(),
        r.run_id.clone(),
        Rigour::Standard,
        r.revision.clone(),
        tree.clone(),
        vec![ModelFamily::Claude],
        vec![],
        BudgetConfig {
            max_cost_usd: Some(10.0),
            ..BudgetConfig::default()
        },
    )?;
    let t = serde_json::from_value(
        json!({"id":"job","title":"build","goal":"test","owned_paths":["src/**"],"depends_on":[],"state":"building","revision_count":0}),
    )?;
    let member = MemberName::parse("worker")?;
    match action {
        Action::ExtraFixRound => {
            let mut round = CouncilRound::new(
                "council-1".into(),
                r.revision.clone(),
                tree,
                0,
                0,
                vec![(member.clone(), ModelFamily::Claude)],
                true,
            )?;
            round.status = CouncilStatus::Escalated;
            round.submitted_judges.insert(member.clone());
            round.findings.push(CouncilFinding {
                id: 1,
                judge_member: member,
                judge_family: ModelFamily::Claude,
                severity: FindingSeverity::P1,
                file_path: "src/a".into(),
                summary: "fix".into(),
                auditor: None,
                audit_note: None,
                audit_verdict: Some(AuditVerdict::Confirmed),
            });
            s.council = Some(round);
            s.paused_from = Some(RunState::BlindCouncil);
            s.state = RunState::Paused;
            s.pause_reason = Some(PauseReason::CouncilEscalated);
            s.decisions.push(DecisionCard {
                id: r.decision_id.clone(),
                run_id: r.run_id.clone(),
                kind: DecisionKind::CouncilEscalation,
                gate_id: None,
                code_tree_oid: s.code_tree_oid.clone(),
                title: "card".into(),
                body: String::new(),
                options: vec![],
                status: DecisionStatus::Pending,
                resolution_choice: None,
                resolution_note: None,
                reruns: vec![],
            });
        }
        Action::RevisePlan => {
            WorkflowScheduler::advance(
                &mut s,
                SchedulerEvent::PlanReviewEscalated {
                    draft: vec![t],
                    feedback: "fix".into(),
                },
            )?;
        }
        _ => {
            s.state = RunState::Running;
            s.tickets.push(t);
            let rerun = SchedulerAction::DispatchBuilder {
                ticket_id: s.tickets[0].id.clone(),
            };
            WorkflowScheduler::advance(
                &mut s,
                SchedulerEvent::TurnFailed {
                    member,
                    step: "turn-1".into(),
                    model: "openai/gpt".into(),
                    status: TurnStatus::TimedOut,
                    error: "timeout".into(),
                    rerun,
                },
            )?;
        }
    }
    let mut r = r;
    r.decision_id = s.pending_card().ok_or("card")?.id.clone();
    Ok((b, r, s))
}

async fn claim(hub: &HubStore, b: &Binding) -> Res {
    let b = b.clone();
    hub.execution_write(move |w| w.claim(&b, &swarm_store::execution::ExecutionState::default()))
        .await?;
    Ok(())
}

#[tokio::test]
async fn transient_is_durable_and_run_local() -> Res {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("hub.db");
    let hub = HubStore::open(&path).await?;
    let (mut b, _, mut s) = fixture(Action::Retry)?;
    s.state = RunState::Running;
    s.decisions.clear();
    s.pause_reason = None;
    claim(&hub, &b).await?;
    let error = FailureClass::Transient;
    let mut unrelated = s.clone();
    unrelated.run_id = RunId::parse("unbound")?;
    assert!(ledger::permit_supervisor_retry(&hub, &unrelated, "other", error).await?);
    assert!(
        !ledger::permit_supervisor_retry(&hub, &s, "openai/gpt", FailureClass::SpawnFailure)
            .await?
    );
    assert!(!ledger::permit_supervisor_retry(&hub, &s, "other", error).await?);
    assert!(ledger::permit_supervisor_retry(&hub, &s, "openai/gpt", error).await?);
    drop(hub);
    let hub = HubStore::open(path).await?;
    assert!(!ledger::permit_supervisor_retry(&hub, &s, "openai/gpt", error).await?);
    let (_, request, paused) = fixture(Action::Retry)?;
    let op = Operation::new(&request, None, "service");
    let guard =
        recovery::policy(&b, &request.context, Action::Retry)?.guard(&b, &paused, &op.pending)?;
    assert!(
        ledger::issue(&hub, &b, op.pending.clone(), guard)
            .await
            .is_err()
    );
    b.claim_key = "other".into();
    b.run_id = RunId::parse("other")?;
    s.run_id = b.run_id.clone();
    claim(&hub, &b).await?;
    assert!(ledger::permit_supervisor_retry(&hub, &s, "openai/gpt", error).await?);
    Ok(())
}

#[test]
fn bounded_actions_dispatch_real_work() -> Res {
    for action in [
        Action::Retry,
        Action::Repair,
        Action::RevisePlan,
        Action::Reassign,
        Action::ExtraFixRound,
    ] {
        let (b, r, mut s) = fixture(action)?;
        let limits = recovery::policy(&b, &r.context, action)?;
        let op = Operation::new(&r, None, "service");
        limits.guard(&b, &s, &op.pending)?;
        let mut stale = op.pending.clone();
        stale.revision = r.context.base_sha.clone();
        assert!(limits.guard(&b, &s, &stale).is_err());
        let mut changed = r.context.clone();
        changed.issue_uuid = "12345678-1234-4321-8123-123456789abc"
            .to_owned()
            .try_into()?;
        assert!(recovery::policy(&b, &changed, action).is_err());
        let mut over = s.clone();
        over.usage.cost_usd = Some(10.);
        assert!(limits.guard(&b, &over, &op.pending).is_err());
        let mut unsupported = b.clone();
        unsupported.policy["actions"] = json!([]);
        assert!(recovery::policy(&unsupported, &r.context, action).is_err());
        if action == Action::Reassign {
            let mut denied = limits;
            denied.models.pop();
            assert!(denied.guard(&b, &s, &op.pending).is_err());
        }
        if action == Action::Repair {
            let mut wide = s.clone();
            wide.tickets[0].owned_paths.push("other/**".into());
            assert!(
                recovery::policy(&b, &r.context, action)?
                    .guard(&b, &wide, &op.pending)
                    .is_err()
            );
        }
        let assignment = if action == Action::Reassign {
            Some(ModelReassignment {
                target: ModelTarget::Member(MemberName::parse("worker")?),
                driver: DriverKind::CodexCli,
                provider: "openai".into(),
                model: "new".into(),
                family: ModelFamily::OpenAi,
                family_rule_override: None,
                actor: Actor::Agent,
                reason: None,
                created_at_utc: "now".into(),
            })
        } else {
            None
        };
        let work = WorkflowScheduler::advance(
            &mut s,
            recovery::event(&op.pending, op.marker(), assignment),
        )?;
        assert!(s.pending_card().is_none());
        assert!(work.iter().any(|task| match (action, task) {
            (
                Action::ExtraFixRound,
                SchedulerAction::StartCouncilFixRound {
                    confirmed_finding_ids,
                    ..
                },
            ) => confirmed_finding_ids == &[1],
            (Action::RevisePlan, SchedulerAction::WakeCoordinatorKickoff { draft, .. }) =>
                draft.len() == 1,
            (
                Action::Retry | Action::Repair | Action::Reassign,
                SchedulerAction::DispatchBuilder { ticket_id },
            ) => ticket_id.as_str() == "job",
            _ => false,
        }));
        if action == Action::Reassign {
            assert_eq!(s.model_reassignments[0].model, "new");
        }
    }
    Ok(())
}

#[tokio::test]
async fn private_orientations_require_exact_reply() -> Res {
    for (principal, approved) in [
        ("dm-in", true),
        ("dm-out", true),
        ("dm-in", false),
        ("dm-out", false),
    ] {
        let dir = tempfile::tempdir()?;
        let hub = HubStore::open(dir.path().join("hub.db")).await?;
        let (mut b, r, mut s) = fixture(Action::Repair)?;
        b.policy["recovery"]["private_only"] = json!(["repair"]);
        claim(&hub, &b).await?;
        let limits = recovery::policy(&b, &r.context, r.action)?;
        let mut scope = AuthenticatedScope {
            workspace_id: r.context.workspace_id.clone(),
            repo_id: r.context.repo_id.clone(),
            actions: vec![r.action],
            principal: "service".into(),
        };
        assert!(
            limits
                .authorize(&scope, &r.context, r.action, false)
                .is_err()
        );
        for sender in ["group", "ordinary", "service"] {
            scope.principal = sender.into();
            assert!(
                limits
                    .authorize(&scope, &r.context, r.action, true)
                    .is_err()
            );
        }
        scope.principal = principal.into();
        limits.authorize(&scope, &r.context, r.action, true)?;
        let mut input = json!(r);
        input["approved"] = json!(approved);
        input["decision_ref"] = json!("msg-1");
        let mut relay: RelayDecisionRequest = serde_json::from_value(input)?;
        let op = Operation::new(&r, Some(&relay), principal);
        let guard = limits.guard(&b, &s, &op.pending)?;
        ledger::issue(&hub, &b, op.pending.clone(), guard.clone()).await?;
        let binding = b.clone();
        let silent = hub
            .execution_read(move |reader| reader.checked(&binding))
            .await?;
        assert_eq!(silent.projection["state"], "paused");
        assert_eq!(silent.projection["decisions"], json!([op.pending]));
        // Another task parks after the request was published. Its progress
        // must survive approval and must not invalidate either private reply.
        let parked = SchedulerAction::DispatchSpecAuthor {
            ticket_id: swarm_core::ids::TicketId::parse("sibling")?,
        };
        WorkflowScheduler::advance(
            &mut s,
            SchedulerEvent::ActionParked {
                action: parked.clone(),
            },
        )?;
        s.tickets[0].handoff_summary = Some("finished".into());
        assert!(s.held.contains(&parked));
        let guard = limits.guard(&b, &s, &op.pending)?;
        ledger::issue(&hub, &b, op.pending.clone(), guard.clone()).await?;
        op.reserve(&hub, &b, &guard, approved).await?;
        if approved {
            let work = WorkflowScheduler::advance(
                &mut s,
                recovery::event(&op.pending, op.marker(), None),
            )?;
            assert!(
                work.iter()
                    .any(|a| matches!(a, SchedulerAction::DispatchBuilder { .. }))
            );
            assert!(work.contains(&parked));
            op.reconcile(&hub, &b, &s).await?;
        } else {
            assert!(s.held.contains(&parked));
        }
        let binding = b.clone();
        let state = hub
            .execution_read(move |reader| reader.checked(&binding))
            .await?;
        let reply = op.replay(&state)?.ok_or("missing reply")?;
        assert_eq!(
            reply.state,
            if approved {
                ExecutionState::Running
            } else {
                ExecutionState::Paused
            }
        );
        assert_eq!(s.pending_card().is_some(), !approved);
        relay.approved = !approved;
        let conflict = Operation::new(&r, Some(&relay), principal);
        assert!(conflict.replay(&state).is_err());
        assert!(conflict.reserve(&hub, &b, &guard, !approved).await.is_err());
    }
    Ok(())
}

#[tokio::test]
async fn race_and_reconcile_committed_effect_after_restart() -> Res {
    let dir = tempfile::tempdir()?;
    let hub_path = dir.path().join("hub.db");
    let run_path = dir.path().join("run.db");
    let hub = HubStore::open(&hub_path).await?;
    let (b, mut r, mut s) = fixture(Action::Retry)?;
    claim(&hub, &b).await?;
    let op = Operation::new(&r, None, "service");
    let guard = recovery::policy(&b, &r.context, r.action)?.guard(&b, &s, &op.pending)?;
    ledger::issue(&hub, &b, op.pending.clone(), guard.clone()).await?;
    let (first, second) = tokio::join!(
        op.reserve(&hub, &b, &guard, true),
        op.reserve(&hub, &b, &guard, true)
    );
    assert_ne!(first.is_ok(), second.is_ok());
    assert!(op.reconcile(&hub, &b, &s).await.is_err());
    let event = recovery::event(&op.pending, op.marker(), None);
    let work = WorkflowScheduler::advance(&mut s, event.clone())?;
    assert_eq!(
        work.iter()
            .filter(|a| matches!(a, SchedulerAction::DispatchBuilder { .. }))
            .count(),
        1
    );
    RunStore::open(&run_path).await?.save_snapshot(&s).await?;
    drop(hub);
    let hub = HubStore::open(hub_path).await?;
    let mut restored = RunStore::open(run_path)
        .await?
        .load_snapshot()
        .await?
        .ok_or("snapshot")?;
    let reply = op.reconcile(&hub, &b, &restored).await?;
    assert_eq!(op.reconcile(&hub, &b, &restored).await?, reply);
    assert!(WorkflowScheduler::advance(&mut restored, event).is_err());
    let binding = b.clone();
    let state = hub
        .execution_read(move |reader| reader.checked(&binding))
        .await?;
    assert_eq!(state.projection["cursor"], 3);
    assert_eq!(op.replay(&state)?, Some(reply));
    r.action = Action::Repair;
    assert!(Operation::new(&r, None, "service").replay(&state).is_err());
    r.action = Action::Retry;
    r.request_id = "12345678-1234-4321-8123-123456789abd"
        .to_owned()
        .try_into()?;
    assert!(
        Operation::new(&r, None, "service")
            .reserve(&hub, &b, &guard, true)
            .await
            .is_err()
    );
    assert!(ledger::issue(&hub, &b, op.pending, guard).await.is_err());
    Ok(())
}

#[test]
fn delegated_revision_cannot_widen_returned_plan() -> Res {
    let (_, r, mut snap) = fixture(Action::RevisePlan)?;
    let op = Operation::new(&r, None, "service");
    let work =
        WorkflowScheduler::advance(&mut snap, recovery::event(&op.pending, op.marker(), None))?;
    let tickets = work
        .into_iter()
        .find_map(|a| match a {
            SchedulerAction::WakeCoordinatorKickoff { draft, .. } => Some(draft),
            _ => None,
        })
        .ok_or("missing revision")?;
    let mut wider = tickets.clone();
    wider[0].owned_paths.push("secrets/**".into());
    assert!(
        WorkflowScheduler::advance(&mut snap, SchedulerEvent::PlanSubmitted { tickets: wider })
            .is_err()
    );
    assert_eq!(snap.state, RunState::Planning);
    WorkflowScheduler::advance(&mut snap, SchedulerEvent::PlanSubmitted { tickets })?;
    assert_eq!(snap.state, RunState::Running);
    Ok(())
}

#[tokio::test]
async fn pending_rejects_replaced_rerun_after_progress() -> Res {
    let dir = tempfile::tempdir()?;
    let hub = HubStore::open(dir.path().join("hub.db")).await?;
    let (binding, request, mut snap) = fixture(Action::Retry)?;
    claim(&hub, &binding).await?;
    let limits = recovery::policy(&binding, &request.context, request.action)?;
    let op = Operation::new(&request, None, "service");
    let original = limits.guard(&binding, &snap, &op.pending)?;
    ledger::issue(&hub, &binding, op.pending.clone(), original.clone()).await?;
    snap.decisions[0].reruns[0].step = "turn-2".into();
    let changed = limits.guard(&binding, &snap, &op.pending)?;
    assert!(
        ledger::issue(&hub, &binding, op.pending.clone(), changed.clone())
            .await
            .is_err()
    );
    assert!(op.reserve(&hub, &binding, &changed, true).await.is_err());
    op.reserve(&hub, &binding, &original, true).await?;
    Ok(())
}

mod choices;
