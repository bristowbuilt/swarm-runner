//! Rebuild the public view from run.db. The Hub transaction owns event numbering,
//! the source checkpoint and projection together, including on restart.
use super::{
    DomainEvent, EngineError, EngineManager, HubStore, Path, RunId, RunSnapshot, RunStore,
};
use crate::execution::{
    Action, C, Cursor, Event, ExecutionEventsReply, ExecutionEventsRequest, ExecutionSnapshotReply,
    ExecutionSnapshotRequest, ExecutionState, Identifier, Pending, Progress,
};
use serde_json::to_value;
use swarm_core::{
    controls::DecisionChoice,
    gates::{DecisionKind, DecisionStatus},
};
use swarm_store::{StoreError, execution::ExecutionRecord};

mod journal;
#[cfg(test)]
mod tests;

const SOURCE: &str = "run.db.events";
const GAP: &str = "run.db.gap";

fn conflict() -> EngineError {
    EngineError::Conflict("inconsistent execution evidence".into())
}

async fn lookup(hub: &HubStore, id: &RunId) -> Result<Option<ExecutionRecord>, EngineError> {
    let id = id.clone();
    Ok(hub.execution_read(move |r| r.by_run(&id)).await?)
}

impl EngineManager {
    /// Refresh after mutations as well as before serving reconnecting readers.
    pub async fn refresh_execution(
        &self,
        context: &C,
        run: &RunId,
    ) -> Result<ExecutionSnapshotReply, EngineError> {
        let record = lookup(self.hub(), run).await?.ok_or_else(conflict)?;
        if record.binding.identity != to_value(context)? {
            return Err(conflict());
        }
        if record.binding.policy["resource"] == "scope" && self.hub().get_run(run).await?.is_none()
        {
            return empty(self.hub(), run).await;
        }
        match self.run_store(run).await {
            Ok(store) => reconcile(&self.options().hub_home, self.hub(), &store, record).await,
            Err(EngineError::NotFound(_))
                if self.hub().get_run(run).await?.is_none()
                    && record.state.projection.is_null() =>
            {
                empty(self.hub(), run).await
            }
            Err(err) => Err(err),
        }
    }

    pub async fn execution_snapshot_v1(
        &self,
        request: &ExecutionSnapshotRequest,
    ) -> Result<ExecutionSnapshotReply, EngineError> {
        self.refresh_execution(&request.context, &request.run_id)
            .await
    }

    pub async fn execution_events_v1(
        &self,
        request: &ExecutionEventsRequest,
    ) -> Result<ExecutionEventsReply, EngineError> {
        let snap = self
            .refresh_execution(&request.context, &request.run_id)
            .await?;
        let record = lookup(self.hub(), &request.run_id)
            .await?
            .ok_or_else(conflict)?;
        let mut page = self.hub().read(&record.binding, request).await?;
        let after = request.after_cursor.get();
        page.gap |= after > snap.cursor.get()
            || record
                .state
                .source_offsets
                .get(GAP)
                .is_some_and(|n| after < *n)
            || (page.events.is_empty() && after < snap.cursor.get());
        for event in &page.events {
            page.gap |= event.kind.as_str() == "gap";
            if !journal::safe(event) {
                return Err(conflict());
            }
        }
        if page.gap {
            page.events.clear();
            page.next_cursor = request.after_cursor;
        }
        Ok(page)
    }
}

pub(crate) async fn publish(
    home: &Path,
    hub: &HubStore,
    store: &RunStore,
    run: &RunId,
) -> Result<(), EngineError> {
    if let Some(record) = lookup(hub, run).await? {
        reconcile(home, hub, store, record).await?;
    }
    Ok(())
}

