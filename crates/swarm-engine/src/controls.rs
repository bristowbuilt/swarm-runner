//! Engine-side handler controls: step re-runs (including uncached forced check re-runs),
//! runtime model reassignment validation & application, and read-side controls summary.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use swarm_checks::{
    CheckCache, CheckRunner, ProjectCheckRegistry, load_effective_config_at_base,
    verify_spec_integrity,
};
use swarm_core::config::EffectiveConfig;
use swarm_core::controls::{
    ModelReassignment, ModelReassignmentInput, ModelTarget, RunControlsView,
};
use swarm_core::gates::ProofKind;
use swarm_core::ids::{CommitSha, DecisionCardId, MemberName, RunId, TicketId, TreeOid};
use swarm_core::ports::{CheckOutcome, CheckStatus, DomainEvent, DriverKind, Fault};
use swarm_core::scheduler::{
    RunSnapshot, RunState, SchedulerAction, SchedulerEvent, WorkflowScheduler,
};
use swarm_core::spec::{SpecRecord, SpecState};
use swarm_git::tree::hash_spec_files;

use crate::context::{RunCtx, hub_actor};
use crate::error::EngineError;
use crate::final_checks;
use crate::flow_build::builder_name;
use crate::manager::EngineManager;
use crate::merge::locked_spec_paths;
use crate::model_controls::{
    effective_member_models, effective_role_models, validate_reassignment,
};
use crate::model_router::resolve_model_choice;
use crate::time::now_utc;

/// Validated input to [`EngineManager::reassign_model`].
#[derive(Debug, Clone)]
pub struct ReassignModelSpec {
    pub target: ModelTarget,
    pub driver: Option<DriverKind>,
    pub provider: String,
    pub model: String,
    pub override_family_rule: bool,
    pub reason: Option<String>,
    pub actor: String,
}

impl EngineManager {
    /// Applies `event` directly to a stored (non-live) run snapshot, reconciles `hub.db`,
    /// and appends resulting domain events.
    pub(crate) async fn advance_stored(
        &self,
        run_id: &RunId,
        event: SchedulerEvent,
    ) -> Result<(), EngineError> {
        let store = self.run_store(run_id).await?;
        let mut snap = store
            .load_snapshot()
            .await?
            .ok_or_else(|| EngineError::NotFound(format!("snapshot of '{run_id}'")))?;
        if snap.state.is_terminal() {
            return Err(EngineError::Conflict(format!(
                "run '{run_id}' is already {}",
                snap.state.as_str()
            )));
        }
        let prev = snap.clone();
        WorkflowScheduler::advance(&mut snap, event)?;
        store.save_snapshot(&snap).await?;
        crate::sync::reconcile(&self.shared.hub, &snap).await?;
        if prev.state != snap.state {
            let ev = DomainEvent::RunStateChanged {
                run_id: run_id.clone(),
                state: snap.state,
            };
            store.append_event(&ev, &now_utc()).await?;
            let _no_subscribers = self.shared.events.send(ev);
        }
        for r in snap
            .model_reassignments
            .iter()
            .skip(prev.model_reassignments.len())
        {
            let ev = DomainEvent::ModelReassigned {
                run_id: run_id.clone(),
                reassignment: r.clone(),
            };
            store.append_event(&ev, &now_utc()).await?;
            let _no_subscribers = self.shared.events.send(ev);
        }
        Ok(())
    }

    /// Explicitly re-runs a previous step (`proof-N` or `turn-N`) using the same re-run record
    /// and scheduler preparation as environment-fault cards.
    pub async fn rerun_step(
        &self,
        run_id: &RunId,
        step_id: &str,
        actor: &str,
    ) -> Result<(), EngineError> {
        let step = step_id.trim();
        if step.is_empty() {
            return Err(EngineError::InvalidInput("step_id is required".to_owned()));
        }
        let event = SchedulerEvent::StepRerunRequested {
            step_id: step.to_owned(),
            actor: actor.to_owned(),
        };
        self.submit(run_id, event).await
    }

