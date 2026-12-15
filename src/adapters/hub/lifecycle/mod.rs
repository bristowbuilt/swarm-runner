mod campaign;
mod campaign_append;
mod escalations;
pub mod github_pr;
mod linear_sync;
pub mod pr_babysit;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, MutexGuard};

use chrono::Utc;
use tokio::sync::watch;

use crate::adapters::broker::{RunProgress, RunState, SwarmBroker};
use crate::adapters::config::load_effective_models_config;
use crate::adapters::drivers::TurnExecutor;
use crate::adapters::git;
use crate::adapters::hub::SwarmHub;
use crate::adapters::hub::store::AdvisorStore;
use crate::adapters::hub::types::{
    ActiveSwarm, HubError, HubEvent, RunRecord, lock_hub, truncate_chars,
};
use crate::adapters::supervisor::{AttachedRunOptions, SwarmSupervisor};
use crate::adapters::worktree_cache;
use crate::core::board::{SpawnFailureSnapshot, format_spawn_blocked_summary};
use crate::core::error::CoreError;
use crate::core::escalation::{
    EscalationCategory, EscalationOption, EscalationStatus, PR_FALLBACK_BLOCKED_MARKER,
    PR_FALLBACK_PUSH_OPTION, PR_FALLBACK_SKIP_OPTION, SwarmEscalation,
    WORKTREE_FALLBACK_APPROVE_OPTION, WORKTREE_FALLBACK_DENY_OPTION, WORKTREE_FALLBACK_MARKER,
    is_pr_fallback_blocked_escalation, is_worktree_fallback_escalation,
};
use crate::core::github::build_swarm_pr_branch;
use crate::core::linear::SwarmLifecycleEvent;
use crate::core::types::{MemberName, Seq};

/// Worktree directory name for a run-scoped isolated root checkout (`<run_dir>/worktrees/run-root`).
pub(super) const RUN_ROOT_WORKTREE_NAME: &str = "run-root";

/// Commit message when saving uncommitted changes left in `run-root` before terminal removal.
const RUN_ROOT_SAVE_MESSAGE: &str = "swarm-runner: uncommitted run-root work saved at run end";

/// Returns `<run_dir>/worktrees/run-root`.
pub(super) fn run_root_worktree_dir(run_dir: &Path) -> PathBuf {
    run_dir.join("worktrees").join(RUN_ROOT_WORKTREE_NAME)
}

/// What the run view shows: the run, how long it has run, and its progress per ticket.
#[derive(Debug, serde::Serialize)]
pub struct RunView {
    pub title: String,
    /// `running`, `completed`, `paused`, `stopped`, `interrupted` or `failed`; `unknown` without a record.
    pub status: String,
    pub live: bool,
    pub elapsed_secs: i64,
    #[serde(flatten)]
    pub progress: RunProgress,
}

