use serde::{Deserialize, Serialize};

use crate::core::error::CoreError;
use crate::core::types::{ProofTier, RepoPosture, WorkflowMode};

/// Whether a Blueprint designs a brand-new repository or an architectural feature on an existing one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlueprintKind {
    Greenfield,
    Feature,
}

/// Lifecycle state of a persisted Blueprint in the Architecture/Spec Workshop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlueprintStatus {
    Draft,
    Challenging,
    Locked,
    Materialized,
    Dismissed,
}

/// Architectural layer declaration within a Blueprint's `.swarm.toml` rules draft.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlueprintLayer {
    pub name: String,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub pure: bool,
    #[serde(default)]
    pub responsibility: String,
}

/// Drafted `.swarm.toml` boundary, jig, posture, and blast-radius rules for a Blueprint.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BlueprintRulesDraft {
    #[serde(default)]
    pub posture: RepoPosture,
    #[serde(default)]
    pub proof_tier: ProofTier,
    #[serde(default)]
    pub domains: Vec<String>,
    #[serde(default)]
    pub architecture: Option<String>,
    #[serde(default)]
    pub jigs: Vec<String>,
    #[serde(default)]
    pub layers: Vec<BlueprintLayer>,
    #[serde(default)]
    pub allowed_edges: Vec<[String; 2]>,
    #[serde(default)]
    pub forbidden_edges: Vec<[String; 2]>,
    #[serde(default)]
    pub forbidden_core_imports: Vec<String>,
    #[serde(default)]
    pub max_file_lines: Option<usize>,
    #[serde(default)]
    pub max_files_per_worker: Option<usize>,
}

/// One planned Batch ticket in a Blueprint's Wave DAG.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlueprintTicketDraft {
    pub key: String,
    pub wave: u32,
    pub title: String,
    pub goal: String,
    #[serde(default)]
    pub owned_paths: Vec<String>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub locked_decisions: Vec<String>,
    #[serde(default)]
    pub proof_tier: ProofTier,
    #[serde(default)]
    pub workflow_mode: WorkflowMode,
}

/// Complete architectural and implementation specification for a Blueprint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlueprintSpec {
    pub title: String,
    pub slug: String,
    pub kind: BlueprintKind,
    pub summary: String,
    pub problem: String,
    #[serde(default)]
    pub goals: Vec<String>,
    #[serde(default)]
    pub non_goals: Vec<String>,
    pub architecture_overview: String,
    #[serde(default)]
    pub contracts: Vec<String>,
    #[serde(default)]
    pub invariants: Vec<String>,
    pub verification_plan: String,
    #[serde(default)]
    pub rules: BlueprintRulesDraft,
    #[serde(default)]
    pub tickets: Vec<BlueprintTicketDraft>,
}

/// Severity of an adversarial architecture challenger finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChallengeSeverity {
    Blocker,
    Major,
    Minor,
}

/// Overall verdict emitted by an independent adversarial challenge round.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChallengeVerdict {
    Pass,
    Revise,
    Reject,
}

/// Individual finding raised during a Blueprint architecture challenge round.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChallengeFinding {
    pub severity: ChallengeSeverity,
    pub category: String,
    pub title: String,
    pub detail: String,
    pub recommendation: String,
}

/// Persisted record of one adversarial challenge round against a Blueprint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlueprintChallengeRound {
    pub round: u32,
    pub model: String,
    pub verdict: ChallengeVerdict,
    pub summary: String,
    #[serde(default)]
    pub findings: Vec<ChallengeFinding>,
    pub created_at_utc: String,
}

/// Linkage between a materialized Blueprint ticket and its created `BriefProposal`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlueprintBriefLink {
    pub blueprint_id: String,
    pub brief_id: String,
    pub ticket_key: String,
    pub wave: u32,
    #[serde(default)]
    pub depends_on_brief_ids: Vec<String>,
}

