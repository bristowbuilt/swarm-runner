use serde::{Deserialize, Serialize};

use crate::core::types::{CoreError, MemberName};

/// Canonical escalation reason categories submitted by the swarm Coordinator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EscalationCategory {
    ProductAmbiguity,
    ExternalActionRequired,
    UnrecoverableFailure,
    InteractiveSignOff,
    VisualCheckpoint,
}

impl EscalationCategory {
    /// Canonical `snake_case` wire identifier matching serde serialization.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ProductAmbiguity => "product_ambiguity",
            Self::ExternalActionRequired => "external_action_required",
            Self::UnrecoverableFailure => "unrecoverable_failure",
            Self::InteractiveSignOff => "interactive_sign_off",
            Self::VisualCheckpoint => "visual_checkpoint",
        }
    }
}

/// `run_id` of a Decision Card the Advisor raised itself (`raise_decision`), outside any swarm.
pub const ADVISOR_DECISION_RUN_ID: &str = "advisor";

/// Monotonic lifecycle states for Advisor-triaged swarm escalations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EscalationStatus {
    PendingAdvisor,
    ResolvedByAdvisor,
    AwaitingUser,
    ResolvedByUser,
    Dismissed,
}

/// Curated user-facing decision option presented on a Hub Decision Card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EscalationOption {
    pub label: String,
    pub recommended: bool,
}

/// Persisted 4-tier Advisor-triaged swarm escalation record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmEscalation {
    pub id: String,
    pub run_id: String,
    pub channel: String,
    pub category: EscalationCategory,
    pub coordinator_summary: String,
    pub coordinator_details: Option<String>,
    pub status: EscalationStatus,
    pub user_title: Option<String>,
    pub user_summary: Option<String>,
    pub options: Vec<EscalationOption>,
    pub resolution: Option<String>,
    pub resolved_by: Option<String>,
    pub created_at_utc: String,
    pub updated_at_utc: String,
    /// Set only on a worker's design check: the owner sees its screenshots, and the answer goes
    /// straight back to `target_member` instead of through the Advisor and the coordinator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub design_check: Option<DesignCheck>,
}

/// An open design check as the run's board keeps it, and everything its card is built from: who
/// asked, which board post (and channel) holds the screenshots, which round of looking this is
/// for that member, and the title and summary the member wrote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesignCheck {
    pub target_member: String,
    pub post_seq: u64,
    pub captions: Vec<String>,
    pub round: u32,
    #[serde(default)]
    pub channel: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub summary: String,
}

/// Validates a coordinator-only escalation request.
pub fn validate_coordinator_escalation(
    actor: &MemberName,
    _category: EscalationCategory,
    summary: &str,
    _details: Option<&str>,
) -> Result<(), CoreError> {
    if !actor.is_coordinator() {
        return Err(CoreError::Unauthorized(format!(
            "only @coordinator may invoke escalate; worker '@{actor}' must tag @coordinator on the board instead"
        )));
    }
    if summary.trim().is_empty() {
        return Err(CoreError::InvalidConfig(
            "escalation summary must not be empty".to_owned(),
        ));
    }
    Ok(())
}

/// Validates Advisor-curated user Decision Card presentation fields.
pub fn validate_user_escalation_presentation(
    title: &str,
    summary: &str,
    options: &[EscalationOption],
) -> Result<(), CoreError> {
    if title.trim().is_empty() {
        return Err(CoreError::InvalidConfig(
            "escalation title must not be empty".to_owned(),
        ));
    }
    if summary.trim().is_empty() {
        return Err(CoreError::InvalidConfig(
            "escalation summary must not be empty".to_owned(),
        ));
    }
    if !options.is_empty() && !(2..=4).contains(&options.len()) {
        return Err(CoreError::InvalidConfig(format!(
            "escalation options must be empty or have 2..=4 choices (got {})",
            options.len()
        )));
    }
    for (idx, opt) in options.iter().enumerate() {
        if opt.label.trim().is_empty() {
            return Err(CoreError::InvalidConfig(format!(
                "escalation option #{} label must not be empty",
                idx + 1
            )));
        }
    }
    Ok(())
}

/// Returns true iff transitioning an escalation from `from` to `to` is legal.
pub const fn can_transition_escalation(from: EscalationStatus, to: EscalationStatus) -> bool {
    matches!(
        (from, to),
        (
            EscalationStatus::PendingAdvisor,
            EscalationStatus::ResolvedByAdvisor
                | EscalationStatus::AwaitingUser
                | EscalationStatus::Dismissed
        ) | (
            EscalationStatus::AwaitingUser,
            EscalationStatus::ResolvedByUser | EscalationStatus::Dismissed
        )
    )
}

