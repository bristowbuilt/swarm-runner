use serde::{Deserialize, Serialize};

use crate::council::{CouncilOutcome, CouncilRound};
use crate::ids::{CommitSha, DecisionCardId, MemberName, RunId, TicketId, TreeOid};
use crate::spec::{SpecRecord, SpecState};
use crate::ticket::{Ticket, TicketState};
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
}

/// Persisted verification proof record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProofRecord {
    pub ticket_id: Option<TicketId>,
    pub kind: ProofKind,
    pub commit_sha: CommitSha,
    pub code_tree_oid: TreeOid,
    pub actor: MemberName,
    pub passed: bool,
    pub summary: String,
    pub created_at_utc: String,
}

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
    Clarification,
    ApplyConflict,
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
    pub title: String,
    pub body: String,
    pub options: Vec<String>,
    pub status: DecisionStatus,
    pub resolution_choice: Option<String>,
    pub resolution_note: Option<String>,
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
}

/// Read-only snapshot of run state evaluated by `evaluate_completion_gate`.
#[derive(Debug)]
pub struct GateInput<'a> {
    pub rigour: Rigour,
    pub tickets: &'a [Ticket],
    pub specs: &'a [SpecRecord],
    pub proofs: &'a [ProofRecord],
    pub council: Option<&'a CouncilRound>,
    pub decisions: &'a [DecisionCard],
    pub required_project_checks: &'a [String],
    pub current_head_sha: Option<&'a CommitSha>,
    pub current_code_tree_oid: Option<&'a TreeOid>,
    pub unreviewed_commits: &'a [CommitSha],
    pub changed_file_count: usize,
    pub allow_cli_override: bool,
}

/// Evaluates every completion obligation against current HEAD / `code_tree_oid` and
/// enforces owner-only overrides via persisted `DecisionCard` records.
pub fn evaluate_completion_gate(input: &GateInput<'_>) -> GateResult {
    let mut raw_blockers = Vec::new();
    check_tickets_merged(input, &mut raw_blockers);
    check_tweak_budget(input, &mut raw_blockers);
    check_full_check(input, &mut raw_blockers);
    check_ticket_signoffs(input, &mut raw_blockers);
    check_specs_and_tests(input, &mut raw_blockers);
    check_blind_council(input, &mut raw_blockers);
    check_project_checks(input, &mut raw_blockers);
    check_unreviewed_commits(input, &mut raw_blockers);

    let mut remaining = Vec::new();
    let mut approved_overrides = Vec::new();
    for blocker in raw_blockers {
        if blocker.override_policy == OverridePolicy::OwnerDecisionOnly {
            if let Some(card_id) = approved_gate_card_id(input.decisions, &blocker.code) {
                approved_overrides.push((blocker.code, card_id));
                continue;
            }
            if input.allow_cli_override {
                continue;
            }
        }
        remaining.push(blocker);
    }

    GateResult {
        passed: remaining.is_empty(),
        blockers: remaining,
        approved_overrides,
    }
}

