//! The locked HTTP / WebSocket / MCP contract of the Hub. Every route takes and returns these.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use swarm_core::baseline::FailureSignature;
use swarm_core::controls::{
    ModelReassignment, ModelReassignmentInput, ModelTarget, RunControlsView,
};
use swarm_core::council::CouncilRound;
use swarm_core::gates::ProofRecord;
use swarm_core::ids::{CommitSha, MemberName, RepoId, RunId, TreeOid};
use swarm_core::ports::{CheckStatus, DriverKind};
use swarm_core::scheduler::RunSnapshot;
use swarm_core::types::{MemberRecord, Rigour};
use swarm_drivers::providers::ProviderHealth;
use swarm_git::{ApplyOutcome, GcReport};
use swarm_github::PrAction;
use swarm_store::{
    BoardMessage, HubDecisionEntry, HubRepoEntry, HubRunEntry, PrBabysitterRecord, TurnUsageRow,
};

/// `service` field every Hub reports on `GET /health`.
pub const HUB_SERVICE: &str = "swarm-runner-hub";

/// `GET /health`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthResponse {
    pub ok: bool,
    pub service: String,
    pub version: String,
    pub hub_home: String,
    pub active_runs: usize,
}

/// `GET /api/repos`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReposResponse {
    pub repos: Vec<HubRepoEntry>,
}

/// `POST /api/repos`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisterRepoRequest {
    pub path: String,
    #[serde(default)]
    pub name: Option<String>,
}

/// `PATCH /api/repos/{id}`: only the fields given change.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateRepoRequest {
    #[serde(default)]
    pub github_enabled: Option<bool>,
    #[serde(default)]
    pub default_base_branch: Option<String>,
}

/// `GET /api/runs`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunsResponse {
    pub runs: Vec<HubRunEntry>,
}

/// `POST /api/runs`. An empty `title` is derived from the goal.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LaunchRunRequest {
    pub repo_id: RepoId,
    #[serde(default)]
    pub title: String,
    pub goal: String,
    #[serde(default)]
    pub rigour: Rigour,
    #[serde(default)]
    pub max_cost_usd: Option<f64>,
    /// Opt-in project check flags (`benchmark`, `visual`, ...).
    #[serde(default)]
    pub opt_in_flags: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LaunchRunResponse {
    pub run_id: RunId,
    #[serde(default)]
    pub max_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_ceiling_note: Option<String>,
}

/// `GET /api/runs/{id}/snapshot`: everything the run view shows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunSnapshotResponse {
    pub run: HubRunEntry,
    pub snapshot: RunSnapshot,
    pub members: Vec<MemberRecord>,
    pub messages: Vec<BoardMessage>,
    pub turn_usage: Vec<TurnUsageRow>,
    pub council_rounds: Vec<CouncilRound>,
    #[serde(default)]
    pub controls: RunControlsView,
    /// Plain-English summary of whether a dollar cost ceiling is in force and how many
    /// turns reported no cost.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_notice: Option<String>,
}

/// Optional body of `POST /api/runs/{id}/steps/{step_id}/rerun`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RerunStepRequest {
    #[serde(default)]
    pub actor: Option<String>,
}

/// `POST /api/runs/{id}/models/reassign`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReassignModelRequest {
    pub target: ModelTarget,
    #[serde(default)]
    pub driver: Option<DriverKind>,
    pub provider: String,
    pub model: String,
    #[serde(default)]
    pub override_family_rule: bool,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub actor: Option<String>,
}

/// `POST /api/runs/{id}/steer`. `channel` is `all` or a member name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SteerRequest {
    #[serde(default = "all_channel")]
    pub channel: String,
    pub message: String,
}

fn all_channel() -> String {
    "all".to_owned()
}

/// `POST /api/runs/{id}/decisions/{card_id}/resolve`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ResolveDecisionRequest {
    pub approved: bool,
    #[serde(default)]
    pub choice: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub new_max_cost_usd: Option<f64>,
    #[serde(default)]
    pub new_max_turns_per_worker: Option<u32>,
    #[serde(default)]
    pub reassign: Option<ModelReassignmentInput>,
    #[serde(default)]
    pub drop_judge: Option<MemberName>,
}

/// `GET /api/decisions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionsResponse {
    pub decisions: Vec<HubDecisionEntry>,
}

/// `POST /api/runs/{id}/pr-land`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrLandRequest {
    #[serde(default)]
    pub draft: bool,
}

/// `POST /api/pr-babysitters`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartBabysitterRequest {
    pub repo_id: RepoId,
    pub pr_number: u64,
    #[serde(default)]
    pub run_id: Option<RunId>,
    #[serde(default = "default_fix_rounds")]
    pub max_fix_rounds: u32,
}

/// Fix rounds a babysitter may spend unless told otherwise.
pub const DEFAULT_MAX_FIX_ROUNDS: u32 = 3;

const fn default_fix_rounds() -> u32 {
    DEFAULT_MAX_FIX_ROUNDS
}

/// `GET /api/pr-babysitters`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BabysittersResponse {
    pub babysitters: Vec<PrBabysitterRecord>,
}

