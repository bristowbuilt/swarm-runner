//! Built-in Hub PR babysitting lifecycle controller (GH #58).
//!
//! Coordinates single-watcher exclusivity (`SwarmHub::pr_babysit_registry` + `AdvisorStore`),
//! post-completion PR hook registration, startup crash recovery, bounded isolated-worktree
//! autonomous fix rounds and rebases, secret-redacted outbound PR comments, escalation Decision
//! Cards, and live pre-merge gate verification for manual/automatic merges.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use tokio::time::{sleep, timeout};
use uuid::Uuid;

use crate::adapters::config::load_or_detect_project_config;
use crate::adapters::drivers::{TurnExecutor, TurnRequest};
use crate::adapters::git;
use crate::adapters::github::GitHubClient;
use crate::adapters::hub::{AdvisorStore, HubError, HubEvent, SwarmHub};
use crate::adapters::integrations::{detect_github_origin, resolve_github_token_for_repo};
use crate::adapters::jigs::{CheckStatus, OwnershipFence, run_check_suite_with_fence};
use crate::adapters::packs_loader::PacksLoader;
use crate::adapters::platform::background_tokio_command;
use crate::adapters::providers::resolve_effective_models_config;
use crate::adapters::secrets::redact_with_vault_secrets;
use crate::core::error::CoreError;
use crate::core::escalation::{EscalationCategory, EscalationOption, SwarmEscalation};
use crate::core::github::MergePrInput;
use crate::core::github_scope::repo_github_token_secret_key;
use crate::core::integrations::{GitHubRepoBinding, effective_babysit_auto_merge};
use crate::core::pr_babysit::{
    ActionableBlocker, BabysitAction, CheckBucket, MergeBlockReason, MergeGateDecision,
    MergeGateInput, MergeStateStatus, PrBabysitState, PrBabysitStatus, PrCommentSignal,
    PrPollObservation, PrWatcherKey, apply_poll_observation, build_check_gate_snapshot,
    classify_check_bucket, evaluate_check_gate_status, evaluate_merge_gate,
    evaluate_review_gate_summary, record_fix_round_dispatched, sanitize_outbound_pr_text,
    validate_babysit_worktree_target,
};
use crate::core::types::{MemberName, RoleId};

use super::github_pr::{effective_base_branch, push_branch_to_origin};

const BABYSIT_POLL_INTERVAL: Duration = Duration::from_secs(20);
const MAX_CONSECUTIVE_POLL_FAILURES: u32 = 10;
const GIT_OP_TIMEOUT: Duration = Duration::from_secs(60);

/// Outcome of attempting an isolated-worktree rebase of a babysat swarm branch onto its base branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BabysitRebaseOutcome {
    RebasedAndPushed { new_head_sha: String },
    ConflictEscalated { escalation_id: String },
}

/// Outcome of invoking the live-verified "Merge Now" action for a babysat PR.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergePrNowOutcome {
    Merged { sha: Option<String>, method: String },
    Refused { reasons: Vec<MergeBlockReason> },
}

struct BabysitWorktreeGuard {
    repo_root: PathBuf,
    worktree_dir: PathBuf,
    parent_dir: PathBuf,
}

impl Drop for BabysitWorktreeGuard {
    fn drop(&mut self) {
        let _ = git::remove_worktree(&self.repo_root, &self.worktree_dir);
        let _ = fs::remove_dir_all(&self.parent_dir);
    }
}

/// Registers, persists, and starts a single Hub-managed PR babysitter for `(owner, repo, pr_number)`.
///
/// Called by `run_post_completion_pr_hook` when `binding.babysit_pr.is_enabled()`.
/// Idempotent: if an active watcher lease already exists for the PR, returns `Ok(false)` without
/// creating a duplicate DB row or spawning a second watcher.
#[allow(
    clippy::unused_async,
    reason = "async lifecycle API required by locked GH #58 contract and tokio runtime spawning"
)]
pub async fn start_pr_babysitter<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    run_id: &str,
    branch: &str,
    pr_number: u64,
    head_sha: &str,
) -> Result<bool, HubError> {
    let (binding, key) = load_binding_and_key(hub, repo_id, pr_number)?;
    let owner_token = format!("babysit-{}", Uuid::new_v4().simple());

    {
        let mut reg = hub
            .pr_babysit_registry()
            .lock()
            .map_err(|err| HubError::InvalidPath(format!("PR babysit registry poisoned: {err}")))?;
        if reg.is_active(&key) {
            return Ok(false);
        }
        reg.try_acquire(key.clone(), &owner_token)?;
    }

    let upsert_res: Result<(), HubError> = (|| {
        let (_, store) = hub.open_store(repo_id)?;
        let now = Utc::now().to_rfc3339();
        let existing = store.get_pr_babysit_state(&key)?;
        let state = match existing {
            Some(mut prev) => {
                run_id.clone_into(&mut prev.run_id);
                branch.clone_into(&mut prev.branch);
                prev.mode = binding.babysit_pr;
                prev.auto_merge_enabled = effective_babysit_auto_merge(&binding);
                if !head_sha.trim().is_empty() {
                    head_sha.trim().clone_into(&mut prev.head_sha);
                }
                prev.max_fix_rounds = binding.babysit_max_fix_rounds;
                prev.status = PrBabysitStatus::Watching;
                prev.updated_at_utc = now;
                prev
            }
            None => PrBabysitState {
                key: key.clone(),
                run_id: run_id.to_owned(),
                branch: branch.to_owned(),
                mode: binding.babysit_pr,
                auto_merge_enabled: effective_babysit_auto_merge(&binding),
                head_sha: head_sha.trim().to_owned(),
                base_oid: String::new(),
                last_snapshot: None,
                reported_keys: BTreeSet::new(),
                bot_summaries: BTreeMap::new(),
                merge_state: MergeStateStatus::Unknown,
                fix_rounds_used: 0,
                max_fix_rounds: binding.babysit_max_fix_rounds,
                status: PrBabysitStatus::Watching,
                last_poll_epoch_secs: None,
                updated_at_utc: now,
            },
        };
        store.upsert_pr_babysit_state(&state)
    })();
    if let Err(err) = upsert_res {
        hub.release_pr_babysit_lease(&key);
        return Err(err);
    }

    spawn_babysitter_loop(hub, repo_id.to_owned(), key, owner_token);
    hub.emit(HubEvent::ReposUpdated);
    Ok(true)
}