fn approved_gate_card_id(decisions: &[DecisionCard], gate_code: &str) -> Option<DecisionCardId> {
    decisions
        .iter()
        .find(|d| {
            d.kind == DecisionKind::GateOverride
                && d.status == DecisionStatus::Approved
                && d.gate_id.as_deref() == Some(gate_code)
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

fn check_tickets_merged(input: &GateInput<'_>, out: &mut Vec<GateBlocker>) {
    let active: Vec<&Ticket> = input
        .tickets
        .iter()
        .filter(|t| t.state != TicketState::Cancelled)
        .collect();
    if active.is_empty() {
        out.push(blocker(
            "all_tickets_merged",
            "No active tickets merged",
            "run must have at least one non-cancelled merged ticket",
        ));
        return;
    }
    let pending: Vec<&str> = active
        .iter()
        .filter(|t| t.state != TicketState::Merged || t.merged_sha.is_none())
        .map(|t| t.id.as_str())
        .collect();
    if !pending.is_empty() {
        out.push(blocker(
            "all_tickets_merged",
            "Unmerged tickets remain",
            format!("tickets not merged: {}", pending.join(", ")),
        ));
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
        input
            .proofs
            .iter()
            .any(|p| p.passed && p.kind == ProofKind::FullCheck && p.code_tree_oid == *tree)
    });
    if !passed {
        out.push(blocker(
            "full_check_on_head",
            "Full check required on current code tree",
            "no passing FullCheck proof matches current code_tree_oid",
        ));
    }
}

fn check_ticket_signoffs(input: &GateInput<'_>, out: &mut Vec<GateBlocker>) {
    if !input.rigour.requires_ticket_review() {
        return;
    }
    let missing: Vec<&str> = input
        .tickets
        .iter()
        .filter(|t| t.state == TicketState::Merged)
        .filter(|t| {
            let Some(ticket_head) = t.head_sha.as_ref() else {
                return true;
            };
            !input.proofs.iter().any(|p| {
                p.passed
                    && p.kind == ProofKind::DiffSignoff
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

fn check_specs_and_tests(input: &GateInput<'_>, out: &mut Vec<GateBlocker>) {
    if !input.rigour.requires_spec() {
        return;
    }
    let active_tickets: Vec<&Ticket> = input
        .tickets
        .iter()
        .filter(|t| t.state != TicketState::Cancelled)
        .collect();

    let unlocked: Vec<&str> = active_tickets
        .iter()
        .filter(|t| {
            let ticket_specs: Vec<&SpecRecord> =
                input.specs.iter().filter(|s| s.ticket_id == t.id).collect();
            let has_locked = ticket_specs.iter().any(|s| s.state == SpecState::Locked);
            let has_open_draft = ticket_specs
                .iter()
                .any(|s| matches!(s.state, SpecState::Draft | SpecState::Reviewing));
            !has_locked || has_open_draft
        })
        .map(|t| t.id.as_str())
        .collect();

    let spec_tests_passed = input.current_code_tree_oid.is_some_and(|tree| {
        input
            .proofs
            .iter()
            .any(|p| p.passed && p.kind == ProofKind::SpecTests && p.code_tree_oid == *tree)
    });

    if !unlocked.is_empty() || !spec_tests_passed {
        out.push(blocker(
            "locked_spec_tests",
            "Locked PDD specs and passing spec tests required",
            format!(
                "unlocked_tickets=[{}], spec_tests_on_current_tree={spec_tests_passed}",
                unlocked.join(", ")
            ),
        ));
    }
}

fn check_blind_council(input: &GateInput<'_>, out: &mut Vec<GateBlocker>) {
    if !input.rigour.requires_blind_council() {
        return;
    }
    let passed = match (input.council, input.current_code_tree_oid) {
        (Some(round), Some(tree)) => {
            round.code_tree_oid == *tree
                && matches!(round.evaluate(), CouncilOutcome::Passed { .. })
        }
        _ => false,
    };
    if !passed {
        out.push(blocker(
            "blind_council_passed",
            "Blind council review required",
            "no passing BlindCouncil round matches current code_tree_oid",
        ));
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
    let missing: Vec<&str> = required
        .into_iter()
        .filter(|check_id| {
            let Some(head) = input.current_head_sha else {
                return true;
            };
            !input.proofs.iter().any(|p| {
                p.passed
                    && p.commit_sha == *head
                    && matches!(&p.kind, ProofKind::ProjectCheck(id) if id == check_id)
            })
        })
        .collect();

    if !missing.is_empty() {
        out.push(blocker(
            "required_project_checks",
            "Required project checks missing on HEAD",
            format!("missing checks: {}", missing.join(", ")),
        ));
    }
}

fn check_unreviewed_commits(input: &GateInput<'_>, out: &mut Vec<GateBlocker>) {
    if input.rigour.requires_ticket_review() && !input.unreviewed_commits.is_empty() {
        let shas: Vec<&str> = input
            .unreviewed_commits
            .iter()
            .map(CommitSha::as_str)
            .collect();
        out.push(blocker(
            "no_unreviewed_commits",
            "Unreviewed commits on run-root",
            format!("unreviewed commits: {}", shas.join(", ")),
        ));
    }
}
