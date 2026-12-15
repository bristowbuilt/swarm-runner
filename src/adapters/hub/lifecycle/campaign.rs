use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::Utc;
use tokio::sync::watch;
use uuid::Uuid;

use crate::adapters::broker::{BrokerError, SwarmBroker};
use crate::adapters::config::load_or_detect_project_config;
use crate::adapters::drivers::TurnExecutor;
use crate::adapters::git;
use crate::adapters::hub::SwarmHub;
use crate::adapters::hub::store::AdvisorStore;
use crate::adapters::hub::types::{
    ActiveSwarm, HubError, HubEvent, RegisteredRepo, RunRecord, truncate_chars,
};
use crate::adapters::worktree_cache;
use crate::core::advisor::{BriefProposal, BriefStatus, validate_brief_proposal};
use crate::core::campaign::{
    CampaignTicket, MAX_CAMPAIGN_TICKETS, MIN_CAMPAIGN_TICKETS, ValidatedCampaign,
    validate_and_build_campaign,
};
use crate::core::check_mode::{
    RepoCheckoutState, RunRootIsolationDecision, RunRootIsolationInput, decide_run_root_isolation,
    is_swarm_internal_path,
};
use crate::core::error::CoreError;
use crate::core::github::build_swarm_pr_branch;
use crate::core::linear::SwarmLifecycleEvent;
use crate::core::types::{
    CampaignTrack, CampaignTrackStatus, MemberName, PlanGoal, PlanThread, ProofTier, SwarmPlan,
};

