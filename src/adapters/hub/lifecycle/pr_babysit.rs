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
use crate::adapters::jev::{JevDecisionClient, load_repo_jev_config, resolve_openrouter_api_key};
use crate::adapters::jigs::{CheckStatus, OwnershipFence, run_check_suite_with_fence};
use crate::adapters::packs_loader::PacksLoader;
use crate::adapters::platform::background_tokio_command;
use crate::adapters::providers::resolve_effective_models_config;
use crate::adapters::secrets::redact_with_vault_secrets;
use crate::core::error::CoreError;
use crate::core::escalation::{EscalationCategory, EscalationOption, SwarmEscalation};
use crate::core::github::MergePrInput;
use crate::core::github_scope::repo_github_token_secret_key;
use crate::core::integrations::{
    GitHubRepoBinding, MAX_BABYSIT_FIX_ROUNDS, effective_babysit_auto_merge,
};
use crate::core::jev::{JevGatedDecision, PrCommentDisposition, resolve_pr_comment_disposition};
use crate::core::pr_babysit::{
    ActionableBlocker, ActorKind, BabysitAction, CheckBucket, MergeBlockReason, MergeGateDecision,
    MergeGateInput, MergeStateStatus, PrBabysitMode, PrBabysitState, PrBabysitStatus,
    PrCommentSignal, PrCommentTriageVerdict, PrPollObservation, PrWatcherKey,
    apply_comment_triage_to_observation, apply_poll_observation, build_check_gate_snapshot,
    classify_actor, classify_check_bucket, encode_cached_triage_key, evaluate_check_gate_status,
    evaluate_merge_gate, evaluate_review_gate_summary, lookup_cached_triage_disposition,
    record_fix_round_dispatched, review_feedback_handled_key, sanitize_outbound_pr_text,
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
    let (binding, _) = load_binding_and_key(hub, repo_id, pr_number)?;
    start_pr_babysitter_with_plan(
        hub,
        repo_id,
        run_id,
        branch,
        pr_number,
        head_sha,
        binding.babysit_pr,
        effective_babysit_auto_merge(&binding),
        binding.babysit_max_fix_rounds,
    )
    .await
}

/// Registers, persists, and starts a single Hub-managed PR babysitter with explicit mode,
/// auto-merge lock, and fix-round budget (used by CLI `--open-pr` post-run lifecycle).
#[allow(
    clippy::too_many_arguments,
    clippy::unused_async,
    reason = "async lifecycle API mirroring start_pr_babysitter with explicit CLI plan overrides"
)]
pub async fn start_pr_babysitter_with_plan<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    run_id: &str,
    branch: &str,
    pr_number: u64,
    head_sha: &str,
    mode: PrBabysitMode,
    auto_merge_enabled: bool,
    max_fix_rounds: u32,
) -> Result<bool, HubError> {
    let (_binding, key) = load_binding_and_key(hub, repo_id, pr_number)?;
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
                prev.mode = mode;
                prev.auto_merge_enabled = auto_merge_enabled;
                if !head_sha.trim().is_empty() {
                    head_sha.trim().clone_into(&mut prev.head_sha);
                }
                prev.max_fix_rounds = max_fix_rounds;
                prev.status = PrBabysitStatus::Watching;
                prev.updated_at_utc = now;
                prev
            }
            None => PrBabysitState {
                key: key.clone(),
                run_id: run_id.to_owned(),
                branch: branch.to_owned(),
                mode,
                auto_merge_enabled,
                head_sha: head_sha.trim().to_owned(),
                base_oid: String::new(),
                last_snapshot: None,
                reported_keys: BTreeSet::new(),
                bot_summaries: BTreeMap::new(),
                merge_state: MergeStateStatus::Unknown,
                fix_rounds_used: 0,
                max_fix_rounds,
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
        run_babysitter_loop_inner(
            hub_clone,
            repo_id,
            key_clone,
            owner_token,
            BABYSIT_POLL_INTERVAL,
            MAX_CONSECUTIVE_POLL_FAILURES,
        )
        .await;
    });
    hub.register_pr_babysit_task(key, handle.abort_handle());
}

async fn run_babysitter_loop_inner<E: TurnExecutor + 'static>(
    hub: Arc<SwarmHub<E>>,
    repo_id: String,
    key: PrWatcherKey,
    owner_token: String,
    interval: Duration,
    max_failures: u32,
) {
    let jev_client = hub.open_store(&repo_id).ok().and_then(|(repo, _)| {
        let (policy, _) = load_repo_jev_config(Path::new(&repo.path));
        if !policy.enabled {
            return None;
        }
        if resolve_openrouter_api_key(hub.hub_home()).is_none() {
            tracing::warn!(
                repo_id = %repo_id,
                pr = key.pr_number(),
                "Jev PR-comment triage disabled for babysitter loop: OPENROUTER_API_KEY not configured (falling back to deterministic rules)"
            );
            return None;
        }
        Some(JevDecisionClient::from_hub_home(hub.hub_home(), policy))
    });
    let mut consecutive_failures = 0u32;
    loop {
        sleep(interval).await;
        let still_owner = hub
            .pr_babysit_registry()
            .lock()
            .is_ok_and(|r| r.active_owner(&key) == Some(owner_token.as_str()));
        if !still_owner {
            break;
        }
        let poll_res = match jev_client.as_ref() {
            Some(jev) => poll_pr_babysitter_once_with_jev(&hub, &repo_id, &key, jev).await,
            None => poll_pr_babysitter_once(&hub, &repo_id, &key).await,
        };
        match poll_res {
            Ok(state) => {
                consecutive_failures = 0;
                if !state.status.is_resumable() {
                    hub.release_pr_babysit_lease(&key);
                    break;
                }
            }
            Err(err) => {
                consecutive_failures += 1;
                tracing::warn!(
                    repo_id = %repo_id,
                    pr = %key.canonical_id(),
                    consecutive_failures,
                    %err,
                    "PR babysitter poll cycle failed"
                );
                if consecutive_failures >= max_failures {
                    let title = format!(
                        "PR #{} babysitter stopped after {consecutive_failures} poll failures",
                        key.pr_number()
                    );
                    let detail = format!(
                        "PR #{} babysitter hit {consecutive_failures} consecutive errors and stopped watching.\n\nLast error: {err}",
                        key.pr_number()
                    );
                    let _ = escalate_babysit_terminal_error(&hub, &repo_id, &key, &title, &detail);
                    break;
                }
            }
        }
    }
}

fn escalate_babysit_terminal_error<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    key: &PrWatcherKey,
    title: &str,
    raw_detail: &str,
) -> Result<(PrBabysitState, SwarmEscalation), HubError> {
    let safe_detail =
        sanitize_outbound_pr_text(&redact_with_vault_secrets(hub.hub_home(), raw_detail), &[]);
    let mut state = load_state(hub, repo_id, key)?;
    let esc = write_babysit_decision_card_in_hub(hub, repo_id, &state, title, &safe_detail)?;
    state.status = PrBabysitStatus::Blocked;
    state.updated_at_utc = Utc::now().to_rfc3339();
    persist_state(hub, repo_id, &state)?;
    hub.release_pr_babysit_lease(key);
    hub.emit(HubEvent::ReposUpdated);
    Ok((state, esc))
}

fn is_branch_already_checked_out_err(err: &HubError) -> bool {
    let msg = err.to_string().to_ascii_lowercase();
    msg.contains("already used by worktree") || msg.contains("already checked out")
}

struct PollStepResult {
    state: PrBabysitState,
    jev_dismissed_threads: Vec<String>,
    escalation_reason: Option<String>,
}

