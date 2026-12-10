use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Monotonic 1-based board message sequence number (`#seq`).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct Seq(pub u64);

impl Seq {
    pub const ZERO: Self = Self(0);

    pub const fn as_u64(self) -> u64 {
        self.0
    }
}

impl fmt::Display for Seq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{}", self.0)
    }
}

/// Validated Antigravity-compatible swarm member handle (`^[a-z0-9][a-z0-9_-]{0,23}$`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct MemberName(String);

impl MemberName {
    pub const MAX_LEN: usize = 24;

    /// Construct a validated worker handle (rejects reserved names `all`, `owner`, `coordinator`,
    /// `coordinator-*`; a worker named `owner` could pass its posts off as the owner's).
    pub fn parse_worker(raw: &str) -> Result<Self, CoreError> {
        let trimmed = raw.trim().trim_start_matches('@');
        Self::validate_chars(trimmed)?;
        if ["all", "owner", "coordinator"].contains(&trimmed) || trimmed.starts_with("coordinator-")
        {
            return Err(CoreError::InvalidMemberName {
                name: raw.to_owned(),
                reason: "reserved name ('all', 'owner', 'coordinator', 'coordinator-*')",
            });
        }
        Ok(Self(trimmed.to_owned()))
    }

    /// Construct any valid member handle including `coordinator`.
    pub fn parse_any(raw: &str) -> Result<Self, CoreError> {
        let trimmed = raw.trim().trim_start_matches('@');
        Self::validate_chars(trimmed)?;
        if trimmed == "all" {
            return Err(CoreError::InvalidMemberName {
                name: raw.to_owned(),
                reason: "'all' is reserved for broadcast mentions",
            });
        }
        Ok(Self(trimmed.to_owned()))
    }

    pub fn coordinator() -> Self {
        Self("coordinator".to_owned())
    }

    pub fn is_coordinator(&self) -> bool {
        self.0 == "coordinator"
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// True if `self` matches a mention token (exact match OR numbered group prefix `foo` -> `foo-1`).
    pub fn matches_mention(&self, mention: &str) -> bool {
        if self.0 == mention {
            return true;
        }
        let Some(rest) = self.0.strip_prefix(mention) else {
            return false;
        };
        let Some(suffix) = rest.strip_prefix('-') else {
            return false;
        };
        !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit())
    }

    fn validate_chars(s: &str) -> Result<(), CoreError> {
        if s.is_empty() || s.len() > Self::MAX_LEN {
            return Err(CoreError::InvalidMemberName {
                name: s.to_owned(),
                reason: "must be 1..=24 characters",
            });
        }
        let bytes = s.as_bytes();
        let Some(&first) = bytes.first() else {
            return Err(CoreError::InvalidMemberName {
                name: s.to_owned(),
                reason: "must not be empty",
            });
        };
        if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
            return Err(CoreError::InvalidMemberName {
                name: s.to_owned(),
                reason: "must start with lowercase ASCII letter or digit",
            });
        }
        if !bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_')
        {
            return Err(CoreError::InvalidMemberName {
                name: s.to_owned(),
                reason: "only lowercase a-z, 0-9, '-', '_' allowed",
            });
        }
        Ok(())
    }
}

impl TryFrom<String> for MemberName {
    type Error = CoreError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse_any(&value)
    }
}

impl From<MemberName> for String {
    fn from(value: MemberName) -> Self {
        value.0
    }
}

impl fmt::Display for MemberName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Validated swarm board channel name (`main` or lowercase slug).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ChannelName(String);

impl ChannelName {
    pub const MAX_LEN: usize = 32;

    pub fn main() -> Self {
        Self("main".to_owned())
    }

    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        let trimmed = raw.trim().trim_start_matches('#');
        if trimmed.is_empty() || trimmed.len() > Self::MAX_LEN {
            return Err(CoreError::InvalidChannelName {
                name: raw.to_owned(),
                reason: "must be 1..=32 characters",
            });
        }
        let bytes = trimmed.as_bytes();
        let Some(&first) = bytes.first() else {
            return Err(CoreError::InvalidChannelName {
                name: raw.to_owned(),
                reason: "must not be empty",
            });
        };
        if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
            return Err(CoreError::InvalidChannelName {
                name: raw.to_owned(),
                reason: "must start with lowercase ASCII letter or digit",
            });
        }
        if !bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_')
        {
            return Err(CoreError::InvalidChannelName {
                name: raw.to_owned(),
                reason: "only lowercase a-z, 0-9, '-', '_' allowed",
            });
        }
        Ok(Self(trimmed.to_owned()))
    }

    pub fn is_main(&self) -> bool {
        self.0 == "main"
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for ChannelName {
    type Error = CoreError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<ChannelName> for String {
    fn from(value: ChannelName) -> Self {
        value.0
    }
}

impl fmt::Display for ChannelName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{}", self.0)
    }
}