    /// Reassigns a role or named member to another model for the rest of the run, enforcing
    /// cross-family separation rules unless `spec.override_family_rule` is set (owner-only).
    pub async fn reassign_model(
        &self,
        run_id: &RunId,
        spec: ReassignModelSpec,
    ) -> Result<ModelReassignment, EngineError> {
        let snap = self.snapshot(run_id).await?;
        if snap.state.is_terminal() {
            return Err(EngineError::Conflict(format!(
                "run '{run_id}' is already {}",
                snap.state.as_str()
            )));
        }
        let (config, available) = self.effective_config_and_drivers(run_id).await?;
        let members = self.list_members(run_id).await?;
        let blinded = is_blind_target(&snap, &members, &spec.target);
        let choice = resolve_model_choice(
            &config,
            &available,
            spec.driver,
            &spec.provider,
            &spec.model,
            blinded,
        )?;
        let family_rule_override = validate_reassignment(
            &config,
            &available,
            &snap,
            &members,
            &spec.target,
            &choice,
            spec.override_family_rule,
        )?;
        let reassignment = ModelReassignment {
            target: spec.target,
            driver: choice.driver,
            provider: choice.provider,
            model: choice.model,
            family: choice.family,
            family_rule_override,
            actor: spec.actor,
            reason: spec.reason,
            created_at_utc: now_utc(),
        };
        self.advance(
            run_id,
            SchedulerEvent::ModelReassigned(reassignment.clone()),
        )
        .await?;
        Ok(reassignment)
    }

    /// Resolves and validates a model reassignment attached to a `ResolveDecision` call on an
    /// environment-fault card.
    pub(crate) async fn prepare_decision_reassignment(
        &self,
        run_id: &RunId,
        card_id: &DecisionCardId,
        input: ModelReassignmentInput,
    ) -> Result<ModelReassignment, EngineError> {
        let snap = self.snapshot(run_id).await?;
        let target = match input.target {
            Some(t) => t,
            None => self.infer_card_turn_target(run_id, &snap, card_id).await?,
        };
        let (config, available) = self.effective_config_and_drivers(run_id).await?;
        let members = self.list_members(run_id).await?;
        let blinded = is_blind_target(&snap, &members, &target);
        let choice = resolve_model_choice(
            &config,
            &available,
            input.driver,
            &input.provider,
            &input.model,
            blinded,
        )?;
        let family_rule_override = validate_reassignment(
            &config,
            &available,
            &snap,
            &members,
            &target,
            &choice,
            input.override_family_rule,
        )?;
        Ok(ModelReassignment {
            target,
            driver: choice.driver,
            provider: choice.provider,
            model: choice.model,
            family: choice.family,
            family_rule_override,
            actor: "owner".to_owned(),
            reason: input.reason,
            created_at_utc: now_utc(),
        })
    }

    async fn infer_card_turn_target(
        &self,
        run_id: &RunId,
        snap: &RunSnapshot,
        card_id: &DecisionCardId,
    ) -> Result<ModelTarget, EngineError> {
        let card = snap
            .decisions
            .iter()
            .find(|c| &c.id == card_id)
            .ok_or_else(|| EngineError::NotFound(format!("decision card '{card_id}'")))?;
        let mut members: Vec<MemberName> = Vec::new();
        for rerun in &card.reruns {
            if let SchedulerAction::StartBlindCouncil { judges, .. } = &rerun.action {
                for (j, _) in judges {
                    if !members.contains(j) {
                        members.push(j.clone());
                    }
                }
                continue;
            }
            if let Some(id) = rerun
                .step
                .strip_prefix("turn-")
                .and_then(|n| n.parse::<i64>().ok())
                && let Some(row) = self.get_turn_usage(run_id, id).await?
                && !members.contains(&row.member)
            {
                members.push(row.member);
            }
        }
        match members.as_slice() {
            [only] => Ok(ModelTarget::Member(only.clone())),
            [] => Err(EngineError::InvalidInput(format!(
                "decision card '{card_id}' has no agent turn to reassign"
            ))),
            _ => Err(EngineError::InvalidInput(format!(
                "decision card '{card_id}' covers multiple members ({members:?}); pass target explicitly"
            ))),
        }
    }