async fn empty(hub: &HubStore, run: &RunId) -> Result<ExecutionSnapshotReply, EngineError> {
    let leases = hub
        .execution_leases(run, chrono::Utc::now().timestamp_millis())
        .await?;
    for resource in &leases {
        Identifier::try_from(resource.clone()).map_err(|_err| conflict())?;
    }
    Ok(ExecutionSnapshotReply {
        run_id: run.clone(),
        state: ExecutionState::Held,
        cursor: Cursor::try_from(0).map_err(|_err| conflict())?,
        leases,
        decisions: vec![],
        receipt: None,
    })
}

enum Landing {
    Pending,
    BaseMoved,
    Stamped,
    Recovered,
}

async fn landing(
    home: &Path,
    hub: &HubStore,
    s: &RunSnapshot,
    c: &C,
    record: &ExecutionRecord,
) -> Result<Landing, EngineError> {
    let Some(entry) = hub.get_run(&s.run_id).await? else {
        return Ok(Landing::Pending);
    };
    if entry.rigour != s.rigour || entry.base_sha != c.base_sha || entry.repo_id != c.repo_id {
        return Err(conflict());
    }
    if s.delivery_scope.is_some()
        && s.delivery_blocker().is_none()
        && s.state == swarm_core::scheduler::RunState::Completed
    {
        use crate::approved_result::Target;
        let target = crate::approved_result::verify_repository(hub, s, &entry).await?;
        if entry.applied_at_utc.is_none() || !matches!(target, Target::Contains(_)) {
            let repo = hub.get_repo(&s.repo_id).await?.ok_or_else(conflict)?;
            let path = Path::new(&repo.path);
            // This terminal-only check must not enlarge every scheduler future.
            Box::pin(crate::approved_result::check_current_scope(
                home,
                path,
                &record.binding,
            ))
            .await?;
        }
        return Ok(match target {
            Target::AtBase(_) => Landing::Pending,
            Target::Moved => Landing::BaseMoved,
            Target::Contains(_) if entry.applied_at_utc.is_some() => Landing::Stamped,
            Target::Contains(_) => Landing::Recovered,
        });
    }
    if entry.applied_at_utc.is_none() {
        return Ok(Landing::Pending);
    }
    let Some(head) = &s.run_root_head else {
        return Ok(Landing::Pending);
    };
    let Some(repo) = hub.get_repo(&s.repo_id).await? else {
        return Ok(Landing::Pending);
    };
    let path = Path::new(&repo.path);
    let Ok(tip) =
        swarm_git::tree::rev_parse(path, &format!("refs/heads/{}", entry.base_branch)).await
    else {
        return Ok(Landing::Pending);
    };
    if crate::gitx::is_ancestor(path, &c.base_sha, head).await?
        && crate::gitx::is_ancestor(path, head, &tip).await?
    {
        Ok(Landing::Stamped)
    } else {
        Ok(Landing::Pending)
    }
}

pub(crate) fn repairable(card: &swarm_core::gates::DecisionCard) -> bool {
    use swarm_core::scheduler::SchedulerAction;
    !card.reruns.is_empty()
        && card.reruns.iter().all(|r| {
            matches!(
                r.action,
                SchedulerAction::DispatchBuilder { .. }
                    | SchedulerAction::RunBaselineCheck { .. }
                    | SchedulerAction::StartCouncilFixRound { .. }
            )
        })
}

