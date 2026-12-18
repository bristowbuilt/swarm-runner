//! The read side of the engine control surface: snapshots, runs, decisions and the per-run
//! records (members, board, usage, events, council rounds), live or from `run.db` on disk.

use std::path::PathBuf;
use std::sync::Arc;

use swarm_checks::{BuildJobLimiter, CheckCache};
use swarm_core::council::CouncilRound;
use swarm_core::gates::ProofRecord;
use swarm_core::ids::{RepoId, RunId};
use swarm_core::ports::DomainEvent;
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

    pub async fn list_decisions(
        &self,
        run_id: Option<&RunId>,
    ) -> Result<Vec<HubDecisionEntry>, EngineError> {
        Ok(self.shared.hub.list_decisions(run_id).await?)
    }

    /// The run's members (never their MCP tokens).
    pub async fn list_members(&self, run_id: &RunId) -> Result<Vec<MemberRecord>, EngineError> {
        let rows = self.run_store(run_id).await?.list_members().await?;
        Ok(rows.into_iter().map(|row| row.record).collect())
    }

    /// Board messages, optionally of one `channel` and after `after_seq`.
    pub async fn list_messages(
        &self,
        run_id: &RunId,
        channel: Option<&str>,
        after_seq: Option<i64>,
    ) -> Result<Vec<BoardMessage>, EngineError> {
        let store = self.run_store(run_id).await?;
        Ok(store.list_messages(channel, after_seq).await?)
    }

    /// Turn usage rows; `with_text` also loads each turn's `final_text`.
    pub async fn list_turn_usage(
        &self,
        run_id: &RunId,
        with_text: bool,
    ) -> Result<Vec<TurnUsageRow>, EngineError> {
        let store = self.run_store(run_id).await?;
        Ok(store.list_turn_usage(with_text).await?)
    }

    /// The run's proofs (`proof-<id>`), oldest first; `with_output` also loads each output.
    pub async fn list_proofs(
        &self,
        run_id: &RunId,
        with_output: bool,
    ) -> Result<Vec<(i64, ProofRecord)>, EngineError> {
        Ok(self
            .run_store(run_id)
            .await?
            .list_proofs(with_output)
            .await?)
    }

    /// One proof's full record, output included.
    pub async fn get_proof(
        &self,
        run_id: &RunId,
        id: i64,
    ) -> Result<Option<ProofRecord>, EngineError> {
        Ok(self.run_store(run_id).await?.get_proof(id).await?)
    }

    /// One turn attempt (`turn-<id>`), final text included.
    pub async fn get_turn_usage(
        &self,
        run_id: &RunId,
        id: i64,
    ) -> Result<Option<TurnUsageRow>, EngineError> {
        Ok(self.run_store(run_id).await?.get_turn_usage(id).await?)
    }

    /// The run's persisted domain events after `after_seq`.
    pub async fn list_events(
        &self,
        run_id: &RunId,
        after_seq: Option<i64>,
    ) -> Result<Vec<StoredEvent>, EngineError> {
        Ok(self.run_store(run_id).await?.list_events(after_seq).await?)
    }

    pub async fn list_council_rounds(
        &self,
        run_id: &RunId,
    ) -> Result<Vec<CouncilRound>, EngineError> {
        Ok(self.run_store(run_id).await?.list_council_rounds().await?)
    }

    /// git and provider health.
    pub async fn doctor(&self) -> Result<DoctorReport, EngineError> {
        let git_version = gitx::git_version_line().await?;
        let git_ok = git_version
            .as_deref()
            .and_then(gitx::parse_git_version)
            .is_some_and(|v| v >= gitx::MIN_GIT);
        let global = self
            .shared
            .opts
            .global_config_path
            .clone()
            .unwrap_or_else(|| self.shared.opts.hub_home.join("config.toml"));
        let env_cfg = swarm_checks::load_global_config_layer(Some(&global))
            .map(|layer| swarm_core::config::EnvConfig {
                passthrough: layer.env.passthrough,
                path: layer.env.path,
            })
            .unwrap_or_default();
        let providers = tokio::task::spawn_blocking(move || {
            swarm_drivers::providers::discover_providers_with_env(&env_cfg)
        })
        .await
        .map_err(|e| EngineError::Preflight(format!("provider probe failed: {e}")))?;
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
}