/// Full persisted Blueprint record including challenge rounds and materialized brief links.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlueprintRecord {
    pub id: String,
    pub spec: BlueprintSpec,
    pub status: BlueprintStatus,
    pub revision: u32,
    #[serde(default)]
    pub challenges: Vec<BlueprintChallengeRound>,
    #[serde(default)]
    pub materialized_links: Vec<BlueprintBriefLink>,
    #[serde(default)]
    pub applied_files: Vec<String>,
    pub created_at_utc: String,
    pub updated_at_utc: String,
}

/// Self-contained brief payload synthesized from a `BlueprintTicketDraft`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SynthesizedBlueprintBrief {
    pub ticket_key: String,
    pub wave: u32,
    pub title: String,
    pub goal: String,
    #[serde(default)]
    pub depends_on_keys: Vec<String>,
    #[serde(default)]
    pub locked_decisions: Vec<String>,
    pub proof_tier: ProofTier,
    pub workflow_mode: WorkflowMode,
}

/// Validates a `BlueprintSpec` (slug, required prose, layer DAG, ticket DAG/waves/disjoint paths,
/// and `JigSpec` names).
pub fn validate_blueprint_spec(_spec: &BlueprintSpec) -> Result<(), CoreError> {
    todo!("validate_blueprint_spec")
}

/// Pure transition guard: whether a Blueprint in `status` may have its spec edited in place.
pub fn can_edit_blueprint(_status: BlueprintStatus) -> bool {
    todo!("can_edit_blueprint")
}

/// Pure transition guard: whether a Blueprint in `status` may start an adversarial challenge round.
pub fn can_challenge_blueprint(_status: BlueprintStatus) -> bool {
    todo!("can_challenge_blueprint")
}

/// Pure transition guard: whether a Blueprint may lock given its current `status`, optional latest
/// challenge round, and explicit `force` override.
///
/// Refuses locking without `force == true` if unchallenged or if the latest challenge has any
/// `ChallengeSeverity::Blocker` finding or `ChallengeVerdict::Reject` verdict.
pub fn can_lock_blueprint(
    _status: BlueprintStatus,
    _latest_challenge: Option<&BlueprintChallengeRound>,
    _force: bool,
) -> Result<(), CoreError> {
    todo!("can_lock_blueprint")
}

/// Pure transition guard: whether a Blueprint in `status` may be materialized into Batch briefs.
pub fn can_materialize_blueprint(_status: BlueprintStatus) -> bool {
    todo!("can_materialize_blueprint")
}

/// Pure transition guard: whether a Blueprint in `status` may be dismissed (`Dismissed` is
/// idempotent; `Materialized` and `Challenging` cannot be dismissed).
pub fn can_dismiss_blueprint(_status: BlueprintStatus) -> bool {
    todo!("can_dismiss_blueprint")
}

/// Renders a deterministic, valid `.swarm.toml` matching `ProjectConfig` schema.
pub fn render_blueprint_toml(_spec: &BlueprintSpec) -> String {
    todo!("render_blueprint_toml")
}

/// Renders a durable `.swarm/specs/<slug>.md` architecture specification document.
pub fn render_blueprint_markdown(_spec: &BlueprintSpec) -> String {
    todo!("render_blueprint_markdown")
}

/// Synthesizes wave-ordered self-contained briefs from `spec.tickets`, optionally embedding
/// `.swarm/specs/<slug>.md` and `.swarm.toml` into Wave 1's root ticket.
pub fn synthesize_blueprint_briefs(
    _spec: &BlueprintSpec,
    _embed_config_in_wave1: bool,
) -> Vec<SynthesizedBlueprintBrief> {
    todo!("synthesize_blueprint_briefs")
}

/// Validates a new greenfield project directory/name slug, rejecting empty input, `..`, `/`, `\`,
/// leading `.`, and control characters.
pub fn validate_new_project_name(_raw: &str) -> Result<String, CoreError> {
    todo!("validate_new_project_name")
}
