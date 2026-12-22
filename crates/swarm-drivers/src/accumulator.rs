//! Outcome accumulator fed by every driver wire parser.

use std::collections::BTreeSet;

use swarm_core::ports::{DETAIL_OUTPUT_BYTES, TurnOutcome, TurnStatus, tail};
use swarm_core::types::UsageMetrics;

use crate::acp_wire::{REFUSED_TOOL_ERROR_PREFIX, is_refused_tool_error};
use crate::recovery::{looks_like_quota_error, looks_like_quota_reply};

/// Maximum UTF-8 bytes stored per refused tool excerpt.
const MAX_REFUSED_TOOL_BYTES: usize = 160;
/// Maximum number of refused tool entries recorded on a single turn.
const MAX_REFUSED_TOOLS: usize = 16;

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Everything a wire parser learns about one turn.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TurnAccumulator {
    pub session_id: Option<String>,
    /// Final assistant text (replaced by complete messages, appended to by deltas).
    pub text: String,
    pub usage: UsageMetrics,
    /// Provider-reported error for this turn.
    pub error: Option<String>,
    /// The provider flagged quota or usage-limit exhaustion explicitly.
    pub quota: bool,
    /// A terminal error event (or a crash) ended the turn: it fails the turn even after text.
    pub failed: bool,
    /// The protocol signalled the end of the turn.
    pub done: bool,
    /// Active named tool calls currently in flight on this turn.
    pub active_tools: BTreeSet<String>,
    /// Active unnamed tool calls currently in flight on this turn.
    pub anon_tools: usize,
    /// Tool calls whose permission requests were denied during this turn.
    pub refused_tools: Vec<String>,
}

impl TurnAccumulator {
    /// A fresh accumulator that keeps `session_id` unless the agent reports another one.
    pub fn resuming(session_id: Option<&str>) -> Self {
        Self {
            session_id: session_id.map(str::to_owned),
            ..Self::default()
        }
    }

