//! The locked HTTP / WebSocket / MCP contract of the Hub. Every route takes and returns these.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use swarm_core::baseline::FailureSignature;
use swarm_core::config::RunModelsConfig;
use swarm_core::controls::{ModelReassignmentInput, ModelTarget, RunControlsView};
use swarm_core::council::CouncilRound;
use swarm_core::delivery::DeliveryStatus;
use swarm_core::gates::ProofRecord;
use swarm_core::ids::{CommitSha, MemberName, RepoId, RunId, TreeOid};
use swarm_core::ports::{CheckStatus, DriverKind};
use swarm_core::scheduler::{RunSnapshot, RunState};
use swarm_core::types::{MemberRecord, Rigour};
use swarm_drivers::providers::ProviderHealth;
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
    #[serde(default)]
    pub auto_land_pr: Option<bool>,
    #[serde(default)]
    pub auto_babysit_pr: Option<bool>,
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
    /// Optional per-run model overrides (`default`, `roles`, `lenses`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models: Option<RunModelsConfig>,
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
    /// Whether the work finished, whether its result may be delivered, and what blocks it
    /// (absent from an older Hub).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<DeliveryStatus>,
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

/// Fix rounds granted when auto-starting a PR babysitter after auto-landing.
pub const DEFAULT_AUTO_BABYSIT_FIX_ROUNDS: u32 = DEFAULT_MAX_FIX_ROUNDS;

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

/// `GET /api/runs/{id}/steps[?step_id=]`: a run's steps in time order, or (with `step_id`) the
/// one step's full record, plus the run's active controls state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepsResponse {
    pub steps: Vec<StepRecord>,
    #[serde(default)]
    pub controls: RunControlsView,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_state: Option<RunState>,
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

#[cfg(test)]
mod tests {
    use swarm_core::controls::DecisionChoice;
    use swarm_core::gates::{DecisionCard, DecisionKind, DecisionStatus};
    use swarm_core::ids::{CommitSha, DecisionCardId, RepoId, RunId, TreeOid};
    use swarm_core::scheduler::{PauseReason, RunSnapshot, RunState};
    use swarm_core::spec_brief::{RunSpecBrief, SpecInvariant, SpecPattern, SpecRequirement};
    use swarm_core::types::{BudgetConfig, ModelFamily, Rigour};
    use swarm_store::HubDecisionEntry;

    use super::{DecisionsResponse, ResolveDecisionRequest};

    type Res<T> = Result<T, Box<dyn std::error::Error>>;

    #[test]
    fn plan_review_and_spec_brief_wire_shapes_round_trip() -> Res<()> {
        let run_id = RunId::parse("r-plan")?;
        let mut snap = RunSnapshot::new(
            RepoId::parse("repo-1")?,
            run_id.clone(),
            Rigour::Standard,
            CommitSha::parse(&"a".repeat(40))?,
            TreeOid::parse(&"b".repeat(40))?,
            vec![ModelFamily::Claude, ModelFamily::Gemini],
            Vec::new(),
            BudgetConfig::default(),
        )?;
        snap.state = RunState::Paused;
        snap.pause_reason = Some(PauseReason::PlanReviewPending);
        snap.paused_from = Some(RunState::Planning);
        snap.spec_brief = Some(RunSpecBrief {
            requirements: vec![SpecRequirement {
                id: "R1".to_owned(),
                summary: "Render plan review card".to_owned(),
                source: "goal".to_owned(),
            }],
            invariants: vec![SpecInvariant {
                id: "I1".to_owned(),
                rule: "Keep files <= 500 LOC".to_owned(),
                source: ".swarm/rules/repo.md".to_owned(),
            }],
            existing_patterns: vec![SpecPattern {
                existing_path: "ui/src/Decisions.tsx".to_owned(),
                pattern: "DecisionCardView".to_owned(),
            }],
            non_goals: vec!["No redesign".to_owned()],
        });

        let snap_json = serde_json::to_value(&snap)?;
        assert_eq!(snap_json["pause_reason"], "plan_review_pending");
        assert_eq!(snap_json["spec_brief"]["requirements"][0]["id"], "R1");
        assert_eq!(
            snap_json["spec_brief"]["existing_patterns"][0]["existing_path"],
            "ui/src/Decisions.tsx"
        );
        let decoded: RunSnapshot = serde_json::from_value(snap_json)?;
        assert_eq!(decoded.pause_reason, Some(PauseReason::PlanReviewPending));
        assert_eq!(decoded.spec_brief, snap.spec_brief);

        let resp = DecisionsResponse {
            decisions: vec![HubDecisionEntry {
                card: DecisionCard {
                    id: DecisionCardId::parse("dc-1")?,
                    run_id,
                    kind: DecisionKind::PlanReview,
                    gate_id: Some("plan_review".to_owned()),
                    code_tree_oid: None,
                    title: "Plan review requires owner decision".to_owned(),
                    body: "feedback".to_owned(),
                    options: vec![
                        DecisionChoice::OPTION_APPROVE_PROCEED.to_owned(),
                        DecisionChoice::OPTION_REVISE_PLAN.to_owned(),
                        DecisionChoice::OPTION_CANCEL.to_owned(),
                    ],
                    status: DecisionStatus::Pending,
                    resolution_choice: None,
                    resolution_note: None,
                    reruns: Vec::new(),
                },
                created_at_utc: "2026-12-19T00:00:00Z".to_owned(),
                resolved_at_utc: None,
            }],
        };
        let resp_json = serde_json::to_value(&resp)?;
        assert_eq!(resp_json["decisions"][0]["card"]["kind"], "plan_review");
        assert_eq!(
            serde_json::from_value::<DecisionsResponse>(resp_json)?,
            resp
        );

        let revise = ResolveDecisionRequest {
            approved: true,
            choice: Some(DecisionChoice::OPTION_REVISE_PLAN.to_owned()),
            note: Some("Split UI and CLI".to_owned()),
            ..ResolveDecisionRequest::default()
        };
        let revise_json = serde_json::to_value(&revise)?;
        assert_eq!(
            serde_json::from_value::<ResolveDecisionRequest>(revise_json)?,
            revise
        );
        Ok(())
    }
}
