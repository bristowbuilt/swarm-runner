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
        let mut runs = self.shared.hub.list_runs(repo_id).await?;
        for run in &mut runs {
            self.hydrate_run_entry(run).await;
        }
        Ok(runs)
    }

    pub async fn get_run(&self, run_id: &RunId) -> Result<HubRunEntry, EngineError> {
        let mut entry = self.run_entry(run_id).await?;
        self.hydrate_run_entry(&mut entry).await;
        Ok(entry)
    }

    async fn hydrate_run_entry(&self, entry: &mut HubRunEntry) {
        if let Ok(snap) = self.snapshot(&entry.id).await {
            entry.unreported_cost_turns = snap.unreported_cost_turns;
        }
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
