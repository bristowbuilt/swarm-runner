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
pub(crate) fn compose_prompt(input: &PromptInput<'_>) -> String {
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

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "wired by the spec-brief planning stage")
)]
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
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "wired by the spec-brief plan review stage")
    )]
    #[serde(default)]
    pub missing_requirements: Vec<String>,
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "wired by the spec-brief plan review stage")
    )]
    #[serde(default)]
    pub issues: Vec<String>,
}

/// `@coordinator`'s answer to one exception.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub(crate) enum ExceptionReply {
    RetryTicket { ticket_id: TicketId },
    RespecTicket { ticket_id: TicketId, reason: String },
    CancelTicket { ticket_id: TicketId },
    AppendTickets { tickets: Vec<PlanTicket> },
    RequestGateOverride { gate_id: String, reason: String },
    Escalate { reason: String },
}

/// `submit_spec`.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SpecReply {
    pub test_paths: Vec<String>,
    #[serde(default)]
    pub non_goals: Vec<String>,
}

/// `submit_build`.
#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct BuildReply {
    #[serde(default)]
    pub summary: String,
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
    pub findings: Vec<JudgeFindingInput>,
    #[serde(default)]
    pub reviewed_files: Vec<String>,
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
mod tests {
    use serde_json::json;

    use super::{
        AuditReply, BuildReply, DiffReviewReply, ExceptionReply, JudgeReply, PlanReviewReply,
        PlanReviewVerdict, PlanTicket, PromptInput, SUBMIT_SPEC_BRIEF, compose_prompt, parse_reply,
    };
    use swarm_core::council::AuditVerdict;
    use swarm_core::types::{RoleId, VerifierLens};

    type R = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn prose_with_an_empty_object_is_never_a_clean_pass() {
        for text in [
            "Looks fine to me {}",
            "I checked {} and everything else.",
            "{}",
            "```json\n{}\n```",
            "No findings: {\"ok\": true}",
        ] {
            assert!(
                parse_reply::<JudgeReply>(None, text).is_err(),
                "{text:?} must not parse as zero findings"
            );
        }
    }

    #[test]
    fn the_last_object_matching_the_contract_wins() -> R {
        let text = "Plan: {\"findings\": [{\"severity\": \"P1\", \"file_path\": \"a.rs\", \
                    \"summary\": \"old\"}]}\nFinal answer:\n{\"findings\": [{\"severity\": \
                    \"P0\", \"file_path\": \"b.rs\", \"summary\": \"new\"}]} (see {} above)";
        let parsed: JudgeReply = parse_reply(None, text)?;
        assert_eq!(parsed.findings.len(), 1);
        assert_eq!(parsed.findings[0].file_path, "b.rs");
        let clean: JudgeReply = parse_reply(None, "Done.\n{\"findings\": []}")?;
        assert_eq!(clean.findings.len(), 0);
        let review: DiffReviewReply = parse_reply(
            None,
            "```json\n{\"approved\": false, \"summary\": \"no\"}\n```",
        )?;
        assert!(!review.approved);
        let action: ExceptionReply = parse_reply(
            Some(&json!({"action": "escalate", "reason": "stuck"})),
            "ignored",
        )?;
        assert!(matches!(action, ExceptionReply::Escalate { .. }));
        Ok(())
    }

    #[test]
    fn errors_say_whether_json_was_missing_or_off_contract() {
        let missing = parse_reply::<BuildReply>(None, "no json here").err();
        assert!(missing.is_some_and(|e| e.to_string().contains("no JSON object")));
        let off = parse_reply::<DiffReviewReply>(None, "{\"summary\": \"x\"}").err();
        assert!(off.is_some_and(|e| e.to_string().contains("does not match the contract")));
    }

