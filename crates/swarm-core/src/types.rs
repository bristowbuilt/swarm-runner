use std::fmt;

use serde::{Deserialize, Serialize};

use crate::ids::{MemberName, TicketId};

/// Maximum files allowed on a `Rigour::Tweak` run.
pub const MAX_TWEAK_FILES: usize = 8;

/// Hard cap on council fix rounds per run, configured or granted. Once a run has used them
/// all, confirmed P1 findings ship as listed follow-ups; a confirmed P0 still stops the run.
pub const MAX_COUNCIL_FIX_ROUNDS_LIMIT: u32 = 3;

/// Maximum multiple of the run's initial `max_turns_per_worker` an agent may grant via
/// turn-cap budget approvals (higher turn caps require the owner).
pub const AGENT_MAX_TURN_CAP_MULTIPLIER: u32 = 3;

/// Single linear rigor dial replacing v1's mode x tier matrix and Mechanic path.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Rigour {
    /// Small fix (<= 8 files): 1 builder in isolated `run-root`, full check passes.
    Tweak,
    /// Well-defined feature/bugfix: per-ticket diff review + full check on HEAD.
    Fast,
    /// Default production rigor (Batch Council): Diamond DAG + cross-family plan gate +
    /// parallel builders + full check + multi-family blind council (up to 3 fix rounds).
    #[default]
    Standard,
    /// High-stakes changes: `Standard` plus locked PDD specs, per-ticket diff review, and
    /// mandatory TLA+/TLC formal check.
    Formal,
}

impl Rigour {
    pub fn effective_floor(repo: Self, policy: Option<Self>, design: Option<Self>) -> Self {
        repo.max(policy.unwrap_or(Self::Tweak))
            .max(design.unwrap_or(Self::Tweak))
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tweak => "tweak",
            Self::Fast => "fast",
            Self::Standard => "standard",
            Self::Formal => "formal",
        }
    }

    pub const fn requires_spec(self) -> bool {
        matches!(self, Self::Formal)
    }

    pub const fn requires_ticket_review(self) -> bool {
        matches!(self, Self::Fast | Self::Formal)
    }

    pub const fn requires_blind_council(self) -> bool {
        matches!(self, Self::Standard | Self::Formal)
    }

    pub const fn requires_plan_review(self) -> bool {
        matches!(self, Self::Standard | Self::Formal)
    }

    pub const fn requires_formal_check(self) -> bool {
        matches!(self, Self::Formal)
    }

    pub const fn max_council_fix_rounds(self) -> u32 {
        match self {
            Self::Tweak | Self::Fast => 0,
            Self::Standard | Self::Formal => MAX_COUNCIL_FIX_ROUNDS_LIMIT,
        }
    }

    pub const fn max_tweak_files(self) -> Option<usize> {
        match self {
            Self::Tweak => Some(MAX_TWEAK_FILES),
            Self::Fast | Self::Standard | Self::Formal => None,
        }
    }
}

/// The four first-class swarm roles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoleId {
    Coordinator,
    SpecAuthor,
    Builder,
    Verifier,
}

impl RoleId {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Coordinator => "coordinator",
            Self::SpecAuthor => "spec_author",
            Self::Builder => "builder",
            Self::Verifier => "verifier",
        }
    }
}

impl fmt::Display for RoleId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Verification specialization for a `RoleId::Verifier` member.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifierLens {
    PlanReview,
    SpecReview,
    DiffReview,
    BlindJudge,
    TraceAudit,
}

impl VerifierLens {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PlanReview => "plan_review",
            Self::SpecReview => "spec_review",
            Self::DiffReview => "diff_review",
            Self::BlindJudge => "blind_judge",
            Self::TraceAudit => "trace_audit",
        }
    }
}

impl fmt::Display for VerifierLens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Execution state of a swarm member actor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemberState {
    Waiting,
    Working,
    Paused,
    Retired,
}

/// Persisted swarm member descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberRecord {
    pub name: MemberName,
    pub role: RoleId,
    pub lens: Option<VerifierLens>,
    pub blinded: bool,
    pub ticket_id: Option<TicketId>,
    pub provider: String,
    pub model: String,
    pub worktree_path: Option<String>,
    pub state: MemberState,
    pub session_id: Option<String>,
    pub turns_used: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_turn_started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_activity_at: Option<String>,
}

/// Coarse model family used to enforce cross-family review independence.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelFamily {
    Claude,
    OpenAi,
    Gemini,
    DeepSeek,
    Other(String),
}

/// Classifies a `(provider, model)` pair into its model family, matching model tokens first.
pub fn classify_model_family(provider: &str, model: &str) -> ModelFamily {
    let norm_model = model.trim().to_ascii_lowercase();
    let norm_provider = provider.trim().to_ascii_lowercase();

    if let Some(family) = classify_tokens(&norm_model) {
        return family;
    }
    if let Some(family) = classify_tokens(&norm_provider) {
        return family;
    }
    let fallback = if norm_model.is_empty() {
        norm_provider
    } else {
        norm_model
    };
    ModelFamily::Other(fallback)
}

