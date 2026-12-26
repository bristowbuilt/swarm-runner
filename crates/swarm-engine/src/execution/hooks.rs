//! Required, object-safe runtime ports. No default grant or no-op observer.
use super::{
    Action, AdmitRunRequest, C, Event, ExecutionEventsReply, ExecutionEventsRequest,
    ExecutionSnapshotReply, Pending, RelayDecisionReply, RelayDecisionRequest,
};
use crate::EngineError;
use serde::{Deserialize, Serialize};
use std::{pin::Pin, sync::Arc};
use swarm_core::ids::{RepoId, RunId};
use swarm_core::{rigour_contract::FormalProofSpec, types::Rigour};
use swarm_store::execution::{Binding, Reservation};

pub type Call<'a, T> = Pin<Box<dyn Future<Output = Result<T, EngineError>> + Send + 'a>>;

/// Supplied by the authenticated transport, never decoded from tool arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthenticatedScope {
    pub workspace_id: super::Identifier,
    pub principal: String,
    pub repo_id: RepoId,
    pub actions: Vec<Action>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub policy_version: super::Identifier,
    pub max_retries: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimum_rigour: Option<Rigour>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formal_proof: Option<FormalProofSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_approval_ref: Option<super::Identifier>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_approval_ref: bool,
    pub actions: Vec<Action>,
    pub max_concurrent: std::num::NonZeroU32,
}

#[derive(Debug, Clone)]
pub struct AdmissionPermit {
    pub binding: Binding,
    pub context: C,
    pub policy: Policy,
    pub reservation: Reservation,
}

pub trait Admission: Send + Sync {
    fn reserve<'a>(
        &'a self,
        scope: &'a AuthenticatedScope,
        request: &'a AdmitRunRequest,
    ) -> Call<'a, AdmissionPermit>;
    fn revalidate<'a>(&'a self, permit: &'a AdmissionPermit) -> Call<'a, ()>;
    fn release<'a>(&'a self, permit: &'a AdmissionPermit) -> Call<'a, ()>;
}

pub trait ResourceLifecycle: Send + Sync {
    fn prepare<'a>(&'a self, permit: &'a AdmissionPermit) -> Call<'a, ()>;
    fn cleanup<'a>(&'a self, permit: &'a AdmissionPermit) -> Call<'a, ()>;
}

pub trait Progress: Send + Sync {
    fn write<'a>(
        &'a self,
        binding: &'a Binding,
        source: &'a str,
        offset: u64,
        event: Event,
        projection: ExecutionSnapshotReply,
    ) -> Call<'a, ()>;
    fn read<'a>(
        &'a self,
        binding: &'a Binding,
        page: &'a ExecutionEventsRequest,
    ) -> Call<'a, ExecutionEventsReply>;
}

pub trait Decisions: Send + Sync {
    fn issue<'a>(&'a self, binding: &'a Binding, pending: Pending) -> Call<'a, ()>;
    fn consume<'a>(
        &'a self,
        scope: &'a AuthenticatedScope,
        request: &'a RelayDecisionRequest,
    ) -> Call<'a, RelayDecisionReply>;
}

pub trait RuntimeObserver: Send + Sync {
    fn changed<'a>(&'a self, run: &'a RunId, source_offset: u64) -> Call<'a, ()>;
    fn stopped<'a>(&'a self, run: &'a RunId) -> Call<'a, ()>;
}
pub trait RuntimeControl: Send + Sync {
    fn start<'a>(
        &'a self,
        permit: &'a AdmissionPermit,
        request: &'a AdmitRunRequest,
        observer: Arc<dyn RuntimeObserver>,
    ) -> Call<'a, RunId>;
    fn apply<'a>(&'a self, binding: &'a Binding, request: &'a RelayDecisionRequest)
    -> Call<'a, ()>;
    fn recover<'a>(
        &'a self,
        binding: &'a Binding,
        request: &'a super::RecoverRunRequest,
    ) -> Call<'a, ()>;
    fn cancel<'a>(&'a self, binding: &'a Binding) -> Call<'a, ()>;
}

/// A missing feature prevents construction of an enabled execution service.
#[derive(Clone)]
pub struct Hooks {
    pub admission: Arc<dyn Admission>,
    pub resources: Arc<dyn ResourceLifecycle>,
    pub progress: Arc<dyn Progress>,
    pub decisions: Arc<dyn Decisions>,
    pub observer: Arc<dyn RuntimeObserver>,
    pub control: Arc<dyn RuntimeControl>,
}
impl std::fmt::Debug for Hooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hooks").finish_non_exhaustive()
    }
}