impl<E: TurnExecutor + 'static> SwarmHub<E> {
    /// Launches a single brief as a Batch of 1 (supporting inline edits to `title`, `goal`, and
    /// `proof_tier`). Enforces at most 1 active swarm per repo while allowing unlimited concurrent repos.
    pub fn launch_brief(
        self: &Arc<Self>,
        repo_id: &str,
        brief_id: &str,
        title_override: Option<String>,
        goal_override: Option<String>,
        proof_tier_override: Option<ProofTier>,
    ) -> Result<RunRecord, HubError> {
        self.launch_brief_with_overrides(
            repo_id,
            brief_id,
            title_override,
            goal_override,
            proof_tier_override,
            &crate::core::jev::LaunchOverrides::default(),
        )
    }

    /// Launches a single brief as a Batch of 1 while forwarding explicit C0 [`crate::core::jev::LaunchOverrides`]
    /// (`council`, `no_jev`, `benchmark`, etc.) into `classify_and_apply_launch_blocking` BEFORE
    /// any external Jev request is issued or the coordinator starts its first turn.
    pub fn launch_brief_with_overrides(
        self: &Arc<Self>,
        repo_id: &str,
        brief_id: &str,
        title_override: Option<String>,
        goal_override: Option<String>,
        proof_tier_override: Option<ProofTier>,
        extra_overrides: &crate::core::jev::LaunchOverrides,
    ) -> Result<RunRecord, HubError> {
        let (repo, store) = self.open_store(repo_id)?;
        let active_guard = self.acquire_launch_slot(repo_id, &repo.name)?;
        let mut brief = store.get_brief_proposal(brief_id)?;
        if brief.status != BriefStatus::Pending {
            return Err(HubError::Core(CoreError::InvalidConfig(format!(
                "brief '{}' is not pending (status: {:?})",
                brief.id, brief.status
            ))));
        }
        if let Some(title) = title_override.filter(|s| !s.trim().is_empty()) {
            title.trim().clone_into(&mut brief.title);
        }
        if let Some(goal) = goal_override.filter(|s| !s.trim().is_empty()) {
            goal.trim().clone_into(&mut brief.goal);
        }
        if let Some(proof_tier) = proof_tier_override {
            brief.proof_tier = proof_tier;
        }
        validate_brief_proposal(&brief.title, &brief.goal)?;

        let briefs = [brief];
        let campaign = validate_and_build_campaign(&briefs, None, &BTreeMap::new())?;
        self.finish_campaign_launch_with_overrides(
            repo_id,
            &repo,
            &store,
            active_guard,
            &briefs,
            &campaign,
            extra_overrides,
        )
    }

    /// Launches a validated Batch campaign atomically from 1..=16 pending brief proposals
    /// under a single active swarm run.
    pub fn launch_brief_group(
        self: &Arc<Self>,
        repo_id: &str,
        brief_ids: &[String],
        title_override: Option<String>,
        depends_on: Option<BTreeMap<String, Vec<String>>>,
    ) -> Result<RunRecord, HubError> {
        self.launch_brief_group_with_overrides(
            repo_id,
            brief_ids,
            title_override,
            depends_on,
            &crate::core::jev::LaunchOverrides::default(),
        )
    }

    /// Launches a validated Batch campaign atomically with explicit C0 [`crate::core::jev::LaunchOverrides`]
    /// applied prior to `t=0` Jev classification and coordinator spawn.
    pub fn launch_brief_group_with_overrides(
        self: &Arc<Self>,
        repo_id: &str,
        brief_ids: &[String],
        title_override: Option<String>,
        depends_on: Option<BTreeMap<String, Vec<String>>>,
        extra_overrides: &crate::core::jev::LaunchOverrides,
    ) -> Result<RunRecord, HubError> {
        let (repo, store) = self.open_store(repo_id)?;
        // Hold the active-swarm guard across validation and launch so self-update mutual exclusion
        // and max-1 active swarm per repo are mechanically enforced with zero TOCTOU race.
        let active_guard = self.acquire_launch_slot(repo_id, &repo.name)?;

        let briefs = validate_and_load_campaign_briefs(&store, brief_ids)?;
        let clean_title = title_override.and_then(|s| {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        });
        let deps_map = depends_on.unwrap_or_default();
        let campaign = validate_and_build_campaign(&briefs, clean_title.as_deref(), &deps_map)?;

        self.finish_campaign_launch_with_overrides(
            repo_id,
            &repo,
            &store,
            active_guard,
            &briefs,
            &campaign,
            extra_overrides,
        )
    }

    #[cfg(test)]
    pub(in crate::adapters::hub) fn finish_campaign_launch(
        self: &Arc<Self>,
        repo_id: &str,
        repo: &RegisteredRepo,
        store: &AdvisorStore,
        active_guard: std::sync::MutexGuard<'_, HashMap<String, ActiveSwarm>>,
        briefs: &[BriefProposal],
        campaign: &ValidatedCampaign,
    ) -> Result<RunRecord, HubError> {
        self.finish_campaign_launch_with_overrides(
            repo_id,
            repo,
            store,
            active_guard,
            briefs,
            campaign,
            &crate::core::jev::LaunchOverrides::default(),
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "internal launch pipeline carries active lock guard, validated briefs, campaign, and explicit overrides"
    )]
    fn finish_campaign_launch_with_overrides(
        self: &Arc<Self>,
        repo_id: &str,
        repo: &RegisteredRepo,
        store: &AdvisorStore,
        mut active_guard: std::sync::MutexGuard<'_, HashMap<String, ActiveSwarm>>,
        briefs: &[BriefProposal],
        campaign: &ValidatedCampaign,
        extra_overrides: &crate::core::jev::LaunchOverrides,
    ) -> Result<RunRecord, HubError> {
        if self.is_update_in_progress() {
            return Err(HubError::SelfUpdateConflict(
                "cannot launch or resume a swarm while a self-update is in progress".to_owned(),
            ));
        }
        let run_id = format!(
            "run-{}-{}",
            Utc::now().format("%Y%m%d-%H%M%S"),
            &Uuid::new_v4().to_string()[..4]
        );
        let repo_path = PathBuf::from(&repo.path);
        let run_dir = repo_path.join(".swarm").join("runs").join(&run_id);

        let setup_res: Result<(Arc<SwarmBroker>, String, RunRecord, Vec<BriefProposal>), HubError> =
            prepare_campaign_broker(&PrepareBrokerInput {
                repo_path: &repo_path,
                run_dir: &run_dir,
                hub_home: &self.hub_home,
                run_id: &run_id,
                briefs,
                campaign,
                store,
                extra_overrides,
            });

        let (broker, coord_token, rec, updated_briefs) = setup_res.inspect_err(|_| {
            let _ = fs::remove_dir_all(&run_dir);
        })?;

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        active_guard.insert(
            repo_id.to_owned(),
            ActiveSwarm {
                run_id: rec.run_id.clone(),
                title: rec.title.clone(),
                broker: Arc::clone(&broker),
                shutdown_tx,
                started_at_utc: rec.started_at_utc.clone(),
            },
        );
        drop(active_guard);
        self.apply_cached_provider_catalog(&broker);

        for brief in updated_briefs {
            self.emit(HubEvent::BriefUpdated {
                repo_id: repo_id.to_owned(),
                brief,
            });
        }
        self.emit(HubEvent::SwarmStatusChanged {
            repo_id: repo_id.to_owned(),
            run_id: rec.run_id.clone(),
            status: "running".to_owned(),
        });
        self.emit(HubEvent::ReposUpdated);

        self.spawn_swarm_lifecycle(
            repo_id.to_owned(),
            repo_path,
            rec.clone(),
            broker,
            coord_token,
            shutdown_rx,
            false,
        );
        let brief_ids: Vec<String> = briefs.iter().map(|b| b.id.clone()).collect();
        spawn_linear_launch_sync(
            Arc::clone(self),
            repo_id.to_owned(),
            rec.run_id.clone(),
            rec.title.clone(),
            brief_ids,
            "Batch campaign launched.",
        );
        Ok(rec)
    }
}