/// Re-arms only resumable (`Watching` or `Fixing`) persisted PR babysitters across all registered
/// repositories on Hub startup; ignores terminal (`Ready`, `Blocked`, `Merged`, `Stopped`) rows.
/// Returns the canonical keys of all re-armed watchers.
#[allow(
    clippy::unused_async,
    reason = "async lifecycle API required by locked GH #58 contract and tokio runtime spawning"
)]
pub async fn resume_active_pr_babysitters<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
) -> Result<Vec<PrWatcherKey>, HubError> {
    let mut resumed = Vec::new();
    for repo in hub.registered_repos() {
        let active = {
            let Ok(store) = AdvisorStore::open(Path::new(&repo.path)) else {
                continue;
            };
            store.list_active_pr_babysit_states()?
        };
        for state in active {
            if !state.status.is_resumable() {
                continue;
            }
            let owner_token = format!("babysit-resume-{}", Uuid::new_v4().simple());
            let acquired = {
                let mut reg = hub.pr_babysit_registry().lock().map_err(|err| {
                    HubError::InvalidPath(format!("PR babysit registry poisoned: {err}"))
                })?;
                if reg.is_active(&state.key) {
                    false
                } else {
                    reg.try_acquire(state.key.clone(), &owner_token).is_ok()
                }
            };
            if acquired {
                spawn_babysitter_loop(hub, repo.id.clone(), state.key.clone(), owner_token);
                resumed.push(state.key);
            }
        }
    }
    Ok(resumed)
}

fn spawn_babysitter_loop<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: String,
    key: PrWatcherKey,
    owner_token: String,
) {
    let hub_clone = Arc::clone(hub);
    let key_clone = key.clone();
    let handle = tokio::spawn(async move {
        let mut consecutive_failures = 0u32;
        loop {
            sleep(BABYSIT_POLL_INTERVAL).await;
            let still_owner = hub_clone
                .pr_babysit_registry()
                .lock()
                .is_ok_and(|r| r.active_owner(&key_clone) == Some(owner_token.as_str()));
            if !still_owner {
                break;
            }
            match poll_pr_babysitter_once(&hub_clone, &repo_id, &key_clone).await {
                Ok(state) => {
                    consecutive_failures = 0;
                    if !state.status.is_resumable() {
                        hub_clone.release_pr_babysit_lease(&key_clone);
                        break;
                    }
                }
                Err(err) => {
                    consecutive_failures += 1;
                    tracing::warn!(
                        repo_id = %repo_id,
                        pr = %key_clone.canonical_id(),
                        consecutive_failures,
                        %err,
                        "PR babysitter poll cycle failed"
                    );
                    if consecutive_failures >= MAX_CONSECUTIVE_POLL_FAILURES {
                        hub_clone.release_pr_babysit_lease(&key_clone);
                        break;
                    }
                }
            }
        }
    });
    hub.register_pr_babysit_task(key, handle.abort_handle());
}