/// `POST /api/pr-babysitters/{id}/step`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BabysitterStepResponse {
    pub action: PrAction,
    pub record: PrBabysitterRecord,
}

/// `POST /api/gc`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcRequest {
    #[serde(default)]
    pub repo_id: Option<RepoId>,
    #[serde(default)]
    pub older_than_days: Option<u32>,
    #[serde(default)]
    pub dry_run: bool,
}

/// One agent CLI as `doctor` found it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderHealthDto {
    pub driver: DriverKind,
    pub binary: String,
    pub path: Option<String>,
    pub version: Option<String>,
    pub available: bool,
    pub detail: String,
}

impl From<ProviderHealth> for ProviderHealthDto {
    fn from(p: ProviderHealth) -> Self {
        Self {
            driver: p.driver,
            binary: p.binary,
            path: p.path.map(|p| p.to_string_lossy().into_owned()),
            version: p.version,
            available: p.available,
            detail: p.detail,
        }
    }
}

/// Result of `doctor --baseline` on a repo's untouched `HEAD`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorBaselineReport {
    pub commit_sha: CommitSha,
    pub code_tree_oid: TreeOid,
    pub status: CheckStatus,
    /// `"passed"`, `"cannot_run"`, or `"red_on_base"`.
    pub verdict: String,
    pub summary: String,
    #[serde(default)]
    pub output: Option<String>,
    pub duration_ms: u64,
    #[serde(default)]
    pub env_keys: Vec<String>,
    #[serde(default)]
    pub failure_signature: Option<FailureSignature>,
}

/// `GET /api/doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorResponse {
    pub git_version: Option<String>,
    pub git_ok: bool,
    pub providers: Vec<ProviderHealthDto>,
    pub hub_home: String,
    pub live_runs: usize,
    /// `macos_seatbelt`, `linux_bubblewrap` or `off` (no backend installed).
    pub sandbox_backend: String,
    /// Explicit `PATH` that reaches checks and agents.
    #[serde(default)]
    pub declared_path: String,
    /// Jigs a run on the repo's HEAD would use (only when a repo was given).
    pub repo_jigs: Option<Vec<String>>,
    /// Baseline full-check result on the repo's HEAD (only when requested via `baseline=true`).
    #[serde(default)]
    pub baseline: Option<Box<DoctorBaselineReport>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OkResponse {
    pub ok: bool,
}

impl OkResponse {
    pub const OK: Self = Self { ok: true };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeletedResponse {
    pub deleted: bool,
}

/// Body of every non-2xx Hub response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub error: String,
    pub code: String,
}

/// `?repo_id=&baseline=` filter of `GET /api/doctor`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorFilter {
    #[serde(default)]
    pub repo_id: Option<RepoId>,
    #[serde(default)]
    pub baseline: bool,
}

/// `?repo_id=` filter of list routes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoFilter {
    #[serde(default)]
    pub repo_id: Option<RepoId>,
}

/// `?run_id=` filter of `GET /api/decisions`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunFilter {
    #[serde(default)]
    pub run_id: Option<RunId>,
}

/// Result of [`crate::AppService::execute`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "result", content = "data", rename_all = "snake_case")]
pub enum AppCommandResult {
    RepoRegistered(HubRepoEntry),
    RunLaunched(LaunchRunResponse),
    Ok(OkResponse),
    ModelReassigned(ModelReassignment),
    Applied(ApplyOutcome),
    Pruned(GcReport),
}

/// Result of [`crate::AppService::query`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "result", content = "data", rename_all = "snake_case")]
pub enum AppQueryResult {
    Repos(ReposResponse),
    Runs(RunsResponse),
    RunSnapshot(Box<RunSnapshotResponse>),
    Decisions(DecisionsResponse),
    Doctor(DoctorResponse),
    Steps(StepsResponse),
}

/// `GET /api/runs/{id}/steps[?step_id=]`: a run's steps in time order, or (with `step_id`) the
/// one step's full record, plus the run's active controls state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepsResponse {
    pub steps: Vec<StepRecord>,
    #[serde(default)]
    pub controls: RunControlsView,
}

/// One step of a run. Ids are positional (`proof-<n>`, `turn-<n>`, from 1): both tables only
/// ever grow.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StepRecord {
    /// A check run (or a diff sign-off) and its output.
    Proof { id: String, proof: ProofRecord },
    /// An agent turn attempt, its usage and its final text.
    Turn { id: String, turn: TurnUsageRow },
}

impl StepRecord {
    pub fn id(&self) -> &str {
        match self {
            Self::Proof { id, .. } | Self::Turn { id, .. } => id,
        }
    }

    pub fn created_at_utc(&self) -> &str {
        match self {
            Self::Proof { proof, .. } => &proof.created_at_utc,
            Self::Turn { turn, .. } => &turn.created_at_utc,
        }
    }

    /// The step without its bulky text, for listings.
    #[must_use]
    pub fn brief(mut self) -> Self {
        match &mut self {
            Self::Proof { proof, .. } => proof.output = None,
            Self::Turn { turn, .. } => turn.final_text.clear(),
        }
        self
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepFilter {
    #[serde(default)]
    pub step_id: Option<String>,
}
