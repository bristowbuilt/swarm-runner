use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::watch;

use crate::adapters::broker::{BrokerError, SwarmBroker};
use crate::adapters::config::{ConfigError, ModelsConfig, ModelsConfigSource};
use crate::adapters::jigs::ToolCheck;
use crate::adapters::remote_auth::{PairingGrant, RemoteAuthError, RemoteSettingsView};
use crate::adapters::secrets::SecretsError;
use crate::core::advisor::{BriefProposal, InterviewCard};
use crate::core::blueprint::{BlueprintBriefLink, BlueprintRecord};
use crate::core::error::CoreError;
use crate::core::escalation::SwarmEscalation;
use crate::core::mechanic::MechanicRun;
use crate::core::secrets::SecretSummary;
use crate::core::types::{ProofTier, WorkflowMode};
use crate::core::update::SelfUpdateStatus;

pub const BUILD_GIT_SHA: &str = env!("SWARM_GIT_SHA");
pub const BUILD_TIME_UTC: &str = env!("SWARM_BUILD_TIME");

#[derive(Debug, Error)]
pub enum HubError {
    #[error("core error: {0}")]
    Core(#[from] CoreError),
    #[error("broker error: {0}")]
    Broker(#[from] BrokerError),
    #[error("sqlite error: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("config error: {0}")]
    Config(#[from] ConfigError),
    #[error("secrets error: {0}")]
    Secrets(#[from] SecretsError),
    #[error("remote auth error: {0}")]
    RemoteAuth(#[from] RemoteAuthError),
    #[error("repository '{0}' not found")]
    RepoNotFound(String),
    #[error("provider '{0}' not found")]
    ProviderNotFound(String),
    #[error("run '{0}' not found")]
    RunNotFound(String),
    #[error("card '{0}' not found")]
    CardNotFound(String),
    #[error("brief '{0}' not found")]
    BriefNotFound(String),
    #[error("attachment '{0}' not found")]
    AttachmentNotFound(String),
    #[error("escalation '{0}' not found")]
    EscalationNotFound(String),
    #[error("blueprint '{0}' not found")]
    BlueprintNotFound(String),
    #[error("blueprint '{0}' is currently being challenged")]
    BlueprintBusy(String),
    #[error(
        "a swarm is already active for repository '{0}'; steer or stop it before launching another"
    )]
    SwarmAlreadyActive(String),
    #[error("advisor for repository '{0}' is currently busy")]
    AdvisorBusy(String),
    #[error("self-update conflict: {0}")]
    SelfUpdateConflict(String),
    #[error("{0}")]
    BatchAddConflict(String),
    #[error("{0}")]
    BatchAddInvalid(String),
    #[error("self-update unavailable: {0}")]
    SelfUpdateInvalid(String),
    #[error("invalid path: {0}")]
    InvalidPath(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RegisteredRepo {
    pub id: String,
    pub name: String,
    pub path: String,
    pub added_at_utc: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatAttachment {
    pub id: String,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: usize,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IncomingAttachment {
    pub filename: String,
    pub mime_type: String,
    pub data_base64: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub id: i64,
    pub role: String,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub card_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub card_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<ChatAttachment>,
    pub created_at_utc: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRecord {
    pub run_id: String,
    pub title: String,
    pub goal: String,
    pub run_dir: String,
    pub proof_tier: ProofTier,
    #[serde(default)]
    pub workflow_mode: WorkflowMode,
    pub status: String,
    pub started_at_utc: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at_utc: Option<String>,
    pub summary: String,
}

/// Summary returned when a pending brief is appended to a running Batch mid-run.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AddedBatchTicket {
    pub run_id: String,
    pub ticket_id: String,
    pub brief_id: String,
    pub title: String,
    pub channel: String,
    pub spec_id: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    pub notice_seq: crate::core::types::Seq,
    pub ticket_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlap_notice: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HumanMentionSummary {
    pub seq: u64,
    pub sender: String,
    pub channel: String,
    pub preview: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoAttention {
    pub active_run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interrupted_run_id: Option<String>,
    pub pending_pdd_approvals: usize,
    pub pending_human_mentions: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_human_mention: Option<HumanMentionSummary>,
    #[serde(default)]
    pub pending_escalations: usize,
    #[serde(default)]
    pub triaging_escalations: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_escalations: Vec<SwarmEscalation>,
    pub pending_interviews: usize,
    pub pending_briefs: usize,
    #[serde(default)]
    pub pending_blueprints: usize,
    pub stage: String,
    pub advisor_busy: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffFileStat {
    pub path: String,
    pub added: usize,
    pub removed: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoDiffSnapshot {
    pub branch: String,
    pub head_short: String,
    pub source: String,
    pub total_added: usize,
    pub total_removed: usize,
    pub files: Vec<DiffFileStat>,
    pub diff: String,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoListEntry {
    #[serde(flatten)]
    pub repo: RegisteredRepo,
    pub attention: RepoAttention,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HubBoardCard {
    pub id: String,
    pub column: String,
    pub kind: String,
    pub repo_id: String,
    pub repo_name: String,
    pub title: String,
    pub subtitle: String,
    pub badge: String,
    pub target_tab: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brief: Option<BriefProposal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interview: Option<InterviewCard>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalation: Option<SwarmEscalation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blueprint: Option<BlueprintRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blueprint_link: Option<BlueprintBriefLink>,
    pub timestamp_utc: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HubEvent {
    ReposUpdated,
    AdvisorMessage {
        repo_id: String,
        message: ChatMessage,
    },
    AdvisorActivity {
        repo_id: String,
        kind: String,
        summary: String,
    },
    AdvisorTextDelta {
        repo_id: String,
        delta: String,
    },
    AdvisorTurnState {
        repo_id: String,
        busy: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    InterviewCardCreated {
        repo_id: String,
        card: InterviewCard,
    },
    InterviewCardUpdated {
        repo_id: String,
        card: InterviewCard,
    },
    BriefCreated {
        repo_id: String,
        brief: BriefProposal,
    },
    BriefUpdated {
        repo_id: String,
        brief: BriefProposal,
    },
    BlueprintCreated {
        repo_id: String,
        blueprint: BlueprintRecord,
    },
    BlueprintUpdated {
        repo_id: String,
        blueprint: BlueprintRecord,
    },
    BlueprintChallengeState {
        repo_id: String,
        blueprint_id: String,
        busy: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    EscalationCreated {
        repo_id: String,
        escalation: SwarmEscalation,
    },
    EscalationUpdated {
        repo_id: String,
        escalation: SwarmEscalation,
    },
    MemoryUpdated {
        repo_id: Option<String>,
        scope: String,
    },
    SettingsUpdated,
    SwarmStatusChanged {
        repo_id: String,
        run_id: String,
        status: String,
    },
    SystemUpdateProgress {
        phase: String,
        line: String,
        done: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderSmokeTestRequest {
    pub driver: String,
    #[serde(default)]
    pub provider: String,
    pub model: String,
    #[serde(default)]
    pub command: Vec<String>,
    /// Test on the subscription or the API key, as a role set that way would run.
    #[serde(default)]
    pub billing: Option<crate::core::providers::Billing>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderSmokeTestResult {
    pub ok: bool,
    pub latency_ms: u64,
    pub output: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelsSettingsResponse {
    pub global_config: Option<ModelsConfig>,
    pub effective_config: ModelsConfig,
    pub source: ModelsConfigSource,
    pub global_path: String,
    pub has_global_override: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SaveModelsSettingsResponse {
    pub saved: bool,
    pub config: ModelsConfig,
    pub global_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SaveSecretResponse {
    pub saved: bool,
    pub summary: SecretSummary,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteSecretResponse {
    pub deleted: bool,
    pub key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteSettingsUpdateResponse {
    pub settings: RemoteSettingsView,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pairing: Option<PairingGrant>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderLoginResponse {
    pub provider: String,
    pub status: String,
    pub auth_url: Option<String>,
    pub instructions: String,
    pub output: String,
    pub ready: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProvidersSummary {
    pub total: usize,
    pub installed: usize,
    pub ready: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonDiagnostics {
    pub label: String,
    pub installed: bool,
    pub running: bool,
    pub pid: Option<u32>,
    pub plist_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticsReport {
    pub tools: Vec<ToolCheck>,
    pub embedded_packs_ok: bool,
    pub hub_home: String,
    pub binary_path: String,
    pub providers_summary: ProvidersSummary,
    pub daemon: DaemonDiagnostics,
    pub self_update: SelfUpdateStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelfUpdateStartResponse {
    pub started: bool,
    pub running_sha: String,
    pub target_sha: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemRestartResponse {
    pub restarting: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoSnapshot {
    pub repo: RegisteredRepo,
    pub attention: RepoAttention,
    pub messages: Vec<ChatMessage>,
    pub interviews: Vec<InterviewCard>,
    pub briefs: Vec<BriefProposal>,
    #[serde(default)]
    pub blueprints: Vec<BlueprintRecord>,
    #[serde(default)]
    pub blueprint_links: Vec<BlueprintBriefLink>,
    #[serde(default)]
    pub escalations: Vec<SwarmEscalation>,
    pub runs: Vec<RunRecord>,
    #[serde(default)]
    pub mechanic_runs: Vec<MechanicRun>,
    pub repo_memory: String,
    pub user_memory: String,
    #[serde(default)]
    pub is_greenfield_empty: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MaterializeBlueprintResult {
    pub blueprint: BlueprintRecord,
    pub briefs: Vec<BriefProposal>,
    pub links: Vec<BlueprintBriefLink>,
    #[serde(default)]
    pub applied_files: Vec<String>,
    #[serde(default)]
    pub embedded_in_wave1: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bootstrap_commit_sha: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ActiveSwarm {
    pub run_id: String,
    pub title: String,
    pub broker: Arc<SwarmBroker>,
    pub shutdown_tx: watch::Sender<bool>,
    pub started_at_utc: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredAttachment {
    pub id: String,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: usize,
    pub storage_rel_path: String,
}

pub(super) fn attachment_url(repo_id: &str, attachment_id: &str) -> String {
    format!("/api/repos/{repo_id}/advisor/attachments/{attachment_id}")
}

pub(super) fn lock_hub<T>(mutex: &Mutex<T>) -> Result<std::sync::MutexGuard<'_, T>, HubError> {
    mutex
        .lock()
        .map_err(|err| HubError::InvalidPath(format!("hub mutex poisoned: {err}")))
}

pub(super) fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        let mut out: String = text.chars().take(max.saturating_sub(3)).collect();
        out.push_str("...");
        out
    }
}
