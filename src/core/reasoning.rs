use std::fmt;

use serde::{Deserialize, Serialize};

use crate::core::error::CoreError;
use crate::core::types::RoleId;

/// Per-role reasoning effort level mapped to driver-specific flags/options.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    Low,
    Medium,
    High,
    #[serde(alias = "max")]
    Xhigh,
}

impl ReasoningEffort {
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "low" => Ok(Self::Low),
            "medium" | "med" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "xhigh" | "max" => Ok(Self::Xhigh),
            other => Err(CoreError::InvalidConfig(format!(
                "invalid reasoning_effort '{other}': expected low, medium, high, or xhigh"
            ))),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
        }
    }

    /// Claude CLI `--effort` flag value (`low | medium | high | max`).
    pub const fn claude_flag_value(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "max",
        }
    }

    /// Codex CLI `-c model_reasoning_effort="..."` value (`low | medium | high | xhigh`).
    pub const fn codex_config_value(self) -> &'static str {
        self.as_str()
    }

    /// Pi RPC `--thinking` flag value (`low | medium | high | xhigh`).
    pub const fn pi_thinking_value(self) -> &'static str {
        self.as_str()
    }

    /// ACP `session/set_config_option` (`configId: "reasoning_effort"`) value.
    pub const fn acp_config_value(self) -> &'static str {
        self.as_str()
    }

    /// Antigravity ACP `session/set_config_option` (`configId: "thought_level"`) fallback value.
    pub const fn acp_thought_level_value(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High | Self::Xhigh => "high",
        }
    }
}

impl fmt::Display for ReasoningEffort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Smart default reasoning effort by swarm role:
/// - Lighter (`low`) for fast routing/coordination (`coordinator`, `mechanic`, `helper`)
/// - Balanced (`medium`) for read-only scouting and iterative QA/visual loops (`scout`,
///   `visual-critic`, `qa`, `tester`, challengers)
/// - Deeper (`high`) for high-leverage architecture, specs, implementation, and review
///   (`spec-author`, `reviewer`, `seam-reviewer`, `builder`).
pub const fn default_reasoning_effort_for_role(role: RoleId) -> ReasoningEffort {
    match role {
        RoleId::Coordinator | RoleId::Mechanic | RoleId::Helper => ReasoningEffort::Low,
        RoleId::Scout
        | RoleId::VisualCritic
        | RoleId::Qa
        | RoleId::Tester
        | RoleId::SpecChallenger
        | RoleId::Challenger => ReasoningEffort::Medium,
        RoleId::SpecAuthor
        | RoleId::Reviewer
        | RoleId::SeamReviewer
        | RoleId::Builder
        | RoleId::FormalVerifier => ReasoningEffort::High,
    }
}

/// Smart default reasoning effort for the Hub Advisor chat & triage loop.
pub const fn default_advisor_reasoning_effort() -> ReasoningEffort {
    ReasoningEffort::Medium
}