/// First-class cognitive roles (persona packs — never permission cages).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RoleId {
    Coordinator,
    SpecAuthor,
    Builder,
    #[serde(
        alias = "seam-reviewer",
        alias = "spec-challenger",
        alias = "seam",
        alias = "verifier"
    )]
    Reviewer,
    #[serde(alias = "visual-reviewer")]
    VisualCritic,
    #[serde(
        alias = "tester",
        alias = "challenger",
        alias = "qa-engineer",
        alias = "e2e-qa"
    )]
    Qa,
    #[serde(alias = "formal", alias = "tla")]
    FormalVerifier,
    Mechanic,
    Helper,
    /// Read-only explorer: answers one question about the code and writes notes.
    Scout,
}

impl RoleId {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Coordinator => "coordinator",
            Self::SpecAuthor => "spec-author",
            Self::Builder => "builder",
            Self::Reviewer => "reviewer",
            Self::VisualCritic => "visual-critic",
            Self::Qa => "qa",
            Self::FormalVerifier => "formal-verifier",
            Self::Mechanic => "mechanic",
            Self::Helper => "helper",
            Self::Scout => "scout",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "coordinator" | "lead" | "orchestrator" => Some(Self::Coordinator),
            "spec-author" => Some(Self::SpecAuthor),
            "builder" | "author" => Some(Self::Builder),
            "reviewer" | "verifier" | "seam-reviewer" | "seam" | "spec-challenger" => {
                Some(Self::Reviewer)
            }
            "visual-critic" | "visual-reviewer" => Some(Self::VisualCritic),
            "qa" | "qa-engineer" | "e2e-qa" | "tester" | "challenger" => Some(Self::Qa),
            "formal-verifier" | "formal" | "tla" => Some(Self::FormalVerifier),
            "mechanic" | "tweak" => Some(Self::Mechanic),
            "helper" | "worker" | "explorer" => Some(Self::Helper),
            "scout" => Some(Self::Scout),
            _ => None,
        }
    }
}

/// High-level swarm execution workflow profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowMode {
    #[default]
    Standard,
    DesignIteration,
    QuickFix,
}

impl WorkflowMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::DesignIteration => "design_iteration",
            Self::QuickFix => "quick_fix",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "standard" | "pdd" | "full" => Some(Self::Standard),
            "design_iteration" | "design" | "iteration" | "visual" => Some(Self::DesignIteration),
            "quick_fix" | "quickfix" | "bugfix" | "fix" => Some(Self::QuickFix),
            _ => None,
        }
    }

    /// Roles that may be added to a run in this mode. The add-worker path enforces it.
    pub const fn allowed_roles(self) -> &'static [RoleId] {
        use RoleId::{
            Builder, FormalVerifier, Helper, Qa, Reviewer, Scout, SpecAuthor, VisualCritic,
        };
        match self {
            Self::Standard => &[
                Scout,
                SpecAuthor,
                Builder,
                Reviewer,
                VisualCritic,
                Qa,
                FormalVerifier,
                Helper,
            ],
            Self::QuickFix => &[Builder, Reviewer, Qa],
            Self::DesignIteration => &[Builder, VisualCritic, Reviewer, Qa],
        }
    }

    /// Which completion gates apply in this mode.
    pub const fn gates(self) -> ModeGates {
        ModeGates {
            pdd_specs: matches!(self, Self::Standard),
            always_visual_qa: matches!(self, Self::DesignIteration),
        }
    }

    /// `allowed_roles` as a comma-separated list, for errors and prompts.
    pub fn allowed_roles_list(self) -> String {
        self.allowed_roles()
            .iter()
            .map(|r| r.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Completion gates that differ by [`WorkflowMode`]. The full check on HEAD and the independent
/// sign-off apply in every mode, so they are not listed here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeGates {
    /// PDD spec gate (still only when the proof tier requires PDD).
    pub pdd_specs: bool,
    /// Visual QA required even when no UI files changed.
    pub always_visual_qa: bool,
}

/// Four lifecycle states (zero-cost sleeping when `Waiting`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemberState {
    Waiting,
    Working,
    Stopped,
    Killed,
}

