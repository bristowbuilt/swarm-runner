//! What flows through `WorkflowScheduler::advance`: the events fed in, the side-effect
//! actions it emits, and the record of a step an owner card re-runs.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::baseline::FailureSignature;
use crate::controls::{Actor, ModelReassignment};
use crate::council::{AuditVerdict, CouncilPlan, JudgeFindingInput, ReviewCoverage};
use crate::gates::{DecisionStatus, ProofKind, ProofRecord};
use crate::ids::{CommitSha, DecisionCardId, MemberName, SpecId, TicketId, TreeOid};
use crate::ports::{CheckStatus, RunRootState, TurnStatus};
use crate::scheduler_types::{CoordinatorException, PauseReason};
use crate::spec::{RedTestEvidence, SpecVerdict};
use crate::spec_brief::RunSpecBrief;
use crate::ticket::Ticket;
use crate::types::{ModelFamily, UsageMetrics, VerifierLens};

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
    pub env_keys: Vec<String>,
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

/// One check result inside a batched [`SchedulerEvent::FinalChecksCompleted`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinalCheckResult {
    pub kind: ProofKind,
    pub commit_sha: CommitSha,
    pub new_run_root_head: Option<CommitSha>,
    pub code_tree_oid: TreeOid,
    pub actor: MemberName,
    pub status: CheckStatus,
    pub summary: String,
    #[serde(default)]
    pub output: Option<String>,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub env_keys: Vec<String>,
    #[serde(default)]
    pub failure_signature: Option<FailureSignature>,
    pub timestamp_utc: String,
}

