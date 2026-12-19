//! The bounded until-ready PR babysitter: poll, decide with [`evaluate_pr_state`], repair in an
//! isolated worktree, persist every step in `hub.db`. It never merges.
//!
//! Steps of one watcher are serialized by a per-watcher lock. Right after a start or a push,
//! GitHub lags (head ref, mergeability, check registration), so the watcher waits out a
//! post-push grace window instead of burning a fix round on stale data.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use swarm_core::ids::{CommitSha, RepoId, RunId};
use swarm_core::ports::DriverKind;
use swarm_core::types::SandboxMode;
use swarm_drivers::DriverExecutor;
use swarm_git::{PR_BABYSIT_DIR, WorkspaceRoot};
use swarm_store::{HubStore, PrBabysitterRecord, PrBabysitterState};
use tokio::sync::watch;

use crate::client::{GithubClient, MergeableState, PrDetails, PrState};
use crate::error::GithubError;
use crate::landing::now_utc;
use crate::policy::{PrAction, PrWatchSnapshot, evaluate_pr_state};

/// Default wait after a start or push before GitHub's view of the PR is trusted.
pub const DEFAULT_POST_PUSH_GRACE: Duration = Duration::from_secs(60);

/// The agent that runs repair turns.
#[derive(Debug, Clone)]
pub struct RemediationAgent {
    pub driver: DriverKind,
    pub provider: String,
    pub model: String,
    /// Explicit argv override for the driver binary.
    pub command: Option<Vec<String>>,
    pub env: BTreeMap<String, String>,
    /// Agent session/log dirs that must stay writable inside the sandbox.
    pub writable_session_dirs: Vec<String>,
    pub turn_timeout: Duration,
    /// Inactivity watchdog of repair turns (`None` = off).
    pub inactivity_timeout: Option<Duration>,
    /// OS sandbox of repair turns (the owner's config; `Enforced` unless they opted out).
    pub sandbox_mode: SandboxMode,
    /// Hub home: its run stores, MCP tokens and `hub.db` stay unreadable to the agent.
    pub hub_home: PathBuf,
    /// Turns `true` on Hub shutdown; a running repair turn is cancelled.
    pub shutdown: watch::Receiver<bool>,
}

/// In-process state of one watcher: its step lock, and when (and to what head) it last
/// started or pushed.
#[derive(Debug, Default)]
struct WatchMark {
    lock: Arc<tokio::sync::Mutex<()>>,
    since: Option<Instant>,
    pushed: Option<CommitSha>,
}

/// Watches pull requests until they are ready, merged, closed, or out of fix rounds.
#[derive(Clone)]
pub struct PrBabysitterService {
    pub(crate) hub: HubStore,
    pub(crate) client: Arc<dyn GithubClient>,
    pub(crate) executor: Arc<dyn DriverExecutor>,
    pub(crate) workspaces: WorkspaceRoot,
    pub(crate) agent: RemediationAgent,
    post_push_grace: Duration,
    marks: Arc<Mutex<HashMap<String, WatchMark>>>,
}

impl std::fmt::Debug for PrBabysitterService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PrBabysitterService")
            .field("workspaces", &self.workspaces)
            .field("agent", &self.agent)
            .field("post_push_grace", &self.post_push_grace)
            .finish_non_exhaustive()
    }
}

impl PrBabysitterService {
    /// Repair worktrees live under `<workspaces>/pr-babysit/<id>/`.
    pub fn new(
        hub: HubStore,
        client: Arc<dyn GithubClient>,
        executor: Arc<dyn DriverExecutor>,
        workspaces: WorkspaceRoot,
        agent: RemediationAgent,
    ) -> Self {
        Self {
            hub,
            client,
            executor,
            workspaces,
            agent,
            post_push_grace: DEFAULT_POST_PUSH_GRACE,
            marks: Arc::default(),
        }
    }

    /// Overrides [`DEFAULT_POST_PUSH_GRACE`].
    #[must_use]
    pub const fn with_post_push_grace(mut self, grace: Duration) -> Self {
        self.post_push_grace = grace;
        self
    }

    /// `<workspaces>/pr-babysit/<id>`.
    pub fn worktree_dir(&self, id: &str) -> PathBuf {
        self.workspaces.path().join(PR_BABYSIT_DIR).join(id)
    }

    fn marks(&self) -> std::sync::MutexGuard<'_, HashMap<String, WatchMark>> {
        self.marks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts the grace window of `id` (`pushed`: the head the hub just pushed).
    fn mark(&self, id: &str, pushed: Option<CommitSha>) {
        let mut marks = self.marks();
        let mark = marks.entry(id.to_owned()).or_default();
        mark.since = Some(Instant::now());
        mark.pushed = pushed;
    }

