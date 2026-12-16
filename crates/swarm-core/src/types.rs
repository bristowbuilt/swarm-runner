use std::fmt;

use serde::{Deserialize, Serialize};

use crate::ids::{MemberName, TicketId};

/// Maximum files allowed on a `Rigour::Tweak` run.
pub const MAX_TWEAK_FILES: usize = 8;

/// Single linear rigor dial replacing v1's mode × tier matrix and Mechanic path.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Rigour {
    /// Small fix (<= 8 files): 1 builder in isolated `run-root`, full check passes.
    Tweak,
    /// Well-defined feature/bugfix: per-ticket diff review + full check on HEAD.
    Fast,
    /// Default production rigor: locked PDD specs + per-ticket review + 2-judge blind council.
    #[default]
    Standard,
    /// High-stakes changes: `Standard` plus mandatory TLA+/TLC formal check.
    Formal,
}

impl Rigour {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tweak => "tweak",
            Self::Fast => "fast",
            Self::Standard => "standard",
            Self::Formal => "formal",
        }
    }

    pub const fn requires_spec(self) -> bool {
        matches!(self, Self::Standard | Self::Formal)
    }

    pub const fn requires_ticket_review(self) -> bool {
        matches!(self, Self::Fast | Self::Standard | Self::Formal)
    }

    pub const fn requires_blind_council(self) -> bool {
        matches!(self, Self::Standard | Self::Formal)
    }

    pub const fn requires_formal_check(self) -> bool {
        matches!(self, Self::Formal)
    }

    pub const fn max_tweak_files(self) -> Option<usize> {
        match self {
            Self::Tweak => Some(MAX_TWEAK_FILES),
            Self::Fast | Self::Standard | Self::Formal => None,
        }
    }
}

/// Exactly five first-class swarm roles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoleId {
    Coordinator,
    Scout,
    SpecAuthor,
    Builder,
    Verifier,
}

impl RoleId {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Coordinator => "coordinator",
            Self::Scout => "scout",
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
    SpecReview,
    DiffReview,
    BlindJudge,
    TraceAudit,
    Visual,
    Formal,
    Qa,
}

impl VerifierLens {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SpecReview => "spec_review",
            Self::DiffReview => "diff_review",
            Self::BlindJudge => "blind_judge",
            Self::TraceAudit => "trace_audit",
            Self::Visual => "visual",
            Self::Formal => "formal",
            Self::Qa => "qa",
        }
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
}

impl MemberRecord {
    pub const fn is_blind(&self) -> bool {
        self.blinded
    }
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

/// Classifies a `(provider, model)` pair into its model family.
pub fn classify_model_family(provider: &str, model: &str) -> ModelFamily {
    let p = provider.trim().to_ascii_lowercase();
    let m = model.trim().to_ascii_lowercase();
    let combined = format!("{p} {m}");

    if combined.contains("claude")
        || combined.contains("anthropic")
        || combined.contains("opus")
        || combined.contains("sonnet")
        || combined.contains("haiku")
        || combined.contains("fable")
    {
        return ModelFamily::Claude;
    }
    if combined.contains("codex")
        || combined.contains("openai")
        || combined.contains("gpt-")
        || combined.contains("gpt5")
        || combined.contains("o1-")
        || combined.contains("o3")
        || combined.contains("o4")
    {
        return ModelFamily::OpenAi;
    }
    if combined.contains("gemini")
        || combined.contains("antigravity")
        || combined.contains("google")
        || combined.contains("carbon")
        || combined.contains("neon")
        || combined.contains("hydrogen")
    {
        return ModelFamily::Gemini;
    }
    if combined.contains("deepseek") {
        return ModelFamily::DeepSeek;
    }
    let fallback = if p.is_empty() { m } else { p };
    ModelFamily::Other(fallback)
}

/// Selects the first `(provider, model)` candidate from a distinct model family.
pub fn select_distinct_family(
    exclude: &ModelFamily,
    candidates: &[(String, String)],
) -> Option<(String, String)> {
    candidates
        .iter()
        .find(|(provider, model)| classify_model_family(provider, model) != *exclude)
        .cloned()
}

/// Host concurrency limits and per-run/per-worker pause thresholds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BudgetConfig {
    pub max_cost_usd: Option<f64>,
    pub max_turns_per_worker: u32,
    pub max_concurrent_agent_turns: usize,
    pub max_concurrent_build_jobs: usize,
}

impl Default for BudgetConfig {
    fn default() -> Self {
        Self {
            max_cost_usd: None,
            max_turns_per_worker: 40,
            max_concurrent_agent_turns: 8,
            max_concurrent_build_jobs: 4,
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
        if let Some(limit_usd) = self.max_cost_usd
            && total_cost_usd >= limit_usd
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
        self.cost_usd = match (self.cost_usd, other.cost_usd) {
            (Some(a), Some(b)) => Some(a + b),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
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

/// Subprocess write-isolation policy passed from core into `swarm-sandbox` / `swarm-drivers`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxPolicy {
    pub mode: SandboxMode,
    pub writable_worktree: String,
    pub extra_writable_caches: Vec<String>,
}
