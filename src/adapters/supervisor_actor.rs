use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::{Mutex, watch};

use crate::adapters::broker::SwarmBroker;
use crate::adapters::drivers::{ActivityEvent, TurnExecutor, TurnRequest};
use crate::adapters::provider::ProviderError;
use crate::core::board::{BoardPost, SpawnFailureAction, format_spawn_blocked_summary};
use crate::core::packs::{
    PromptInputs, compose_authoritative_specs_section, compose_wakeup_delta, compose_worker_prompt,
};
use crate::core::types::{MemberName, MemberState, RoleId, Seq};

#[path = "supervisor_turn_recovery.rs"]
mod turn_recovery;
pub(super) use turn_recovery::SpawnGuard;
use turn_recovery::{PendingRetry, TurnRecoveryPolicy, await_turn_with_idle_timeout};

#[path = "supervisor_turn_model.rs"]
mod turn_model;
pub use turn_model::resolve_member_turn_target;
use turn_model::{TurnModel, TurnTarget, member_model};

/// Default debounce window collapsing rapid back-to-back board mentions into a single turn.
const DEFAULT_MENTION_DEBOUNCE_MS: u64 = 1200;
/// Grace delay before auto-continuing a worker that ended a turn mid-task (e.g. parked on a
/// backgrounded command or after a progress `[fyi]` without `[done]` or an `@mention` handoff).
const DEFAULT_AUTO_CONTINUE_DELAY_MS: u64 = 2500;
/// Maximum consecutive auto-continuations before falling back to watchdog escalation.
const DEFAULT_MAX_AUTO_CONTINUES: u8 = 3;
/// Consecutive failed turns after which the coordinator stops re-waking itself and waits for
/// the board (a worker post or the watchdog) instead.
const MAX_COORDINATOR_SELF_WAKES: u8 = 2;

pub(super) struct ActorSpawn {
    pub(super) broker: Arc<SwarmBroker>,
    pub(super) name: MemberName,
    pub(super) role: RoleId,
    pub(super) model: String,
    pub(super) driver_override: Option<String>,
    pub(super) workspace_path: PathBuf,
    pub(super) mcp_url: String,
    pub(super) mcp_token: String,
    pub(super) initial_message: Option<String>,
    pub(super) initial_cursor: Seq,
    pub(super) fork_from: Option<MemberName>,
    pub(super) sessions: Arc<Mutex<HashMap<MemberName, String>>>,
    pub(super) shutdown_rx: watch::Receiver<bool>,
}

fn env_u64(key: &str, default: u64, max: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .map_or(default, |v| v.min(max))
}

pub(super) fn effective_mention_debounce() -> Duration {
    Duration::from_millis(env_u64(
        "SWARM_MENTION_DEBOUNCE_MS",
        DEFAULT_MENTION_DEBOUNCE_MS,
        5000,
    ))
}

fn effective_auto_continue_delay() -> Duration {
    Duration::from_millis(env_u64(
        "SWARM_AUTO_CONTINUE_DELAY_MS",
        DEFAULT_AUTO_CONTINUE_DELAY_MS,
        15_000,
    ))
}

fn effective_max_auto_continues() -> u8 {
    u8::try_from(env_u64(
        "SWARM_MAX_AUTO_CONTINUES",
        u64::from(DEFAULT_MAX_AUTO_CONTINUES),
        10,
    ))
    .unwrap_or(DEFAULT_MAX_AUTO_CONTINUES)
}

pub(super) async fn run_member_loop<E: TurnExecutor>(
    executor: Arc<E>,
    ctx: ActorSpawn,
    spawn_guard: Option<Arc<SpawnGuard>>,
) {
    run_member_loop_inner(executor, ctx, TurnRecoveryPolicy::from_env(), spawn_guard).await;
}

#[allow(
    dead_code,
    reason = "entry point used by supervisor_turn_recovery_tests"
)]
async fn run_member_loop_with_policy<E: TurnExecutor>(
    executor: Arc<E>,
    ctx: ActorSpawn,
    policy: TurnRecoveryPolicy,
) {
    run_member_loop_inner(executor, ctx, policy, None).await;
}