/// Rolls back a freshly created `run-root` worktree and its newly created `swarm/` branch if
/// `prepare_campaign_broker` fails before launch completes. Declared before `broker` so `broker`
/// closes `run.db` first on unwind, then the worktree registration and branch are cleaned up
/// before `finish_campaign_launch` removes `run_dir`.
struct CreatedRunRootRollback<'a> {
    repo_path: &'a Path,
    worktree_dir: PathBuf,
    branch_name: String,
    branch_existed_before: bool,
    armed: bool,
}

impl CreatedRunRootRollback<'_> {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CreatedRunRootRollback<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        worktree_cache::unlink_worktree_cache_symlinks(&self.worktree_dir);
        if git::remove_clean_worktree(self.repo_path, &self.worktree_dir).is_err() {
            let _ = git::remove_worktree(self.repo_path, &self.worktree_dir);
        }
        if !self.branch_existed_before && git::branch_exists(self.repo_path, &self.branch_name) {
            let _ = git::delete_branch(self.repo_path, &self.branch_name);
        }
    }
}

fn detect_repo_checkout_state(repo_path: &Path) -> RepoCheckoutState {
    if !git::is_git_repo(repo_path) {
        return RepoCheckoutState::NotGitRepo;
    }
    let Ok(probe) = git::probe_repo_status(repo_path) else {
        return RepoCheckoutState::NotGitRepo;
    };
    if probe.head_sha.is_none() {
        return RepoCheckoutState::UnbornHead;
    }
    if probe
        .working_tree_files
        .iter()
        .any(|p| !is_swarm_internal_path(p))
    {
        RepoCheckoutState::Dirty
    } else {
        RepoCheckoutState::Clean
    }
}

struct PrepareBrokerInput<'a> {
    repo_path: &'a Path,
    run_dir: &'a Path,
    hub_home: &'a Path,
    run_id: &'a str,
    briefs: &'a [BriefProposal],
    campaign: &'a ValidatedCampaign,
    store: &'a AdvisorStore,
    extra_overrides: &'a crate::core::jev::LaunchOverrides,
}

