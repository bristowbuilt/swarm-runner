//! The read side of the engine control surface: snapshots, runs, decisions and the per-run
//! records (members, board, usage, events, council rounds), live or from `run.db` on disk.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use swarm_checks::{BuildJobLimiter, CheckCache, load_effective_config_at_base};
use swarm_core::config::EffectiveConfig;
use swarm_core::controls::RunControlsView;
use swarm_core::council::CouncilRound;
use swarm_core::gates::ProofRecord;
use swarm_core::ids::{RepoId, RunId};
use swarm_core::ports::{DomainEvent, DriverKind};
use swarm_core::scheduler::RunSnapshot;
use swarm_core::types::MemberRecord;
use swarm_drivers::providers::ProviderHealth;
use swarm_store::{
    BoardMessage, HubDecisionEntry, HubRunEntry, HubStore, RunStore, StoredEvent, TurnUsageRow,
};
use tokio::sync::broadcast;

use crate::error::EngineError;
use crate::gitx;
use crate::manager::EngineManager;
use crate::model_controls::{
    effective_lens_models, effective_member_models, effective_role_models,
};
use crate::options::EngineOptions;

/// Host health as `swarm doctor` reports it.
#[derive(Debug, Clone)]
pub struct DoctorReport {
    pub git_version: Option<String>,
    /// git >= 2.38 (needed for the speculative merge train).
    pub git_ok: bool,
    pub providers: Vec<ProviderHealth>,
    pub hub_home: PathBuf,
    pub live_runs: usize,
}

macro_rules! run_store_read {
    ($($fn_name:ident($($arg:ident: $arg_ty:ty),*) -> $ret:ty;)*) => {
        $(
            pub async fn $fn_name(&self, run_id: &RunId, $($arg: $arg_ty),*) -> Result<$ret, EngineError> {
                Ok(self.run_store(run_id).await?.$fn_name($($arg),*).await?)
            }
        )*
    };
}

impl EngineManager {
    /// The Hub registry this engine writes.
    pub fn hub(&self) -> &HubStore {
        &self.shared.hub
    }

    pub fn options(&self) -> &EngineOptions {
        &self.shared.opts
    }

    /// Host-wide check cache shared across runs and `doctor --baseline`.
    pub fn check_cache(&self) -> Arc<CheckCache> {
        Arc::clone(&self.shared.check_cache)
    }