/// Executes a single live poll/triage cycle for `(repo_id, key)`.
/// No-ops cleanly without dispatching edits or merges when persisted status is `Stopped`, `Merged`,
/// `Ready`, or `Blocked`. On budget exhaustion or unresolvable blocker, persists an `AwaitingUser`
/// Decision Card in `AdvisorStore` and marks status `Blocked`.
pub async fn poll_pr_babysitter_once<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    key: &PrWatcherKey,
) -> Result<PrBabysitState, HubError> {
    let (binding, state) = load_binding_and_state(hub, repo_id, key)?;
    if !state.status.is_resumable() {
        return Ok(state);
    }

    let (client, _token) = build_github_client(hub, repo_id).await?;
    let obs = fetch_live_poll_observation(&client, &binding, &state).await?;
    let mut outcome = apply_poll_observation(&state, &obs);
    outcome.next_state.updated_at_utc = Utc::now().to_rfc3339();
    persist_state(hub, repo_id, &outcome.next_state)?;

    match outcome.recommended_action {
        BabysitAction::ContinueWatching => Ok(outcome.next_state),
        BabysitAction::MarkReady | BabysitAction::MarkMerged => {
            hub.release_pr_babysit_lease(key);
            hub.emit(HubEvent::ReposUpdated);
            Ok(outcome.next_state)
        }
        BabysitAction::AttemptAutoMerge => {
            let gate = MergeGateInput {
                pr_state: obs.pr_state.clone(),
                is_draft: obs.is_draft,
                merge_state: obs.merge_state,
                check_gate_status: outcome.check_gate_status,
                expected_head_sha: outcome.next_state.head_sha.clone(),
                live_head_sha: obs.head_sha.clone(),
                unresolved_blocking_threads: outcome.unresolved_blocking_threads,
                pending_gating_bots: outcome.pending_gating_bots.clone(),
                pr_files: obs.pr_files.clone(),
                post_green_base_changed_files: obs.base_diff_files.clone(),
                auto_merge_enabled: effective_babysit_auto_merge(&binding),
            };
            if evaluate_merge_gate(&gate) == MergeGateDecision::AllowMerge {
                let merge_inp = MergePrInput {
                    number: key.pr_number(),
                    method: binding.babysit_merge_method,
                    commit_title: None,
                    commit_message: None,
                };
                client
                    .merge_pull(&binding.owner, &binding.repo, &merge_inp)
                    .await
                    .map_err(|e| HubError::InvalidPath(e.to_string()))?;
                outcome.next_state.status = PrBabysitStatus::Merged;
                outcome.next_state.updated_at_utc = Utc::now().to_rfc3339();
                persist_state(hub, repo_id, &outcome.next_state)?;
                hub.release_pr_babysit_lease(key);
                hub.emit(HubEvent::ReposUpdated);
            }
            Ok(outcome.next_state)
        }
        BabysitAction::DispatchFixRound { blocker, .. } => match blocker {
            ActionableBlocker::BaseDriftConflict { .. } => {
                let _ = rebase_pr_babysit_branch(hub, repo_id, key).await?;
                load_state(hub, repo_id, key)
            }
            other => {
                let diag = collect_blocker_diagnostics(&client, &binding, &obs, &other).await;
                dispatch_pr_babysit_fix_round(hub, repo_id, key, &other, &diag).await
            }
        },
        BabysitAction::EscalateToUser { reason, blocker } => {
            let title = format!("PR #{} needs your attention", key.pr_number());
            write_babysit_decision_card_in_hub(hub, repo_id, &outcome.next_state, &title, &reason)?;
            if !matches!(blocker, ActionableBlocker::PrClosed) {
                outcome.next_state.status = PrBabysitStatus::Blocked;
                outcome.next_state.updated_at_utc = Utc::now().to_rfc3339();
                persist_state(hub, repo_id, &outcome.next_state)?;
            }
            hub.release_pr_babysit_lease(key);
            hub.emit(HubEvent::ReposUpdated);
            Ok(outcome.next_state)
        }
    }
}

