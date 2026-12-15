use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::{Notify, broadcast};

use crate::adapters::check_jobs::CheckJobRegistry;
use crate::adapters::config::{
    ConfigError, ModelsConfig, ProjectConfig, default_hub_home, load_or_detect_project_config,
};
use crate::adapters::git;
use crate::adapters::packs_loader::PacksLoader;
use crate::adapters::providers::resolve_effective_models_config_blocking;
use crate::adapters::store::{BoardStore, ChannelInfo, StoreError};
use crate::core::board::{BoardPost, MemberRecord, should_wake_member};
use crate::core::checks::{
    SourceFile, check_intra_layer_modules, check_layer_boundaries, check_manifest_purity,
};
use crate::core::completion::is_independent_qa_role;
use crate::core::error::CoreError;
use crate::core::escalation::{EscalationCategory, WORKTREE_FALLBACK_MARKER};
use crate::core::eval::{
    FINISHED_AT_UTC_META_KEY, PREMATURE_PARKS_META_KEY, RUN_OUTCOME_META_KEY,
    SPEC_REVISIONS_META_KEY, STARTED_AT_UTC_META_KEY, SWARM_RUNNER_VERSION_META_KEY,
    validate_run_outcome,
};
use crate::core::pdd::{
    InvariantSignOff, PddSpec, SignOffMode, authorize_unlocked_spec_mutation,
    validate_role_separation,
};
use crate::core::policy::{
    authorize_add_worker, authorize_kill, authorize_model_switch, authorize_set_plan,
    authorize_set_title, authorize_workspace_mode, role_requires_worktree, validate_owned_paths,
};
use crate::core::providers::model_fits_driver;
use crate::core::types::{
    ChannelName, MemberName, MemberState, ProofTier, RoleId, Seq, SwarmPlan, WakeMode,
    WorkflowMode, WorkspaceMode,
};

#[path = "broker_checks.rs"]
mod broker_checks;
#[path = "broker_cleanup.rs"]
mod broker_cleanup;
#[path = "broker_escalation.rs"]
mod broker_escalation;
#[path = "broker_gates.rs"]
mod broker_gates;
#[path = "broker_merge.rs"]
mod broker_merge;
#[path = "broker_notes.rs"]
mod broker_notes;
#[path = "broker_progress.rs"]
mod broker_progress;
#[path = "broker_watchdog.rs"]
mod broker_watchdog;
pub use broker_cleanup::{
    RunCleanup, StagedCacheDirs, WORKER_BRANCHES_META_KEY, async_trash_offloads_total,
    drain_async_trash_cleanups, parse_worker_branches, pending_async_trash_cleanups,
    stage_heavy_cache_dirs, worktree_trash_root,
};
pub use broker_escalation::{DesignCheckAnswer, EscalationRequest};
pub use broker_gates::LegacyPddVerificationArgs;
pub use broker_merge::{MergeReport, MergeStatus, StopReason};
pub use broker_notes::MAX_NOTES_BYTES;
pub use broker_progress::{
    DecisionLink, RunProgress, RunState, Stage, TicketProgress, TicketStatus,
};

pub const MAX_ACTIVITY_PER_MEMBER: usize = 50;
const MAX_PIGGYBACK_POSTS: usize = 20;
const MAX_PIGGYBACK_TEXT_CHARS: usize = 400;

/// Concise summary of an unread peer post piggybacked onto a `post_message` response so workers
/// immediately notice messages that crossed mid-turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct PiggybackedPost {
    pub(crate) seq: Seq,
    pub(crate) channel: ChannelName,
    pub(crate) sender: MemberName,
    pub(crate) text: String,
}

/// Unread peer posts collected right after `actor` posts a message on a channel.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(crate) struct PiggybackedUnread {
    pub(crate) unread_in_channel: Vec<PiggybackedPost>,
    pub(crate) unread_mentions: Vec<PiggybackedPost>,
}

