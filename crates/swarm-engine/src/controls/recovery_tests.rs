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

pub(super) fn fixture(action: Action) -> Res<(Binding, RecoverRunRequest, RunSnapshot)> {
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

pub(super) async fn claim(hub: &HubStore, b: &Binding) -> Res {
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

use crate::execution::{
    Admission, AdmissionPermit, AdmitRunRequest, Call, Decisions as _, Pending, ResourceLifecycle,
};
use crate::{EngineError, EngineManager, EngineOptions};
use std::{fs, sync::Arc};
use swarm_core::ids::{CommitSha, DecisionCardId};
use swarm_core::rigour_contract::{BoundRigourMetadata, FormalProofSpec};

const PF: &str = r#"{"kind":"tla_pair","tla_path":".swarm/formal/Model.tla","cfg_path":".swarm/formal/Model.cfg"}"#;
const REPO_SEED: &str = "mkdir -p ../hub .swarm/jigs/sh .swarm/formal && printf '[project]\\njigs=[\"sh\"]\\nrigour=\"standard\"\\n' > .swarm.toml && printf '#!/bin/sh\\nexit 0\\n' > .swarm/jigs/sh/check && printf '#!/bin/sh\\nexit 0\\n' > ../fake-tlc && chmod +x ../fake-tlc && printf '[sandbox]\\nmode=\"off\"\\n[models.default]\\ndriver=\"claude_cli\"\\nprovider=\"anthropic\"\\nmodel=\"claude-sonnet\"\\n[models.roles.verifier]\\ndriver=\"acp\"\\nprovider=\"antigravity\"\\nmodel=\"gemini-pro\"\\n' > ../hub/config.toml && printf -- '---- MODULE Model ----\\n====\\n' > .swarm/formal/Model.tla && printf 'INIT Init\\n' > .swarm/formal/Model.cfg && git init -b main -q && git add -A && git -c user.name=T -c user.email=t@e commit -qm t && git rev-parse HEAD";

fn formal_fixture(apr: &str) -> Res<(Binding, RecoverRunRequest, RunSnapshot)> {
    let (mut b, r, mut s) = fixture(Action::Retry)?;
    let pf: serde_json::Value = serde_json::from_str(PF)?;
    let bound: BoundRigourMetadata = serde_json::from_value(
        json!({"minimum_rigour":"formal","actual_rigour":"formal","approval_ref":apr,"design_revision":"rev-1","formal_proof":pf}),
    )?;
    b.policy = json!({"resource":"scope","recovery":b.policy["recovery"],"policy":{"actions":[Action::Retry,Action::Repair],"max_retries":2,"policy_version":"v1","max_concurrent":2,"minimum_rigour":"formal","formal_proof":pf,"default_approval_ref":apr,"require_approval_ref":true}});
    b.set_rigour_binding(&bound)?;
    (s.rigour, s.minimum_rigour) = (Rigour::Formal, Some(Rigour::Formal));
    (s.approval_ref, s.formal_proof) = (bound.approval_ref, bound.formal_proof);
    Ok((b, r, s))
}

struct LiveGuard<'a>(&'a EngineManager);
impl Admission for LiveGuard<'_> {
    fn reserve<'a>(
        &'a self,
        _: &'a AuthenticatedScope,
        _: &'a AdmitRunRequest,
    ) -> Call<'a, AdmissionPermit> {
        Box::pin(async { Err(EngineError::Conflict("unused".into())) })
    }
    fn revalidate<'a>(&'a self, p: &'a AdmissionPermit) -> Call<'a, ()> {
        self.0.prepare(p)
    }
    fn release<'a>(&'a self, p: &'a AdmissionPermit) -> Call<'a, ()> {
        self.0.cleanup(p)
    }
}

