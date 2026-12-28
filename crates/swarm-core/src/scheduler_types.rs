use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::approved_design::ApprovedDesign;
use crate::baseline::{BaselineFailure, BaselineState};
use crate::config::ResolvedRunModels;
use crate::controls::{ModelReassignment, ReducedCouncilRecord};
use crate::council::{CouncilRound, PriorCouncilFinding};
use crate::error::CoreError;
use crate::gates::{DecisionCard, DecisionKind, DecisionStatus, GateInput, ProofRecord};
use crate::ids::{CommitSha, DecisionCardId, MemberName, RepoId, RunId, TicketId, TreeOid};
use crate::scheduler_messages::SchedulerAction;
use crate::spec::SpecRecord;
use crate::spec_brief::RunSpecBrief;
use crate::ticket::{Ticket, TicketState};
use crate::types::{
    AGENT_MAX_TURN_CAP_MULTIPLIER, BudgetConfig, ModelFamily, Rigour, SandboxMode, UsageMetrics,
};

/// Top-level lifecycle state of a run driven by `WorkflowScheduler`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Planning,
    Running,
    FinalVerification,
    BlindCouncil,
    Paused,
    Completed,
    Cancelled,
}

impl RunState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Planning => "planning",
            Self::Running => "running",
            Self::FinalVerification => "final_verification",
            Self::BlindCouncil => "blind_council",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
        }
    }

    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Cancelled)
    }
}

/// Reason a run entered `RunState::Paused`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PauseReason {
    BudgetExceeded,
    GateOverridePending,
    CouncilEscalated,
    OwnerRequested,
    AgentRequested,
    EnvironmentFault,
    PlanReviewPending,
}

impl PauseReason {
    /// The pause an open card of `kind` holds the run in.
    pub const fn for_card(kind: DecisionKind) -> Self {
        match kind {
            DecisionKind::GateOverride => Self::GateOverridePending,
            DecisionKind::BudgetPause => Self::BudgetExceeded,
            DecisionKind::CouncilEscalation => Self::CouncilEscalated,
            DecisionKind::EnvironmentFault => Self::EnvironmentFault,
            DecisionKind::PlanReview => Self::PlanReviewPending,
        }
    }
}

/// Rare exceptional condition that wakes `@coordinator` mid-run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CoordinatorException {
    FenceExpansionRequested {
        ticket_id: TicketId,
        requested_paths: Vec<String>,
    },
    ReviewRoundsExceeded {
        ticket_id: TicketId,
        stage: String,
    },
    SpecDispute {
        ticket_id: TicketId,
        evidence: String,
    },
    MergeConflictEscalated {
        ticket_id: TicketId,
        detail: String,
    },
    FinalCheckFailed {
        check_id: String,
        detail: String,
    },
}