    /// Host-wide build-job limiter shared across runs and `doctor --baseline`.
    pub fn build_jobs(&self) -> BuildJobLimiter {
        self.shared.build_jobs.clone()
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<DomainEvent> {
        self.shared.events.subscribe()
    }

    /// The run's `RunStore`: the live one while the run runs, else opened from disk.
    pub(crate) async fn run_store(&self, run_id: &RunId) -> Result<RunStore, EngineError> {
        if let Ok(ctx) = self.live(run_id).await {
            return Ok(ctx.store.clone());
        }
        let db = self.shared.run_db_dir(run_id).join("run.db");
        if !db.exists() {
            return Err(EngineError::NotFound(format!("run '{run_id}'")));
        }
        Ok(RunStore::open(&db).await?)
    }

    /// The authoritative snapshot (live, else from `run.db`).
    pub async fn snapshot(&self, run_id: &RunId) -> Result<RunSnapshot, EngineError> {
        if let Ok(ctx) = self.live(run_id).await {
            return Ok(ctx.snap());
        }
        self.run_store(run_id)
            .await?
            .load_snapshot()
            .await?
            .ok_or_else(|| EngineError::NotFound(format!("snapshot of '{run_id}'")))
    }

    pub async fn list_runs(
        &self,
        repo_id: Option<&RepoId>,
    ) -> Result<Vec<HubRunEntry>, EngineError> {
        self.reap().await;
        Ok(self.shared.hub.list_runs(repo_id).await?)
    }

    pub async fn get_run(&self, run_id: &RunId) -> Result<HubRunEntry, EngineError> {
        self.run_entry(run_id).await
    }

    /// Number of non-terminal runs registered in `hub.db` (without opening per-run DBs).
    pub async fn active_run_count(&self) -> Result<usize, EngineError> {
        self.reap().await;
        Ok(self.shared.hub.count_active_runs().await?)
    }

    pub async fn list_decisions(
        &self,
        run_id: Option<&RunId>,
    ) -> Result<Vec<HubDecisionEntry>, EngineError> {
        Ok(self.shared.hub.list_decisions(run_id).await?)
    }

    /// The run's members (never their MCP tokens).
    pub async fn list_members(&self, run_id: &RunId) -> Result<Vec<MemberRecord>, EngineError> {
        let store = self.run_store(run_id).await?;
        let rows = store.list_members().await?;
        let mut members: Vec<MemberRecord> = rows.into_iter().map(|row| row.record).collect();
        if let Ok(ctx) = self.live(run_id).await {
            ctx.member_activity.overlay(&mut members);
        }
        if members.iter().any(|m| m.last_activity_at.is_none())
            && let Ok(turns) = store.list_turn_usage(false).await
        {
            crate::member_activity::overlay_turn_usage(&mut members, &turns);
        }
        Ok(members)
    }

    run_store_read! {
        list_messages(channel: Option<&str>, after_seq: Option<i64>) -> Vec<BoardMessage>;
        list_turn_usage(with_text: bool) -> Vec<TurnUsageRow>;
        list_proofs(with_output: bool) -> Vec<(i64, ProofRecord)>;
        get_proof(id: i64) -> Option<ProofRecord>;
        get_turn_usage(id: i64) -> Option<TurnUsageRow>;
        list_events(after_seq: Option<i64>) -> Vec<StoredEvent>;
        list_council_rounds() -> Vec<CouncilRound>;
    }

    fn global_config_path(&self) -> PathBuf {
        self.shared
            .opts
            .global_config_path
            .clone()
            .unwrap_or_else(|| self.shared.opts.hub_home.join("config.toml"))
    }

    async fn discover_providers(
        env_cfg: swarm_core::config::EnvConfig,
    ) -> Result<Vec<ProviderHealth>, EngineError> {
        tokio::task::spawn_blocking(move || {
            swarm_drivers::providers::discover_providers_with_env(&env_cfg)
        })
        .await
        .map_err(|e| EngineError::Preflight(format!("provider probe failed: {e}")))
    }

    /// git and provider health.
    pub async fn doctor(&self) -> Result<DoctorReport, EngineError> {
        let git_version = gitx::git_version_line().await?;
        let git_ok = git_version
            .as_deref()
            .and_then(gitx::parse_git_version)
            .is_some_and(|v| v >= gitx::MIN_GIT);
        let env_cfg = swarm_checks::load_global_config_layer(Some(&self.global_config_path()))
            .map(|layer| layer.env)
            .unwrap_or_default();
        let providers = Self::discover_providers(env_cfg).await?;
        self.reap().await;
        let live_runs = self.runs.lock().await.len();
        Ok(DoctorReport {
            git_version,
            git_ok,
            providers,
            hub_home: self.shared.opts.hub_home.clone(),
            live_runs,
        })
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
        let lens_models = effective_lens_models(&config, &available, &snap.model_reassignments);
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
            lens_models,
            member_models,
            model_reassignments: snap.model_reassignments.clone(),
            waived_checks: snap.waived_checks(),
            reduced_councils,
        })
    }

    pub(crate) async fn effective_config_and_drivers(
        &self,
        run_id: &RunId,
    ) -> Result<(EffectiveConfig, Vec<DriverKind>), EngineError> {
        if let Ok(ctx) = self.live(run_id).await {
            return Ok((ctx.config.clone(), ctx.available.clone()));
        }
        let entry = self.run_entry(run_id).await?;
        let repo = self.repo(&entry.repo_id).await?;
        let global = self.global_config_path();
        let mut config =
            load_effective_config_at_base(Some(&global), Path::new(&repo.path), &entry.base_sha)
                .await?;
        if let Some(models_override) = self.snapshot(run_id).await?.models_override {
            models_override.apply_to(&mut config);
        }
        let available = if let Some(list) = &self.shared.opts.available_drivers {
            list.clone()
        } else {
            Self::discover_providers(config.env.clone())
                .await?
                .into_iter()
                .filter(|p| p.available)
                .map(|p| p.driver)
                .collect()
        };
        Ok((config, available))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use swarm_checks::ProjectCheckRegistry;
    use swarm_core::ids::{CommitSha, RepoId, RunId};
    use swarm_core::scheduler::RunState;
    use swarm_core::types::Rigour;
    use swarm_drivers::MockDriverExecutor;
    use swarm_store::{HubRepoEntry, HubRunEntry};

    use crate::{EngineManager, EngineOptions};

    #[tokio::test]
    async fn list_runs_and_active_count_read_hub_db_without_opening_run_dbs()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let dir = tempfile::tempdir()?;
        let hub_home = dir.path().join("hub");
        let mut opts = EngineOptions::new(hub_home.clone());
        opts.resume_runs = false;
        let engine = EngineManager::open(
            opts,
            Arc::new(MockDriverExecutor::default()),
            ProjectCheckRegistry::new(),
        )
        .await?;
        let repo_id = RepoId::parse("repo-fast")?;
        engine
            .hub()
            .register_repo(&HubRepoEntry {
                id: repo_id.clone(),
                name: "fast".to_owned(),
                path: dir.path().to_string_lossy().into_owned(),
                default_base_branch: "main".to_owned(),
                github_enabled: false,
                auto_land_pr: false,
                auto_babysit_pr: false,
                created_at_utc: "2026-12-01T00:00:00Z".to_owned(),
            })
            .await?;

        let done_id = RunId::parse("run-done")?;
        let live_id = RunId::parse("run-live")?;
        let base_sha = CommitSha::parse(&"a".repeat(40))?;
        for (id, state, unrep) in [
            (&done_id, RunState::Completed, 4),
            (&live_id, RunState::Running, 1),
        ] {
            engine
                .hub()
                .create_run(&HubRunEntry {
                    id: id.clone(),
                    repo_id: repo_id.clone(),
                    title: id.as_str().to_owned(),
                    goal: "test".to_owned(),
                    rigour: Rigour::Standard,
                    state,
                    base_branch: "main".to_owned(),
                    base_sha: base_sha.clone(),
                    run_branch: format!("swarm/{id}"),
                    run_root_path: dir.path().to_string_lossy().into_owned(),
                    max_cost_usd: None,
                    max_turns_per_worker: 20,
                    total_input_tokens: 0,
                    total_output_tokens: 0,
                    total_cost_usd: None,
                    unreported_cost_turns: unrep,
                    created_at_utc: "2026-12-01T00:00:00Z".to_owned(),
                    updated_at_utc: "2026-12-01T00:00:00Z".to_owned(),
                    finished_at_utc: state
                        .is_terminal()
                        .then(|| "2026-12-01T00:05:00Z".to_owned()),
                    applied_at_utc: None,
                })
                .await?;
            // Plant corrupt bytes where run.db would live: any open attempt would fail.
            let run_dir = hub_home.join("runs").join(id.as_str());
            std::fs::create_dir_all(&run_dir)?;
            std::fs::write(run_dir.join("run.db"), b"not a sqlite db")?;
        }

        let runs = engine.list_runs(None).await?;
        assert_eq!(runs.len(), 2);
        let done = runs
            .iter()
            .find(|r| r.id == done_id)
            .ok_or("missing done run")?;
        assert_eq!(done.unreported_cost_turns, 4);
        assert_eq!(engine.get_run(&done_id).await?.unreported_cost_turns, 4);
        assert_eq!(engine.active_run_count().await?, 1);
        assert!(engine.snapshot(&done_id).await.is_err());
        Ok(())
    }
}
pub(crate) mod progress;
