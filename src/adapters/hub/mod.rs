mod advisor;
mod board;
#[cfg(test)]
mod hub_test;
pub mod lifecycle;
mod mechanic;
mod providers;
mod repos;
mod self_update;
mod settings;
mod store;
mod types;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use tokio::sync::broadcast;
use uuid::Uuid;

use crate::adapters::broker::SwarmBroker;
pub use crate::adapters::config::default_hub_home;
use crate::adapters::drivers::TurnExecutor;
use crate::adapters::integrations::IntegrationEndpoints;
use crate::core::advisor::DEFAULT_USER_MEMORY;
use crate::core::pr_babysit::{PrWatcherKey, PrWatcherRegistry};

use board::{reconcile_interrupted_blueprint_challenges, reconcile_interrupted_runs};
use repos::load_repos_file;

pub use store::AdvisorStore;
pub use types::{
    ActiveSwarm, AddedBatchTicket, BUILD_GIT_SHA, BUILD_TIME_UTC, ChatAttachment, ChatMessage,
    DaemonDiagnostics, DeleteSecretResponse, DiagnosticsReport, DiffFileStat, HubBoardCard,
    HubError, HubEvent, HumanMentionSummary, IncomingAttachment, MaterializeBlueprintResult,
    ModelsSettingsResponse, ProviderLoginResponse, ProviderSmokeTestRequest,
    ProviderSmokeTestResult, ProvidersSummary, RegisteredRepo, RemoteSettingsUpdateResponse,
    RepoAttention, RepoDiffSnapshot, RepoListEntry, RepoSnapshot, RunRecord,
    SaveModelsSettingsResponse, SaveSecretResponse, SelfUpdateStartResponse, StoredAttachment,
    SystemRestartResponse,
};

/// Multi-repo persistent Advisor & concurrent Swarm Hub runtime.
pub struct SwarmHub<E: TurnExecutor + 'static> {
    hub_home: PathBuf,
    base_url: RwLock<String>,
    executor: Arc<E>,
    repos: Mutex<Vec<RegisteredRepo>>,
    advisor_tokens: Mutex<HashMap<String, String>>,
    advisor_busy: Mutex<HashSet<String>>,
    blueprint_challenge_busy: Mutex<HashSet<(String, String)>>,
    /// Per-blueprint active Challenger Bearer token paired with whether a submission was recorded
    /// during this round (preventing duplicate rounds from a single Challenger turn).
    challenger_tokens: Mutex<HashMap<(String, String), (String, bool)>>,
    active_swarms: Mutex<HashMap<String, ActiveSwarm>>,
    active_logins: Mutex<HashMap<String, tokio::task::AbortHandle>>,
    historical_brokers: Mutex<HashMap<(String, String), Arc<SwarmBroker>>>,
    /// Serializes cold-cache `SwarmBroker` opens in `resolve_run_broker` so concurrent requests
    /// share a single broker instance without blocking warm cache hits.
    historical_broker_open: Mutex<()>,
    update_in_progress: Arc<AtomicBool>,
    integration_endpoints: RwLock<IntegrationEndpoints>,
    events_tx: broadcast::Sender<HubEvent>,
    watchdog_interval: Duration,
    /// Serializes design-check card syncs and owner answers, so a sync never sees an answer
    /// half-done. ponytail: one lock for every repo; per-run locks if this ever contends.
    design_checks_lock: Mutex<()>,
    /// In-process single-watcher exclusivity registry for active PR babysitters.
    pr_babysit_registry: Mutex<PrWatcherRegistry>,
    /// Abort handles for background PR babysitter polling tasks keyed by `PrWatcherKey`.
    pr_babysit_tasks: Mutex<HashMap<PrWatcherKey, tokio::task::AbortHandle>>,
}

impl<E: TurnExecutor + 'static> Drop for SwarmHub<E> {
    fn drop(&mut self) {
        if let Ok(mut tasks) = self.pr_babysit_tasks.lock() {
            for (_, handle) in tasks.drain() {
                handle.abort();
            }
        }
    }
}

impl<E: TurnExecutor + 'static> std::fmt::Debug for SwarmHub<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SwarmHub")
            .field("hub_home", &self.hub_home)
            .finish_non_exhaustive()
    }
}

