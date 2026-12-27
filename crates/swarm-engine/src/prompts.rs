//! The four embedded role prompts, O(N) turn prompt composition, and typed parsing of agent
//! replies. A reply arrives either as an MCP tool submission or as JSON in the turn's final
//! text; both decode through [`parse_reply`] into the same typed structs, so mock turns and
//! live CLIs drive identical handlers.

use std::fmt::Write as _;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use swarm_core::council::{AuditVerdict, JudgeFindingInput};
use swarm_core::ids::TicketId;
use swarm_core::scenario_trace::ScenarioTestRef;
use swarm_core::spec::CriterionVerdict;
use swarm_core::ticket::{Ticket, TicketState};
use swarm_core::types::{RoleId, VerifierLens};

use crate::error::EngineError;

pub(crate) const COORDINATOR_PROMPT: &str = include_str!("../../../packs/roles/coordinator.md");
pub(crate) const SPEC_AUTHOR_PROMPT: &str = include_str!("../../../packs/roles/spec-author.md");
pub(crate) const BUILDER_PROMPT: &str = include_str!("../../../packs/roles/builder.md");
pub(crate) const VERIFIER_PROMPT: &str = include_str!("../../../packs/roles/verifier.md");

/// The embedded prompt of `role`.
pub(crate) const fn role_prompt(role: RoleId) -> &'static str {
    match role {
        RoleId::Coordinator => COORDINATOR_PROMPT,
        RoleId::SpecAuthor => SPEC_AUTHOR_PROMPT,
        RoleId::Builder => BUILDER_PROMPT,
        RoleId::Verifier => VERIFIER_PROMPT,
    }
}

/// Everything one turn prompt is built from.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PromptInput<'a> {
    pub role: RoleId,
    pub lens: Option<VerifierLens>,
    pub coordinator_stage: Option<crate::prompt_slicing::CoordinatorStage>,
    pub builder_preamble_only: bool,
    pub has_locked_spec: bool,
    /// `(path, body)` of the base-commit `.swarm/rules/*.md`.
    pub rules: &'a [(String, String)],
    /// Prompt hints of the run's jigs.
    pub jig_hints: &'a [crate::prompt_slicing::JigPromptHint],
    /// The task: ticket prompt, diff, findings, exception...
    pub brief: &'a str,
    /// The reply contract (see [`reply_contract`]).
    pub contract: &'a str,
}

/// Role prompt, lens, project rules, jig hints, brief and reply contract, each appended once.
pub(crate) fn compose_prompt(input: &PromptInput<'_>) -> Result<String, EngineError> {
    let mut out = crate::prompt_slicing::slice_role_prompt(role_prompt(input.role), input)?;
    if let Some(lens) = input.lens {
        let _ = write!(
            out,
            "\n\nYou are acting through the `{}` lens.",
            lens.as_str()
        );
        if lens == VerifierLens::BlindJudge {
            out.push_str(
                " Calling `run_command`, `bash` or any shell command immediately aborts the turn. \
                 Use `read_file`/`Read`, `search_export`, `list_export_files`, `Glob` or `Grep`.",
            );
        }
    }
    if !input.rules.is_empty() {
        out.push_str("\n\n# Project rules\n");
        for (path, body) in input.rules {
            let _ = write!(out, "\n## {path}\n{}\n", body.trim());
        }
    }
    let hints: Vec<String> = input
        .jig_hints
        .iter()
        .filter_map(|h| crate::prompt_slicing::filter_jig_hint(h, input))
        .collect();
    if !hints.is_empty() {
        out.push_str("\n\n# Toolchain hints\n");
        for hint in hints {
            let _ = write!(out, "\n{hint}\n");
        }
    }
    let _ = write!(out, "\n\n# Task\n\n{}\n", input.brief.trim());
    let _ = write!(out, "\n# Reply\n\n{}\n", input.contract.trim());
    Ok(out)
}

