//! Runtime handler-control types: model reassignment targets and records, reduced blind
//! council records, environment-fault card choices, and the read-side controls summary.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::ids::{DecisionCardId, MemberName, TreeOid};
use crate::ports::DriverKind;
use crate::types::{ModelFamily, RoleId, VerifierLens};

/// Who initiated a run or hub control.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Actor {
    /// Human owner (Hub UI or local CLI).
    #[default]
    Owner,
    /// External agent (`hub-mcp` or HTTP `X-Swarm-Actor: agent`).
    Agent,
    /// Repository-bound peer authenticated by the Hub, never an HTTP actor header.
    ProjectAgent,
    /// Engine-internal `@coordinator` applying its own in-run exception decision.
    /// Never constructed from external HTTP/MCP inputs.
    InRunCoordinator,
}

impl Actor {
    pub const fn is_owner(self) -> bool {
        matches!(self, Self::Owner)
    }

    pub const fn is_in_run_coordinator(self) -> bool {
        matches!(self, Self::InRunCoordinator)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Agent => "agent",
            Self::ProjectAgent => "project_agent",
            Self::InRunCoordinator => "coordinator",
        }
    }

    /// Clamps any external caller actor so `InRunCoordinator` can never be supplied from outside.
    #[must_use]
    pub const fn external(self) -> Self {
        match self {
            Self::Owner => Self::Owner,
            Self::Agent | Self::ProjectAgent | Self::InRunCoordinator => Self::Agent,
        }
    }
}

/// Target of a runtime model reassignment: a whole role, a verifier lens, or one named member
/// (e.g. `judge-1-1`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "name", rename_all = "snake_case")]
pub enum ModelTarget {
    Role(RoleId),
    Lens(VerifierLens),
    Member(MemberName),
}

impl fmt::Display for ModelTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Role(role) => write!(f, "role:{role}"),
            Self::Lens(lens) => write!(f, "lens:{lens}"),
            Self::Member(member) => write!(f, "member:{member}"),
        }
    }
}

/// Caller input requesting a model reassignment (used by `ReassignModel` and by
/// `ResolveDecision` on an environment-fault card).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelReassignmentInput {
    /// Target role or member (`None` allowed on a single-member environment-fault card, where
    /// the card's failed member is inferred).
    #[serde(default)]
    pub target: Option<ModelTarget>,
    #[serde(default)]
    pub driver: Option<DriverKind>,
    pub provider: String,
    pub model: String,
    /// Owner-only override of cross-family separation rules.
    #[serde(default)]
    pub override_family_rule: bool,
    #[serde(default)]
    pub reason: Option<String>,
}

/// Persisted record of one runtime model reassignment (stored in `RunSnapshot`, survives Hub
/// restarts).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelReassignment {
    pub target: ModelTarget,
    pub driver: DriverKind,
    pub provider: String,
    pub model: String,
    pub family: ModelFamily,
    /// Present when the owner explicitly overrode a cross-family rule; names the rule so later
    /// judge briefs and reports state it.
    #[serde(default)]
    pub family_rule_override: Option<String>,
    /// Who intervened (`Owner` or `Agent`).
    pub actor: Actor,
    #[serde(default)]
    pub reason: Option<String>,
    pub created_at_utc: String,
}

/// One blind council judge removed from a round by explicit owner decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DroppedJudge {
    pub member: MemberName,
    pub family: ModelFamily,
    #[serde(default)]
    pub reason: Option<String>,
}

/// Durable record that a blind council round ran with fewer judges than configured.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReducedCouncilRecord {
    pub round_id: String,
    pub configured_judges: usize,
    pub active_judges: usize,
    pub dropped_judges: Vec<DroppedJudge>,
    pub degraded_single_family: bool,
}

/// Current effective model assignment for one role or member (read side).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveModelEntry {
    pub driver: DriverKind,
    pub provider: String,
    pub model: String,
    pub family: ModelFamily,
    /// `true` when this comes from a runtime reassignment rather than launch configuration.
    pub reassigned: bool,
}

