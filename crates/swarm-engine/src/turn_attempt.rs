//! One driver call of a turn under its limits, and the report of a turn that ended without a
//! reply. The scheduler decides what a failed turn means (`SchedulerEvent::TurnFailed`).

use std::time::Duration;

use swarm_core::ports::{TurnOutcome, TurnStatus, tail};
use swarm_core::scheduler::SchedulerEvent;
use swarm_core::types::{MemberRecord, UsageMetrics, VerifierLens};
use swarm_drivers::DriverError;
use tokio::sync::watch;

use crate::context::RunCtx;
use crate::model_router::ModelChoice;
use crate::supervisor::TurnSpec;

/// Extra time past the driver's own deadline before the engine's backstop stops the turn,
/// and again before it gives up on a driver that ignores the stop.
const WATCHDOG_GRACE: Duration = Duration::from_secs(30);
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
        let opts = &self.shared.opts;
        let timeout = if spec.lens == Some(VerifierLens::BlindJudge) {
            opts.judge_turn_timeout
        } else {
            opts.turn_timeout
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
    /// error and text of its step record.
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
        self.send(SchedulerEvent::TurnFailed {
            member: spec.member.clone(),
            step,
            model: format!("{}/{}", record.provider, record.model),
            status,
            error,
        });
    }
}
