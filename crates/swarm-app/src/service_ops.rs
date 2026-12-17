//! The typed operations of `AppService`: one method per Hub route, CLI command and MCP tool.
//! `HubHttpClient` mirrors these signatures so callers can use either transport.

use std::path::Path;

use swarm_checks::{JigRegistry, load_effective_config_at_base};
use swarm_core::ids::{DecisionCardId, RepoId, RunId, TicketId};
use swarm_core::ports::DomainEvent;
use swarm_core::scheduler::RunState;
use swarm_engine::{DecisionResolution, LaunchSpec};
use swarm_git::{ApplyOutcome, GcReport};
use swarm_github::PullRequestInfo;
use swarm_sandbox::ResolvedSandboxBackend;
use swarm_store::{HubRepoEntry, PrBabysitterRecord, PrBabysitterState};

use crate::dto::{
    BabysitterStepResponse, BabysittersResponse, DecisionsResponse, DeletedResponse,
    DoctorResponse, GcRequest, HUB_SERVICE, HealthResponse, LaunchRunRequest, LaunchRunResponse,
    OkResponse, PrLandRequest, RegisterRepoRequest, ReposResponse, ResolveDecisionRequest,
    RunSnapshotResponse, RunsResponse, StartBabysitterRequest, SteerRequest, StepRecord,
    StepsResponse, UpdateRepoRequest,
};
use crate::error::AppError;
use crate::service_facade::{AppService, owner_config_path, pr_summary};

/// Longest title derived from a goal.
const MAX_DERIVED_TITLE: usize = 72;

impl AppService {
    pub async fn health(&self) -> Result<HealthResponse, AppError> {
        let runs = self.engine.list_runs(None).await?;
        Ok(HealthResponse {
            ok: true,
            service: HUB_SERVICE.to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            hub_home: self
                .engine
                .options()
                .hub_home
                .to_string_lossy()
                .into_owned(),
            active_runs: runs.iter().filter(|r| !r.state.is_terminal()).count(),
        })
    }

    pub async fn list_repos(&self) -> Result<ReposResponse, AppError> {
        Ok(ReposResponse {
            repos: self.engine.list_repos().await?,
        })
    }

    /// Registers the git checkout at the absolute `req.path` (or returns its existing entry).
    pub async fn register_repo(&self, req: RegisterRepoRequest) -> Result<HubRepoEntry, AppError> {
        let path = Path::new(req.path.trim());
        if !path.is_absolute() {
            return Err(AppError::InvalidInput(format!(
                "repo path must be absolute: '{}'",
                req.path
            )));
        }
        Ok(self.engine.register_repo(path, req.name.as_deref()).await?)
    }

    pub async fn update_repo(
        &self,
        id: &RepoId,
        req: UpdateRepoRequest,
    ) -> Result<HubRepoEntry, AppError> {
        let repo = self.repo(id).await?;
        let branch = match req.default_base_branch {
            Some(branch) => valid_branch(branch.trim())?.to_owned(),
            None => repo.default_base_branch,
        };
        let github = req.github_enabled.unwrap_or(repo.github_enabled);
        let hub = self.engine.hub();
        hub.update_repo_settings(id, &branch, github).await?;
        self.repo(id).await
    }

    /// Forgets a repo (its runs, cards and babysitters cascade); refused while a run is live,
    /// a completed run is not applied yet, or a PR babysitter is still active.
    pub async fn delete_repo(&self, id: &RepoId) -> Result<DeletedResponse, AppError> {
        self.repo(id).await?;
        let runs = self.engine.list_runs(Some(id)).await?;
        if let Some(live) = runs.iter().find(|r| !r.state.is_terminal()) {
            return Err(AppError::Conflict(format!(
                "repo '{id}' has a {} run '{}'; cancel it first",
                live.state.as_str(),
                live.id
            )));
        }
        let unapplied = runs
            .iter()
            .find(|r| r.state == RunState::Completed && r.applied_at_utc.is_none());
        if let Some(run) = unapplied {
            return Err(AppError::Conflict(format!(
                "repo '{id}' has completed run '{}' that is not applied yet; apply or land it first",
                run.id
            )));
        }
        let sitters = self.engine.hub().list_pr_babysitters().await?;
        let active = sitters.iter().find(|b| {
            b.repo_id == *id
                && matches!(
                    b.state,
                    PrBabysitterState::Watching
                        | PrBabysitterState::Fixing
                        | PrBabysitterState::Ready
                )
        });
        if let Some(sitter) = active {
            return Err(AppError::Conflict(format!(
                "repo '{id}' has active PR babysitter '{}'; stop it first",
                sitter.id
            )));
        }
        self.engine.hub().delete_repo(id).await?;
        Ok(DeletedResponse { deleted: true })
    }