/// Formats the triage prompt delivered to the read-only Advisor when a Coordinator escalates.
pub fn format_advisor_triage_prompt(esc: &SwarmEscalation, run_title: &str) -> String {
    let mut prompt = format!(
        "Swarm Coordinator escalated an item for triage.\n\
         Run: {run_title}\n\
         Escalation ID: {}\n\
         Channel: #{}\n\
         Category: {}\n\
         Summary: {}\n",
        esc.id,
        esc.channel,
        esc.category.as_str(),
        esc.coordinator_summary
    );
    if let Some(details) = esc
        .coordinator_details
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty())
    {
        prompt.push_str("Details: ");
        prompt.push_str(details);
        prompt.push('\n');
    }
    prompt.push_str(
        "\nTriage instructions:\n\
         - If you can resolve this from repository context, project memory, or conventions without interrupting the user, call `resolve_escalation` with `escalation_id` and a clear `resolution`.\n\
         - If genuine human input or external action is required, call `escalate_to_user` with a plain-English `title`, concise `summary`, and optional 2-4 `options` (marking one `recommended: true`).",
    );
    prompt
}

/// Formats the `@coordinator ...` resolution post written back to the swarm channel.
pub fn format_coordinator_resolution_post(
    esc: &SwarmEscalation,
    resolution: &str,
    resolved_by: &str,
) -> String {
    let actor = match resolved_by.trim() {
        "" => "advisor",
        other => other,
    };
    let clean_res = resolution.trim();
    format!(
        "@coordinator Escalation {} resolved by {}: {}",
        esc.id, actor, clean_res
    )
}

/// Marker identifying a user-consent Decision Card when git worktree creation fails
/// and a builder/tester would otherwise fall back to `workspace: "inherit"`.
pub const WORKTREE_FALLBACK_MARKER: &str = "[worktree-fallback]";

/// Option label granting explicit owner consent to run builders/testers in the main checkout.
pub const WORKTREE_FALLBACK_APPROVE_OPTION: &str = "Build in my main checkout";

/// Option label declining main-checkout fallback and keeping worktree isolation required.
pub const WORKTREE_FALLBACK_DENY_OPTION: &str =
    "Keep worktrees required (do not edit main checkout)";

/// Marker identifying a Decision Card raised when consented-fallback auto-PR cannot safely push.
pub const PR_FALLBACK_BLOCKED_MARKER: &str = "[pr-fallback-blocked]";

/// Option label on the blocked-PR Decision Card for triggering the manual `POST /push-pr` action.
pub const PR_FALLBACK_PUSH_OPTION: &str = "Push and open PR";

/// Option label on the blocked-PR Decision Card for skipping the PR for now.
pub const PR_FALLBACK_SKIP_OPTION: &str = "Skip PR for now";

/// Returns `true` iff `esc` is a worktree-fallback consent Decision Card (must be answered by the
/// owner, never resolved by the Advisor).
pub fn is_worktree_fallback_escalation(esc: &SwarmEscalation) -> bool {
    esc.design_check.is_none() && esc.coordinator_summary.contains(WORKTREE_FALLBACK_MARKER)
}

/// Returns `true` iff an owner's resolution text for a worktree-fallback Decision Card explicitly
/// approves building in the main checkout.
pub fn worktree_fallback_resolution_grants_consent(resolution: &str) -> bool {
    let trimmed = resolution.trim();
    trimmed == WORKTREE_FALLBACK_APPROVE_OPTION
        || trimmed
            .strip_prefix(WORKTREE_FALLBACK_APPROVE_OPTION)
            .is_some_and(|rest| rest.starts_with(" —"))
}

/// Returns `true` iff `esc` is a loud failure Decision Card for a blocked fallback PR push.
pub fn is_pr_fallback_blocked_escalation(esc: &SwarmEscalation) -> bool {
    esc.design_check.is_none() && esc.coordinator_summary.contains(PR_FALLBACK_BLOCKED_MARKER)
}

/// Returns `true` iff an owner's resolution text for a blocked-PR Decision Card explicitly
/// selects the manual "Push and open PR" action.
pub fn pr_fallback_resolution_requests_push(resolution: &str) -> bool {
    let trimmed = resolution.trim();
    trimmed == PR_FALLBACK_PUSH_OPTION
        || trimmed
            .strip_prefix(PR_FALLBACK_PUSH_OPTION)
            .is_some_and(|rest| rest.starts_with(" —"))
}