async fn wait_paused(
    eng: &EngineManager,
    b: &Binding,
    prev: Option<&DecisionCardId>,
    issue: bool,
) -> Res<(DecisionCardId, CommitSha)> {
    for _ in 0..500 {
        let s = eng.snapshot(&b.run_id).await?;
        if s.state == RunState::Paused
            && let Some(c) = s.pending_card().filter(|c| prev.is_none_or(|o| &c.id != o))
        {
            let (id, rev) = (c.id.clone(), s.run_root_head.ok_or("head")?);
            if issue {
                eng.issue(
                    b,
                    serde_json::from_value::<Pending>(
                        json!({"decision_id":id,"action":"retry","revision":rev}),
                    )?,
                )
                .await?;
            }
            return Ok((id, rev));
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    Err("timeout".into())
}

async fn start_live_recovery(
    formal: bool,
) -> Res<(
    tempfile::TempDir,
    EngineManager,
    Arc<swarm_drivers::MockDriverExecutor>,
    Binding,
    serde_json::Value,
)> {
    let dir = tempfile::tempdir()?;
    let (home, rp) = (dir.path().join("hub"), dir.path().join("repo"));
    fs::create_dir_all(&rp)?;
    let out = std::process::Command::new("sh")
        .args(["-c", REPO_SEED])
        .current_dir(&rp)
        .output()?;
    let sha = String::from_utf8(out.stdout)?.trim().to_owned();
    let tc = swarm_checks::FormalToolchain {
        tlc: Some(dir.path().join("fake-tlc")),
        ..Default::default()
    };
    let mut checks = swarm_checks::ProjectCheckRegistry::new();
    checks.register(Arc::new(swarm_checks::FormalCheck::with_toolchain(tc)))?;
    let mut opts = EngineOptions::new(&home);
    (opts.available_drivers, opts.resume_runs) =
        (Some(vec![DriverKind::ClaudeCli, DriverKind::Acp]), false);
    opts.spec_test_command = Some(vec!["sh".into(), "-c".into(), "exit 0".into()]);
    opts.mcp_bridge_command = Some(vec!["/bin/false".into()]);
    let driver = Arc::new(swarm_drivers::MockDriverExecutor::with_handler(|_| {
        let mut o = swarm_drivers::MockDriverExecutor::quota_exhausted();
        o.usage.cost_usd = Some(0.01);
        Ok(o)
    }));
    let drv = Arc::clone(&driver) as Arc<dyn swarm_drivers::DriverExecutor>;
    let eng = EngineManager::open(opts, drv, checks).await?;
    let repo = eng.register_repo(&rp, None).await?;
    let pf: serde_json::Value = serde_json::from_str(PF)?;
    let mut policy =
        json!({"policy_version":"v1","max_retries":2,"actions":["retry"],"max_concurrent":4});
    let mut approvals = json!({});
    if formal {
        policy = json!({"policy_version":"v1","max_retries":2,"minimum_rigour":"formal","formal_proof":pf,"default_approval_ref":"apr-1","require_approval_ref":true,"actions":["retry"],"max_concurrent":4});
        approvals = json!({"apr-1":{"approval_ref":"apr-1","repo_id":repo.id.as_str(),"workspace_id":"ws","policy_version":"v1","base_sha":sha,"design_revision":"rev-1","design_floor":"formal","formal_proof":pf,"active":true,"require_approval_ref":true}});
    }
    let rec = json!({"models":["anthropic/claude-sonnet","antigravity/gemini-pro"],"owned_paths":["src/**"],"max_cost_usd":10.0,"direct_principal":"service","private_inbound":"dm-in","private_outbound":"dm-out","reassign_to":null});
    #[cfg(unix)]
    let mid = {
        use std::os::unix::fs::MetadataExt as _;
        let m = rp.metadata()?;
        (m.dev(), m.ino())
    };
    #[cfg(not(unix))]
    let mid = (0_u64, 0_u64);
    let bundle = json!({"policy":policy,"slots":{"provider":1,"xcode":0,"simulator":0},"paths":["."],"mount":rp,"mount_identity":mid,"max_cost_usd":10.0,"large_build":false,"prerequisites":[],"recovery":rec});
    let rcfg = json!({"capacity":{"xcode":4,"simulator":4,"provider":4},"repos":{repo.id.as_str():bundle},"approvals":approvals});
    fs::write(home.join("resources.json"), serde_json::to_vec(&rcfg)?)?;
    let v = json!({"workspace_id":"ws","repo_id":repo.id.as_str(),"issue_uuid":"71a29442-b59a-4508-99cf-0865702f6301","brief_revision":"rev","base_sha":sha,"attempt":1,"correlation_id":"corr","policy_version":"v1"});
    let run_id = RunId::parse(if formal { "run-formal" } else { "run-legacy" })?;
    let mut b: Binding = serde_json::from_value(
        json!({"claim_key":format!("claim-{run_id}"),"run_id":run_id,"identity":v,"policy":{"resource":"scope","policy":policy,"prerequisites":bundle,"recovery":rec}}),
    )?;
    if formal {
        b.set_rigour_binding(&serde_json::from_value::<BoundRigourMetadata>(json!({"minimum_rigour":"formal","actual_rigour":"formal","approval_ref":"apr-1","design_revision":"rev-1","formal_proof":pf}))?)?;
    }
    claim(&eng.shared.hub, &b).await?;
    let permit = AdmissionPermit {
        binding: b.clone(),
        context: serde_json::from_value(v.clone())?,
        policy: serde_json::from_value(policy)?,
        reservation: eng.reserve_resources(&b).await?,
    };
    let rigour = [Rigour::Standard, Rigour::Formal][usize::from(formal)];
    let spec = crate::launch::LaunchSpec {
        repo_id: repo.id.clone(),
        title: "t".into(),
        goal: "g".into(),
        rigour,
        max_cost_usd: Some(10.0),
        opt_in_flags: std::collections::BTreeSet::new(),
        models: None,
    };
    let req = crate::launch::LaunchRequest {
        replacement: None,
        repo,
        cli_override_reason: None,
        actor: Actor::Agent,
        spec,
    };
    let rt = crate::launch::launch(&eng.shared, req, Some((&permit, &LiveGuard(&eng)))).await?;
    eng.runs.lock().await.insert(run_id, rt);
    Ok((dir, eng, driver, b, v))
}

async fn verify_live_recovery(formal: bool) -> Res {
    let (_dir, eng, driver, b, mut v) = start_live_recovery(formal).await?;
    let run_id = b.run_id.clone();
    let (c1, rev1) = wait_paused(&eng, &b, None, true).await?;
    let b_chk = b.clone();
    let pending = eng
        .hub()
        .execution_read(move |rd| rd.checked(&b_chk))
        .await?
        .pending;
    let issued = serde_json::to_string(&pending)?;
    assert!(!formal || (issued.contains("formal") && issued.contains("apr-1")));
    let ctx_c: crate::execution::C = serde_json::from_value(v.clone())?;
    let direct = AuthenticatedScope {
        workspace_id: ctx_c.workspace_id,
        repo_id: ctx_c.repo_id,
        actions: vec![Action::Retry],
        principal: "service".into(),
    };
    let private = AuthenticatedScope {
        principal: "dm-in".into(),
        ..direct.clone()
    };
    (v["run_id"], v["action"]) = (json!(run_id), json!("retry"));
    let mk_req = |id: &str, c: &DecisionCardId, rv: &CommitSha| -> Res<RecoverRunRequest> {
        let mut r = v.clone();
        (r["request_id"], r["decision_id"], r["revision"]) = (json!(id), json!(c), json!(rv));
        Ok(serde_json::from_value(r)?)
    };
    let mk_relay =
        |id: &str, c: &DecisionCardId, rv: &CommitSha, dref: &str| -> Res<RelayDecisionRequest> {
            let mut r = json!(mk_req(id, c, rv)?);
            (r["approved"], r["decision_ref"]) = (json!(true), json!(dref));
            Ok(serde_json::from_value(r)?)
        };
    let recover1 = mk_req("11111111-1111-4111-8111-111111111111", &c1, &rev1)?;
    let relay1 = mk_relay("22222222-2222-4222-8222-222222222222", &c1, &rev1, "dm-bad")?;
    let ctx = eng.live(&run_id).await?;
    let saved = ctx.snap();
    if formal {
        let rpath = eng.shared.opts.hub_home.join("resources.json");
        let orig = fs::read(&rpath)?;
        let mut revoked: serde_json::Value = serde_json::from_slice(&orig)?;
        revoked["approvals"]["apr-1"]["active"] = json!(false);
        fs::write(&rpath, serde_json::to_vec(&revoked)?)?;
        assert!(eng.recover_run_v1(&direct, &recover1).await.is_err());
        assert!(eng.relay_decision_v1(&private, &relay1).await.is_err());
        fs::write(&rpath, orig)?;
        for (rg, drop_apr) in [(Rigour::Standard, false), (Rigour::Formal, true)] {
            let mut bad = saved.clone();
            bad.rigour = rg;
            if drop_apr {
                bad.approval_ref = None;
            }
            *ctx.snapshot.write().map_err(|e| e.to_string())? = bad;
            assert!(eng.recover_run_v1(&direct, &recover1).await.is_err());
            assert!(eng.relay_decision_v1(&private, &relay1).await.is_err());
        }
    } else {
        let mut down = saved.clone();
        down.rigour = Rigour::Fast;
        *ctx.snapshot.write().map_err(|e| e.to_string())? = down;
        assert!(b.policy.get("rigour_binding").is_none());
        assert!(eng.recover_run_v1(&direct, &recover1).await.is_err());
    }
    *ctx.snapshot.write().map_err(|e| e.to_string())? = saved;
    assert_eq!(driver.requests().len(), 1);
    let r1 = eng.recover_run_v1(&direct, &recover1).await?;
    let fenced = eng.hub().scoped_owner(run_id.clone()).await?.is_some();
    assert!(r1.run_id == run_id && fenced && eng.recover_run_v1(&direct, &recover1).await? == r1);
    let (c2, rev2) = wait_paused(&eng, &b, Some(&c1), formal).await?;
    assert_eq!(driver.requests().len(), 2);
    if formal {
        let relay2 = mk_relay("33333333-3333-4333-8333-333333333333", &c2, &rev2, "dm-ok")?;
        let r2 = eng.relay_decision_v1(&private, &relay2).await?;
        assert!(r2.run_id == run_id && eng.relay_decision_v1(&private, &relay2).await? == r2);
        wait_paused(&eng, &b, Some(&c2), false).await?;
        assert!(driver.requests().len() == 3 && eng.hub().scoped_owner(run_id).await?.is_some());
    }
    eng.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn formal_recovery_enforces_bound_rigour_and_preserves_replay_and_fences() -> Res {
    Box::pin(verify_live_recovery(true)).await?;
    let (b, r, s) = formal_fixture("apr-1")?;
    let (b2, r2, s2) = formal_fixture("apr-2")?;
    let (sb, sr, ss) = fixture(Action::Retry)?;
    let limits = recovery::policy(&b, &r.context, Action::Retry)?;
    let op = Operation::new(&r, None, "service");
    let guard = limits.guard(&b, &s, &op.pending)?;
    let gstr = serde_json::to_string(&guard)?;
    assert!(limits.within(&s) && gstr.contains("formal") && gstr.contains("apr-1"));
    for (ob, or, os) in [(&b2, &r2, &s2), (&sb, &sr, &ss)] {
        assert_ne!(
            guard,
            recovery::policy(ob, &or.context, Action::Retry)?.guard(ob, os, &op.pending)?
        );
    }
    let mut missing = b.clone();
    missing
        .policy
        .as_object_mut()
        .ok_or("obj")?
        .remove("rigour_binding");
    assert!(recovery::policy(&missing, &r.context, Action::Retry).is_err());
    for v in [
        json!(null),
        json!({"minimum_rigour":"standard","actual_rigour":"standard"}),
        json!({"minimum_rigour":"formal","actual_rigour":"standard","approval_ref":"apr-1","design_revision":"rev-1"}),
    ] {
        let mut bad = b.clone();
        bad.policy["rigour_binding"] = v;
        assert!(recovery::policy(&bad, &r.context, Action::Retry).is_err());
    }
    assert!(limits.guard(&b2, &s, &op.pending).is_err());
    let alt: FormalProofSpec =
        serde_json::from_value(json!({"kind":"base_script","script_path":".swarm/formal/check"}))?;
    for idx in 0..7 {
        let mut bad = s.clone();
        match idx {
            0 => bad.rigour = Rigour::Standard,
            1 => bad.minimum_rigour = Some(Rigour::Standard),
            2 => bad.minimum_rigour = None,
            3 => bad.approval_ref = None,
            4 => bad.approval_ref = Some("apr-2".to_owned().try_into()?),
            5 => bad.formal_proof = None,
            _ => bad.formal_proof = Some(alt.clone()),
        }
        assert!(!limits.within(&bad) && limits.guard(&b, &bad, &op.pending).is_err());
    }
    let dir = tempfile::tempdir()?;
    let hub = HubStore::open(dir.path().join("hub.db")).await?;
    claim(&hub, &b).await?;
    let mut down = s;
    (down.state, down.pause_reason, down.rigour) = (RunState::Running, None, Rigour::Standard);
    down.decisions.clear();
    assert!(
        !ledger::permit_supervisor_retry(&hub, &down, "openai/gpt", FailureClass::Transient)
            .await?
    );
    Ok(())
}

#[tokio::test]
async fn legacy_standard_scoped_binding_recovers_as_standard_and_rejects_downgrade() -> Res {
    Box::pin(verify_live_recovery(false)).await?;
    let (b, r, s) = fixture(Action::Retry)?;
    let limits = recovery::policy(&b, &r.context, Action::Retry)?;
    let op = Operation::new(&r, None, "service");
    let mut with_floor = s.clone();
    with_floor.minimum_rigour = Some(Rigour::Standard);
    assert!(b.policy.get("rigour_binding").is_none());
    assert!(limits.within(&s) && limits.within(&with_floor));
    limits.guard(&b, &s, &op.pending)?;
    limits.guard(&b, &with_floor, &op.pending)?;
    for idx in 0..4 {
        let mut bad = s.clone();
        match idx {
            0 => bad.rigour = Rigour::Fast,
            1 => bad.minimum_rigour = Some(Rigour::Fast),
            2 => bad.rigour = Rigour::Formal,
            _ => bad.approval_ref = Some("apr-1".to_owned().try_into()?),
        }
        assert!(!limits.within(&bad) && limits.guard(&b, &bad, &op.pending).is_err());
    }
    Ok(())
}