    pub async fn list_runs(&self, repo_id: Option<&RepoId>) -> Result<RunsResponse, AppError> {
        Ok(RunsResponse {
            runs: self.engine.list_runs(repo_id).await?,
        })
    }

    pub async fn launch_run(&self, req: LaunchRunRequest) -> Result<LaunchRunResponse, AppError> {
        let run_id = self.engine.launch_run(launch_spec(req)?).await?;
        Ok(LaunchRunResponse { run_id })
    }

    /// Launches with the audited waiver for owner-decision-only gates. Local CLI only: no
    /// HTTP route or MCP tool reaches this.
    pub async fn launch_run_with_cli_override(
        &self,
        req: LaunchRunRequest,
        reason: String,
    ) -> Result<LaunchRunResponse, AppError> {
        let spec = launch_spec(req)?;
        let run_id = self
            .engine
            .launch_run_with_cli_override(spec, reason)
            .await?;
        Ok(LaunchRunResponse { run_id })
    }

    pub async fn run_snapshot(&self, run_id: &RunId) -> Result<RunSnapshotResponse, AppError> {
        let engine = &self.engine;
        Ok(RunSnapshotResponse {
            run: engine.get_run(run_id).await?,
            snapshot: engine.snapshot(run_id).await?,
            members: engine.list_members(run_id).await?,
            messages: engine.list_messages(run_id, None, None).await?,
            turn_usage: engine.list_turn_usage(run_id, false).await?,
            council_rounds: engine.list_council_rounds(run_id).await?,
            controls: engine.controls_view(run_id).await?,
        })
    }

    /// Every step record of a run (without bulky text), or one in full by its id
    /// (`proof-<n>` or `turn-<n>`, as decision cards name them).
    pub async fn inspect_steps(
        &self,
        run_id: &RunId,
        step_id: Option<&str>,
    ) -> Result<StepsResponse, AppError> {
        let engine = &self.engine;
        let controls = engine.controls_view(run_id).await?;
        let Some(want) = step_id else {
            let proofs = engine.list_proofs(run_id, false).await?;
            let turns = engine.list_turn_usage(run_id, false).await?;
            let proofs = proofs.into_iter().map(|(n, proof)| StepRecord::Proof {
                id: format!("proof-{n}"),
                proof,
            });
            let turns = turns.into_iter().map(|turn| StepRecord::Turn {
                id: format!("turn-{}", turn.id),
                turn,
            });
            let mut steps: Vec<StepRecord> = proofs.chain(turns).map(StepRecord::brief).collect();
            steps.sort_by(|a, b| a.created_at_utc().cmp(b.created_at_utc()));
            return Ok(StepsResponse { steps, controls });
        };
        let id = |prefix: &str| {
            want.strip_prefix(prefix)
                .and_then(|n| n.parse::<i64>().ok())
        };
        let step = if let Some(n) = id("proof-") {
            engine
                .get_proof(run_id, n)
                .await?
                .map(|proof| StepRecord::Proof {
                    id: want.to_owned(),
                    proof,
                })
        } else if let Some(n) = id("turn-") {
            engine
                .get_turn_usage(run_id, n)
                .await?
                .map(|turn| StepRecord::Turn {
                    id: want.to_owned(),
                    turn,
                })
        } else {
            None
        };
        let step =
            step.ok_or_else(|| AppError::NotFound(format!("step '{want}' of run '{run_id}'")))?;
        Ok(StepsResponse {
            steps: vec![step],
            controls,
        })
    }

    pub async fn pause_run(&self, run_id: &RunId) -> Result<OkResponse, AppError> {
        self.engine.pause_run(run_id).await?;
        Ok(OkResponse::OK)
    }

    pub async fn resume_run(&self, run_id: &RunId) -> Result<OkResponse, AppError> {
        self.engine.resume_run(run_id).await?;
        Ok(OkResponse::OK)
    }

    pub async fn cancel_run(&self, run_id: &RunId) -> Result<OkResponse, AppError> {
        self.engine.cancel_run(run_id).await?;
        Ok(OkResponse::OK)
    }

    pub async fn apply_run(&self, run_id: &RunId) -> Result<ApplyOutcome, AppError> {
        Ok(self.engine.apply_run(run_id).await?)
    }

