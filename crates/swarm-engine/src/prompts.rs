//! The five embedded role prompts, O(N) turn prompt composition, and typed parsing of agent
//! replies. A reply arrives either as an MCP tool submission or as JSON in the turn's final
//! text; both decode through [`parse_reply`] into the same typed structs, so mock turns and
//! live CLIs drive identical handlers.

use std::fmt::Write as _;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use swarm_core::council::{AuditVerdict, JudgeFindingInput};
use swarm_core::ids::TicketId;
use swarm_core::spec::CriterionVerdict;
use swarm_core::ticket::{Ticket, TicketState};
use swarm_core::types::{RoleId, VerifierLens};

use crate::error::EngineError;

pub const COORDINATOR_PROMPT: &str = include_str!("../../../packs/roles/coordinator.md");
pub const SCOUT_PROMPT: &str = include_str!("../../../packs/roles/scout.md");
pub const SPEC_AUTHOR_PROMPT: &str = include_str!("../../../packs/roles/spec-author.md");
pub const BUILDER_PROMPT: &str = include_str!("../../../packs/roles/builder.md");
pub const VERIFIER_PROMPT: &str = include_str!("../../../packs/roles/verifier.md");

/// The embedded prompt of `role`.
pub const fn role_prompt(role: RoleId) -> &'static str {
    match role {
        RoleId::Coordinator => COORDINATOR_PROMPT,
        RoleId::Scout => SCOUT_PROMPT,
        RoleId::SpecAuthor => SPEC_AUTHOR_PROMPT,
        RoleId::Builder => BUILDER_PROMPT,
        RoleId::Verifier => VERIFIER_PROMPT,
    }
}

/// Everything one turn prompt is built from.
#[derive(Debug, Clone, Copy)]
pub struct PromptInput<'a> {
    pub role: RoleId,
    pub lens: Option<VerifierLens>,
    /// `(path, body)` of the base-commit `.swarm/rules/*.md`.
    pub rules: &'a [(String, String)],
    /// Prompt hints of the run's jigs.
    pub jig_hints: &'a [String],
    /// The task: ticket prompt, diff, findings, exception...
    pub brief: &'a str,
    /// The reply contract (see [`reply_contract`]).
    pub contract: &'a str,
}

/// Role prompt, lens, project rules, jig hints, brief and reply contract, each appended once.
pub fn compose_prompt(input: &PromptInput<'_>) -> String {
    let mut out = String::from(role_prompt(input.role));
    if let Some(lens) = input.lens {
        let _ = write!(
            out,
            "\n\nYou are acting through the `{}` lens.",
            lens.as_str()
        );
    }
    if !input.rules.is_empty() {
        out.push_str("\n\n# Project rules\n");
        for (path, body) in input.rules {
            let _ = write!(out, "\n## {path}\n{}\n", body.trim());
        }
    }
    let hints: Vec<&str> = input
        .jig_hints
        .iter()
        .map(|h| h.trim())
        .filter(|h| !h.is_empty())
        .collect();
    if !hints.is_empty() {
        out.push_str("\n\n# Toolchain hints\n");
        for hint in hints {
            let _ = write!(out, "\n{hint}\n");
        }
    }
    let _ = write!(out, "\n\n# Task\n\n{}\n", input.brief.trim());
    let _ = write!(out, "\n# Reply\n\n{}\n", input.contract.trim());
    out
}

pub const SUBMIT_PLAN: &str = "submit_plan";
pub const SUBMIT_SPEC: &str = "submit_spec";
pub const SUBMIT_BUILD: &str = "submit_build";
pub const SUBMIT_SPEC_VERDICT: &str = "submit_spec_verdict";
pub const SUBMIT_DIFF_SIGNOFF: &str = "submit_diff_signoff";
pub const SUBMIT_BLIND_FINDINGS: &str = "submit_blind_findings";
pub const SUBMIT_AUDIT_VERDICTS: &str = "submit_audit_verdicts";

/// "Call `tool` or reply with only `example`".
pub fn reply_contract(tool: &str, example: &str) -> String {
    format!(
        "When you are done, call the MCP tool `{tool}` with the result, or end your reply with \
         ONLY this JSON object (no prose, no code fence):\n{example}"
    )
}