pub(crate) fn pending(s: &RunSnapshot, record: &ExecutionRecord) -> Vec<Pending> {
    let Some(head) = &s.run_root_head else {
        return Vec::new();
    };
    if s.state.is_terminal() {
        return Vec::new();
    }
    let mut result = Vec::new();
    for card in &s.decisions {
        if card.run_id != s.run_id
            || card.status != DecisionStatus::Pending
            || card
                .code_tree_oid
                .as_ref()
                .is_some_and(|tree| Some(tree) != s.code_tree_oid.as_ref())
        {
            continue;
        }
        if record
            .state
            .outcomes
            .contains_key(&format!("decision:{}", card.id))
        {
            continue;
        }
        let recovery = &record.binding.policy["recovery"];
        let candidate = |action| Pending {
            decision_id: card.id.clone(),
            action,
            revision: head.clone(),
            private_only: (!recovery.is_null()).then(|| {
                recovery["private_only"]
                    .as_array()
                    .is_some_and(|list| list.contains(&serde_json::json!(action)))
            }),
            blocker_reason: card
                .gate_id
                .clone()
                .or_else(|| serde_json::json!(card.kind).as_str().map(str::to_owned)),
        };
        for option in &card.options {
            let action = match (card.kind, option.as_str()) {
                (DecisionKind::EnvironmentFault, DecisionChoice::OPTION_RERUN) => {
                    if repairable(card) {
                        result.push(candidate(Action::Repair));
                    }
                    Action::Retry
                }
                (DecisionKind::EnvironmentFault, DecisionChoice::OPTION_REASSIGN) => {
                    Action::Reassign
                }
                (DecisionKind::PlanReview, DecisionChoice::OPTION_REVISE_PLAN) => {
                    Action::RevisePlan
                }
                (DecisionKind::CouncilEscalation, "Grant One More Fix Round") => {
                    Action::ExtraFixRound
                }
                _ => continue,
            };
            result.push(candidate(action));
        }
    }
    if let Some(actions) = record.binding.policy["policy"]["actions"].as_array() {
        result.retain(|p| actions.contains(&serde_json::json!(p.action)));
    }
    result
}

fn validate_formal_evidence(s: &RunSnapshot) -> Result<(), EngineError> {
    use swarm_core::{gates::ProofKind, ports::CheckStatus, scheduler::RunState};
    let Some(target) = &s.formal_proof else {
        return Ok(());
    };
    let proof = s.proofs.iter().rev().find(|p| {
        p.ticket_id.is_none()
            && matches!(&p.kind, ProofKind::ProjectCheck(id) if id == "formal")
            && Some(&p.commit_sha) == s.run_root_head.as_ref()
            && Some(&p.code_tree_oid) == s.code_tree_oid.as_ref()
    });
    // A running check may still be absent or failing. A claimed pass must
    // always identify the approved target, and completion requires that pass.
    if let Some(p) = proof.filter(|p| p.passed || p.status == CheckStatus::Passed) {
        if p.passed
            && p.status == CheckStatus::Passed
            && !p.inherited_from_baseline
            && target.matches_summary(&p.summary)
        {
            return Ok(());
        }
        return Err(conflict());
    }
    if s.state == RunState::Completed {
        return Err(conflict());
    }
    Ok(())
}