#[allow(
    clippy::too_many_lines,
    reason = "one actor turn loop that reads top to bottom: wake, pick model, run turn, recover"
)]
async fn run_member_loop_inner<E: TurnExecutor>(
    executor: Arc<E>,
    mut ctx: ActorSpawn,
    policy: TurnRecoveryPolicy,
    spawn_guard: Option<Arc<SpawnGuard>>,
) {
    let system_prompt = build_member_system_prompt(&ctx.broker, &ctx.name, ctx.role);
    let mut turn_model = TurnModel::new(
        ctx.broker.models_config(),
        ctx.role,
        ctx.driver_override.take(),
        ctx.model.clone(),
        member_model(&ctx.broker, &ctx.name),
    );
    let mut session_id = match &ctx.fork_from {
        Some(src) => ctx.sessions.lock().await.get(src).cloned(),
        None => None,
    };
    let mut fork_next = ctx.fork_from.is_some() && session_id.is_some();
    let mut cursor = ctx.initial_cursor;
    let mut pending_message = ctx.initial_message.take();
    let debounce = effective_mention_debounce();
    let auto_delay = effective_auto_continue_delay();
    let max_auto = effective_max_auto_continues();
    let mut auto_count: u8 = 0;
    let mut turn_retries: u8 = 0;
    let mut retry: Option<PendingRetry> = None;
    let mut coordinator_self_wakes: u8 = 0;

    loop {
        if *ctx.shutdown_rx.borrow() || spawn_guard.as_ref().is_some_and(|g| g.is_blocked()) {
            break;
        }
        let Some(user_message) = pending_message.take() else {
            let Some(msg) = wait_for_next_wakeup(
                &ctx.broker,
                &ctx.name,
                &mut cursor,
                &ctx.shutdown_rx,
                debounce,
            )
            .await
            else {
                break;
            };
            auto_count = 0;
            turn_retries = 0;
            retry = None;
            pending_message = Some(prepend_parked_brief_if_any(&ctx.broker, &ctx.name, msg));
            continue;
        };

        let (target, target_changed) = turn_model.next_turn(&ctx.broker, &ctx.name, ctx.role);
        if target_changed {
            // A session id from one provider or harness cannot be resumed on another, and the
            // old harness's warm process would otherwise stay parked in the pool.
            session_id = None;
            fork_next = false;
            executor
                .release_worker(ctx.broker.run_dir(), &ctx.name)
                .await;
        }

        let pre_turn_head_seq = ctx.broker.latest_seq().unwrap_or(Seq::ZERO);
        let (turn_res, had_activity, idle_timed_out) = execute_member_turn(
            &executor,
            &ctx,
            policy.idle_timeout,
            &target,
            &turn_model.current,
            &system_prompt,
            &user_message,
            session_id.clone(),
            fork_next,
        )
        .await;
        sync_member_cursor(&ctx.broker, &ctx.name, &mut cursor);

        match turn_res {
            Ok(outcome) => {
                if let Some(guard) = &spawn_guard {
                    guard.record_success(&ctx.name);
                }
                fork_next = false;
                turn_retries = 0;
                retry = None;
                coordinator_self_wakes = 0;
                if let Some(sid) = outcome.session_id {
                    ctx.sessions
                        .lock()
                        .await
                        .insert(ctx.name.clone(), sid.clone());
                    session_id = Some(sid);
                }
                let _ = ctx
                    .broker
                    .set_member_state(&ctx.name, MemberState::Waiting, None);
                pending_message = maybe_auto_continue(
                    &ctx,
                    pre_turn_head_seq,
                    had_activity,
                    &mut cursor,
                    auto_delay,
                    max_auto,
                    &mut auto_count,
                )
                .await;
            }
            Err(err) => {
                if let ProviderError::SpawnFailed { ref reason, .. } = err {
                    if let Some(guard) = &spawn_guard {
                        let (action, claimed) = guard.record_spawn_failure(
                            ctx.name.clone(),
                            &target.driver,
                            &target.command,
                            reason,
                        );
                        if action == SpawnFailureAction::PauseAndEscalate {
                            executor
                                .release_worker(ctx.broker.run_dir(), &ctx.name)
                                .await;
                            if let Some(snap) = claimed {
                                let summary = format_spawn_blocked_summary(&snap);
                                let details = turn_recovery::format_spawn_escalation_details(
                                    &snap,
                                    Some(&target.provider),
                                    &target.driver,
                                );
                                let _ = ctx.broker.set_member_state(
                                    &ctx.name,
                                    MemberState::Waiting,
                                    Some(summary.clone()),
                                );
                                let _ = ctx.broker.post_message(
                                    &MemberName::coordinator(),
                                    Some("main"),
                                    &format!("{summary}\n{details}"),
                                );
                                guard.signal_paused(snap);
                            } else {
                                let _ = ctx.broker.set_member_state(
                                    &ctx.name,
                                    MemberState::Waiting,
                                    Some(err.to_string()),
                                );
                            }
                            break;
                        }
                    }
                } else if let Some(guard) = &spawn_guard {
                    // Process spawned successfully before hitting a transport/quota error.
                    guard.record_success(&ctx.name);
                }
                // Did this attempt already act? Any heartbeat (tool call, streamed output, MCP
                // call) or board post since the turn began means a blind resend could repeat
                // side effects such as commits, posts or `add_worker` calls.
                let acted = had_activity || member_posted_since(&ctx, pre_turn_head_seq);
                let pending = retry.get_or_insert_with(|| PendingRetry::new(user_message));
                pending.acted |= acted;
                if let Some(delay) = policy.retry_delay(&err, idle_timed_out, turn_retries) {
                    turn_retries = turn_retries.saturating_add(1);
                    pending_message = Some(pending.message(&err));
                    if !wait_before_retry(&executor, &ctx, &err, delay, turn_retries).await {
                        break;
                    }
                    continue;
                }
                turn_retries = 0;
                let quota = matches!(err, ProviderError::QuotaExhausted { .. });
                let resend = pending.message(&err);
                if let Some(retry_msg) =
                    handle_turn_error(&executor, &ctx, &mut turn_model, err, resend).await
                {
                    // Quota failover moved `turn_model` to the next fallback (tool, model and
                    // billing). `retry` stays so a further failure still knows the original.
                    pending_message = Some(retry_msg);
                } else if ctx.name.is_coordinator()
                    && !quota
                    && coordinator_self_wakes < MAX_COORDINATOR_SELF_WAKES
                {
                    // The coordinator's own error post does not wake it, so wake it here.
                    coordinator_self_wakes += 1;
                    let original = retry.take().map(|r| r.original).unwrap_or_default();
                    pending_message = Some(turn_recovery::coordinator_error_wake(&original));
                } else {
                    retry = None;
                }
            }
        }
    }

    executor
        .release_worker(ctx.broker.run_dir(), &ctx.name)
        .await;
}

