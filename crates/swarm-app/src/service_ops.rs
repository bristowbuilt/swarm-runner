//! The typed operations of `AppService`: one method per Hub route, CLI command and MCP tool.
//! `HubHttpClient` mirrors these signatures so callers can use either transport.

use std::path::Path;

use swarm_core::controls::Actor;
use swarm_core::ids::{RepoId, RunId};
use swarm_core::ports::DomainEvent;
use swarm_core::scheduler::{RunState, budget_status_note, cost_ceiling_launch_note};
use swarm_engine::LaunchSpec;
use swarm_git::{ApplyOutcome, GcReport};
use swarm_github::PullRequestInfo;
use swarm_store::{HubRepoEntry, PrBabysitterRecord, PrBabysitterState};

use crate::dto::{
    BabysitterStepResponse, BabysittersResponse, DecisionsResponse, DeletedResponse, GcRequest,
    HUB_SERVICE, HealthResponse, LaunchRunRequest, LaunchRunResponse, PrLandRequest,
    RegisterRepoRequest, ReposResponse, RunSnapshotResponse, RunsResponse, StartBabysitterRequest,
    StepRecord, StepsResponse, UpdateRepoRequest,
};
use crate::error::AppError;
use crate::service_controls::require_owner_outside_live_run;
use crate::service_facade::{AppService, pr_summary};

/// Longest title derived from a goal.
const MAX_DERIVED_TITLE: usize = 72;

