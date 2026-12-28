//! One driver call of a turn under its limits, its record (usage, member row, step id), and
//! the report of a turn that ended without a reply. The scheduler decides what a failed turn
//! means (`SchedulerEvent::TurnFailed`).

use std::fmt::Write as _;
use std::time::Duration;

use serde::de::DeserializeOwned;
use swarm_core::ports::{Fault, TurnOutcome, TurnStatus, tail};
use swarm_core::scheduler::{SchedulerAction, SchedulerEvent};
use swarm_core::types::{MemberRecord, MemberState, UsageMetrics, VerifierLens};
use swarm_drivers::DriverError;
use swarm_drivers::acp_wire::{REFUSED_TOOL_ERROR_PREFIX, is_refused_tool_error};
use swarm_store::{MemberSessionRow, TurnUsageRow};
use tokio::sync::oneshot;

use crate::context::{Msg, RunCtx};
use crate::error::EngineError;
use crate::model_router::ModelChoice;
use crate::prompts::parse_reply;
use crate::supervisor::TurnSpec;
use crate::time::{now_utc, short_uuid};
use crate::verdict_salvage::try_salvage_verifier_outcome;

/// Parsed reply of a turn together with its step record id.
#[derive(Debug, Clone)]
pub(crate) struct ParsedTurn<T> {
    pub value: T,
    pub step: String,
}

/// Bytes of a turn's final text kept in its record (the tail: the report ends there).
const TURN_TEXT_BYTES: usize = 32 * 1024;
/// Bytes of a failed turn's text or error quoted in its report.
const REPORT_TEXT_BYTES: usize = 4 * 1024;

impl RunCtx {
    /// While paused, hands `action` to the run loop to park durably in `RunSnapshot::held` so
    /// this task exits `inflight` instead of sitting idle behind a wait. Returns `true` when the
    /// caller should exit (run paused and action parked, or run terminal/closed).
    pub(crate) async fn park_if_paused(&self, action: &SchedulerAction) -> bool {
        let (reply, parked) = oneshot::channel();
        let msg = Msg::ParkIfPaused {
            action: action.clone(),
            reply,
        };
        if self.tx.send(msg).is_err() {
            return true;
        }
        parked.await.unwrap_or(true)
    }

    /// Configured time limit for `lens`.
    pub(crate) fn turn_timeout_for(&self, lens: Option<VerifierLens>) -> Duration {
        let (opts, budget) = (&self.shared.opts, &self.config.budget);
        if lens == Some(VerifierLens::BlindJudge) {
            minutes(budget.judge_turn_timeout_minutes).unwrap_or(opts.judge_turn_timeout)
        } else {
            minutes(budget.turn_timeout_minutes).unwrap_or(opts.turn_timeout)
        }
    }

    /// One driver call with the member's MCP config, the role's time limit and the
    /// inactivity watchdog. The backstop timer runs inside
    /// `LiveDriverExecutor::run` after the concurrency slot is acquired, so a queued turn
    /// never times out before it starts.
    pub(crate) async fn attempt(
        &self,
        spec: &TurnSpec,
        record: &mut MemberRecord,
        choice: &ModelChoice,
    ) -> Result<TurnOutcome, DriverError> {
        let request = match self.prepare(spec, record, choice).await {
            Ok(r) => r,
            Err(err) => return Err(DriverError::SpawnFailed(err.to_string())),
        };
        self.mcp.begin_turn(&spec.member);
        let timeout = self.turn_timeout_for(spec.lens);
        self.shared
            .driver
            .execute_turn(&request, timeout, self.cancel.subscribe())
            .await
    }

    /// [`Self::run_turn`] and parse its reply as `T`, returning the parsed value and step id
    /// (after one corrective retry on parse error). A second unusable reply is reported as a
    /// failed turn.
    pub(crate) async fn run_turn_parsed_reply<T: DeserializeOwned>(
        &self,
        spec: &TurnSpec,
        validate: impl Fn(&T) -> Result<(), EngineError>,
    ) -> Result<Option<ParsedTurn<T>>, EngineError> {
        // A malformed reply, an empty delivery and a refused tool share one correction.
        let mut corrected = false;
        let mut retry = None;
        loop {
            let Some(reply) = self
                .run_turn_with_correction(retry.as_ref().unwrap_or(spec), &mut corrected)
                .await?
            else {
                return Ok(None);
            };
            match parse_reply(reply.submission.as_ref(), &reply.text).and_then(|value| {
                validate(&value)?;
                Ok(value)
            }) {
                Ok(value) => {
                    return Ok(Some(ParsedTurn {
                        value,
                        step: reply.step,
                    }));
                }
                Err(err) if !corrected => {
                    corrected = true;
                    let mut next = spec.clone();
                    let _ = write!(
                        next.brief,
                        "\n\n## Your previous reply was rejected\n{err}\nAnswer again, exactly as the reply contract below says.\n"
                    );
                    retry = Some(next);
                }
                Err(err) => {
                    let record = self.store.get_member(&spec.member).await?;
                    let model = record.map_or_else(String::new, |r| {
                        format!("{}/{}", r.record.provider, r.record.model)
                    });
                    let reason = format!("the reply did not follow the reply contract: {err}");
                    self.report_failed_reply(spec, model, reply.step, &reason, &reply.text);
                    return Ok(None);
                }
            }
        }
    }