/// Whether `ctx`'s member posted to the board after `since`.
fn member_posted_since(ctx: &ActorSpawn, since: Seq) -> bool {
    ctx.broker.list_members().is_ok_and(|members| {
        members
            .iter()
            .any(|m| m.name == ctx.name && m.last_post_seq > since)
    })
}

/// Releases the failed turn's provider process and waits `delay` before the turn is retried.
/// Returns `false` when the swarm shuts down while waiting.
async fn wait_before_retry<E: TurnExecutor>(
    executor: &Arc<E>,
    ctx: &ActorSpawn,
    err: &ProviderError,
    delay: Duration,
    attempt: u8,
) -> bool {
    eprintln!(
        "[worker @{} ({})] turn failed ({err}); retrying in {delay:?} (attempt {attempt})",
        ctx.name,
        ctx.role.as_str(),
    );
    executor
        .release_worker(ctx.broker.run_dir(), &ctx.name)
        .await;
    let mut shutdown = ctx.shutdown_rx.clone();
    tokio::select! {
        _ = shutdown.changed() => false,
        () = tokio::time::sleep(delay) => true,
    }
}

async fn handle_turn_error<E: TurnExecutor>(
    executor: &Arc<E>,
    ctx: &ActorSpawn,
    turn_model: &mut TurnModel,
    err: ProviderError,
    user_message: String,
) -> Option<String> {
    executor
        .release_worker(ctx.broker.run_dir(), &ctx.name)
        .await;
    if let ProviderError::QuotaExhausted { model, .. } = err {
        return handle_quota_failover(&ctx.broker, &ctx.name, turn_model, &model)
            .map(|_| user_message);
    }
    let msg = err.to_string();
    let _ = ctx
        .broker
        .set_member_state(&ctx.name, MemberState::Waiting, Some(msg.clone()));
    let _ = ctx.broker.post_message(
        &ctx.name,
        Some("main"),
        &format!("@coordinator turn error: {msg}"),
    );
    None
}