    #[test]
    fn prompt_has_each_part_once() {
        let rules = vec![("rules/style.md".to_owned(), "Rule-q7.".to_owned())];
        let hints = vec!["Hint-q7.".to_owned(), "  ".to_owned()];
        let prompt = compose_prompt(&PromptInput {
            role: RoleId::Verifier,
            lens: Some(VerifierLens::DiffReview),
            rules: &rules,
            jig_hints: &hints,
            brief: "Brief-q7.",
            contract: "Contract-q7.",
        });
        let lens = "acting through the `diff_review` lens";
        for part in [lens, "Rule-q7.", "Hint-q7.", "Brief-q7.", "Contract-q7."] {
            assert_eq!(prompt.matches(part).count(), 1, "{part}");
        }
    }

    #[test]
    fn audit_item_accepts_optional_duplicate_of() -> R {
        let parsed: AuditReply = parse_reply(
            Some(&json!({
                "verdicts": [
                    {"finding_id": 1, "verdict": "confirmed"},
                    {"finding_id": 2, "verdict": "false_positive", "duplicate_of": null},
                    {"finding_id": 3, "verdict": "confirmed", "duplicate_of": 1, "note": "dup"}
                ]
            })),
            "",
        )?;
        assert_eq!(parsed.verdicts.len(), 3);
        assert_eq!(parsed.verdicts[0].duplicate_of, None);
        assert_eq!(parsed.verdicts[1].duplicate_of, None);
        assert_eq!(parsed.verdicts[2].duplicate_of, Some(1));
        assert_eq!(parsed.verdicts[2].verdict, AuditVerdict::Confirmed);
        assert_eq!(parsed.verdicts[2].note.as_deref(), Some("dup"));
        Ok(())
    }

    #[test]
    fn spec_brief_plan_ticket_and_plan_review_reply_keep_defaults() -> R {
        assert_eq!(SUBMIT_SPEC_BRIEF, "submit_spec_brief");
        let legacy_ticket: PlanTicket = parse_reply(
            Some(&json!({
                "id": "t1",
                "title": "Slice 1",
                "goal": "Build slice 1",
                "owned_paths": ["src/a.rs"]
            })),
            "",
        )?;
        let ticket = legacy_ticket.into_ticket();
        assert_eq!(ticket.covers_requirements, Vec::<String>::new());
        assert_eq!(ticket.must_haves, Vec::<String>::new());
        assert_eq!(ticket.reference_files, Vec::<String>::new());
        assert_eq!(ticket.wiring, Vec::<String>::new());
        assert_eq!(ticket.handoff_summary, None);

        let enriched_ticket: PlanTicket = parse_reply(
            Some(&json!({
                "id": "t2",
                "title": "Slice 2",
                "goal": "Build slice 2",
                "owned_paths": ["src/b.rs"],
                "covers_requirements": ["R1"],
                "must_haves": ["M1", "M2"],
                "reference_files": ["src/lib.rs"],
                "wiring": ["call init()"],
                "handoff_summary": "wired entry point"
            })),
            "",
        )?;
        let enriched = enriched_ticket.into_ticket();
        assert_eq!(enriched.covers_requirements, vec!["R1"]);
        assert_eq!(enriched.must_haves, vec!["M1", "M2"]);
        assert_eq!(enriched.reference_files, vec!["src/lib.rs"]);
        assert_eq!(enriched.wiring, vec!["call init()"]);
        assert_eq!(
            enriched.handoff_summary.as_deref(),
            Some("wired entry point")
        );

        let legacy_review: PlanReviewReply = parse_reply(Some(&json!({"verdict": "approve"})), "")?;
        assert_eq!(legacy_review.verdict, PlanReviewVerdict::Approve);
        assert_eq!(legacy_review.missing_requirements, Vec::<String>::new());
        assert_eq!(legacy_review.issues, Vec::<String>::new());
        let rich_review: PlanReviewReply = parse_reply(
            Some(&json!({
                "verdict": "revise",
                "feedback": "cover R2",
                "missing_requirements": ["R2"],
                "issues": ["split integration_paths"]
            })),
            "",
        )?;
        assert_eq!(rich_review.verdict, PlanReviewVerdict::Revise);
        assert_eq!(rich_review.missing_requirements, vec!["R2"]);
        assert_eq!(rich_review.issues, vec!["split integration_paths"]);
        Ok(())
    }
}
