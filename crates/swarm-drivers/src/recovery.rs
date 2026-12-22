//! Pure failure classification and retry/failover decisions for agent turns.

use std::time::Duration;

use swarm_core::ports::{TurnOutcome, TurnStatus};
use swarm_sandbox::SandboxError;

use crate::acp_wire::is_refused_tool_error;
use crate::error::DriverError;

/// Why a turn did not complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FailureClass {
    /// The model's allowance or credits look used up.
    QuotaExhausted,
    /// Transient provider throttling (429/529, overload) that is not quota exhaustion.
    RateLimited,
    /// Any other error that may pass on a retry (stream closed, non-zero exit).
    Transient,
    /// The agent could not start (missing binary, sandbox unavailable, bad command).
    SpawnFailure,
    /// The turn hit its deadline.
    TimedOut,
    /// The caller cancelled the turn.
    Cancelled,
}

/// What to do after a failed turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryDecision {
    /// Retry on the same model after `delay`.
    Retry { delay: Duration },
    /// Move the member to the next configured model/provider.
    FailOver,
    /// Stop retrying and hand the failure to the coordinator / owner.
    Escalate,
    /// Do nothing further (the turn was cancelled on purpose).
    Abort,
}

/// Retry budget and backoff for [`RecoveryPolicy::decide`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryPolicy {
    /// Backoff before the single retry of a transient failure.
    pub retry_backoff: Duration,
    /// First backoff for a throttled turn; doubles on every further attempt.
    pub rate_limit_backoff: Duration,
    /// Throttled retries on the same model before failing over or escalating.
    pub max_rate_limit_retries: u8,
}

impl Default for RecoveryPolicy {
    fn default() -> Self {
        Self {
            retry_backoff: Duration::from_secs(2),
            rate_limit_backoff: Duration::from_secs(15),
            max_rate_limit_retries: 3,
        }
    }
}

impl RecoveryPolicy {
    /// Decides the next step for a failure that already had `attempts` retries.
    ///
    /// Quota errors back off like rate limits first, because short per-minute throttles often
    /// mention "quota" too; only when those retries are used up does the member fail over. A
    /// timed-out turn never retries: it already used its whole budget.
    pub fn decide(&self, class: FailureClass, attempts: u8) -> RecoveryDecision {
        match class {
            FailureClass::QuotaExhausted | FailureClass::RateLimited
                if attempts < self.max_rate_limit_retries =>
            {
                RecoveryDecision::Retry {
                    delay: self.rate_limit_backoff.saturating_mul(1 << attempts.min(8)),
                }
            }
            FailureClass::QuotaExhausted | FailureClass::SpawnFailure => RecoveryDecision::FailOver,
            FailureClass::Transient if attempts == 0 => RecoveryDecision::Retry {
                delay: self.retry_backoff,
            },
            FailureClass::RateLimited | FailureClass::Transient | FailureClass::TimedOut => {
                RecoveryDecision::Escalate
            }
            FailureClass::Cancelled => RecoveryDecision::Abort,
        }
    }
}

/// Classifies a turn result; `None` means the turn completed.
pub fn classify_turn_failure(result: &Result<TurnOutcome, DriverError>) -> Option<FailureClass> {
    match result {
        Ok(outcome) => classify_status(&outcome.status),
        Err(err) => Some(classify_error(err)),
    }
}

fn classify_status(status: &TurnStatus) -> Option<FailureClass> {
    match status {
        TurnStatus::Completed => None,
        TurnStatus::QuotaExhausted => Some(FailureClass::QuotaExhausted),
        TurnStatus::TimedOut | TurnStatus::Stalled => Some(FailureClass::TimedOut),
        TurnStatus::Cancelled => Some(FailureClass::Cancelled),
        TurnStatus::Failed(reason) => Some(classify_text(reason)),
    }
}

pub(crate) fn classify_error(err: &DriverError) -> FailureClass {
    match err {
        DriverError::SpawnFailed(_)
        | DriverError::Sandbox(
            SandboxError::ExecutableNotFound(_)
            | SandboxError::InvalidPolicy(_)
            | SandboxError::SandboxUnavailable(_)
            | SandboxError::SpawnFailed(_),
        ) => FailureClass::SpawnFailure,
        DriverError::Protocol(reason) => classify_text(reason),
        DriverError::Io(io) | DriverError::Sandbox(SandboxError::Io(io)) => {
            classify_text(&io.to_string())
        }
    }
}

fn classify_text(reason: &str) -> FailureClass {
    if is_refused_tool_error(reason) {
        FailureClass::Transient
    } else if looks_like_quota_error(reason) {
        FailureClass::QuotaExhausted
    } else if looks_like_rate_limit(reason) {
        FailureClass::RateLimited
    } else {
        FailureClass::Transient
    }
}

