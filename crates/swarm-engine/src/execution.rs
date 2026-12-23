//! Execution v1 wire contracts. Tool selection is out of band. Both Hub
//! transports deserialize the same flat argument object for each tool.
use serde::{Deserialize, Serialize};
use std::num::NonZeroU32;
use swarm_core::ids::{CommitSha, DecisionCardId, RepoId, RunId, TreeOid};
use swarm_core::scheduler::RunState;

mod hooks;
mod progress;
pub use hooks::*;
#[cfg(test)]
mod tests;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct RequestId(String);
impl TryFrom<String> for RequestId {
    type Error = &'static str;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        let id = uuid::Uuid::parse_str(&value).map_err(|_err| "invalid UUID")?;
        if value != id.hyphenated().to_string() {
            return Err("expected canonical UUID");
        }
        Ok(Self(value))
    }
}
impl RequestId {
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
#[serde(rename_all = "snake_case")]
pub enum Action {
    Approve,
    Reject,
    Retry,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct C {
    pub repo_id: RepoId,
    pub base_sha: CommitSha,
    pub attempt: NonZeroU32,
}

macro_rules! request {
    ($name:ident {$($field:ident:$ty:ty),* $(,)?})=>{
        #[derive(Debug,Clone,PartialEq,Eq,Serialize,Deserialize)]
        #[serde(deny_unknown_fields)]
        pub struct $name{
            #[serde(flatten)]
            pub context:C,
            $(pub $field:$ty,)*
        }
    }
}

request!(StartRequest {
    request_id: RequestId,
    goal: String
});
request!(StatusRequest { run_id: RunId });
request!(EventsRequest {
    run_id: RunId,
    cursor: Cursor,
    limit: Limit
});
request!(DecideRequest {
    run_id: RunId,
    request_id: RequestId,
    decision_id: DecisionCardId,
    code_tree_oid: TreeOid,
    action: Action
});
request!(CancelRequest {
    run_id: RunId,
    request_id: RequestId
});

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pending {
    pub decision_id: DecisionCardId,
    pub code_tree_oid: TreeOid,
    pub attempt: NonZeroU32,
    pub actions: Vec<Action>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub request_id: RequestId,
    pub run_id: RunId,
    pub action: Action,
    pub cursor: Cursor,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Event {
    pub cursor: Cursor,
    pub kind: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusReply {
    #[serde(flatten)]
    pub context: C,
    pub run_id: RunId,
    pub state: RunState,
    pub cursor: Cursor,
    pub pending: Vec<Pending>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub receipt: Option<Receipt>,
}

pub type StartReply = StatusReply;
pub type DecideReply = StatusReply;
pub type CancelReply = StatusReply;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventsReply {
    pub run_id: RunId,
    pub events: Vec<Event>,
    pub next_cursor: Cursor,
}