    /// Read-side controls state for `run_id` (active models, reassignments, waived checks,
    /// reduced councils), working for both live and stored runs.
    pub async fn controls_view(&self, run_id: &RunId) -> Result<RunControlsView, EngineError> {
        let snap = self.snapshot(run_id).await?;
        let members = self.list_members(run_id).await?;
        let (config, available) = self
            .effective_config_and_drivers(run_id)
            .await
            .unwrap_or_else(|_| (EffectiveConfig::default(), Vec::new()));
        let role_models = effective_role_models(&config, &available, &snap.model_reassignments);
        let member_models =
            effective_member_models(&config, &available, &members, &snap.model_reassignments);
        let mut reduced_councils = snap.reduced_councils.clone();
        if let Some(round) = &snap.council
            && let Some(rec) = round.reduced_record()
            && !reduced_councils.iter().any(|r| r.round_id == rec.round_id)
        {
            reduced_councils.push(rec);
        }
        Ok(RunControlsView {
            role_models,
            member_models,
            model_reassignments: snap.model_reassignments.clone(),
            waived_checks: snap.waived_checks(),
            reduced_councils,
        })
    }

    async fn effective_config_and_drivers(
        &self,
        run_id: &RunId,
    ) -> Result<(EffectiveConfig, Vec<DriverKind>), EngineError> {
        if let Ok(ctx) = self.live(run_id).await {
            return Ok((ctx.config.clone(), ctx.available.clone()));
        }
        let entry = self.run_entry(run_id).await?;
        let repo = self.repo(&entry.repo_id).await?;
        let global = self
            .shared
            .opts
            .global_config_path
            .clone()
            .unwrap_or_else(|| self.shared.opts.hub_home.join("config.toml"));
        let config =
            load_effective_config_at_base(Some(&global), Path::new(&repo.path), &entry.base_sha)
                .await?;
        let available = match &self.shared.opts.available_drivers {
            Some(list) => list.clone(),
            None => tokio::task::spawn_blocking(swarm_drivers::providers::discover_providers)
                .await
                .map_err(|e| EngineError::Preflight(format!("provider probe failed: {e}")))?
                .into_iter()
                .filter(|p| p.available)
                .map(|p| p.driver)
                .collect(),
        };
        Ok((config, available))
    }
}

fn is_blind_target(
    snap: &RunSnapshot,
    members: &[swarm_core::types::MemberRecord],
    target: &ModelTarget,
) -> bool {
    match target {
        ModelTarget::Role(_) => false,
        ModelTarget::Member(member) => {
            snap.council
                .as_ref()
                .is_some_and(|c| c.expected_judges.iter().any(|(m, _)| m == member))
                || members.iter().any(|m| &m.name == member && m.blinded)
                || member.as_str().starts_with("judge-")
        }
    }
}

fn uncached_runner(ctx: &RunCtx) -> Result<CheckRunner, EngineError> {
    let mut registry = ProjectCheckRegistry::new();
    for id in ctx.shared.project_checks.ids() {
        if let Some(check) = ctx.shared.project_checks.get(id) {
            registry.register(check)?;
        }
    }
    let runner = CheckRunner::new(
        ctx.checks.jigs().clone(),
        registry,
        ctx.checks.limiter().clone(),
        Arc::new(CheckCache::new()),
    );
    Ok(if ctx.shared.opts.check_timeout.is_zero() {
        runner
    } else {
        runner.with_default_timeout(ctx.shared.opts.check_timeout)
    })
}

/// Runs a ticket fast check without hitting the shared check cache (for explicit `RerunStep`).
pub(crate) async fn run_uncached_fast_check(
    ctx: &Arc<RunCtx>,
    ticket_id: &TicketId,
    commit: &CommitSha,
) -> Result<(), EngineError> {
    let worktree = ctx.ticket_worktree(ticket_id, Some(commit)).await?;
    let check = ctx.check_ctx(&worktree, commit).await?;
    let runner = uncached_runner(ctx)?;
    let outcome = runner.run_fast_check(&check).await?;
    if outcome.status.fault() == Some(Fault::Work) {
        let detail = outcome.output_excerpt.as_deref().unwrap_or("");
        let body = format!("fast check failed: {}\n{detail}", outcome.summary);
        ctx.feedback(builder_name(ticket_id)?.as_str(), &body).await;
    }
    ctx.send(SchedulerEvent::FastCheckCompleted {
        ticket_id: ticket_id.clone(),
        commit_sha: commit.clone(),
        code_tree_oid: outcome.code_tree_oid,
        actor: hub_actor()?,
        status: outcome.status,
        summary: outcome.summary,
        output: outcome.output_excerpt,
        duration_ms: outcome.duration_ms,
        env_keys: outcome.env_keys,
        timestamp_utc: now_utc(),
    });
    Ok(())
}