pub(crate) const SUBMIT_SPEC_BRIEF: &str = "submit_spec_brief";
pub(crate) const SUBMIT_PLAN: &str = "submit_plan";
pub(crate) const SUBMIT_PLAN_REVIEW: &str = "submit_plan_review";
pub(crate) const SUBMIT_SPEC: &str = "submit_spec";
pub(crate) const SUBMIT_BUILD: &str = "submit_build";
pub(crate) const SUBMIT_SPEC_VERDICT: &str = "submit_spec_verdict";
pub(crate) const SUBMIT_DIFF_SIGNOFF: &str = "submit_diff_signoff";
pub(crate) const SUBMIT_BLIND_FINDINGS: &str = "submit_blind_findings";
pub(crate) const SUBMIT_AUDIT_VERDICTS: &str = "submit_audit_verdicts";

/// "Call `tool` or reply with only `example`".
pub(crate) fn reply_contract(tool: &str, example: &str) -> String {
    format!(
        "When you are done, call the MCP tool `{tool}` with the result, or end your reply with \
         ONLY this JSON object (no prose, no code fence):\n{example}"
    )
}

/// A ticket as written by `@coordinator`; progress fields are always reset by the scheduler.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PlanTicket {
    pub id: TicketId,
    pub title: String,
    pub goal: String,
    pub owned_paths: Vec<String>,
    #[serde(default)]
    pub depends_on: Vec<TicketId>,
    #[serde(default)]
    pub acceptance_scenarios: Vec<String>,
    #[serde(default)]
    pub covers_requirements: Vec<String>,
    #[serde(default)]
    pub must_haves: Vec<String>,
    #[serde(default)]
    pub reference_files: Vec<String>,
    #[serde(default)]
    pub wiring: Vec<String>,
    #[serde(default)]
    pub handoff_summary: Option<String>,
}

impl PlanTicket {
    pub(crate) fn into_ticket(self) -> Ticket {
        Ticket {
            id: self.id,
            title: self.title,
            goal: self.goal,
            state: TicketState::WaitingDeps,
            owned_paths: self.owned_paths,
            depends_on: self.depends_on,
            acceptance_scenarios: self.acceptance_scenarios,
            covers_requirements: self.covers_requirements,
            must_haves: self.must_haves,
            reference_files: self.reference_files,
            wiring: self.wiring,
            handoff_summary: self.handoff_summary,
            base_sha: None,
            head_sha: None,
            merged_sha: None,
            revision_count: 0,
        }
    }
}

/// `submit_plan`.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct PlanReply {
    pub tickets: Vec<PlanTicket>,
}

/// Verdict of the cross-family `plan_review` gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PlanReviewVerdict {
    Approve,
    Revise,
}

/// `submit_plan_review`.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct PlanReviewReply {
    pub verdict: PlanReviewVerdict,
    #[serde(default)]
    pub feedback: Option<String>,
    #[serde(default)]
    pub blocking: Option<bool>,
    #[serde(default)]
    pub missing_requirements: Vec<String>,
    #[serde(default)]
    pub issues: Vec<String>,
}

/// `@coordinator`'s answer to one exception.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub(crate) enum ExceptionReply {
    RetryTicket {
        ticket_id: TicketId,
    },
    RespecTicket {
        ticket_id: TicketId,
        reason: String,
    },
    ExpandTicketFence {
        ticket_id: TicketId,
        add_paths: Vec<String>,
        reason: String,
    },
    CancelTicket {
        ticket_id: TicketId,
    },
    AppendTickets {
        tickets: Vec<PlanTicket>,
    },
    RequestGateOverride {
        gate_id: String,
        reason: String,
    },
    Escalate {
        reason: String,
    },
}

/// `submit_spec`.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SpecReply {
    pub test_paths: Vec<String>,
    #[serde(default)]
    pub non_goals: Vec<String>,
    #[serde(default)]
    pub scenario_tests: Vec<ScenarioTestRef>,
}

/// `submit_build`.
#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct BuildReply {
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub scenario_tests: Vec<ScenarioTestRef>,
}