struct TriageBatchResult {
    observation: PrPollObservation,
    new_cache_keys: Vec<String>,
    jev_dismissed_threads: Vec<String>,
    human_answer_threads: Vec<String>,
}

async fn triage_single_thread_with_jev(
    key: &PrWatcherKey,
    binding: &GitHubRepoBinding,
    state: &PrBabysitState,
    head_sha: &str,
    thread: &crate::core::pr_babysit::PrReviewThread,
    jev_client: &JevDecisionClient,
) -> (PrCommentTriageVerdict, Option<String>) {
    if let Some(cached_disp) =
        lookup_cached_triage_disposition(&state.reported_keys, head_sha, thread)
    {
        return (
            PrCommentTriageVerdict {
                thread_id: thread.id.clone(),
                disposition: cached_disp,
                confidence: 1.0,
                locked: true,
                fallback_used: false,
            },
            None,
        );
    }

    let location = match (&thread.path, thread.line) {
        (Some(path), Some(line)) => format!("{path}:{line}"),
        (Some(path), None) => path.clone(),
        _ => "general".to_owned(),
    };
    let state_text = format!(
        "PR #{} ({}/{}) review thread {} by @{} at {}:\n{}",
        key.pr_number(),
        binding.owner,
        binding.repo,
        thread.id,
        thread.author,
        location,
        thread.body
    );
    let receipt = jev_client.classify_pr_comment(&state_text).await;
    let (resolved_disp, gated) =
        resolve_pr_comment_disposition(Some(&receipt), jev_client.policy());

    match (resolved_disp, &gated) {
        (Some(disp), JevGatedDecision::Locked { confidence, .. }) => (
            PrCommentTriageVerdict {
                thread_id: thread.id.clone(),
                disposition: disp,
                confidence: *confidence,
                locked: true,
                fallback_used: false,
            },
            Some(encode_cached_triage_key(head_sha, thread, disp)),
        ),
        (
            _,
            JevGatedDecision::Advisory {
                choice,
                confidence,
                fallback,
            },
        ) => (
            PrCommentTriageVerdict {
                thread_id: thread.id.clone(),
                disposition: choice
                    .as_deref()
                    .and_then(PrCommentDisposition::parse)
                    .unwrap_or(PrCommentDisposition::ActionableFix),
                confidence: *confidence,
                locked: false,
                fallback_used: *fallback || receipt.fallback_used,
            },
            None,
        ),
        (_, JevGatedDecision::Locked { confidence, .. }) => (
            PrCommentTriageVerdict {
                thread_id: thread.id.clone(),
                disposition: PrCommentDisposition::ActionableFix,
                confidence: *confidence,
                locked: false,
                fallback_used: true,
            },
            None,
        ),
    }
}

async fn triage_observation_with_jev(
    key: &PrWatcherKey,
    binding: &GitHubRepoBinding,
    state: &PrBabysitState,
    raw_obs: &PrPollObservation,
    jev_client: &JevDecisionClient,
) -> TriageBatchResult {
    if !jev_client.policy().enabled {
        return TriageBatchResult {
            observation: raw_obs.clone(),
            new_cache_keys: Vec::new(),
            jev_dismissed_threads: Vec::new(),
            human_answer_threads: Vec::new(),
        };
    }

    let mut verdicts = Vec::new();
    let mut new_cache_keys = Vec::new();

    for thread in &raw_obs.review_threads {
        if thread.is_resolved {
            continue;
        }
        if !matches!(
            classify_actor(
                &thread.author,
                &raw_obs.pr_author,
                raw_obs.viewer.as_deref()
            ),
            ActorKind::Human | ActorKind::GatingReviewBot
        ) {
            continue;
        }

        let (verdict, cache_key) = triage_single_thread_with_jev(
            key,
            binding,
            state,
            &raw_obs.head_sha,
            thread,
            jev_client,
        )
        .await;
        if let Some(ck) = cache_key {
            new_cache_keys.push(ck);
        }
        verdicts.push(verdict);
    }

    let triage = apply_comment_triage_to_observation(
        raw_obs,
        &verdicts,
        jev_client.policy().confidence_threshold,
    );
    TriageBatchResult {
        observation: triage.observation,
        new_cache_keys,
        jev_dismissed_threads: triage.skipped_nit_thread_ids,
        human_answer_threads: triage.human_answer_threads,
    }
}

fn format_human_answer_escalation_reason<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    key: &PrWatcherKey,
    raw_obs: &PrPollObservation,
    thread_ids: &[String],
) -> String {
    let details: Vec<String> = thread_ids
        .iter()
        .map(|tid| {
            raw_obs
                .review_threads
                .iter()
                .find(|t| &t.id == tid)
                .map_or_else(
                    || format!("thread `{tid}` needs a human answer"),
                    |t| format!("thread `{tid}` (@{}): {}", t.author, t.body.trim()),
                )
        })
        .collect();
    let raw = format!(
        "PR #{} has review thread(s) requiring a human answer before editing code: {}",
        key.pr_number(),
        details.join("; ")
    );
    sanitize_outbound_pr_text(&redact_with_vault_secrets(hub.hub_home(), &raw), &[])
}

fn lookup_escalation_reason<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    escalation_id: &str,
) -> Option<String> {
    let (_, store) = hub.open_store(repo_id).ok()?;
    let cards = store.list_escalations().ok()?;
    cards
        .into_iter()
        .find(|c| c.id == escalation_id)
        .and_then(|c| c.user_summary.or(Some(c.coordinator_summary)))
}

fn lookup_latest_escalation_reason<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    run_id: &str,
) -> Option<String> {
    let (_, store) = hub.open_store(repo_id).ok()?;
    let cards = store.list_escalations().ok()?;
    cards
        .into_iter()
        .rev()
        .find(|c| c.run_id == run_id)
        .and_then(|c| c.user_summary.or(Some(c.coordinator_summary)))
}

async fn poll_pr_babysitter_step<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    key: &PrWatcherKey,
    jev_client: Option<&JevDecisionClient>,
) -> Result<PollStepResult, HubError> {
    let (binding, state) = load_binding_and_state(hub, repo_id, key)?;
    if !state.status.is_resumable() {
        return Ok(PollStepResult {
            state,
            jev_dismissed_threads: Vec::new(),
            escalation_reason: None,
        });
    }

    let (client, _token) = build_github_client(hub, repo_id).await?;
    let raw_obs = fetch_live_poll_observation(&client, &binding, &state).await?;
    let triage = match jev_client {
        Some(jev) => triage_observation_with_jev(key, &binding, &state, &raw_obs, jev).await,
        None => TriageBatchResult {
            observation: raw_obs.clone(),
            new_cache_keys: Vec::new(),
            jev_dismissed_threads: Vec::new(),
            human_answer_threads: Vec::new(),
        },
    };
    let obs = triage.observation;
    let jev_dismissed_threads = triage.jev_dismissed_threads;

    let mut outcome = apply_poll_observation(&state, &obs);
    for cache_key in triage.new_cache_keys {
        outcome.next_state.reported_keys.insert(cache_key);
    }
    outcome.next_state.updated_at_utc = Utc::now().to_rfc3339();
    persist_state(hub, repo_id, &outcome.next_state)?;

    if !triage.human_answer_threads.is_empty()
        && !matches!(
            outcome.recommended_action,
            BabysitAction::MarkMerged
                | BabysitAction::EscalateToUser {
                    blocker: ActionableBlocker::PrClosed,
                    ..
                }
        )
    {
        let reason =
            format_human_answer_escalation_reason(hub, key, &raw_obs, &triage.human_answer_threads);
        let title = format!("PR #{} requires a human answer", key.pr_number());
        write_babysit_decision_card_in_hub(hub, repo_id, &outcome.next_state, &title, &reason)?;
        outcome.next_state.status = PrBabysitStatus::Blocked;
        outcome.next_state.updated_at_utc = Utc::now().to_rfc3339();
        persist_state(hub, repo_id, &outcome.next_state)?;
        hub.release_pr_babysit_lease(key);
        hub.emit(HubEvent::ReposUpdated);
        return Ok(PollStepResult {
            state: outcome.next_state,
            jev_dismissed_threads,
            escalation_reason: Some(reason),
        });
    }

    execute_poll_action(
        hub,
        repo_id,
        key,
        &client,
        &binding,
        &raw_obs,
        &obs,
        outcome,
        jev_dismissed_threads,
    )
    .await
}