    /// Whether `id` started or pushed less than the grace window ago, and what it pushed.
    fn in_grace(&self, id: &str) -> (bool, Option<CommitSha>) {
        let marks = self.marks();
        let Some(mark) = marks.get(id) else {
            return (false, None);
        };
        let fresh = mark
            .since
            .is_some_and(|t| t.elapsed() < self.post_push_grace);
        (fresh, mark.pushed.clone())
    }

    /// Starts (or returns the existing) watcher `<repo-id>-pr-<number>` for an open PR.
    pub async fn start_watching(
        &self,
        repo_id: &RepoId,
        run_id: Option<&RunId>,
        pr_number: u64,
        max_fix_rounds: u32,
    ) -> Result<PrBabysitterRecord, GithubError> {
        let id = format!("{repo_id}-pr-{pr_number}");
        if let Some(existing) = self.hub.get_pr_babysitter(&id).await? {
            if self.in_grace(&id).1.is_none() {
                self.mark(&id, None);
            }
            return Ok(existing);
        }
        let repo_path = self.repo_path(repo_id).await?;
        let details = self.client.get_pr(&repo_path, pr_number).await?;
        let rec = PrBabysitterRecord {
            id,
            repo_id: repo_id.clone(),
            run_id: run_id.cloned(),
            pr_number,
            head_sha: parse_sha(&details.info.head_sha)?,
            base_branch: details.info.base_ref,
            state: PrBabysitterState::Watching,
            fix_rounds_used: 0,
            max_fix_rounds,
            last_error: None,
            updated_at_utc: now_utc(),
        };
        self.hub.upsert_pr_babysitter(&rec).await?;
        self.mark(&rec.id, None);
        Ok(rec)
    }

    /// Ends the watch of `id` on the owner's request (stored as `Failed`, so it is settled and
    /// no longer protects its run from GC).
    pub async fn stop_watching(&self, id: &str) -> Result<PrBabysitterRecord, GithubError> {
        let lock = self.step_lock(id);
        let _serialized = lock.lock().await;
        let mut rec = self.record(id).await?;
        rec.state = PrBabysitterState::Failed;
        rec.last_error = Some("stopped by the owner".to_owned());
        self.save(&mut rec).await?;
        Ok(rec)
    }

    /// Re-arms a settled (or stopped) watcher of `id` with a fresh fix budget.
    pub async fn restart_watching(&self, id: &str) -> Result<PrBabysitterRecord, GithubError> {
        let lock = self.step_lock(id);
        let _serialized = lock.lock().await;
        let mut rec = self.record(id).await?;
        rec.state = PrBabysitterState::Watching;
        rec.fix_rounds_used = 0;
        rec.last_error = None;
        self.save(&mut rec).await?;
        self.mark(id, None);
        Ok(rec)
    }

    fn step_lock(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(&self.marks().entry(id.to_owned()).or_default().lock)
    }

    async fn record(&self, id: &str) -> Result<PrBabysitterRecord, GithubError> {
        self.hub
            .get_pr_babysitter(id)
            .await?
            .ok_or_else(|| GithubError::InvalidState(format!("no PR babysitter {id}")))
    }

    /// One poll: read the PR, decide, and (for a fix action) run one repair round. Steps of one
    /// watcher never overlap. Settled watchers answer from their stored state without calling
    /// GitHub. A failed repair spends its round and is recorded in `last_error`; only
    /// GitHub/store errors are returned.
    pub async fn step_once(&self, id: &str) -> Result<PrAction, GithubError> {
        let lock = self.step_lock(id);
        let _serialized = lock.lock().await;
        let mut rec = self.record(id).await?;
        match rec.state {
            PrBabysitterState::Merged => return Ok(PrAction::StopMerged),
            PrBabysitterState::Closed => return Ok(PrAction::StopClosed),
            PrBabysitterState::Ready => return Ok(PrAction::ReadyToMerge),
            PrBabysitterState::Failed => {
                let why = rec.last_error.clone().unwrap_or_default();
                return Ok(PrAction::Escalate(why));
            }
            // Another process (or a crash) left a repair mid-flight: never run a duplicate.
            PrBabysitterState::Fixing if self.recently_updated(&rec) => return Ok(PrAction::Wait),
            PrBabysitterState::Watching | PrBabysitterState::Fixing => {}
        }
        let repo_path = self.repo_path(&rec.repo_id).await?;
        let details = self.client.get_pr(&repo_path, rec.pr_number).await?;
        if self.github_lags(&rec, &details) {
            return Ok(PrAction::Wait);
        }
        if let Ok(sha) = CommitSha::parse(&details.info.head_sha) {
            rec.head_sha = sha;
        }
        rec.base_branch.clone_from(&details.info.base_ref);
        let snap = PrWatchSnapshot::from_details(&details, rec.fix_rounds_used, rec.max_fix_rounds);
        let action = evaluate_pr_state(&snap);
        rec.state = match &action {
            PrAction::StopMerged => PrBabysitterState::Merged,
            PrAction::StopClosed => PrBabysitterState::Closed,
            PrAction::Escalate(why) => {
                rec.last_error = Some(why.clone());
                PrBabysitterState::Failed
            }
            PrAction::ReadyToMerge => PrBabysitterState::Ready,
            PrAction::Wait => PrBabysitterState::Watching,
            PrAction::FixCi { .. } | PrAction::AddressReview { .. } | PrAction::RebaseConflict => {
                rec.state = PrBabysitterState::Fixing;
                self.save(&mut rec).await?;
                let result = self.remediate(&repo_path, &rec, &details, &action).await;
                rec.fix_rounds_used = rec.fix_rounds_used.saturating_add(1);
                match result {
                    Ok(sha) => {
                        rec.last_error = None;
                        self.announce_fix(&repo_path, &rec, &sha, &action).await;
                        self.mark(&rec.id, Some(sha.clone()));
                        rec.head_sha = sha;
                    }
                    Err(e) => {
                        tracing::warn!(id, error = %e, "PR repair round failed");
                        rec.last_error = Some(e.to_string());
                    }
                }
                PrBabysitterState::Watching
            }
        };
        self.save(&mut rec).await?;
        Ok(action)
    }