/// Dispatches one bounded autonomous repair turn in a dedicated isolated git worktree checked out
/// on `state.branch` (leaving the user's primary repository checkout untouched).
///
/// Increments `fix_rounds_used` by exactly `1` per dispatched round. When `fix_rounds_used >=
/// max_fix_rounds`, dispatches zero turns, writes an `AwaitingUser` Decision Card in `AdvisorStore`,
/// and marks status `Blocked`.
pub async fn dispatch_pr_babysit_fix_round<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    key: &PrWatcherKey,
    blocker: &ActionableBlocker,
    diagnostic_context: &str,
) -> Result<PrBabysitState, HubError> {
    let (repo_path, base_branch, mut state) = load_repo_base_and_state(hub, repo_id, key)?;

    let Ok(mut next_state) = record_fix_round_dispatched(&state) else {
        let reason = format!(
            "PR #{} exhausted its autonomous repair budget ({}/{} rounds) for blocker {:?}.",
            key.pr_number(),
            state.fix_rounds_used,
            state.max_fix_rounds,
            blocker
        );
        let title = format!(
            "PR #{} fix budget reached ({}/{})",
            key.pr_number(),
            state.fix_rounds_used,
            state.max_fix_rounds
        );
        write_babysit_decision_card_in_hub(hub, repo_id, &state, &title, &reason)?;
        state.status = PrBabysitStatus::Blocked;
        state.updated_at_utc = Utc::now().to_rfc3339();
        persist_state(hub, repo_id, &state)?;
        hub.release_pr_babysit_lease(key);
        hub.emit(HubEvent::ReposUpdated);
        return Ok(state);
    };

    let (guard, wt_dir, wt_root) = prepare_babysit_worktree(
        hub.hub_home(),
        repo_id,
        &repo_path,
        key,
        &state.branch,
        &base_branch,
    )
    .await?;

    next_state.updated_at_utc = Utc::now().to_rfc3339();
    persist_state(hub, repo_id, &next_state)?;

    let (models, _) = resolve_effective_models_config(Some(&repo_path), hub.hub_home()).await?;
    let model_cfg = models.resolve(RoleId::Mechanic);
    let member =
        MemberName::parse_any("babysit-fixer").unwrap_or_else(|_| MemberName::coordinator());
    let safe_diag = sanitize_outbound_pr_text(
        &redact_with_vault_secrets(hub.hub_home(), diagnostic_context),
        &[],
    );
    let system_prompt = format!(
        "You are an autonomous PR babysitter repair worker operating inside an isolated worktree \
         on branch `{}` (base `{base_branch}`). Verify the finding against real code, apply the \
         smallest targeted fix, and never touch the base branch or leak secrets.",
        next_state.branch
    );
    let user_message = format!(
        "Repair PR #{} ({}/{}) on branch `{}` (fix round {}/{}).\n\nBlocker: {:?}\n\nDiagnostics:\n{}",
        key.pr_number(),
        key.owner(),
        key.repo(),
        next_state.branch,
        next_state.fix_rounds_used,
        next_state.max_fix_rounds,
        blocker,
        safe_diag
    );

    let prev_wt_head = git::head_sha(&wt_dir).unwrap_or_default();
    let req = TurnRequest {
        member,
        role: RoleId::Mechanic,
        driver: model_cfg.driver.clone(),
        model: model_cfg.model.clone(),
        acp_command: model_cfg.command.clone(),
        billing: model_cfg.billing,
        cwd: wt_dir.clone(),
        run_dir: wt_root,
        system_prompt,
        user_message,
        attachments: Vec::new(),
        mcp_url: String::new(),
        mcp_token: String::new(),
        resume_session_id: None,
        fork_session: false,
        read_only: false,
        keep_warm: false,
        reasoning_effort: Some(model_cfg.reasoning_effort.unwrap_or_else(|| {
            crate::core::reasoning::default_reasoning_effort_for_role(RoleId::Mechanic)
        })),
        activity_tx: None,
    };
    hub.executor
        .execute_turn(req)
        .await
        .map_err(|e| HubError::InvalidPath(format!("babysit repair turn failed: {e}")))?;

    verify_and_push_babysit_fix(hub, repo_id, key, &wt_dir, &prev_wt_head, &mut next_state).await?;

    drop(guard);
    next_state.updated_at_utc = Utc::now().to_rfc3339();
    persist_state(hub, repo_id, &next_state)?;
    hub.emit(HubEvent::ReposUpdated);
    Ok(next_state)
}

async fn verify_and_push_babysit_fix<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    key: &PrWatcherKey,
    wt_dir: &Path,
    prev_wt_head: &str,
    next_state: &mut PrBabysitState,
) -> Result<(), HubError> {
    let dirty = git::working_tree_changed_files(wt_dir).unwrap_or_default();
    let cur_wt_head = git::head_sha(wt_dir).unwrap_or_default();
    if dirty.is_empty() && (cur_wt_head.is_empty() || cur_wt_head == prev_wt_head) {
        return Ok(());
    }
    let project_cfg = load_or_detect_project_config(wt_dir)?;
    let packs = PacksLoader::default_from_env_or_cwd();
    let report = run_check_suite_with_fence(
        wt_dir,
        &project_cfg,
        &packs,
        Some(prev_wt_head),
        &[],
        true,
        OwnershipFence::default(),
    );
    if report.status != CheckStatus::Pass {
        return Ok(());
    }
    if !dirty.is_empty() {
        let msg = format!(
            "fix(babysit): PR #{} repair round {}",
            key.pr_number(),
            next_state.fix_rounds_used
        );
        let _ = git::commit_all(wt_dir, &msg);
    }
    if let Ok(new_sha) = git::head_sha(wt_dir)
        && new_sha != prev_wt_head
    {
        let token = resolve_github_token_for_repo(hub.hub_home(), Some(repo_id))
            .await
            .map(|t| t.token)
            .unwrap_or_default();
        if push_branch_to_origin(wt_dir, &next_state.branch, hub.hub_home(), &token, false)
            .await
            .is_ok()
        {
            next_state.head_sha = new_sha;
            next_state.last_snapshot = None;
            next_state.status = PrBabysitStatus::Watching;
        }
    }
    Ok(())
}