/// Force-runs one final check uncached (explicit `RerunStep`), submits its `FinalCheckCompleted`,
/// and if it passes while still in `FinalVerification`, runs any remaining unsatisfied checks.
pub(crate) async fn rerun_final_check(
    ctx: &Arc<RunCtx>,
    head: &CommitSha,
    tree: &TreeOid,
    required_project_checks: &[String],
    kind: &ProofKind,
) -> Result<(), EngineError> {
    let worktree = ctx.workspaces.run_root_path().to_path_buf();
    let check = ctx.check_ctx(&worktree, head).await?;
    if &check.code_tree_oid != tree {
        return Ok(());
    }
    let runner = uncached_runner(ctx)?;
    let outcome = match kind {
        ProofKind::FullCheck => runner.run_full_check(&check).await?,
        ProofKind::ProjectCheck(id) => runner.run_project_check(&check, id).await?,
        ProofKind::SpecTests => {
            run_uncached_spec_tests(ctx, &runner, &check, &worktree, head).await?
        }
        _ => return final_checks::run(ctx, head, tree, required_project_checks).await,
    };
    let passed = outcome.status == CheckStatus::Passed;
    ctx.submit(SchedulerEvent::FinalCheckCompleted {
        kind: outcome.kind,
        commit_sha: outcome.commit_sha,
        new_run_root_head: outcome.artifact_commit,
        code_tree_oid: outcome.code_tree_oid,
        actor: hub_actor()?,
        status: outcome.status,
        summary: outcome.summary,
        output: outcome.output_excerpt,
        duration_ms: outcome.duration_ms,
        env_keys: outcome.env_keys,
        timestamp_utc: now_utc(),
    })
    .await?;
    if passed && ctx.snap().stage() == RunState::FinalVerification {
        let head = ctx.snap().run_root_head.unwrap_or_else(|| head.clone());
        final_checks::run(ctx, &head, tree, required_project_checks).await?;
    }
    Ok(())
}

async fn run_uncached_spec_tests(
    ctx: &RunCtx,
    runner: &CheckRunner,
    check: &swarm_checks::CheckContext,
    worktree: &Path,
    head: &CommitSha,
) -> Result<CheckOutcome, EngineError> {
    let snap = ctx.snap();
    let specs: Vec<SpecRecord> = snap
        .specs
        .iter()
        .filter(|s| s.state == SpecState::Locked)
        .cloned()
        .collect();
    let paths = locked_spec_paths(&snap);
    let hashes: BTreeMap<String, String> = hash_spec_files(ctx.repo_path(), head.as_str(), &paths)
        .await?
        .into_iter()
        .map(|(path, oid)| (path, String::from(oid)))
        .collect();
    let mut cmds: Vec<Vec<String>> = Vec::new();
    for spec in &specs {
        for cmd in ctx.spec_test_commands(worktree, &spec.test_paths)? {
            if !cmds.contains(&cmd) {
                cmds.push(cmd);
            }
        }
    }
    if cmds.is_empty() || verify_spec_integrity(&specs, &hashes).is_err() {
        let cmd = ctx.spec_test_command()?;
        return Ok(runner
            .run_spec_tests(check, &specs, &hashes, cmd, 0)
            .await?);
    }
    let mut worst = CheckStatus::Passed;
    let mut duration_ms = 0u64;
    let (mut summaries, mut excerpts, mut env_keys) = (Vec::new(), Vec::new(), Vec::new());
    for cmd in &cmds {
        let out = runner
            .run_spec_tests(check, &specs, &hashes, cmd, 0)
            .await?;
        worst = worst.worst(out.status);
        duration_ms = duration_ms.saturating_add(out.duration_ms);
        summaries.push(out.summary);
        excerpts.extend(out.output_excerpt);
        if env_keys.is_empty() {
            env_keys = out.env_keys;
        }
        if out.status != CheckStatus::Passed {
            break;
        }
    }
    Ok(CheckOutcome {
        kind: ProofKind::SpecTests,
        commit_sha: check.commit_sha.clone(),
        code_tree_oid: check.code_tree_oid.clone(),
        status: worst,
        summary: summaries.join("; "),
        output_excerpt: (!excerpts.is_empty()).then(|| excerpts.join("\n")),
        duration_ms,
        env_keys,
        artifact_commit: None,
    })
}
