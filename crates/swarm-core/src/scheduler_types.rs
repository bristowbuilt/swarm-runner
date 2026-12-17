use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::council::{AuditVerdict, CouncilPlan, CouncilRound, JudgeFindingInput};
use crate::error::CoreError;
use crate::gates::{DecisionCard, DecisionStatus, GateInput, ProofKind, ProofRecord};
use crate::ids::{CommitSha, DecisionCardId, MemberName, RepoId, RunId, SpecId, TicketId, TreeOid};
use crate::ports::{CheckStatus, RunRootState, TurnStatus};
use crate::spec::{RedTestEvidence, SpecRecord, SpecVerdict};
use crate::ticket::Ticket;
use crate::types::{BudgetConfig, ModelFamily, Rigour, SandboxMode, UsageMetrics, VerifierLens};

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
    EnvironmentFault,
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
        Ok(Self {
            repo_id,
            run_id,
            rigour,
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
        })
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

    pub(crate) fn all_required_project_checks(&self) -> Vec<String> {
        let mut checks = self.required_project_checks.clone();
        if self.rigour.requires_formal_check() && !checks.iter().any(|c| c == "formal") {
            checks.push("formal".to_owned());
        }
        checks
    }
}

#[derive(Debug)]
pub(crate) struct FastCheckPayload {
    pub ticket_id: TicketId,
    pub commit_sha: CommitSha,
    pub code_tree_oid: TreeOid,
    pub actor: MemberName,
    pub status: CheckStatus,
    pub summary: String,
    pub output: Option<String>,
    pub duration_ms: u64,
    pub timestamp_utc: String,
}

#[derive(Debug)]
pub(crate) struct DiffSignoffPayload {
    pub ticket_id: TicketId,
    pub reviewer: MemberName,
    pub builder: MemberName,
    pub commit_sha: CommitSha,
    pub code_tree_oid: TreeOid,
    pub approved: bool,
    pub summary: String,
    pub timestamp_utc: String,
}

#[derive(Debug)]
pub(crate) struct FinalCheckPayload {
    pub kind: ProofKind,
    pub commit_sha: CommitSha,
    pub new_run_root_head: Option<CommitSha>,
    pub code_tree_oid: TreeOid,
    pub actor: MemberName,
    pub status: CheckStatus,
    pub summary: String,
    pub output: Option<String>,
    pub duration_ms: u64,
    pub timestamp_utc: String,
}

