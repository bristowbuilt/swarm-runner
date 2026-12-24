//! Per-role tool registry, filtering, documentation, and typed submission validation for
//! [`crate::mcp_server::AgentMcpServer`].

use serde_json::{Value, json};
use swarm_core::spec_brief::{RunSpecBrief, validate_spec_brief};
use swarm_core::types::{MemberRecord, RoleId, VerifierLens};

use crate::error::EngineError;
use crate::mcp_export_search::{LIST_EXPORT_FILES, SEARCH_EXPORT};
use crate::mcp_schema::tool_input_schema;
use crate::prompts::{
    AuditReply, BuildReply, DiffReviewReply, ExceptionReply, JudgeReply, PlanReply,
    PlanReviewReply, SUBMIT_AUDIT_VERDICTS, SUBMIT_BLIND_FINDINGS, SUBMIT_BUILD,
    SUBMIT_DIFF_SIGNOFF, SUBMIT_PLAN, SUBMIT_PLAN_REVIEW, SUBMIT_SPEC, SUBMIT_SPEC_VERDICT,
    SpecReply, SpecVerdictReply, parse_reply,
};

pub(crate) use crate::prompts::SUBMIT_SPEC_BRIEF;

pub(crate) const POST_MESSAGE: &str = "post_message";
pub(crate) const READ_MESSAGES: &str = "read_messages";
pub(crate) const EXPAND_TICKET_FENCE: &str = "expand_ticket_fence";

/// Coordinator exception tools; a call is submitted as `{"action": <tool>, ...arguments}`.
pub(crate) const COORDINATOR_ACTIONS: [&str; 7] = [
    "retry_ticket",
    "respec_ticket",
    EXPAND_TICKET_FENCE,
    "cancel_ticket",
    "append_tickets",
    "request_gate_override",
    "escalate",
];

/// `(tool, description)` of every tool the endpoint knows.
pub(crate) const TOOL_DOCS: [(&str, &str); 20] = [
    (POST_MESSAGE, "Post {channel, body} to the run board."),
    (
        READ_MESSAGES,
        "Read board messages: {channel?, after_seq?}.",
    ),
    (
        SUBMIT_SPEC_BRIEF,
        "Submit the grounded run spec brief: {requirements: [{id, summary, source}], invariants?: [{id, rule, source}], existing_patterns?: [{existing_path, pattern}], non_goals?: [...]}.",
    ),
    (
        SUBMIT_PLAN,
        "Submit the ticket DAG: {tickets: [{id, title, goal, owned_paths, depends_on?, acceptance_scenarios?, covers_requirements?, must_haves?, reference_files?, wiring?, handoff_summary?}]}.",
    ),
    (
        SUBMIT_PLAN_REVIEW,
        "Audit the proposed ticket DAG: {verdict: \"approve\"|\"revise\", feedback?: \"...\", blocking?: true|false, missing_requirements?: [...], issues?: [...]}.",
    ),
    (
        "retry_ticket",
        "Restart an in-progress ticket: {ticket_id}.",
    ),
    (
        "respec_ticket",
        "Supersede a defective/unsatisfiable spec and return the ticket to @spec-author: {ticket_id, reason}.",
    ),
    (
        EXPAND_TICKET_FENCE,
        "Add bounded, justified path(s) to an active ticket's owned_paths and re-dispatch it (max 5 paths/call, never frozen/protected/locked/overlapping): {ticket_id, add_paths: [...], reason}.",
    ),
    (
        "cancel_ticket",
        "Cancel a ticket and its dependents: {ticket_id}.",
    ),
    (
        "append_tickets",
        "Append follow-up tickets: {tickets: [...]}.",
    ),
    (
        "request_gate_override",
        "Ask the OWNER to decide on a gate: {gate_id, reason}.",
    ),
    ("escalate", "Hand an exception to the owner: {reason}."),
    (
        SUBMIT_SPEC,
        "Submit the spec: {test_paths: [...], non_goals: [...], scenario_tests?: [{scenario, test}]}.",
    ),
    (
        SUBMIT_BUILD,
        "Finish the build: {summary, scenario_tests?: [{scenario, test}]}.",
    ),
    (
        SUBMIT_SPEC_VERDICT,
        "3-point verdict: {correctness, simplicity, scope_fit, reviewed_files: [...]}; each axis \"pass\" or {\"revise\": \"...\"}.",
    ),
    (
        SUBMIT_DIFF_SIGNOFF,
        "Sign off the pinned commit: {approved, summary, reviewed_files: [...]}.",
    ),
    (
        SUBMIT_BLIND_FINDINGS,
        "Blind findings: {findings: [{severity: P0|P1|P2, file_path, summary}], reviewed_files: [...]}.",
    ),
    (
        SEARCH_EXPORT,
        "Search text in the read-only export snapshot: {query, path?, glob?, literal?, case_insensitive?, max_results?}.",
    ),
    (
        LIST_EXPORT_FILES,
        "List files in the read-only export snapshot: {path?, glob?, max_results?}.",
    ),
    (
        SUBMIT_AUDIT_VERDICTS,
        "Audit: {verdicts: [{finding_id, verdict: confirmed|duplicate|false_positive|out_of_scope, note, duplicate_of?}]}. For duplicate, duplicate_of must name a confirmed finding in this round.",
    ),
];

