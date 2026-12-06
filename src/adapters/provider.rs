use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::core::types::{MemberName, RoleId};

#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("worker spawn failed for '@{member}': {reason}")]
    SpawnFailed { member: String, reason: String },
    #[error("worker '@{member}' hit model quota exhaustion on '{model}'")]
    QuotaExhausted { member: String, model: String },
    #[error("transport error for '@{member}': {reason}")]
    Transport { member: String, reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriverKind {
    /// Generic Agent Client Protocol over stdio (Antigravity, Claude, Codex, `OpenCode`).
    Acp,
    /// Headless CLI fallback (`claude -p`, `codex exec`, `agy`).
    CliExec,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerLaunchSpec {
    pub member: MemberName,
    pub role: RoleId,
    pub driver: DriverKind,
    pub provider: String,
    pub model: String,
    pub cwd: PathBuf,
    pub system_prompt: String,
    pub mcp_endpoint_url: String,
    pub mcp_bearer_token: String,
    pub fork_from_session: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerHandle {
    pub member: MemberName,
    pub session_id: String,
    pub model: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum WorkerEvent {
    Started {
        member: MemberName,
        session_id: String,
    },
    OutputDelta {
        member: MemberName,
        text: String,
    },
    ToolCall {
        member: MemberName,
        tool: String,
    },
    TurnEnded {
        member: MemberName,
    },
    QuotaExhausted {
        member: MemberName,
        model: String,
    },
    Failed {
        member: MemberName,
        error: String,
    },
}

/// Pluggable worker runtime contract implemented by ACP and headless CLI drivers in M2.
pub trait WorkerAdapter: Send + Sync {
    fn driver_kind(&self) -> DriverKind;

    fn spawn_worker(
        &self,
        spec: WorkerLaunchSpec,
    ) -> impl std::future::Future<Output = Result<WorkerHandle, ProviderError>> + Send;

    fn send_wakeup(
        &self,
        session_id: &str,
        message: String,
    ) -> impl std::future::Future<Output = Result<(), ProviderError>> + Send;

    fn hot_swap_model(
        &self,
        session_id: &str,
        new_model: String,
    ) -> impl std::future::Future<Output = Result<(), ProviderError>> + Send;

    fn kill_worker(
        &self,
        session_id: &str,
    ) -> impl std::future::Future<Output = Result<(), ProviderError>> + Send;
}
