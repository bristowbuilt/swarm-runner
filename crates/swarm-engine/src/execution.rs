//! Execution v1 wire contracts. Tool selection is out of band. Both Hub
//! transports deserialize the same flat argument object for each tool.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::num::NonZeroU32;
use swarm_core::ids::{CommitSha, DecisionCardId, RepoId, RunId, TicketId};

use swarm_core::{rigour_contract::ApprovalRef, types::Rigour};

impl From<ApprovalRef> for Identifier {
    fn from(value: ApprovalRef) -> Self {
        Self(value.as_str().to_owned())
    }
}

impl TryFrom<Identifier> for ApprovalRef {
    type Error = swarm_core::error::CoreError;
    fn try_from(value: Identifier) -> Result<Self, Self::Error> {
        Self::try_from(value.0)
    }
}

mod hooks;
mod progress;
pub use hooks::*;
#[cfg(test)]
mod tests;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct Uuid(String);
impl TryFrom<String> for Uuid {
    type Error = &'static str;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        let id = uuid::Uuid::parse_str(&value).map_err(|_err| "invalid UUID")?;
        if value != id.hyphenated().to_string() {
            return Err("expected canonical UUID");
        }
        Ok(Self(value))
    }
}
impl Uuid {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u64")]
pub struct Cursor(u64);
impl TryFrom<u64> for Cursor {
    type Error = &'static str;
    fn try_from(n: u64) -> Result<Self, Self::Error> {
        i64::try_from(n).map_err(|_err| "cursor exceeds SQLite range")?;
        Ok(Self(n))
    }
}
impl Cursor {
    pub fn get(self) -> u64 {
        self.0
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u8")]
pub struct Limit(u8);
impl TryFrom<u8> for Limit {
    type Error = &'static str;
    fn try_from(n: u8) -> Result<Self, Self::Error> {
        if (1..=100).contains(&n) {
            Ok(Self(n))
        } else {
            Err("limit outside 1..=100")
        }
    }
}
impl Limit {
    pub fn get(self) -> u8 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", try_from = "String")]
pub enum Action {
    Retry,
    Repair,
    Reassign,
    ExtraFixRound,
    RevisePlan,
}

impl TryFrom<String> for Action {
    type Error = &'static str;
    fn try_from(raw: String) -> Result<Self, Self::Error> {
        match raw.as_str() {
            "retry" => Ok(Self::Retry),
            "repair" => Ok(Self::Repair),
            "reassign" => Ok(Self::Reassign),
            "extra_fix_round" => Ok(Self::ExtraFixRound),
            "revise_plan" => Ok(Self::RevisePlan),
            _ => Err("unknown execution action"),
        }
    }
}

/// Opaque external identifiers and version labels, distinct from Git object IDs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct Identifier(String);
impl TryFrom<String> for Identifier {
    type Error = &'static str;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        if !swarm_core::rigour_contract::valid_identifier(&value) {
            return Err("invalid execution identifier");
        }
        Ok(Self(value))
    }
}
impl Identifier {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Immutable correlation fields, flattened into every request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct C {
    pub workspace_id: Identifier,
    pub repo_id: RepoId,
    pub issue_uuid: Uuid,
    pub brief_revision: Identifier,
    pub base_sha: CommitSha,
    pub attempt: NonZeroU32,
    pub correlation_id: Identifier,
    pub policy_version: Identifier,
}

/// Shared method and response association for both transports.
pub trait Tool: Serialize + serde::de::DeserializeOwned {
    const NAME: &'static str;
    type Reply: Serialize + serde::de::DeserializeOwned;
}

macro_rules! request {
    ($method:literal, $name:ident => $reply:ident { $($(#[$attr:meta])* $field:ident:$ty:ty),* $(,)? }) => {
        #[derive(Debug,Clone,PartialEq,Eq,Serialize,Deserialize)]
        #[serde(deny_unknown_fields)]
        pub struct $name {
            #[serde(flatten)]
            pub context:C,
            $( $(#[$attr])* pub $field:$ty,)*
        }
        impl Tool for $name {
            const NAME:&'static str=$method;
            type Reply=$reply;
        }
    }
}

request!("admit_run_v1", AdmitRunRequest => AdmitRunReply {
    title: String,
    goal: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rigour: Option<Rigour>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    approval_ref: Option<Identifier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    design_revision: Option<Identifier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    predecessor_run_id: Option<RunId>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    issue_requirements: BTreeMap<Uuid, Vec<String>>,
});
request!("execution_snapshot_v1", ExecutionSnapshotRequest => ExecutionSnapshotReply {
    run_id: RunId,
});
request!("execution_events_v1", ExecutionEventsRequest => ExecutionEventsReply {
    run_id: RunId,
    after_cursor: Cursor,
    limit: Limit,
});
request!("recover_run_v1", RecoverRunRequest => RecoverRunReply {
    run_id: RunId,
    request_id: Uuid,
    decision_id: DecisionCardId,
    action: Action,
    revision: CommitSha,
});
request!("relay_decision_v1", RelayDecisionRequest => RelayDecisionReply {
    run_id: RunId,
    request_id: Uuid,
    decision_id: DecisionCardId,
    action: Action,
    revision: CommitSha,
    approved: bool,
    decision_ref: Identifier,
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionState {
    Admitting,
    Planning,
    Running,
    Held,
    Paused,
    FinalVerification,
    BlindCouncil,
    Completed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pending {
    pub decision_id: DecisionCardId,
    pub action: Action,
    pub revision: CommitSha,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_only: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocker_reason: Option<String>,
}

impl Pending {
    // Recovery requests carry only these three fields, including for legacy guards.
    pub(crate) fn identity(&self) -> Self {
        Self {
            decision_id: self.decision_id.clone(),
            action: self.action,
            revision: self.revision.clone(),
            private_only: None,
            blocker_reason: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NamedStatus {
    pub name: String,
    pub status: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LandingHold {
    BaseMoved,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landing_hold: Option<LandingHold>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<Box<QualityEvidence>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimum_rigour: Option<Rigour>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_rigour: Option<Rigour>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_ref: Option<Identifier>,
    pub base_sha: CommitSha,
    pub result_sha: CommitSha,
    pub checks: Vec<NamedStatus>,
    pub verdicts: Vec<NamedStatus>,
    pub links: Vec<String>,
    pub landed: bool,
    pub approved: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved_blockers: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub issue_evidence: Vec<IssueEvidence>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QualityEvidence {
    pub run_id: RunId,
    pub policy_version: Identifier,
    pub design_revision: Identifier,
    pub tested_head: CommitSha,
    pub tested_tree: swarm_core::ids::TreeOid,
    pub expected: BTreeMap<Uuid, Vec<String>>,
    pub review_round: Identifier,
    pub reviewers: Vec<Reviewer>,
    pub proofs: BTreeMap<String, String>,
    pub verification: VerificationMethod,
    pub independent_tests: Vec<TestEvidence>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationMethod {
    IndependentRed,
    Equivalent,
    CoachReview,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reviewer {
    pub member: swarm_core::ids::MemberName,
    pub family: swarm_core::types::ModelFamily,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TestEvidence {
    pub ticket_id: TicketId,
    pub proof: String,
    pub commit: CommitSha,
    pub author: swarm_core::ids::MemberName,
    pub reviewer: swarm_core::ids::MemberName,
    pub builder: swarm_core::ids::MemberName,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueEvidence {
    pub issue_uuid: Uuid,
    pub requirement_ids: Vec<String>,
    pub ticket_ids: Vec<TicketId>,
    pub merged_shas: Vec<CommitSha>,
    pub checks: Vec<NamedStatus>,
    pub covered: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Event {
    pub cursor: Cursor,
    pub event_id: Identifier,
    pub run_id: RunId,
    pub correlation_id: Identifier,
    pub kind: Identifier,
    pub state: ExecutionState,
    pub actor: Identifier,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunReply {
    pub run_id: RunId,
    pub state: ExecutionState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionSnapshotReply {
    pub run_id: RunId,
    pub state: ExecutionState,
    pub cursor: Cursor,
    pub leases: Vec<String>,
    pub decisions: Vec<Pending>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub receipt: Option<Receipt>,
}

pub type AdmitRunReply = RunReply;
pub type RecoverRunReply = RunReply;
pub type RelayDecisionReply = RunReply;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionEventsReply {
    pub events: Vec<Event>,
    pub next_cursor: Cursor,
    pub gap: bool,
}