impl<E: TurnExecutor + 'static> SwarmHub<E> {
    /// The run view of `run_id`. Reads only: nothing about the run changes.
    pub fn run_view(&self, repo_id: &str, run_id: &str) -> Result<RunView, HubError> {
        // Looking creates nothing: a run whose store is gone is refused here, before any other
        // store is opened.
        let broker = self.resolve_run_broker(repo_id, run_id)?;
        let (_, store) = self.open_store(repo_id)?;
        let rec = store
            .list_run_records()?
            .into_iter()
            .find(|r| r.run_id == run_id);
        let decisions: Vec<_> = store
            .list_escalations()?
            .into_iter()
            .filter(|e| e.run_id == run_id)
            .collect();
        let live = self
            .active_swarm(repo_id)
            .is_some_and(|a| a.run_id == run_id);
        let now = Utc::now();
        let time = |raw: Option<&str>| {
            raw.and_then(|r| chrono::DateTime::parse_from_rfc3339(r).ok())
                .map(|t| t.with_timezone(&Utc))
        };
        let status = rec.as_ref().map_or("unknown", |r| r.status.as_str());
        let state = if live {
            RunState::live()
        } else {
            RunState::ended(
                status,
                rec.as_ref()
                    .and_then(|r| time(r.finished_at_utc.as_deref())),
            )
        };
        let progress = broker.run_progress(&decisions, &state, now)?;
        // An ended run with no end time ended at its last post, as its tickets' times do.
        let last_post = || {
            broker
                .latest_posts(1)
                .ok()
                .and_then(|p| p.last().and_then(|p| time(Some(&p.timestamp_utc))))
        };
        // With neither an end time nor a post, how long it ran is not known: 0, not a clock.
        let elapsed_secs = rec.as_ref().map_or(0, |r| {
            let end = if live {
                Some(now)
            } else {
                time(r.finished_at_utc.as_deref()).or_else(last_post)
            };
            match (time(Some(&r.started_at_utc)), end) {
                (Some(s), Some(e)) => (e - s).num_seconds().max(0),
                _ => 0,
            }
        });
        Ok(RunView {
            title: rec
                .as_ref()
                .map_or_else(|| run_id.to_owned(), |r| r.title.clone()),
            status: rec.map_or_else(|| "unknown".to_owned(), |r| r.status),
            live,
            elapsed_secs,
            progress,
        })
    }

    /// Resolves either the live active `SwarmBroker` or a cached read-only historical broker for a run.
    pub fn resolve_run_broker(
        &self,
        repo_id: &str,
        run_id: &str,
    ) -> Result<Arc<SwarmBroker>, HubError> {
        if let Some(active) = self.active_swarm(repo_id)
            && active.run_id == run_id
        {
            return Ok(active.broker);
        }
        let key = (repo_id.to_owned(), run_id.to_owned());
        if let Some(cached) = self.cached_historical_broker(&key)? {
            return Ok(cached);
        }

        // Serialize cold opens so concurrent requests for an uncached run share one `SwarmBroker`
        // (and its `CheckJobRegistry`) without blocking warm cache hits.
        let _open_guard = lock_hub(&self.historical_broker_open)?;
        if let Some(active) = self.active_swarm(repo_id)
            && active.run_id == run_id
        {
            return Ok(active.broker);
        }
        if let Some(cached) = self.cached_historical_broker(&key)? {
            return Ok(cached);
        }

        let repo = self.get_repo(repo_id)?;
        let repo_path = PathBuf::from(&repo.path);
        // Reject path traversal in run_id.
        if run_id.contains('/')
            || run_id.contains('\\')
            || run_id.contains("..")
            || run_id.is_empty()
        {
            return Err(HubError::RunNotFound(run_id.to_owned()));
        }
        let run_dir = repo_path.join(".swarm/runs").join(run_id);
        if !run_dir.join("run.db").is_file() {
            return Err(HubError::RunNotFound(run_id.to_owned()));
        }
        let run_root = run_root_worktree_dir(&run_dir);
        let broker_repo_root = if run_root.is_dir() {
            run_root
        } else {
            repo_path.clone()
        };
        let models_cfg = load_effective_models_config(Some(&repo_path), &self.hub_home, None)
            .map(|(cfg, _)| cfg)
            .unwrap_or_default();
        let (broker, _) =
            SwarmBroker::open_with_models_config(broker_repo_root, run_dir, models_cfg)?;
        let broker = Arc::new(broker);
        let mut cache = lock_hub(&self.historical_brokers)?;
        let entry = cache.entry(key).or_insert_with(|| Arc::clone(&broker));
        Ok(Arc::clone(entry))
    }

    fn cached_historical_broker(
        &self,
        key: &(String, String),
    ) -> Result<Option<Arc<SwarmBroker>>, HubError> {
        let cached = self
            .historical_brokers
            .lock()
            .ok()
            .and_then(|m| m.get(key).cloned());
        let Some(cached) = cached else {
            return Ok(None);
        };
        // Its store was deleted or moved since it was opened: the run is gone, and nothing is
        // answered from memory.
        if cached.run_dir().join("run.db").is_file() {
            return Ok(Some(cached));
        }
        if let Ok(mut cache) = self.historical_brokers.lock() {
            cache.remove(key);
        }
        Err(HubError::RunNotFound(key.1.clone()))
    }

    /// Acquires the active-swarms critical section and enforces bidirectional mutual exclusion
    /// against an in-progress self-update as well as the max-1 active swarm per repo invariant.
    pub(super) fn acquire_launch_slot(
        &self,
        repo_id: &str,
        repo_name: &str,
    ) -> Result<MutexGuard<'_, HashMap<String, ActiveSwarm>>, HubError> {
        let active_guard = lock_hub(&self.active_swarms)?;
        if self.is_update_in_progress() {
            return Err(HubError::SelfUpdateConflict(
                "cannot launch or resume a swarm while a self-update is in progress".to_owned(),
            ));
        }
        if active_guard.contains_key(repo_id) {
            return Err(HubError::SwarmAlreadyActive(repo_name.to_owned()));
        }
        Ok(active_guard)
    }

    /// Resumes an interrupted swarm run from its persisted `run.db` and worktrees. Completed and
    /// stopped runs are refused: their worktrees were cleaned up when they ended.
    pub fn resume_run(
        self: &Arc<Self>,
        repo_id: &str,
        run_id: &str,
    ) -> Result<RunRecord, HubError> {
        let (repo, store) = self.open_store(repo_id)?;
        let mut active_guard = self.acquire_launch_slot(repo_id, &repo.name)?;

        let mut rec = store
            .list_run_records()?
            .into_iter()
            .find(|r| r.run_id == run_id)
            .ok_or_else(|| HubError::RunNotFound(run_id.to_owned()))?;
        if rec.status == "completed" {
            return Err(HubError::Core(CoreError::InvalidConfig(format!(
                "run '{run_id}' is already completed"
            ))));
        }
        if rec.status == "stopped" {
            // Stopping a run cleans up its worktrees; resuming would put workers in the main checkout.
            return Err(HubError::Core(CoreError::InvalidConfig(format!(
                "run '{run_id}' was stopped and its worktrees were cleaned up; start a new run instead"
            ))));
        }

        let repo_path = PathBuf::from(&repo.path);
        let run_dir = PathBuf::from(&rec.run_dir);
        if !run_dir.join("run.db").is_file() {
            return Err(HubError::RunNotFound(format!(
                "persisted board missing for '{run_id}' at '{}'",
                run_dir.display()
            )));
        }
        let run_root = run_root_worktree_dir(&run_dir);
        let broker_repo_root = if run_root.is_dir() {
            run_root
        } else {
            repo_path.clone()
        };

        let (broker, coord_token) =
            SwarmBroker::open_for_hub(broker_repo_root, run_dir, &self.hub_home)?;
        let broker = Arc::new(broker);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        "running".clone_into(&mut rec.status);
        rec.finished_at_utc = None;
        store.upsert_run_record(&rec)?;
        self.dismiss_spawn_blocked_escalations(repo_id, run_id, &store);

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

        if let Ok(mut cache) = self.historical_brokers.lock() {
            cache.remove(&(repo_id.to_owned(), run_id.to_owned()));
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
            true,
        );
        Ok(rec)
    }

    /// Gracefully stops all active swarms during server shutdown, marking them `interrupted`
    /// so they surface for 1-click resume when the daemon restarts.
    pub fn shutdown_all_swarms(&self) {
        if let Ok(mut logins) = self.active_logins.lock() {
            for (_, handle) in logins.drain() {
                handle.abort();
            }
        }
        let active: Vec<(String, ActiveSwarm)> = match self.active_swarms.lock() {
            Ok(mut guard) => guard.drain().collect(),
            Err(_) => return,
        };
        for (repo_id, swarm) in active {
            let _ = swarm.shutdown_tx.send(true);
            if let Ok((_, store)) = self.open_store(&repo_id) {
                if let Ok(runs) = store.list_run_records() {
                    if let Some(mut rec) = runs.into_iter().find(|r| r.run_id == swarm.run_id) {
                        if rec.status == "running" {
                            "interrupted".clone_into(&mut rec.status);
                            rec.finished_at_utc = Some(Utc::now().to_rfc3339());
                            if rec.summary.trim().is_empty() {
                                "Interrupted by graceful hub shutdown — board & worktrees preserved."
                                    .clone_into(&mut rec.summary);
                            }
                            let _ = store.upsert_run_record(&rec);
                        }
                    }
                }
            }
        }
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "lifecycle wiring carries registered repo path alongside broker and shutdown channel"
    )]
    pub(super) fn spawn_swarm_lifecycle(
        self: &Arc<Self>,
        repo_id: String,
        repo_path: PathBuf,
        rec: RunRecord,
        broker: Arc<SwarmBroker>,
        coord_token: String,
        shutdown_rx: watch::Receiver<bool>,
        resume: bool,
    ) {
        let hub = Arc::clone(self);
        let run_id = rec.run_id.clone();
        let run_title = rec.title.clone();
        // Always open AdvisorStore against the registered repository path (`<repo>/.swarm/advisor.db`),
        // NOT `broker.repo_root()`, which may be `<run_dir>/worktrees/run-root`.
        let advisor_repo_path = repo_path.clone();
        let awaiting_run_id = run_id.clone();
        broker.set_awaiting_user_check(move || {
            AdvisorStore::open(&advisor_repo_path)
                .and_then(|store| store.list_escalations())
                .is_ok_and(|escalations| {
                    escalations.iter().any(|esc| {
                        esc.run_id == awaiting_run_id
                            && matches!(
                                esc.status,
                                EscalationStatus::AwaitingUser | EscalationStatus::PendingAdvisor
                            )
                    })
                })
        });
        let mcp_url = format!("{}/runs/{repo_id}/{run_id}/mcp", self.base_url());
        let board_url = format!("{}/runs/{repo_id}/{run_id}/board", self.base_url());
        let goal = rec.goal.clone();
        let watchdog = self.watchdog_interval;
        let escalation_listener = escalations::spawn_escalation_listener(
            Arc::clone(&hub),
            repo_id.clone(),
            run_id.clone(),
            run_title.clone(),
            Arc::clone(&broker),
        );
        escalations::recover_pending_advisor_escalations(&hub, &repo_id, &run_id, &run_title);
        tokio::spawn(async move {
            let supervisor = SwarmSupervisor::new(Arc::clone(&hub.executor));
            let summary = supervisor
                .run_attached(
                    Arc::clone(&broker),
                    AttachedRunOptions {
                        goal,
                        mcp_url,
                        board_url,
                        coord_token,
                        driver_override: None,
                        model_override: None,
                        watchdog_interval: watchdog,
                        resume,
                    },
                    shutdown_rx,
                )
                .await;
            // Wait for it to stop: a card sync still running must not land after the run's
            // cards are closed below.
            escalation_listener.abort();
            let _ = escalation_listener.await;

            // The entry may already belong to a newer run of this repo (stopped, then resumed at
            // once); that run is not ours to remove, prune or mark stopped.
            let (was_active, superseded) =
                hub.active_swarms
                    .lock()
                    .map_or((false, false), |mut guard| match guard.get(&repo_id) {
                        Some(a) if Arc::ptr_eq(&a.broker, &broker) => {
                            guard.remove(&repo_id);
                            (true, false)
                        }
                        Some(_) => (false, true),
                        None => (false, false),
                    });
            if superseded {
                return;
            }

            // If shutdown_all_swarms already drained this run during daemon shutdown, preserve its
            // `interrupted` record and its worktrees so it can be resumed.
            let finishing = was_active || summary.completed || summary.spawn_paused.is_some();
            let worker_cleanup_notice = if !finishing || summary.spawn_paused.is_some() {
                None
            } else if summary.completed {
                // The supervisor already cleaned up worktrees and merged branches on completion.
                summary.cleanup_notice.clone()
            } else {
                // Stopped from the Hub (or ended without a final post): same cleanup as completion,
                // which saves uncommitted work to each worker's branch and keeps unmerged branches.
                broker.prune_run_worktrees().notice()
            };
            let run_root_notice = if finishing && summary.spawn_paused.is_none() {
                let expected_branch = build_swarm_pr_branch(&run_id, &run_title);
                cleanup_run_root_worktree(&repo_path, broker.run_dir(), &expected_branch)
            } else {
                None
            };
            let cleanup_notice = combine_notices(worker_cleanup_notice, run_root_notice);
            if let Ok(mut cache) = hub.historical_brokers.lock() {
                if broker.repo_root().is_dir() {
                    cache.insert((repo_id.clone(), run_id.clone()), broker);
                } else {
                    cache.remove(&(repo_id.clone(), run_id.clone()));
                }
            }
            if !finishing {
                return;
            }
            finalize_swarm_run(
                &hub,
                repo_id,
                run_id,
                run_title,
                rec,
                summary,
                cleanup_notice,
            )
            .await;
        });
    }

    pub fn stop_active_swarm(&self, repo_id: &str) -> Result<String, HubError> {
        let active = self
            .active_swarm(repo_id)
            .ok_or_else(|| HubError::RunNotFound(format!("no active swarm for '{repo_id}'")))?;
        let _ = active.shutdown_tx.send(true);
        Ok(active.run_id)
    }

    pub fn steer_active_swarm(&self, repo_id: &str, message: &str) -> Result<Seq, HubError> {
        if message.trim().is_empty() {
            return Err(HubError::Core(CoreError::InvalidConfig(
                "steer message must not be empty".to_owned(),
            )));
        }
        let active = self
            .active_swarm(repo_id)
            .ok_or_else(|| HubError::RunNotFound(format!("no active swarm for '{repo_id}'")))?;
        let owner = MemberName::parse_any("owner")?;
        let post = active.broker.post_message(&owner, Some("main"), message)?;
        Ok(post.seq)
    }

    /// Ensures exactly one `AwaitingUser` ("Needs You") escalation exists for `run_id` when a
    /// swarm run pauses after consecutive process spawn failures, deduplicating against any
    /// existing escalation for this run and quoting both the exact error and resolved program path.
    pub fn ensure_spawn_blocked_escalation(
        &self,
        repo_id: &str,
        run_id: &str,
        snapshot: &SpawnFailureSnapshot,
    ) -> Result<SwarmEscalation, HubError> {
        let (_, store) = self.open_store(repo_id)?;
        let coord_summary = format_spawn_blocked_summary(snapshot);
        let target = self.member_target(repo_id, run_id, &snapshot.member);
        let provider = target.as_ref().map(|t| t.provider.as_str());
        let driver = target.as_ref().map(|t| t.driver.as_str());
        let fix_hint = crate::adapters::providers::resolve_spawn_fix_hint(
            provider,
            driver,
            std::path::Path::new(&snapshot.program_path),
            &snapshot.error,
        );
        let tool_label = spawn_tool_label(provider, driver, &snapshot.program_path);
        let coord_details = format!(
            "Member: {}\nConsecutive spawn failures: {}\nResolved executable: {}\nError: {}\nSuggested fix: {}",
            snapshot.member, snapshot.failures, snapshot.program_path, snapshot.error, fix_hint
        );
        let user_title = format!("Paused — can't start {tool_label}");
        let attempts = if snapshot.failures == 1 {
            "1 time".to_owned()
        } else {
            format!("{} times in a row", snapshot.failures)
        };
        let user_summary = format!(
            "Couldn't start {} {attempts}.\n\nTool path: {}\nError: {}\nSuggested fix: {}\n\nFix the tool or PATH in Settings → Tools, then resume the run.",
            snapshot.member, snapshot.program_path, snapshot.error, fix_hint
        );

        let existing: Vec<SwarmEscalation> = store
            .list_escalations()?
            .into_iter()
            .filter(|e| {
                e.run_id == run_id
                    && e.design_check.is_none()
                    && e.category == EscalationCategory::UnrecoverableFailure
                    && e.coordinator_summary.contains("[spawn-blocked]")
            })
            .collect();

        if let Some(awaiting) = existing
            .iter()
            .find(|e| e.status == EscalationStatus::AwaitingUser)
        {
            return Ok(awaiting.clone());
        }

        if let Some(pending) = existing
            .iter()
            .find(|e| e.status == EscalationStatus::PendingAdvisor)
        {
            return match self.escalate_to_user(
                repo_id,
                &pending.id,
                &user_title,
                &user_summary,
                &[],
            ) {
                Ok(promoted) => Ok(promoted),
                Err(err) => {
                    let current = store.get_escalation(&pending.id)?;
                    if current.status == EscalationStatus::AwaitingUser {
                        Ok(current)
                    } else {
                        Err(err)
                    }
                }
            };
        }

        let created = store.create_escalation(
            run_id,
            "main",
            EscalationCategory::UnrecoverableFailure,
            &coord_summary,
            Some(&coord_details),
        )?;
        self.emit(HubEvent::EscalationCreated {
            repo_id: repo_id.to_owned(),
            escalation: created.clone(),
        });
        self.escalate_to_user(repo_id, &created.id, &user_title, &user_summary, &[])
    }

    /// Ensures a single `AwaitingUser` Decision Card asking the owner whether builders/testers
    /// may fall back to `workspace: "inherit"` after git worktree creation failed.
    pub fn ensure_worktree_fallback_escalation(
        &self,
        repo_id: &str,
        run_id: &str,
        worktree_error: &str,
    ) -> Result<SwarmEscalation, HubError> {
        let clean_err = match worktree_error.trim() {
            "" => "git worktree creation failed",
            other => other,
        };
        let coord_summary = format!(
            "{WORKTREE_FALLBACK_MARKER} Git worktree creation failed; owner consent required before builders/testers may work in the main checkout."
        );
        let coord_details = format!(
            "Run: {run_id}\nWorktree error: {clean_err}\nBuilders and testers remain blocked from workspace 'inherit' until the owner explicitly approves."
        );
        let user_summary = format!(
            "Git couldn't create an isolated worktree for this run, so builders and testers were stopped before editing your checkout.\n\nError: {clean_err}\n\nChoose whether to allow this run to build directly in your main checkout, or keep worktrees required while you fix the worktree issue."
        );
        let options = [
            EscalationOption {
                label: WORKTREE_FALLBACK_DENY_OPTION.to_owned(),
                recommended: true,
            },
            EscalationOption {
                label: WORKTREE_FALLBACK_APPROVE_OPTION.to_owned(),
                recommended: false,
            },
        ];
        self.ensure_owner_decision_card(
            repo_id,
            run_id,
            is_worktree_fallback_escalation,
            &coord_summary,
            &coord_details,
            "Worktrees failed — build in your main checkout?",
            &user_summary,
            &options,
        )
    }

    /// Ensures a single `AwaitingUser` Decision Card when consented-fallback PR-per-swarm cannot
    /// safely auto-push (e.g., HEAD contains non-run commits or dirty tree), surfacing the manual
    /// "Push and open PR" action.
    pub fn ensure_pr_fallback_blocked_escalation(
        &self,
        repo_id: &str,
        run_id: &str,
        branch: &str,
        base: &str,
        title: &str,
        reason: &str,
    ) -> Result<SwarmEscalation, HubError> {
        let clean_reason = match reason.trim() {
            "" => "checkout state was not safe for automatic branch push",
            other => other,
        };
        let clean_title = title.trim();
        let coord_summary = format!(
            "{PR_FALLBACK_BLOCKED_MARKER} Automatic PR push blocked for branch `{branch}`: {clean_reason}"
        );
        let coord_details = format!(
            "Run: {run_id}\nTitle: {clean_title}\nTarget branch: {branch}\nBase branch: {base}\nReason: {clean_reason}\nManual action: {PR_FALLBACK_PUSH_OPTION} (POST /push-pr)"
        );
        let user_title = if clean_title.is_empty() {
            "PR not pushed — checkout needs review".to_owned()
        } else {
            format!("PR not pushed — {clean_title}")
        };
        let user_summary = format!(
            "Swarm run `{run_id}` finished in consented checkout fallback mode, but automatic PR creation for branch `{branch}` (base `{base}`) was blocked so unrelated changes aren't pushed.\n\nReason: {clean_reason}\n\nInspect your checkout and use \"{PR_FALLBACK_PUSH_OPTION}\" when ready."
        );
        let options = [
            EscalationOption {
                label: PR_FALLBACK_PUSH_OPTION.to_owned(),
                recommended: false,
            },
            EscalationOption {
                label: PR_FALLBACK_SKIP_OPTION.to_owned(),
                recommended: true,
            },
        ];
        self.ensure_owner_decision_card(
            repo_id,
            run_id,
            is_pr_fallback_blocked_escalation,
            &coord_summary,
            &coord_details,
            &user_title,
            &user_summary,
            &options,
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "shared deduplicating builder for owner-facing Decision Cards"
    )]
    fn ensure_owner_decision_card(
        &self,
        repo_id: &str,
        run_id: &str,
        matches_card: fn(&SwarmEscalation) -> bool,
        coord_summary: &str,
        coord_details: &str,
        user_title: &str,
        user_summary: &str,
        options: &[EscalationOption],
    ) -> Result<SwarmEscalation, HubError> {
        let (_, store) = self.open_store(repo_id)?;
        let existing: Vec<SwarmEscalation> = store
            .list_escalations()?
            .into_iter()
            .filter(|e| e.run_id == run_id && matches_card(e))
            .collect();

        if let Some(awaiting) = existing
            .iter()
            .find(|e| e.status == EscalationStatus::AwaitingUser)
        {
            return Ok(awaiting.clone());
        }

        if let Some(pending) = existing
            .iter()
            .find(|e| e.status == EscalationStatus::PendingAdvisor)
        {
            return match self.escalate_to_user(
                repo_id,
                &pending.id,
                user_title,
                user_summary,
                options,
            ) {
                Ok(promoted) => Ok(promoted),
                Err(err) => {
                    let current = store.get_escalation(&pending.id)?;
                    if current.status == EscalationStatus::AwaitingUser {
                        Ok(current)
                    } else {
                        Err(err)
                    }
                }
            };
        }

        let created = store.create_escalation(
            run_id,
            "main",
            EscalationCategory::ExternalActionRequired,
            coord_summary,
            Some(coord_details),
        )?;
        self.emit(HubEvent::EscalationCreated {
            repo_id: repo_id.to_owned(),
            escalation: created.clone(),
        });
        self.escalate_to_user(repo_id, &created.id, user_title, user_summary, options)
    }

    fn dismiss_spawn_blocked_escalations(&self, repo_id: &str, run_id: &str, store: &AdvisorStore) {
        let Ok(escalations) = store.list_escalations() else {
            return;
        };
        for esc in escalations {
            if esc.run_id == run_id
                && esc.design_check.is_none()
                && esc.category == EscalationCategory::UnrecoverableFailure
                && matches!(
                    esc.status,
                    EscalationStatus::AwaitingUser | EscalationStatus::PendingAdvisor
                )
                && esc.coordinator_summary.contains("[spawn-blocked]")
                && let Ok(updated) = store
                    .dismiss_escalation(&esc.id, Some("Run resumed after resolving launch issue."))
            {
                self.emit(HubEvent::EscalationUpdated {
                    repo_id: repo_id.to_owned(),
                    escalation: updated,
                });
            }
        }
    }
    fn member_target(
        &self,
        repo_id: &str,
        run_id: &str,
        member: &MemberName,
    ) -> Option<crate::core::providers::RoleModelTarget> {
        use crate::core::types::RoleId;

        self.resolve_run_broker(repo_id, run_id).ok().map(|broker| {
            let cfg = broker.models_config();
            let rec = broker
                .list_members()
                .ok()
                .and_then(|ms| ms.into_iter().find(|m| &m.name == member));
            let role = rec.as_ref().map_or(RoleId::Coordinator, |m| m.role);
            let role_target = cfg.resolve(role);
            rec.as_ref()
                .and_then(|m| cfg.configured_target_for_member(&role_target, &m.model))
                .unwrap_or(role_target)
        })
    }
}