    /// Convenience wrapper over [`Self::run_turn_parsed_reply`] returning only the parsed value.
    pub(crate) async fn run_turn_parsed<T: DeserializeOwned>(
        &self,
        spec: &TurnSpec,
    ) -> Result<Option<T>, EngineError> {
        Ok(self
            .run_turn_parsed_reply(spec, |_| Ok(()))
            .await?
            .map(|p| p.value))
    }

    /// Rescues an accepted MCP submission or salvages a verifier verdict from a stalled/timed-out
    /// turn before accounting and failure classification.
    pub(crate) fn rescue_or_salvage(
        &self,
        spec: &TurnSpec,
        result: &mut Result<TurnOutcome, DriverError>,
        has_submission: bool,
        elapsed_ms: u64,
    ) {
        if has_submission {
            rescue_accepted_submission(result, *self.cancel.borrow(), elapsed_ms);
        } else if let Some(salvaged) =
            try_salvage_verifier_outcome(spec.role, spec.lens, result, elapsed_ms)
        {
            tracing::warn!(
                run = %self.run_id,
                member = %spec.member,
                tag = salvaged.tag,
                note = %salvaged.note,
                "salvaged verifier verdict after stall/timeout"
            );
        }
    }

    /// Hands a turn that ended without a reply (retries spent) to the scheduler, quoting the
    /// provider error and text of its step record; the card re-runs `spec.step`.
    pub(crate) fn report_turn_failure(
        &self,
        spec: &TurnSpec,
        record: &MemberRecord,
        step: String,
        result: &Result<TurnOutcome, DriverError>,
    ) {
        let (status, error) = format_turn_failure_error(spec.lens, &step, result);
        let model = format!("{}/{}", record.provider, record.model);
        self.send_turn_failed(spec, model, step, status, error);
    }

    /// A completed turn whose reply is unusable (`reason`): reported like a failed turn.
    pub(crate) fn report_failed_reply(
        &self,
        spec: &TurnSpec,
        model: String,
        step: String,
        reason: &str,
        text: &str,
    ) {
        let trimmed = text.trim();
        let bounded = tail(trimmed, REPORT_TEXT_BYTES);
        let mut error = format!("{reason}\n--- reply ---\n{bounded}");
        if spec.lens == Some(VerifierLens::BlindJudge) && !trimmed.is_empty() {
            append_unparsed_judge_warning(&mut error, &step);
        }
        let status = TurnStatus::Failed(reason.to_owned());
        self.send_turn_failed(spec, model, step, status, error);
    }

    fn send_turn_failed(
        &self,
        spec: &TurnSpec,
        model: String,
        step: String,
        status: TurnStatus,
        error: String,
    ) {
        self.send(SchedulerEvent::TurnFailed {
            member: spec.member.clone(),
            step,
            model,
            status,
            error,
            rerun: spec.step.clone(),
        });
    }

