//! Turn-level recovery for worker actors: an idle timeout that ends hung provider turns, and
//! bounded retries for transient turn errors before the coordinator is asked to step in.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::watch;

use crate::adapters::broker::SwarmBroker;
use crate::adapters::drivers::{looks_like_quota_error, looks_like_rate_limit};
use crate::adapters::provider::ProviderError;
use crate::adapters::providers::{find_provider_binary, spawn_preflight_fix_hint};
use crate::core::board::{SpawnFailureAction, SpawnFailureSnapshot, SpawnFailureTracker};
use crate::core::providers::ProviderId;
use crate::core::types::MemberName;

/// A turn that produces no activity heartbeat for this long is treated as hung. Drivers only
/// report activity when a tool call starts or the model streams text, so a tool that runs
/// silently (a cold `cargo build` plus the full test gate in this repo, several minutes) must fit
/// inside it with plenty of headroom; 20 minutes is about twice the slowest silent command we
/// have seen and still frees a hung worker well before a human would notice.
const DEFAULT_TURN_IDLE_TIMEOUT_SECS: u64 = 20 * 60;
/// Backoff before retrying a turn that failed with a non-throttling error.
const DEFAULT_TURN_RETRY_BACKOFF: Duration = Duration::from_secs(2);
/// First backoff before retrying a rate-limited turn; doubles on every further attempt.
const DEFAULT_RATE_LIMIT_BACKOFF: Duration = Duration::from_secs(15);
/// Rate-limited attempts on the same model before escalating to the coordinator.
const DEFAULT_MAX_RATE_LIMIT_RETRIES: u8 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TurnRecoveryPolicy {
    pub(super) idle_timeout: Duration,
    pub(super) retry_backoff: Duration,
    pub(super) rate_limit_backoff: Duration,
    pub(super) max_rate_limit_retries: u8,
}

impl TurnRecoveryPolicy {
    /// Production policy; `SWARM_TURN_IDLE_TIMEOUT_SECS` overrides the idle timeout
    /// (`0` disables it).
    pub(super) fn from_env() -> Self {
        let idle_secs = std::env::var("SWARM_TURN_IDLE_TIMEOUT_SECS")
            .ok()
            .and_then(|raw| raw.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_TURN_IDLE_TIMEOUT_SECS);
        Self {
            idle_timeout: Duration::from_secs(idle_secs),
            retry_backoff: DEFAULT_TURN_RETRY_BACKOFF,
            rate_limit_backoff: DEFAULT_RATE_LIMIT_BACKOFF,
            max_rate_limit_retries: DEFAULT_MAX_RATE_LIMIT_RETRIES,
        }
    }

    /// How long to wait before retrying a failed turn on the same model, or `None` to escalate.
    ///
    /// `attempts` is how many retries this turn already had. A quota error backs off like a rate
    /// limit, since a short throttle often says "quota" too; only when those retries are used up
    /// does it fail over to the next model. An idle timeout never retries: the turn already sat
    /// silent for the whole timeout, so the coordinator should decide what to do next.
    pub(super) fn retry_delay(
        &self,
        err: &ProviderError,
        idle_timed_out: bool,
        attempts: u8,
    ) -> Option<Duration> {
        // Classify on the provider's own reason, not the formatted error, which names the member.
        // A spawn failure (missing binary, bad auth) is never throttling.
        let throttled = match err {
            _ if idle_timed_out => return None,
            ProviderError::QuotaExhausted { .. } => true,
            ProviderError::SpawnFailed { .. } => false,
            // A driver that lost its stream reports a quota 429 from stderr as a transport error.
            ProviderError::Transport { reason, .. } => {
                looks_like_rate_limit(reason) || looks_like_quota_error(reason)
            }
        };
        if throttled {
            return (attempts < self.max_rate_limit_retries)
                .then(|| self.rate_limit_backoff.saturating_mul(1 << attempts.min(8)));
        }
        (attempts == 0).then_some(self.retry_backoff)
    }
}

