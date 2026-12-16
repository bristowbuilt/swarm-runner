use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::council::{AuditVerdict, CouncilPlan, CouncilRound, FindingSeverity};
use crate::error::CoreError;
use crate::gates::{DecisionCard, GateInput, ProofKind, ProofRecord};
use crate::ids::{CommitSha, DecisionCardId, MemberName, RunId, SpecId, TicketId, TreeOid};
use crate::spec::{RedTestEvidence, SpecRecord, SpecVerdict};
use crate::ticket::Ticket;
use crate::types::{BudgetConfig, ModelFamily, Rigour, UsageMetrics, VerifierLens};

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
    NeedsClarification,
    BudgetExceeded,
    GateOverridePending,
    CouncilEscalated,
    OwnerRequested,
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
    pub run_id: RunId,
    pub rigour: Rigour,
    pub state: RunState,
    pub pause_reason: Option<PauseReason>,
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
    pub unreviewed_commits: Vec<CommitSha>,
    pub changed_file_count: usize,
    pub allow_cli_override: bool,
    pub next_decision_seq: u64,
    pub next_council_seq: u64,
}

impl RunSnapshot {
    pub fn new(
        run_id: RunId,
        rigour: Rigour,
        healthy_families: Vec<ModelFamily>,
        required_project_checks: Vec<String>,
        budget: BudgetConfig,
    ) -> Self {
        Self {
            run_id,
            rigour,
            state: RunState::Planning,
            pause_reason: None,
            tickets: Vec::new(),
            specs: Vec::new(),
            proofs: Vec::new(),
            council: None,
            decisions: Vec::new(),
            required_project_checks,
            healthy_families,
            budget,
            usage: UsageMetrics::default(),
            run_root_head: None,
            code_tree_oid: None,
            unreviewed_commits: Vec::new(),
            changed_file_count: 0,
            allow_cli_override: false,
            next_decision_seq: 1,
            next_council_seq: 1,
        }
    }

    pub fn gate_input(&self) -> GateInput<'_> {
        GateInput {
            rigour: self.rigour,
            tickets: &self.tickets,
            specs: &self.specs,
            proofs: &self.proofs,
            council: self.council.as_ref(),
            decisions: &self.decisions,
            required_project_checks: &self.required_project_checks,
            current_head_sha: self.run_root_head.as_ref(),
            current_code_tree_oid: self.code_tree_oid.as_ref(),
            unreviewed_commits: &self.unreviewed_commits,
            changed_file_count: self.changed_file_count,
            allow_cli_override: self.allow_cli_override,
        }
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
        commit_sha: CommitSha,
    },
    FastCheckCompleted {
        ticket_id: TicketId,
        commit_sha: CommitSha,
        code_tree_oid: TreeOid,
        actor: MemberName,
        passed: bool,
        summary: String,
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
        new_run_root_head: CommitSha,
        new_code_tree_oid: TreeOid,
    },
    MergeConflict {
        ticket_id: TicketId,
        detail: String,
    },
    FinalCheckCompleted {
        kind: ProofKind,
        commit_sha: CommitSha,
        code_tree_oid: TreeOid,
        actor: MemberName,
        passed: bool,
        summary: String,
        timestamp_utc: String,
    },
    CouncilJudgeSubmitted {
        judge: MemberName,
        judge_family: ModelFamily,
        findings: Vec<(FindingSeverity, String, String)>,
    },
    CouncilAuditSubmitted {
        finding_id: u64,
        auditor: MemberName,
        verdict: AuditVerdict,
        note: Option<String>,
    },
    CouncilFixMerged {
        new_run_root_head: CommitSha,
        new_code_tree_oid: TreeOid,
    },
    TurnUsageRecorded {
        member: MemberName,
        usage: UsageMetrics,
        member_turns: u32,
    },
    CoordinatorExceptionRaised(CoordinatorException),
    DecisionResolved {
        card_id: DecisionCardId,
        status: crate::gates::DecisionStatus,
        choice: Option<String>,
        note: Option<String>,
    },
    TicketRetried {
        ticket_id: TicketId,
    },
    TicketCancelled {
        ticket_id: TicketId,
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
    CompleteRun,
    CancelRun,
}