impl<E: TurnExecutor + 'static> SwarmHub<E> {
    pub fn open(hub_home: PathBuf, executor: Arc<E>) -> Result<Self, HubError> {
        fs::create_dir_all(&hub_home)?;
        executor.bind_hub_home(&hub_home);
        let user_md = hub_home.join("user.md");
        if !user_md.is_file() {
            fs::write(&user_md, DEFAULT_USER_MEMORY)?;
        }
        let repos = load_repos_file(&hub_home.join("repos.json"))?;
        reconcile_interrupted_runs(&repos);
        reconcile_interrupted_blueprint_challenges(&repos);
        let mut tokens = HashMap::new();
        for repo in &repos {
            tokens.insert(repo.id.clone(), Uuid::new_v4().to_string());
        }
        let (events_tx, _) = broadcast::channel(512);
        Ok(Self {
            hub_home,
            base_url: RwLock::new("http://127.0.0.1:7742".to_owned()),
            executor,
            repos: Mutex::new(repos),
            advisor_tokens: Mutex::new(tokens),
            advisor_busy: Mutex::new(HashSet::new()),
            blueprint_challenge_busy: Mutex::new(HashSet::new()),
            challenger_tokens: Mutex::new(HashMap::new()),
            active_swarms: Mutex::new(HashMap::new()),
            active_logins: Mutex::new(HashMap::new()),
            historical_brokers: Mutex::new(HashMap::new()),
            historical_broker_open: Mutex::new(()),
            update_in_progress: Arc::new(AtomicBool::new(false)),
            integration_endpoints: RwLock::new(IntegrationEndpoints::from_env()),
            events_tx,
            watchdog_interval: Duration::from_secs(180),
            design_checks_lock: Mutex::new(()),
            pr_babysit_registry: Mutex::new(PrWatcherRegistry::new()),
            pr_babysit_tasks: Mutex::new(HashMap::new()),
        })
    }

    pub fn hub_home(&self) -> &Path {
        &self.hub_home
    }

    pub fn hub_port(&self) -> u16 {
        let base = self.base_url();
        base.rsplit_once(':')
            .and_then(|(_, rest)| rest.split('/').next())
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(7742)
    }

    pub fn set_base_url(&self, base_url: String) {
        if let Ok(mut guard) = self.base_url.write() {
            *guard = base_url;
        }
    }

    pub fn base_url(&self) -> String {
        self.base_url
            .read()
            .map_or_else(|_| "http://127.0.0.1:7742".to_owned(), |g| g.clone())
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<HubEvent> {
        self.events_tx.subscribe()
    }

    pub fn emit(&self, ev: HubEvent) {
        let _ = self.events_tx.send(ev);
    }

    pub fn verify_advisor_token(&self, repo_id: &str, token: &str) -> bool {
        self.advisor_tokens
            .lock()
            .ok()
            .and_then(|map| map.get(repo_id).cloned())
            .is_some_and(|expected| expected == token)
    }

    pub fn advisor_token(&self, repo_id: &str) -> Option<String> {
        self.advisor_tokens
            .lock()
            .ok()
            .and_then(|map| map.get(repo_id).cloned())
    }

    pub fn verify_challenger_token(&self, repo_id: &str, blueprint_id: &str, token: &str) -> bool {
        self.challenger_tokens
            .lock()
            .ok()
            .and_then(|map| {
                map.get(&(repo_id.to_owned(), blueprint_id.to_owned()))
                    .map(|(expected, _)| expected.clone())
            })
            .is_some_and(|expected| expected == token)
    }

    pub fn is_blueprint_challenge_busy(&self, repo_id: &str, blueprint_id: &str) -> bool {
        self.blueprint_challenge_busy
            .lock()
            .is_ok_and(|set| set.contains(&(repo_id.to_owned(), blueprint_id.to_owned())))
    }

    pub fn has_active_swarm(&self, repo_id: &str) -> bool {
        self.active_swarms
            .lock()
            .is_ok_and(|m| m.contains_key(repo_id))
    }

    pub fn active_swarm(&self, repo_id: &str) -> Option<ActiveSwarm> {
        self.active_swarms
            .lock()
            .ok()
            .and_then(|m| m.get(repo_id).cloned())
    }

    pub fn active_swarm_count(&self) -> usize {
        self.active_swarms.lock().map_or(0, |m| m.len())
    }

    pub fn is_update_in_progress(&self) -> bool {
        self.update_in_progress.load(Ordering::SeqCst)
    }

    pub fn set_integration_endpoints(&self, endpoints: IntegrationEndpoints) {
        if let Ok(mut guard) = self.integration_endpoints.write() {
            *guard = endpoints;
        }
    }

    pub fn integration_endpoints(&self) -> IntegrationEndpoints {
        self.integration_endpoints
            .read()
            .map_or_else(|_| IntegrationEndpoints::from_env(), |g| g.clone())
    }

    /// Returns the number of currently active in-process PR babysitter watcher leases.
    pub fn pr_babysit_active_count(&self) -> usize {
        self.pr_babysit_registry
            .lock()
            .map_or(0, |r| r.active_count())
    }

    /// Returns `true` if an in-process PR babysitter lease is currently active for `key`.
    pub fn is_pr_babysit_active(&self, key: &PrWatcherKey) -> bool {
        self.pr_babysit_registry
            .lock()
            .is_ok_and(|r| r.is_active(key))
    }

    /// Provides synchronized access to the in-process PR babysitter exclusivity registry.
    pub fn pr_babysit_registry(&self) -> &Mutex<PrWatcherRegistry> {
        &self.pr_babysit_registry
    }

    pub(crate) fn registered_repos(&self) -> Vec<RegisteredRepo> {
        self.repos.lock().map_or_else(|_| Vec::new(), |g| g.clone())
    }

    pub(crate) fn register_pr_babysit_task(
        &self,
        key: PrWatcherKey,
        handle: tokio::task::AbortHandle,
    ) {
        if let Ok(mut tasks) = self.pr_babysit_tasks.lock()
            && let Some(prev) = tasks.insert(key, handle)
        {
            prev.abort();
        }
    }

    pub(crate) fn release_pr_babysit_lease(&self, key: &PrWatcherKey) {
        if let Ok(mut tasks) = self.pr_babysit_tasks.lock()
            && let Some(handle) = tasks.remove(key)
        {
            handle.abort();
        }
        if let Ok(mut reg) = self.pr_babysit_registry.lock()
            && let Some(owner) = reg.active_owner(key).map(ToOwned::to_owned)
        {
            let _ = reg.release(key, &owner);
        }
    }
}