/// True when `lower` contains `"quota"` as a standalone word or underscore/hyphen-delimited
/// token, excluding camelCase or field-name identifiers like `quotaProject=`, `quota_project=`,
/// `quota-project`, `quotaUser=`, `quota_user`, or `quota-user`.
fn has_quota_token(lower: &str) -> bool {
    const NEEDLE: &str = "quota";
    let bytes = lower.as_bytes();
    for (start, _) in lower.match_indices(NEEDLE) {
        let end = start + NEEDLE.len();
        if start
            .checked_sub(1)
            .and_then(|i| bytes.get(i))
            .is_some_and(u8::is_ascii_alphanumeric)
        {
            continue;
        }
        let after = bytes.get(end);
        if after.is_some_and(u8::is_ascii_alphanumeric) {
            continue;
        }
        if matches!(after, Some(b'_' | b'-')) {
            let suffix = bytes
                .get(end + 1..)
                .and_then(|rest| rest.split(|b| !b.is_ascii_alphanumeric()).next());
            if matches!(suffix, Some(b"project" | b"user")) {
                continue;
            }
        }
        return true;
    }
    false
}

/// True when provider text reports an exhausted quota, credit balance or usage limit.
pub fn looks_like_quota_error(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    has_quota_token(&lower) || lower.contains("credit balance") || lower.contains("usage limit")
}

/// Longest reply that can be "nothing but" a provider's quota notice.
const QUOTA_REPLY_MAX_BYTES: usize = 400;
/// The exhaustion phrase must start this close to the top: a notice opens with it.
const QUOTA_PHRASE_WITHIN: usize = 24;

/// True when a turn's whole reply is a provider's quota notice, sent with a clean exit: Gemini's
/// `⚠ Individual quota reached. Please upgrade your subscription… Resets in 6h18m17s.`, Claude
/// CLI's `Claude AI usage limit reached|1741234567`, `5-hour limit reached ∙ resets 3pm`,
/// `Weekly limit reached`, `Out of extra usage`. Short, no JSON or code, opening with an
/// exhaustion phrase, and then either nothing more (a bare notice, or `|<reset epoch>`) or a
/// provider hint (reset, upgrade, billing). A reply that only mentions quotas further in, goes
/// on past the phrase without a hint, or is long or JSON, is real work. The engine separately
/// ignores this heuristic for a turn that made an accepted submission.
/// ponytail: wording heuristic for drivers with no structured quota signal; a short prose reply
/// that opens with "quota exceeded … try again" would still match.
pub fn looks_like_quota_reply(text: &str) -> bool {
    if text.contains(['{', '`']) {
        return false;
    }
    let text = text
        .trim_start_matches(|c: char| !c.is_alphanumeric())
        .trim_end();
    if text.is_empty() || text.len() > QUOTA_REPLY_MAX_BYTES {
        return false;
    }
    let lower = text.to_lowercase();
    let Some(rest) = [
        "quota reached",
        "quota exceeded",
        "quota exhausted",
        "exceeded your current quota",
        "usage limit reached",
        "hit your usage limit",
        "reached your usage limit",
        "credit balance is too low",
        "hour limit reached",
        "weekly limit reached",
        "out of extra usage",
    ]
    .iter()
    .find_map(|p| {
        let at = lower.find(p).filter(|at| *at <= QUOTA_PHRASE_WITHIN)?;
        lower.get(at + p.len()..)
    }) else {
        return false;
    };
    let bare = rest
        .trim_matches(|c: char| !c.is_alphanumeric())
        .chars()
        .all(|c| c.is_ascii_digit());
    bare || ["upgrade", "reset", "try again", "billing", "subscription"]
        .iter()
        .any(|p| lower.contains(p))
}

/// True when provider text reports transient throttling that is not quota exhaustion.
///
/// A bare `429`/`529` counts only in an HTTP or status context (`HTTP 429`, `status: 529`,
/// `529 Overloaded`), so `builder-429` or `src/foo.rs:429` does not.
pub fn looks_like_rate_limit(text: &str) -> bool {
    if looks_like_quota_error(text) {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    let tokens: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    let has_status_code = tokens.iter().enumerate().any(|(i, code)| {
        if !matches!(*code, "429" | "529") {
            return false;
        }
        // Skip an HTTP version (`HTTP/1.1 429`) back to the word before the code.
        let before = tokens
            .get(..i)
            .unwrap_or_default()
            .iter()
            .rev()
            .find(|t| !matches!(**t, "0" | "1" | "2" | "3"));
        before.is_some_and(|t| matches!(*t, "http" | "status" | "code" | "error" | "statuscode"))
            || tokens.get(i + 1) == Some(&"overloaded")
    });
    has_status_code
        || [
            "rate limit",
            "rate_limit",
            "rate-limit",
            "too many requests",
            "resource_exhausted",
            "overloaded_error",
            "is overloaded",
            "is currently overloaded",
        ]
        .iter()
        .any(|needle| lower.contains(needle))
}
