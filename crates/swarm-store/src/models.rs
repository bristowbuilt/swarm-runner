//! Row models for `hub.db` and the operational (non-snapshot) tables of `run.db`.

use serde::{Deserialize, Serialize};
use swarm_core::council::ReviewCoverage;
use swarm_core::gates::DecisionCard;
use swarm_core::ids::{CommitSha, MemberName, RepoId, RunId, TicketId};
use swarm_core::ports::{DomainEvent, RepoRecord, RunRecord, TurnStatus};
use swarm_core::scheduler::RunState;
use swarm_core::types::{MemberRecord, Rigour, RoleId, UsageMetrics};

/// Full `hub.db` `repos` row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HubRepoEntry {
    pub id: RepoId,
    pub name: String,
    pub path: String,
    pub default_base_branch: String,
    pub github_enabled: bool,
    pub created_at_utc: String,
}

impl HubRepoEntry {
    pub fn to_repo_record(&self) -> RepoRecord {
        RepoRecord {
            id: self.id.clone(),
            name: self.name.clone(),
            path: self.path.clone(),
            created_at_utc: self.created_at_utc.clone(),
        }
    }
}

/// Full `hub.db` `runs` row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HubRunEntry {
    pub id: RunId,
    pub repo_id: RepoId,
    pub title: String,
    pub goal: String,
    pub rigour: Rigour,
    pub state: RunState,
    pub base_branch: String,
    pub base_sha: CommitSha,
    pub run_branch: String,
    pub run_root_path: String,
    pub max_cost_usd: Option<f64>,
    pub max_turns_per_worker: u32,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_cost_usd: Option<f64>,
    pub created_at_utc: String,
    pub updated_at_utc: String,
    pub finished_at_utc: Option<String>,
    /// When the run branch was applied onto the repo's base branch (local landing).
    pub applied_at_utc: Option<String>,
}

impl HubRunEntry {
    pub fn to_run_record(&self) -> RunRecord {
        RunRecord {
            id: self.id.clone(),
            repo_id: self.repo_id.clone(),
            title: self.title.clone(),
            goal: self.goal.clone(),
            rigour: self.rigour,
            state: self.state,
            base_sha: self.base_sha.clone(),
            created_at_utc: self.created_at_utc.clone(),
            updated_at_utc: self.updated_at_utc.clone(),
        }
    }
}

/// `hub.db` `decision_cards` row: the card plus its persistence timestamps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubDecisionEntry {
    pub card: DecisionCard,
    pub created_at_utc: String,
    pub resolved_at_utc: Option<String>,
}

/// Lifecycle of a PR babysitter watcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrBabysitterState {
    Watching,
    Fixing,
    /// Green and reviewed: waiting for a human to merge.
    Ready,
    Merged,
    Closed,
    Failed,
}

/// `hub.db` `pr_babysitters` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrBabysitterRecord {
    pub id: String,
    pub repo_id: RepoId,
    pub run_id: Option<RunId>,
    pub pr_number: u64,
    pub head_sha: CommitSha,
    pub base_branch: String,
    pub state: PrBabysitterState,
    pub fix_rounds_used: u32,
    pub max_fix_rounds: u32,
    pub last_error: Option<String>,
    pub updated_at_utc: String,
}

/// `run.db` `members` row. The resumable session id lives in `record.session_id`;
/// `auth_token` is the member's MCP bearer token and never leaves the store
/// through `RunSnapshot`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemberSessionRow {
    pub record: MemberRecord,
    pub auth_token: String,
    /// Cumulative spend attributed to `record.session_id` (reset to `0.0` when `session_id`
    /// clears or changes).
    #[serde(default)]
    pub session_cost_usd: f64,
}

/// `run.db` `turn_usage` row: the durable record of one agent turn attempt, written however
/// it ended (completed, failed, timed out, cancelled).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnUsageRow {
    /// The `run.db` row id (step `turn-<id>`); 0 on a row not yet recorded.
    #[serde(default)]
    pub id: i64,
    pub member: MemberName,
    /// `None` only on rows written before the role was recorded.
    #[serde(default)]
    pub role: Option<RoleId>,
    pub ticket_id: Option<TicketId>,
    pub provider: String,
    pub model: String,
    pub usage: UsageMetrics,
    pub outcome: TurnStatus,
    /// Tail of the turn's final text (bounded by the engine).
    #[serde(default)]
    pub final_text: String,
    /// Bounded provider error or quota notice when a turn ended on an error.
    #[serde(default)]
    pub error_message: Option<String>,
    /// File review coverage for reviewer turns (blind judge, diff review).
    #[serde(default)]
    pub review_coverage: Option<ReviewCoverage>,
    pub created_at_utc: String,
}

/// `run.db` `messages` row (board / steering channel message).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardMessage {
    pub seq: i64,
    pub channel: String,
    pub sender: String,
    pub body: String,
    pub created_at_utc: String,
}

/// `run.db` `events` row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredEvent {
    pub seq: i64,
    pub event: DomainEvent,
    pub created_at_utc: String,
}
