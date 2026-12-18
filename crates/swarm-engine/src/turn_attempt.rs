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
use swarm_store::{MemberSessionRow, TurnUsageRow};
use tokio::sync::oneshot;

use crate::context::{Msg, RunCtx};
use crate::error::EngineError;
use crate::model_router::ModelChoice;
use crate::prompts::parse_reply;
use crate::supervisor::TurnSpec;
use crate::time::{now_utc, short_uuid};

/// Parsed reply of a turn together with its step record id and total execution time spent.
#[derive(Debug, Clone)]
pub(crate) struct ParsedTurn<T> {
    pub value: T,
    pub step: String,
    pub spent: Duration,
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

    /// One driver call with the member's MCP config, the role's time limit (optionally
    /// capped by `timeout_cap`) and the inactivity watchdog. The backstop timer runs inside
    /// `LiveDriverExecutor::run` after the concurrency slot is acquired, so a queued turn
    /// never times out before it starts.
    pub(crate) async fn attempt(
        &self,
        spec: &TurnSpec,
        record: &mut MemberRecord,
        choice: &ModelChoice,
        timeout_cap: Option<Duration>,
    ) -> Result<TurnOutcome, DriverError> {
        let request = match self.prepare(spec, record, choice).await {
            Ok(r) => r,
            Err(err) => return Err(DriverError::SpawnFailed(err.to_string())),
        };
        self.mcp.begin_turn(&spec.member);
        let mut timeout = self.turn_timeout_for(spec.lens);
        if let Some(cap) = timeout_cap {
            timeout = timeout.min(cap);
        }
        self.shared
            .driver
            .execute_turn(&request, timeout, self.cancel.subscribe())
            .await
    }

    /// Reports a `TimedOut` environment fault for `spec` when a multi-attempt or multi-batch
    /// time budget expires before the next attempt/batch can start.
    pub(crate) async fn report_turn_timeout(
        &self,
        spec: &TurnSpec,
        step: String,
        reason: &str,
    ) -> Result<(), EngineError> {
        let record = self.store.get_member(&spec.member).await?;
        let (provider, model_name) = match record {
            Some(r) => (r.record.provider, r.record.model),
            None => (String::new(), String::new()),
        };
        let model = if provider.is_empty() && model_name.is_empty() {
            String::new()
        } else {
            format!("{provider}/{model_name}")
        };
        let step = if step.trim().is_empty() {
            let row_id = self
                .store
                .record_turn_usage(&TurnUsageRow {
                    id: 0,
                    member: spec.member.clone(),
                    role: Some(spec.role),
                    ticket_id: spec.ticket_id.clone(),
                    provider,
                    model: model_name,
                    usage: UsageMetrics::default(),
                    outcome: TurnStatus::TimedOut,
                    final_text: String::new(),
                    error_message: Some(reason.to_owned()),
                    review_coverage: None,
                    created_at_utc: now_utc(),
                })
                .await?;
            format!("turn-{row_id}")
        } else {
            step
        };
        self.send_turn_failed(spec, model, step, TurnStatus::TimedOut, reason.to_owned());
        Ok(())
    }