fn prepare_campaign_broker(
    input: &PrepareBrokerInput<'_>,
) -> Result<(Arc<SwarmBroker>, String, RunRecord, Vec<BriefProposal>), HubError> {
    let gh_binding = input
        .store
        .get_repo_integrations()
        .ok()
        .and_then(|c| c.github);
    let checkout_state = detect_repo_checkout_state(input.repo_path);
    let pr_per_swarm = gh_binding.as_ref().is_some_and(|g| g.pr_per_swarm);
    let current_branch = git::current_branch(input.repo_path);
    let base_branch = gh_binding
        .as_ref()
        .map(|gh| super::github_pr::effective_base_branch(gh).to_owned());
    let isolate_run_root = decide_run_root_isolation(&RunRootIsolationInput {
        checkout_state,
        pr_per_swarm,
        current_branch: current_branch.as_deref(),
        base_branch: base_branch.as_deref(),
    }) == RunRootIsolationDecision::IsolateRunRoot;

    let project_cfg = load_or_detect_project_config(input.repo_path).unwrap_or_default();
    if let Err(issues) =
        worktree_cache::run_launch_preflight(input.repo_path, &project_cfg, isolate_run_root, &[])
    {
        return Err(HubError::Core(CoreError::InvalidConfig(
            worktree_cache::format_launch_preflight_error(&issues),
        )));
    }

    let mut run_root_rollback: Option<CreatedRunRootRollback<'_>> = None;
    let broker_repo_root = if isolate_run_root {
        let branch = build_swarm_pr_branch(input.run_id, &input.campaign.title);
        let run_root = super::run_root_worktree_dir(input.run_dir);
        if let Some(parent) = run_root.parent() {
            fs::create_dir_all(parent)?;
        }
        let branch_existed_before = git::branch_exists(input.repo_path, &branch);
        let created =
            git::create_worktree(input.repo_path, &run_root, &branch).map_err(BrokerError::Git)?;
        run_root_rollback = Some(CreatedRunRootRollback {
            repo_path: input.repo_path,
            worktree_dir: created.clone(),
            branch_name: branch,
            branch_existed_before,
            armed: true,
        });
        created
    } else {
        input.repo_path.to_path_buf()
    };

    let (broker, coord_token) = SwarmBroker::open_for_hub(
        broker_repo_root,
        input.run_dir.to_path_buf(),
        input.hub_home,
    )?;
    let explicit_overrides = build_campaign_launch_overrides(input);
    let resolved_launch = crate::adapters::jev::classify_and_apply_launch_blocking(
        &broker,
        input.hub_home,
        &input.campaign.composed_goal,
        &explicit_overrides,
        &crate::core::jev::DeterministicDiffTriggers::default(),
    )?;
    let coordinator = MemberName::coordinator();
    broker.set_title(&coordinator, &input.campaign.title)?;
    for ticket in &input.campaign.tickets {
        broker.create_channel(&coordinator, &ticket.channel, &ticket.title)?;
    }
    broker.set_tickets(&input.campaign.run_tickets())?;
    broker.set_plan(&coordinator, build_campaign_initial_plan(input.campaign))?;
    let broker = Arc::new(broker);

    let effective_goal = super::github_pr::augment_goal_for_pr_per_swarm(
        &input.campaign.composed_goal,
        gh_binding.as_ref(),
        input.run_id,
        &input.campaign.title,
    );
    let rec = RunRecord {
        run_id: input.run_id.to_owned(),
        title: input.campaign.title.clone(),
        goal: effective_goal,
        run_dir: input.run_dir.to_string_lossy().into_owned(),
        proof_tier: resolved_launch.proof_tier,
        workflow_mode: resolved_launch.workflow_mode,
        status: "running".to_owned(),
        started_at_utc: Utc::now().to_rfc3339(),
        finished_at_utc: None,
        summary: String::new(),
    };
    let updated_briefs = input.store.record_campaign_launch(&rec, input.briefs)?;
    for brief in input.briefs {
        super::github_pr::attach_run_to_brief_issue_link(input.store, &brief.id, input.run_id);
    }
    if let Some(rollback) = run_root_rollback.as_mut() {
        rollback.disarm();
    }
    Ok((broker, coord_token, rec, updated_briefs))
}

fn build_campaign_launch_overrides(
    input: &PrepareBrokerInput<'_>,
) -> crate::core::jev::LaunchOverrides {
    let brief_overrides = crate::core::jev::LaunchOverrides {
        proof_tier: Some(input.campaign.proof_tier),
        workflow_mode: Some(input.campaign.workflow_mode()),
        benchmark: input
            .briefs
            .iter()
            .any(|b| b.benchmark_required)
            .then_some(true),
        ..crate::core::jev::LaunchOverrides::default()
    };
    crate::adapters::jev::merge_launch_overrides(&brief_overrides, input.extra_overrides)
}

pub(super) fn spawn_linear_launch_sync<E: TurnExecutor + 'static>(
    hub: Arc<SwarmHub<E>>,
    repo_id: String,
    run_id: String,
    run_title: String,
    brief_ids: Vec<String>,
    summary: &'static str,
) {
    tokio::spawn(async move {
        hub.sync_linear_lifecycle_for_run(
            &repo_id,
            &run_id,
            &run_title,
            &brief_ids,
            SwarmLifecycleEvent::Launched,
            summary,
        )
        .await;
    });
}