/// Full deterministic state snapshot of a run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunSnapshot {
    pub repo_id: RepoId,
    pub run_id: RunId,
    pub rigour: Rigour,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimum_rigour: Option<Rigour>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_scope: Option<Box<crate::delivery::DeliveryScope>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_ref: Option<crate::rigour_contract::ApprovalRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formal_proof: Option<crate::rigour_contract::FormalProofSpec>,
    pub state: RunState,
    pub pause_reason: Option<PauseReason>,
    /// State to restore when the current pause is lifted.
    pub paused_from: Option<RunState>,
    pub tickets: Vec<Ticket>,
    pub specs: Vec<SpecRecord>,
    pub proofs: Vec<ProofRecord>,
    pub council: Option<CouncilRound>,
    pub decisions: Vec<DecisionCard>,
    pub required_project_checks: Vec<String>,
    pub healthy_families: Vec<ModelFamily>,
    pub budget: BudgetConfig,
    pub usage: UsageMetrics,
    pub run_root_head: Option<CommitSha>,
    pub code_tree_oid: Option<TreeOid>,
    /// Blob OIDs of locked spec test files on the current run-root HEAD.
    pub current_spec_file_hashes: BTreeMap<String, String>,
    pub ticket_builders: BTreeMap<TicketId, MemberName>,
    /// Count of commits on `base_sha..run_root_head` not covered by a ticket sign-off.
    pub unreviewed_commits: u32,
    pub changed_file_count: usize,
    pub completed_council_fix_rounds: u32,
    /// Audited CLI waiver for `OwnerDecisionOnly` gates. Intentionally absent from the shared
    /// `AppCommand::LaunchRun` so remote/MCP callers can never set it; only a local human
    /// CLI launch populates it.
    pub cli_override_reason: Option<String>,
    #[serde(default)]
    pub verify_sandbox_override: Option<SandboxMode>,
    pub next_decision_seq: u64,
    pub next_council_seq: u64,
    /// Work the run produced while paused: a result that arrives during a pause is kept, and
    /// what it leads to waits here (durably) until the pause lifts.
    #[serde(default)]
    pub held: Vec<SchedulerAction>,
    /// Bounded map of currently re-runnable step actions (`proof-N` / `turn-N`) for explicit
    /// `AppCommand::RerunStep` (faulted steps live on their `DecisionCard::reruns`). Cleared
    /// on read-side `RunSnapshotResponse` so HTTP/MCP snapshots never ship internal rerun data.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub step_reruns: BTreeMap<String, SchedulerAction>,
    /// Runtime model reassignments applied to roles, verifier lenses, or named members, in
    /// chronological order.
    #[serde(default)]
    pub model_reassignments: Vec<ModelReassignment>,
    /// Resolved per-run model overrides supplied at launch (if any).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models_override: Option<ResolvedRunModels>,
    /// Blind council rounds where the owner explicitly proceeded without one or more judges.
    #[serde(default)]
    pub reduced_councils: Vec<ReducedCouncilRecord>,
    /// Mandatory baseline check state on the untouched base commit before any agent turn runs.
    #[serde(default)]
    pub baseline: BaselineState,
    /// Pre-split tickets (for `Rigour::Tweak`) held until the baseline check clears.
    #[serde(default)]
    pub pre_split_tickets: Option<Vec<Ticket>>,
    /// Initial `budget.max_turns_per_worker` when the run started; repeated agent turn-cap
    /// approvals are bounded by `AGENT_MAX_TURN_CAP_MULTIPLIER` times this base.
    #[serde(default)]
    pub initial_max_turns_per_worker: Option<u32>,
    /// Highest `member_turns` recorded for any worker so far (used for dual-cause budget checks).
    #[serde(default)]
    pub peak_member_turns: u32,
    /// Turns counted so far that reported no dollar cost (`usage.cost_usd` is a floor).
    #[serde(default)]
    pub unreported_cost_turns: u32,
    /// Structured planning brief submitted by `@coordinator` prior to ticket decomposition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec_brief: Option<RunSpecBrief>,
    /// Owner-approved design this run is bound to. Set once at launch; `WorkflowScheduler`
    /// refuses any event that would leave the brief or tickets different from it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_design: Option<Box<ApprovedDesign>>,
    /// Run-root head reviewed by the immediately preceding blind council round before a
    /// council fix landed (`None` on `council-1` or after `TicketsAppended`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev_council_head: Option<CommitSha>,
    /// Strictly blind summary of confirmed blocking findings from the council round preceding the
    /// current fix (`prev_council_head`). Preserved across `Re-run Judges` on the same commit so
    /// fresh blind judges never see sibling-round findings on that commit; cleared on
    /// `TicketsAppended`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prev_council_findings: Vec<PriorCouncilFinding>,
    /// Uncapped lineage retained across ticket additions and replacement runs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved_defects: Vec<crate::council::UnresolvedDefectRef>,
    /// Locked-test drift the owner approved, pinned to exact file states.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spec_exceptions: Vec<crate::spec::SpecException>,
    /// Every council repair that did not land, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repair_attempts: Vec<crate::council::RepairAttempt>,
    /// Confirmed findings no landed repair addressed; the next council round re-audits them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub carried_findings: Vec<crate::council::CouncilFinding>,
}

