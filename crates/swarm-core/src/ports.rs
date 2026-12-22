use core::time::Duration;
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::baseline::FailureSignature;
use crate::controls::{ModelReassignment, ReducedCouncilRecord};
use crate::gates::{DecisionKind, DecisionStatus, ProofKind};
use crate::ids::{CommitSha, DecisionCardId, MemberName, RepoId, RunId, TicketId, TreeOid};
use crate::scheduler_types::RunState;
use crate::ticket::TicketState;
use crate::types::{MemberRecord, Rigour, RoleId, SandboxPolicy, UsageMetrics, VerifierLens};

pub use crate::config::{
    BudgetConfigLayer, ChecksConfig, ChecksConfigLayer, ConfigLayer, EffectiveConfig, EnvConfig,
    EnvConfigLayer, ModelsConfigLayer, PlanningConfig, PlanningConfigLayer, ProjectConfigLayer,
    RatchetConfig, RatchetConfigLayer, ResolvedRunModels, ReviewConfig, ReviewConfigLayer,
    RoleModelOverride, RunModelSpec, RunModelsConfig, SandboxConfigLayer, merge_config_layers,
    validate_cost_cap,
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
    /// Cumulative spend (in microdollars, `1_000_000 = $1.00`) already attributed to earlier
    /// turns of `session_id`, so drivers reporting running session totals never double-count
    /// after a Hub restart.
    #[serde(default)]
    pub prior_session_cost_micros: Option<u64>,
    pub sandbox: SandboxPolicy,
    /// Inactivity watchdog: a turn that writes nothing (stdout or stderr) for this long ends
    /// as `TurnStatus::Stalled`. `None` turns the watchdog off.
    #[serde(default)]
    pub inactivity_timeout: Option<Duration>,
}

/// Who a failed step blames: the code under work, or the machine or provider running it.
/// Decided once where the failure is observed (check runner, driver) through the step's
/// status; the scheduler routes on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Fault {
    /// A test, lint or build failed because of the change: the fix path handles it.
    Work,
    /// A missing tool, broken environment, exhausted quota, silent or crashed agent: the run
    /// pauses and asks the owner; no fix ticket, no builder or review round spent.
    Environment,
}

/// Canonical error prefix for an ACP turn that ended with empty output after one or more
/// permission requests were refused.
pub const REFUSED_TOOL_ERROR_PREFIX: &str =
    "ACP turn produced no output after refused tool call(s): ";

/// Returns `true` when `msg` is a refused-tool abort error produced by the driver.
pub fn is_refused_tool_error(msg: &str) -> bool {
    msg.trim_start().starts_with(REFUSED_TOOL_ERROR_PREFIX)
}

/// A driver completed without delivering a reply through either supported channel.
pub const EMPTY_RESPONSE_ERROR: &str =
    "Empty response: no assistant text or accepted MCP submission";

/// Terminal classification of one agent turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    Completed,
    Failed(String),
    TimedOut,
    Cancelled,
    QuotaExhausted,
    /// The agent wrote nothing for its inactivity limit.
    Stalled,
}

impl TurnStatus {
    /// Every unfinished turn is the environment's fault: a turn's work is judged by its
    /// completed reply, never by how its process ended.
    pub const fn fault(&self) -> Option<Fault> {
        match self {
            Self::Completed | Self::Cancelled => None,
            Self::Failed(_) | Self::TimedOut | Self::QuotaExhausted | Self::Stalled => {
                Some(Fault::Environment)
            }
        }
    }
}

/// Result returned by `swarm-drivers` after a single turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnOutcome {
    pub session_id: Option<String>,
    pub final_text: String,
    pub status: TurnStatus,
    pub usage: UsageMetrics,
    /// Bounded provider error or quota notice when a turn ended on an error (kept even when
    /// `final_text` holds earlier assistant text).
    #[serde(default)]
    pub error: Option<String>,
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

impl CheckStatus {
    pub const fn fault(self) -> Option<Fault> {
        match self {
            Self::Passed => None,
            Self::Failed => Some(Fault::Work),
            Self::MissingTool | Self::EnvironmentFailure => Some(Fault::Environment),
        }
    }