/// `submit_spec_verdict`: `"pass"` or `{"revise": "..."}` per axis, plus `reviewed_files`.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SpecVerdictReply {
    pub correctness: CriterionVerdict,
    pub simplicity: CriterionVerdict,
    pub scope_fit: CriterionVerdict,
    #[serde(default)]
    pub reviewed_files: Vec<String>,
}

/// `submit_diff_signoff`.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct DiffReviewReply {
    pub approved: bool,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub reviewed_files: Vec<String>,
}

/// `submit_blind_findings`. `findings` is required: prose that happens to contain `{}` must
/// never read as a clean pass.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct JudgeReply {
    #[serde(default)]
    pub quality: Option<swarm_core::delivery::Review>,
    #[serde(deserialize_with = "judge_findings")]
    pub findings: Vec<JudgeFindingInput>,
    #[serde(default)]
    pub reviewed_files: Vec<String>,
}

fn judge_findings<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Vec<JudgeFindingInput>, D::Error> {
    let findings = Vec::<JudgeFindingInput>::deserialize(d)?;
    for finding in &findings {
        finding.validate_path().map_err(serde::de::Error::custom)?;
    }
    Ok(findings)
}

/// One `submit_audit_verdicts` entry.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct AuditItem {
    pub finding_id: u64,
    pub verdict: AuditVerdict,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub duplicate_of: Option<u64>,
}

/// `submit_audit_verdicts`.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct AuditReply {
    pub verdicts: Vec<AuditItem>,
}

/// Decodes a reply: the MCP `submission` when present, else the JSON object in `final_text`
/// that matches `T`.
pub(crate) fn parse_reply<T: DeserializeOwned>(
    submission: Option<&Value>,
    final_text: &str,
) -> Result<T, EngineError> {
    let contract = |e: serde_json::Error| {
        EngineError::InvalidInput(format!("agent reply does not match the contract: {e}"))
    };
    if let Some(value) = submission {
        return serde_json::from_value(value.clone()).map_err(contract);
    }
    match extract_json(final_text) {
        Ok(parsed) => Ok(parsed),
        Err(Some(err)) => Err(contract(err)),
        Err(None) => Err(EngineError::InvalidInput(format!(
            "agent reply has no JSON object: {}",
            excerpt(final_text)
        ))),
    }
}

/// The JSON object in `text` that deserializes as `T`: the whole text, a fenced block, else
/// the last-starting `{...}` object that does (agents often wrap the object in prose, and
/// prose may hold stray objects). `Err(Some(_))` carries why the last object did not match;
/// `Err(None)` means there was no JSON object at all.
pub(crate) fn extract_json<T: DeserializeOwned>(
    text: &str,
) -> Result<T, Option<serde_json::Error>> {
    let trimmed = text.trim();
    let unfenced = trimmed
        .rsplit_once("```")
        .and_then(|(head, _)| head.rsplit_once("```"))
        .map(|(_, body)| body.trim_start_matches("json").trim());
    let mut mismatch = None;
    let mut matches = |value: Value| match serde_json::from_value::<T>(value) {
        Ok(parsed) => Some(parsed),
        Err(err) => {
            mismatch.get_or_insert(err);
            None
        }
    };
    for whole in std::iter::once(trimmed).chain(unfenced) {
        if let Ok(value @ Value::Object(_)) = serde_json::from_str(whole)
            && let Some(parsed) = matches(value)
        {
            return Ok(parsed);
        }
    }
    for (start, _) in trimmed.rmatch_indices('{') {
        let mut values = serde_json::Deserializer::from_str(&trimmed[start..]).into_iter::<Value>();
        if let Some(Ok(value @ Value::Object(_))) = values.next()
            && let Some(parsed) = matches(value)
        {
            return Ok(parsed);
        }
    }
    Err(mismatch)
}

fn excerpt(text: &str) -> String {
    let t = text.trim();
    match t.char_indices().nth(200) {
        Some((idx, _)) => format!("{}...", &t[..idx]),
        None => t.to_owned(),
    }
}

#[cfg(test)]
#[path = "prompts_tests.rs"]
mod tests;
