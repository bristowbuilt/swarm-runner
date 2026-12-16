//! The bounded until-ready PR babysitter: poll, decide with [`evaluate_pr_state`], repair in an
//! isolated worktree, persist every step in `hub.db`. It never merges.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use swarm_core::ids::{CommitSha, RepoId, RunId};
use swarm_core::ports::DriverKind;
use swarm_drivers::DriverExecutor;
use swarm_git::WorkspaceRoot;
use swarm_store::{HubStore, PrBabysitterRecord, PrBabysitterState};

use crate::client::GithubClient;
use crate::error::GithubError;
use crate::landing::now_utc;
use crate::policy::{PrAction, PrWatchSnapshot, evaluate_pr_state};

/// The agent that runs repair turns.
#[derive(Debug, Clone, PartialEq, Eq)]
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
}

/// Watches pull requests until they are ready, merged, closed, or out of fix rounds.
#[derive(Clone)]
pub struct PrBabysitterService {
    pub(crate) hub: HubStore,
    pub(crate) client: Arc<dyn GithubClient>,
    pub(crate) executor: Arc<dyn DriverExecutor>,
    pub(crate) workspaces: WorkspaceRoot,
    pub(crate) agent: RemediationAgent,
}

impl std::fmt::Debug for PrBabysitterService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PrBabysitterService")
            .field("workspaces", &self.workspaces)
            .field("agent", &self.agent)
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
        }
    }

    /// `<workspaces>/pr-babysit/<id>`.
    pub fn worktree_dir(&self, id: &str) -> PathBuf {
        self.workspaces.path().join("pr-babysit").join(id)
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
        Ok(rec)
    }

    /// One poll: read the PR, decide, and (for a fix action) run one repair round. Settled
    /// watchers answer from their stored state without calling GitHub. A failed repair spends
    /// its round and is recorded in `last_error`; only GitHub/store errors are returned.
    pub async fn step_once(&self, id: &str) -> Result<PrAction, GithubError> {
        let mut rec = self
            .hub
            .get_pr_babysitter(id)
            .await?
            .ok_or_else(|| GithubError::InvalidState(format!("no PR babysitter {id}")))?;
        match rec.state {
            PrBabysitterState::Merged => return Ok(PrAction::StopMerged),
            PrBabysitterState::Closed => return Ok(PrAction::StopClosed),
            PrBabysitterState::Failed => {
                let why = rec.last_error.clone().unwrap_or_default();
                return Ok(PrAction::Escalate(why));
            }
            PrBabysitterState::Watching | PrBabysitterState::Fixing => {}
        }
        let repo_path = self.repo_path(&rec.repo_id).await?;
        let details = self.client.get_pr(&repo_path, rec.pr_number).await?;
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
            // ponytail: the store has no Ready state; ReadyToMerge stays Watching and a
            // resumed watcher simply re-reports it.
            PrAction::Wait | PrAction::ReadyToMerge => PrBabysitterState::Watching,
            PrAction::FixCi { .. } | PrAction::AddressReview { .. } | PrAction::RebaseConflict => {
                rec.state = PrBabysitterState::Fixing;
                self.save(&mut rec).await?;
                let result = self.remediate(&repo_path, &rec, &details, &action).await;
                rec.fix_rounds_used = rec.fix_rounds_used.saturating_add(1);
                match result {
                    Ok(sha) => {
                        rec.last_error = None;
                        self.announce_fix(&repo_path, &rec, &sha, &action).await;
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