    /// Records the attempt and asks the loop whether to act on it: its step id (`turn-N`), or
    /// `None` when parked.
    pub(crate) async fn account(
        &self,
        spec: &TurnSpec,
        record: &mut MemberRecord,
        result: &Result<TurnOutcome, DriverError>,
        usage: UsageMetrics,
    ) -> Result<Option<String>, EngineError> {
        let previous_session_id = record.session_id.clone();
        // An attempt the machine or provider broke did no work: it does not use up the
        // member's turn budget (its cost is still counted, and retries are bounded by
        // `RecoveryPolicy`).
        let broken = match result {
            Ok(o) => o.status.fault() == Some(Fault::Environment),
            Err(_) => true,
        };
        if !broken {
            record.turns_used = record.turns_used.saturating_add(1);
        }
        record.state = MemberState::Waiting;
        // Blind turns run stateless without session persistence, so never keep a session handle.
        if spec.blinded {
            record.session_id = None;
        } else if let Ok(outcome) = result
            && outcome.session_id.is_some()
        {
            record.session_id.clone_from(&outcome.session_id);
        }
        let existing = self.store.get_member(&spec.member).await?;
        let prev_cost = existing.as_ref().map_or(0.0, |r| r.session_cost_usd);
        let token = existing.map_or_else(|| short_uuid(32), |r| r.auth_token);
        let turn_cost = usage
            .cost_usd
            .filter(|c| c.is_finite() && *c > 0.0)
            .unwrap_or(0.0);
        let session_cost_usd = if record.session_id.is_none() {
            0.0
        } else if record.session_id == previous_session_id {
            prev_cost + turn_cost
        } else {
            turn_cost
        };
        let row = MemberSessionRow {
            record: record.clone(),
            auth_token: token,
            session_cost_usd,
        };
        self.store.upsert_member(&row).await?;
        let (outcome, text, error_message) = extract_turn_record(result);
        let row_id = self
            .store
            .record_turn_usage(&TurnUsageRow {
                id: 0,
                member: spec.member.clone(),
                role: Some(spec.role),
                ticket_id: spec.ticket_id.clone(),
                provider: record.provider.clone(),
                model: record.model.clone(),
                usage: usage.clone(),
                outcome,
                final_text: text.to_owned(),
                error_message,
                review_coverage: None,
                created_at_utc: now_utc(),
            })
            .await?;
        for event in [
            swarm_core::ports::DomainEvent::MemberUpdated {
                run_id: self.run_id.clone(),
                member: record.clone(),
            },
            swarm_core::ports::DomainEvent::UsageRecorded {
                run_id: self.run_id.clone(),
                member: spec.member.clone(),
                usage: usage.clone(),
            },
        ] {
            self.emit(event).await;
        }
        let (reply, verdict) = oneshot::channel();
        let msg = Msg::TurnDone {
            member: spec.member.clone(),
            usage,
            turns: record.turns_used,
            reply,
        };
        if self.tx.send(msg).is_err() {
            return Ok(None);
        }
        let acted_on = verdict.await.unwrap_or(false);
        let step = format!("turn-{row_id}");
        if acted_on && broken && self.stop_execution_failure(record, result).await {
            if self.rotate_scoped_judge(spec, record, result).await {
                return Ok(None);
            }
            self.report_turn_failure(spec, record, step, result);
            return Ok(None);
        }
        Ok(acted_on.then_some(step))
    }
}

pub(crate) fn format_turn_failure_error(
    lens: Option<VerifierLens>,
    step: &str,
    result: &Result<TurnOutcome, DriverError>,
) -> (TurnStatus, String) {
    match result {
        Ok(o) => {
            let primary = outcome_error_text(o).map(|e| tail(e, REPORT_TEXT_BYTES));
            let trimmed = o.final_text.trim();
            let text = tail(trimmed, REPORT_TEXT_BYTES);
            let mut error = match (primary, text.is_empty()) {
                (Some(p), true) => p.to_owned(),
                (Some(p), false) if p == text => p.to_owned(),
                (Some(p), false) => format!("{p}\n--- reply so far ---\n{text}"),
                (None, true) => "(the agent wrote no text)".to_owned(),
                (None, false) => text.to_owned(),
            };
            if lens == Some(VerifierLens::BlindJudge) && !trimmed.is_empty() {
                append_unparsed_judge_warning(&mut error, step);
            }
            (o.status.clone(), error)
        }
        Err(err) => (TurnStatus::Failed(err.to_string()), err.to_string()),
    }
}

fn append_unparsed_judge_warning(error: &mut String, step: &str) {
    let _ = write!(
        error,
        "\n\nNote: This blind judge left non-empty unparsed output in `turn_usage.final_text` \
         (step `{step}`). Inspect `turn_usage.final_text` before choosing \
         `Proceed Without Judge` so finished review output is not dropped blindly."
    );
}

fn outcome_error_text(o: &TurnOutcome) -> Option<&str> {
    o.error
        .as_deref()
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .or_else(|| match &o.status {
            TurnStatus::Failed(reason) if !reason.trim().is_empty() => Some(reason.trim()),
            _ => None,
        })
}

fn extract_turn_record(
    result: &Result<TurnOutcome, DriverError>,
) -> (TurnStatus, &str, Option<String>) {
    match result {
        Ok(o) => (
            o.status.clone(),
            tail(&o.final_text, TURN_TEXT_BYTES),
            outcome_error_text(o).map(|e| tail(e, REPORT_TEXT_BYTES).to_owned()),
        ),
        Err(e) => {
            let msg = e.to_string();
            let bounded = tail(&msg, REPORT_TEXT_BYTES).to_owned();
            (TurnStatus::Failed(msg), "", Some(bounded))
        }
    }
}

