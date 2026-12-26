//! Owner-card step re-run records and coverage follow-up state carried across retries.

use serde::{Deserialize, Serialize};

use crate::council::JudgeFindingInput;
use crate::scheduler_messages::SchedulerAction;

/// One step an environment-fault card re-runs on approval: its step record and the action
/// that runs it again, with the inputs it first ran with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepRerun {
    /// The step record id (`proof-N`, `turn-N`; see `AppQuery::InspectSteps`).
    pub step: String,
    pub action: SchedulerAction,
    /// Structured headline for this faulted step (used to rebuild the card body cleanly when
    /// steps are added or pruned).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Bounded error detail for this faulted step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl StepRerun {
    pub fn new(step: String, action: SchedulerAction) -> Self {
        Self {
            step,
            action,
            title: None,
            detail: None,
        }
    }

    pub fn with_fault(
        step: String,
        action: SchedulerAction,
        title: String,
        detail: String,
    ) -> Self {
        Self {
            step,
            action,
            title: Some(title),
            detail: Some(detail),
        }
    }
}

/// Carried state when re-running a blind-judge coverage follow-up turn so an environment fault
/// pauses on one card and re-runs only that follow-up instead of the whole review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JudgeFollowup {
    #[serde(
        default,
        skip_serializing_if = "crate::delivery::Assessments::is_empty"
    )]
    pub assessments: crate::delivery::Assessments,
    pub covered_files: Vec<String>,
    pub findings: Vec<JudgeFindingInput>,
    pub followup_round: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignored_unshown_claims: Vec<String>,
}

/// Carried state when re-running a diff-review coverage follow-up turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffReviewFollowup {
    pub covered_files: Vec<String>,
    pub followup_round: u32,
}