fn classify_tokens(raw: &str) -> Option<ModelFamily> {
    let tokens: Vec<&str> = raw
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|tok| !tok.is_empty())
        .collect();

    if tokens.iter().any(|&t| {
        matches!(
            t,
            "claude" | "anthropic" | "opus" | "sonnet" | "haiku" | "fable"
        )
    }) {
        return Some(ModelFamily::Claude);
    }
    if tokens.contains(&"deepseek") {
        return Some(ModelFamily::DeepSeek);
    }
    if tokens.iter().any(|&t| {
        matches!(
            t,
            "gemini" | "antigravity" | "google" | "carbon" | "neon" | "hydrogen" | "helium"
        )
    }) {
        return Some(ModelFamily::Gemini);
    }
    if tokens
        .iter()
        .any(|&t| matches!(t, "codex" | "openai" | "o1" | "o3" | "o4") || t.starts_with("gpt"))
    {
        return Some(ModelFamily::OpenAi);
    }
    None
}

/// Host concurrency limits and per-run/per-worker pause thresholds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BudgetConfig {
    pub max_cost_usd: Option<f64>,
    pub max_turns_per_worker: u32,
    pub max_concurrent_agent_turns: usize,
    pub max_concurrent_build_jobs: usize,
    /// Optional owner override for blind council fix rounds; `None` uses
    /// `Rigour::max_council_fix_rounds()`.
    #[serde(default)]
    pub max_council_fix_rounds: Option<u32>,
    /// Owner only: time limit per agent turn, in minutes (`None`: the Hub default).
    #[serde(default)]
    pub turn_timeout_minutes: Option<u32>,
    /// Owner only: time limit per blind-judge turn, in minutes (`None`: the Hub default).
    #[serde(default)]
    pub judge_turn_timeout_minutes: Option<u32>,
    /// Owner only: minutes a turn may go silent before it is stopped; `0` turns the
    /// inactivity limit off (`None`: the Hub default).
    #[serde(default)]
    pub turn_inactivity_minutes: Option<u32>,
}

impl Default for BudgetConfig {
    fn default() -> Self {
        Self {
            max_cost_usd: None,
            max_turns_per_worker: 40,
            max_concurrent_agent_turns: 8,
            max_concurrent_build_jobs: 4,
            max_council_fix_rounds: None,
            turn_timeout_minutes: None,
            judge_turn_timeout_minutes: None,
            turn_inactivity_minutes: None,
        }
    }
}

/// Outcome of checking current worker turns and total spend against `BudgetConfig`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum BudgetStatus {
    Ok,
    TurnLimitReached {
        member: MemberName,
        turns: u32,
        limit: u32,
    },
    CostLimitReached {
        spent_usd: f64,
        limit_usd: f64,
    },
}

impl BudgetConfig {
    pub fn check(
        &self,
        member: &MemberName,
        member_turns: u32,
        total_cost_usd: f64,
    ) -> BudgetStatus {
        // A non-finite spend under a cost cap fails closed: it can never prove we are under budget.
        if let Some(limit_usd) = self.max_cost_usd
            && (!total_cost_usd.is_finite() || total_cost_usd >= limit_usd)
        {
            return BudgetStatus::CostLimitReached {
                spent_usd: total_cost_usd,
                limit_usd,
            };
        }
        if member_turns >= self.max_turns_per_worker {
            return BudgetStatus::TurnLimitReached {
                member: member.clone(),
                turns: member_turns,
                limit: self.max_turns_per_worker,
            };
        }
        BudgetStatus::Ok
    }
}

/// Accumulated token, cost, and timing telemetry for one turn or an entire run.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageMetrics {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cost_usd: Option<f64>,
    pub duration_ms: u64,
}

impl UsageMetrics {
    pub fn accumulate(&mut self, other: &Self) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(other.cache_read_tokens);
        self.duration_ms = self.duration_ms.saturating_add(other.duration_ms);
        if let Some(cost) = other.cost_usd.filter(|c| c.is_finite() && *c >= 0.0) {
            let current = self.cost_usd.filter(|c| c.is_finite()).unwrap_or(0.0);
            self.cost_usd = Some(current + cost);
        }
    }
}

/// OS write-sandboxing mode for worker and check subprocesses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxMode {
    #[default]
    Enforced,
    Off,
}

/// Subprocess filesystem isolation policy passed from core into `swarm-sandbox` / `swarm-drivers`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxPolicy {
    pub mode: SandboxMode,
    pub read_only: bool,
    pub writable_worktree: String,
    pub extra_writable_caches: Vec<String>,
    pub denied_read_paths: Vec<String>,
    /// Narrow agent session/log dirs (e.g. `~/.claude/projects`) that stay writable even under
    /// `read_only`; never config files. Empty for checks and blind turns.
    #[serde(default)]
    pub writable_session_dirs: Vec<String>,
    /// Files readable again inside a `denied_read_paths` entry (a turn's own MCP config in the
    /// otherwise unreadable `<hub_home>/mcp`).
    #[serde(default)]
    pub allowed_read_paths: Vec<String>,
}

impl SandboxPolicy {
    /// No OS sandbox: `worktree` is recorded but nothing is confined.
    pub fn off(worktree: impl Into<String>) -> Self {
        Self {
            mode: SandboxMode::Off,
            read_only: false,
            writable_worktree: worktree.into(),
            extra_writable_caches: Vec::new(),
            denied_read_paths: Vec::new(),
            writable_session_dirs: Vec::new(),
            allowed_read_paths: Vec::new(),
        }
    }
}
