//! Whether a run's result may be delivered (applied, or opened as a pull request). Finishing
//! the work is a separate fact: a run can complete with confirmed defects nobody resolved.

use core::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::council::UnresolvedDefectRef;
use crate::scheduler_council::add_confirmed;
use crate::scheduler_types::{RunSnapshot, RunState};

/// Whether the result may leave the run branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryState {
    /// The run has not finished.
    Pending,
    Ready,
    /// Work finished with open defects or incomplete approved-design evidence.
    Blocked,
    Cancelled,
}

/// Execution and delivery side by side, derived from saved facts on every read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryStatus {
    pub execution: RunState,
    pub state: DeliveryState,
    /// Confirmed P0/P1 findings still open, whatever the run's state.
    pub blockers: Vec<UnresolvedDefectRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_gap: Option<String>,
}

impl RunSnapshot {
    pub fn delivery_status(&self) -> DeliveryStatus {
        let mut blockers = self.unresolved_defects.clone();
        if let Some(round) = &self.council {
            add_confirmed(round, &self.run_id, &mut blockers);
        }
        let evidence_gap = if self.state == RunState::Completed && blockers.is_empty() {
            self.delivery_blocker().map(str::to_owned)
        } else {
            None
        };
        let state = match self.state {
            RunState::Completed if blockers.is_empty() && evidence_gap.is_none() => {
                DeliveryState::Ready
            }
            RunState::Completed => DeliveryState::Blocked,
            RunState::Cancelled => DeliveryState::Cancelled,
            _ => DeliveryState::Pending,
        };
        DeliveryStatus {
            execution: self.state,
            state,
            blockers,
            evidence_gap,
        }
    }

    /// Why a finished run must not be applied or published (`None` when it may be).
    pub fn delivery_refusal(&self) -> Option<String> {
        let status = self.delivery_status();
        if status.state != DeliveryState::Blocked {
            return None;
        }
        if let Some(reason) = status.evidence_gap {
            return Some(format!(
                "run '{}' is missing required delivery evidence ({reason})",
                self.run_id
            ));
        }
        let mut text = format!(
            "run '{}' finished, but {} confirmed P0/P1 finding(s) are unresolved, so its result \
             cannot be applied or published:",
            self.run_id,
            status.blockers.len()
        );
        for b in &status.blockers {
            let _ = write!(
                text,
                "\n- [{:?}] {}: {}",
                b.severity, b.file_path, b.summary
            );
        }
        let _ = write!(
            text,
            "\nFix them in a replacement run; a review of the fixed code clears them."
        );
        Some(text)
    }
}