async fn maybe_auto_continue(
    ctx: &ActorSpawn,
    pre_turn_head_seq: Seq,
    had_activity: bool,
    cursor: &mut Seq,
    delay: Duration,
    max_auto_continues: u8,
    consecutive: &mut u8,
) -> Option<String> {
    if *ctx.shutdown_rx.borrow() || *consecutive >= max_auto_continues {
        return None;
    }
    let Some(reason) =
        ctx.broker
            .diagnose_premature_park(&ctx.name, pre_turn_head_seq, had_activity)
    else {
        *consecutive = 0;
        return None;
    };

    if !delay.is_zero() {
        // About to auto-continue: keep the watchdog from nudging this member meanwhile.
        ctx.broker.record_turn_heartbeat(&ctx.name);
        let mut shutdown = ctx.shutdown_rx.clone();
        let wait_res = tokio::select! {
            _ = shutdown.changed() => return None,
            res = ctx.broker.swarm_wait(&ctx.name, *cursor, true, Some(delay)) => res,
        };
        if let Ok(posts) = wait_res
            && !posts.is_empty()
        {
            if let Some(last) = posts.last() {
                *cursor = last.seq;
            }
            *consecutive = 0;
            return Some(format_wakeup_delta_for_member(&ctx.name, &posts));
        }
    }

    if *ctx.shutdown_rx.borrow() {
        return None;
    }
    *consecutive = consecutive.saturating_add(1);
    if let Err(err) = ctx.broker.increment_premature_parks() {
        tracing::warn!(%err, member = %ctx.name, "failed to increment premature_parks telemetry");
    }
    eprintln!(
        "[worker @{} ({})] auto-continuing after premature park ({reason:?}, attempt {}/{max_auto_continues})",
        ctx.name,
        ctx.role.as_str(),
        *consecutive,
    );
    // The generic nudges tell a worker to finish its checks and commit; a scout does neither.
    Some(if ctx.role == RoleId::Scout {
        SCOUT_CONTINUATION.to_owned()
    } else {
        reason.continuation_prompt().to_owned()
    })
}

const SCOUT_CONTINUATION: &str = "Your previous turn ended without telling the coordinator your answer. If your notes are written, post `@coordinator [done] <the answer in one sentence>` and end your turn; otherwise finish reading, write them with `write_notes`, then post that line. You are read-only: do not run checks, edit files or commit.";

#[allow(
    clippy::too_many_arguments,
    reason = "executes one actor turn with explicit driver/session/prompt inputs"
)]
async fn execute_member_turn<E: TurnExecutor>(
    executor: &Arc<E>,
    ctx: &ActorSpawn,
    idle_timeout: Duration,
    target: &TurnTarget,
    current_model: &str,
    system_prompt: &str,
    user_message: &str,
    session_id: Option<String>,
    fork_session: bool,
) -> (
    Result<crate::adapters::drivers::TurnOutcome, ProviderError>,
    bool,
    bool,
) {
    let _ = ctx
        .broker
        .set_member_state(&ctx.name, MemberState::Working, None);
    ctx.broker.begin_active_turn(&ctx.name);
    let turn_started = ctx.broker.last_member_activity(&ctx.name);
    eprintln!(
        "[worker @{} ({})] starting turn (model={})",
        ctx.name,
        ctx.role.as_str(),
        current_model
    );

    let (activity_tx, mut activity_rx) = tokio::sync::mpsc::unbounded_channel::<ActivityEvent>();
    let activity_broker = Arc::clone(&ctx.broker);
    let activity_member = ctx.name.clone();
    let activity_seen = Arc::new(AtomicBool::new(false));
    let activity_seen_task = Arc::clone(&activity_seen);
    let activity_forwarder = tokio::spawn(async move {
        while let Some(ev) = activity_rx.recv().await {
            activity_seen_task.store(true, Ordering::Relaxed);
            activity_broker.emit_activity(activity_member.clone(), ev.kind, ev.summary);
        }
    });

    let req = TurnRequest {
        member: ctx.name.clone(),
        role: ctx.role,
        driver: target.driver.clone(),
        model: current_model.to_owned(),
        acp_command: target.command.clone(),
        billing: target.billing,
        cwd: ctx.workspace_path.clone(),
        run_dir: ctx.broker.run_dir().to_path_buf(),
        system_prompt: system_prompt.to_owned(),
        user_message: user_message.to_owned(),
        attachments: Vec::new(),
        mcp_url: ctx.mcp_url.clone(),
        mcp_token: ctx.mcp_token.clone(),
        resume_session_id: session_id,
        fork_session,
        read_only: is_member_read_only(ctx.role, &ctx.name),
        keep_warm: true,
        reasoning_effort: Some(target.reasoning_effort),
        activity_tx: Some(activity_tx),
    };

    let turn = executor.execute_turn(req);
    let finished = await_turn_with_idle_timeout(&ctx.broker, &ctx.name, idle_timeout, turn).await;
    let idle_timed_out = finished.is_none();
    let turn_res = finished.unwrap_or_else(|| {
        eprintln!(
            "[worker @{} ({})] turn idle for {idle_timeout:?}; ending it and tearing down the provider process",
            ctx.name,
            ctx.role.as_str(),
        );
        Err(ProviderError::Transport {
            member: ctx.name.to_string(),
            reason: format!(
                "turn produced no activity for {}s and was ended (idle timeout)",
                idle_timeout.as_secs()
            ),
        })
    });
    // Heartbeats recorded outside the driver stream (MCP tool calls) count as activity too.
    let heartbeat_seen = ctx.broker.last_member_activity(&ctx.name) > turn_started;
    ctx.broker.end_active_turn(&ctx.name);
    let _ = tokio::time::timeout(Duration::from_millis(100), activity_forwarder).await;
    (
        turn_res,
        heartbeat_seen || activity_seen.load(Ordering::Relaxed),
        idle_timed_out,
    )
}