fn validate_and_load_campaign_briefs(
    store: &AdvisorStore,
    brief_ids: &[String],
) -> Result<Vec<BriefProposal>, HubError> {
    if !(MIN_CAMPAIGN_TICKETS..=MAX_CAMPAIGN_TICKETS).contains(&brief_ids.len()) {
        return Err(HubError::Core(CoreError::InvalidConfig(format!(
            "Batch campaign requires {MIN_CAMPAIGN_TICKETS}..={MAX_CAMPAIGN_TICKETS} briefs, got {}",
            brief_ids.len()
        ))));
    }
    let mut seen = HashSet::with_capacity(brief_ids.len());
    for raw_id in brief_ids {
        let trimmed = raw_id.trim();
        if trimmed.is_empty() {
            return Err(HubError::Core(CoreError::InvalidConfig(
                "brief_ids must not contain empty entries".to_owned(),
            )));
        }
        if !seen.insert(trimmed) {
            return Err(HubError::Core(CoreError::InvalidConfig(format!(
                "duplicate brief_id '{trimmed}' in campaign launch request"
            ))));
        }
    }

    let mut briefs = Vec::with_capacity(brief_ids.len());
    for raw_id in brief_ids {
        briefs.push(store.get_brief_proposal(raw_id.trim())?);
    }
    for brief in &briefs {
        if brief.status != BriefStatus::Pending {
            return Err(HubError::Core(CoreError::InvalidConfig(format!(
                "brief '{}' is not pending (status: {:?})",
                brief.id, brief.status
            ))));
        }
    }
    Ok(briefs)
}

/// Builds the `plan.json` thread and track entries for a single campaign ticket.
pub(in crate::adapters::hub) fn build_plan_entries_for_ticket(
    ticket: &CampaignTicket,
) -> (PlanThread, CampaignTrack) {
    let thread = PlanThread {
        id: ticket.channel.clone(),
        title: format!(
            "{}: {}",
            ticket.ticket_id.to_ascii_uppercase(),
            ticket.title
        ),
        goal: truncate_chars(ticket.goal.lines().next().unwrap_or(&ticket.title), 140),
        tasks: vec![ticket.ticket_id.clone()],
    };
    let track = CampaignTrack {
        ticket_id: ticket.ticket_id.clone(),
        brief_id: ticket.brief_id.clone(),
        title: ticket.title.clone(),
        channel: ticket.channel.clone(),
        status: CampaignTrackStatus::Spec,
        workers: Vec::new(),
        spec_id: Some(ticket.spec_id.clone()),
        depends_on: ticket.depends_on.clone(),
    };
    (thread, track)
}

/// Appends a single ticket's task, thread, and track entries into `plan` and refreshes its summary line.
pub(in crate::adapters::hub) fn append_ticket_to_plan(
    plan: &mut SwarmPlan,
    ticket: &CampaignTicket,
) {
    let (thread, track) = build_plan_entries_for_ticket(ticket);
    plan.tasks
        .insert(ticket.ticket_id.clone(), ticket.title.clone());
    plan.threads.push(thread);
    plan.tracks.push(track);
    let n = plan.tracks.len();
    plan.goal.line = if n == 1 {
        "Batch (1 ticket)".to_owned()
    } else {
        format!("Batch ({n} tickets)")
    };
}

fn build_campaign_initial_plan(campaign: &ValidatedCampaign) -> SwarmPlan {
    let mut plan = SwarmPlan {
        goal: PlanGoal {
            title: campaign.title.clone(),
            line: String::new(),
        },
        tasks: BTreeMap::new(),
        threads: Vec::with_capacity(campaign.tickets.len()),
        tracks: Vec::with_capacity(campaign.tickets.len()),
    };
    for ticket in &campaign.tickets {
        append_ticket_to_plan(&mut plan, ticket);
    }
    plan
}