/// Events fed into `WorkflowScheduler::advance`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SchedulerEvent {
    RunLaunched {
        pre_split_tickets: Option<Vec<Ticket>>,
    },
    /// Mandatory baseline full check on the untouched base commit completed.
    BaselineChecked {
        commit_sha: CommitSha,
        code_tree_oid: TreeOid,
        actor: MemberName,
        status: CheckStatus,
        summary: String,
        #[serde(default)]
        output: Option<String>,
        #[serde(default)]
        duration_ms: u64,
        #[serde(default)]
        env_keys: Vec<String>,
        #[serde(default)]
        failure_signature: Option<FailureSignature>,
        timestamp_utc: String,
    },
    /// Structured planning brief submitted by `@coordinator` before ticket decomposition.
    SpecBriefSubmitted {
        brief: RunSpecBrief,
    },
    /// Cross-family plan review escalated after revision cap; pauses for owner decision.
    PlanReviewEscalated {
        draft: Vec<Ticket>,
        feedback: String,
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
        /// The red-test run's step record; one that could not run (an environment fault)
        /// pauses the run instead of judging the spec.
        #[serde(default)]
        check: Option<ProofRecord>,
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
        #[serde(default)]
        handoff_summary: Option<String>,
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
        #[serde(default)]
        env_keys: Vec<String>,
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
    /// `check` is the speculative fast check the candidate passed (its step record).
    MergeCompleted {
        ticket_id: TicketId,
        merged_sha: CommitSha,
        run_root: RunRootState,
        #[serde(default)]
        check: Option<ProofRecord>,
    },
    /// The candidate did not land: a conflict, or its speculative fast check (`check`)
    /// did not pass. A check that could not run pauses the run; the ticket keeps its place.
    MergeConflict {
        ticket_id: TicketId,
        detail: String,
        #[serde(default)]
        check: Option<ProofRecord>,
    },
    /// Whole final-checks pass delivered as one batch so `@coordinator` sees every failure
    /// at once without a non-blocking send race.
    FinalChecksCompleted {
        results: Vec<FinalCheckResult>,
    },
    CouncilJudgeSubmitted {
        round_id: String,
        judge: MemberName,
        judge_family: ModelFamily,
        findings: Vec<JudgeFindingInput>,
        #[serde(default)]
        coverage: Option<ReviewCoverage>,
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
        #[serde(default)]
        check: Option<ProofRecord>,
    },
    /// The council fix did not land (`head` is its commit, when it made one); `check` is
    /// the speculative fast check it failed, if it got that far.
    CouncilFixBounced {
        round_id: String,
        detail: String,
        head: Option<CommitSha>,
        check: Option<ProofRecord>,
    },
    TurnUsageRecorded {
        member: MemberName,
        usage: UsageMetrics,
        member_turns: u32,
    },
    /// A turn ended without a reply (after any same-model retries): `step` is its step id,
    /// `model` `provider/model`, `error` the step record's error text, `rerun` the action
    /// the turn belonged to, with the inputs that run exactly this turn again.
    TurnFailed {
        member: MemberName,
        step: String,
        model: String,
        status: TurnStatus,
        error: String,
        rerun: SchedulerAction,
    },
    CoordinatorExceptionRaised(CoordinatorException),
    DecisionResolved {
        card_id: DecisionCardId,
        status: DecisionStatus,
        choice: Option<String>,
        note: Option<String>,
        new_max_cost_usd: Option<f64>,
        new_max_turns_per_worker: Option<u32>,
        #[serde(default)]
        reassignment: Option<ModelReassignment>,
        #[serde(default)]
        drop_judge: Option<MemberName>,
        #[serde(default)]
        actor: Actor,
    },
    /// Records the action that re-runs a completed or attempted step (`turn-N` / `proof-N`).
    StepRecorded {
        step: String,
        action: SchedulerAction,
    },
    /// Owner or handler explicitly requests re-running a previous step (`proof-N` or `turn-N`).
    StepRerunRequested {
        step_id: String,
        actor: Actor,
        /// Actions currently executing in the run loop, supplied by the engine so the
        /// scheduler enforces the in-flight refusal rule in one place.
        #[serde(default)]
        inflight: Vec<SchedulerAction>,
    },
    /// Owner or handler reassigns a role or named member to another model for the rest of the run.
    ModelReassigned {
        reassignment: ModelReassignment,
        /// Actions currently executing in the run loop, supplied by the engine so the
        /// scheduler refuses cross-family changes to an in-flight blind judge.
        #[serde(default)]
        inflight: Vec<SchedulerAction>,
    },
    TicketRetried {
        ticket_id: TicketId,
        #[serde(default)]
        actor: Actor,
    },
    TicketCancelled {
        ticket_id: TicketId,
        #[serde(default)]
        actor: Actor,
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
    /// The runtime halted (coordinator escalation, repeated invalid plan, task error, or
    /// stall): opens an owner card rather than pausing silently as `OwnerRequested`.
    RunHalted {
        reason: String,
    },
    /// A running task reached its next turn while the run is paused and parked its continuation
    /// action so it is durably visible in `RunSnapshot::held` instead of sitting in flight.
    ActionParked {
        action: SchedulerAction,
    },
    /// Owner or agent posts a steering message to `channel` (`all` or a member name).
    RunSteered {
        channel: String,
        message: String,
        #[serde(default)]
        actor: Actor,
    },
    OwnerPaused {
        #[serde(default)]
        actor: Actor,
    },
    OwnerResumed {
        #[serde(default)]
        actor: Actor,
    },
    OwnerCancelled {
        #[serde(default)]
        actor: Actor,
    },
}

/// Side-effect commands emitted by pure `WorkflowScheduler::advance`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum SchedulerAction {
    /// Run the repo's full check on the untouched base commit before any agent turn.
    RunBaselineCheck {
        head_sha: CommitSha,
        code_tree_oid: TreeOid,
        /// Force an uncached re-run (used when explicitly re-running a baseline step).
        #[serde(default)]
        uncached: bool,
    },
    /// Plan the run. `draft` is a proposed DAG already made (re-running its review), and
    /// `feedback` the review's revision request (re-running the revision).
    WakeCoordinatorKickoff {
        #[serde(default)]
        draft: Vec<Ticket>,
        #[serde(default)]
        feedback: Option<String>,
    },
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
        /// Force an uncached re-run (used when explicitly re-running a passed check).
        #[serde(default)]
        uncached: bool,
    },
    DispatchVerifier {
        ticket_id: TicketId,
        lens: VerifierLens,
        commit_sha: CommitSha,
        /// Coverage follow-up state when re-running a faulted diff-review follow-up turn.
        #[serde(default)]
        followup: Option<DiffReviewFollowup>,
    },
    EnqueueMerge {
        ticket_id: TicketId,
        commit_sha: CommitSha,
    },
    RunFinalChecks {
        head_sha: CommitSha,
        code_tree_oid: TreeOid,
        required_project_checks: Vec<String>,
        /// Force-run this specific final check kind uncached (explicit `RerunStep`).
        #[serde(default)]
        force_kind: Option<ProofKind>,
    },
    StartBlindCouncil {
        round_id: String,
        plan: CouncilPlan,
        judges: Vec<(MemberName, ModelFamily)>,
        head_sha: CommitSha,
        code_tree_oid: TreeOid,
        /// Coverage follow-up state when re-running a faulted blind-judge follow-up turn.
        #[serde(default)]
        followup: Option<JudgeFollowup>,
    },
    StartTraceAudit {
        round_id: String,
        finding_ids: Vec<u64>,
    },
    StartCouncilFixRound {
        round_id: String,
        confirmed_finding_ids: Vec<u64>,
        /// A fix commit already made: land it again instead of asking for a new fix.
        #[serde(default)]
        head: Option<CommitSha>,
        /// Why the previous fix attempt failed to land; shown to the builder in its brief.
        #[serde(default)]
        bounce_feedback: Option<String>,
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

impl SchedulerAction {
    /// Planning from scratch.
    pub const fn kickoff() -> Self {
        Self::WakeCoordinatorKickoff {
            draft: Vec::new(),
            feedback: None,
        }
    }
}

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