/// Rebases `state.branch` onto `origin/<base>` inside a dedicated isolated worktree (leaving the
/// user's primary checkout untouched).
///
/// - Clean rebase: pushes the rebased branch to `origin`, updates persisted `head_sha` to the new
///   commit SHA, and returns `BabysitRebaseOutcome::RebasedAndPushed`.
/// - Merge conflict: aborts rebase cleanly, leaves remote branch untouched (never force-pushes),
///   writes an `AwaitingUser` Decision Card in `AdvisorStore`, sets status `Blocked`, and returns
///   `BabysitRebaseOutcome::ConflictEscalated`.
pub async fn rebase_pr_babysit_branch<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    key: &PrWatcherKey,
) -> Result<BabysitRebaseOutcome, HubError> {
    let (repo_path, base_branch, mut state) = load_repo_base_and_state(hub, repo_id, key)?;
    let (guard, wt_dir, _wt_root) = prepare_babysit_worktree(
        hub.hub_home(),
        repo_id,
        &repo_path,
        key,
        &state.branch,
        &base_branch,
    )
    .await?;

    run_git_checked(&wt_dir, &["fetch", "origin", &base_branch]).await?;
    let onto = format!("origin/{base_branch}");
    let rebase_out = run_git_raw(&wt_dir, &["rebase", &onto]).await?;

    if rebase_out.status.success() {
        let new_head_sha = git::head_sha(&wt_dir)
            .map_err(|e| HubError::InvalidPath(format!("failed to read rebased HEAD: {e}")))?;
        let refspec = format!("refs/heads/{0}:refs/heads/{0}", state.branch);
        run_git_checked(&wt_dir, &["push", "--force-with-lease", "origin", &refspec]).await?;
        drop(guard);

        state.head_sha.clone_from(&new_head_sha);
        state.last_snapshot = None;
        state.status = PrBabysitStatus::Watching;
        state.updated_at_utc = Utc::now().to_rfc3339();
        persist_state(hub, repo_id, &state)?;
        hub.emit(HubEvent::ReposUpdated);
        return Ok(BabysitRebaseOutcome::RebasedAndPushed { new_head_sha });
    }

    let _ = run_git_raw(&wt_dir, &["rebase", "--abort"]).await;
    drop(guard);

    let conflict_detail = format!(
        "Automatic rebase of `{}` onto `origin/{base_branch}` encountered merge conflicts and was \
         cleanly aborted without pushing. Resolve the conflicts manually or resume after rebasing.",
        state.branch
    );
    let title = format!(
        "PR #{} rebase conflict needs manual resolution",
        key.pr_number()
    );
    let esc = write_babysit_decision_card_in_hub(hub, repo_id, &state, &title, &conflict_detail)?;
    state.status = PrBabysitStatus::Blocked;
    state.updated_at_utc = Utc::now().to_rfc3339();
    persist_state(hub, repo_id, &state)?;
    hub.release_pr_babysit_lease(key);
    hub.emit(HubEvent::ReposUpdated);
    Ok(BabysitRebaseOutcome::ConflictEscalated {
        escalation_id: esc.id,
    })
}

/// Posts an outbound PR comment/rebuttal for a babysat PR after scrubbing both vault secrets
/// (`redact_with_vault_secrets`) and embedded token patterns (`sanitize_outbound_pr_text`).
/// Returns the exact sanitized body sent to GitHub.
pub async fn post_babysit_pr_comment<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    pr_number: u64,
    raw_body: &str,
) -> Result<String, HubError> {
    let (binding, _) = load_binding_and_key(hub, repo_id, pr_number)?;
    let (client, token) = build_github_client(hub, repo_id).await?;
    let vault_scrubbed = redact_with_vault_secrets(hub.hub_home(), raw_body);
    let safe_body = sanitize_outbound_pr_text(&vault_scrubbed, &[token.as_str()]);
    client
        .create_issue_comment(&binding.owner, &binding.repo, pr_number, &safe_body)
        .await
        .map_err(|e| HubError::InvalidPath(e.to_string()))?;
    Ok(safe_body)
}

/// Stops babysitting a PR: persists `PrBabysitStatus::Stopped` and releases its in-process lease.
#[allow(
    clippy::unused_async,
    reason = "async lifecycle API required by locked GH #58 contract"
)]
pub async fn stop_pr_babysitter<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    pr_number: u64,
) -> Result<PrBabysitState, HubError> {
    let (_, key) = load_binding_and_key(hub, repo_id, pr_number)?;
    let mut state = load_state(hub, repo_id, &key)?;
    state.status = PrBabysitStatus::Stopped;
    state.updated_at_utc = Utc::now().to_rfc3339();
    persist_state(hub, repo_id, &state)?;
    hub.release_pr_babysit_lease(&key);
    hub.emit(HubEvent::ReposUpdated);
    Ok(state)
}

