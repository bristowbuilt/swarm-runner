use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::ids::{CommitSha, DecisionCardId, MemberName, RepoId, RunId, TicketId, TreeOid};
use crate::types::{
    BudgetConfig, MemberRecord, Rigour, RoleId, SandboxMode, SandboxPolicy, UsageMetrics,
    VerifierLens,
};

/// Supported agent execution backends salvaged into `swarm-drivers`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriverKind {
    ClaudeCli,
    CodexCli,
    PiRpc,
    Acp,
}

/// Request sent to `swarm-drivers` to execute one agent turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnRequest {
    pub run_id: RunId,
    pub member: MemberName,
    pub role: RoleId,
    pub lens: Option<VerifierLens>,
    pub blinded: bool,
    pub driver: DriverKind,
    pub provider: String,
    pub model: String,
    pub workspace_path: String,
    pub prompt: String,
    pub session_id: Option<String>,
    pub sandbox: SandboxPolicy,
    pub read_only: bool,
}

/// Result returned by `swarm-drivers` after a single turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnOutcome {
    pub session_id: Option<String>,
    pub final_text: String,
    pub quota_exhausted: bool,
    pub usage: UsageMetrics,
}

/// Depth of a deterministic project/jig verification run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckMode {
    Fast,
    Full,
}

/// Execution classification of a check or `ProjectCheck` run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Passed,
    Failed,
    MissingTool,
    EnvironmentFailure,
}

/// Output emitted by `swarm-checks` for a check run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckOutcome {
    pub mode: CheckMode,
    pub status: CheckStatus,
    pub code_tree_oid: TreeOid,
    pub summary: String,
    pub duration_ms: u64,
}

/// Activation condition for a pluggable `ProjectCheck`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectCheckTrigger {
    Always,
    RigourAtLeast(Rigour),
    PathGlob(String),
    OptInFlag(String),
}

/// Metadata descriptor for a registered `ProjectCheck` plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectCheckSpec {
    pub id: String,
    pub description: String,
    pub trigger: ProjectCheckTrigger,
}

/// How a completed run's `swarm/<run-id>` branch lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LandingMode {
    LocalApply,
    GitHubPr,
}

/// Outcome of attempting to merge one ticket commit onto `run-root`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeOutcome {
    FastForwarded(CommitSha),
    MergedAndVerified(CommitSha),
    Conflict(String),
    IntegrationCheckFailed(String),
}

/// Per-role or default model selection override.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleModelOverride {
    pub driver: DriverKind,
    pub provider: String,
    pub model: String,
}

/// Sparse hierarchical config layer (global or per-repo `.swarm.toml`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ConfigLayer {
    pub rigour: Option<Rigour>,
    pub sandbox_mode: Option<SandboxMode>,
    pub max_cost_usd: Option<f64>,
    pub max_turns_per_worker: Option<u32>,
    pub max_concurrent_agent_turns: Option<usize>,
    pub max_concurrent_build_jobs: Option<usize>,
    #[serde(default)]
    pub extra_writable_caches: Vec<String>,
    pub default_model: Option<RoleModelOverride>,
    #[serde(default)]
    pub role_models: BTreeMap<RoleId, RoleModelOverride>,
}

/// Fully resolved configuration after deep-merging defaults -> global -> repo.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EffectiveConfig {
    pub rigour: Rigour,
    pub sandbox_mode: SandboxMode,
    pub budget: BudgetConfig,
    pub extra_writable_caches: Vec<String>,
    pub default_model: Option<RoleModelOverride>,
    pub role_models: BTreeMap<RoleId, RoleModelOverride>,
}

/// Deep-merges built-in defaults, `~/.swarm-runner/config.toml`, and `<repo>/.swarm.toml`.
pub fn merge_config_layers(
    base: &EffectiveConfig,
    global: &ConfigLayer,
    repo: &ConfigLayer,
) -> EffectiveConfig {
    let mut resolved = base.clone();
    apply_layer(&mut resolved, global);
    apply_layer(&mut resolved, repo);
    resolved
}