    /// Notes that a tool call began executing (counts as activity while in flight).
    pub fn tool_started(&mut self, id: Option<&str>) {
        match id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(id) => {
                self.active_tools.insert(id.to_owned());
            }
            None => {
                self.anon_tools = self.anon_tools.saturating_add(1);
            }
        }
    }

    /// Notes that a tool call finished executing.
    pub fn tool_finished(&mut self, id: Option<&str>) {
        match id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(id) => {
                if !self.active_tools.remove(id) {
                    self.anon_tools = self.anon_tools.saturating_sub(1);
                }
            }
            None => {
                if self.anon_tools > 0 {
                    self.anon_tools -= 1;
                } else {
                    self.active_tools.clear();
                }
            }
        }
    }

    /// Clears all in-flight tool tracking (on turn completion or next non-tool message).
    pub fn clear_tools(&mut self) {
        self.active_tools.clear();
        self.anon_tools = 0;
    }

    /// Number of tool calls currently executing.
    pub fn tools_in_flight(&self) -> usize {
        self.active_tools.len().saturating_add(self.anon_tools)
    }

    /// Records a tool call whose permission request was denied during this turn.
    pub fn record_refused_tool(&mut self, kind: Option<&str>, title: Option<&str>) {
        if self.refused_tools.len() >= MAX_REFUSED_TOOLS {
            return;
        }
        let clean = |v: Option<&str>| -> Option<String> {
            let s: String = v?
                .chars()
                .map(|c| if matches!(c, '\r' | '\n') { ' ' } else { c })
                .collect();
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        };
        let label = match (clean(kind), clean(title)) {
            (Some(k), Some(t)) => format!("{k}: {t}"),
            (None, Some(t)) => t,
            (Some(k), None) => k,
            (None, None) => "unknown".to_owned(),
        };
        let bounded = truncate_utf8(&label, MAX_REFUSED_TOOL_BYTES)
            .trim_end()
            .to_owned();
        self.refused_tools.push(bounded);
    }

    /// Records a provider error, noting quota exhaustion from its text.
    pub fn record_error(&mut self, message: &str) {
        let message = message.trim();
        if message.is_empty() {
            return;
        }
        self.quota |= !is_refused_tool_error(message) && looks_like_quota_error(message);
        self.error = Some(message.to_owned());
    }

    /// Records the error that ended the turn (a protocol's terminal error event, or the worker
    /// breaking). Unlike a recovered mid-turn error it decides the status even after text; the
    /// text seen before it is kept for the step record.
    pub fn record_failure(&mut self, message: &str) {
        self.record_error(message);
        self.failed = true;
    }

    /// Final classification, the one place every driver's turn status is decided. A turn fails
    /// when its process failed or a terminal error ended it ([`Self::record_failure`]); a
    /// recovered error (reconnects) fails it only when it left no text. A reply that is nothing
    /// but a provider's quota notice is quota exhaustion however the process ended. A quota turn
    /// without text keeps the provider's message as its text (the evidence); a turn that already
    /// printed text keeps that text and carries the bounded provider error on `TurnOutcome::error`.
    pub fn finish(mut self, exit_ok: bool, stderr: &str) -> TurnOutcome {
        let failed = !exit_ok || self.failed;
        let failed_or_empty = failed || self.text.trim().is_empty();
        let detail = self
            .error
            .clone()
            .filter(|e| !e.trim().is_empty())
            .unwrap_or_else(|| stderr.trim().to_owned());
        // The text is the quota evidence only when no error says what went wrong: kept text
        // before a terminal error is work, even when it mentions quotas. Refused-tool abort
        // reasons may quote command titles containing "quota" or "429" and must never
        // classify as quota exhaustion.
        let refused_error = is_refused_tool_error(&detail);
        let quota = !refused_error
            && failed_or_empty
            && (self.quota
                || looks_like_quota_error(&detail)
                || (self.error.is_none() && looks_like_quota_error(&self.text)));
        let status = if quota || looks_like_quota_reply(&self.text) {
            if self.text.trim().is_empty() {
                self.text.clone_from(&detail);
            }
            if !detail.is_empty() {
                self.error = Some(detail);
            } else if self.error.is_none() && !self.text.trim().is_empty() {
                self.error = Some(self.text.trim().to_owned());
            }
            TurnStatus::QuotaExhausted
        } else if failed || (failed_or_empty && self.error.is_some()) {
            let reason = if detail.is_empty() {
                "agent exited with a failure status".to_owned()
            } else {
                detail
            };
            self.error = Some(reason.clone());
            TurnStatus::Failed(reason)
        } else if exit_ok
            && !self.failed
            && self.text.trim().is_empty()
            && !self.refused_tools.is_empty()
        {
            let reason = format!(
                "{REFUSED_TOOL_ERROR_PREFIX}{}",
                self.refused_tools.join(", ")
            );
            self.error = Some(reason.clone());
            TurnStatus::Failed(reason)
        } else {
            self.error = None;
            TurnStatus::Completed
        };
        self.into_outcome(status)
    }

    /// An outcome with an explicit status (timeout, cancellation, refusal).
    pub fn into_outcome(self, status: TurnStatus) -> TurnOutcome {
        let error = match &status {
            TurnStatus::Completed => None,
            TurnStatus::Failed(reason) => self
                .error
                .as_deref()
                .map(str::trim)
                .filter(|e| !e.is_empty())
                .or_else(|| Some(reason.trim()).filter(|e| !e.is_empty()))
                .map(|e| tail(e, DETAIL_OUTPUT_BYTES).to_owned()),
            _ => self
                .error
                .as_deref()
                .map(str::trim)
                .filter(|e| !e.is_empty())
                .map(|e| tail(e, DETAIL_OUTPUT_BYTES).to_owned()),
        };
        TurnOutcome {
            session_id: self.session_id,
            final_text: self.text.trim().to_owned(),
            status,
            usage: self.usage,
            error,
        }
    }
}