fn combine_notices(first: Option<String>, second: Option<String>) -> Option<String> {
    match (first, second) {
        (Some(a), Some(b)) => Some(format!("{a} {b}")),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn normalize_worktree_path(path: &Path) -> PathBuf {
    if let Ok(canon) = crate::adapters::platform::canonicalize(path) {
        return canon;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(canon_parent) = crate::adapters::platform::canonicalize(parent)
    {
        return canon_parent.join(name);
    }
    path.to_path_buf()
}

fn verify_run_root_retireable(run_root: &Path, expected_branch: &str) -> Result<(), String> {
    match git::current_branch(run_root) {
        Some(current) if current == expected_branch => {}
        Some(other) => {
            return Err(format!(
                "Kept worktree {}: it has {other} checked out instead of its own branch {expected_branch}.",
                run_root.display()
            ));
        }
        None => {
            return Err(format!(
                "Kept worktree {}: its HEAD is detached instead of on its own branch {expected_branch}.",
                run_root.display()
            ));
        }
    }
    match git::operation_in_progress(run_root) {
        Ok(None) => Ok(()),
        Ok(Some(what)) => Err(format!("Kept worktree {}: {what}.", run_root.display())),
        Err(e) => Err(format!(
            "Kept worktree {}: could not read its state: {e}.",
            run_root.display()
        )),
    }
}

/// Safely retires `<run_dir>/worktrees/run-root` on terminal run end (`completed` or `stopped`)
/// while retaining `refs/heads/<expected_branch>` intact for the post-completion PR hook and owner.
///
/// Mirrors `SwarmBroker::prune_run_worktrees`: never force-deletes dirty state. Uncommitted edits
/// and untracked non-ignored files are first saved as a commit on `expected_branch` (unless an
/// operation like merge/rebase is in progress, HEAD is detached/on another branch, or saving fails,
/// in which case `run-root` is kept untouched and a notice is returned).
fn cleanup_run_root_worktree(
    repo_path: &Path,
    run_dir: &Path,
    expected_branch: &str,
) -> Option<String> {
    let run_root = run_root_worktree_dir(run_dir);
    if !git::is_git_repo(repo_path) {
        return None;
    }
    if !run_root.exists() {
        let target = normalize_worktree_path(&run_root);
        let registered = git::list_worktrees(repo_path).is_ok_and(|wts| {
            wts.iter()
                .any(|wt| normalize_worktree_path(&wt.path) == target)
        });
        if registered {
            let _ = git::remove_clean_worktree(repo_path, &run_root);
        }
        return None;
    }
    if let Err(notice) = verify_run_root_retireable(&run_root, expected_branch) {
        tracing::warn!(run_dir = %run_dir.display(), "{notice}");
        return Some(notice);
    }
    let links = worktree_cache::warmer_links(repo_path, &run_root);
    let saved = match git::is_worktree_pristine(&run_root, &links) {
        Ok(true) => false,
        Ok(false) => {
            if let Err(e) = git::save_uncommitted_work(&run_root, RUN_ROOT_SAVE_MESSAGE, &links) {
                let notice = format!(
                    "Kept worktree {}: could not save its uncommitted changes: {e}.",
                    run_root.display()
                );
                tracing::warn!(run_dir = %run_dir.display(), "{notice}");
                return Some(notice);
            }
            true
        }
        Err(e) => {
            let notice = format!(
                "Kept worktree {}: could not read its status: {e}.",
                run_root.display()
            );
            tracing::warn!(run_dir = %run_dir.display(), "{notice}");
            return Some(notice);
        }
    };
    let mut unlinked = Vec::new();
    for link in links {
        let path = run_root.join(link);
        if let Ok(target) = std::fs::read_link(&path)
            && std::fs::remove_file(&path).is_ok()
        {
            unlinked.push((path, target));
        }
    }
    let staged = crate::adapters::broker::stage_heavy_cache_dirs(repo_path, &run_root);
    match git::remove_clean_worktree(repo_path, &run_root) {
        Ok(()) => {
            staged.detach_async_unlink();
            let notice = if saved {
                let msg = format!(
                    "Saved uncommitted changes in run-root as a commit on: {expected_branch}."
                );
                tracing::warn!(run_dir = %run_dir.display(), "{msg}");
                msg
            } else {
                format!("Isolated run work retained on branch `{expected_branch}`.")
            };
            Some(notice)
        }
        Err(e) => {
            staged.restore();
            #[cfg(unix)]
            for (path, target) in unlinked {
                let _ = std::os::unix::fs::symlink(target, path);
            }
            let notice = if saved {
                format!(
                    "Saved uncommitted changes in run-root as a commit on: {expected_branch}. Could not remove worktree {}: {e}.",
                    run_root.display()
                )
            } else {
                format!("Could not remove worktree {}: {e}.", run_root.display())
            };
            tracing::warn!(run_dir = %run_dir.display(), "{notice}");
            Some(notice)
        }
    }
}

fn spawn_tool_label(provider: Option<&str>, driver: Option<&str>, program_path: &str) -> String {
    use crate::core::providers::ProviderId;

    if let Some(id) = crate::adapters::providers::resolve_provider_id(provider, driver) {
        return match id {
            ProviderId::Claude => "Claude Code",
            ProviderId::Codex => "Codex",
            ProviderId::Antigravity => "Antigravity",
            ProviderId::Omp => "omp",
            ProviderId::Pi => "Pi",
            ProviderId::Opencode => "OpenCode",
        }
        .to_owned();
    }
    if let Some(name) = std::path::Path::new(program_path)
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return name.to_owned();
    }
    provider
        .or(driver)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("this tool")
        .to_owned()
}

/// Raises the single Needs You item for a spawn-paused run and returns its plain wording for the
/// Advisor chat. `finished.summary` keeps the machine-readable `[spawn-blocked]` text that the
/// banner and board subtitle parse.
fn paused_chat_message<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    run_id: &str,
    snap: &SpawnFailureSnapshot,
) -> Option<String> {
    match hub.ensure_spawn_blocked_escalation(repo_id, run_id, snap) {
        Ok(esc) => esc
            .user_title
            .zip(esc.user_summary)
            .map(|(t, s)| format!("{t}\n\n{s}")),
        Err(err) => {
            tracing::error!(
                repo_id,
                run_id,
                %err,
                "failed to ensure single Needs You escalation for spawn-paused run"
            );
            None
        }
    }
}

async fn finalize_swarm_run<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: String,
    run_id: String,
    run_title: String,
    mut finished: RunRecord,
    summary: crate::adapters::supervisor::RunSummary,
    cleanup_notice: Option<String>,
) {
    let status = if summary.completed {
        "completed"
    } else if summary.spawn_paused.is_some() {
        "paused"
    } else {
        "stopped"
    };
    let paused_chat = summary
        .spawn_paused
        .as_ref()
        .and_then(|snap| paused_chat_message(hub, &repo_id, &run_id, snap));
    let mut summary_text = if let Some(ref snap) = summary.spawn_paused {
        format_spawn_blocked_summary(snap)
    } else {
        summary.final_post.as_ref().map_or_else(
            || format!("Swarm {status} ({} board posts).", summary.total_posts),
            |p| p.text.clone(),
        )
    };
    if let Some(notice) = cleanup_notice {
        summary_text = format!("{summary_text}\n\n{notice}");
    }
    status.clone_into(&mut finished.status);
    finished.finished_at_utc = Some(Utc::now().to_rfc3339());
    finished.summary.clone_from(&summary_text);
    let mut linked_pr_url = None;
    if summary.spawn_paused.is_none()
        && let Err(err) = hub.dismiss_run_design_checks(&repo_id, &run_id)
    {
        tracing::error!(repo_id, run_id, %err, "failed to close the run's design-check cards");
    }
    if let Ok((_, store)) = hub.open_store(&repo_id) {
        let _ = store.upsert_run_record(&finished);
        linked_pr_url = store
            .find_issue_link_by_run(&run_id)
            .ok()
            .flatten()
            .and_then(|l| l.pr_url)
            .filter(|u| !u.trim().is_empty());
        if let Ok(msg) = store.append_message(
            "system",
            &paused_chat.unwrap_or_else(|| {
                format!(
                    "Swarm `{run_id}` ({status}):\n\n{}",
                    truncate_chars(&summary_text, 1200)
                )
            }),
            Some("run_summary"),
            Some(&run_id),
        ) {
            hub.emit(HubEvent::AdvisorMessage {
                repo_id: repo_id.clone(),
                message: msg,
            });
        }
    }
    hub.emit(HubEvent::SwarmStatusChanged {
        repo_id: repo_id.clone(),
        run_id: run_id.clone(),
        status: status.to_owned(),
    });
    hub.emit(HubEvent::ReposUpdated);
    if summary.spawn_paused.is_some() {
        return;
    }
    let linear_event = if summary.completed {
        let pr_outcome = github_pr::run_post_completion_pr_hook(
            hub,
            &repo_id,
            &run_id,
            &run_title,
            &summary_text,
        )
        .await;
        SwarmLifecycleEvent::Completed {
            pr_url: pr_outcome.pr_url.or(linked_pr_url),
        }
    } else {
        SwarmLifecycleEvent::Stopped
    };
    hub.sync_linear_lifecycle_for_run(
        &repo_id,
        &run_id,
        &run_title,
        &[],
        linear_event,
        &truncate_chars(&summary_text, 800),
    )
    .await;
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "unit tests"
)]
mod tests {
    use std::fs;
    use std::process::Command;
    use std::sync::Arc;
    use std::time::Duration;

