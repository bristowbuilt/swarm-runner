use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::council::{CouncilOutcome, CouncilRound};
use crate::ids::{CommitSha, DecisionCardId, MemberName, RunId, TicketId, TreeOid};
use crate::ports::CheckStatus;
use crate::spec::{SpecException, SpecRecord, SpecState, expected_locks};
use crate::spec_exceptions::relied_on_card;
use crate::ticket::{Ticket, TicketState, ticket_requires_diff_review};
use crate::types::{MAX_TWEAK_FILES, Rigour};

/// Proof type anchored to a commit SHA and `code_tree_oid`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProofKind {
    FullCheck,
    FastCheck,
    SpecTests,
    DiffSignoff,
    ProjectCheck(String),
    /// A draft spec's must-fail run (`Passed` when it is a valid red test).
    RedTest,
}

/// Persisted verification proof record: the durable record of one check run (or sign-off).
/// `summary` names each command with its exit status; `output` keeps the tail of what the
/// check printed (bounded by `swarm-checks`), so a failure can be explained afterwards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProofRecord {
    pub ticket_id: Option<TicketId>,
    pub kind: ProofKind,
    pub commit_sha: CommitSha,
    pub code_tree_oid: TreeOid,
    pub actor: MemberName,
    pub passed: bool,
    /// How the step ended; its `fault()` is the failure kind routed on. A sign-off is
    /// `Passed` or `Failed`.
    pub status: CheckStatus,
    pub summary: String,
    #[serde(default)]
    pub output: Option<String>,
    #[serde(default)]
    pub duration_ms: u64,
    /// Variable names (never values) present in the check's declared environment.
    #[serde(default)]
    pub env_keys: Vec<String>,
    /// True when this failure matched a baseline failure the owner chose to proceed past.
    #[serde(default)]
    pub inherited_from_baseline: bool,
    pub created_at_utc: String,
}

/// `DecisionCard.gate_id` when a `BudgetPause` was opened by the run's total cost ceiling
/// (`max_cost_usd`). Always owner-only.
pub const BUDGET_COST_CAP_GATE_ID: &str = "budget_cost_cap";

/// `DecisionCard.gate_id` when a `BudgetPause` was opened by a worker's per-worker turn cap
/// (`max_turns_per_worker`). Resolvable by the handler agent unless the cost ceiling also tripped.
pub const BUDGET_TURN_CAP_GATE_ID: &str = "budget_turn_cap";

/// `DecisionCard.gate_id` when an `EnvironmentFault` card was opened by a runtime halt
/// (`SchedulerEvent::RunHalted`). Never auto-resolved by ticket rerun pruning.
pub const RUN_HALTED_GATE_ID: &str = "run_halted";

/// Authority rule controlling whether a failed gate can ever be waived.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverridePolicy {
    None,
    OwnerDecisionOnly,
}

/// Category of human-in-the-loop `DecisionCard`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionKind {
    GateOverride,
    BudgetPause,
    CouncilEscalation,
    /// The machine or provider failed a step; approving re-runs it.
    EnvironmentFault,
    /// Cross-family plan review escalated; owner approves the draft, requests revision, or cancels.
    PlanReview,
}

/// Resolution lifecycle of a `DecisionCard`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionStatus {
    Pending,
    Approved,
    Rejected,
}

/// Persisted owner decision card gating overrides, budget extensions, and escalations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionCard {
    pub id: DecisionCardId,
    pub run_id: RunId,
    pub kind: DecisionKind,
    pub gate_id: Option<String>,
    /// Code tree the card was opened against; an override never outlives a code change.
    pub code_tree_oid: Option<TreeOid>,
    pub title: String,
    pub body: String,
    pub options: Vec<String>,
    pub status: DecisionStatus,
    pub resolution_choice: Option<String>,
    pub resolution_note: Option<String>,
    /// An environment-fault card's steps and the actions approving it re-runs.
    #[serde(default)]
    pub reruns: Vec<crate::scheduler::StepRerun>,
}

/// Unmet completion obligation returned by `evaluate_completion_gate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateBlocker {
    pub code: String,
    pub title: String,
    pub detail: String,
    pub override_policy: OverridePolicy,
}

/// Outcome of evaluating all completion obligations for a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateResult {
    pub passed: bool,
    pub blockers: Vec<GateBlocker>,
    pub approved_overrides: Vec<(String, DecisionCardId)>,
    /// Gates waived by an explicit CLI override reason (audited, never silent).
    pub cli_waived_gates: Vec<String>,
}