/// Resumes or retries a stopped/blocked PR babysitter: transitions status to `Watching` and
/// acquires the watcher lease idempotently (calling twice still leaves a single lease).
#[allow(
    clippy::unused_async,
    reason = "async lifecycle API required by locked GH #58 contract and tokio runtime spawning"
)]
pub async fn resume_pr_babysitter<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    pr_number: u64,
) -> Result<PrBabysitState, HubError> {
    let (_, key) = load_binding_and_key(hub, repo_id, pr_number)?;
    let mut state = load_state(hub, repo_id, &key)?;
    state.status = PrBabysitStatus::Watching;
    state.updated_at_utc = Utc::now().to_rfc3339();
    persist_state(hub, repo_id, &state)?;

    let owner_token = format!("babysit-resume-{}", Uuid::new_v4().simple());
    let acquired = {
        let mut reg = hub
            .pr_babysit_registry()
            .lock()
            .map_err(|err| HubError::InvalidPath(format!("PR babysit registry poisoned: {err}")))?;
        if reg.is_active(&key) {
            false
        } else {
            reg.try_acquire(key.clone(), &owner_token)?;
            true
        }
    };
    if acquired {
        spawn_babysitter_loop(hub, repo_id.to_owned(), key, owner_token);
    }
    hub.emit(HubEvent::ReposUpdated);
    Ok(state)
}

/// Executes the explicit manual "Merge Now" control after freshly fetching live PR, checks,
/// reviews/threads, and base-diff state from GitHub and running `evaluate_merge_gate`.
///
/// Explicit product choice for `babysit_auto_merge == false`:
/// Manual "Merge Now" is an explicit owner-initiated merge, so it IS permitted even when
/// unattended `babysit_auto_merge` is `false`, while still enforcing every safety precondition of
/// `evaluate_merge_gate` (`open`, `!draft`, `!BEHIND`, `!DIRTY`, `Green` checks, 0 blocking
/// threads, 0 pending gating bots, 0 post-green base-file overlap) and merging with
/// `binding.babysit_merge_method`.
///
/// Note: Reads the persisted `last_snapshot` as the previous snapshot for the two-poll debounce
/// WITHOUT overwriting it; only the watcher poll advances `last_snapshot`.
pub async fn merge_pr_babysitter_now<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    pr_number: u64,
) -> Result<MergePrNowOutcome, HubError> {
    let (binding, key) = load_binding_and_key(hub, repo_id, pr_number)?;
    let mut state = load_state(hub, repo_id, &key)?;
    let (client, _token) = build_github_client(hub, repo_id).await?;

    let obs = fetch_live_poll_observation(&client, &binding, &state).await?;
    let live_snapshot = build_check_gate_snapshot(&obs.head_sha, &obs.checks, &obs.required_checks);
    let check_gate_status =
        evaluate_check_gate_status(&live_snapshot, state.last_snapshot.as_ref());
    let review_summary = evaluate_review_gate_summary(
        &obs.head_sha,
        &obs.pr_author,
        obs.viewer.as_deref(),
        &obs.checks,
        &obs.comments,
        &obs.reviews,
        &obs.review_threads,
    );

    let gate_input = MergeGateInput {
        pr_state: obs.pr_state,
        is_draft: obs.is_draft,
        merge_state: obs.merge_state,
        check_gate_status,
        expected_head_sha: state.head_sha.clone(),
        live_head_sha: obs.head_sha,
        unresolved_blocking_threads: review_summary.unresolved_blocking_threads,
        pending_gating_bots: review_summary.pending_gating_bots,
        pr_files: obs.pr_files,
        post_green_base_changed_files: obs.base_diff_files,
        auto_merge_enabled: true,
    };

    match evaluate_merge_gate(&gate_input) {
        MergeGateDecision::Refuse { reasons } => Ok(MergePrNowOutcome::Refused { reasons }),
        MergeGateDecision::AllowMerge => {
            let merge_inp = MergePrInput {
                number: pr_number,
                method: binding.babysit_merge_method,
                commit_title: None,
                commit_message: None,
            };
            let res = client
                .merge_pull(&binding.owner, &binding.repo, &merge_inp)
                .await
                .map_err(|e| HubError::InvalidPath(e.to_string()))?;
            state.status = PrBabysitStatus::Merged;
            state.updated_at_utc = Utc::now().to_rfc3339();
            persist_state(hub, repo_id, &state)?;
            hub.release_pr_babysit_lease(&key);
            hub.emit(HubEvent::ReposUpdated);
            Ok(MergePrNowOutcome::Merged {
                sha: res.sha,
                method: binding.babysit_merge_method.as_str().to_owned(),
            })
        }
    }
}

fn resolve_effective_github_binding(
    repo_path: &Path,
    store: &AdvisorStore,
) -> Result<GitHubRepoBinding, HubError> {
    if let Some(binding) = store.get_repo_integrations()?.github {
        return Ok(binding);
    }
    if let Some((owner, repo)) = detect_github_origin(repo_path) {
        return Ok(GitHubRepoBinding {
            owner,
            repo,
            draft_pr_default: true,
            auto_detected: true,
            ..Default::default()
        });
    }
    Err(HubError::Core(CoreError::InvalidConfig(
        "GitHub repository binding is not configured".to_owned(),
    )))
}

fn load_binding_and_key<E: TurnExecutor + 'static>(
    hub: &SwarmHub<E>,
    repo_id: &str,
    pr_number: u64,
) -> Result<(GitHubRepoBinding, PrWatcherKey), HubError> {
    let (repo, store) = hub.open_store(repo_id)?;
    let binding = resolve_effective_github_binding(Path::new(&repo.path), &store)?;
    let key = PrWatcherKey::new(&binding.owner, &binding.repo, pr_number)?;
    Ok((binding, key))
}

