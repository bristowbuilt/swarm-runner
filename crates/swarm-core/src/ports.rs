use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::gates::{DecisionKind, DecisionStatus, ProofKind, ProofRecord};
use crate::ids::{CommitSha, DecisionCardId, MemberName, RepoId, RunId, TicketId, TreeOid};
use crate::scheduler_types::RunState;
use crate::ticket::TicketState;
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
    /// Explicit argv override for the driver binary (from `RoleModelOverride::command`).
    pub command: Option<Vec<String>>,
    pub env: BTreeMap<String, String>,
    pub prompt: String,
    pub session_id: Option<String>,
    pub sandbox: SandboxPolicy,
}

/// Terminal classification of one agent turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    Completed,
    Failed(String),
    TimedOut,
    Cancelled,
    QuotaExhausted,
}

/// Result returned by `swarm-drivers` after a single turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnOutcome {
    pub session_id: Option<String>,
    pub final_text: String,
    pub status: TurnStatus,
    pub usage: UsageMetrics,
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
    pub kind: ProofKind,
    pub commit_sha: CommitSha,
    pub code_tree_oid: TreeOid,
    pub status: CheckStatus,
    pub summary: String,
    pub output_excerpt: Option<String>,
    pub duration_ms: u64,
}

impl CheckOutcome {
    pub fn into_proof_record(
        self,
        ticket_id: Option<TicketId>,
        actor: MemberName,
        timestamp_utc: String,
    ) -> ProofRecord {
        ProofRecord {
            ticket_id,
            kind: self.kind,
            commit_sha: self.commit_sha,
            code_tree_oid: self.code_tree_oid,
            actor,
            passed: self.status == CheckStatus::Passed,
            summary: self.summary,
            created_at_utc: timestamp_utc,
        }
    }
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
    FastForwarded {
        run_root_head: CommitSha,
        code_tree_oid: TreeOid,
    },
    Merged {
        run_root_head: CommitSha,
        code_tree_oid: TreeOid,
    },
    Conflict(String),
}

/// Per-role or default model selection override.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoleModelOverride {
    pub driver: DriverKind,
    pub provider: String,
    pub model: String,
    pub command: Option<Vec<String>>,
}

/// `[project]` table of a config layer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectConfigLayer {
    pub name: Option<String>,
    pub rigour: Option<Rigour>,
    pub jigs: Option<Vec<String>>,
}

/// `[sandbox]` table of a config layer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SandboxConfigLayer {
    pub mode: Option<SandboxMode>,
    pub extra_writable_caches: Option<Vec<String>>,
}

/// `[budget]` table of a config layer.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BudgetConfigLayer {
    pub max_cost_usd: Option<f64>,
    pub max_turns_per_worker: Option<u32>,
    pub max_concurrent_agent_turns: Option<usize>,
    pub max_concurrent_build_jobs: Option<usize>,
}

/// `[ratchet]` table of a config layer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RatchetConfigLayer {
    pub exclude_dirs: Option<Vec<String>>,
    pub max_file_lines: Option<usize>,
}

/// `[models]` table of a config layer: a default plus per-role overrides.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelsConfigLayer {
    pub default: Option<RoleModelOverride>,
    pub roles: BTreeMap<RoleId, RoleModelOverride>,
}

/// Sparse hierarchical config layer (global or per-repo `.swarm.toml`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ConfigLayer {
    pub project: ProjectConfigLayer,
    pub sandbox: SandboxConfigLayer,
    pub budget: BudgetConfigLayer,
    pub ratchet: RatchetConfigLayer,
    pub models: ModelsConfigLayer,
}

/// Resolved file-size ratchet settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RatchetConfig {
    pub exclude_dirs: Vec<String>,
    pub max_file_lines: usize,
}

impl Default for RatchetConfig {
    fn default() -> Self {
        Self {
            exclude_dirs: Vec::new(),
            max_file_lines: 500,
        }
    }
}

/// Fully resolved configuration after deep-merging defaults -> global -> repo.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EffectiveConfig {
    pub rigour: Rigour,
    pub jigs: Vec<String>,
    pub sandbox_mode: SandboxMode,
    pub budget: BudgetConfig,
    pub ratchet: RatchetConfig,
    pub extra_writable_caches: Vec<String>,
    pub default_model: Option<RoleModelOverride>,
    pub role_models: BTreeMap<RoleId, RoleModelOverride>,
}

