use serde::{Deserialize, Serialize};

use crate::core::types::{ProofTier, RepoPosture, WorkflowMode};

/// Whether a Blueprint designs a brand-new repository or an architectural feature on an existing one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlueprintKind {
    Greenfield,
    Feature,
}

impl BlueprintKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Greenfield => "greenfield",
            Self::Feature => "feature",
        }
    }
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
#[serde(default)]
pub struct BlueprintRulesDraft {
    pub posture: RepoPosture,
    pub proof_tier: ProofTier,
    pub domains: Vec<String>,
    pub architecture: Option<String>,
    pub jigs: Vec<String>,
    pub layers: Vec<BlueprintLayer>,
    pub allowed_edges: Vec<[String; 2]>,
    pub forbidden_edges: Vec<[String; 2]>,
    pub forbidden_core_imports: Vec<String>,
    pub max_file_lines: Option<usize>,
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