    pub async fn steer_run(
        &self,
        run_id: &RunId,
        req: SteerRequest,
    ) -> Result<OkResponse, AppError> {
        self.engine
            .steer(run_id, &req.channel, &req.message)
            .await?;
        Ok(OkResponse::OK)
    }

    pub async fn retry_ticket(
        &self,
        run_id: &RunId,
        ticket_id: &TicketId,
    ) -> Result<OkResponse, AppError> {
        self.engine.retry_ticket(run_id, ticket_id).await?;
        Ok(OkResponse::OK)
    }

    pub async fn cancel_ticket(
        &self,
        run_id: &RunId,
        ticket_id: &TicketId,
    ) -> Result<OkResponse, AppError> {
        self.engine.cancel_ticket(run_id, ticket_id).await?;
        Ok(OkResponse::OK)
    }

    pub async fn list_decisions(
        &self,
        run_id: Option<&RunId>,
    ) -> Result<DecisionsResponse, AppError> {
        Ok(DecisionsResponse {
            decisions: self.engine.list_decisions(run_id).await?,
        })
    }

    pub async fn resolve_decision(
        &self,
        run_id: &RunId,
        card_id: &DecisionCardId,
        req: ResolveDecisionRequest,
    ) -> Result<OkResponse, AppError> {
        let resolution = DecisionResolution {
            approved: req.approved,
            choice: req.choice,
            note: req.note,
            new_max_cost_usd: req.new_max_cost_usd,
            new_max_turns_per_worker: req.new_max_turns_per_worker,
            reassign: req.reassign,
            drop_judge: req.drop_judge,
        };
        self.engine
            .resolve_decision(run_id, card_id, resolution)
            .await?;
        Ok(OkResponse::OK)
    }

    /// Pushes a completed run's branch and opens (or refreshes) its PR. The waived gates are
    /// the ones the run recorded when it completed.
    pub async fn land_pr(
        &self,
        run_id: &RunId,
        req: PrLandRequest,
    ) -> Result<PullRequestInfo, AppError> {
        let run = self.engine.get_run(run_id).await?;
        let repo = self.github_repo(&run.repo_id).await?;
        let mut summary = pr_summary(&self.engine, run_id).await?;
        let events = self.engine.list_events(run_id, None).await?;
        summary.waived_gates = events
            .into_iter()
            .rev()
            .find_map(|stored| match stored.event {
                DomainEvent::RunCompleted { waived_gates, .. } => Some(waived_gates),
                _ => None,
            })
            .unwrap_or_default();
        let path = Path::new(&repo.path);
        let pr = self
            .landing
            .land_run_as_pr(path, &run, &summary, req.draft)
            .await?;
        Ok(pr)
    }

    pub async fn list_pr_babysitters(
        &self,
        repo_id: Option<&RepoId>,
    ) -> Result<BabysittersResponse, AppError> {
        let all = self.engine.hub().list_pr_babysitters().await?;
        Ok(BabysittersResponse {
            babysitters: all
                .into_iter()
                .filter(|b| repo_id.is_none_or(|id| *id == b.repo_id))
                .collect(),
        })
    }

    pub async fn start_pr_babysitter(
        &self,
        req: StartBabysitterRequest,
    ) -> Result<PrBabysitterRecord, AppError> {
        self.github_repo(&req.repo_id).await?;
        if req.pr_number == 0 {
            return Err(AppError::InvalidInput("PR number must be >= 1".to_owned()));
        }
        let rec = self
            .babysitter
            .start_watching(
                &req.repo_id,
                req.run_id.as_ref(),
                req.pr_number,
                req.max_fix_rounds,
            )
            .await?;
        Ok(rec)
    }

    /// One poll of babysitter `id` (and, when needed, one repair round).
    pub async fn step_pr_babysitter(&self, id: &str) -> Result<BabysitterStepResponse, AppError> {
        self.babysitter_record(id).await?;
        let action = self.babysitter.step_once(id).await?;
        let record = self.babysitter_record(id).await?;
        Ok(BabysitterStepResponse { action, record })
    }

    pub async fn stop_pr_babysitter(&self, id: &str) -> Result<PrBabysitterRecord, AppError> {
        self.babysitter_record(id).await?;
        Ok(self.babysitter.stop_watching(id).await?)
    }

    pub async fn restart_pr_babysitter(&self, id: &str) -> Result<PrBabysitterRecord, AppError> {
        self.babysitter_record(id).await?;
        Ok(self.babysitter.restart_watching(id).await?)
    }