/// Read-only snapshot of run state evaluated by `evaluate_completion_gate`.
#[derive(Debug)]
pub struct GateInput<'a> {
    pub run_id: &'a RunId,
    pub rigour: Rigour,
    pub tickets: &'a [Ticket],
    pub specs: &'a [SpecRecord],
    pub proofs: &'a [ProofRecord],
    pub council: Option<&'a CouncilRound>,
    pub decisions: &'a [DecisionCard],
    pub required_project_checks: &'a [String],
    pub current_head_sha: Option<&'a CommitSha>,
    pub current_code_tree_oid: Option<&'a TreeOid>,
    /// Git blob OIDs of locked spec test files on the current run-root HEAD.
    pub current_spec_file_hashes: &'a BTreeMap<String, String>,
    /// Owner-approved locked-test exceptions; each counts only with its approved card.
    pub spec_exceptions: &'a [SpecException],
    pub unreviewed_commits: u32,
    pub changed_file_count: usize,
    pub cli_override_reason: Option<&'a str>,
}

/// Evaluates every completion obligation against current HEAD / `code_tree_oid` and
/// enforces owner-only overrides via persisted `DecisionCard` records.
pub fn evaluate_completion_gate(input: &GateInput<'_>) -> GateResult {
    let mut raw_blockers = Vec::new();
    check_tickets_merged(input, &mut raw_blockers);
    check_tweak_budget(input, &mut raw_blockers);
    check_full_check(input, &mut raw_blockers);
    check_ticket_signoffs(input, &mut raw_blockers);
    let spec_exception = check_specs_and_tests(input, &mut raw_blockers);
    check_blind_council(input, &mut raw_blockers);
    check_project_checks(input, &mut raw_blockers);
    check_unreviewed_commits(input, &mut raw_blockers);

    let cli_waiver = input
        .cli_override_reason
        .is_some_and(|r| !r.trim().is_empty());
    let mut remaining = Vec::new();
    let mut approved_overrides = Vec::new();
    let mut cli_waived_gates = Vec::new();
    for blocker in raw_blockers {
        if blocker.override_policy == OverridePolicy::OwnerDecisionOnly {
            if let Some(card_id) = approved_gate_card_id(input, &blocker.code) {
                approved_overrides.push((blocker.code, card_id));
                continue;
            }
            if cli_waiver {
                cli_waived_gates.push(blocker.code);
                continue;
            }
        }
        remaining.push(blocker);
    }
    // Accepted locked-test drift stays a reported waiver on every later tree.
    if let Some(card_id) = spec_exception {
        approved_overrides.push((gate_for(&ProofKind::SpecTests).unwrap_or_default(), card_id));
    }

    GateResult {
        passed: remaining.is_empty(),
        blockers: remaining,
        approved_overrides,
        cli_waived_gates,
    }
}

/// Returns `true` only when the most recent proof matching `pred` passed, so a
/// later failing re-run always supersedes an earlier pass.
pub fn latest_proof_passed(proofs: &[ProofRecord], pred: impl Fn(&ProofRecord) -> bool) -> bool {
    proofs
        .iter()
        .rev()
        .find(|p| pred(p))
        .is_some_and(|p| p.passed)
}

/// Like [`latest_proof_passed`], also accepting a proof whose failure was verified as
/// inherited from an owner-acknowledged red baseline.
pub fn latest_proof_satisfied(proofs: &[ProofRecord], pred: impl Fn(&ProofRecord) -> bool) -> bool {
    proofs
        .iter()
        .rev()
        .find(|p| pred(p))
        .is_some_and(|p| p.passed || p.inherited_from_baseline)
}

/// The completion gate a final check kind answers to (`None` for ticket-level proofs).
/// Each required project check has its own gate (`project_check:<id>`) so waiving one
/// check never waives any other project check on the same tree.
pub fn gate_for(kind: &ProofKind) -> Option<String> {
    match kind {
        ProofKind::FullCheck => Some("full_check_on_head".to_owned()),
        ProofKind::SpecTests => Some("locked_spec_tests".to_owned()),
        ProofKind::ProjectCheck(id) => Some(format!("project_check:{id}")),
        ProofKind::FastCheck | ProofKind::DiffSignoff | ProofKind::RedTest => None,
    }
}

/// Whether `decisions` holds an approved `GateOverride` card for `gate_code` on `tree` and
/// `run_id`.
pub fn has_approved_gate_override(
    decisions: &[DecisionCard],
    run_id: &RunId,
    tree: &TreeOid,
    gate_code: &str,
) -> bool {
    decisions.iter().any(|d| {
        d.kind == DecisionKind::GateOverride
            && d.run_id == *run_id
            && d.status == DecisionStatus::Approved
            && d.gate_id.as_deref() == Some(gate_code)
            && d.code_tree_oid.as_ref() == Some(tree)
    })
}