/// A failed turn that is about to be retried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PendingRetry {
    /// The message the first failed attempt was given.
    pub(super) original: String,
    /// Whether any failed attempt showed signs of having acted (heartbeat or board post).
    pub(super) acted: bool,
}

impl PendingRetry {
    pub(super) fn new(original: String) -> Self {
        Self {
            original,
            acted: false,
        }
    }

    /// The message for the next attempt: the original unchanged when no attempt acted, else a
    /// recovery message so finished steps (commits, posts, added workers) are not repeated. The
    /// original always follows for reference: whether the retry resumes the old session is only
    /// known once it runs (a resume can fall back to a new session, or the model can change).
    pub(super) fn message(&self, err: &ProviderError) -> String {
        if !self.acted {
            return self.original.clone();
        }
        format!(
            "Your previous attempt at this turn was interrupted by an error after it had already \
             done some work (tool calls or board posts). Error: {err}\n\n\
             Before doing anything else, find out what was already done: read the board \
             (`read_board`) for your own posts, and inspect your worktree with `git status` and \
             `git log`. Then continue from where you stopped. Do not repeat finished steps: no \
             duplicate commits, board posts, or `add_worker` calls.\n\n\
             For reference, the message you were working on was:\n\n{}",
            self.original
        )
    }
}

/// Wakes the coordinator after its own turn failed and was escalated: its error post comes from
/// itself, and a member is never woken by its own posts.
pub(super) fn coordinator_error_wake(original: &str) -> String {
    const WAKE: &str = "Your previous turn ended with an error (see your `turn error` post on the \
                        board). It may have done part of its work. Read the board (`read_board`) \
                        to see where things stand, then continue coordinating from there without \
                        repeating finished steps such as adding or briefing workers again.";
    // A failed self-wake turn hands its own wake text back here; wrap the original only once.
    if original.starts_with(WAKE) {
        return original.to_owned();
    }
    let mut msg = WAKE.to_owned();
    if !original.trim().is_empty() {
        msg.push_str("\n\nFor reference, the message that turn was handling:\n\n");
        msg.push_str(original);
    }
    msg
}

/// Drives `turn` to completion unless `member` goes `idle_timeout` without starting a turn or
/// emitting an activity heartbeat, in which case the turn future is dropped (which kills its
/// provider process) and `None` is returned. A zero timeout disables the check.
pub(super) async fn await_turn_with_idle_timeout<F: Future>(
    broker: &SwarmBroker,
    member: &MemberName,
    idle_timeout: Duration,
    turn: F,
) -> Option<F::Output> {
    if idle_timeout.is_zero() {
        return Some(turn.await);
    }
    let started = Instant::now();
    let last_activity = || {
        broker
            .last_member_activity(member)
            .map_or(started, |seen| seen.max(started))
    };
    tokio::pin!(turn);
    loop {
        // A timeout too large to represent (a huge `SWARM_TURN_IDLE_TIMEOUT_SECS`) never fires.
        let Some(deadline) = last_activity().checked_add(idle_timeout) else {
            return Some(turn.await);
        };
        if Instant::now() >= deadline {
            return None;
        }
        tokio::select! {
            out = &mut turn => return Some(out),
            () = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {}
        }
    }
}

/// Run-wide 3-strike spawn-failure guard shared across all member actors in a supervisor run.
pub(in crate::adapters::supervisor) struct SpawnGuard {
    tracker: Mutex<SpawnFailureTracker>,
    pause_tx: watch::Sender<Option<SpawnFailureSnapshot>>,
}

impl SpawnGuard {
    pub(in crate::adapters::supervisor) fn new()
    -> (Arc<Self>, watch::Receiver<Option<SpawnFailureSnapshot>>) {
        let (pause_tx, pause_rx) = watch::channel(None);
        (
            Arc::new(Self {
                tracker: Mutex::new(SpawnFailureTracker::with_default_threshold()),
                pause_tx,
            }),
            pause_rx,
        )
    }

    pub(super) fn record_success(&self, member: &MemberName) {
        if let Ok(mut tracker) = self.tracker.lock() {
            tracker.record_success(member);
        }
    }

