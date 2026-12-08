use std::fmt;

use serde::{Deserialize, Serialize};

use crate::core::advisor::{BriefProposal, BriefStatus};
use crate::core::campaign::CampaignTicket;
use crate::core::types::{ProofTier, WorkflowMode};

/// Lifecycle phase of a running Batch relevant to mid-run ticket additions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchRunPhase {
    /// Active ticket work is underway; compatible tickets may still be appended.
    Active,
    /// Final whole-run review / seam-review has started; new tickets must be refused.
    FinalReview,
    /// The run is closing, completed, stopped, paused, or otherwise no longer running.
    ClosingOrEnded,
}

/// Snapshot of one existing ticket inside a running Batch for mid-run refusal guards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExistingTicketContext {
    pub ticket_id: String,
    #[serde(default)]
    pub brief_id: Option<String>,
    pub title: String,
    #[serde(default)]
    pub channel: Option<String>,
    /// True once the ticket's work is merged into the base branch.
    pub merged: bool,
    /// Repo-relative owned path globs across builders assigned to this ticket.
    #[serde(default)]
    pub owned_paths: Vec<String>,
}

/// Live state of a running Batch validated by [`validate_add_ticket_to_batch`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunningBatchContext {
    pub run_id: String,
    pub proof_tier: ProofTier,
    pub workflow_mode: WorkflowMode,
    pub phase: BatchRunPhase,
    pub existing_tickets: Vec<ExistingTicketContext>,
    /// Existing channel names on the live broker (used to guarantee collision-free channels).
    #[serde(default)]
    pub existing_channels: Vec<String>,
}

/// Structured refusal reason when a candidate brief cannot be appended to a running Batch.
///
/// Every variant's [`Self::plain_words_message`] (and `Display`) produces a plain-English
/// explanation naming the cause and noting the option to queue the brief for the next run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AddTicketRefusal {
    /// Guard 1: The running Batch already has `>= MAX_CAMPAIGN_TICKETS` (16) tickets.
    TicketCapReached {
        current_count: usize,
        max_count: usize,
    },
    /// Guard 2: The running Batch is already in final whole-run review or closing/ended.
    RunInFinalReviewOrLater { phase: BatchRunPhase },
    /// Guard 3a: The brief's `workflow_mode` does not match the running Batch's `workflow_mode`.
    WorkflowModeMismatch {
        brief_mode: WorkflowMode,
        run_mode: WorkflowMode,
    },
    /// Guard 3b: The brief's `proof_tier` does not fit the running Batch's `proof_tier`
    /// (`brief_tier > run_tier`, e.g. requiring PDD specs on a `none`-tier run).
    ProofTierMismatch {
        brief_tier: ProofTier,
        run_tier: ProofTier,
    },
    /// Guard 4: The brief's owned paths overlap an unmerged ticket's `owned_paths`.
    OwnedPathOverlap {
        conflicting_ticket_id: String,
        conflicting_path: String,
        candidate_path: String,
    },
    /// Guard 5a: The candidate brief is not `Pending` (`Launched` or `Dismissed`).
    BriefNotPending {
        brief_id: String,
        status: BriefStatus,
    },
    /// Guard 5b: A dependency entry is empty, self-referential, or matches no existing ticket/brief ID.
    UnknownDependency { dependency: String },
    /// Guard 5c: The candidate brief has blank required fields or is already in this Batch.
    InvalidBrief { reason: String },
}

impl AddTicketRefusal {
    /// True when this refusal represents a running-Batch state conflict (`409 Conflict`)
    /// rather than an invalid brief/request input (`400 Bad Request`).
    pub const fn is_conflict(&self) -> bool {
        matches!(
            self,
            Self::TicketCapReached { .. }
                | Self::RunInFinalReviewOrLater { .. }
                | Self::WorkflowModeMismatch { .. }
                | Self::ProofTierMismatch { .. }
                | Self::OwnedPathOverlap { .. }
        )
    }

    /// Plain-words refusal explanation naming the reason and noting the option to queue for the next run.
    pub fn plain_words_message(&self) -> String {
        todo!("format plain-words refusal message noting the option to queue for the next run")
    }
}

impl fmt::Display for AddTicketRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.plain_words_message())
    }
}

impl std::error::Error for AddTicketRefusal {}

/// Extracts normalized repo-relative file/glob paths referenced in a brief's `goal` and
/// `locked_decisions`, ignoring URLs, absolute `/api/...` routes, `..` traversal, and prose ratios.
pub fn extract_brief_owned_paths(_brief: &BriefProposal) -> Vec<String> {
    todo!("extract normalized repo-relative paths/globs from brief goal and locked_decisions")
}

/// Returns `true` when two repo-relative file paths or glob patterns overlap.
pub fn paths_overlap(_a: &str, _b: &str) -> bool {
    todo!("determine whether two repo-relative paths or glob patterns overlap")
}

/// Validates a candidate `BriefProposal` + optional `depends_on` (accepting existing `ticket_id` or
/// `brief_id` entries) against a running Batch's live state, enforcing all 5 refusal guards and
/// returning the next deterministic `CampaignTicket` (`t<N+1>`, collision-free `t<N+1>-<slug>`,
/// and `campaign-<channel>` spec ID).
pub fn validate_add_ticket_to_batch(
    _ctx: &RunningBatchContext,
    _brief: &BriefProposal,
    _depends_on: &[String],
    _candidate_owned_paths: &[String],
) -> Result<CampaignTicket, AddTicketRefusal> {
    todo!("validate candidate brief against running batch context and build next CampaignTicket")
}

/// Formats the `@coordinator` board notice posted on `#main` when a ticket is appended mid-run,
/// containing its ticket ID, brief ID, `#channel`, spec ID, dependencies, goal, and locked decisions.
pub fn format_mid_run_ticket_notice(_ticket: &CampaignTicket) -> String {
    todo!("format @coordinator #main notice for a mid-run added ticket")
}