    /// Polls with [`Self::step_once`] every `poll_interval` until the action settles or
    /// `max_iterations` polls ran; returns the last action.
    pub async fn run_until_settled(
        &self,
        id: &str,
        poll_interval: Duration,
        max_iterations: u32,
    ) -> Result<PrAction, GithubError> {
        let mut last = PrAction::Wait;
        for i in 0..max_iterations {
            if i > 0 {
                tokio::time::sleep(poll_interval).await;
            }
            last = self.step_once(id).await?;
            if last.is_settled() {
                break;
            }
        }
        Ok(last)
    }

    /// An open PR whose GitHub view cannot be trusted yet: mergeability not computed, our own
    /// push not visible, or (within the grace window) no checks registered.
    fn github_lags(&self, rec: &PrBabysitterRecord, details: &PrDetails) -> bool {
        if details.info.state != PrState::Open {
            return false;
        }
        let (fresh, pushed) = self.in_grace(&rec.id);
        let our_push_pending = fresh
            && pushed.as_ref() == Some(&rec.head_sha)
            && details.info.head_sha != rec.head_sha.as_str();
        details.info.mergeable == MergeableState::Unknown
            || our_push_pending
            || (fresh && details.checks.is_empty())
    }

    /// `rec` was saved less than the grace window ago.
    fn recently_updated(&self, rec: &PrBabysitterRecord) -> bool {
        chrono::DateTime::parse_from_rfc3339(&rec.updated_at_utc).is_ok_and(|at| {
            let age = chrono::Utc::now().signed_duration_since(at);
            age.to_std().is_ok_and(|age| age < self.post_push_grace)
        })
    }

    async fn repo_path(&self, repo_id: &RepoId) -> Result<PathBuf, GithubError> {
        let repo = self
            .hub
            .get_repo(repo_id)
            .await?
            .ok_or_else(|| GithubError::InvalidState(format!("unknown repo {repo_id}")))?;
        Ok(PathBuf::from(repo.path))
    }

    async fn save(&self, rec: &mut PrBabysitterRecord) -> Result<(), GithubError> {
        rec.updated_at_utc = now_utc();
        Ok(self.hub.upsert_pr_babysitter(rec).await?)
    }

    /// Best-effort PR comment saying what was pushed; a failure only logs.
    async fn announce_fix(
        &self,
        repo_path: &std::path::Path,
        rec: &PrBabysitterRecord,
        sha: &CommitSha,
        action: &PrAction,
    ) {
        let what = match action {
            PrAction::FixCi { checks } => format!("failing checks: {}", checks.join(", ")),
            PrAction::AddressReview { threads } => format!("{} review thread(s)", threads.len()),
            _ => format!("a merge conflict with `{}`", rec.base_branch),
        };
        let body = format!(
            "swarm-runner pushed `{sha}` (fix round {}/{}) to address {what}. \
             It will not merge this PR.",
            rec.fix_rounds_used, rec.max_fix_rounds
        );
        if let Err(e) = self
            .client
            .post_pr_comment(repo_path, rec.pr_number, &body)
            .await
        {
            tracing::warn!(pr = rec.pr_number, error = %e, "could not comment on PR");
        }
    }
}

pub(crate) fn parse_sha(raw: &str) -> Result<CommitSha, GithubError> {
    CommitSha::parse(raw).map_err(|e| GithubError::InvalidState(format!("PR head: {e}")))
}