/// Waits for the next matching board post(s) addressing `name`, collapsing rapid back-to-back
/// mentions arriving within `debounce` into a single wakeup batch.
pub(super) async fn wait_for_next_wakeup(
    broker: &SwarmBroker,
    name: &MemberName,
    cursor: &mut Seq,
    shutdown_rx: &watch::Receiver<bool>,
    debounce: Duration,
) -> Option<String> {
    let mut shutdown = shutdown_rx.clone();
    loop {
        let wake_res = tokio::select! {
            _ = shutdown.changed() => return None,
            res = broker.swarm_wait(name, *cursor, true, None) => res,
        };
        let mut posts = match wake_res {
            Ok(posts) if !posts.is_empty() => posts,
            Ok(_) => continue,
            Err(_) => return None,
        };

        if let Some(last) = posts.last() {
            *cursor = last.seq;
        }
        // Waking: keep the watchdog from nudging this member during the debounce.
        broker.record_turn_heartbeat(name);

        if !debounce.is_zero() {
            let deadline = tokio::time::Instant::now() + debounce;
            loop {
                let now = tokio::time::Instant::now();
                if now >= deadline {
                    break;
                }
                let remaining = deadline.saturating_duration_since(now);
                let more_res = tokio::select! {
                    _ = shutdown.changed() => return None,
                    res = broker.swarm_wait(name, *cursor, true, Some(remaining)) => res,
                };
                match more_res {
                    Ok(more) if !more.is_empty() => {
                        if let Some(last) = more.last() {
                            *cursor = last.seq;
                        }
                        posts.extend(more);
                    }
                    Ok(_) => break,
                    Err(_) => return None,
                }
            }
        }

        return Some(format_wakeup_delta_for_member(name, &posts));
    }
}

fn sync_member_cursor(broker: &SwarmBroker, name: &MemberName, cursor: &mut Seq) {
    if let Ok(members) = broker.list_members()
        && let Some(rec) = members.into_iter().find(|m| &m.name == name)
        && rec.last_read_seq > *cursor
    {
        *cursor = rec.last_read_seq;
    }
}

/// Moves the member to the next entry in its role's fallback list (tool, model and billing),
/// else asks the coordinator for a switch.
fn handle_quota_failover(
    broker: &SwarmBroker,
    name: &MemberName,
    turn_model: &mut TurnModel,
    model: &str,
) -> Option<String> {
    let _ = broker.set_member_state(
        name,
        MemberState::Waiting,
        Some(format!("quota exhausted on {model}")),
    );
    if let Some(next_model) = turn_model.fail_over(broker, name) {
        return Some(next_model);
    }
    let _ = broker.post_message(
        name,
        Some("main"),
        &format!("@coordinator [quota] exhausted on '{model}'; need model switch."),
    );
    None
}