impl AppService {
    pub async fn health(&self) -> Result<HealthResponse, AppError> {
        let active_runs = self.engine.active_run_count().await?;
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
            active_runs,
        })
    }

    pub async fn list_repos(&self) -> Result<ReposResponse, AppError> {
        Ok(ReposResponse {
            repos: self.engine.list_repos().await?,
        })
    }

    /// Registers the git checkout at the absolute `req.path` (or returns its existing entry).
    pub async fn register_repo(
        &self,
        req: RegisterRepoRequest,
        actor: Actor,
    ) -> Result<HubRepoEntry, AppError> {
        require_owner_outside_live_run(actor, "registering a repository")?;
        let path = Path::new(req.path.trim());
        if !path.is_absolute() {
            return Err(AppError::InvalidInput(format!(
                "repo path must be absolute: '{}'",
                req.path
            )));
        }
        Ok(self.engine.register_repo(path, req.name.as_deref()).await?)
    }

    /// Updates repository settings. Omitted fields are preserved, except when `github_enabled`
    /// is false (explicitly or already), in which case `auto_land_pr` and `auto_babysit_pr` are
    /// kept inactive (`false`) and are not silently re-enabled when GitHub is turned back on.
    pub async fn update_repo(
        &self,
        id: &RepoId,
        req: UpdateRepoRequest,
        actor: Actor,
    ) -> Result<HubRepoEntry, AppError> {
        require_owner_outside_live_run(actor, "updating repository settings")?;
        let repo = self.repo(id).await?;
        let branch = match req.default_base_branch {
            Some(branch) => valid_branch(branch.trim())?.to_owned(),
            None => repo.default_base_branch,
        };
        let github = req.github_enabled.unwrap_or(repo.github_enabled);
        let (auto_land_pr, auto_babysit_pr) = if github {
            (
                req.auto_land_pr.unwrap_or(repo.auto_land_pr),
                req.auto_babysit_pr.unwrap_or(repo.auto_babysit_pr),
            )
        } else {
            (false, false)
        };
        let hub = self.engine.hub();
        hub.update_repo(id, &branch, github, auto_land_pr, auto_babysit_pr)
            .await?;
        self.repo(id).await
    }

    /// Forgets a repo (its runs, cards and babysitters cascade); refused while a run is live,
    /// a completed run is not applied yet (unless it never can be), or a PR babysitter is still
    /// active. Run branches stay in the repository.
    pub async fn delete_repo(
        &self,
        id: &RepoId,
        actor: Actor,
    ) -> Result<DeletedResponse, AppError> {
        require_owner_outside_live_run(actor, "deleting a repository")?;
        self.repo(id).await?;
        let runs = self.engine.list_runs(Some(id)).await?;
        if let Some(live) = runs.iter().find(|r| !r.state.is_terminal()) {
            return Err(AppError::Conflict(format!(
                "repo '{id}' has a {} run '{}'; cancel it first",
                live.state.as_str(),
                live.id
            )));
        }
        for run in &runs {
            if run.state != RunState::Completed || run.applied_at_utc.is_some() {
                continue;
            }
            let blocked = self.engine.snapshot(&run.id).await?.delivery_refusal();
            if blocked.is_none() {
                return Err(AppError::Conflict(format!(
                    "repo '{id}' has completed run '{}' that is not applied yet; apply or land it first",
                    run.id
                )));
            }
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

    /// Launches with the audited waiver for owner-decision-only gates. Local CLI only: no
    /// HTTP route or MCP tool reaches this.
    pub async fn launch_run_with_cli_override(
        &self,
        req: LaunchRunRequest,
        reason: String,
    ) -> Result<LaunchRunResponse, AppError> {
        let run_id = self
            .engine
            .launch_run_with_cli_override(launch_spec(req)?, reason)
            .await?;
        self.finish_launch(run_id).await
    }

    pub(crate) async fn finish_launch(&self, run_id: RunId) -> Result<LaunchRunResponse, AppError> {
        let max_cost_usd = self.engine.get_run(&run_id).await?.max_cost_usd;
        Ok(LaunchRunResponse {
            run_id,
            max_cost_usd,
            cost_ceiling_note: cost_ceiling_launch_note(max_cost_usd),
        })
    }

    pub async fn run_snapshot(&self, run_id: &RunId) -> Result<RunSnapshotResponse, AppError> {
        let engine = &self.engine;
        let mut snapshot = engine.snapshot(run_id).await?;
        // Internal scheduler rerun map stays in `run.db` for `RerunStep`, never on read responses.
        snapshot.step_reruns.clear();
        let budget_notice = Some(budget_status_note(&snapshot));
        let delivery = Some(snapshot.delivery_status());
        let mut run = engine.get_run(run_id).await?;
        run.unreported_cost_turns = snapshot.unreported_cost_turns;
        Ok(RunSnapshotResponse {
            run,
            snapshot,
            members: engine.list_members(run_id).await?,
            messages: engine.list_messages(run_id, None, None).await?,
            turn_usage: engine.list_turn_usage(run_id, false).await?,
            council_rounds: engine.list_council_rounds(run_id).await?,
            controls: engine.controls_view(run_id).await?,
            budget_notice,
            delivery,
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
        let run_state = Some(engine.snapshot(run_id).await?.state);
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
            return Ok(StepsResponse {
                steps,
                controls,
                run_state,
            });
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
            run_state,
        })
    }

    pub async fn apply_run(&self, run_id: &RunId, actor: Actor) -> Result<ApplyOutcome, AppError> {
        require_owner_outside_live_run(actor, "applying a completed run")?;
        Ok(self.engine.apply_run(run_id).await?)
    }

    pub async fn list_decisions(
        &self,
        run_id: Option<&RunId>,
    ) -> Result<DecisionsResponse, AppError> {
        Ok(DecisionsResponse {
            decisions: self.engine.list_decisions(run_id).await?,
        })
    }

    /// Pushes a completed run's branch and opens (or refreshes) its PR through the same
    /// completed-head verification path auto-land uses: the run branch tip must still match the
    /// exact head the run completed at.
    pub async fn land_pr(
        &self,
        run_id: &RunId,
        req: PrLandRequest,
        actor: Actor,
    ) -> Result<PullRequestInfo, AppError> {
        crate::service_controls::require_publisher(actor, "landing a pull request")?;
        let run = self.engine.get_run(run_id).await?;
        let _repo = self.github_repo(&run.repo_id).await?;
        if run.state != RunState::Completed {
            return Err(AppError::Conflict(format!(
                "run {} is {}, not completed",
                run.id,
                run.state.as_str()
            )));
        }
        let summary = pr_summary(&self.engine, run_id).await?;
        let events = self.engine.list_events(run_id, None).await?;
        let completed = events
            .into_iter()
            .rev()
            .find_map(|stored| match stored.event {
                event @ DomainEvent::RunCompleted { .. } => Some(event),
                _ => None,
            });
        let completed = if let Some(event) = completed {
            event
        } else {
            let head_sha = self
                .engine
                .snapshot(run_id)
                .await?
                .run_root_head
                .ok_or_else(|| {
                    AppError::Conflict(format!(
                        "completed run {run_id} has no recorded head commit"
                    ))
                })?;
            DomainEvent::RunCompleted {
                run_id: run_id.clone(),
                repo_id: run.repo_id.clone(),
                head_sha,
                waived_gates: Vec::new(),
            }
        };
        let pr = self
            .landing
            .handle_domain_event(&completed, &summary, req.draft)
            .await?
            .ok_or_else(|| {
                AppError::Conflict(format!(
                    "GitHub integration is disabled for repo '{}'; enable it first",
                    run.repo_id
                ))
            })?;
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
        actor: Actor,
    ) -> Result<PrBabysitterRecord, AppError> {
        crate::service_controls::require_publisher(actor, "starting a PR babysitter")?;
        self.github_repo(&req.repo_id).await?;
        if let Some(run_id) = &req.run_id
            && self.engine.get_run(run_id).await?.repo_id != req.repo_id
        {
            return Err(AppError::Conflict(
                "PR run belongs to another project".into(),
            ));
        }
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
    pub async fn step_pr_babysitter(
        &self,
        id: &str,
        actor: Actor,
    ) -> Result<BabysitterStepResponse, AppError> {
        crate::service_controls::require_publisher(actor, "stepping a PR babysitter")?;
        self.babysitter_record(id).await?;
        let action = self.babysitter.step_once(id).await?;
        let record = self.babysitter_record(id).await?;
        Ok(BabysitterStepResponse { action, record })
    }

    pub async fn stop_pr_babysitter(
        &self,
        id: &str,
        actor: Actor,
    ) -> Result<PrBabysitterRecord, AppError> {
        crate::service_controls::require_publisher(actor, "stopping a PR babysitter")?;
        self.babysitter_record(id).await?;
        Ok(self.babysitter.stop_watching(id).await?)
    }

    pub async fn restart_pr_babysitter(
        &self,
        id: &str,
        actor: Actor,
    ) -> Result<PrBabysitterRecord, AppError> {
        crate::service_controls::require_publisher(actor, "restarting a PR babysitter")?;
        self.babysitter_record(id).await?;
        Ok(self.babysitter.restart_watching(id).await?)
    }

    /// Removes (or with `dry_run` lists) workspaces of finished runs.
    pub async fn gc(&self, req: GcRequest, actor: Actor) -> Result<GcReport, AppError> {
        require_owner_outside_live_run(actor, "pruning workspaces")?;
        let report = self
            .engine
            .gc_workspaces(req.repo_id.as_ref(), req.older_than_days, req.dry_run)
            .await?;
        Ok(report)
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

    pub(crate) async fn babysitter_record(&self, id: &str) -> Result<PrBabysitterRecord, AppError> {
        self.engine
            .hub()
            .get_pr_babysitter(id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("PR babysitter '{id}'")))
    }
}

pub(crate) fn launch_spec(req: LaunchRunRequest) -> Result<LaunchSpec, AppError> {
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
        models: req.models,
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