    /// Removes (or with `dry_run` lists) workspaces of finished runs.
    pub async fn gc(&self, req: GcRequest) -> Result<GcReport, AppError> {
        let report = self
            .engine
            .gc_workspaces(req.repo_id.as_ref(), req.older_than_days, req.dry_run)
            .await?;
        Ok(report)
    }

    /// git, agent CLI and sandbox health, declared `PATH`, plus the jigs and optional baseline
    /// check `repo_id` would run with.
    pub async fn doctor(
        &self,
        repo_id: Option<&RepoId>,
        run_baseline: bool,
    ) -> Result<DoctorResponse, AppError> {
        if run_baseline && repo_id.is_none() {
            return Err(AppError::InvalidInput(
                "doctor --baseline requires --repo".to_owned(),
            ));
        }
        let report = self.engine.doctor().await?;
        let repo_jigs = match repo_id {
            Some(id) => Some(self.repo_jigs(id).await?),
            None => None,
        };
        let baseline = match (repo_id, run_baseline) {
            (Some(id), true) => Some(Box::new(self.doctor_baseline(id).await?)),
            _ => None,
        };
        let sandbox_backend = match swarm_sandbox::detect_backend() {
            ResolvedSandboxBackend::MacOsSeatbelt => "macos_seatbelt",
            ResolvedSandboxBackend::LinuxBubblewrap => "linux_bubblewrap",
            ResolvedSandboxBackend::Off => "off",
        };
        Ok(DoctorResponse {
            git_version: report.git_version,
            git_ok: report.git_ok,
            providers: report.providers.into_iter().map(Into::into).collect(),
            hub_home: report.hub_home.to_string_lossy().into_owned(),
            live_runs: report.live_runs,
            sandbox_backend: sandbox_backend.to_owned(),
            declared_path: self.declared_path(),
            repo_jigs,
            baseline,
        })
    }

    async fn repo_jigs(&self, id: &RepoId) -> Result<Vec<String>, AppError> {
        let repo = self.repo(id).await?;
        let path = Path::new(&repo.path);
        let head = swarm_git::tree::rev_parse_head(path).await?;
        let global = owner_config_path(self.engine.options());
        let config = load_effective_config_at_base(Some(&global), path, &head).await?;
        let jigs = JigRegistry::load_at_base(path, &head, &config.jigs).await?;
        Ok(jigs.jigs().iter().map(|j| j.id.clone()).collect())
    }

    pub(crate) async fn repo(&self, id: &RepoId) -> Result<HubRepoEntry, AppError> {
        self.engine
            .hub()
            .get_repo(id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("repo '{id}'")))
    }

    /// The repo, or `Conflict` while its GitHub integration is off.
    async fn github_repo(&self, id: &RepoId) -> Result<HubRepoEntry, AppError> {
        let repo = self.repo(id).await?;
        if !repo.github_enabled {
            return Err(AppError::Conflict(format!(
                "GitHub integration is disabled for repo '{id}'; enable it first"
            )));
        }
        Ok(repo)
    }

    async fn babysitter_record(&self, id: &str) -> Result<PrBabysitterRecord, AppError> {
        self.engine
            .hub()
            .get_pr_babysitter(id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("PR babysitter '{id}'")))
    }
}

fn launch_spec(req: LaunchRunRequest) -> Result<LaunchSpec, AppError> {
    let goal = req.goal.trim().to_owned();
    if goal.is_empty() {
        return Err(AppError::InvalidInput("a run needs a goal".to_owned()));
    }
    let title = match req.title.trim() {
        "" => goal
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .take(MAX_DERIVED_TITLE)
            .collect(),
        title => title.to_owned(),
    };
    Ok(LaunchSpec {
        repo_id: req.repo_id,
        title,
        goal,
        rigour: req.rigour,
        max_cost_usd: req.max_cost_usd,
        opt_in_flags: req.opt_in_flags,
    })
}

/// A branch name safe to hand to git as an argument.
fn valid_branch(name: &str) -> Result<&str, AppError> {
    let bad = name.is_empty()
        || name.starts_with(['-', '/'])
        || name.ends_with(['/', '.'])
        || std::path::Path::new(name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("lock"))
        || name.contains("..")
        || name.contains("@{")
        || name
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || "~^:?*[\\".contains(c));
    if bad {
        return Err(AppError::InvalidInput(format!(
            "invalid branch name: '{name}'"
        )));
    }
    Ok(name)
}