#[allow(
    clippy::too_many_arguments,
    reason = "evaluates strict live merge gate against raw threads and executes sha-pinned auto-merge"
)]
async fn try_auto_merge_pr<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    key: &PrWatcherKey,
    client: &GitHubClient,
    binding: &GitHubRepoBinding,
    raw_obs: &PrPollObservation,
    obs: &PrPollObservation,
    outcome: &mut crate::core::pr_babysit::PrPollStepOutcome,
) -> Result<(), HubError> {
    // Safety gates stay 100% deterministic: count unresolved human/gating-bot threads from the
    // raw GitHub observation so a Jev `non_blocking_nit`/`resolved` dismissal never authorizes
    // unattended auto-merge over an open review thread.
    let raw_unresolved_blocking_threads = raw_obs
        .review_threads
        .iter()
        .filter(|t| {
            !t.is_resolved
                && matches!(
                    classify_actor(&t.author, &raw_obs.pr_author, raw_obs.viewer.as_deref()),
                    ActorKind::Human | ActorKind::GatingReviewBot
                )
        })
        .count();
    let gate = MergeGateInput {
        pr_state: obs.pr_state.clone(),
        is_draft: obs.is_draft,
        merge_state: obs.merge_state,
        check_gate_status: outcome.check_gate_status,
        expected_head_sha: outcome.next_state.head_sha.clone(),
        live_head_sha: obs.head_sha.clone(),
        unresolved_blocking_threads: raw_unresolved_blocking_threads,
        pending_gating_bots: outcome.pending_gating_bots.clone(),
        pr_files: obs.pr_files.clone(),
        post_green_base_changed_files: obs.base_diff_files.clone(),
        auto_merge_enabled: effective_babysit_auto_merge(binding),
    };
    if evaluate_merge_gate(&gate) == MergeGateDecision::AllowMerge {
        let merge_inp = MergePrInput {
            number: key.pr_number(),
            method: binding.babysit_merge_method,
            commit_title: None,
            commit_message: None,
        };
        client
            .merge_pull_with_sha(
                &binding.owner,
                &binding.repo,
                &merge_inp,
                Some(&outcome.next_state.head_sha),
            )
            .await
            .map_err(|e| HubError::InvalidPath(e.to_string()))?;
        outcome.next_state.status = PrBabysitStatus::Merged;
        outcome.next_state.updated_at_utc = Utc::now().to_rfc3339();
        persist_state(hub, repo_id, &outcome.next_state)?;
        hub.release_pr_babysit_lease(key);
        hub.emit(HubEvent::ReposUpdated);
    }
    Ok(())
}

#[allow(
    clippy::too_many_arguments,
    reason = "dispatches rebase or isolated-worktree fix round with live client, binding, and observation"
)]
async fn execute_fix_round_action<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    key: &PrWatcherKey,
    client: &GitHubClient,
    binding: &GitHubRepoBinding,
    obs: &PrPollObservation,
    outcome: &mut crate::core::pr_babysit::PrPollStepOutcome,
    blocker: ActionableBlocker,
    jev_dismissed_threads: Vec<String>,
) -> Result<PollStepResult, HubError> {
    match blocker {
        ActionableBlocker::BaseDriftConflict { .. } => {
            let rebase_out = rebase_pr_babysit_branch(hub, repo_id, key).await?;
            let reloaded = load_state(hub, repo_id, key)?;
            let escalation_reason = match rebase_out {
                BabysitRebaseOutcome::RebasedAndPushed { .. } => None,
                BabysitRebaseOutcome::ConflictEscalated { escalation_id } => Some(
                    lookup_escalation_reason(hub, repo_id, &escalation_id).unwrap_or_else(|| {
                        "Automatic rebase encountered merge conflicts and was cleanly aborted."
                            .to_owned()
                    }),
                ),
            };
            Ok(PollStepResult {
                state: reloaded,
                jev_dismissed_threads,
                escalation_reason,
            })
        }
        other => {
            if matches!(other, ActionableBlocker::ReviewFeedback { .. })
                && let Some(handled_key) = review_feedback_handled_key(
                    &obs.head_sha,
                    &obs.review_threads,
                    &obs.pr_author,
                    obs.viewer.as_deref(),
                )
            {
                outcome.next_state.reported_keys.insert(handled_key);
                outcome.next_state.updated_at_utc = Utc::now().to_rfc3339();
                persist_state(hub, repo_id, &outcome.next_state)?;
            }
            let diag = collect_blocker_diagnostics(client, binding, obs, &other).await;
            let updated = dispatch_pr_babysit_fix_round(hub, repo_id, key, &other, &diag).await?;
            let escalation_reason = if updated.status == PrBabysitStatus::Blocked {
                lookup_latest_escalation_reason(hub, repo_id, &updated.run_id)
            } else {
                None
            };
            Ok(PollStepResult {
                state: updated,
                jev_dismissed_threads,
                escalation_reason,
            })
        }
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "dispatches the recommended BabysitAction with live client, binding, raw and triaged observations"
)]
async fn execute_poll_action<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    key: &PrWatcherKey,
    client: &GitHubClient,
    binding: &GitHubRepoBinding,
    raw_obs: &PrPollObservation,
    obs: &PrPollObservation,
    mut outcome: crate::core::pr_babysit::PrPollStepOutcome,
    jev_dismissed_threads: Vec<String>,
) -> Result<PollStepResult, HubError> {
    match outcome.recommended_action.clone() {
        BabysitAction::ContinueWatching => Ok(PollStepResult {
            state: outcome.next_state,
            jev_dismissed_threads,
            escalation_reason: None,
        }),
        BabysitAction::MarkReady | BabysitAction::MarkMerged => {
            hub.release_pr_babysit_lease(key);
            hub.emit(HubEvent::ReposUpdated);
            Ok(PollStepResult {
                state: outcome.next_state,
                jev_dismissed_threads,
                escalation_reason: None,
            })
        }
        BabysitAction::AttemptAutoMerge => {
            try_auto_merge_pr(
                hub,
                repo_id,
                key,
                client,
                binding,
                raw_obs,
                obs,
                &mut outcome,
            )
            .await?;
            Ok(PollStepResult {
                state: outcome.next_state,
                jev_dismissed_threads,
                escalation_reason: None,
            })
        }
        BabysitAction::DispatchFixRound { blocker, .. } => {
            execute_fix_round_action(
                hub,
                repo_id,
                key,
                client,
                binding,
                obs,
                &mut outcome,
                blocker,
                jev_dismissed_threads,
            )
            .await
        }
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
            Ok(PollStepResult {
                state: outcome.next_state,
                jev_dismissed_threads,
                escalation_reason: Some(reason),
            })
        }
    }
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
    poll_pr_babysitter_step(hub, repo_id, key, None)
        .await
        .map(|step| step.state)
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

    let (guard, wt_dir, wt_root) = match prepare_babysit_worktree(
        hub.hub_home(),
        repo_id,
        &repo_path,
        key,
        &state.branch,
        &base_branch,
    )
    .await
    {
        Ok(tuple) => tuple,
        Err(err) if is_branch_already_checked_out_err(&err) => {
            let title = format!(
                "PR #{} branch `{}` is already checked out",
                key.pr_number(),
                state.branch
            );
            let detail = format!(
                "Could not open an isolated worktree for `{}` because that branch is currently checked out in another worktree. Switch your checkout back to `{base_branch}` (or remove the conflicting worktree) and click Resume / Retry.\n\nGit error: {err}",
                state.branch
            );
            let (escalated_state, _) =
                escalate_babysit_terminal_error(hub, repo_id, key, &title, &detail)?;
            return Ok(escalated_state);
        }
        Err(err) => return Err(err),
    };

    next_state.updated_at_utc = Utc::now().to_rfc3339();
    persist_state(hub, repo_id, &next_state)?;

    let (models, _) = resolve_effective_models_config(Some(&repo_path), hub.hub_home()).await?;
    let model_cfg = models.resolve(RoleId::Mechanic);
    let prev_wt_head = git::head_sha(&wt_dir).unwrap_or_default();
    let req = build_babysit_repair_request(
        hub.hub_home(),
        &model_cfg,
        &wt_dir,
        wt_root,
        key,
        &next_state,
        &base_branch,
        blocker,
        diagnostic_context,
    );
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