async fn reconcile(
    home: &Path,
    hub: &HubStore,
    store: &RunStore,
    mut record: ExecutionRecord,
) -> Result<ExecutionSnapshotReply, EngineError> {
    let c: C = serde_json::from_value(record.binding.identity.clone())?;
    let bound = record
        .binding
        .rigour_binding_or_legacy()
        .map_err(|_err| conflict())?;
    let legacy = record.binding.policy.get("rigour_binding").is_none();
    let run = record.binding.run_id.clone();
    let requirements = record
        .binding
        .policy
        .get("issue_requirements")
        .cloned()
        .map(serde_json::from_value)
        .transpose()?
        .unwrap_or_default();
    loop {
        let offset = record
            .state
            .source_offsets
            .get(SOURCE)
            .copied()
            .unwrap_or_default();
        let (snapshot, high, rows) = store.execution_source(offset).await?;
        let mut s = snapshot.ok_or_else(conflict)?;
        if s.run_id != run || s.repo_id != c.repo_id || high < offset {
            return Err(conflict());
        }
        crate::rigour_floor::check_snapshot(&s, &bound, legacy).map_err(|_err| conflict())?;
        if crate::approved_design::check_snapshot(&s, Some(&record.binding)).is_err() {
            // Preserve visibility into a parked, untrusted checkpoint, but do
            // not expose a decision, projection or receipt that could act on it.
            if s.state == swarm_core::scheduler::RunState::Paused {
                let mut held = empty(hub, &run).await?;
                held.state = serde_json::from_value(to_value(s.state)?)?;
                return Ok(held);
            }
            return Err(conflict());
        }
        validate_formal_evidence(&s)?;
        let mut view = empty(hub, &run).await?;
        view.state = serde_json::from_value(to_value(s.state)?)?;
        view.decisions = pending(&s, &record);
        let target = landing(home, hub, &s, &c, &record).await?;
        let landed = matches!(target, Landing::Stamped | Landing::Recovered);
        view.receipt = if legacy {
            // A resumed legacy snapshot may have an explicit Standard floor.
            s.minimum_rigour = None;
            crate::final_checks::receipt::build(&s, &c.base_sha, landed, &requirements)
        } else {
            crate::final_checks::receipt::build_with_binding(
                &s,
                &c.base_sha,
                landed,
                &requirements,
                Some(&bound),
            )
        };
        if matches!(target, Landing::BaseMoved)
            && let Some(receipt) = &mut view.receipt
        {
            receipt.landing_hold = Some(crate::execution::LandingHold::BaseMoved);
        }
        if matches!(target, Landing::Recovered) {
            // No Git mutation on read. Only reconcile an already-contained
            // commit with complete current evidence for this exact claim.
            let head = s.run_root_head.as_ref().ok_or_else(conflict)?;
            if !view.verified_delivery(&c.base_sha, head) {
                return Err(conflict());
            }
            hub.mark_run_applied(&run, &crate::time::now_utc()).await?;
        }
        let batch = journal::Batch::new(&record, view, rows, offset, high)?;
        let binding = record.binding.clone();
        if let Some(result) = hub
            .execution_write(move |w| batch.commit(w, &record))
            .await?
        {
            return Ok(result);
        }
        record = lookup(hub, &run).await?.ok_or_else(conflict)?;
        if record.binding != binding {
            return Err(conflict());
        }
    }
}

#[cfg(test)]
#[tokio::test]
async fn appended_formal_proof_supersedes_wrong_target() -> Result<(), Box<dyn std::error::Error>> {
    use swarm_core::{
        gates::{ProofKind, ProofRecord},
        ids::{CommitSha, MemberName, RepoId, TreeOid},
        ports::CheckStatus,
        rigour_contract::FormalProofSpec,
        scheduler::RunState,
        types::{BudgetConfig, ModelFamily, Rigour},
    };
    let dir = tempfile::tempdir()?;
    let store = RunStore::open(dir.path().join("run.db")).await?;
    let head = CommitSha::parse(&"b".repeat(40))?;
    let tree = TreeOid::parse(&"c".repeat(40))?;
    let mut s = RunSnapshot::new(
        RepoId::parse("repo")?,
        RunId::parse("run")?,
        Rigour::Formal,
        head.clone(),
        tree.clone(),
        vec![ModelFamily::Claude, ModelFamily::OpenAi],
        vec![],
        BudgetConfig::default(),
    )?;
    s.state = RunState::Completed;
    s.formal_proof = Some(FormalProofSpec::BaseScript {
        script_path: ".swarm/formal/check".into(),
    });
    let mut proof = ProofRecord {
        ticket_id: None,
        kind: ProofKind::ProjectCheck("formal".into()),
        commit_sha: head,
        code_tree_oid: tree,
        actor: MemberName::parse("checker")?,
        passed: true,
        status: CheckStatus::Passed,
        summary: "formal: unrelated: passed".into(),
        output: None,
        duration_ms: 1,
        env_keys: vec![],
        inherited_from_baseline: false,
        created_at_utc: "now".into(),
    };
    s.proofs.push(proof.clone());
    store.save_snapshot(&s).await?;
    assert!(validate_formal_evidence(&store.load_snapshot().await?.ok_or("snapshot")?).is_err());
    proof.summary = "formal: .swarm/formal/check: passed".into();
    s.proofs.push(proof);
    store.save_snapshot(&s).await?;
    validate_formal_evidence(&store.load_snapshot().await?.ok_or("snapshot")?)?;
    Ok(())
}