fn load_state<E: TurnExecutor + 'static>(
    hub: &SwarmHub<E>,
    repo_id: &str,
    key: &PrWatcherKey,
) -> Result<PrBabysitState, HubError> {
    let (_, store) = hub.open_store(repo_id)?;
    store.get_pr_babysit_state(key)?.ok_or_else(|| {
        HubError::Core(CoreError::InvalidConfig(format!(
            "PR babysit state not found for {}",
            key.canonical_id()
        )))
    })
}

fn load_binding_and_state<E: TurnExecutor + 'static>(
    hub: &SwarmHub<E>,
    repo_id: &str,
    key: &PrWatcherKey,
) -> Result<(GitHubRepoBinding, PrBabysitState), HubError> {
    let (repo, store) = hub.open_store(repo_id)?;
    let binding = resolve_effective_github_binding(Path::new(&repo.path), &store)?;
    let state = store.get_pr_babysit_state(key)?.ok_or_else(|| {
        HubError::Core(CoreError::InvalidConfig(format!(
            "PR babysit state not found for {}",
            key.canonical_id()
        )))
    })?;
    Ok((binding, state))
}

fn load_repo_base_and_state<E: TurnExecutor + 'static>(
    hub: &SwarmHub<E>,
    repo_id: &str,
    key: &PrWatcherKey,
) -> Result<(PathBuf, String, PrBabysitState), HubError> {
    let (repo, store) = hub.open_store(repo_id)?;
    let state = store.get_pr_babysit_state(key)?.ok_or_else(|| {
        HubError::Core(CoreError::InvalidConfig(format!(
            "PR babysit state not found for {}",
            key.canonical_id()
        )))
    })?;
    let base_branch = store
        .get_repo_integrations()
        .ok()
        .and_then(|c| c.github)
        .map_or_else(
            || "main".to_owned(),
            |b| effective_base_branch(&b).to_owned(),
        );
    Ok((PathBuf::from(repo.path), base_branch, state))
}

fn persist_state<E: TurnExecutor + 'static>(
    hub: &SwarmHub<E>,
    repo_id: &str,
    state: &PrBabysitState,
) -> Result<(), HubError> {
    let (_, store) = hub.open_store(repo_id)?;
    store.upsert_pr_babysit_state(state)
}

fn write_babysit_decision_card_in_hub<E: TurnExecutor + 'static>(
    hub: &SwarmHub<E>,
    repo_id: &str,
    state: &PrBabysitState,
    title: &str,
    summary: &str,
) -> Result<SwarmEscalation, HubError> {
    let (_, store) = hub.open_store(repo_id)?;
    let esc = store.create_escalation(
        &state.run_id,
        "main",
        EscalationCategory::UnrecoverableFailure,
        title,
        Some(summary),
    )?;
    let options = [
        EscalationOption {
            label: "Resume / Retry PR babysitting".to_owned(),
            recommended: false,
        },
        EscalationOption {
            label: "I will handle this PR manually".to_owned(),
            recommended: true,
        },
    ];
    store.escalate_to_user(&esc.id, title, summary, &options)
}

async fn build_github_client<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
) -> Result<(GitHubClient, String), HubError> {
    let resolved = resolve_github_token_for_repo(hub.hub_home(), Some(repo_id))
        .await
        .ok_or_else(|| {
            HubError::Core(CoreError::InvalidConfig(
                "GitHub token is not configured".to_owned(),
            ))
        })?;
    let client = GitHubClient::new(hub.integration_endpoints(), resolved.token.clone())
        .map_err(|e| HubError::InvalidPath(e.to_string()))?
        .with_hub_home(hub.hub_home())
        .with_token_origin(resolved.origin())
        .with_project_token_key(repo_github_token_secret_key(repo_id));
    Ok((client, resolved.token))
}