fn truncate_piggyback_text(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

/// Board meta key recording explicit owner consent to run builders/testers in `workspace: "inherit"`.
pub const WORKTREE_INHERIT_CONSENT_META_KEY: &str = "worktree_inherit_consent";

/// Board meta key storing the last git worktree error so an inherit refusal can quote the real cause.
const LAST_WORKTREE_ERROR_META_KEY: &str = "last_worktree_error";

#[derive(Debug, Error)]
pub enum BrokerError {
    #[error(transparent)]
    Core(#[from] CoreError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("git error: {0}")]
    Git(#[from] git::GitError),
    #[error("config error: {0}")]
    Config(#[from] ConfigError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("internal lock poisoned: {0}")]
    LockPoisoned(String),
    #[error("{0}")]
    CheckJob(String),
}

/// Bounded per-member activity entry surfaced by `GET /board` for the Web Command Center.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityEntry {
    pub kind: String,
    pub summary: String,
    pub timestamp_utc: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddedWorker {
    pub name: MemberName,
    pub role: RoleId,
    pub brief: String,
    pub model: String,
    pub workspace_path: String,
    pub auth_token: String,
    pub brief_seq: Seq,
    pub fork_from: Option<MemberName>,
    #[serde(default)]
    pub start_parked: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddWorkerParams {
    pub name: String,
    pub role: RoleId,
    pub brief: String,
    pub model: Option<String>,
    pub workspace: WorkspaceMode,
    pub channels: Vec<String>,
    #[serde(default)]
    pub fork: Option<String>,
    #[serde(default)]
    pub owned_paths: Vec<String>,
}

/// Live lifecycle & board events broadcast to the supervisor and Web UI.
#[derive(Debug, Clone)]
pub enum BrokerEvent {
    WorkerAdded(AddedWorker),
    WorkerKilled {
        name: MemberName,
    },
    ModelSwitched {
        name: MemberName,
        model: String,
    },
    PostCreated(BoardPost),
    WorkerActivity {
        member: MemberName,
        kind: String,
        summary: String,
    },
    PlanUpdated(SwarmPlan),
    EscalationRequested(EscalationRequest),
}

const GIT_GATE_CACHE_MAX_ENTRIES: usize = 2048;

/// Bounded in-memory cache of strictly immutable, full-SHA-keyed git facts.
/// Never caches symbolic refs (`HEAD`, branch names) or working-tree state.
#[derive(Debug, Default)]
pub(crate) struct GitGateCache {
    pub committed_diff: HashMap<(String, String), Vec<String>>,
    pub commits_between: HashMap<(String, String), Vec<String>>,
    pub is_ancestor: HashMap<(String, String), bool>,
}

/// Event-driven async broker owning the SQLite board, zero-cost `swarm_wait` wakeups,
/// worktree lifecycle, PDD locks, and the zero-token stall watchdog.
#[derive(Debug, Clone)]
pub struct SwarmBroker {
    store: Arc<Mutex<BoardStore>>,
    notify: Arc<Notify>,
    events: broadcast::Sender<BrokerEvent>,
    activity: Arc<Mutex<BTreeMap<String, VecDeque<ActivityEntry>>>>,
    watchdog_state: Arc<Mutex<broker_watchdog::WatchdogActivityState>>,
    awaiting_user_hook: Arc<broker_watchdog::AwaitingUserHook>,
    /// Serializes mid-run ticket adds, terminal `[done]` gate+post, and `plan.json` writes.
    batch_lifecycle_lock: Arc<Mutex<()>>,
    pub(crate) git_gate_cache: Arc<Mutex<GitGateCache>>,
    check_jobs: Arc<CheckJobRegistry>,
    /// Providers the last probe found ready; `None` until a probe result is recorded.
    known_healthy_providers: Arc<Mutex<Option<Vec<crate::core::providers::ProviderId>>>>,
    repo_root: PathBuf,
    run_dir: PathBuf,
    hub_home: Option<PathBuf>,
    project_config: ProjectConfig,
    models_config: ModelsConfig,
    packs: PacksLoader,
}

impl SwarmBroker {
    pub fn open(repo_root: PathBuf, run_dir: PathBuf) -> Result<(Self, String), BrokerError> {
        let hub_home = default_hub_home();
        Self::open_for_hub(repo_root, run_dir, &hub_home)
    }

    pub fn open_for_hub(
        repo_root: PathBuf,
        run_dir: PathBuf,
        hub_home: &Path,
    ) -> Result<(Self, String), BrokerError> {
        let (models_config, _source) =
            resolve_effective_models_config_blocking(Some(&repo_root), hub_home)?;
        let (mut broker, tok) = Self::open_with_models_config(repo_root, run_dir, models_config)?;
        broker.hub_home = Some(hub_home.to_path_buf());
        Ok((broker, tok))
    }

    pub fn open_with_models_config(
        repo_root: PathBuf,
        run_dir: PathBuf,
        models_config: ModelsConfig,
    ) -> Result<(Self, String), BrokerError> {
        let db_path = run_dir.join("run.db");
        let store = BoardStore::open(&db_path)?;
        let project_config = load_or_detect_project_config(&repo_root).unwrap_or_default();
        let packs = PacksLoader::default_from_env_or_cwd();

        store.set_meta("repo_root", &repo_root.to_string_lossy())?;
        if store.get_meta("base_sha")?.is_none() {
            if let Ok(head) = git::head_sha(&repo_root) {
                store.set_meta("base_sha", &head)?;
                if let Some(branch) = git::current_branch(&repo_root) {
                    store.set_meta(broker_merge::BASE_BRANCH_META_KEY, &branch)?;
                }
            }
        }
        if store.get_meta("proof_tier")?.is_none() {
            store.set_proof_tier(project_config.project.proof_tier)?;
        }

        let coord_name = MemberName::coordinator();
        let is_new_run = store.get_member(&coord_name)?.is_none();
        if is_new_run {
            stamp_initial_telemetry_meta(&store)?;
        }
        let coord_token = if is_new_run {
            let coord_model = models_config.resolve(RoleId::Coordinator).model;
            let coord = MemberRecord {
                name: coord_name,
                role: RoleId::Coordinator,
                parent: None,
                model: coord_model,
                workspace_mode: WorkspaceMode::Inherit,
                workspace_path: repo_root.to_string_lossy().to_string(),
                channels: vec![ChannelName::main()],
                state: MemberState::Working,
                wake_mode: WakeMode::Working,
                wait_since: Seq::ZERO,
                last_read_seq: Seq::ZERO,
                last_post_seq: Seq::ZERO,
                last_error: None,
                owned_paths: Vec::new(),
            };
            store.insert_member(&coord)?
        } else {
            store
                .get_member_auth_token(&coord_name)?
                .unwrap_or_default()
        };

        let (events, _) = broadcast::channel(1024);
        Ok((
            Self {
                store: Arc::new(Mutex::new(store)),
                notify: Arc::new(Notify::new()),
                events,
                activity: Arc::new(Mutex::new(BTreeMap::new())),
                watchdog_state: Arc::new(Mutex::new(
                    broker_watchdog::WatchdogActivityState::default(),
                )),
                awaiting_user_hook: Arc::new(broker_watchdog::AwaitingUserHook::default()),
                batch_lifecycle_lock: Arc::new(Mutex::new(())),
                git_gate_cache: Arc::new(Mutex::new(GitGateCache::default())),
                check_jobs: Arc::new(CheckJobRegistry::new()),
                known_healthy_providers: Arc::new(Mutex::new(None)),
                repo_root,
                run_dir,
                hub_home: None,
                project_config,
                models_config,
                packs,
            },
            coord_token,
        ))
    }

    pub fn open_in_memory(
        repo_root: PathBuf,
        run_dir: PathBuf,
    ) -> Result<(Self, String), BrokerError> {
        let hub_home = default_hub_home();
        Self::open_in_memory_for_hub(repo_root, run_dir, &hub_home)
    }

    pub fn open_in_memory_for_hub(
        repo_root: PathBuf,
        run_dir: PathBuf,
        hub_home: &Path,
    ) -> Result<(Self, String), BrokerError> {
        let (models_config, _source) =
            resolve_effective_models_config_blocking(Some(&repo_root), hub_home)?;
        let (mut broker, tok) =
            Self::open_in_memory_with_models_config(repo_root, run_dir, models_config)?;
        broker.hub_home = Some(hub_home.to_path_buf());
        Ok((broker, tok))
    }

    pub fn open_in_memory_with_models_config(
        repo_root: PathBuf,
        run_dir: PathBuf,
        models_config: ModelsConfig,
    ) -> Result<(Self, String), BrokerError> {
        let store = BoardStore::open_in_memory()?;
        let project_config = load_or_detect_project_config(&repo_root).unwrap_or_default();
        let packs = PacksLoader::default_from_env_or_cwd();
        store.set_proof_tier(project_config.project.proof_tier)?;
        stamp_initial_telemetry_meta(&store)?;
        if let Ok(head) = git::head_sha(&repo_root) {
            store.set_meta("base_sha", &head)?;
        }
        if let Some(branch) = git::current_branch(&repo_root) {
            store.set_meta(broker_merge::BASE_BRANCH_META_KEY, &branch)?;
        }

        let coord = MemberRecord {
            name: MemberName::coordinator(),
            role: RoleId::Coordinator,
            parent: None,
            model: models_config.resolve(RoleId::Coordinator).model,
            workspace_mode: WorkspaceMode::Inherit,
            workspace_path: repo_root.to_string_lossy().to_string(),
            channels: vec![ChannelName::main()],
            state: MemberState::Working,
            wake_mode: WakeMode::Working,
            wait_since: Seq::ZERO,
            last_read_seq: Seq::ZERO,
            last_post_seq: Seq::ZERO,
            last_error: None,
            owned_paths: Vec::new(),
        };
        let coord_token = store.insert_member(&coord)?;
        let (events, _) = broadcast::channel(1024);

        Ok((
            Self {
                store: Arc::new(Mutex::new(store)),
                notify: Arc::new(Notify::new()),
                events,
                activity: Arc::new(Mutex::new(BTreeMap::new())),
                watchdog_state: Arc::new(Mutex::new(
                    broker_watchdog::WatchdogActivityState::default(),
                )),
                awaiting_user_hook: Arc::new(broker_watchdog::AwaitingUserHook::default()),
                batch_lifecycle_lock: Arc::new(Mutex::new(())),
                git_gate_cache: Arc::new(Mutex::new(GitGateCache::default())),
                check_jobs: Arc::new(CheckJobRegistry::new()),
                known_healthy_providers: Arc::new(Mutex::new(None)),
                repo_root,
                run_dir,
                hub_home: None,
                project_config,
                models_config,
                packs,
            },
            coord_token,
        ))
    }

    pub fn repo_root(&self) -> &Path {
        &self.repo_root
    }

    pub fn run_dir(&self) -> &Path {
        &self.run_dir
    }

    pub fn project_config(&self) -> &ProjectConfig {
        &self.project_config
    }

    pub fn models_config(&self) -> &ModelsConfig {
        &self.models_config
    }

    /// Persistent per-broker registry coordinating in-flight and recently completed check jobs.
    pub fn check_jobs(&self) -> &Arc<CheckJobRegistry> {
        &self.check_jobs
    }

    pub fn packs(&self) -> &PacksLoader {
        &self.packs
    }

    pub(crate) fn effective_hub_home(&self) -> PathBuf {
        self.hub_home.clone().unwrap_or_else(default_hub_home)
    }

    pub fn set_goal(&self, goal: &str) -> Result<(), BrokerError> {
        let store = self.lock_store()?;
        store.set_meta("goal", goal)?;
        Ok(())
    }

    pub fn get_goal(&self) -> Result<Option<String>, BrokerError> {
        let store = self.lock_store()?;
        Ok(store.get_meta("goal")?)
    }

    /// Returns the starting commit SHA (`base_sha`) recorded when this run was opened.
    pub fn base_sha(&self) -> Result<Option<String>, BrokerError> {
        let store = self.lock_store()?;
        Ok(store.get_meta("base_sha")?)
    }

    /// Returns the branch name recorded on the repository root when this run was opened.
    pub fn base_branch(&self) -> Result<Option<String>, BrokerError> {
        let store = self.lock_store()?;
        Ok(store.get_meta(broker_merge::BASE_BRANCH_META_KEY)?)
    }

    /// Stamps `meta["finished_at_utc"]` and `meta["run_outcome"]` (`completed`, `interrupted`,
    /// `stopped`, or `failed`) when the swarm run terminates.
    pub fn record_run_finished(&self, outcome: &str) -> Result<(), BrokerError> {
        let canonical = validate_run_outcome(outcome)?;
        let finished_at = Utc::now().to_rfc3339();
        let guard = self.lock_store()?;
        guard.atomically(|store| {
            store.set_meta(RUN_OUTCOME_META_KEY, canonical)?;
            store.set_meta(FINISHED_AT_UTC_META_KEY, &finished_at)?;
            Ok(())
        })
    }

    /// Increments the integer `meta["premature_parks"]` counter in `run.db` and returns the
    /// updated total.
    pub fn increment_premature_parks(&self) -> Result<u64, BrokerError> {
        let guard = self.lock_store()?;
        guard.atomically(|store| {
            let current = store
                .get_meta(PREMATURE_PARKS_META_KEY)?
                .and_then(|raw| raw.trim().parse::<u64>().ok())
                .unwrap_or(0);
            let next = current.saturating_add(1);
            store.set_meta(PREMATURE_PARKS_META_KEY, &next.to_string())?;
            Ok(next)
        })
    }

    /// Returns commits in `base..head` that are not covered by any standing independent approval
    /// and were not created by the swarm merge queue.
    pub fn unapproved_commits_since_base(
        &self,
        base: &str,
        head: &str,
    ) -> Result<Vec<String>, BrokerError> {
        let ledger = self.get_verification_ledger()?;
        let builders = self.builder_tips()?;
        Ok(self.unreviewed_commits(base, head, &ledger, &builders))
    }

    /// Reads PDD specs and member records under a single SQLite store lock.
    pub(crate) fn specs_and_members(
        &self,
    ) -> Result<(Vec<PddSpec>, Vec<MemberRecord>), BrokerError> {
        let guard = self.lock_store()?;
        let specs = guard.list_pdd_specs()?;
        let members = guard.list_members()?;
        Ok((specs, members))
    }

    /// Cached `git diff --name-only <base_sha>..<head_sha>` keyed strictly by immutable full commit SHAs.
    pub(crate) fn cached_committed_diff_files(
        &self,
        base_sha: &str,
        head_sha: &str,
    ) -> Result<Vec<String>, git::GitError> {
        let cacheable = git::is_full_hex_sha(base_sha) && git::is_full_hex_sha(head_sha);
        let key = cacheable.then(|| (base_sha.to_owned(), head_sha.to_owned()));
        if let Some(k) = &key
            && let Ok(cache) = self.git_gate_cache.lock()
            && let Some(cached) = cache.committed_diff.get(k)
        {
            return Ok(cached.clone());
        }
        let files = git::committed_diff_files(&self.repo_root, base_sha, head_sha)?;
        if let Some(k) = key
            && let Ok(mut cache) = self.git_gate_cache.lock()
        {
            if cache.committed_diff.len() >= GIT_GATE_CACHE_MAX_ENTRIES {
                cache.committed_diff.clear();
            }
            cache.committed_diff.insert(k, files.clone());
        }
        Ok(files)
    }

    /// Cached `git rev-list <head_sha> ^<base_sha>` keyed strictly by immutable full commit SHAs.
    pub(crate) fn cached_commits_between(
        &self,
        base_sha: &str,
        head_sha: &str,
    ) -> Result<Vec<String>, git::GitError> {
        let cacheable = git::is_full_hex_sha(base_sha) && git::is_full_hex_sha(head_sha);
        let key = cacheable.then(|| (base_sha.to_owned(), head_sha.to_owned()));
        if let Some(k) = &key
            && let Ok(cache) = self.git_gate_cache.lock()
            && let Some(cached) = cache.commits_between.get(k)
        {
            return Ok(cached.clone());
        }
        let commits = git::commits_not_covered(&self.repo_root, base_sha, head_sha, &[])?;
        if let Some(k) = key
            && let Ok(mut cache) = self.git_gate_cache.lock()
        {
            if cache.commits_between.len() >= GIT_GATE_CACHE_MAX_ENTRIES {
                cache.commits_between.clear();
            }
            cache.commits_between.insert(k, commits.clone());
        }
        Ok(commits)
    }

    /// Cached `git merge-base --is-ancestor <ancestor_sha> <descendant_sha>` keyed strictly by
    /// immutable full commit SHAs. Symbolic refs (`HEAD`, branch names) are never cached.
    pub(crate) fn cached_is_ancestor(&self, ancestor_sha: &str, descendant_sha: &str) -> bool {
        let cacheable = git::is_full_hex_sha(ancestor_sha) && git::is_full_hex_sha(descendant_sha);
        let key = cacheable.then(|| (ancestor_sha.to_owned(), descendant_sha.to_owned()));
        if let Some(k) = &key
            && let Ok(cache) = self.git_gate_cache.lock()
            && let Some(&cached) = cache.is_ancestor.get(k)
        {
            return cached;
        }
        let result = git::is_ancestor(&self.repo_root, ancestor_sha, descendant_sha);
        if let Some(k) = key
            && let Ok(mut cache) = self.git_gate_cache.lock()
        {
            if cache.is_ancestor.len() >= GIT_GATE_CACHE_MAX_ENTRIES {
                cache.is_ancestor.clear();
            }
            cache.is_ancestor.insert(k, result);
        }
        result
    }

    /// Returns `true` iff the owner explicitly consented to running builders/testers in
    /// `workspace: "inherit"` on this run.
    pub fn has_inherit_workspace_consent(&self) -> Result<bool, BrokerError> {
        let store = self.lock_store()?;
        Ok(store
            .get_meta(WORKTREE_INHERIT_CONSENT_META_KEY)?
            .is_some_and(|v| v == "true"))
    }

    /// Persists the owner's worktree-fallback consent decision in `run.db` metadata.
    pub fn set_inherit_workspace_consent(&self, consented: bool) -> Result<(), BrokerError> {
        let store = self.lock_store()?;
        store.set_meta(
            WORKTREE_INHERIT_CONSENT_META_KEY,
            if consented { "true" } else { "false" },
        )?;
        Ok(())
    }

    pub fn list_members_with_tokens(&self) -> Result<Vec<(MemberRecord, String)>, BrokerError> {
        let store = self.lock_store()?;
        Ok(store.list_members_with_tokens()?)
    }

    pub fn latest_seq(&self) -> Result<Seq, BrokerError> {
        let store = self.lock_store()?;
        Ok(store.latest_seq()?)
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<BrokerEvent> {
        self.events.subscribe()
    }

    pub fn emit_activity(&self, member: MemberName, kind: String, summary: String) {
        self.record_turn_heartbeat(&member);
        let entry = ActivityEntry {
            kind: kind.clone(),
            summary: summary.clone(),
            timestamp_utc: Utc::now().to_rfc3339(),
        };
        if let Ok(mut map) = self.activity.lock() {
            let ring = map.entry(member.as_str().to_owned()).or_default();
            while ring.len() >= MAX_ACTIVITY_PER_MEMBER {
                ring.pop_front();
            }
            ring.push_back(entry);
        }
        let _ = self.events.send(BrokerEvent::WorkerActivity {
            member,
            kind,
            summary,
        });
    }

    pub fn activity_snapshot(&self) -> BTreeMap<String, Vec<ActivityEntry>> {
        let Ok(map) = self.activity.lock() else {
            return BTreeMap::new();
        };
        map.iter()
            .map(|(member, entries)| (member.clone(), entries.iter().cloned().collect()))
            .collect()
    }

    pub fn set_proof_tier(&self, tier: ProofTier) -> Result<(), BrokerError> {
        let guard = self.lock_store()?;
        guard.set_proof_tier(tier)?;
        Ok(())
    }

    pub fn set_member_state(
        &self,
        name: &MemberName,
        state: MemberState,
        last_error: Option<String>,
    ) -> Result<(), BrokerError> {
        let guard = self.lock_store()?;
        let mut member = guard
            .get_member(name)?
            .ok_or_else(|| CoreError::MemberNotFound { name: name.clone() })?;
        if member.state == MemberState::Killed {
            return Ok(());
        }
        member.state = state;
        member.wake_mode = match state {
            MemberState::Working => WakeMode::Working,
            MemberState::Waiting | MemberState::Stopped | MemberState::Killed => WakeMode::Mentions,
        };
        member.last_error = last_error;
        guard.update_member(&member)?;
        Ok(())
    }

    pub(super) fn lock_store(&self) -> Result<MutexGuard<'_, BoardStore>, BrokerError> {
        self.store
            .lock()
            .map_err(|err| BrokerError::LockPoisoned(err.to_string()))
    }

    pub fn resolve_member_by_token(
        &self,
        token: &str,
    ) -> Result<Option<MemberRecord>, BrokerError> {
        let guard = self.lock_store()?;
        // A killed member's token stops working with the member.
        Ok(guard
            .resolve_member_by_token(token)?
            .filter(|m| m.state != MemberState::Killed))
    }

    pub fn set_title(&self, actor: &MemberName, title: &str) -> Result<(), BrokerError> {
        authorize_set_title(actor)?;
        let guard = self.lock_store()?;
        guard.set_meta("title", title.trim())?;
        Ok(())
    }

    pub fn get_title(&self) -> Result<Option<String>, BrokerError> {
        let guard = self.lock_store()?;
        Ok(guard.get_meta("title")?)
    }

    /// Acquires the broker's batch lifecycle mutex, serializing mid-run ticket adds against
    /// concurrent adds, terminal `[done]` completion gates, and `plan.json` writes.
    pub fn lock_batch_lifecycle(&self) -> Result<MutexGuard<'_, ()>, BrokerError> {
        self.batch_lifecycle_lock
            .lock()
            .map_err(|err| BrokerError::LockPoisoned(err.to_string()))
    }

    /// Coordinator-only update of `<run_dir>/plan.json` via atomic write-and-rename,
    /// broadcasting `BrokerEvent::PlanUpdated` to connected Web UI clients.
    pub fn set_plan(&self, actor: &MemberName, plan: SwarmPlan) -> Result<SwarmPlan, BrokerError> {
        let guard = self.lock_batch_lifecycle()?;
        self.set_plan_with_lock(actor, plan, &guard)
    }

    /// Same as [`Self::set_plan`] when the caller already holds [`Self::lock_batch_lifecycle`].
    pub(crate) fn set_plan_with_lock(
        &self,
        actor: &MemberName,
        plan: SwarmPlan,
        _lifecycle_guard: &MutexGuard<'_, ()>,
    ) -> Result<SwarmPlan, BrokerError> {
        authorize_set_plan(actor)?;
        let mut plan_value = serde_json::to_value(&plan)?;
        if let Some(jev_summary) = self.jev_status_summary()?
            && let Some(obj) = plan_value.as_object_mut()
        {
            obj.insert("jev".to_owned(), serde_json::to_value(&jev_summary)?);
        }
        let bytes = serde_json::to_vec_pretty(&plan_value)?;
        self.write_plan_json_bytes(&bytes)?;
        let _ = self.events.send(BrokerEvent::PlanUpdated(plan.clone()));
        Ok(plan)
    }

    /// Best-effort atomic refresh of the `"jev"` section in an already-written `plan.json` when
    /// new Jev receipts are appended mid-run (e.g. `t=spec` after initial `plan.json` creation).
    pub(crate) fn refresh_plan_json_jev_if_present(&self) -> Result<(), BrokerError> {
        let final_path = self.run_dir.join("plan.json");
        if !final_path.is_file() {
            return Ok(());
        }
        let _guard = self.lock_batch_lifecycle()?;
        let Some(jev_summary) = self.jev_status_summary()? else {
            return Ok(());
        };
        let Ok(raw) = std::fs::read(&final_path) else {
            return Ok(());
        };
        let Ok(mut val) = serde_json::from_slice::<serde_json::Value>(&raw) else {
            return Ok(());
        };
        if let Some(obj) = val.as_object_mut() {
            obj.insert("jev".to_owned(), serde_json::to_value(&jev_summary)?);
            let bytes = serde_json::to_vec_pretty(&val)?;
            self.write_plan_json_bytes(&bytes)?;
        }
        Ok(())
    }

    fn write_plan_json_bytes(&self, bytes: &[u8]) -> Result<(), BrokerError> {
        std::fs::create_dir_all(&self.run_dir)?;
        let tmp_path = self
            .run_dir
            .join(format!(".plan.json.{}.tmp", uuid::Uuid::new_v4()));
        std::fs::write(&tmp_path, bytes)?;
        let final_path = self.run_dir.join("plan.json");
        if let Err(err) = std::fs::rename(&tmp_path, &final_path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(BrokerError::Io(err));
        }
        Ok(())
    }

    pub fn create_channel(
        &self,
        actor: &MemberName,
        name: &str,
        topic: &str,
    ) -> Result<ChannelName, BrokerError> {
        let ch = ChannelName::parse(name)?;
        let guard = self.lock_store()?;
        guard.create_channel(&ch, topic, actor)?;
        Ok(ch)
    }

    pub fn archive_channel(&self, name: &str) -> Result<ChannelName, BrokerError> {
        let ch = ChannelName::parse(name)?;
        if ch.is_main() {
            return Err(BrokerError::Core(CoreError::InvalidChannelName {
                name: name.to_owned(),
                reason: "cannot archive 'main'",
            }));
        }
        let guard = self.lock_store()?;
        guard.archive_channel(&ch)?;
        Ok(ch)
    }

    pub fn list_channels(&self) -> Result<Vec<ChannelInfo>, BrokerError> {
        let guard = self.lock_store()?;
        Ok(guard.list_channels()?)
    }

    /// A scout is read-only; a helper it added could write for it.
    fn refuse_add_by_scout(&self, actor: &MemberName) -> Result<(), BrokerError> {
        self.refuse_scout(
            actor,
            "swarm.add",
            "a scout is read-only and cannot add workers; ask the coordinator",
        )
    }

    /// Refuses `action` when `actor` is a scout, which is read-only; `reason` says why.
    pub(crate) fn refuse_scout(
        &self,
        actor: &MemberName,
        action: &'static str,
        reason: &str,
    ) -> Result<(), BrokerError> {
        let actor_role = self.lock_store()?.get_member(actor)?.map(|m| m.role);
        if actor_role == Some(RoleId::Scout) {
            return Err(CoreError::PermissionDenied {
                actor: actor.to_string(),
                action,
                reason: reason.to_owned(),
            }
            .into());
        }
        Ok(())
    }

    /// Adds a worker, provisions its `workspace: "share"` git worktree if requested, posts its
    /// public `@name <brief>` on the board, and notifies waiting listeners.
    pub fn add_worker(
        &self,
        actor: &MemberName,
        params: AddWorkerParams,
    ) -> Result<AddedWorker, BrokerError> {
        self.add_worker_on_ticket(actor, params, None)
    }

    /// As [`Self::add_worker`], putting a builder or verifier on `ticket` (by default the run's
    /// only ticket). A verifier on a ticket may sign off only that ticket's builders.
    pub fn add_worker_on_ticket(
        &self,
        actor: &MemberName,
        params: AddWorkerParams,
        ticket: Option<&str>,
    ) -> Result<AddedWorker, BrokerError> {
        self.add_worker_on_ticket_with_options(actor, params, ticket, false)
    }

    /// As [`Self::add_worker_on_ticket`], with optional `start_parked`: when `true`, registers the
    /// worker directly in `MemberState::Waiting` with an informational `[fyi]` brief post so it
    /// burns 0 idle turns and triggers 0 false stall findings until its first actionable `@mention`.
    pub fn add_worker_on_ticket_with_options(
        &self,
        actor: &MemberName,
        params: AddWorkerParams,
        ticket: Option<&str>,
        start_parked: bool,
    ) -> Result<AddedWorker, BrokerError> {
        let worker_name = MemberName::parse_worker(&params.name)?;
        let mode = self.get_workflow_mode()?;
        self.authorize_add_on_ticket(actor, ticket, &worker_name, params.role, mode)?;
        validate_owned_paths(&params.owned_paths)?;
        let model = match params.model.filter(|m| !m.trim().is_empty()) {
            Some(explicit) => explicit,
            None => self.resolve_worker_model(params.role, ticket)?,
        };

        let parsed_channels = parse_worker_channels(&params.channels)?;
        let primary_channel = parsed_channels[0].clone();
        let fork_from = match params.fork.as_deref() {
            Some(raw) if !raw.trim().is_empty() => Some(MemberName::parse_any(raw)?),
            _ => None,
        };

        // Scouts are read-only and read the main checkout: no worktree, no branch.
        let workspace = if params.role == RoleId::Scout {
            WorkspaceMode::Inherit
        } else {
            params.workspace
        };
        let worktree_start =
            self.resolve_builder_worktree_base(params.role, ticket, &parsed_channels, mode)?;
        let workspace_path = self.provision_worker_workspace(
            actor,
            &worker_name,
            params.role,
            workspace,
            &primary_channel,
            &worktree_start,
        )?;

        let worker_base_sha = git::head_sha(Path::new(&workspace_path))
            .or_else(|_| git::head_sha(&self.repo_root))
            .ok();

        let (auth_token, brief_post) = {
            let guard = self.lock_store()?;
            for ch in &parsed_channels {
                guard.create_channel(ch, "", actor)?;
            }
            let head = guard.head_seq()?;
            let mut record = MemberRecord {
                name: worker_name.clone(),
                role: params.role,
                parent: Some(actor.clone()),
                model: model.clone(),
                workspace_mode: workspace,
                workspace_path: workspace_path.clone(),
                channels: parsed_channels,
                state: if start_parked {
                    MemberState::Waiting
                } else {
                    MemberState::Working
                },
                wake_mode: if start_parked {
                    WakeMode::Mentions
                } else {
                    WakeMode::Working
                },
                wait_since: head,
                last_read_seq: head,
                last_post_seq: Seq::ZERO,
                last_error: None,
                owned_paths: params.owned_paths,
            };
            let token = guard.insert_member(&record)?;
            Self::record_worker_ticket_and_base_in(
                &guard,
                mode,
                ticket,
                &worker_name,
                params.role,
                worker_base_sha.as_deref(),
            )?;
            let post = Self::append_worker_brief_in(
                &guard,
                &primary_channel,
                actor,
                &mut record,
                params.brief.trim(),
                start_parked,
            )?;
            (token, post)
        };

        let added = AddedWorker {
            name: worker_name,
            role: params.role,
            brief: params.brief,
            model,
            workspace_path,
            auth_token,
            brief_seq: brief_post.seq,
            fork_from,
            start_parked,
        };

        let _ = self.events.send(BrokerEvent::PostCreated(brief_post));
        let _ = self.events.send(BrokerEvent::WorkerAdded(added.clone()));
        self.notify.notify_waiters();

        Ok(added)
    }

    /// Registers a blind council judge directly in a physically `.swarm/`-free materialized
    /// snapshot workspace (never the repo root) and broadcasts `WorkerAdded` for supervision.
    pub(crate) fn add_council_judge_worker(
        &self,
        actor: &MemberName,
        name: &str,
        model: &str,
        snapshot_dir: &Path,
        brief: &str,
    ) -> Result<AddedWorker, BrokerError> {
        if !actor.is_coordinator() {
            return Err(BrokerError::Core(CoreError::PermissionDenied {
                actor: actor.as_str().to_owned(),
                action: "council_start",
                reason: "only @coordinator may spawn blind council judges".to_owned(),
            }));
        }
        let worker_name = MemberName::parse_worker(name)?;
        let workspace_path = snapshot_dir.to_string_lossy().into_owned();
        let primary_channel = ChannelName::main();
        let (auth_token, brief_post) = {
            let guard = self.lock_store()?;
            let head = guard.head_seq()?;
            let mut record = MemberRecord {
                name: worker_name.clone(),
                role: RoleId::Reviewer,
                parent: Some(actor.clone()),
                model: model.to_owned(),
                workspace_mode: WorkspaceMode::Inherit,
                workspace_path: workspace_path.clone(),
                channels: vec![primary_channel.clone()],
                state: MemberState::Working,
                wake_mode: WakeMode::Working,
                wait_since: head,
                last_read_seq: head,
                last_post_seq: Seq::ZERO,
                last_error: None,
                owned_paths: Vec::new(),
            };
            let token = guard.insert_member(&record)?;
            let post = Self::append_worker_brief_in(
                &guard,
                &primary_channel,
                actor,
                &mut record,
                brief.trim(),
                false,
            )?;
            (token, post)
        };

        let added = AddedWorker {
            name: worker_name,
            role: RoleId::Reviewer,
            brief: brief.to_owned(),
            model: model.to_owned(),
            workspace_path,
            auth_token,
            brief_seq: brief_post.seq,
            fork_from: None,
            start_parked: false,
        };
        let _ = self.events.send(BrokerEvent::PostCreated(brief_post));
        let _ = self.events.send(BrokerEvent::WorkerAdded(added.clone()));
        self.notify.notify_waiters();
        Ok(added)
    }

    /// Records which providers the last probe found ready, for worker model selection
    /// ([`Self::resolve_worker_model_with_healthy`]). `None` clears it: nothing is known, so no
    /// provider is skipped.
    pub fn set_known_healthy_providers(
        &self,
        healthy: Option<Vec<crate::core::providers::ProviderId>>,
    ) {
        if let Ok(mut known) = self.known_healthy_providers.lock() {
            *known = healthy;
        }
    }

    /// The providers recorded by [`Self::set_known_healthy_providers`].
    pub fn known_healthy_providers(&self) -> Option<Vec<crate::core::providers::ProviderId>> {
        self.known_healthy_providers
            .lock()
            .ok()
            .and_then(|known| known.clone())
    }

    /// Records the ready providers of a probe result (`catalog.providers` with `ready`) through
    /// [`Self::set_known_healthy_providers`]. A catalog with no ready provider records `None`
    /// (nothing known, so nothing is skipped): a machine or test with no provider CLI on `PATH`
    /// must select worker models as it did before any probe, never treat every provider as
    /// unhealthy.
    ///
    /// Production callers, none of which adds a probe of its own: the Hub's provider discovery
    /// (`SwarmHub::discover_providers`, for every active run) and
    /// [`Self::refresh_known_healthy_providers`]. Tests record a hand-built catalog here or call
    /// [`Self::set_known_healthy_providers`]; nothing probes a provider CLI unless one of those
    /// production callers runs.
    pub fn record_provider_catalog(&self, catalog: &crate::core::providers::ProviderCatalog) {
        let ready = ready_providers(catalog);
        self.set_known_healthy_providers((!ready.is_empty()).then_some(ready));
    }

    /// Probes the provider CLIs for this run's Hub home (blocking, bounded per probe, on a
    /// helper thread so it is safe inside a Tokio runtime), records the result with
    /// [`Self::record_provider_catalog`] and returns the ready providers.
    ///
    /// Called where a run already pays for a probe or starts for real:
    /// `council_submit{stage:"start"}` and `{stage:"spec_start"}` when the caller passes no
    /// provider list, and `swarm-runner mcp-serve` once at start, in the background. Opening a
    /// broker, `SwarmSupervisor::run` / `resume` and the Hub's run lifecycle do not call it, so
    /// a run under test never spawns provider CLIs and its model selection does not depend on
    /// what is installed on the machine; a council launch given a provider list (every test)
    /// neither probes nor records.
    pub fn refresh_known_healthy_providers(&self) -> Vec<crate::core::providers::ProviderId> {
        let Some(catalog) =
            broker_gates::discover_provider_catalog_blocking(&self.effective_hub_home())
        else {
            return Vec::new();
        };
        self.record_provider_catalog(&catalog);
        ready_providers(&catalog)
    }

    fn resolve_worker_model(
        &self,
        role: RoleId,
        ticket: Option<&str>,
    ) -> Result<String, BrokerError> {
        let healthy = self.known_healthy_providers();
        self.resolve_worker_model_with_healthy(role, ticket, healthy.as_deref())
    }

    /// The model a new worker of `role` on `ticket` gets when the coordinator names none. For a
    /// reviewer this picks a model family other than the ticket reviewer's (whole-run reviewer)
    /// or the spec author's (ticket reviewer); with `healthy_providers` given, a candidate whose
    /// provider is not in the list is skipped. `None` skips nothing.
    pub fn resolve_worker_model_with_healthy(
        &self,
        role: RoleId,
        ticket: Option<&str>,
        healthy_providers: Option<&[crate::core::providers::ProviderId]>,
    ) -> Result<String, BrokerError> {
        if role == RoleId::Reviewer {
            let (prior_reviewer_model, spec_author_model) = {
                let guard = self.lock_store()?;
                let members = guard.list_members()?;
                let mut ticket_rev_model: Option<String> = None;
                let mut any_rev_model: Option<String> = None;
                let mut same_ticket_author_model: Option<String> = None;
                let mut any_author_model: Option<String> = None;
                for m in members.iter().rev() {
                    if m.role == RoleId::Reviewer
                        && !crate::core::council::is_council_judge_identity(m.name.as_str())
                        && !crate::core::council::is_spec_challenger_name(m.name.as_str())
                    {
                        if any_rev_model.is_none() {
                            any_rev_model = Some(m.model.clone());
                        }
                        if ticket_rev_model.is_none()
                            && guard
                                .get_meta(&format!("ticket:{}", m.name.as_str()))?
                                .is_some()
                        {
                            ticket_rev_model = Some(m.model.clone());
                        }
                    } else if m.role == RoleId::SpecAuthor {
                        if any_author_model.is_none() {
                            any_author_model = Some(m.model.clone());
                        }
                        if let Some(tid) = ticket
                            && same_ticket_author_model.is_none()
                            && guard
                                .get_meta(&format!("ticket:{}", m.name.as_str()))?
                                .as_deref()
                                == Some(tid)
                        {
                            same_ticket_author_model = Some(m.model.clone());
                        }
                    }
                }
                (
                    ticket_rev_model.or(any_rev_model),
                    same_ticket_author_model.or(any_author_model),
                )
            };

            if ticket.is_none()
                && let Some(ticket_model) = prior_reviewer_model
                && let Ok(selection) = crate::core::providers::select_whole_run_reviewer(
                    &self.models_config,
                    &ticket_model,
                    healthy_providers,
                )
            {
                return Ok(selection.target.model);
            }

            if let Some(author_model) = spec_author_model {
                let author_default = self.models_config.resolve(RoleId::SpecAuthor);
                let author_target = self
                    .models_config
                    .configured_target(&author_default, &author_model)
                    .cloned()
                    .unwrap_or(author_default);
                if let Ok(selection) = crate::core::providers::select_spec_reviewer(
                    &self.models_config,
                    &author_target,
                    healthy_providers,
                ) {
                    return Ok(selection.target.model);
                }
            }
        }
        Ok(self.models_config.resolve(role).model)
    }

    fn record_worker_ticket_and_base_in(
        store: &BoardStore,
        mode: WorkflowMode,
        ticket: Option<&str>,
        worker_name: &MemberName,
        role: RoleId,
        worker_base_sha: Option<&str>,
    ) -> Result<(), BrokerError> {
        // Read again under this guard so a concurrent add is not lost.
        let tickets = Self::tickets_with(store, mode, ticket, worker_name, role)?;
        let resolved_ticket_id = ticket
            .map(ToOwned::to_owned)
            .or_else(|| (tickets.len() == 1).then(|| tickets[0].id.clone()));
        if let Some(tid) = resolved_ticket_id.as_deref() {
            store.set_meta(&format!("ticket:{}", worker_name.as_str()), tid)?;
        }
        Self::save_tickets_in(store, &tickets)?;
        if let Some(sha) = worker_base_sha {
            store.set_meta(&format!("base_sha:{}", worker_name.as_str()), sha)?;
        }
        Ok(())
    }

    /// Appends the worker's spawn brief and, when `start_parked`, records its cursor past the
    /// informational `[fyi]` brief and persists the deferred brief for its first woken turn.
    fn append_worker_brief_in(
        store: &BoardStore,
        channel: &ChannelName,
        actor: &MemberName,
        record: &mut MemberRecord,
        brief: &str,
        start_parked: bool,
    ) -> Result<BoardPost, BrokerError> {
        let brief_text = if start_parked {
            format!("[fyi] Added `@{}` (start_parked): {brief}", record.name)
        } else {
            format!("@{} {brief}", record.name)
        };
        let post = store.append_post(channel, actor, &brief_text)?;
        if start_parked {
            record.wait_since = post.seq;
            record.last_read_seq = post.seq;
            store.update_member(record)?;
            let payload = serde_json::json!({
                "brief_seq": post.seq.as_u64(),
                "brief": brief,
            });
            store.set_meta(
                &format!("parked_brief:{}", record.name.as_str()),
                &payload.to_string(),
            )?;
        }
        Ok(post)
    }

    /// Consumes and returns the deferred `(brief_seq, brief)` for a worker added with
    /// `start_parked: true` so its first woken turn receives the owner goal and assignment brief.
    pub(crate) fn take_parked_brief(&self, member: &MemberName) -> Option<(Seq, String)> {
        let key = format!("parked_brief:{}", member.as_str());
        let guard = self.lock_store().ok()?;
        let raw = guard.get_meta(&key).ok()??;
        if raw.trim().is_empty() {
            return None;
        }
        let _ = guard.set_meta(&key, "");
        let parsed: serde_json::Value = serde_json::from_str(&raw).ok()?;
        let brief_seq = Seq(parsed.get("brief_seq")?.as_u64()?);
        let brief = parsed.get("brief")?.as_str()?.to_owned();
        Some((brief_seq, brief))
    }

    /// Resolves the git start point for a new worker worktree.
    ///
    /// For builders in a git repo, forks from the ticket's locked PDD spec commit when present
    /// (unless root `HEAD` already contains that commit), so new builder worktrees start with
    /// their ticket's locked spec already checked out instead of pre-spec `HEAD`. Falls back to
    /// `"HEAD"` for non-builders or when the ticket has no locked spec yet.
    fn resolve_builder_worktree_base(
        &self,
        role: RoleId,
        ticket: Option<&str>,
        channels: &[ChannelName],
        mode: WorkflowMode,
    ) -> Result<String, BrokerError> {
        if role != RoleId::Builder || !git::is_git_repo(&self.repo_root) {
            return Ok("HEAD".to_owned());
        }
        let candidates: Vec<String> = {
            let guard = self.lock_store()?;
            let tickets = Self::tickets_in(&guard, mode)?;
            let specs = guard.list_pdd_specs()?;
            let members = guard.list_members()?;
            let target_ticket_id = ticket
                .map(ToOwned::to_owned)
                .or_else(|| (tickets.len() == 1).then(|| tickets[0].id.clone()));
            let target_ticket = target_ticket_id
                .as_deref()
                .and_then(|tid| tickets.iter().find(|t| t.id == tid));

            let mut out = Vec::new();
            for spec in &specs {
                let Some(lock_sha) = spec
                    .locked_commit
                    .as_deref()
                    .map(str::trim)
                    .filter(|sha| !sha.is_empty())
                else {
                    continue;
                };
                let belongs_to_ticket = if tickets.len() == 1 {
                    true
                } else if let Some(tid) = target_ticket_id.as_deref() {
                    let author_ticket_matches = guard
                        .get_meta(&format!("ticket:{}", spec.author.as_str()))?
                        .as_deref()
                        == Some(tid);
                    let author_channel_matches = members
                        .iter()
                        .find(|m| m.name == spec.author)
                        .is_some_and(|author| {
                            author
                                .channels
                                .iter()
                                .any(|ch| !ch.is_main() && channels.contains(ch))
                        });
                    let ticket_roster_matches = target_ticket.is_some_and(|t| {
                        spec.assigned_builders
                            .iter()
                            .any(|b| t.builders.contains(b))
                            || spec.sign_off.as_ref().is_some_and(|so| {
                                t.reviewers.iter().any(|r| r.as_str() == so.approver)
                            })
                    });
                    author_ticket_matches || author_channel_matches || ticket_roster_matches
                } else {
                    false
                };
                if belongs_to_ticket {
                    out.push(lock_sha.to_owned());
                }
            }
            out
        };

        let root_head = git::head_sha(&self.repo_root).ok();
        let mut selected: Option<String> = None;
        for sha in candidates {
            let Ok(resolved) = git::resolve_commit_sha(&self.repo_root, &sha) else {
                continue;
            };
            if root_head
                .as_deref()
                .is_some_and(|head| git::is_ancestor(&self.repo_root, &resolved, head))
            {
                continue;
            }
            match &selected {
                None => selected = Some(resolved),
                Some(prev) => {
                    if !git::is_ancestor(&self.repo_root, &resolved, prev) {
                        selected = Some(resolved);
                    }
                }
            }
        }
        Ok(selected.unwrap_or_else(|| "HEAD".to_owned()))
    }

    /// Enforces worktree isolation for builders/testers, provisions a `share`/`branch` worktree
    /// when requested, and emits a `[worktree-fallback]` escalation event when worktree creation
    /// fails or unconsented `inherit` is refused.
    fn provision_worker_workspace(
        &self,
        actor: &MemberName,
        worker_name: &MemberName,
        role: RoleId,
        workspace: WorkspaceMode,
        channel: &ChannelName,
        start_point: &str,
    ) -> Result<String, BrokerError> {
        let is_git = git::is_git_repo(&self.repo_root);
        let inherit_consented = self.has_inherit_workspace_consent()?;
        if let Err(err) =
            authorize_workspace_mode(actor, role, workspace, is_git, inherit_consented)
        {
            if let Some(detail) = self
                .lock_store()
                .ok()
                .and_then(|s| s.get_meta(LAST_WORKTREE_ERROR_META_KEY).ok().flatten())
                .filter(|s| !s.trim().is_empty())
            {
                self.emit_worktree_fallback_event(
                    channel,
                    format!(
                        "{WORKTREE_FALLBACK_MARKER} Blocked workspace='inherit' for '@{worker_name}' ({}) until owner approves.",
                        role.as_str()
                    ),
                    detail,
                );
                return Err(CoreError::PermissionDenied {
                    actor: actor.to_string(),
                    action: "swarm.add",
                    reason: format!(
                        "role '{}' requires an isolated git worktree and cannot fall back to workspace 'inherit' without explicit owner consent; an owner Decision Card has been raised after the worktree failure — wait for owner approval instead of retrying",
                        role.as_str()
                    ),
                }
                .into());
            }
            return Err(err.into());
        }
        match workspace {
            WorkspaceMode::Inherit => Ok(self.repo_root.to_string_lossy().to_string()),
            WorkspaceMode::Share | WorkspaceMode::Branch => {
                if !is_git {
                    return Ok(self.repo_root.to_string_lossy().to_string());
                }
                let wt_dir = self.run_dir.join("worktrees").join(worker_name.as_str());
                let branch = format!(
                    "swarm/{}-{}",
                    worker_name.as_str(),
                    &uuid::Uuid::new_v4().to_string()[..8]
                );
                let created = match git::create_worktree_at(
                    &self.repo_root,
                    &wt_dir,
                    &branch,
                    start_point,
                ) {
                    Ok(path) => {
                        if let Ok(s) = self.lock_store() {
                            let _ = s.set_meta(LAST_WORKTREE_ERROR_META_KEY, "");
                        }
                        path
                    }
                    Err(err) => {
                        let err_msg = err.to_string();
                        if role_requires_worktree(role) {
                            if let Ok(s) = self.lock_store() {
                                let _ = s.set_meta(LAST_WORKTREE_ERROR_META_KEY, &err_msg);
                            }
                            self.emit_worktree_fallback_event(
                                channel,
                                format!(
                                    "{WORKTREE_FALLBACK_MARKER} Git worktree creation failed for '@{worker_name}' ({}).",
                                    role.as_str()
                                ),
                                err_msg,
                            );
                        }
                        return Err(err.into());
                    }
                };
                // Record the branch at once: run-end cleanup deletes only recorded branches,
                // and `swarm-runner gc` uses the record to tie the branch to this run.
                broker_cleanup::record_worker_branch(&*self.lock_store()?, worker_name, &branch)?;
                Ok(created.to_string_lossy().to_string())
            }
        }
    }

    fn emit_worktree_fallback_event(&self, channel: &ChannelName, summary: String, detail: String) {
        let _ = self
            .events
            .send(BrokerEvent::EscalationRequested(EscalationRequest {
                category: EscalationCategory::ExternalActionRequired,
                summary,
                details: Some(detail),
                channel: channel.clone(),
                post_seq: self.latest_seq().unwrap_or(Seq::ZERO),
                design_check: None,
            }));
    }

    /// Refuses an add the mode or caller does not allow, a name already taken, a ticket from
    /// anyone but the coordinator, and an unknown ticket, before a worktree is made.
    fn authorize_add_on_ticket(
        &self,
        actor: &MemberName,
        ticket: Option<&str>,
        worker: &MemberName,
        role: RoleId,
        mode: WorkflowMode,
    ) -> Result<(), BrokerError> {
        authorize_add_worker(actor, role, mode)?;
        if self.lock_store()?.get_member(worker)?.is_some() {
            return Err(CoreError::MemberAlreadyExists {
                name: worker.clone(),
            }
            .into());
        }
        self.refuse_add_by_scout(actor)?;
        if ticket.is_some() && !actor.is_coordinator() {
            return Err(CoreError::PermissionDenied {
                actor: actor.to_string(),
                action: "swarm.add",
                reason: "only the coordinator puts workers on tickets".to_owned(),
            }
            .into());
        }
        Self::tickets_with(&*self.lock_store()?, mode, ticket, worker, role)?;
        Ok(())
    }

    pub fn kill_worker(&self, actor: &MemberName, target_name: &str) -> Result<(), BrokerError> {
        let name = MemberName::parse_any(target_name)?;
        {
            let guard = self.lock_store()?;
            let mut target = guard
                .get_member(&name)?
                .ok_or_else(|| CoreError::MemberNotFound { name: name.clone() })?;
            authorize_kill(actor, &target)?;
            target.state = MemberState::Killed;
            target.wake_mode = WakeMode::Working;
            guard.update_member(&target)?;
        }
        // The worktree and branch stay until run-end cleanup, once the worker's process is gone.
        let _ = self.events.send(BrokerEvent::WorkerKilled { name });
        self.notify.notify_waiters();
        Ok(())
    }

    pub fn switch_model(
        &self,
        actor: &MemberName,
        target_name: Option<&str>,
        new_model: &str,
    ) -> Result<MemberRecord, BrokerError> {
        let trimmed_model = new_model.trim();
        if trimmed_model.is_empty() {
            return Err(BrokerError::Core(CoreError::InvalidConfig(
                "model must not be empty".to_owned(),
            )));
        }
        let name = match target_name {
            Some(raw) if !raw.trim().is_empty() => MemberName::parse_any(raw)?,
            _ => actor.clone(),
        };
        let guard = self.lock_store()?;
        let mut target = guard
            .get_member(&name)?
            .ok_or_else(|| CoreError::MemberNotFound { name: name.clone() })?;
        authorize_model_switch(actor, &target)?;
        // The model runs on the tool a configured target names it on, else the role's own tool.
        let role_target = self.models_config.resolve(target.role);
        let driver = self
            .models_config
            .configured_target_for_member(&role_target, trimmed_model)
            .map_or_else(|| role_target.driver.clone(), |t| t.driver);
        model_fits_driver(&driver, trimmed_model).map_err(|e| {
            CoreError::InvalidConfig(format!(
                "cannot switch @{} to '{trimmed_model}' on {driver}: {e}",
                target.name
            ))
        })?;
        trimmed_model.clone_into(&mut target.model);
        target.last_error = None;
        guard.update_member(&target)?;
        let _ = self.events.send(BrokerEvent::ModelSwitched {
            name: target.name.clone(),
            model: target.model.clone(),
        });
        Ok(target)
    }

    pub fn post_message(
        &self,
        sender: &MemberName,
        channel: Option<&str>,
        text: &str,
    ) -> Result<BoardPost, BrokerError> {
        let post = Self::append_post_locked(&*self.lock_store()?, sender, channel, text)?;
        self.announce_post(&post);
        Ok(post)
    }

    /// `post_message`'s write, for callers that already hold the store guard; follow it with
    /// [`Self::announce_post`] once the guard is dropped.
    pub(super) fn append_post_locked(
        guard: &BoardStore,
        sender: &MemberName,
        channel: Option<&str>,
        text: &str,
    ) -> Result<BoardPost, BrokerError> {
        let resolved_channel = match channel {
            Some(ch) if !ch.trim().is_empty() => ChannelName::parse(ch)?,
            _ => guard
                .get_member(sender)?
                .and_then(|m| m.channels.first().cloned())
                .unwrap_or_else(ChannelName::main),
        };
        let post = guard.append_post(&resolved_channel, sender, text)?;

        // Transparently revive any `stopped` member explicitly addressed by this post.
        let members = guard.list_members()?;
        for mut m in members {
            if m.state == MemberState::Stopped && m.is_addressed_by(&post) {
                m.state = MemberState::Waiting;
                guard.update_member(&m)?;
            }
        }
        Ok(post)
    }

    /// Tells listeners and waiting members about a post already on the board.
    pub(super) fn announce_post(&self, post: &BoardPost) {
        let _ = self.events.send(BrokerEvent::PostCreated(post.clone()));
        self.notify.notify_waiters();
    }

    pub fn read_board(
        &self,
        reader: &MemberName,
        since: Seq,
        channel: Option<&str>,
        limit: usize,
    ) -> Result<Vec<BoardPost>, BrokerError> {
        let guard = self.lock_store()?;
        let all = guard.read_posts(since, channel, limit)?;
        let member = guard.get_member(reader)?;

        let visible: Vec<BoardPost> = match (&member, channel) {
            (Some(m), None) => all
                .into_iter()
                .filter(|p| m.sees_channel(&p.channel) || m.is_addressed_by(p))
                .collect(),
            _ => all,
        };

        if let (Some(mut m), Some(last)) = (member, visible.last()) {
            if last.seq > m.last_read_seq {
                m.last_read_seq = last.seq;
                guard.update_member(&m)?;
            }
        }
        Ok(visible)
    }

    /// Collects concise unread peer posts newer than `actor`'s `last_read_seq` and older than
    /// `just_posted.seq`: mentions addressing `actor` across any channel (`unread_mentions`) plus
    /// other unread posts in `just_posted.channel` (`unread_in_channel`). Advances `last_read_seq`
    /// only up to what was actually delivered so no unread mention is ever silently swallowed.
    pub(crate) fn collect_piggybacked_unread(
        &self,
        actor: &MemberName,
        just_posted: &BoardPost,
    ) -> Result<PiggybackedUnread, BrokerError> {
        let guard = self.lock_store()?;
        let Some(mut member) = guard.get_member(actor)? else {
            return Ok(PiggybackedUnread::default());
        };
        let candidates = guard.read_posts(member.last_read_seq, Some("*"), 200)?;
        let mut out = PiggybackedUnread::default();
        let mut max_delivered: Option<Seq> = None;
        let mut first_undelivered_mention: Option<Seq> = None;

        for post in candidates {
            if post.seq >= just_posted.seq || post.sender == *actor {
                continue;
            }
            if member.is_addressed_by(&post) {
                if out.unread_mentions.len() < MAX_PIGGYBACK_POSTS {
                    max_delivered = Some(max_delivered.map_or(post.seq, |cur| cur.max(post.seq)));
                    out.unread_mentions.push(PiggybackedPost {
                        seq: post.seq,
                        channel: post.channel,
                        sender: post.sender,
                        text: truncate_piggyback_text(&post.text, MAX_PIGGYBACK_TEXT_CHARS),
                    });
                } else if first_undelivered_mention.is_none() {
                    first_undelivered_mention = Some(post.seq);
                }
            } else if post.channel == just_posted.channel
                && out.unread_in_channel.len() < MAX_PIGGYBACK_POSTS
            {
                max_delivered = Some(max_delivered.map_or(post.seq, |cur| cur.max(post.seq)));
                out.unread_in_channel.push(PiggybackedPost {
                    seq: post.seq,
                    channel: post.channel,
                    sender: post.sender,
                    text: truncate_piggyback_text(&post.text, MAX_PIGGYBACK_TEXT_CHARS),
                });
            }
        }

        if let Some(max_seq) = max_delivered {
            let safe_seq = first_undelivered_mention
                .map_or(max_seq, |u| Seq(u.as_u64().saturating_sub(1)).min(max_seq));
            if safe_seq > member.last_read_seq {
                member.last_read_seq = safe_seq;
                guard.update_member(&member)?;
            }
        }
        Ok(out)
    }

    pub fn list_members(&self) -> Result<Vec<MemberRecord>, BrokerError> {
        let guard = self.lock_store()?;
        Ok(guard.list_members()?)
    }

    /// Zero-cost async `swarm_wait{since, mentions_only}`: returns immediately if a matching post
    /// already exists past `since`, otherwise parks on `Notify` until a matching post commits
    /// (or `timeout` elapses).
    pub async fn swarm_wait(
        &self,
        member_name: &MemberName,
        since: Seq,
        mentions_only: bool,
        timeout: Option<Duration>,
    ) -> Result<Vec<BoardPost>, BrokerError> {
        let deadline = timeout.map(|d| tokio::time::Instant::now() + d);
        let mut restore_working_on_timeout = false;

        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let matching = {
                let guard = self.lock_store()?;
                let mut member =
                    guard
                        .get_member(member_name)?
                        .ok_or_else(|| CoreError::MemberNotFound {
                            name: member_name.clone(),
                        })?;
                if member.state == MemberState::Killed {
                    return Err(BrokerError::Core(CoreError::MemberKilled {
                        name: member_name.clone(),
                    }));
                }

                let held = Self::is_member_held_by_escalation_in(&guard, &member)?;
                let hits: Vec<BoardPost> = if held {
                    Vec::new()
                } else {
                    let candidates = guard.read_posts(since, Some("*"), 500)?;
                    candidates
                        .into_iter()
                        .filter(|p| should_wake_member(&member, p, since, mentions_only))
                        .collect()
                };

                if hits.is_empty() {
                    if timeout.is_some() && member.state == MemberState::Working {
                        restore_working_on_timeout = true;
                    }
                    member.state = MemberState::Waiting;
                    member.wake_mode = if mentions_only {
                        WakeMode::Mentions
                    } else {
                        WakeMode::Anything
                    };
                    member.wait_since = since;
                    guard.update_member(&member)?;
                } else {
                    member.state = MemberState::Working;
                    member.wake_mode = WakeMode::Working;
                    if let Some(last) = hits.last()
                        && last.seq > member.last_read_seq
                    {
                        member.last_read_seq = last.seq;
                    }
                    guard.update_member(&member)?;
                }
                hits
            };

            if !matching.is_empty() {
                return Ok(matching);
            }

            match deadline {
                Some(dl) => {
                    if tokio::time::timeout_at(dl, notified).await.is_err() {
                        if restore_working_on_timeout {
                            let _ = self.set_member_state(member_name, MemberState::Working, None);
                        }
                        return Ok(Vec::new());
                    }
                }
                None => notified.await,
            }
        }
    }

    // --- First-class Proof-Driven Development (PDD) Operations ---

    #[allow(
        clippy::too_many_arguments,
        reason = "one field per spec input from the MCP tool"
    )]
    pub fn submit_pdd_spec(
        &self,
        author: &MemberName,
        spec_id: String,
        invariants_summary: Vec<String>,
        locked_paths: Vec<String>,
        tier_override: Option<ProofTier>,
        test_command: Option<String>,
        build_command: Option<String>,
    ) -> Result<PddSpec, BrokerError> {
        self.submit_pdd_spec_with_supersedes(
            author,
            spec_id,
            invariants_summary,
            locked_paths,
            tier_override,
            test_command,
            build_command,
            &[],
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "one field per spec input from the MCP tool"
    )]
    pub fn submit_pdd_spec_with_supersedes(
        &self,
        author: &MemberName,
        spec_id: String,
        invariants_summary: Vec<String>,
        locked_paths: Vec<String>,
        tier_override: Option<ProofTier>,
        test_command: Option<String>,
        build_command: Option<String>,
        supersedes: &[String],
    ) -> Result<PddSpec, BrokerError> {
        let spec_id = if spec_id.trim().len() == spec_id.len() {
            spec_id
        } else {
            spec_id.trim().to_owned()
        };
        if spec_id.is_empty() {
            return Err(BrokerError::Core(CoreError::InvalidConfig(
                "spec_id must not be empty".to_owned(),
            )));
        }
        let guard = self.lock_store()?;
        let spec = guard.atomically(|store| {
            // A caller may ask for a stricter tier than the run's, never a looser one: a spec at
            // tier `none` locks with no approval.
            let run_tier = store.get_proof_tier()?;
            let tier = tier_override.map_or(run_tier, |t| t.max(run_tier));
            let non_empty = |c: Option<String>| c.filter(|c| !c.trim().is_empty());
            let test_command = non_empty(test_command);
            if tier.requires_pdd() && test_command.is_none() {
                return Err(BrokerError::Core(CoreError::InvalidConfig(format!(
                    "spec '{spec_id}' was not stored: this proof tier needs a `test_command` that runs the spec's tests, for example \"cargo test --test auth_spec\" (add `build_command` if the project has a build step). The harness runs it at lock, where it must fail against the outlines"
                ))));
            }
            let actor_role = store.get_member(author)?.map(|m| m.role);
            let existing = store.get_pdd_spec(&spec_id)?;
            let is_in_place_revision = existing.is_some();
            if let Some(prev) = &existing {
                authorize_unlocked_spec_mutation(prev, author, actor_role, "revise_spec")?;
            }
            let mut to_remove: Vec<String> = Vec::new();
            for raw in supersedes {
                let old_id = raw.trim();
                if old_id.is_empty() {
                    return Err(BrokerError::Core(CoreError::InvalidConfig(
                        "'supersedes' entries must not be empty".to_owned(),
                    )));
                }
                if old_id == spec_id.as_str() || to_remove.iter().any(|s| s.as_str() == old_id) {
                    continue;
                }
                let old = store
                    .get_pdd_spec(old_id)?
                    .ok_or_else(|| CoreError::PddSpecNotFound {
                        spec_id: old_id.to_owned(),
                    })?;
                authorize_unlocked_spec_mutation(&old, author, actor_role, "supersede_spec")?;
                to_remove.push(old_id.to_owned());
            }
            let effective_author = match existing {
                Some(prev) if author.is_coordinator() => prev.author,
                _ => author.clone(),
            };
            let mut spec = PddSpec::new(
                spec_id,
                tier,
                effective_author,
                invariants_summary,
                locked_paths,
            );
            spec.test_command = test_command;
            spec.build_command = non_empty(build_command);
            store.save_pdd_spec(&spec)?;
            for old_id in &to_remove {
                store.delete_pdd_spec(old_id)?;
            }
            if is_in_place_revision {
                let mut revisions: BTreeMap<String, u64> = store
                    .get_meta(SPEC_REVISIONS_META_KEY)?
                    .and_then(|raw| serde_json::from_str(&raw).ok())
                    .unwrap_or_default();
                let count = revisions.entry(spec.spec_id.clone()).or_insert(0);
                *count = count.saturating_add(1);
                let encoded = serde_json::to_string(&revisions).map_err(StoreError::from)?;
                store.set_meta(SPEC_REVISIONS_META_KEY, &encoded)?;
            }
            Ok(spec)
        })?;
        drop(guard);
        if spec.tier.requires_pdd()
            && let Some(hub_home) = &self.hub_home
        {
            let _ = crate::adapters::jev::classify_and_record_spec_fault_matrix_blocking(
                self,
                hub_home,
                &spec.spec_id,
                &spec.invariants_summary,
                &spec.locked_paths,
            );
        }
        Ok(spec)
    }

    pub fn withdraw_pdd_spec(
        &self,
        actor: &MemberName,
        spec_id: &str,
    ) -> Result<PddSpec, BrokerError> {
        let spec_id = spec_id.trim();
        if spec_id.is_empty() {
            return Err(BrokerError::Core(CoreError::InvalidConfig(
                "spec_id must not be empty".to_owned(),
            )));
        }
        let guard = self.lock_store()?;
        guard.atomically(|store| {
            let existing =
                store
                    .get_pdd_spec(spec_id)?
                    .ok_or_else(|| CoreError::PddSpecNotFound {
                        spec_id: spec_id.to_owned(),
                    })?;
            let actor_role = store.get_member(actor)?.map(|m| m.role);
            authorize_unlocked_spec_mutation(&existing, actor, actor_role, "withdraw_spec")?;
            store.delete_pdd_spec(spec_id)?;
            Ok(existing)
        })
    }

    /// Invariant approval by a swarm member over MCP. The recorded approver is always `actor`,
    /// who must hold an independent reviewing role (the same roles that may record a run
    /// sign-off). Human owner (`Interactive`) sign-off reaches the spec only via the Hub's
    /// `/api/pdd/approve` endpoint, which calls [`Self::approve_invariants`].
    pub fn approve_invariants_as_member(
        &self,
        actor: &MemberName,
        spec_id: &str,
    ) -> Result<PddSpec, BrokerError> {
        if crate::core::council::is_spec_challenger_name(actor.as_str())
            || crate::core::council::is_council_judge_identity(actor.as_str())
        {
            return Err(BrokerError::Core(CoreError::PermissionDenied {
                actor: actor.as_str().to_owned(),
                action: "approve_invariants",
                reason: format!(
                    "blind council member '{}' cannot approve spec invariants; only an independent @reviewer may call approve_invariants",
                    actor.as_str()
                ),
            }));
        }
        let role = self.member_role(actor)?;
        if !is_independent_qa_role(role) {
            return Err(BrokerError::Core(CoreError::PermissionDenied {
                actor: actor.as_str().to_owned(),
                action: "approve_invariants",
                reason: format!(
                    "role '{}' cannot approve spec invariants; an independent qa, reviewer, visual-critic, or formal-verifier must",
                    role.as_str()
                ),
            }));
        }
        self.approve_invariants(spec_id, SignOffMode::Autonomous, actor.as_str().to_owned())
    }

    /// Records a sign-off with a trusted approver name; callers must have authenticated it.
    pub fn approve_invariants(
        &self,
        spec_id: &str,
        mode: SignOffMode,
        approver: String,
    ) -> Result<PddSpec, BrokerError> {
        let (spec, wake_post) = {
            let guard = self.lock_store()?;
            let mut spec =
                guard
                    .get_pdd_spec(spec_id)?
                    .ok_or_else(|| CoreError::PddSpecNotFound {
                        spec_id: spec_id.to_owned(),
                    })?;
            let mode_label = match mode {
                SignOffMode::Autonomous => "autonomous",
                SignOffMode::Interactive => "interactive",
            };
            let wake_text = format!(
                "@coordinator PDD spec '{}' invariants approved by {approver} ({mode_label}); ready for `lock_spec`.",
                spec.spec_id
            );
            spec.record_sign_off(InvariantSignOff {
                mode,
                approver,
                approved_at_utc: Utc::now().to_rfc3339(),
            })?;
            guard.save_pdd_spec(&spec)?;
            let post = match MemberName::parse_any("pdd") {
                Ok(sender) => Some(Self::append_post_locked(
                    &guard,
                    &sender,
                    Some("main"),
                    &wake_text,
                )?),
                Err(_) => None,
            };
            (spec, post)
        };
        if let Some(post) = wake_post {
            self.announce_post(&post);
        }
        Ok(spec)
    }

    pub fn assign_pdd_builder(
        &self,
        actor: &MemberName,
        spec_id: &str,
        builder: &MemberName,
    ) -> Result<PddSpec, BrokerError> {
        if !actor.is_coordinator() {
            return Err(CoreError::PermissionDenied {
                actor: actor.to_string(),
                action: "assign_builder",
                reason: "only the coordinator assigns builders to specs".to_owned(),
            }
            .into());
        }
        let guard = self.lock_store()?;
        let role = guard
            .get_member(builder)?
            .ok_or_else(|| CoreError::MemberNotFound {
                name: builder.clone(),
            })?
            .role;
        validate_role_separation(builder, &[role], RoleId::Builder)?;
        let mut spec = guard
            .get_pdd_spec(spec_id)?
            .ok_or_else(|| CoreError::PddSpecNotFound {
                spec_id: spec_id.to_owned(),
            })?;
        spec.assign_builder(builder.clone())?;
        guard.save_pdd_spec(&spec)?;
        Ok(spec)
    }

    pub fn lock_pdd_spec(
        &self,
        actor: &MemberName,
        spec_id: &str,
        commit_sha: Option<String>,
    ) -> Result<PddSpec, BrokerError> {
        Ok(self
            .lock_pdd_spec_with_report(actor, spec_id, commit_sha)?
            .spec)
    }

    /// As [`Self::lock_pdd_spec`], also returning the counts of the spec's failing test run
    /// ([`crate::core::completion::parse_spec_test_summary`] of its output). Before the spec's
    /// commands run, a project with `[boundaries]` has its layer, module and manifest rules
    /// checked on the files changed between the run's base commit (else the lock commit's
    /// parent) and the lock commit; a finding in one of those files refuses the lock, and a
    /// finding in a file the range does not touch never does.
    pub fn lock_pdd_spec_with_report(
        &self,
        actor: &MemberName,
        spec_id: &str,
        commit_sha: Option<String>,
    ) -> Result<crate::core::completion::SpecLockReport, BrokerError> {
        // The store guard is released while the spec's commands run: a build can take minutes
        // and every board call needs that guard.
        let spec = lockable_pdd_spec(&*self.lock_store()?, actor, spec_id)?;
        // Specs stored before `test_command` existed carry none; they lock as they always did.
        let author_workspace = match spec.test_command {
            Some(_) => Some(self.live_workspace(
                actor,
                &spec.author,
                "lock_spec",
                "the spec's tests run in its author's workspace at lock, so submit the spec again from a live workspace",
            )?),
            None => None,
        };
        // The spec's tests run in the author's workspace, so names such as `HEAD` mean its HEAD.
        let git_dir = author_workspace.as_deref().unwrap_or(&self.repo_root);
        let resolved_sha = match commit_sha.filter(|sha| !sha.trim().is_empty()) {
            // A named commit must be a real one, stored as its id: a symbolic name such as
            // `HEAD`, or an unknown revision, would leave the locked-path check with nothing
            // fixed to compare against.
            Some(sha) if git::is_git_repo(git_dir) => git::resolve_commit_sha(git_dir, sha.trim())?,
            Some(sha) => sha,
            None => git::head_sha(git_dir).unwrap_or_else(|_| "HEAD".to_owned()),
        };
        // Refuse an unapproved or already-locked spec before spending minutes on its commands.
        spec.clone().lock(resolved_sha.clone())?;
        if git::is_git_repo(git_dir) {
            self.check_lock_boundaries(actor, git_dir, &resolved_sha)?;
        }
        let test_tail = match &author_workspace {
            Some(workspace) => broker_gates::check_spec_fails_against_outlines(
                actor,
                &self.repo_root,
                workspace,
                &resolved_sha,
                &spec,
                &self.project_config.cache,
                crate::adapters::jigs::check_timeout(),
            )?,
            None => None,
        };
        let guard = self.lock_store()?;
        let mut reloaded = lockable_pdd_spec(&guard, actor, spec_id)?;
        if reloaded.author != spec.author
            || reloaded.tier != spec.tier
            || reloaded.invariants_summary != spec.invariants_summary
            || reloaded.locked_paths != spec.locked_paths
            || reloaded.test_command != spec.test_command
            || reloaded.build_command != spec.build_command
        {
            return Err(BrokerError::Core(CoreError::InvalidConfig(format!(
                "spec '{spec_id}' changed while lock checks ran; retry lock_spec"
            ))));
        }
        reloaded.lock(resolved_sha)?;
        guard.save_pdd_spec(&reloaded)?;
        Ok(crate::core::completion::SpecLockReport {
            spec: reloaded,
            test_summary: test_tail
                .as_deref()
                .and_then(crate::core::completion::parse_spec_test_summary),
        })
    }

    /// Refuses the lock when a file changed between the run's base (else `commit`'s parent) and
    /// `commit` breaks a `[boundaries]` rule. Contents are read at `commit` from `git_dir`, the
    /// spec author's workspace, so a worktree's own commits are seen. Intra-layer checks evaluate
    /// full touched layers at `commit` vs `base` so cycles involving untouched siblings are caught
    /// without blaming pre-existing cycles on the spec.
    fn check_lock_boundaries(
        &self,
        actor: &MemberName,
        git_dir: &Path,
        commit: &str,
    ) -> Result<(), BrokerError> {
        let rules = &self.project_config.boundaries;
        if rules.layers.is_empty() && rules.forbidden_manifest_deps.is_empty() {
            return Ok(());
        }
        let base = match self.base_sha()? {
            Some(base) => base,
            None => match git::resolve_commit_sha(git_dir, &format!("{commit}^")) {
                Ok(parent) => parent,
                Err(_) => return Ok(()), // a root commit has no range to check
            },
        };
        let touched = git::committed_diff_files(git_dir, &base, commit)?;
        let (manifests, sources): (Vec<SourceFile>, Vec<SourceFile>) = touched
            .iter()
            .filter_map(|path| {
                git::read_file_at_rev(git_dir, commit, path).map(|content| SourceFile {
                    path: path.clone(),
                    content,
                })
            })
            .partition(|f| f.path.ends_with("Cargo.toml") || f.path.ends_with("package.json"));

        let affected_layers: std::collections::HashSet<&str> = touched
            .iter()
            .filter_map(|path| {
                crate::core::checks::classify_layer(&rules.layers, path)
                    .map(|layer| layer.name.as_str())
            })
            .collect();
        let new_intra_findings = if affected_layers.is_empty() {
            Vec::new()
        } else {
            let load_layer_sources = |rev: &str, paths: &[String]| -> Vec<SourceFile> {
                paths
                    .iter()
                    .filter(|path| {
                        crate::core::checks::classify_layer(&rules.layers, path)
                            .is_some_and(|layer| affected_layers.contains(layer.name.as_str()))
                    })
                    .filter_map(|path| {
                        git::read_file_at_rev(git_dir, rev, path).map(|content| SourceFile {
                            path: path.clone(),
                            content,
                        })
                    })
                    .collect()
            };
            let commit_paths = git::list_files_at_rev(git_dir, commit)?;
            let commit_layer_sources = load_layer_sources(commit, &commit_paths);
            let commit_intra = check_intra_layer_modules(rules, &commit_layer_sources);
            if commit_intra.is_empty() {
                Vec::new()
            } else {
                let base_paths = git::list_files_at_rev(git_dir, &base).unwrap_or_default();
                let base_layer_sources = load_layer_sources(&base, &base_paths);
                let base_existing: std::collections::HashSet<(
                    crate::core::checks::FindingKind,
                    String,
                )> = check_intra_layer_modules(rules, &base_layer_sources)
                    .into_iter()
                    .map(|f| (f.kind, f.message))
                    .collect();
                commit_intra
                    .into_iter()
                    .filter(|f| !base_existing.contains(&(f.kind, f.message.clone())))
                    .collect()
            }
        };

        let findings: Vec<String> = check_layer_boundaries(rules, &sources)
            .into_iter()
            .chain(check_manifest_purity(rules, &manifests))
            .filter(|f| touched.contains(&f.path))
            .chain(new_intra_findings)
            .map(|f| format!("- {}:{}: {}", f.path, f.line, f.message))
            .collect();
        if findings.is_empty() {
            return Ok(());
        }
        Err(BrokerError::Core(CoreError::PermissionDenied {
            actor: actor.as_str().to_owned(),
            action: "lock_spec",
            reason: format!(
                "files this spec changed since {base} break `[boundaries]` rules of .swarm.toml; fix them, commit, and lock again:\n{}",
                findings.join("\n")
            ),
        }))
    }

    pub fn list_pdd_specs(&self) -> Result<Vec<PddSpec>, BrokerError> {
        let guard = self.lock_store()?;
        Ok(guard.list_pdd_specs()?)
    }

    pub fn member_role(&self, member: &MemberName) -> Result<RoleId, BrokerError> {
        Ok(self
            .lock_store()?
            .get_member(member)?
            .ok_or_else(|| CoreError::MemberNotFound {
                name: member.clone(),
            })?
            .role)
    }

    /// `member`'s recorded workspace, where a spec's commands run. Unlike
    /// [`Self::member_workspace_path`] there is no fallback: running the commands anywhere else
    /// would check the wrong tree. `hint` says what to do instead.
    pub(crate) fn live_workspace(
        &self,
        actor: &MemberName,
        member: &MemberName,
        action: &'static str,
        hint: &str,
    ) -> Result<PathBuf, BrokerError> {
        let recorded = self
            .lock_store()?
            .get_member(member)?
            .map(|m| PathBuf::from(m.workspace_path));
        match recorded {
            Some(path) if path.is_dir() => Ok(path),
            _ => Err(BrokerError::Core(CoreError::PermissionDenied {
                actor: actor.as_str().to_owned(),
                action,
                reason: format!(
                    "'@{member}' has no workspace directory on this run (was its worktree removed?); {hint}"
                ),
            })),
        }
    }

    pub fn member_workspace_path(&self, member: &MemberName) -> Result<PathBuf, BrokerError> {
        let guard = self.lock_store()?;
        let path = guard
            .get_member(member)?
            .map(|m| PathBuf::from(m.workspace_path))
            .filter(|p| p.is_dir())
            .unwrap_or_else(|| self.repo_root.clone());
        Ok(path)
    }
}

fn parse_worker_channels(raw_channels: &[String]) -> Result<Vec<ChannelName>, BrokerError> {
    let mut parsed = Vec::new();
    for ch_raw in raw_channels {
        let ch = ChannelName::parse(ch_raw)?;
        if !parsed.contains(&ch) {
            parsed.push(ch);
        }
    }
    if parsed.is_empty() {
        parsed.push(ChannelName::main());
    }
    Ok(parsed)
}

/// Loads `spec_id` for locking, refusing a builder (who must not choose its own commit).
fn lockable_pdd_spec(
    guard: &BoardStore,
    actor: &MemberName,
    spec_id: &str,
) -> Result<PddSpec, BrokerError> {
    let spec = guard
        .get_pdd_spec(spec_id)?
        .ok_or_else(|| CoreError::PddSpecNotFound {
            spec_id: spec_id.to_owned(),
        })?;
    let role = guard
        .get_member(actor)?
        .ok_or_else(|| CoreError::MemberNotFound {
            name: actor.clone(),
        })?
        .role;
    if role == RoleId::Builder || spec.assigned_builders.contains(actor) {
        return Err(BrokerError::Core(CoreError::PermissionDenied {
            actor: actor.as_str().to_owned(),
            action: "lock_spec",
            reason: "a builder cannot choose the commit its spec is locked at".to_owned(),
        }));
    }
    Ok(spec)
}

fn stamp_initial_telemetry_meta(store: &BoardStore) -> Result<(), StoreError> {
    store.atomically(|s| {
        if s.get_meta(SWARM_RUNNER_VERSION_META_KEY)?.is_none() {
            s.set_meta(SWARM_RUNNER_VERSION_META_KEY, env!("CARGO_PKG_VERSION"))?;
        }
        if s.get_meta(STARTED_AT_UTC_META_KEY)?.is_none() {
            s.set_meta(STARTED_AT_UTC_META_KEY, &Utc::now().to_rfc3339())?;
        }
        if s.get_meta(PREMATURE_PARKS_META_KEY)?.is_none() {
            s.set_meta(PREMATURE_PARKS_META_KEY, "0")?;
        }
        if s.get_meta(SPEC_REVISIONS_META_KEY)?.is_none() {
            s.set_meta(SPEC_REVISIONS_META_KEY, "{}")?;
        }
        Ok(())
    })
}

fn ready_providers(
    catalog: &crate::core::providers::ProviderCatalog,
) -> Vec<crate::core::providers::ProviderId> {
    catalog
        .providers
        .iter()
        .filter(|p| p.ready)
        .map(|p| p.id)
        .collect()
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "unit tests assert invariants directly"
)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::adapters::config::save_global_models_config;
    use crate::core::providers::{FailoverConfig, RoleModelTarget};

    #[test]
    fn open_for_hub_applies_global_models_config_and_repo_override_and_rejects_malformed() {
        let tmp = TempDir::new().expect("tempdir");
        let hub_home = tmp.path().join("hub-home");
        let repo = tmp.path().join("repo");
        let run_dir = tmp.path().join("run-1");
        std::fs::create_dir_all(repo.join(".swarm")).expect("mkdir .swarm");
        std::fs::create_dir_all(&run_dir).expect("mkdir run");

        let tgt = |d: &str, m: &str| RoleModelTarget {
            driver: d.to_owned(),
            provider: d.to_owned(),
            model: m.to_owned(),
            command: Vec::new(),
            reasoning_effort: None,
            billing: None,
            fallbacks: Vec::new(),
        };
        let global_cfg = ModelsConfig {
            defaults: tgt("codex", "global-builder-gpt5"),
            roles: BTreeMap::from([("reviewer".to_owned(), tgt("claude", "global-reviewer-opus"))]),
            failover: FailoverConfig {
                chain: vec!["global-builder-gpt5".to_owned(), "o3".to_owned()],
            },
            tools: std::collections::BTreeMap::new(),
            council: crate::core::council::CouncilConfig::default(),
        };
        save_global_models_config(&hub_home, &global_cfg).expect("save global models");

        let (broker, _) =
            SwarmBroker::open_for_hub(repo.clone(), run_dir, &hub_home).expect("open_for_hub");
        let b_res = broker.models_config().resolve(RoleId::Builder);
        assert_eq!(
            (b_res.model.as_str(), b_res.driver.as_str()),
            ("global-builder-gpt5", "codex")
        );
        assert_eq!(
            broker.models_config().resolve(RoleId::Reviewer).model,
            "global-reviewer-opus"
        );
        assert_eq!(
            broker.list_members().expect("members")[0].model,
            "global-builder-gpt5"
        );

        let added = broker
            .add_worker(
                &MemberName::coordinator(),
                AddWorkerParams {
                    name: "rev".to_owned(),
                    role: RoleId::Reviewer,
                    brief: "Review changes".to_owned(),
                    model: None,
                    workspace: WorkspaceMode::Inherit,
                    channels: vec!["main".to_owned()],
                    fork: None,
                    owned_paths: Vec::new(),
                },
            )
            .expect("add_worker");
        assert_eq!(added.model, "global-reviewer-opus");

        // Malformed repo `.swarm/models.toml` must fail explicitly instead of silently falling back.
        std::fs::write(repo.join(".swarm/models.toml"), "[[[broken toml")
            .expect("write malformed repo models");
        let bad_run = tmp.path().join("run-2");
        std::fs::create_dir_all(&bad_run).expect("mkdir bad_run");
        let err = SwarmBroker::open_for_hub(repo, bad_run, &hub_home);
        assert!(
            matches!(err, Err(BrokerError::Config(ConfigError::Parse { .. }))),
            "expected ConfigError::Parse on malformed repo models.toml, got {err:?}"
        );
    }

    #[test]
    fn reopening_legacy_run_without_telemetry_meta_does_not_stamp_fake_keys() {
        let tmp = TempDir::new().expect("tempdir");
        let repo = tmp.path().join("repo");
        let run_dir = repo.join(".swarm/runs/legacy-run");
        std::fs::create_dir_all(&run_dir).expect("mkdir legacy run dir");
        let db_path = run_dir.join("run.db");

        // Pre-populate an existing run.db that already has a coordinator member but NONE of the
        // T2 telemetry keys (simulating a pre-T2 run opened via `swarm-runner status`, Hub
        // history, or `resume`).
        {
            let store = BoardStore::open(&db_path).expect("open BoardStore");
            let coord = MemberRecord {
                name: MemberName::coordinator(),
                role: RoleId::Coordinator,
                parent: None,
                model: "claude".to_owned(),
                workspace_mode: WorkspaceMode::Inherit,
                workspace_path: repo.to_string_lossy().into_owned(),
                channels: vec![ChannelName::main()],
                state: MemberState::Waiting,
                wake_mode: WakeMode::Mentions,
                wait_since: Seq::ZERO,
                last_read_seq: Seq::ZERO,
                last_post_seq: Seq::ZERO,
                last_error: None,
                owned_paths: Vec::new(),
            };
            store.insert_member(&coord).expect("insert coordinator");
        }

        let (_broker, _tok) =
            SwarmBroker::open_with_models_config(repo, run_dir, ModelsConfig::default())
                .expect("reopen legacy run");

        let reopened_store = BoardStore::open(&db_path).expect("reopen store");
        for key in [
            SWARM_RUNNER_VERSION_META_KEY,
            STARTED_AT_UTC_META_KEY,
            PREMATURE_PARKS_META_KEY,
            SPEC_REVISIONS_META_KEY,
        ] {
            assert_eq!(
                reopened_store.get_meta(key).expect("read meta"),
                None,
                "reopening an existing pre-T2 run must NOT stamp fake '{key}'"
            );
        }
    }
}