/// An approved card waives a gate only on the exact tree it was opened against; a
/// `CouncilEscalation` card can only ever waive the blind-council gate.
fn approved_gate_card_id(input: &GateInput<'_>, gate_code: &str) -> Option<DecisionCardId> {
    // `None == None` must never match: no current tree means no override applies.
    let current_tree = input.current_code_tree_oid?;
    input
        .decisions
        .iter()
        .find(|d| {
            let kind_ok = match d.kind {
                DecisionKind::GateOverride => true,
                DecisionKind::CouncilEscalation => gate_code == "blind_council_passed",
                DecisionKind::BudgetPause
                | DecisionKind::EnvironmentFault
                | DecisionKind::PlanReview => false,
            };
            kind_ok
                && d.run_id == *input.run_id
                && d.status == DecisionStatus::Approved
                && d.gate_id.as_deref() == Some(gate_code)
                && d.code_tree_oid.as_ref() == Some(current_tree)
        })
        .map(|d| d.id.clone())
}

fn blocker(code: &str, title: &str, detail: impl Into<String>) -> GateBlocker {
    GateBlocker {
        code: code.to_owned(),
        title: title.to_owned(),
        detail: detail.into(),
        override_policy: OverridePolicy::OwnerDecisionOnly,
    }
}

fn unwaivable(blocker: GateBlocker) -> GateBlocker {
    GateBlocker {
        override_policy: OverridePolicy::None,
        ..blocker
    }
}

fn check_tickets_merged(input: &GateInput<'_>, out: &mut Vec<GateBlocker>) {
    let active: Vec<&Ticket> = input
        .tickets
        .iter()
        .filter(|t| t.state != TicketState::Cancelled)
        .collect();
    if active.is_empty() {
        out.push(unwaivable(blocker(
            "all_tickets_merged",
            "No active tickets merged",
            "run must have at least one non-cancelled merged ticket",
        )));
        return;
    }
    let pending: Vec<&str> = active
        .iter()
        .filter(|t| t.state != TicketState::Merged || t.merged_sha.is_none())
        .map(|t| t.id.as_str())
        .collect();
    if !pending.is_empty() {
        out.push(unwaivable(blocker(
            "all_tickets_merged",
            "Unmerged tickets remain",
            format!("tickets not merged: {}", pending.join(", ")),
        )));
    }
}

fn check_tweak_budget(input: &GateInput<'_>, out: &mut Vec<GateBlocker>) {
    if let Some(limit) = input.rigour.max_tweak_files()
        && input.changed_file_count > limit
    {
        out.push(blocker(
            "tweak_file_budget",
            "Tweak file limit exceeded",
            format!(
                "changed {} files (limit for rigour 'tweak' is {MAX_TWEAK_FILES})",
                input.changed_file_count
            ),
        ));
    }
}

fn check_full_check(input: &GateInput<'_>, out: &mut Vec<GateBlocker>) {
    let passed = input.current_code_tree_oid.is_some_and(|tree| {
        latest_proof_satisfied(input.proofs, |p| {
            p.kind == ProofKind::FullCheck && p.code_tree_oid == *tree
        })
    });
    if !passed {
        let code = gate_for(&ProofKind::FullCheck).unwrap_or_default();
        out.push(blocker(
            &code,
            "Full check required on current code tree",
            "no passing FullCheck proof matches current code_tree_oid",
        ));
    }
}

fn check_ticket_signoffs(input: &GateInput<'_>, out: &mut Vec<GateBlocker>) {
    let missing: Vec<&str> = input
        .tickets
        .iter()
        .filter(|t| {
            t.state == TicketState::Merged
                && ticket_requires_diff_review(input.rigour, &t.id, input.tickets)
        })
        .filter(|t| {
            let Some(ticket_head) = t.head_sha.as_ref() else {
                return true;
            };
            !latest_proof_passed(input.proofs, |p| {
                p.kind == ProofKind::DiffSignoff
                    && p.ticket_id.as_ref() == Some(&t.id)
                    && p.commit_sha == *ticket_head
            })
        })
        .map(|t| t.id.as_str())
        .collect();

    if !missing.is_empty() {
        out.push(blocker(
            "independent_ticket_signoff",
            "Independent ticket sign-off required",
            format!("tickets missing DiffSignoff: {}", missing.join(", ")),
        ));
    }
}