pub(crate) fn usd_to_micros(usd: f64) -> u64 {
    if !usd.is_finite() || usd <= 0.0 {
        return 0;
    }
    let scaled = (usd * 1_000_000.0).round();
    format!("{scaled:.0}").parse::<u64>().unwrap_or(u64::MAX)
}

/// An owner `[budget]` limit in minutes, if set.
pub(crate) fn minutes(limit: Option<u32>) -> Option<Duration> {
    limit.map(|m| Duration::from_secs(u64::from(m) * 60))
}

/// Classify missing delivery after MCP rescue and before recording attempt usage.
/// Preserve terminal driver failures and explicit submissions, including zero findings.
pub(crate) fn delivery_correction(
    spec: &TurnSpec,
    result: &mut Result<TurnOutcome, DriverError>,
    has_submission: bool,
) -> Option<Box<TurnSpec>> {
    if has_submission {
        return None;
    }
    if let Some(reason) = refused_tool_reason(result) {
        return Some(Box::new(refused_tool_retry_spec(spec, reason)));
    }
    let outcome = result.as_mut().ok()?;
    if outcome.status != TurnStatus::Completed || !outcome.final_text.trim().is_empty() {
        return None;
    }
    let reason = swarm_core::ports::EMPTY_RESPONSE_ERROR;
    outcome.status = TurnStatus::Failed(reason.to_owned());
    outcome.error = Some(reason.to_owned());
    let mut retry = spec.clone();
    retry.brief.push_str("\n\nThe previous turn ended without a response. Submit the required result via MCP or return the JSON reply directly.\n");
    Some(Box::new(retry))
}

fn refused_tool_reason(result: &Result<TurnOutcome, DriverError>) -> Option<&str> {
    match result {
        Ok(outcome) => match &outcome.status {
            TurnStatus::Failed(reason) if is_refused_tool_error(reason) => Some(reason.trim()),
            TurnStatus::Failed(_) => outcome
                .error
                .as_deref()
                .map(str::trim)
                .filter(|msg| is_refused_tool_error(msg)),
            _ => None,
        },
        Err(DriverError::Protocol(reason)) if is_refused_tool_error(reason) => Some(reason.trim()),
        Err(_) => None,
    }
}

fn refused_tool_retry_spec(spec: &TurnSpec, reason: &str) -> TurnSpec {
    let refused_tools = reason
        .trim()
        .strip_prefix(REFUSED_TOOL_ERROR_PREFIX)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(reason.trim());
    let mut retry = spec.clone();
    let is_blind = spec.blinded || spec.lens == Some(VerifierLens::BlindJudge);
    if is_blind {
        let _ = write!(
            retry.brief,
            "\n\n## Corrective retry: refused tool call\n\
             Your previous attempt aborted because a disallowed tool call was refused: \
             `{refused_tools}`.\n\
             Do NOT invoke shell commands, `bash`, or `run_command` (they are forbidden and \
             immediately abort the turn).\n\
             Inspect files and cross-file callers using only read-only tools (`read_file`/`Read`, \
             `search_export`, `list_export_files`, `Glob`/`Grep`), and submit your verdict via \
             `submit_blind_findings` or reply with the raw JSON object required by the reply \
             contract.\n"
        );
    } else {
        let _ = write!(
            retry.brief,
            "\n\n## Corrective retry: refused tool call\n\
             Your previous attempt aborted because a disallowed tool call was refused: \
             `{refused_tools}`.\n\
             Do NOT invoke disallowed tools (such as file edit/delete/move tools on a read-only \
             turn); use only tools permitted for your role and submit the required reply \
             contract.\n"
        );
    }
    retry
}

/// The hub already accepted the agent's MCP submission: that submission is the turn's result
/// for every non-cancelled ending, keeping its step record, review coverage, driver-reported
/// usage, and measured elapsed duration.
pub(crate) fn rescue_accepted_submission(
    result: &mut Result<TurnOutcome, DriverError>,
    cancelled: bool,
    elapsed_ms: u64,
) {
    match result {
        Ok(outcome) if outcome.status != TurnStatus::Cancelled => {
            outcome.status = TurnStatus::Completed;
            outcome.usage.duration_ms = outcome.usage.duration_ms.max(elapsed_ms);
        }
        Err(err) if !cancelled => {
            *result = Ok(TurnOutcome {
                session_id: None,
                final_text: String::new(),
                status: TurnStatus::Completed,
                usage: UsageMetrics {
                    duration_ms: elapsed_ms,
                    ..UsageMetrics::default()
                },
                error: Some(err.to_string()),
            });
        }
        _ => {}
    }
}