async fn fetch_live_poll_observation(
    client: &GitHubClient,
    binding: &GitHubRepoBinding,
    state: &PrBabysitState,
) -> Result<PrPollObservation, HubError> {
    let (o, r, num) = (&binding.owner, &binding.repo, state.key.pr_number());
    let pr = client
        .get_pull_babysit_snapshot(o, r, num)
        .await
        .map_err(|e| HubError::InvalidPath(e.to_string()))?;
    let checks = client
        .list_check_runs(o, r, &pr.head_sha)
        .await
        .map_err(|e| HubError::InvalidPath(e.to_string()))?;
    let required_checks = client
        .list_required_status_checks(o, r, &pr.base_ref)
        .await
        .unwrap_or_default();
    let pr_files = client
        .list_pull_files(o, r, num)
        .await
        .map_err(|e| HubError::InvalidPath(e.to_string()))?
        .into_iter()
        .map(|f| f.filename)
        .collect();
    let comments = client
        .list_issue_comments(o, r, num)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|c| PrCommentSignal {
            id: c.id,
            author: c.author,
            body: c.body,
            commit_sha: None,
        })
        .collect();
    let reviews = client
        .list_pull_review_signals(o, r, num)
        .await
        .unwrap_or_default();
    let review_threads = client
        .list_pull_review_threads(o, r, num)
        .await
        .unwrap_or_default();
    let base_diff_files = if !state.base_oid.is_empty() && state.base_oid != pr.base_sha {
        client
            .compare_changed_files(o, r, &state.base_oid, &pr.base_sha)
            .await
            .map_err(|e| HubError::InvalidPath(e.to_string()))?
    } else {
        Vec::new()
    };

    Ok(PrPollObservation {
        now_epoch_secs: Utc::now().timestamp(),
        pr_state: pr.state,
        is_draft: pr.draft,
        merged: pr.merged,
        pr_author: pr.author,
        viewer: None,
        head_sha: pr.head_sha,
        base_oid: pr.base_sha,
        merge_state: MergeStateStatus::parse(pr.mergeable_state.as_deref().unwrap_or("unknown")),
        checks,
        required_checks,
        comments,
        reviews,
        review_threads,
        pr_files,
        base_diff_files,
    })
}

async fn collect_blocker_diagnostics(
    client: &GitHubClient,
    binding: &GitHubRepoBinding,
    obs: &PrPollObservation,
    blocker: &ActionableBlocker,
) -> String {
    match blocker {
        ActionableBlocker::CiFailure { check_names, .. } => {
            let mut sections = vec![format!("Failed checks: {}", check_names.join(", "))];
            for check in &obs.checks {
                let bucket = classify_check_bucket(&check.status, check.conclusion.as_deref());
                if matches!(bucket, CheckBucket::Fail | CheckBucket::Cancel)
                    && let Ok(log) = client
                        .get_job_logs(&binding.owner, &binding.repo, check.id)
                        .await
                    && !log.trim().is_empty()
                {
                    sections.push(format!("--- {} (job {}) ---\n{log}", check.name, check.id));
                }
            }
            sections.join("\n\n")
        }
        ActionableBlocker::ReviewFeedback { .. } => obs
            .review_threads
            .iter()
            .filter(|t| !t.is_resolved)
            .map(|t| {
                format!(
                    "- @{}{} : {}",
                    t.author,
                    t.path
                        .as_deref()
                        .map_or_else(String::new, |p| format!(" ({p})")),
                    t.body
                )
            })
            .collect::<Vec<_>>()
            .join("\n"),
        other => format!("{other:?}"),
    }
}

async fn prepare_babysit_worktree(
    hub_home: &Path,
    repo_id: &str,
    repo_path: &Path,
    key: &PrWatcherKey,
    branch: &str,
    base_branch: &str,
) -> Result<(BabysitWorktreeGuard, PathBuf, PathBuf), HubError> {
    let op_id = format!("op-{}", &Uuid::new_v4().to_string()[..8]);
    let parent_dir = hub_home
        .join("babysit-worktrees")
        .join(repo_id)
        .join(key.canonical_id())
        .join(&op_id);
    let wt_dir = parent_dir.join("worktree");
    validate_babysit_worktree_target(
        branch,
        base_branch,
        &wt_dir.to_string_lossy(),
        &repo_path.to_string_lossy(),
    )?;
    fs::create_dir_all(&parent_dir)?;

    let wt_str = wt_dir.to_string_lossy().into_owned();
    let res = if git::branch_exists(repo_path, branch) {
        run_git_checked(repo_path, &["worktree", "add", &wt_str, branch]).await
    } else {
        run_git_checked(repo_path, &["fetch", "origin", branch]).await?;
        let remote_ref = format!("origin/{branch}");
        run_git_checked(
            repo_path,
            &["worktree", "add", "-b", branch, &wt_str, &remote_ref],
        )
        .await
    };
    if let Err(err) = res {
        let _ = fs::remove_dir_all(&parent_dir);
        return Err(err);
    }

    let guard = BabysitWorktreeGuard {
        repo_root: repo_path.to_path_buf(),
        worktree_dir: wt_dir.clone(),
        parent_dir: parent_dir.clone(),
    };
    Ok((guard, wt_dir, parent_dir))
}

async fn run_git_raw(dir: &Path, args: &[&str]) -> Result<std::process::Output, HubError> {
    let mut cmd = background_tokio_command("git");
    cmd.args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .kill_on_drop(true)
        .current_dir(dir);
    timeout(GIT_OP_TIMEOUT, cmd.output())
        .await
        .map_err(|_elapsed| {
            HubError::InvalidPath(format!(
                "git {:?} timed out after {}s",
                args,
                GIT_OP_TIMEOUT.as_secs()
            ))
        })?
        .map_err(HubError::Io)
}

async fn run_git_checked(dir: &Path, args: &[&str]) -> Result<String, HubError> {
    let out = run_git_raw(dir, args).await?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        return Err(HubError::InvalidPath(format!(
            "git {} failed: {} {}",
            args.join(" "),
            stderr.trim(),
            stdout.trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}