/// The approval that excused locked-test drift, when the gate passes only because of it.
fn check_specs_and_tests(
    input: &GateInput<'_>,
    out: &mut Vec<GateBlocker>,
) -> Option<DecisionCardId> {
    if !input.rigour.requires_spec() {
        return None;
    }
    let mut excused = None;
    let mut unlocked = Vec::new();
    let mut tampered = Vec::new();
    for ticket in input
        .tickets
        .iter()
        .filter(|t| t.state != TicketState::Cancelled)
    {
        let ticket_specs = || input.specs.iter().filter(|s| s.ticket_id == ticket.id);
        let has_open_draft =
            ticket_specs().any(|s| matches!(s.state, SpecState::Draft | SpecState::Reviewing));
        match ticket_specs().rev().find(|s| s.state == SpecState::Locked) {
            Some(spec) if !has_open_draft => {
                let expected =
                    expected_locks(spec, input.run_id, input.decisions, input.spec_exceptions);
                if let Err(violations) =
                    spec.verify_expected_hashes(&expected, input.current_spec_file_hashes)
                {
                    tampered.push(format!("{}: {}", ticket.id, violations.join(", ")));
                }
                if let Some(card) =
                    relied_on_card(spec, input.run_id, input.decisions, input.spec_exceptions)
                {
                    excused = Some(card.clone());
                }
            }
            _ => unlocked.push(ticket.id.as_str()),
        }
    }

    let spec_tests_passed = input.current_code_tree_oid.is_some_and(|tree| {
        latest_proof_passed(input.proofs, |p| {
            p.kind == ProofKind::SpecTests && p.code_tree_oid == *tree
        })
    });

    if !unlocked.is_empty() || !tampered.is_empty() || !spec_tests_passed {
        let code = gate_for(&ProofKind::SpecTests).unwrap_or_default();
        out.push(blocker(
            &code,
            "Locked PDD specs and passing spec tests required",
            format!(
                "unlocked_tickets=[{}], tampered_specs=[{}], spec_tests_on_current_tree={spec_tests_passed}",
                unlocked.join(", "),
                tampered.join("; ")
            ),
        ));
        return None;
    }
    excused
}

fn check_blind_council(input: &GateInput<'_>, out: &mut Vec<GateBlocker>) {
    if !input.rigour.requires_blind_council() {
        return;
    }
    if !blind_council_passed_on_current_tree(input) {
        out.push(blocker(
            "blind_council_passed",
            "Blind council review required",
            "no passing BlindCouncil round matches current code_tree_oid",
        ));
    }
}

/// A `Passed` multi-family blind council round anchored to the current `code_tree_oid`.
fn blind_council_passed_on_current_tree(input: &GateInput<'_>) -> bool {
    match (input.council, input.current_code_tree_oid) {
        (Some(round), Some(tree)) => {
            round.code_tree_oid == *tree
                && matches!(
                    round.evaluate(),
                    CouncilOutcome::Passed {
                        degraded_single_family: false,
                        ..
                    }
                )
        }
        _ => false,
    }
}

fn check_project_checks(input: &GateInput<'_>, out: &mut Vec<GateBlocker>) {
    let mut required: Vec<&str> = input
        .required_project_checks
        .iter()
        .map(String::as_str)
        .collect();
    if input.rigour.requires_formal_check() && !required.contains(&"formal") {
        required.push("formal");
    }
    if required.is_empty() {
        return;
    }
    for check_id in required {
        let passed = input.current_code_tree_oid.is_some_and(|tree| {
            latest_proof_passed(input.proofs, |p| {
                p.code_tree_oid == *tree
                    && matches!(&p.kind, ProofKind::ProjectCheck(id) if id == check_id)
            })
        });
        if !passed {
            let code = gate_for(&ProofKind::ProjectCheck(check_id.to_owned())).unwrap_or_default();
            out.push(blocker(
                &code,
                &format!("Required project check '{check_id}' missing on current code tree"),
                format!("missing check: {check_id}"),
            ));
        }
    }
}

fn check_unreviewed_commits(input: &GateInput<'_>, out: &mut Vec<GateBlocker>) {
    // A blind council that passed on the current tree reviewed the whole run diff, which
    // covers `CouncilFixMerged` commits no ticket sign-off owns.
    let council_reviewed =
        input.rigour.requires_blind_council() && blind_council_passed_on_current_tree(input);
    if input.rigour.requires_ticket_review() && input.unreviewed_commits > 0 && !council_reviewed {
        out.push(blocker(
            "no_unreviewed_commits",
            "Unreviewed commits on run-root",
            format!(
                "{} unreviewed commit(s) on run-root",
                input.unreviewed_commits
            ),
        ));
    }
}