/// Tools `record` may list and call.
pub(crate) fn allowed_tools(record: &MemberRecord) -> Vec<&'static str> {
    if record.blinded || record.lens == Some(VerifierLens::BlindJudge) {
        return vec![SUBMIT_BLIND_FINDINGS, SEARCH_EXPORT, LIST_EXPORT_FILES];
    }
    let mut tools = vec![POST_MESSAGE, READ_MESSAGES];
    match (record.role, record.lens) {
        (RoleId::Coordinator, _) => {
            tools.push(SUBMIT_SPEC_BRIEF);
            tools.push(SUBMIT_PLAN);
            tools.extend(COORDINATOR_ACTIONS);
        }
        (RoleId::SpecAuthor, _) => tools.push(SUBMIT_SPEC),
        (RoleId::Builder, _) => tools.push(SUBMIT_BUILD),
        (RoleId::Verifier, Some(VerifierLens::PlanReview)) => tools.push(SUBMIT_PLAN_REVIEW),
        (RoleId::Verifier, Some(VerifierLens::SpecReview)) => tools.push(SUBMIT_SPEC_VERDICT),
        (RoleId::Verifier, Some(VerifierLens::DiffReview)) => tools.push(SUBMIT_DIFF_SIGNOFF),
        (RoleId::Verifier, Some(VerifierLens::TraceAudit)) => tools.push(SUBMIT_AUDIT_VERDICTS),
        (RoleId::Verifier, _) => {}
    }
    tools
}

/// Checks a submission against its typed contract so the agent gets the error immediately.
pub(crate) fn validate_submission(tool: &str, value: &Value) -> Result<(), EngineError> {
    let v = Some(value);
    match tool {
        SUBMIT_SPEC_BRIEF => {
            let brief = parse_reply::<RunSpecBrief>(v, "")?;
            validate_spec_brief(&brief).map_err(Into::into)
        }
        SUBMIT_PLAN => parse_reply::<PlanReply>(v, "").map(drop),
        SUBMIT_PLAN_REVIEW => {
            if let Some(blocking) = value.get("blocking")
                && !blocking.is_boolean()
            {
                return Err(EngineError::InvalidInput(
                    "field `blocking` must be a boolean".to_owned(),
                ));
            }
            parse_reply::<PlanReviewReply>(v, "").map(drop)
        }
        SUBMIT_SPEC => parse_reply::<SpecReply>(v, "").map(drop),
        SUBMIT_BUILD => parse_reply::<BuildReply>(v, "").map(drop),
        SUBMIT_SPEC_VERDICT => parse_reply::<SpecVerdictReply>(v, "").map(drop),
        SUBMIT_DIFF_SIGNOFF => parse_reply::<DiffReviewReply>(v, "").map(drop),
        SUBMIT_BLIND_FINDINGS => parse_reply::<JudgeReply>(v, "").map(drop),
        SUBMIT_AUDIT_VERDICTS => parse_reply::<AuditReply>(v, "")?
            .verdicts
            .iter()
            .try_for_each(crate::council::validate_audit_item),
        _ => parse_reply::<ExceptionReply>(v, "").map(drop),
    }
}

pub(crate) fn list_tools(record: &MemberRecord) -> Value {
    let allowed = allowed_tools(record);
    let tools: Vec<Value> = TOOL_DOCS
        .iter()
        .filter(|(name, _)| allowed.contains(name))
        .map(|(name, doc)| {
            json!({
                "name": name,
                "description": doc,
                "inputSchema": tool_input_schema(name),
            })
        })
        .collect();
    json!({ "tools": tools })
}