/// Deep-merges built-in defaults, `~/.swarm-runner/config.toml`, and `<repo>/.swarm.toml`,
/// then validates the resolved budget and ratchet limits.
pub fn merge_config_layers(
    base: &EffectiveConfig,
    global: &ConfigLayer,
    repo: &ConfigLayer,
) -> Result<EffectiveConfig, CoreError> {
    let mut resolved = base.clone();
    apply_layer(&mut resolved, global);
    apply_layer(&mut resolved, repo);
    validate_cost_cap(resolved.budget.max_cost_usd)?;
    let budget = &resolved.budget;
    if budget.max_turns_per_worker == 0
        || budget.max_concurrent_agent_turns == 0
        || budget.max_concurrent_build_jobs == 0
        || resolved.ratchet.max_file_lines == 0
    {
        return Err(CoreError::InvalidConfig(
            "max_turns_per_worker, max_concurrent_agent_turns, max_concurrent_build_jobs, and max_file_lines must be > 0"
                .to_owned(),
        ));
    }
    Ok(resolved)
}

fn union_into(target: &mut Vec<String>, extra: Option<&Vec<String>>) {
    for item in extra.into_iter().flatten() {
        if !target.contains(item) {
            target.push(item.clone());
        }
    }
}

fn apply_layer(target: &mut EffectiveConfig, layer: &ConfigLayer) {
    if let Some(rigour) = layer.project.rigour {
        target.rigour = rigour;
    }
    if let Some(jigs) = &layer.project.jigs {
        target.jigs.clone_from(jigs);
    }
    if let Some(mode) = layer.sandbox.mode {
        target.sandbox_mode = mode;
    }
    union_into(
        &mut target.extra_writable_caches,
        layer.sandbox.extra_writable_caches.as_ref(),
    );
    let budget = &layer.budget;
    if let Some(max_cost_usd) = budget.max_cost_usd {
        target.budget.max_cost_usd = Some(max_cost_usd);
    }
    if let Some(turns) = budget.max_turns_per_worker {
        target.budget.max_turns_per_worker = turns;
    }
    if let Some(concurrent_turns) = budget.max_concurrent_agent_turns {
        target.budget.max_concurrent_agent_turns = concurrent_turns;
    }
    if let Some(concurrent_builds) = budget.max_concurrent_build_jobs {
        target.budget.max_concurrent_build_jobs = concurrent_builds;
    }
    union_into(
        &mut target.ratchet.exclude_dirs,
        layer.ratchet.exclude_dirs.as_ref(),
    );
    if let Some(max_file_lines) = layer.ratchet.max_file_lines {
        target.ratchet.max_file_lines = max_file_lines;
    }
    if let Some(default_model) = &layer.models.default {
        target.default_model = Some(default_model.clone());
    }
    for (role, model) in &layer.models.roles {
        target.role_models.insert(*role, model.clone());
    }
}

/// Persisted registered repository (`swarm-store`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoRecord {
    pub id: RepoId,
    pub name: String,
    pub path: String,
    pub created_at_utc: String,
}

/// Persisted run summary row (`swarm-store`); the full state lives in `RunSnapshot`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRecord {
    pub id: RunId,
    pub repo_id: RepoId,
    pub title: String,
    pub goal: String,
    pub rigour: Rigour,
    pub state: RunState,
    pub base_sha: CommitSha,
    pub created_at_utc: String,
    pub updated_at_utc: String,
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
        run_id: RunId,
        card_id: DecisionCardId,
        approved: bool,
        choice: Option<String>,
        note: Option<String>,
        new_max_cost_usd: Option<f64>,
        new_max_turns_per_worker: Option<u32>,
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
        state: RunState,
    },
    MemberUpdated {
        run_id: RunId,
        member: MemberRecord,
    },
    TicketStateChanged {
        run_id: RunId,
        ticket_id: TicketId,
        state: TicketState,
    },
    DecisionOpened {
        run_id: RunId,
        card_id: DecisionCardId,
        kind: DecisionKind,
    },
    DecisionResolved {
        run_id: RunId,
        card_id: DecisionCardId,
        status: DecisionStatus,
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