#[allow(
    clippy::too_many_arguments,
    reason = "assembles scoped Mechanic repair TurnRequest for an isolated babysit worktree"
)]
fn build_babysit_repair_request(
    hub_home: &Path,
    model_cfg: &crate::core::providers::RoleModelTarget,
    wt_dir: &Path,
    wt_root: PathBuf,
    key: &PrWatcherKey,
    next_state: &PrBabysitState,
    base_branch: &str,
    blocker: &ActionableBlocker,
    diagnostic_context: &str,
) -> TurnRequest {
    let member =
        MemberName::parse_any("babysit-fixer").unwrap_or_else(|_| MemberName::coordinator());
    let safe_diag = sanitize_outbound_pr_text(
        &redact_with_vault_secrets(hub_home, diagnostic_context),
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
    TurnRequest {
        member,
        role: RoleId::Mechanic,
        driver: model_cfg.driver.clone(),
        model: model_cfg.model.clone(),
        acp_command: model_cfg.command.clone(),
        billing: model_cfg.billing,
        cwd: wt_dir.to_path_buf(),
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
    }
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
        let notice = format!(
            "PR #{} babysit repair round {} made edits on `{}` that did not pass local `run_check` ({:?}); changes were not pushed.",
            key.pr_number(),
            next_state.fix_rounds_used,
            next_state.branch,
            report.status
        );
        tracing::warn!(repo_id, pr = %key.canonical_id(), "{notice}");
        emit_babysit_notice(hub, repo_id, &next_state.run_id, &notice);
        return Ok(());
    }
    if !dirty.is_empty() {
        let msg = format!(
            "fix(babysit): PR #{} repair round {}",
            key.pr_number(),
            next_state.fix_rounds_used
        );
        if let Err(err) = git::commit_all(wt_dir, &msg) {
            let notice = format!(
                "PR #{} babysit repair round {} failed to commit verified edits on `{}`: {err}",
                key.pr_number(),
                next_state.fix_rounds_used,
                next_state.branch
            );
            tracing::warn!(repo_id, pr = %key.canonical_id(), "{notice}");
            emit_babysit_notice(hub, repo_id, &next_state.run_id, &notice);
            return Ok(());
        }
    }
    if let Ok(new_sha) = git::head_sha(wt_dir)
        && new_sha != prev_wt_head
    {
        let token = resolve_github_token_for_repo(hub.hub_home(), Some(repo_id))
            .await
            .map(|t| t.token)
            .unwrap_or_default();
        match push_branch_to_origin(wt_dir, &next_state.branch, hub.hub_home(), &token, false).await
        {
            Ok(()) => {
                next_state.head_sha = new_sha;
                next_state.last_snapshot = None;
                next_state.status = PrBabysitStatus::Watching;
            }
            Err(err) => {
                let notice = format!(
                    "PR #{} babysit repair round {} passed checks on `{}` but failed to push to origin: {err}",
                    key.pr_number(),
                    next_state.fix_rounds_used,
                    next_state.branch
                );
                tracing::warn!(repo_id, pr = %key.canonical_id(), "{notice}");
                emit_babysit_notice(hub, repo_id, &next_state.run_id, &notice);
            }
        }
    }
    Ok(())
}

fn emit_babysit_notice<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    run_id: &str,
    raw_notice: &str,
) {
    let safe =
        sanitize_outbound_pr_text(&redact_with_vault_secrets(hub.hub_home(), raw_notice), &[]);
    if let Ok((_, store)) = hub.open_store(repo_id)
        && let Ok(msg) =
            store.append_message("system", &safe, Some("github_pr_babysit"), Some(run_id))
    {
        hub.emit(HubEvent::AdvisorMessage {
            repo_id: repo_id.to_owned(),
            message: msg,
        });
    }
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
    let (guard, wt_dir, _wt_root) = match prepare_babysit_worktree(
        hub.hub_home(),
        repo_id,
        &repo_path,
        key,
        &state.branch,
        &base_branch,
    )
    .await
    {
        Ok(tuple) => tuple,
        Err(err) if is_branch_already_checked_out_err(&err) => {
            let title = format!(
                "PR #{} branch `{}` is already checked out",
                key.pr_number(),
                state.branch
            );
            let detail = format!(
                "Could not open an isolated worktree to rebase `{}` because that branch is currently checked out in another worktree. Switch your checkout back to `{base_branch}` and click Resume / Retry.\n\nGit error: {err}",
                state.branch
            );
            let (_, esc) = escalate_babysit_terminal_error(hub, repo_id, key, &title, &detail)?;
            return Ok(BabysitRebaseOutcome::ConflictEscalated {
                escalation_id: esc.id,
            });
        }
        Err(err) => return Err(err),
    };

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
                .merge_pull_with_sha(
                    &binding.owner,
                    &binding.repo,
                    &merge_inp,
                    Some(&state.head_sha),
                )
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
        .map_err(|e| HubError::InvalidPath(e.to_string()))?;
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
        .map_err(|e| HubError::InvalidPath(e.to_string()))?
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
        .map_err(|e| HubError::InvalidPath(e.to_string()))?;
    let review_threads = client
        .list_pull_review_threads(o, r, num)
        .await
        .map_err(|e| HubError::InvalidPath(e.to_string()))?;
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

/// Configuration for the bounded synchronous/CLI PR babysit poll loop (`run_pr_babysit_loop`).
#[derive(Debug, Clone)]
pub struct PrBabysitLoopOptions {
    pub poll_interval: Duration,
    pub max_polls: u32,
    /// Optional T1 [`JevDecisionClient`] for PR review-comment triage.
    /// When `None`, triage runs strictly with deterministic `pr_babysit` rules.
    pub jev_client: Option<JevDecisionClient>,
}

impl Default for PrBabysitLoopOptions {
    fn default() -> Self {
        Self {
            poll_interval: BABYSIT_POLL_INTERVAL,
            max_polls: 30,
            jev_client: None,
        }
    }
}

/// Structured terminal summary returned by `run_pr_babysit_loop` (used by CLI `pr-babysit` and
/// post-run `--open-pr` babysitting).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrBabysitLoopSummary {
    pub pr_number: u64,
    pub branch: String,
    pub head_sha: String,
    pub status: PrBabysitStatus,
    pub mode: PrBabysitMode,
    pub auto_merge_enabled: bool,
    pub fix_rounds_used: u32,
    pub max_fix_rounds: u32,
    pub polls_executed: u32,
    pub ready_to_merge: bool,
    pub escalated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalation_reason: Option<String>,
    /// Thread IDs auto-dismissed by high-confidence Jev `non_blocking_nit`/`resolved` triage,
    /// surfaced so the human reviewer sees what was skipped in the ready-to-merge summary.
    #[serde(default)]
    pub jev_dismissed_threads: Vec<String>,
}