fn apply_layer(target: &mut EffectiveConfig, layer: &ConfigLayer) {
    if let Some(rigour) = layer.rigour {
        target.rigour = rigour;
    }
    if let Some(sandbox) = layer.sandbox_mode {
        target.sandbox_mode = sandbox;
    }
    if let Some(max_cost_usd) = layer.max_cost_usd {
        target.budget.max_cost_usd = Some(max_cost_usd);
    }
    if let Some(turns) = layer.max_turns_per_worker {
        target.budget.max_turns_per_worker = turns;
    }
    if let Some(concurrent_turns) = layer.max_concurrent_agent_turns {
        target.budget.max_concurrent_agent_turns = concurrent_turns;
    }
    if let Some(concurrent_builds) = layer.max_concurrent_build_jobs {
        target.budget.max_concurrent_build_jobs = concurrent_builds;
    }
    for cache in &layer.extra_writable_caches {
        if !target.extra_writable_caches.contains(cache) {
            target.extra_writable_caches.push(cache.clone());
        }
    }
    if let Some(default_model) = &layer.default_model {
        target.default_model = Some(default_model.clone());
    }
    for (role, model) in &layer.role_models {
        target.role_models.insert(*role, model.clone());
    }
}

/// Typed write commands exposed uniformly by `AppService` (CLI, HTTP, `hub-mcp`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum AppCommand {
    RegisterRepo {
        path: String,
        name: Option<String>,
    },
    LaunchRun {
        repo_id: RepoId,
        title: String,
        goal: String,
        rigour: Rigour,
        max_cost_usd: Option<f64>,
        allow_cli_override: bool,
    },
    PauseRun {
        run_id: RunId,
    },
    ResumeRun {
        run_id: RunId,
    },
    StopRun {
        run_id: RunId,
    },
    SteerTarget {
        run_id: RunId,
        channel: String,
        message: String,
    },
    RetryTicket {
        run_id: RunId,
        ticket_id: TicketId,
    },
    CancelTicket {
        run_id: RunId,
        ticket_id: TicketId,
    },
    ResolveDecision {
        card_id: DecisionCardId,
        approved: bool,
        choice: Option<String>,
        note: Option<String>,
    },
    ApplyRun {
        run_id: RunId,
    },
    PruneWorkspaces {
        repo_id: Option<RepoId>,
        older_than_days: Option<u32>,
    },
}

/// Typed read queries exposed uniformly by `AppService`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "query", rename_all = "snake_case")]
pub enum AppQuery {
    ListRepos,
    ListRuns { repo_id: Option<RepoId> },
    RunSnapshot { run_id: RunId },
    ListDecisions { run_id: Option<RunId> },
    Doctor { repo_id: Option<RepoId> },
}

/// Streamed domain events emitted by `swarm-engine` to storage, UI `WebSockets`, and `swarm-github`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum DomainEvent {
    RunStateChanged {
        run_id: RunId,
        state: String,
    },
    MemberUpdated {
        run_id: RunId,
        member: MemberRecord,
    },
    TicketStateChanged {
        run_id: RunId,
        ticket_id: TicketId,
        state: String,
    },
    UsageRecorded {
        run_id: RunId,
        member: MemberName,
        usage: UsageMetrics,
    },
    RunCompleted {
        run_id: RunId,
        repo_id: RepoId,
        head_sha: CommitSha,
    },
    RunError {
        run_id: RunId,
        error: String,
    },
}

/// Validates a non-empty budget cap (`> 0.0` and finite) when configured.
pub fn validate_cost_cap(cap: Option<f64>) -> Result<Option<f64>, CoreError> {
    match cap {
        None => Ok(None),
        Some(v) if v.is_finite() && v > 0.0 => Ok(Some(v)),
        Some(v) => Err(CoreError::InvalidConfig(format!(
            "max_cost_usd must be a positive finite number (got {v})"
        ))),
    }
}