    use tempfile::TempDir;

    use crate::adapters::broker::AddWorkerParams;
    use crate::adapters::config::{ModelsConfig, save_global_models_config};
    use crate::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
    use crate::adapters::hub::{AdvisorStore, SwarmHub};
    use crate::core::escalation::is_worktree_fallback_escalation;
    use crate::core::types::{MemberName, ProofTier, RoleId, WorkspaceMode};

    #[derive(Debug, Default)]
    struct NoopExec;

    impl TurnExecutor for NoopExec {
        fn execute_turn(&self, _: TurnRequest) -> BoxTurnFuture<'_> {
            Box::pin(async move {
                Ok(TurnOutcome {
                    session_id: None,
                    final_text: "ok".to_owned(),
                    quota_exhausted: false,
                })
            })
        }
    }

    #[tokio::test]
    async fn healthy_worktree_inherit_refusal_raises_no_false_worktree_fallback_card() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("hub");
        save_global_models_config(&home, &ModelsConfig::default()).unwrap();
        let repo_dir = tmp.path().join("repo");
        fs::create_dir_all(&repo_dir).unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.email", "t@t"][..],
            &["config", "user.name", "T"][..],
        ] {
            assert!(
                Command::new("git")
                    .args(args)
                    .current_dir(&repo_dir)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        fs::write(repo_dir.join("README.md"), "# healthy\n").unwrap();
        assert!(
            Command::new("git")
                .args(["add", "."])
                .current_dir(&repo_dir)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .args(["commit", "-q", "-m", "init"])
                .current_dir(&repo_dir)
                .status()
                .unwrap()
                .success()
        );

        let hub = Arc::new(SwarmHub::open(home, Arc::new(NoopExec)).unwrap());
        let reg = hub.register_repo(&repo_dir).unwrap();
        let brief = hub
            .create_brief_proposal(
                &reg.id,
                "Healthy worktrees test",
                "Verify inherit refusal without worktree failure raises no false card.",
                &[],
                ProofTier::Standard,
            )
            .unwrap();
        let run = hub
            .launch_brief(&reg.id, &brief.id, None, None, None)
            .unwrap();
        let broker = hub.active_swarm(&reg.id).unwrap().broker;
        let coord = MemberName::coordinator();

        // Coordinator forgets workspace: "share" on a healthy repo -> refused with share guidance,
        // NOT a bogus "worktrees failed" card.
        let err = broker
            .add_worker(
                &coord,
                AddWorkerParams {
                    name: "builder-1".into(),
                    role: RoleId::Builder,
                    brief: "build".into(),
                    model: None,
                    workspace: WorkspaceMode::Inherit,
                    channels: vec!["main".into()],
                    fork: None,
                    owned_paths: Vec::new(),
                },
            )
            .expect_err("Builder Inherit must be refused without consent")
            .to_string();
        assert!(
            err.contains("workspace: \"share\""),
            "healthy refusal must tell coordinator to pass workspace:\"share\", got: {err}"
        );
        assert!(
            !err.to_ascii_lowercase().contains("decision card"),
            "healthy refusal must not claim a decision card was raised: {err}"
        );

        tokio::time::sleep(Duration::from_millis(200)).await;
        let store = AdvisorStore::open(&repo_dir).unwrap();
        let false_cards: Vec<_> = store
            .list_escalations()
            .unwrap()
            .into_iter()
            .filter(|e| e.run_id == run.run_id && is_worktree_fallback_escalation(e))
            .collect();
        assert!(
            false_cards.is_empty(),
            "healthy worktrees must raise zero [worktree-fallback] cards, found: {false_cards:?}"
        );

        // Retrying with Share succeeds cleanly.
        broker
            .add_worker(
                &coord,
                AddWorkerParams {
                    name: "builder-1".into(),
                    role: RoleId::Builder,
                    brief: "build".into(),
                    model: None,
                    workspace: WorkspaceMode::Share,
                    channels: vec!["main".into()],
                    fork: None,
                    owned_paths: Vec::new(),
                },
            )
            .expect("Builder Share succeeds on healthy repo");

        let _ = hub.stop_active_swarm(&reg.id);
    }

    #[tokio::test]
    async fn launch_brief_group_wires_awaiting_user_check_without_arc_cycle() {
        use crate::core::escalation::EscalationCategory;
        use crate::core::types::{MemberState, Seq};

        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("hub");
        save_global_models_config(&home, &ModelsConfig::default()).unwrap();
        let repo_dir = tmp.path().join("repo-batch-gh42");
        fs::create_dir_all(&repo_dir).unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.email", "t@t"][..],
            &["config", "user.name", "T"][..],
        ] {
            assert!(
                Command::new("git")
                    .args(args)
                    .current_dir(&repo_dir)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        fs::write(repo_dir.join("README.md"), "# batch gh42\n").unwrap();
        for args in [&["add", "."][..], &["commit", "-q", "-m", "init"][..]] {
            assert!(
                Command::new("git")
                    .args(args)
                    .current_dir(&repo_dir)
                    .status()
                    .unwrap()
                    .success()
            );
        }

        let hub = Arc::new(SwarmHub::open(home, Arc::new(NoopExec)).unwrap());
        let reg = hub.register_repo(&repo_dir).unwrap();
        let b1 = hub
            .create_brief_proposal(&reg.id, "T1", "Ticket 1", &[], ProofTier::Standard)
            .unwrap();
        let b2 = hub
            .create_brief_proposal(&reg.id, "T2", "Ticket 2", &[], ProofTier::Standard)
            .unwrap();
        let rec = hub
            .launch_brief_group(&reg.id, &[b1.id, b2.id], None, None)
            .unwrap();
        let broker = hub.active_swarm(&reg.id).unwrap().broker;

        // Wait briefly for the NoopExec coordinator turn to park.
        for _ in 0..100 {
            if broker
                .list_members()
                .unwrap()
                .iter()
                .any(|m| m.name.is_coordinator() && m.state == MemberState::Waiting)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let store = AdvisorStore::open(&repo_dir).unwrap();
        let esc = store
            .create_escalation(
                &rec.run_id,
                "main",
                EscalationCategory::ProductAmbiguity,
                "Batch owner question",
                None,
            )
            .unwrap();
        store
            .escalate_to_user(&esc.id, "Batch decision", "Choose A or B", &[])
            .unwrap();

        broker
            .post_message(
                &MemberName::coordinator(),
                Some("main"),
                "[fyi] Waiting for owner decision on batch.",
            )
            .unwrap();

        let watchdog = broker.spawn_stall_watchdog(Duration::from_millis(20));
        tokio::time::sleep(Duration::from_millis(200)).await;
        watchdog.abort();

        let stalls: Vec<_> = broker
            .read_board(&MemberName::coordinator(), Seq::ZERO, Some("*"), 200)
            .unwrap()
            .into_iter()
            .filter(|p| p.signals.is_stall())
            .collect();
        assert!(
            stalls.is_empty(),
            "launch_brief_group must suppress stall nudges while AwaitingUser is open: {stalls:?}"
        );

        // Shutting down and dropping Hub must leave no Arc<SwarmHub> cycle via broker's hook.
        hub.shutdown_all_swarms();
        let weak_hub = Arc::downgrade(&hub);
        drop(hub);
        for _ in 0..100 {
            if weak_hub.strong_count() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            weak_hub.strong_count(),
            0,
            "broker awaiting_user hook must not hold an Arc<SwarmHub> cycle"
        );
        // Broker is still alive after hub dropped, and its hook still reads the store cleanly.
        assert!(broker.run_dir().is_dir());
    }

    #[tokio::test]
    async fn cleanup_run_root_saves_dirty_work_and_keeps_unsaveable_worktree() {
        use crate::adapters::git;
        use crate::core::github::build_swarm_pr_branch;
        use crate::core::integrations::{GitHubRepoBinding, RepoIntegrationsConfig};

        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("hub");
        save_global_models_config(&home, &ModelsConfig::default()).unwrap();
        let repo_dir = tmp.path().join("repo-dirty-root");
        fs::create_dir_all(&repo_dir).unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.email", "t@t"][..],
            &["config", "user.name", "T"][..],
        ] {
            assert!(
                Command::new("git")
                    .args(args)
                    .current_dir(&repo_dir)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        fs::write(repo_dir.join("README.md"), "# original\n").unwrap();
        for args in [&["add", "."][..], &["commit", "-q", "-m", "init"][..]] {
            assert!(
                Command::new("git")
                    .args(args)
                    .current_dir(&repo_dir)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let initial_sha = git::head_sha(&repo_dir).unwrap();

        let hub = Arc::new(SwarmHub::open(home, Arc::new(NoopExec)).unwrap());
        let reg = hub.register_repo(&repo_dir).unwrap();
        let store = AdvisorStore::open(&repo_dir).unwrap();
        store
            .save_repo_integrations(&RepoIntegrationsConfig {
                github: Some(GitHubRepoBinding {
                    owner: "acme".into(),
                    repo: "demo".into(),
                    pr_per_swarm: true,
                    draft_pr_default: true,
                    base_branch: Some("main".into()),
                    auto_detected: false,
                    ..Default::default()
                }),
                linear: None,
            })
            .unwrap();

        // 1. Dirty run-root (modified tracked + untracked file) -> saved onto swarm/ branch before removal.
        let b1 = hub
            .create_brief_proposal(
                &reg.id,
                "Dirty Run Root",
                "Ensure dirty work is saved before retiring run-root.",
                &[],
                ProofTier::Fast,
            )
            .unwrap();
        let rec1 = hub.launch_brief(&reg.id, &b1.id, None, None, None).unwrap();
        let run_root1 = super::run_root_worktree_dir(std::path::Path::new(&rec1.run_dir));
        let branch1 = build_swarm_pr_branch(&rec1.run_id, &rec1.title);
        assert!(run_root1.is_dir());
        fs::write(run_root1.join("README.md"), "# edited in run-root\n").unwrap();
        fs::write(run_root1.join("unsaved.txt"), "precious uncommitted work\n").unwrap();

        hub.stop_active_swarm(&reg.id).unwrap();
        let stopped1 = loop {
            if let Some(r) = store
                .list_run_records()
                .unwrap()
                .into_iter()
                .find(|r| r.run_id == rec1.run_id && r.status == "stopped")
            {
                break r;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        };

        assert!(!run_root1.exists(), "dirty run-root removed after saving");
        assert_eq!(git::list_worktrees(&repo_dir).unwrap().len(), 1);
        assert!(git::branch_exists(&repo_dir, &branch1));
        assert_eq!(
            git::read_file_at_rev(&repo_dir, &format!("refs/heads/{branch1}"), "README.md")
                .as_deref(),
            Some("# edited in run-root\n")
        );
        assert_eq!(
            git::read_file_at_rev(&repo_dir, &format!("refs/heads/{branch1}"), "unsaved.txt")
                .as_deref(),
            Some("precious uncommitted work\n")
        );
        assert!(
            stopped1
                .summary
                .contains("Saved uncommitted changes in run-root as a commit on:"),
            "summary must report saved run-root work: {}",
            stopped1.summary
        );
        assert_eq!(git::head_sha(&repo_dir).unwrap(), initial_sha);
        assert_eq!(
            fs::read_to_string(repo_dir.join("README.md")).unwrap(),
            "# original\n"
        );

        // 2. Unsaveable run-root (detached HEAD + uncommitted file) -> kept untouched with notice.
        let b2 = hub
            .create_brief_proposal(
                &reg.id,
                "Detached Run Root",
                "Ensure detached dirty run-root is never force-deleted.",
                &[],
                ProofTier::Fast,
            )
            .unwrap();
        let rec2 = hub.launch_brief(&reg.id, &b2.id, None, None, None).unwrap();
        let run_root2 = super::run_root_worktree_dir(std::path::Path::new(&rec2.run_dir));
        assert!(run_root2.is_dir());
        assert!(
            Command::new("git")
                .args(["checkout", "-q", "--detach", "HEAD"])
                .current_dir(&run_root2)
                .status()
                .unwrap()
                .success()
        );
        fs::write(run_root2.join("detached_work.txt"), "do not destroy\n").unwrap();

        hub.stop_active_swarm(&reg.id).unwrap();
        let stopped2 = loop {
            if let Some(r) = store
                .list_run_records()
                .unwrap()
                .into_iter()
                .find(|r| r.run_id == rec2.run_id && r.status == "stopped")
            {
                break r;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        };

        assert!(
            run_root2.is_dir(),
            "detached run-root must be kept, not force-removed"
        );
        assert_eq!(
            fs::read_to_string(run_root2.join("detached_work.txt")).unwrap(),
            "do not destroy\n"
        );
        assert!(
            stopped2.summary.contains("Kept worktree")
                && stopped2.summary.contains("HEAD is detached"),
            "summary must report kept run-root: {}",
            stopped2.summary
        );
        assert_eq!(git::head_sha(&repo_dir).unwrap(), initial_sha);
    }
}