    /// [`Self::run_turn`] and parse its reply as `T`, returning the parsed value, step id, and
    /// total time spent across all attempts (including one corrective retry on parse error,
    /// which decrements `spec.timeout_cap`). A second unusable reply is reported as a failed turn.
    pub(crate) async fn run_turn_parsed_reply<T: DeserializeOwned>(
        &self,
        spec: &TurnSpec,
    ) -> Result<Option<ParsedTurn<T>>, EngineError> {
        let Some(reply) = self.run_turn(spec).await? else {
            return Ok(None);
        };
        let mut total_spent = reply.spent;
        let err = match parse_reply(reply.submission.as_ref(), &reply.text) {
            Ok(value) => {
                return Ok(Some(ParsedTurn {
                    value,
                    step: reply.step,
                    spent: total_spent,
                }));
            }
            Err(err) => err,
        };
        let mut retry = spec.clone();
        if let Some(cap) = retry.timeout_cap {
            let remaining = cap.saturating_sub(total_spent);
            if remaining.is_zero() {
                self.report_turn_timeout(
                    spec,
                    String::new(),
                    "turn reached its time limit before corrective retry",
                )
                .await?;
                return Ok(None);
            }
            retry.timeout_cap = Some(remaining);
        }
        let _ = write!(
            retry.brief,
            "\n\n## Your previous reply was rejected\n{err}\nAnswer again, exactly as the reply \
             contract below says.\n"
        );
        let Some(reply) = self.run_turn(&retry).await? else {
            return Ok(None);
        };
        total_spent = total_spent.saturating_add(reply.spent);
        match parse_reply(reply.submission.as_ref(), &reply.text) {
            Ok(value) => Ok(Some(ParsedTurn {
                value,
                step: reply.step,
                spent: total_spent,
            })),
            Err(err) => {
                let record = self.store.get_member(&spec.member).await?;
                let model = record.map_or_else(String::new, |r| {
                    format!("{}/{}", r.record.provider, r.record.model)
                });
                let reason = format!("the reply did not follow the reply contract: {err}");
                self.report_failed_reply(spec, model, reply.step, &reason, &reply.text);
                Ok(None)
            }
        }
    }

    /// Convenience wrapper over [`Self::run_turn_parsed_reply`] returning only the parsed value.
    pub(crate) async fn run_turn_parsed<T: DeserializeOwned>(
        &self,
        spec: &TurnSpec,
    ) -> Result<Option<T>, EngineError> {
        Ok(self.run_turn_parsed_reply(spec).await?.map(|p| p.value))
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
        let (status, error) = match result {
            Ok(o) => {
                let err_msg = o.error.as_deref().map(str::trim).filter(|e| !e.is_empty());
                let status_reason = match &o.status {
                    TurnStatus::Failed(reason) if !reason.trim().is_empty() => Some(reason.trim()),
                    _ => None,
                };
                let primary = err_msg
                    .or(status_reason)
                    .map(|e| tail(e, REPORT_TEXT_BYTES));
                let text = tail(o.final_text.trim(), REPORT_TEXT_BYTES);
                let error = match (primary, text.is_empty()) {
                    (Some(p), true) => p.to_owned(),
                    (Some(p), false) if p == text => p.to_owned(),
                    (Some(p), false) => format!("{p}\n--- reply so far ---\n{text}"),
                    (None, true) => "(the agent wrote no text)".to_owned(),
                    (None, false) => text.to_owned(),
                };
                (o.status.clone(), error)
            }
            Err(err) => (TurnStatus::Failed(err.to_string()), err.to_string()),
        };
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
        let text = tail(text.trim(), REPORT_TEXT_BYTES);
        let error = format!("{reason}\n--- reply ---\n{text}");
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
        // Blinded turns run with `--no-session-persistence` / `--no-session`, so keeping a
        // session id across follow-up turns would pass a nonexistent `--resume` handle.
        if !spec.blinded
            && let Ok(outcome) = result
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
        Ok(acted_on.then(|| format!("turn-{row_id}")))
    }
}

fn extract_turn_record(
    result: &Result<TurnOutcome, DriverError>,
) -> (TurnStatus, &str, Option<String>) {
    match result {
        Ok(o) => {
            let err_msg = o
                .error
                .as_deref()
                .map(str::trim)
                .filter(|e| !e.is_empty())
                .or_else(|| match &o.status {
                    TurnStatus::Failed(reason) if !reason.trim().is_empty() => Some(reason.trim()),
                    _ => None,
                })
                .map(|e| tail(e, REPORT_TEXT_BYTES).to_owned());
            (
                o.status.clone(),
                tail(&o.final_text, TURN_TEXT_BYTES),
                err_msg,
            )
        }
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