/// Executes a single live poll/triage cycle for `(repo_id, key)` using T1's [`JevDecisionClient`]
/// (`classify_pr_comment` + `core::jev::resolve_pr_comment_disposition`) for PR review-comment
/// triage.
///
/// Locked triage verdicts are persisted in `state.reported_keys` keyed by
/// `(head_sha, thread_id, latest comment fingerprint/body hash)` so unchanged threads survive
/// cold reopen without duplicate HTTP calls while a new comment on the same thread invalidates
/// any earlier cached nit verdict. Fails open cleanly to deterministic `pr_babysit` rules on
/// borderline confidence, missing key, disabled policy, timeout, or upstream error.
/// Ensures a persisted `PrBabysitState` exists in safe `UntilReady` (`auto_merge_enabled == false`)
/// mode for a standalone CLI `swarm-runner pr-babysit` invocation and returns its canonical key.
pub async fn ensure_cli_pr_babysit_session<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    pr_number: u64,
    max_fix_rounds_override: Option<u32>,
) -> Result<PrWatcherKey, HubError> {
    if pr_number == 0 {
        return Err(HubError::Core(CoreError::InvalidConfig(
            "--pr must be a positive pull request number".to_owned(),
        )));
    }
    if let Some(rounds) = max_fix_rounds_override
        && rounds > MAX_BABYSIT_FIX_ROUNDS
    {
        return Err(HubError::Core(CoreError::InvalidConfig(format!(
            "--max-fix-rounds ({rounds}) exceeds maximum allowed ({MAX_BABYSIT_FIX_ROUNDS})"
        ))));
    }

    let (binding, key) = load_binding_and_key(hub, repo_id, pr_number)?;
    let (client, _token) = build_github_client(hub, repo_id).await?;
    let pr = client
        .get_pull_babysit_snapshot(&binding.owner, &binding.repo, pr_number)
        .await
        .map_err(|e| HubError::InvalidPath(e.to_string()))?;

    let max_fix_rounds = max_fix_rounds_override.unwrap_or(binding.babysit_max_fix_rounds);
    let (_, store) = hub.open_store(repo_id)?;
    let now = Utc::now().to_rfc3339();
    let state = match store.get_pr_babysit_state(&key)? {
        Some(mut prev) => {
            prev.branch = pr.head_ref;
            prev.head_sha = pr.head_sha;
            prev.base_oid = pr.base_sha;
            prev.mode = PrBabysitMode::UntilReady;
            prev.auto_merge_enabled = false;
            prev.max_fix_rounds = max_fix_rounds;
            prev.status = PrBabysitStatus::Watching;
            prev.updated_at_utc = now;
            prev
        }
        None => PrBabysitState {
            key: key.clone(),
            run_id: format!("cli-pr-{pr_number}"),
            branch: pr.head_ref,
            mode: PrBabysitMode::UntilReady,
            auto_merge_enabled: false,
            head_sha: pr.head_sha,
            base_oid: pr.base_sha,
            last_snapshot: None,
            reported_keys: BTreeSet::new(),
            bot_summaries: BTreeMap::new(),
            merge_state: MergeStateStatus::Unknown,
            fix_rounds_used: 0,
            max_fix_rounds,
            status: PrBabysitStatus::Watching,
            last_poll_epoch_secs: None,
            updated_at_utc: now,
        },
    };
    store.upsert_pr_babysit_state(&state)?;
    Ok(key)
}

pub async fn poll_pr_babysitter_once_with_jev<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    key: &PrWatcherKey,
    jev_client: &JevDecisionClient,
) -> Result<PrBabysitState, HubError> {
    poll_pr_babysitter_step(hub, repo_id, key, Some(jev_client))
        .await
        .map(|step| step.state)
}