#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::sync::atomic::Ordering;

    use tempfile::TempDir;

    use super::*;
    use crate::adapters::drivers::{BoxTurnFuture, TurnOutcome, TurnRequest};

    #[derive(Debug, Default)]
    struct NoopExecutor;

    impl TurnExecutor for NoopExecutor {
        fn execute_turn(&self, _req: TurnRequest) -> BoxTurnFuture<'_> {
            Box::pin(async move {
                Ok(TurnOutcome {
                    session_id: Some("coord-self-update-test".to_owned()),
                    final_text: "end_turn".to_owned(),
                    quota_exhausted: false,
                })
            })
        }
    }

    fn init_git_repo(dir: &Path) -> Result<(), Box<dyn std::error::Error>> {
        fs::create_dir_all(dir)?;
        for args in [
            &["init", "-q"][..],
            &["config", "user.email", "seam-test@local"][..],
            &["config", "user.name", "Seam Test"][..],
        ] {
            let st = Command::new("git").args(args).current_dir(dir).status()?;
            assert!(st.success());
        }
        fs::write(dir.join("README.md"), "# self-update mutex test\n")?;
        for args in [&["add", "."][..], &["commit", "-q", "-m", "init"][..]] {
            let st = Command::new("git").args(args).current_dir(dir).status()?;
            assert!(st.success());
        }
        Ok(())
    }

    #[tokio::test]
    async fn self_update_in_progress_blocks_all_swarm_launch_and_resume_paths()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let repo_dir = tmp.path().join("repo-mutex");
        init_git_repo(&repo_dir)?;

        // A saved model setting, so launching does not probe the agent tools installed here.
        crate::adapters::config::save_global_models_config(
            &tmp.path().join("hub-home"),
            &crate::core::providers::ModelsConfig::default(),
        )?;
        let hub = Arc::new(SwarmHub::open(
            tmp.path().join("hub-home"),
            Arc::new(NoopExecutor),
        )?);
        let reg = hub.register_repo(&repo_dir)?;

        // Seed two pending briefs for single-brief & campaign launch checks.
        let b1 = hub.create_brief_proposal(
            &reg.id,
            "Ticket Alpha",
            "Implement alpha feature",
            &[],
            ProofTier::Standard,
        )?;
        let b2 = hub.create_brief_proposal(
            &reg.id,
            "Ticket Beta",
            "Implement beta feature",
            &[],
            ProofTier::Standard,
        )?;

        // Seed an interrupted run with a real persisted board so resume_run would otherwise succeed.
        let seed_run_id = "run-interrupted-seed";
        let seed_run_dir = repo_dir.join(".swarm").join("runs").join(seed_run_id);
        let (_seed_broker, _) =
            SwarmBroker::open_for_hub(repo_dir.clone(), seed_run_dir.clone(), hub.hub_home())?;
        let store = AdvisorStore::open(&repo_dir)?;
        store.upsert_run_record(&RunRecord {
            run_id: seed_run_id.to_owned(),
            title: "Interrupted Run".to_owned(),
            goal: "Resume me".to_owned(),
            run_dir: seed_run_dir.to_string_lossy().into_owned(),
            proof_tier: ProofTier::Standard,
            workflow_mode: crate::core::types::WorkflowMode::Standard,
            status: "interrupted".to_owned(),
            started_at_utc: Utc::now().to_rfc3339(),
            finished_at_utc: Some(Utc::now().to_rfc3339()),
            summary: "Interrupted for test".to_owned(),
        })?;

        // Hold the atomic self-update lock and verify every launch/resume entrypoint fails closed.
        hub.update_in_progress.store(true, Ordering::SeqCst);

        let brief_res = hub.launch_brief(&reg.id, &b1.id, None, None, None);
        assert!(
            matches!(brief_res, Err(HubError::SelfUpdateConflict(_))),
            "expected SelfUpdateConflict from launch_brief, got: {brief_res:?}"
        );

        let resume_res = hub.resume_run(&reg.id, seed_run_id);
        assert!(
            matches!(resume_res, Err(HubError::SelfUpdateConflict(_))),
            "expected SelfUpdateConflict from resume_run, got: {resume_res:?}"
        );

        let campaign_res =
            hub.launch_brief_group(&reg.id, &[b1.id.clone(), b2.id.clone()], None, None);
        assert!(
            matches!(campaign_res, Err(HubError::SelfUpdateConflict(_))),
            "expected SelfUpdateConflict from launch_brief_group, got: {campaign_res:?}"
        );

        // Zero side effects while rejected: no active swarm, briefs remain pending, run stays interrupted.
        assert!(!hub.has_active_swarm(&reg.id));
        assert_eq!(hub.active_swarm_count(), 0);
        assert_eq!(
            store.get_brief_proposal(&b1.id)?.status,
            BriefStatus::Pending
        );
        assert_eq!(
            store.get_brief_proposal(&b2.id)?.status,
            BriefStatus::Pending
        );
        let runs = store.list_run_records()?;
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, "interrupted");

        // Releasing the self-update lock restores normal launching cleanly.
        hub.update_in_progress.store(false, Ordering::SeqCst);
        let launched = hub.launch_brief(&reg.id, &b1.id, None, None, None)?;
        assert_eq!(launched.status, "running");
        assert!(hub.has_active_swarm(&reg.id));
        hub.stop_active_swarm(&reg.id)?;
        Ok(())
    }
}