pub(crate) fn tool_doc(name: &str) -> &'static str {
    TOOL_DOCS
        .iter()
        .find(|(n, _)| *n == name)
        .map_or("", |(_, doc)| *doc)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use swarm_core::ids::MemberName;
    use swarm_core::types::{MemberRecord, MemberState, RoleId, VerifierLens};

    use super::{
        EXPAND_TICKET_FENCE, SUBMIT_SPEC_BRIEF, allowed_tools, list_tools, tool_doc,
        validate_submission,
    };
    use crate::prompts::{
        SUBMIT_AUDIT_VERDICTS, SUBMIT_BUILD, SUBMIT_PLAN, SUBMIT_PLAN_REVIEW, SUBMIT_SPEC,
    };

    type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    fn member(
        name: &str,
        role: RoleId,
        lens: Option<VerifierLens>,
        blinded: bool,
    ) -> Res<MemberRecord> {
        Ok(MemberRecord {
            name: MemberName::parse(name)?,
            role,
            lens,
            blinded,
            ticket_id: None,
            provider: "anthropic".to_owned(),
            model: "claude-sonnet".to_owned(),
            worktree_path: None,
            state: MemberState::Waiting,
            session_id: None,
            turns_used: 0,
            current_turn_started_at: None,
            last_activity_at: None,
        })
    }

    #[test]
    fn submit_spec_brief_is_coordinator_only_and_validated() -> Res<()> {
        let coord = member("coordinator", RoleId::Coordinator, None, false)?;
        let listed = list_tools(&coord);
        let names: Vec<&str> = listed["tools"]
            .as_array()
            .ok_or("tools array missing")?
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(names.contains(&SUBMIT_SPEC_BRIEF));
        assert!(names.contains(&SUBMIT_PLAN));

        for (role, lens, blinded) in [
            (RoleId::SpecAuthor, None, false),
            (RoleId::Builder, None, false),
            (RoleId::Verifier, Some(VerifierLens::PlanReview), false),
            (RoleId::Verifier, Some(VerifierLens::SpecReview), false),
            (RoleId::Verifier, Some(VerifierLens::DiffReview), false),
            (RoleId::Verifier, Some(VerifierLens::TraceAudit), false),
            (RoleId::Verifier, Some(VerifierLens::BlindJudge), true),
        ] {
            let other = member("worker-1", role, lens, blinded)?;
            let tools = allowed_tools(&other);
            assert!(
                !tools.contains(&SUBMIT_SPEC_BRIEF) && !tools.contains(&"respec_ticket"),
                "{role:?}/{lens:?} must not access submit_spec_brief or respec_ticket"
            );
        }

        // Empty requirements fail validate_spec_brief; valid RunSpecBrief passes.
        assert!(validate_submission(SUBMIT_SPEC_BRIEF, &json!({"requirements": []})).is_err());
        assert!(
            validate_submission(
                SUBMIT_SPEC_BRIEF,
                &json!({"requirements": [{"id": "R1", "summary": "S", "source": "goal"}]})
            )
            .is_ok()
        );
        // Optional `blocking` boolean on submit_plan_review is accepted, and non-boolean rejected.
        assert!(
            validate_submission(
                SUBMIT_PLAN_REVIEW,
                &json!({"verdict": "revise", "blocking": true, "missing_requirements": ["R2"]})
            )
            .is_ok()
        );
        assert!(
            validate_submission(
                SUBMIT_PLAN_REVIEW,
                &json!({"verdict": "revise", "blocking": "yes"})
            )
            .is_err()
        );
        let bad_blocking = crate::mcp_schema::format_validation_error(
            SUBMIT_PLAN_REVIEW,
            "",
            &json!({"verdict": "revise", "blocking": "yes"}),
            &crate::error::EngineError::InvalidInput("bad type".to_owned()),
        );
        assert!(
            bad_blocking.contains("blocking") && bad_blocking.contains("boolean"),
            "{bad_blocking}"
        );
        Ok(())
    }

    #[test]
    fn submit_build_and_submit_spec_validate_optional_scenario_tests() {
        assert!(tool_doc(SUBMIT_BUILD).contains("scenario_tests?"));
        assert!(tool_doc(SUBMIT_SPEC).contains("scenario_tests?"));

        // Legacy callers without scenario_tests remain valid.
        assert!(validate_submission(SUBMIT_BUILD, &json!({"summary": "done"})).is_ok());
        assert!(validate_submission(SUBMIT_SPEC, &json!({"test_paths": ["tests/a.rs"]})).is_ok());

        // Enriched callers with valid scenario_tests pass.
        let refs = json!([{"scenario": "happy path", "test": "suite::happy"}]);
        assert!(
            validate_submission(
                SUBMIT_BUILD,
                &json!({"summary": "done", "scenario_tests": refs})
            )
            .is_ok()
        );
        assert!(
            validate_submission(
                SUBMIT_SPEC,
                &json!({"test_paths": ["tests/a.rs"], "scenario_tests": refs})
            )
            .is_ok()
        );

        // Malformed scenario_tests are rejected.
        assert!(
            validate_submission(
                SUBMIT_BUILD,
                &json!({"summary": "done", "scenario_tests": "[]"})
            )
            .is_err()
        );
        assert!(
            validate_submission(
                SUBMIT_BUILD,
                &json!({"summary": "done", "scenario_tests": [{"scenario": "only"}]})
            )
            .is_err()
        );
        assert!(
            validate_submission(
                SUBMIT_SPEC,
                &json!({"test_paths": ["tests/a.rs"], "scenario_tests": [{"test": "only"}]})
            )
            .is_err()
        );
        let bad_type = crate::mcp_schema::format_validation_error(
            SUBMIT_BUILD,
            tool_doc(SUBMIT_BUILD),
            &json!({"summary": "done", "scenario_tests": "[]"}),
            &crate::error::EngineError::InvalidInput("bad type".to_owned()),
        );
        assert!(
            bad_type.contains("scenario_tests") && bad_type.contains("JSON array"),
            "{bad_type}"
        );
    }

    #[test]
    fn submit_audit_verdicts_doc_mentions_optional_duplicate_of_and_validates() {
        assert!(tool_doc(SUBMIT_AUDIT_VERDICTS).contains("duplicate_of?"));
        for (target, valid) in [(Some(1), true), (None, false), (Some(2), false)] {
            let reply =
                json!({"verdicts":[{"finding_id":2,"verdict":"duplicate","duplicate_of":target}]});
            assert_eq!(
                validate_submission(SUBMIT_AUDIT_VERDICTS, &reply).is_ok(),
                valid
            );
        }
        assert!(
            validate_submission(
                SUBMIT_AUDIT_VERDICTS,
                &json!({"verdicts": [{"finding_id": 1, "verdict": "confirmed", "note": "root"}]})
            )
            .is_ok()
        );
        assert!(
            validate_submission(
                SUBMIT_AUDIT_VERDICTS,
                &json!({"verdicts": [{"finding_id": 2, "verdict": "confirmed", "note": "dup", "duplicate_of": 1}]})
            )
            .is_ok()
        );
        assert!(
            validate_submission(
                SUBMIT_AUDIT_VERDICTS,
                &json!({"verdicts": [{"finding_id": 2, "verdict": "confirmed", "duplicate_of": "one"}]})
            )
            .is_err()
        );
    }

    #[test]
    fn expand_ticket_fence_is_coordinator_only_and_validated() -> Res<()> {
        let coord = member("coordinator", RoleId::Coordinator, None, false)?;
        let listed = list_tools(&coord);
        let names: Vec<&str> = listed["tools"]
            .as_array()
            .ok_or("tools array missing")?
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(names.contains(&EXPAND_TICKET_FENCE));
        assert!(tool_doc(EXPAND_TICKET_FENCE).contains("add_paths"));

        for (role, lens, blinded) in [
            (RoleId::SpecAuthor, None, false),
            (RoleId::Builder, None, false),
            (RoleId::Verifier, Some(VerifierLens::PlanReview), false),
            (RoleId::Verifier, Some(VerifierLens::SpecReview), false),
            (RoleId::Verifier, Some(VerifierLens::DiffReview), false),
            (RoleId::Verifier, Some(VerifierLens::TraceAudit), false),
            (RoleId::Verifier, Some(VerifierLens::BlindJudge), true),
        ] {
            let other = member("worker-1", role, lens, blinded)?;
            assert!(
                !allowed_tools(&other).contains(&EXPAND_TICKET_FENCE),
                "{role:?}/{lens:?} must not access expand_ticket_fence"
            );
        }

        assert!(
            validate_submission(
                EXPAND_TICKET_FENCE,
                &json!({
                    "action": EXPAND_TICKET_FENCE,
                    "ticket_id": "t1",
                    "add_paths": ["src/seam.rs"],
                    "reason": "1-file compile seam"
                })
            )
            .is_ok()
        );
        assert!(
            validate_submission(
                EXPAND_TICKET_FENCE,
                &json!({
                    "action": EXPAND_TICKET_FENCE,
                    "ticket_id": "t1",
                    "add_paths": "src/seam.rs",
                    "reason": "wrong type"
                })
            )
            .is_err()
        );
        assert!(
            validate_submission(
                EXPAND_TICKET_FENCE,
                &json!({
                    "action": EXPAND_TICKET_FENCE,
                    "ticket_id": "t1"
                })
            )
            .is_err()
        );
        Ok(())
    }
}