/// How a parked member wakes on new board posts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WakeMode {
    Mentions,
    Anything,
    Working,
}

/// Filesystem workspace isolation strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceMode {
    #[default]
    Inherit,
    Share,
    Branch,
}

/// Proof-Driven Development preset (`Standard` is the default for real work).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ProofTier {
    #[serde(alias = "none")]
    Fast,
    #[default]
    #[serde(alias = "stateful", alias = "contract")]
    Standard,
    Formal,
}

impl ProofTier {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Standard => "standard",
            Self::Formal => "formal",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "fast" | "none" => Some(Self::Fast),
            "standard" | "stateful" | "contract" => Some(Self::Standard),
            "formal" => Some(Self::Formal),
            _ => None,
        }
    }

    pub const fn requires_pdd(self) -> bool {
        !matches!(self, Self::Fast)
    }

    pub const fn requires_locked_specs(self) -> bool {
        matches!(self, Self::Standard | Self::Formal)
    }

    /// Mutation kill-rate threshold applied only when a project opts into mutation testing.
    pub const fn min_mutation_kill_rate(self) -> Option<u8> {
        match self {
            Self::Fast => None,
            Self::Standard | Self::Formal => Some(90),
        }
    }
}

/// Repo hygiene posture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoPosture {
    #[default]
    Greenfield,
    Brownfield,
}

/// Lifecycle phase of an individual ticket track within a multi-ticket campaign.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CampaignTrackStatus {
    Spec,
    Signoff,
    Building,
    Reviewing,
    Merged,
    Blocked,
}

/// Per-ticket track metadata surfaced in `plan.json` and the Hub Overview panel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CampaignTrack {
    pub ticket_id: String,
    pub brief_id: String,
    pub title: String,
    pub channel: String,
    pub status: CampaignTrackStatus,
    #[serde(default)]
    pub workers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec_id: Option<String>,
    #[serde(default)]
    pub depends_on: Vec<String>,
}

/// Lightweight `swarm_pane`-compatible Overview plan file (`plan.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmPlan {
    pub goal: PlanGoal,
    pub tasks: std::collections::BTreeMap<String, String>,
    pub threads: Vec<PlanThread>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tracks: Vec<CampaignTrack>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanGoal {
    pub title: String,
    pub line: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanThread {
    pub id: String,
    pub title: String,
    pub goal: String,
    pub tasks: Vec<String>,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum CoreError {
    #[error("invalid member name '{name}': {reason}")]
    InvalidMemberName { name: String, reason: &'static str },

    #[error("invalid channel name '{name}': {reason}")]
    InvalidChannelName { name: String, reason: &'static str },

    #[error("permission denied for '{actor}' on action '{action}': {reason}")]
    PermissionDenied {
        actor: String,
        action: &'static str,
        reason: String,
    },

    #[error("member '{name}' already exists")]
    MemberAlreadyExists { name: MemberName },

    #[error("member '{name}' is permanently killed and cannot be revived")]
    MemberKilled { name: MemberName },

    #[error("member '{name}' is currently working; wait until it parks before switching model")]
    MemberBusy { name: MemberName },

    #[error("member '{name}' not found")]
    MemberNotFound { name: MemberName },

    #[error("channel '#{name}' is archived and accepts no new posts")]
    ChannelArchived { name: ChannelName },

    #[error(
        "PDD separation of duties violation: member '{member}' cannot hold both {existing:?} and {attempted:?}"
    )]
    PddRoleConflict {
        member: MemberName,
        existing: RoleId,
        attempted: RoleId,
    },

    #[error(
        "PDD sign-off missing: spec '{spec_id}' requires high-level invariant sign-off before locking"
    )]
    PddSignOffMissing { spec_id: String },

    #[error("PDD spec lock violation: locked path(s) modified during build: {paths:?}")]
    PddLockedSpecModified { paths: Vec<String> },

    #[error("PDD spec '{spec_id}' not found")]
    PddSpecNotFound { spec_id: String },

    #[error("invalid configuration: {0}")]
    InvalidConfig(String),

    #[error("unauthorized: {0}")]
    Unauthorized(String),
}