/// Events fed into `WorkflowScheduler::advance`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SchedulerEvent {
    RunLaunched {
        pre_split_tickets: Option<Vec<Ticket>>,
    },
    PlanSubmitted {
        tickets: Vec<Ticket>,
    },
    TicketsAppended {
        tickets: Vec<Ticket>,
    },
    SpecSubmitted {
        ticket_id: TicketId,
        spec_id: SpecId,
        author: MemberName,
        commit_sha: CommitSha,
        test_paths: Vec<String>,
        non_goals: Vec<String>,
    },
    RedTestEvaluated {
        ticket_id: TicketId,
        spec_id: SpecId,
        evidence: RedTestEvidence,
    },
    SpecVerdictSubmitted {
        ticket_id: TicketId,
        spec_id: SpecId,
        verdict: SpecVerdict,
        file_hashes: BTreeMap<String, String>,
    },
    BuilderCommitted {
        ticket_id: TicketId,
        builder: MemberName,
        commit_sha: CommitSha,
    },
    FastCheckCompleted {
        ticket_id: TicketId,
        commit_sha: CommitSha,
        code_tree_oid: TreeOid,
        actor: MemberName,
        status: CheckStatus,
        summary: String,
        /// Tail of the check's output (`CheckOutcome::output_excerpt`).
        #[serde(default)]
        output: Option<String>,
        #[serde(default)]
        duration_ms: u64,
        timestamp_utc: String,
    },
    DiffSignoffSubmitted {
        ticket_id: TicketId,
        reviewer: MemberName,
        builder: MemberName,
        commit_sha: CommitSha,
        code_tree_oid: TreeOid,
        approved: bool,
        summary: String,
        timestamp_utc: String,
    },
    MergeCompleted {
        ticket_id: TicketId,
        merged_sha: CommitSha,
        run_root: RunRootState,
    },
    MergeConflict {
        ticket_id: TicketId,
        detail: String,
    },
    FinalCheckCompleted {
        kind: ProofKind,
        /// Commit the proof ran on.
        commit_sha: CommitSha,
        /// Artifact commit a passing `ProjectCheck` added on top of `run_root_head`
        /// (`CheckOutcome::artifact_commit`); `None` leaves `run_root_head` untouched.
        new_run_root_head: Option<CommitSha>,
        code_tree_oid: TreeOid,
        actor: MemberName,
        status: CheckStatus,
        summary: String,
        #[serde(default)]
        output: Option<String>,
        #[serde(default)]
        duration_ms: u64,
        timestamp_utc: String,
    },
    CouncilJudgeSubmitted {
        round_id: String,
        judge: MemberName,
        judge_family: ModelFamily,
        findings: Vec<JudgeFindingInput>,
    },
    CouncilAuditSubmitted {
        round_id: String,
        finding_id: u64,
        auditor: MemberName,
        verdict: AuditVerdict,
        note: Option<String>,
    },
    CouncilFixMerged {
        round_id: String,
        run_root: RunRootState,
    },
    TurnUsageRecorded {
        member: MemberName,
        usage: UsageMetrics,
        member_turns: u32,
    },
    /// A turn ended without a reply (after any same-model retries): `step` is its step id,
    /// `model` `provider/model`, `error` the step record's error text.
    TurnFailed {
        member: MemberName,
        step: String,
        model: String,
        status: TurnStatus,
        error: String,
    },
    CoordinatorExceptionRaised(CoordinatorException),
    DecisionResolved {
        card_id: DecisionCardId,
        status: DecisionStatus,
        choice: Option<String>,
        note: Option<String>,
        new_max_cost_usd: Option<f64>,
        new_max_turns_per_worker: Option<u32>,
    },
    TicketRetried {
        ticket_id: TicketId,
    },
    TicketCancelled {
        ticket_id: TicketId,
    },
    /// `@coordinator` supersedes a defective spec and returns the ticket to `@spec-author`.
    TicketRespecced {
        ticket_id: TicketId,
        reason: String,
    },
    /// Project checks the run's diff triggered (path globs) on top of the launch set.
    RequiredChecksUpdated {
        check_ids: Vec<String>,
    },
    /// `@coordinator` asks the owner to decide on a final-verification gate.
    GateOverrideRequested {
        gate_id: String,
        reason: String,
    },
    OwnerPaused,
    OwnerResumed,
    OwnerCancelled,
}

/// Side-effect commands emitted by pure `WorkflowScheduler::advance`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum SchedulerAction {
    WakeCoordinatorKickoff,
    WakeCoordinatorException(CoordinatorException),
    DispatchSpecAuthor {
        ticket_id: TicketId,
    },
    RunRedTestCheck {
        ticket_id: TicketId,
        spec_id: SpecId,
        commit_sha: CommitSha,
        test_paths: Vec<String>,
    },
    LockSpec {
        ticket_id: TicketId,
        spec_id: SpecId,
    },
    DispatchBuilder {
        ticket_id: TicketId,
    },
    RunFastCheck {
        ticket_id: TicketId,
        commit_sha: CommitSha,
    },
    DispatchVerifier {
        ticket_id: TicketId,
        lens: VerifierLens,
        commit_sha: CommitSha,
    },
    EnqueueMerge {
        ticket_id: TicketId,
        commit_sha: CommitSha,
    },
    RunFinalChecks {
        head_sha: CommitSha,
        code_tree_oid: TreeOid,
        required_project_checks: Vec<String>,
    },
    StartBlindCouncil {
        round_id: String,
        plan: CouncilPlan,
        judges: Vec<(MemberName, ModelFamily)>,
        head_sha: CommitSha,
        code_tree_oid: TreeOid,
    },
    StartTraceAudit {
        round_id: String,
        finding_ids: Vec<u64>,
    },
    StartCouncilFixRound {
        round_id: String,
        confirmed_finding_ids: Vec<u64>,
    },
    OpenDecisionCard {
        card_id: DecisionCardId,
    },
    PauseRun {
        reason: PauseReason,
    },
    ResumeRun,
    CompleteRun {
        /// Owner-decision and CLI-waived gate codes, persisted for audit.
        waived_gates: Vec<String>,
    },
    CancelRun,
}