/// A ticket as written by `@coordinator`; progress fields are always reset by the scheduler.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PlanTicket {
    pub id: TicketId,
    pub title: String,
    pub goal: String,
    pub owned_paths: Vec<String>,
    #[serde(default)]
    pub depends_on: Vec<TicketId>,
}

impl PlanTicket {
    pub fn into_ticket(self) -> Ticket {
        Ticket {
            id: self.id,
            title: self.title,
            goal: self.goal,
            state: TicketState::WaitingDeps,
            owned_paths: self.owned_paths,
            depends_on: self.depends_on,
            base_sha: None,
            head_sha: None,
            merged_sha: None,
            revision_count: 0,
        }
    }
}

/// `submit_plan`.
#[derive(Debug, Clone, Deserialize)]
pub struct PlanReply {
    pub tickets: Vec<PlanTicket>,
}

/// `@coordinator`'s answer to one exception.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ExceptionReply {
    RetryTicket { ticket_id: TicketId },
    CancelTicket { ticket_id: TicketId },
    AppendTickets { tickets: Vec<PlanTicket> },
    RequestGateOverride { gate_id: String, reason: String },
    Escalate { reason: String },
}

/// `submit_spec`.
#[derive(Debug, Clone, Deserialize)]
pub struct SpecReply {
    pub test_paths: Vec<String>,
    #[serde(default)]
    pub non_goals: Vec<String>,
}

/// `submit_build`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct BuildReply {
    #[serde(default)]
    pub summary: String,
}

/// `submit_spec_verdict`: `"pass"` or `{"revise": "..."}` per axis.
#[derive(Debug, Clone, Deserialize)]
pub struct SpecVerdictReply {
    pub correctness: CriterionVerdict,
    pub simplicity: CriterionVerdict,
    pub scope_fit: CriterionVerdict,
}

/// `submit_diff_signoff`.
#[derive(Debug, Clone, Deserialize)]
pub struct DiffReviewReply {
    pub approved: bool,
    #[serde(default)]
    pub summary: String,
}

/// `submit_blind_findings`.
#[derive(Debug, Clone, Deserialize)]
pub struct JudgeReply {
    #[serde(default)]
    pub findings: Vec<JudgeFindingInput>,
}

/// One `submit_audit_verdicts` entry.
#[derive(Debug, Clone, Deserialize)]
pub struct AuditItem {
    pub finding_id: u64,
    pub verdict: AuditVerdict,
    #[serde(default)]
    pub note: Option<String>,
}

/// `submit_audit_verdicts`.
#[derive(Debug, Clone, Deserialize)]
pub struct AuditReply {
    pub verdicts: Vec<AuditItem>,
}

/// Decodes a reply: the MCP `submission` when present, else the JSON object in `final_text`.
pub fn parse_reply<T: DeserializeOwned>(
    submission: Option<&Value>,
    final_text: &str,
) -> Result<T, EngineError> {
    let value = match submission {
        Some(v) => v.clone(),
        None => extract_json(final_text).ok_or_else(|| {
            EngineError::InvalidInput(format!(
                "agent reply has no JSON object: {}",
                excerpt(final_text)
            ))
        })?,
    };
    serde_json::from_value(value).map_err(|e| {
        EngineError::InvalidInput(format!("agent reply does not match the contract: {e}"))
    })
}

/// The JSON object in `text`: the whole text, a fenced block, or the last `{...}` span that
/// parses (agents often put prose before the object).
pub fn extract_json(text: &str) -> Option<Value> {
    let trimmed = text.trim();
    if let Ok(v @ Value::Object(_)) = serde_json::from_str(trimmed) {
        return Some(v);
    }
    let unfenced = trimmed
        .rsplit_once("```")
        .and_then(|(head, _)| head.rsplit_once("```"))
        .map(|(_, body)| body.trim_start_matches("json").trim());
    if let Some(Ok(v @ Value::Object(_))) = unfenced.map(serde_json::from_str) {
        return Some(v);
    }
    let end = trimmed.rfind('}')?;
    trimmed[..=end]
        .match_indices('{')
        .map(|(start, _)| &trimmed[start..=end])
        .find_map(|candidate| match serde_json::from_str(candidate) {
            Ok(v @ Value::Object(_)) => Some(v),
            _ => None,
        })
}

fn excerpt(text: &str) -> String {
    let t = text.trim();
    match t.char_indices().nth(200) {
        Some((idx, _)) => format!("{}...", &t[..idx]),
        None => t.to_owned(),
    }
}