/// Runs the bounded PR babysit loop until the PR reaches a terminal state (`Ready`, `Merged`,
/// `Blocked`, `Stopped`) or `opts.max_polls` polls have been executed.
///
/// Running out of `max_polls` while still `Watching` returns cleanly with `status == Watching`,
/// `escalated == false`, and `escalation_reason == None` (never falsely marking `Blocked` or
/// writing a Decision Card). Real blockers (`BaseDriftConflict`, exhausted `max_fix_rounds`,
/// `NeedsHumanAnswer`) terminate early with `escalated == true` and a descriptive
/// `escalation_reason`.
pub async fn run_pr_babysit_loop<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    key: &PrWatcherKey,
    opts: &PrBabysitLoopOptions,
) -> Result<PrBabysitLoopSummary, HubError> {
    let mut last_state = load_state(hub, repo_id, key)?;
    let mut polls_executed = 0u32;
    let mut dismissed_threads: BTreeSet<String> = BTreeSet::new();
    let mut last_escalation_reason: Option<String> = None;

    if last_state.status.is_resumable() {
        for poll_idx in 0..opts.max_polls {
            let step = poll_pr_babysitter_step(hub, repo_id, key, opts.jev_client.as_ref()).await?;
            polls_executed += 1;
            for tid in step.jev_dismissed_threads {
                dismissed_threads.insert(tid);
            }
            if step.escalation_reason.is_some() {
                last_escalation_reason = step.escalation_reason;
            }
            last_state = step.state;
            if !last_state.status.is_resumable() {
                break;
            }
            if poll_idx + 1 < opts.max_polls && !opts.poll_interval.is_zero() {
                sleep(opts.poll_interval).await;
            }
        }
    }

    let escalated = last_state.status == PrBabysitStatus::Blocked;
    let escalation_reason = if escalated {
        last_escalation_reason
            .or_else(|| lookup_latest_escalation_reason(hub, repo_id, &last_state.run_id))
    } else {
        None
    };

    Ok(PrBabysitLoopSummary {
        pr_number: key.pr_number(),
        branch: last_state.branch,
        head_sha: last_state.head_sha,
        status: last_state.status,
        mode: last_state.mode,
        auto_merge_enabled: last_state.auto_merge_enabled,
        fix_rounds_used: last_state.fix_rounds_used,
        max_fix_rounds: last_state.max_fix_rounds,
        polls_executed,
        ready_to_merge: last_state.status == PrBabysitStatus::Ready,
        escalated,
        escalation_reason,
        jev_dismissed_threads: dismissed_threads.into_iter().collect(),
    })
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "unit tests proving R1, R2, R3, R5 and sha-pinned merge behavior"
)]
mod tests {
    use std::net::SocketAddr;
    use std::process::Command;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};

    use axum::extract::State;
    use axum::http::{Method, StatusCode, Uri};
    use axum::routing::any as any_route;
    use axum::{Json, Router};
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::*;
    use crate::adapters::drivers::{BoxTurnFuture, TurnOutcome};
    use crate::adapters::hub_web::build_hub_router;
    use crate::adapters::integrations::IntegrationEndpoints;
    use crate::adapters::secrets::set_secret;
    use crate::core::escalation::EscalationStatus;
    use crate::core::github::GitHubMergeMethod;
    use crate::core::integrations::RepoIntegrationsConfig;
    use crate::core::pr_babysit::CheckGateSnapshot;

    #[derive(Debug, Default)]
    struct CountingExec {
        calls: AtomicUsize,
    }

    impl TurnExecutor for CountingExec {
        fn execute_turn(&self, _: TurnRequest) -> BoxTurnFuture<'_> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                Ok(TurnOutcome {
                    session_id: None,
                    final_text: "applied repair".to_owned(),
                    quota_exhausted: false,
                })
            })
        }
    }

    fn git_run(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn init_test_repo(tmp: &TempDir, branch: &str) -> (PathBuf, PathBuf, String) {
        let home = tmp.path().join("hub");
        let repo = tmp.path().join("repo");
        let bare = tmp.path().join("origin.git");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&bare).unwrap();
        git_run(&bare, &["init", "--bare", "-q", "-b", "main"]);
        git_run(&repo, &["init", "-q", "-b", "main"]);
        git_run(&repo, &["config", "user.email", "t@test.local"]);
        git_run(&repo, &["config", "user.name", "Test"]);
        fs::write(repo.join("a.txt"), "base\n").unwrap();
        git_run(&repo, &["add", "."]);
        git_run(&repo, &["commit", "-q", "-m", "base"]);
        let bare_str = bare.display().to_string();
        git_run(&repo, &["remote", "add", "origin", &bare_str]);
        git_run(&repo, &["push", "-q", "-u", "origin", "main"]);
        git_run(&repo, &["checkout", "-q", "-b", branch]);
        fs::write(repo.join("b.txt"), "swarm\n").unwrap();
        git_run(&repo, &["add", "."]);
        git_run(&repo, &["commit", "-q", "-m", "swarm"]);
        let sha = git_run(&repo, &["rev-parse", "HEAD"]);
        git_run(&repo, &["push", "-q", "-u", "origin", branch]);
        git_run(&repo, &["checkout", "-q", "main"]);
        (home, repo, sha)
    }

    struct MockGh {
        head_sha: Mutex<String>,
        thread_resolved: AtomicBool,
        reviews_status: AtomicU16,
        graphql_status: AtomicU16,
        merge_payloads: Mutex<Vec<Value>>,
    }

    async fn mock_handler(
        State(st): State<Arc<MockGh>>,
        method: Method,
        uri: Uri,
        raw: String,
    ) -> (StatusCode, Json<Value>) {
        let path = uri.path();
        let sha = st.head_sha.lock().unwrap().clone();

        if method == Method::POST && path == "/graphql" {
            let code = st.graphql_status.load(Ordering::SeqCst);
            if code != 200 {
                return (
                    StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                    Json(json!({ "message": "graphql error" })),
                );
            }
            let resolved = st.thread_resolved.load(Ordering::SeqCst);
            return (
                StatusCode::OK,
                Json(json!({
                    "data": {
                        "repository": {
                            "pullRequest": {
                                "reviewThreads": {
                                    "nodes": [{
                                        "id": "PRRT_thread_1",
                                        "isResolved": resolved,
                                        "path": "b.txt",
                                        "line": 1,
                                        "comments": {
                                            "nodes": [{
                                                "author": { "login": "alice-reviewer" },
                                                "body": "Please fix b.txt"
                                            }]
                                        }
                                    }]
                                }
                            }
                        }
                    }
                })),
            );
        }

        if method == Method::GET && path == "/repos/acme/demo/pulls/58" {
            return (
                StatusCode::OK,
                Json(json!({
                    "number": 58,
                    "state": "open",
                    "draft": false,
                    "merged": false,
                    "mergeable_state": "clean",
                    "head": { "ref": "swarm/run-r1", "sha": sha },
                    "base": { "ref": "main", "sha": "1111111111111111111111111111111111111111" },
                    "html_url": "https://github.com/acme/demo/pull/58",
                    "user": { "login": "swarm-bot" }
                })),
            );
        }
        if method == Method::GET && path.ends_with("/check-runs") {
            return (
                StatusCode::OK,
                Json(json!({
                    "check_runs": [{
                        "id": 1,
                        "name": "ci / rust",
                        "status": "completed",
                        "conclusion": "success",
                        "html_url": "https://github.com/acme/demo/runs/1"
                    }]
                })),
            );
        }
        if method == Method::GET && path.ends_with("/required_status_checks") {
            return (StatusCode::OK, Json(json!({ "contexts": ["ci / rust"] })));
        }
        if method == Method::GET && path == "/repos/acme/demo/rules/branches/main" {
            return (StatusCode::OK, Json(json!([])));
        }
        if method == Method::GET && path == "/repos/acme/demo/pulls/58/files" {
            return (
                StatusCode::OK,
                Json(json!([{ "filename": "b.txt", "status": "added" }])),
            );
        }
        if method == Method::GET && path == "/repos/acme/demo/issues/58/comments" {
            return (StatusCode::OK, Json(json!([])));
        }
        if method == Method::GET && path == "/repos/acme/demo/pulls/58/reviews" {
            let code = st.reviews_status.load(Ordering::SeqCst);
            if code != 200 {
                return (
                    StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                    Json(json!({ "message": "upstream reviews failure" })),
                );
            }
            return (StatusCode::OK, Json(json!([])));
        }
        if method == Method::PUT && path == "/repos/acme/demo/pulls/58/merge" {
            let parsed: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
            st.merge_payloads.lock().unwrap().push(parsed);
            return (
                StatusCode::OK,
                Json(json!({ "merged": true, "sha": "merged_sha", "message": "ok" })),
            );
        }
        (
            StatusCode::NOT_FOUND,
            Json(json!({ "message": "not found" })),
        )
    }

    async fn spawn_mock(
        head_sha: String,
    ) -> (Arc<MockGh>, SocketAddr, tokio::task::JoinHandle<()>) {
        let mock = Arc::new(MockGh {
            head_sha: Mutex::new(head_sha),
            thread_resolved: AtomicBool::new(false),
            reviews_status: AtomicU16::new(200),
            graphql_status: AtomicU16::new(200),
            merge_payloads: Mutex::new(Vec::new()),
        });
        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .fallback(any_route(mock_handler))
            .with_state(Arc::clone(&mock));
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (mock, addr, handle)
    }

    fn seed_state(
        store: &AdvisorStore,
        key: &PrWatcherKey,
        branch: &str,
        sha: &str,
        status: PrBabysitStatus,
        with_snap: bool,
    ) {
        let mut gating = BTreeMap::new();
        gating.insert("ci / rust".to_owned(), CheckBucket::Pass);
        let state = PrBabysitState {
            key: key.clone(),
            run_id: "run-test-1".to_owned(),
            branch: branch.to_owned(),
            mode: PrBabysitMode::UntilReady,
            auto_merge_enabled: false,
            head_sha: sha.to_owned(),
            base_oid: "1111111111111111111111111111111111111111".to_owned(),
            last_snapshot: with_snap.then(|| CheckGateSnapshot {
                head_sha: sha.to_owned(),
                gating_checks: gating,
            }),
            reported_keys: BTreeSet::new(),
            bot_summaries: BTreeMap::new(),
            merge_state: MergeStateStatus::Clean,
            fix_rounds_used: 0,
            max_fix_rounds: 3,
            status,
            last_poll_epoch_secs: with_snap.then_some(Utc::now().timestamp() - 30),
            updated_at_utc: Utc::now().to_rfc3339(),
        };
        store.upsert_pr_babysit_state(&state).unwrap();
    }

    #[tokio::test]
    async fn r1_graphql_review_threads_dedup_and_resolution() {
        let tmp = TempDir::new().unwrap();
        let branch = "swarm/run-r1";
        let (home, repo, sha) = init_test_repo(&tmp, branch);
        let (mock, addr, srv) = spawn_mock(sha.clone()).await;

        set_secret(&home, "GITHUB_TOKEN", "ghp_R1TestToken1234567890").unwrap();
        let exec = Arc::new(CountingExec::default());
        let hub = Arc::new(SwarmHub::open(home, Arc::clone(&exec)).unwrap());
        hub.set_integration_endpoints(IntegrationEndpoints::new(
            format!("http://{addr}"),
            format!("http://{addr}/graphql"),
        ));
        let reg = hub.register_repo(&repo).unwrap();
        let store = AdvisorStore::open(&repo).unwrap();
        store
            .save_repo_integrations(&RepoIntegrationsConfig {
                github: Some(GitHubRepoBinding {
                    owner: "acme".into(),
                    repo: "demo".into(),
                    pr_per_swarm: true,
                    base_branch: Some("main".into()),
                    babysit_pr: PrBabysitMode::UntilReady,
                    ..Default::default()
                }),
                linear: None,
            })
            .unwrap();
        let key = PrWatcherKey::new("acme", "demo", 58).unwrap();
        seed_state(&store, &key, branch, &sha, PrBabysitStatus::Watching, true);

        // Poll 1: unresolved GraphQL thread dispatches exactly 1 fix round.
        let s1 = poll_pr_babysitter_once(&hub, &reg.id, &key).await.unwrap();
        assert_eq!(s1.fix_rounds_used, 1);
        assert_eq!(exec.calls.load(Ordering::SeqCst), 1);

        // Poll 2 on same head with same unresolved thread MUST NOT burn round 2!
        let s2 = poll_pr_babysitter_once(&hub, &reg.id, &key).await.unwrap();
        assert_eq!(s2.fix_rounds_used, 1);
        assert_eq!(exec.calls.load(Ordering::SeqCst), 1);
        assert_ne!(s2.status, PrBabysitStatus::Ready);

        // Mark GraphQL thread resolved -> next poll reaches Ready cleanly!
        mock.thread_resolved.store(true, Ordering::SeqCst);
        let s3 = poll_pr_babysitter_once(&hub, &reg.id, &key).await.unwrap();
        assert_eq!(s3.status, PrBabysitStatus::Ready);
        assert_eq!(s3.fix_rounds_used, 1);

        srv.abort();
    }

    #[tokio::test]
    async fn r2_fetch_errors_fail_closed_and_merge_pins_expected_sha() {
        let tmp = TempDir::new().unwrap();
        let branch = "swarm/run-r2";
        let (home, repo, sha) = init_test_repo(&tmp, branch);
        let (mock, addr, srv) = spawn_mock(sha.clone()).await;
        mock.thread_resolved.store(true, Ordering::SeqCst);

        set_secret(&home, "GITHUB_TOKEN", "ghp_R2TestToken1234567890").unwrap();
        let hub = Arc::new(SwarmHub::open(home, Arc::new(CountingExec::default())).unwrap());
        hub.set_integration_endpoints(IntegrationEndpoints::new(
            format!("http://{addr}"),
            format!("http://{addr}/graphql"),
        ));
        let reg = hub.register_repo(&repo).unwrap();
        let store = AdvisorStore::open(&repo).unwrap();
        store
            .save_repo_integrations(&RepoIntegrationsConfig {
                github: Some(GitHubRepoBinding {
                    owner: "acme".into(),
                    repo: "demo".into(),
                    pr_per_swarm: true,
                    base_branch: Some("main".into()),
                    babysit_pr: PrBabysitMode::UntilReady,
                    babysit_merge_method: GitHubMergeMethod::Squash,
                    ..Default::default()
                }),
                linear: None,
            })
            .unwrap();
        let key = PrWatcherKey::new("acme", "demo", 58).unwrap();
        seed_state(&store, &key, branch, &sha, PrBabysitStatus::Watching, true);

        // 500 on /reviews must fail closed with 0 merge calls.
        mock.reviews_status.store(500, Ordering::SeqCst);
        assert!(merge_pr_babysitter_now(&hub, &reg.id, 58).await.is_err());
        assert!(poll_pr_babysitter_once(&hub, &reg.id, &key).await.is_err());
        assert!(mock.merge_payloads.lock().unwrap().is_empty());

        // 429 on GraphQL /graphql must also fail closed with 0 merge calls.
        mock.reviews_status.store(200, Ordering::SeqCst);
        mock.graphql_status.store(429, Ordering::SeqCst);
        assert!(merge_pr_babysitter_now(&hub, &reg.id, 58).await.is_err());
        assert!(mock.merge_payloads.lock().unwrap().is_empty());

        // Restore 200 -> merge succeeds and pins expected `sha`!
        mock.graphql_status.store(200, Ordering::SeqCst);
        let outcome = merge_pr_babysitter_now(&hub, &reg.id, 58).await.unwrap();
        assert!(matches!(outcome, MergePrNowOutcome::Merged { .. }));
        let payloads = mock.merge_payloads.lock().unwrap().clone();
        assert_eq!(payloads.len(), 1);
        assert_eq!(payloads[0]["sha"].as_str(), Some(sha.as_str()));

        srv.abort();
    }

    #[tokio::test]
    async fn r3_build_hub_router_resumes_active_babysitters_on_startup() {
        let tmp = TempDir::new().unwrap();
        let branch = "swarm/run-r3";
        let (home, repo, sha) = init_test_repo(&tmp, branch);
        let (_mock, addr, srv) = spawn_mock(sha.clone()).await;

        {
            let hub1 =
                Arc::new(SwarmHub::open(home.clone(), Arc::new(CountingExec::default())).unwrap());
            let _ = hub1.register_repo(&repo).unwrap();
            let store = AdvisorStore::open(&repo).unwrap();
            let k58 = PrWatcherKey::new("acme", "demo", 58).unwrap();
            let k59 = PrWatcherKey::new("acme", "demo", 59).unwrap();
            seed_state(&store, &k58, branch, &sha, PrBabysitStatus::Watching, true);
            seed_state(&store, &k59, branch, &sha, PrBabysitStatus::Stopped, true);
        }

        let hub2 = Arc::new(SwarmHub::open(home, Arc::new(CountingExec::default())).unwrap());
        hub2.set_integration_endpoints(IntegrationEndpoints::new(
            format!("http://{addr}"),
            format!("http://{addr}/graphql"),
        ));
        let _router = build_hub_router(Arc::clone(&hub2));
        // Yield to let the spawned startup resume task acquire leases.
        for _ in 0..20 {
            if hub2.pr_babysit_active_count() > 0 {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
        let k58 = PrWatcherKey::new("acme", "demo", 58).unwrap();
        let k59 = PrWatcherKey::new("acme", "demo", 59).unwrap();
        assert!(hub2.is_pr_babysit_active(&k58));
        assert!(!hub2.is_pr_babysit_active(&k59));
        assert_eq!(hub2.pr_babysit_active_count(), 1);

        srv.abort();
    }

    #[tokio::test]
    async fn r5_unreachable_endpoint_and_checked_out_branch_escalate_to_blocked() {
        let tmp = TempDir::new().unwrap();
        let branch = "swarm/run-r5";
        let (home, repo, sha) = init_test_repo(&tmp, branch);
        let secret_tok = "ghp_R5SecretTokenMustNotLeak12345";
        set_secret(&home, "GITHUB_TOKEN", secret_tok).unwrap();

        let exec = Arc::new(CountingExec::default());
        let hub = Arc::new(SwarmHub::open(home, Arc::clone(&exec)).unwrap());
        // Bind then drop listener to get a guaranteed unreachable localhost port.
        let dead_port = {
            let l = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
                .await
                .unwrap();
            l.local_addr().unwrap().port()
        };
        hub.set_integration_endpoints(IntegrationEndpoints::new(
            format!("http://127.0.0.1:{dead_port}"),
            format!("http://127.0.0.1:{dead_port}/graphql"),
        ));
        let reg = hub.register_repo(&repo).unwrap();
        let store = AdvisorStore::open(&repo).unwrap();
        store
            .save_repo_integrations(&RepoIntegrationsConfig {
                github: Some(GitHubRepoBinding {
                    owner: "acme".into(),
                    repo: "demo".into(),
                    pr_per_swarm: true,
                    base_branch: Some("main".into()),
                    babysit_pr: PrBabysitMode::UntilReady,
                    ..Default::default()
                }),
                linear: None,
            })
            .unwrap();

        // Subcase A: Watcher loop hits consecutive poll failures against unreachable endpoint ->
        // transitions to Blocked, releases lease, and writes an AwaitingUser Decision Card.
        let k58 = PrWatcherKey::new("acme", "demo", 58).unwrap();
        seed_state(&store, &k58, branch, &sha, PrBabysitStatus::Watching, true);
        hub.pr_babysit_registry()
            .lock()
            .unwrap()
            .try_acquire(k58.clone(), "loop-owner")
            .unwrap();
        run_babysitter_loop_inner(
            Arc::clone(&hub),
            reg.id.clone(),
            k58.clone(),
            "loop-owner".to_owned(),
            Duration::from_millis(1),
            2,
        )
        .await;
        assert!(!hub.is_pr_babysit_active(&k58));
        assert_eq!(
            store.get_pr_babysit_state(&k58).unwrap().unwrap().status,
            PrBabysitStatus::Blocked
        );
        let cards_a = store.list_escalations().unwrap();
        assert!(
            cards_a
                .iter()
                .any(|c| c.status == EscalationStatus::AwaitingUser)
        );
        assert!(
            cards_a
                .iter()
                .all(|c| !c.user_summary.as_deref().unwrap_or("").contains(secret_tok))
        );

        // Subcase B: Swarm branch already checked out in user's repo -> immediate Blocked + card!
        let k59 = PrWatcherKey::new("acme", "demo", 59).unwrap();
        seed_state(&store, &k59, branch, &sha, PrBabysitStatus::Watching, true);
        git_run(&repo, &["checkout", "-q", branch]);
        let blocker = ActionableBlocker::CiFailure {
            check_names: vec!["ci / rust".to_owned()],
            is_infra_flake: false,
        };
        let escalated_state = dispatch_pr_babysit_fix_round(&hub, &reg.id, &k59, &blocker, "fail")
            .await
            .expect("must escalate cleanly instead of silent error");
        assert_eq!(escalated_state.status, PrBabysitStatus::Blocked);
        assert_eq!(exec.calls.load(Ordering::SeqCst), 0);
        let cards_b = store.list_escalations().unwrap();
        assert!(cards_b.len() > cards_a.len());
    }

    #[tokio::test]
    async fn jev_dismissed_human_thread_never_opens_auto_merge_gate() {
        use axum::routing::post;

        use crate::core::jev::JevPolicy;

        let tmp = TempDir::new().unwrap();
        let branch = "swarm/run-b2-automerge";
        let (home, repo, sha) = init_test_repo(&tmp, branch);
        let (mock, gh_addr, gh_srv) = spawn_mock(sha.clone()).await;
        // Unresolved human review thread stays open on GitHub.
        mock.thread_resolved.store(false, Ordering::SeqCst);

        // Hermetic Jev mock returning high-confidence `resolved` (0.95).
        let jev_calls = Arc::new(AtomicUsize::new(0));
        let jev_calls_srv = Arc::clone(&jev_calls);
        let jev_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let jev_addr = jev_listener.local_addr().unwrap();
        let jev_app = Router::new().route(
            "/api/alpha/decisions",
            post(move || {
                let calls = Arc::clone(&jev_calls_srv);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Json(json!({
                        "id": "jev-b2-resolved",
                        "model": "typesafe/jev-1.14",
                        "answers": {
                            "pr_comment_disposition": {
                                "value": "resolved",
                                "probabilities": {
                                    "resolved": 0.95,
                                    "non_blocking_nit": 0.03,
                                    "actionable_fix": 0.01,
                                    "needs_human_answer": 0.01
                                }
                            }
                        }
                    }))
                }
            }),
        );
        let jev_srv = tokio::spawn(async move {
            let _ = axum::serve(jev_listener, jev_app).await;
        });

        set_secret(&home, "GITHUB_TOKEN", "ghp_B2AutoMergeToken123456").unwrap();
        let exec = Arc::new(CountingExec::default());
        let hub = Arc::new(SwarmHub::open(home, Arc::clone(&exec)).unwrap());
        hub.set_integration_endpoints(IntegrationEndpoints::new(
            format!("http://{gh_addr}"),
            format!("http://{gh_addr}/graphql"),
        ));
        let reg = hub.register_repo(&repo).unwrap();
        let store = AdvisorStore::open(&repo).unwrap();
        store
            .save_repo_integrations(&RepoIntegrationsConfig {
                github: Some(GitHubRepoBinding {
                    owner: "acme".into(),
                    repo: "demo".into(),
                    pr_per_swarm: true,
                    base_branch: Some("main".into()),
                    babysit_pr: PrBabysitMode::AutoMerge,
                    babysit_auto_merge: true,
                    babysit_merge_method: GitHubMergeMethod::Squash,
                    ..Default::default()
                }),
                linear: None,
            })
            .unwrap();

        let key = PrWatcherKey::new("acme", "demo", 58).unwrap();
        seed_state(&store, &key, branch, &sha, PrBabysitStatus::Watching, true);
        let mut st = store.get_pr_babysit_state(&key).unwrap().unwrap();
        st.mode = PrBabysitMode::AutoMerge;
        st.auto_merge_enabled = true;
        store.upsert_pr_babysit_state(&st).unwrap();

        let jev_client = JevDecisionClient::with_endpoint(
            JevPolicy::default(),
            Some("or-test-key-b2".to_owned()),
            format!("http://{jev_addr}/api/alpha/decisions"),
        );

        // Jev dismisses the open human thread (`resolved @ 0.95`) so no fix round runs,
        // YET the deterministic merge gate MUST still refuse unattended auto-merge!
        let after_dismissed = poll_pr_babysitter_once_with_jev(&hub, &reg.id, &key, &jev_client)
            .await
            .unwrap();
        assert_eq!(jev_calls.load(Ordering::SeqCst), 1);
        assert_eq!(exec.calls.load(Ordering::SeqCst), 0);
        assert_ne!(after_dismissed.status, PrBabysitStatus::Merged);
        assert!(
            mock.merge_payloads.lock().unwrap().is_empty(),
            "Jev dismissal must never authorize unattended auto-merge over an unresolved human thread"
        );

        // Once the human resolves the thread on GitHub, the deterministic gate allows auto-merge.
        mock.thread_resolved.store(true, Ordering::SeqCst);
        let after_resolved = poll_pr_babysitter_once_with_jev(&hub, &reg.id, &key, &jev_client)
            .await
            .unwrap();
        assert_eq!(after_resolved.status, PrBabysitStatus::Merged);
        assert_eq!(mock.merge_payloads.lock().unwrap().len(), 1);

        jev_srv.abort();
        gh_srv.abort();
    }
}
