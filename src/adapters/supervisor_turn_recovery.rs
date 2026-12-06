//! Turn-level recovery for worker actors: an idle timeout that ends hung provider turns, and
//! bounded retries for transient turn errors before the coordinator is asked to step in.

use std::time::{Duration, Instant};

use crate::adapters::broker::SwarmBroker;
use crate::adapters::drivers::{looks_like_quota_error, looks_like_rate_limit};
use crate::adapters::provider::ProviderError;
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

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "unit tests assert invariants directly"
)]
#[path = "supervisor_turn_recovery_tests.rs"]
mod tests;