pub fn build_member_system_prompt(broker: &SwarmBroker, name: &MemberName, role: RoleId) -> String {
    let cfg = broker.project_config();
    let packs = broker.packs();
    let repo = broker.repo_root();
    let proof_tier = broker.get_proof_tier().unwrap_or(cfg.project.proof_tier);
    let workflow_mode = broker.get_workflow_mode().unwrap_or_default();
    let is_council_judge = crate::core::council::is_council_judge_identity(name.as_str());
    let is_spec_challenger = crate::core::council::is_spec_challenger_name(name.as_str());
    let is_blind_reviewer = is_council_judge || is_spec_challenger;
    let persona = if is_spec_challenger {
        packs.load_spec_challenger_persona(repo)
    } else if is_council_judge {
        packs.load_council_judge_persona(repo)
    } else {
        packs.load_role_persona(repo, role)
    };
    let profiles = packs.load_profile_hints(
        repo,
        &cfg.project.domains,
        cfg.project.architecture.as_deref(),
    );
    let principles = if is_blind_reviewer {
        Vec::new()
    } else {
        packs.load_principles_for_role(repo, role, workflow_mode, proof_tier)
    };
    let jigs = if is_blind_reviewer {
        Vec::new()
    } else {
        packs.load_jig_hints(repo, &cfg.project.jigs)
    };
    let prompt = compose_worker_prompt(&PromptInputs {
        member_name: name,
        role,
        proof_tier,
        workflow_mode,
        role_persona: &persona,
        profile_hints: &profiles,
        principles: &principles,
        jig_hints: &jigs,
        brief: "",
    });
    match compose_authoritative_specs_section(name, role, &cfg.project.authoritative_specs) {
        Some(specs) => format!("{prompt}\n\n---\n\n{specs}"),
        None => prompt,
    }
}

/// Whether a member's turns run in a read-only sandbox: every scout, and every blind council
/// member ([`crate::core::council::is_blind_council_member`]) whatever its role.
pub fn is_member_read_only(role: RoleId, name: &MemberName) -> bool {
    role == RoleId::Scout || crate::core::council::is_blind_council_member(name.as_str())
}

/// Puts a parked worker's deferred first message in front of its first `wakeup`. A blind council
/// member gets its assignment only, as in [`super::worker_first_message`].
pub fn prepend_parked_brief_if_any(
    broker: &SwarmBroker,
    name: &MemberName,
    wakeup: String,
) -> String {
    let Some((brief_seq, brief)) = broker.take_parked_brief(name) else {
        return wakeup;
    };
    let first = super::member_first_message(broker, name, brief_seq, &brief);
    format!("{first}\n\n{wakeup}")
}

/// The wake-up message for `posts`, worded for `name`: a blind council member is pointed at
/// `council_submit`, everyone else at `post_message`
/// (see [`crate::core::packs::compose_wakeup_delta`]).
pub fn format_wakeup_delta_for_member(name: &MemberName, posts: &[BoardPost]) -> String {
    let lines: Vec<String> = posts
        .iter()
        .map(|post| {
            format!(
                "[{} {}] @{}: {}",
                post.seq, post.channel, post.sender, post.text
            )
        })
        .collect();
    compose_wakeup_delta(name, &lines)
}

pub(super) fn is_terminal_coordinator_done(post: &BoardPost) -> bool {
    post.sender.is_coordinator()
        && post.signals.is_done()
        && post.signals.member_mentions.is_empty()
        && !post.signals.mentions_all
}

pub(super) fn build_resume_coordinator_prompt(
    broker: &SwarmBroker,
    goal: &str,
    latest_seq: Seq,
) -> String {
    let members = broker.list_members().unwrap_or_default();
    let specs = broker.list_pdd_specs().unwrap_or_default();
    let active_members: Vec<String> = members
        .iter()
        .filter(|m| !m.name.is_coordinator() && m.state != MemberState::Killed)
        .map(|m| {
            format!(
                "- @{} ({}, ws: {})",
                m.name,
                m.role.as_str(),
                m.workspace_path
            )
        })
        .collect();
    let spec_lines: Vec<String> = specs
        .iter()
        .map(|s| {
            format!(
                "- {} (tier={:?}, locked={})",
                s.spec_id,
                s.tier,
                s.is_locked()
            )
        })
        .collect();

    format!(
        "RESUMED SWARM RUN (persisted board up to {latest_seq}).\n\n\
         Original goal:\n{}\n\n\
         Surviving parked workers (already attached on swarm_wait; @mention to wake them or add new ones if needed):\n{}\n\n\
         Persisted PDD specs:\n{}\n\n\
         Call `read_board` from `#0` to inspect completed progress, verify worktrees, and continue cleanly from where the run was interrupted without redoing finished work.",
        goal.trim(),
        if active_members.is_empty() {
            "- (none yet)".to_owned()
        } else {
            active_members.join("\n")
        },
        if spec_lines.is_empty() {
            "- (none yet)".to_owned()
        } else {
            spec_lines.join("\n")
        }
    )
}