/// Summary of one waived check / gate on the current run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaivedCheckSummary {
    pub gate_id: String,
    pub card_id: Option<DecisionCardId>,
    pub code_tree_oid: Option<TreeOid>,
    pub note: Option<String>,
}

/// Read-side summary of active models, reassignments, waived checks and reduced councils.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunControlsView {
    pub role_models: BTreeMap<RoleId, EffectiveModelEntry>,
    #[serde(default)]
    pub lens_models: BTreeMap<VerifierLens, EffectiveModelEntry>,
    pub member_models: BTreeMap<MemberName, EffectiveModelEntry>,
    pub model_reassignments: Vec<ModelReassignment>,
    pub waived_checks: Vec<WaivedCheckSummary>,
    pub reduced_councils: Vec<ReducedCouncilRecord>,
}

/// Canonical resolution choice parsed once from any decision card's `choice` string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecisionChoice {
    Approve,
    Rerun,
    Waive,
    Reassign,
    ProceedWithoutJudge,
    ProceedWithKnownFailures,
    GrantFixRound,
    RevisePlan,
    Cancel,
}

impl DecisionChoice {
    pub const OPTION_RERUN: &'static str = "Approve & Re-run";
    pub const OPTION_RESUME: &'static str = "Approve & Resume";
    pub const OPTION_APPROVE_PROCEED: &'static str = "Approve & Proceed";
    pub const OPTION_REVISE_PLAN: &'static str = "Revise Plan";
    pub const OPTION_CANCEL: &'static str = "Cancel Run";
    pub const OPTION_WAIVE: &'static str = "Waive Check";
    pub const OPTION_REASSIGN: &'static str = "Reassign & Re-run";
    pub const OPTION_PROCEED_WITHOUT_JUDGE: &'static str = "Proceed Without Judge";

    pub fn parse(raw: &str) -> Option<Self> {
        let norm = raw.trim().to_ascii_lowercase();
        match norm.as_str() {
            "cancel" | "cancel run" | "cancel_run" => Some(Self::Cancel),
            "approve"
            | "approve & resume"
            | "approve & proceed"
            | "approve_and_proceed"
            | "approve and proceed"
            | "resume" => Some(Self::Approve),
            "revise" | "revise plan" | "revise_plan" => Some(Self::RevisePlan),
            "rerun"
            | "re-run"
            | "approve & re-run"
            | "fix & re-run baseline"
            | "re-run judge"
            | "re-run judges"
            | "re-run incomplete judge"
            | "rejudge"
            | "re-judge" => Some(Self::Rerun),
            "waive"
            | "waive_check"
            | "waive check"
            | "waive blind council"
            | "waive_council"
            | "waive gate & resume" => Some(Self::Waive),
            "reassign" | "reassign_and_rerun" | "reassign & re-run" | "reassign and rerun" => {
                Some(Self::Reassign)
            }
            "proceed_without_judge"
            | "proceed without judge"
            | "proceed without this judge"
            | "drop_judge"
            | "drop judge" => Some(Self::ProceedWithoutJudge),
            "proceed" | "proceed with known failures" => Some(Self::ProceedWithKnownFailures),
            "fix"
            | "fix_round"
            | "fix round"
            | "one_more_fix_round"
            | "another_fix_round"
            | "grant fix round"
            | "grant one more fix round" => Some(Self::GrantFixRound),
            s if s.starts_with("proceed with") => Some(Self::ProceedWithKnownFailures),
            _ => None,
        }
    }

    pub fn parse_opt(choice: Option<&str>) -> Result<Option<Self>, CoreError> {
        let Some(raw) = choice.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(None);
        };
        Self::parse(raw)
            .map(Some)
            .ok_or_else(|| CoreError::InvalidConfig(format!("unknown resolution choice '{raw}'")))
    }

    pub fn is_cancel(choice: Option<&str>) -> bool {
        choice.and_then(Self::parse) == Some(Self::Cancel)
    }
}