    /// The status of a suite holding both parts.
    /// `MissingTool` > `Failed` > `EnvironmentFailure` > `Passed`:
    /// a confirmed code failure (`Failed`) is never masked by a concurrent timeout or
    /// transient `EnvironmentFailure` in another jig or command, while `MissingTool` still
    /// surfaces a missing host dependency.
    #[must_use]
    pub const fn worst(self, other: Self) -> Self {
        const fn rank(s: CheckStatus) -> u8 {
            match s {
                CheckStatus::Passed => 0,
                CheckStatus::EnvironmentFailure => 1,
                CheckStatus::Failed => 2,
                CheckStatus::MissingTool => 3,
            }
        }
        if rank(other) > rank(self) {
            other
        } else {
            self
        }
    }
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
    /// Variable names (never values) present in the check's declared environment.
    #[serde(default)]
    pub env_keys: Vec<String>,
    /// Commit a `ProjectCheck` produced by committing artifacts excluded from
    /// `code_tree_oid` (e.g. `.swarm/formal/**`); `None` when the check committed nothing.
    pub artifact_commit: Option<CommitSha>,
    /// Structured failure fingerprint computed from the check's full unclipped output before
    /// display excerpts are truncated.
    #[serde(default)]
    pub failure_signature: Option<FailureSignature>,
}

/// Bytes of a step's output quoted in exceptions and decision cards (the record keeps more).
pub const DETAIL_OUTPUT_BYTES: usize = 4 * 1024;

/// Bytes of a card body a `DomainEvent::DecisionOpened` carries.
pub const DECISION_EXCERPT_BYTES: usize = 512;

/// The last `max_bytes` of `text`, cut on a char boundary: errors are printed last.
pub fn tail(text: &str, max_bytes: usize) -> &str {
    let mut cut = text.len().saturating_sub(max_bytes);
    while !text.is_char_boundary(cut) {
        cut = cut.saturating_add(1);
    }
    text.get(cut..).unwrap_or(text)
}

/// What whoever acts on a failed check is told: `head` (status and summary) plus the tail
/// of its output.
pub fn check_failure_detail(head: &str, output: Option<&str>) -> String {
    let mut detail = head.to_owned();
    if let Some(out) = output.map(str::trim).filter(|o| !o.is_empty()) {
        detail.push_str("\n--- output (tail) ---\n");
        detail.push_str(tail(out, DETAIL_OUTPUT_BYTES));
    }
    detail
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

/// Post-merge state of `run-root`, reported by `swarm-git` after a ticket or council fix merge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRootState {
    pub run_root_head: CommitSha,
    pub code_tree_oid: TreeOid,
    /// Commits in `base_sha..run_root_head` not covered by a ticket sign-off, computed by `swarm-git`.
    pub unreviewed_commits: u32,
    /// Files changed across `base_sha..run_root_head`, computed by `swarm-git`.
    pub changed_file_count: usize,
    /// MUST be the complete post-merge map of git blob OIDs on `run_root_head` for **all**
    /// locked spec test files across `snapshot.specs` (not just the merging ticket's spec);
    /// any locked path missing from this map is treated as tampered.
    pub spec_file_hashes: BTreeMap<String, CommitSha>,
}

/// Outcome of attempting to merge one ticket commit onto `run-root`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeOutcome {
    FastForwarded(RunRootState),
    Merged(RunRootState),
    Conflict(String),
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
        /// What the owner is asked, in plain words (the card body has the evidence).
        #[serde(default)]
        title: String,
        /// The end of the card body (where its error is), at most
        /// [`DECISION_EXCERPT_BYTES`]: enough for a notice, never the whole record.
        #[serde(default)]
        excerpt: String,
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
        /// Owner-decision and CLI-waived gate codes, persisted for audit.
        waived_gates: Vec<String>,
    },
    RunError {
        run_id: RunId,
        error: String,
    },
    StepRerunRequested {
        run_id: RunId,
        step_id: String,
        actor: String,
    },
    ModelReassigned {
        run_id: RunId,
        reassignment: ModelReassignment,
    },
    CouncilReduced {
        run_id: RunId,
        record: ReducedCouncilRecord,
    },
}