impl RunSnapshot {
    #[expect(
        clippy::too_many_arguments,
        reason = "launch contract: every run input is required and distinct"
    )]
    pub fn new(
        repo_id: RepoId,
        run_id: RunId,
        rigour: Rigour,
        base_head_sha: CommitSha,
        base_code_tree_oid: TreeOid,
        healthy_families: Vec<ModelFamily>,
        required_project_checks: Vec<String>,
        budget: BudgetConfig,
    ) -> Result<Self, CoreError> {
        if rigour.requires_blind_council() && healthy_families.is_empty() {
            return Err(CoreError::InvalidConfig(format!(
                "rigour '{}' requires a blind council but no model family is healthy",
                rigour.as_str()
            )));
        }
        let initial_max_turns_per_worker = Some(budget.max_turns_per_worker);
        Ok(Self {
            repo_id,
            run_id,
            rigour,
            minimum_rigour: None,
            delivery_scope: None,
            approval_ref: None,
            formal_proof: None,
            state: RunState::Planning,
            pause_reason: None,
            paused_from: None,
            tickets: Vec::new(),
            specs: Vec::new(),
            proofs: Vec::new(),
            council: None,
            decisions: Vec::new(),
            required_project_checks,
            healthy_families,
            budget,
            usage: UsageMetrics::default(),
            run_root_head: Some(base_head_sha),
            code_tree_oid: Some(base_code_tree_oid),
            current_spec_file_hashes: BTreeMap::new(),
            ticket_builders: BTreeMap::new(),
            unreviewed_commits: 0,
            changed_file_count: 0,
            completed_council_fix_rounds: 0,
            cli_override_reason: None,
            verify_sandbox_override: None,
            next_decision_seq: 1,
            next_council_seq: 1,
            held: Vec::new(),
            step_reruns: BTreeMap::new(),
            model_reassignments: Vec::new(),
            models_override: None,
            reduced_councils: Vec::new(),
            baseline: BaselineState::Pending,
            pre_split_tickets: None,
            initial_max_turns_per_worker,
            peak_member_turns: 0,
            unreported_cost_turns: 0,
            spec_brief: None,
            approved_design: None,
            prev_council_head: None,
            prev_council_findings: Vec::new(),
            unresolved_defects: Vec::new(),
            spec_exceptions: Vec::new(),
            repair_attempts: Vec::new(),
            carried_findings: Vec::new(),
        })
    }

    /// Initial per-worker turn cap when the run launched (`None` for legacy snapshots that
    /// predate recording it; turn-cap cards on those runs fail closed to owner-only).
    pub const fn initial_max_turns_per_worker(&self) -> Option<u32> {
        self.initial_max_turns_per_worker
    }

    /// Hard upper bound on `max_turns_per_worker` an agent may ever grant for this run
    /// (`None` when no initial cap was recorded, which makes turn-cap cards owner-only).
    pub fn agent_max_turns_per_worker_ceiling(&self) -> Option<u32> {
        self.initial_max_turns_per_worker
            .map(|initial| initial.saturating_mul(AGENT_MAX_TURN_CAP_MULTIPLIER))
    }

    pub fn gate_input(&self) -> GateInput<'_> {
        GateInput {
            run_id: &self.run_id,
            rigour: self.rigour,
            tickets: &self.tickets,
            specs: &self.specs,
            proofs: &self.proofs,
            council: self.council.as_ref(),
            decisions: &self.decisions,
            required_project_checks: &self.required_project_checks,
            current_head_sha: self.run_root_head.as_ref(),
            current_code_tree_oid: self.code_tree_oid.as_ref(),
            current_spec_file_hashes: &self.current_spec_file_hashes,
            spec_exceptions: &self.spec_exceptions,
            unreviewed_commits: self.unreviewed_commits,
            changed_file_count: self.changed_file_count,
            cli_override_reason: self.cli_override_reason.as_deref(),
        }
    }

    pub(crate) fn ticket(&self, ticket_id: &TicketId) -> Result<&Ticket, CoreError> {
        self.tickets
            .iter()
            .find(|t| &t.id == ticket_id)
            .ok_or_else(|| CoreError::UnknownTicket(ticket_id.as_str().to_owned()))
    }

    pub(crate) fn alloc_decision_id(&mut self) -> Result<DecisionCardId, CoreError> {
        let seq = self.next_decision_seq;
        self.next_decision_seq += 1;
        DecisionCardId::parse(&format!("dc-{seq}"))
    }

    /// The stage the run is in, paused or not.
    pub fn stage(&self) -> RunState {
        match (self.state, self.paused_from) {
            (RunState::Paused, Some(from)) => from,
            (state, _) => state,
        }
    }

    pub(crate) fn refuse(&self, event: &'static str, reason: impl Into<String>) -> CoreError {
        CoreError::invalid_transition(self.stage().as_str(), event, reason)
    }

    /// Moves the run to `stage`; while paused the pause stays and only the stage it returns
    /// to moves. A terminal stage ends any pause and supersedes every remaining pending card.
    pub(crate) fn set_stage(&mut self, stage: RunState) {
        if self.state == RunState::Paused && !stage.is_terminal() {
            self.paused_from = Some(stage);
            return;
        }
        self.state = stage;
        if stage.is_terminal() {
            self.pause_reason = None;
            self.paused_from = None;
            self.held.clear();
            let note = format!("superseded when run entered '{}'", stage.as_str());
            for card in &mut self.decisions {
                if card.status == DecisionStatus::Pending {
                    card.status = DecisionStatus::Rejected;
                    card.resolution_choice = Some("superseded".to_owned());
                    card.resolution_note = Some(note.clone());
                }
            }
        }
    }

    /// The pending owner card that holds the run, if any (the oldest first).
    pub fn pending_card(&self) -> Option<&DecisionCard> {
        self.decisions
            .iter()
            .find(|c| c.status == crate::gates::DecisionStatus::Pending)
    }

    /// `run.db` keeps every proof's output; the live snapshot keeps only what the scheduler
    /// quotes (the tail of a failed check), so the copies every reader takes stay small.
    pub fn compact_proof_outputs(&mut self) {
        for proof in &mut self.proofs {
            proof.output = match proof.output.take() {
                Some(out) if !proof.passed => {
                    Some(crate::ports::tail(&out, crate::ports::DETAIL_OUTPUT_BYTES).to_owned())
                }
                _ => None,
            };
        }
    }

    /// Known baseline failures acknowledged by the owner (empty unless the owner chose to
    /// proceed past a red base commit). Exposed for coordinator and blind-judge briefs.
    pub fn known_baseline_failures(&self) -> &[BaselineFailure] {
        self.baseline.known_failures()
    }

    /// The project checks this run must pass: the required set plus `formal` when the
    /// rigour requires it.
    pub fn all_required_project_checks(&self) -> Vec<String> {
        let mut checks = self.required_project_checks.clone();
        if self.rigour.requires_formal_check() && !checks.iter().any(|c| c == "formal") {
            checks.push("formal".to_owned());
        }
        checks
    }

    /// Whether any non-cancelled ticket has not yet merged.
    pub(crate) fn has_unmerged_tickets(&self) -> bool {
        self.tickets
            .iter()
            .any(|t| !matches!(t.state, TicketState::Merged | TicketState::Cancelled))
    }
}
