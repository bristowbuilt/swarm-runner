//! One driver call of a turn under its limits, its record (usage, member row, step id), and
//! the report of a turn that ended without a reply. The scheduler decides what a failed turn means (`SchedulerEvent::TurnFailed`).

use std::time::Duration;

use swarm_core::ports::{DomainEvent, Fault, TurnOutcome, TurnStatus, tail};
use swarm_core::scheduler::SchedulerEvent;
use swarm_core::types::{MemberRecord, MemberState, UsageMetrics, VerifierLens};
use swarm_drivers::DriverError;
use swarm_store::{MemberSessionRow, TurnUsageRow};
use tokio::sync::{oneshot, watch};

use crate::context::{Msg, RunCtx};
use crate::error::EngineError;
use crate::model_router::ModelChoice;
use crate::supervisor::TurnSpec;
use crate::time::{now_utc, short_uuid};

/// Extra time past the driver's own deadline before the engine's backstop stops the turn,
/// and again before it gives up on a driver that ignores the stop.
const WATCHDOG_GRACE: Duration = Duration::from_secs(30);
/// Bytes of a turn's final text kept in its record (the tail: the report ends there).
const TURN_TEXT_BYTES: usize = 32 * 1024;
/// Bytes of a failed turn's text quoted in its report.
const REPORT_TEXT_BYTES: usize = 4 * 1024;

impl RunCtx {
    /// One driver call with the member's MCP config, the role's time limit and the
    /// inactivity watchdog. The engine's backstop first asks the driver to stop, so the text
    /// and usage it saw are kept, and drops it only if it ignores that too.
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
        let (opts, budget) = (&self.shared.opts, &self.config.budget);
        let timeout = if spec.lens == Some(VerifierLens::BlindJudge) {
            minutes(budget.judge_turn_timeout_minutes).unwrap_or(opts.judge_turn_timeout)
        } else {
            minutes(budget.turn_timeout_minutes).unwrap_or(opts.turn_timeout)
        };
        // The turn's own stop switch: the run's cancellation or the backstop flips it.
        let (stop, stopped) = watch::channel(false);
        let mut run_cancel = self.cancel.subscribe();
        let call = self.shared.driver.execute_turn(&request, timeout, stopped);
        tokio::pin!(call);
        tokio::select! {
            // Also how a cancelled run ends: the arm below flips the stop switch and the
            // driver returns `Cancelled` here.
            result = &mut call => return result,
            () = async {
                if run_cancel.wait_for(|c| *c).await.is_ok() {
                    stop.send_replace(true);
                }
                std::future::pending::<()>().await;
            } => {}
            () = tokio::time::sleep(timeout.saturating_add(WATCHDOG_GRACE)) => {}
        }
        // Only the backstop gets here: stop the driver and keep what it saw as `TimedOut`.
        stop.send_replace(true);
        match tokio::time::timeout(WATCHDOG_GRACE, call).await {
            Ok(result) => result.map(|mut outcome| {
                if outcome.status == TurnStatus::Cancelled {
                    outcome.status = TurnStatus::TimedOut;
                }
                outcome
            }),
            Err(_ignored_stop) => Ok(TurnOutcome {
                session_id: request.session_id.clone(),
                final_text: String::new(),
                status: TurnStatus::TimedOut,
                usage: UsageMetrics::default(),
            }),
        }
    }

    /// Hands a turn that ended without a reply (retries spent) to the scheduler, quoting the
    /// error and text of its step record; the card re-runs `spec.step`.
    pub(crate) fn report_turn_failure(
        &self,
        spec: &TurnSpec,
        record: &MemberRecord,
        step: String,
        result: &Result<TurnOutcome, DriverError>,
    ) {
        let (status, error) = match result {
            Ok(o) => {
                let text = tail(o.final_text.trim(), REPORT_TEXT_BYTES);
                let error = match &o.status {
                    TurnStatus::Failed(reason) if text.is_empty() => reason.clone(),
                    TurnStatus::Failed(reason) => format!("{reason}\n--- reply so far ---\n{text}"),
                    _ if text.is_empty() => "(the agent wrote no text)".to_owned(),
                    _ => text.to_owned(),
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
        if let Ok(outcome) = result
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
        let (outcome, text) = match result {
            Ok(o) => (o.status.clone(), tail(&o.final_text, TURN_TEXT_BYTES)),
            Err(e) => (TurnStatus::Failed(e.to_string()), ""),
        };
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
                created_at_utc: now_utc(),
            })
            .await?;
        for event in [
            DomainEvent::MemberUpdated {
                run_id: self.run_id.clone(),
                member: record.clone(),
            },
            DomainEvent::UsageRecorded {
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

/// An owner `[budget]` limit in minutes, if set.
pub(crate) fn minutes(limit: Option<u32>) -> Option<Duration> {
    limit.map(|m| Duration::from_secs(u64::from(m) * 60))
}