    pub(super) fn is_blocked(&self) -> bool {
        self.tracker
            .lock()
            .is_ok_and(|tracker| tracker.is_blocked())
    }

    pub(super) fn record_spawn_failure(
        &self,
        member: MemberName,
        driver: &str,
        command: &[String],
        reason: &str,
    ) -> (SpawnFailureAction, Option<SpawnFailureSnapshot>) {
        let (program_path, error) = extract_spawn_failure_details(reason, driver, command);
        match self.tracker.lock() {
            Ok(mut tracker) => {
                let action = tracker.record_spawn_failure(member, program_path, error);
                let claimed = if action == SpawnFailureAction::PauseAndEscalate {
                    tracker.claim_escalation_once()
                } else {
                    None
                };
                (action, claimed)
            }
            Err(_) => (SpawnFailureAction::Retryable, None),
        }
    }

    pub(super) fn signal_paused(&self, snapshot: SpawnFailureSnapshot) {
        let _ = self.pause_tx.send(Some(snapshot));
    }
}

/// Extracts `(resolved_program_path, clean_error)` from a `ProviderError::SpawnFailed` reason.
pub(super) fn extract_spawn_failure_details(
    reason: &str,
    driver: &str,
    command: &[String],
) -> (String, String) {
    let trimmed = reason.trim();
    if let Some(idx) = trimmed.find("(resolved: ") {
        let after = &trimmed[idx + "(resolved: ".len()..];
        if let Some(end) = after.find("): ").or_else(|| after.rfind(')')) {
            let path = after[..end].trim();
            if !path.is_empty() {
                let err_tail = after[end + 1..]
                    .trim()
                    .strip_prefix(':')
                    .map_or(trimmed, str::trim);
                let err = if err_tail.is_empty() {
                    trimmed
                } else {
                    err_tail
                };
                return (path.to_owned(), err.to_owned());
            }
        }
    }
    if let Some((_, after_spawn)) = trimmed.split_once("failed to spawn ")
        && let Some(start) = after_spawn.find('`')
        && let Some(end_rel) = after_spawn[start + 1..].find('`')
    {
        let prog = after_spawn[start + 1..start + 1 + end_rel].trim();
        if !prog.is_empty() {
            let resolved = find_provider_binary(prog, &[])
                .map_or_else(|| prog.to_owned(), |p| p.display().to_string());
            let err_tail = after_spawn[start + 1 + end_rel + 1..]
                .trim()
                .strip_prefix(':')
                .map_or(trimmed, str::trim);
            let err = if err_tail.is_empty() {
                trimmed
            } else {
                err_tail
            };
            return (resolved, err.to_owned());
        }
    }
    let fallback_program = command
        .first()
        .filter(|c| !c.trim().is_empty())
        .cloned()
        .or_else(|| find_provider_binary(driver, &[]).map(|p| p.display().to_string()))
        .unwrap_or_else(|| driver.to_owned());
    (fallback_program, trimmed.to_owned())
}

fn provider_id_for_driver(driver: &str) -> ProviderId {
    match driver.to_ascii_lowercase().as_str() {
        "claude" => ProviderId::Claude,
        "codex" => ProviderId::Codex,
        "pi" => ProviderId::Pi,
        "omp" => ProviderId::Omp,
        "opencode" => ProviderId::Opencode,
        _ => ProviderId::Antigravity,
    }
}

pub(super) fn format_spawn_escalation_details(
    snapshot: &SpawnFailureSnapshot,
    driver: &str,
) -> String {
    let hint = spawn_preflight_fix_hint(
        provider_id_for_driver(driver),
        Path::new(&snapshot.program_path),
        &snapshot.error,
    );
    format!(
        "Member: {}\nConsecutive spawn failures: {}\nResolved executable: {}\nError: {}\nSuggested fix: {}",
        snapshot.member, snapshot.failures, snapshot.program_path, snapshot.error, hint
    )
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "unit tests assert invariants directly"
)]
#[path = "supervisor_turn_recovery_tests.rs"]
mod tests;
