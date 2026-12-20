use serde_json::json;

use super::{
    AuditReply, BuildReply, DiffReviewReply, ExceptionReply, JudgeReply, PlanReviewReply,
    PlanReviewVerdict, PlanTicket, PromptInput, SUBMIT_SPEC_BRIEF, SpecReply, compose_prompt,
    parse_reply,
};
use swarm_core::council::AuditVerdict;
use swarm_core::scenario_trace::ScenarioTestRef;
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

#[test]
fn build_and_spec_replies_default_and_parse_scenario_tests() -> R {
    let legacy_build: BuildReply = parse_reply(Some(&json!({"summary": "done"})), "")?;
    assert_eq!(legacy_build.summary, "done");
    assert_eq!(legacy_build.scenario_tests, Vec::<ScenarioTestRef>::new());

    let empty_build: BuildReply = parse_reply(None, "{}")?;
    assert_eq!(empty_build.summary, "");
    assert_eq!(empty_build.scenario_tests, Vec::<ScenarioTestRef>::new());

    let enriched_build: BuildReply = parse_reply(
        Some(&json!({
            "summary": "added handler",
            "scenario_tests": [
                {"scenario": "happy path", "test": "handler::ok"},
                {"scenario": "error path", "test": "handler::err"}
            ]
        })),
        "",
    )?;
    assert_eq!(enriched_build.summary, "added handler");
    assert_eq!(
        enriched_build.scenario_tests,
        vec![
            ScenarioTestRef {
                scenario: "happy path".to_owned(),
                test: "handler::ok".to_owned(),
            },
            ScenarioTestRef {
                scenario: "error path".to_owned(),
                test: "handler::err".to_owned(),
            },
        ]
    );

    let legacy_spec: SpecReply = parse_reply(Some(&json!({"test_paths": ["tests/a.rs"]})), "")?;
    assert_eq!(legacy_spec.test_paths, vec!["tests/a.rs"]);
    assert_eq!(legacy_spec.non_goals, Vec::<String>::new());
    assert_eq!(legacy_spec.scenario_tests, Vec::<ScenarioTestRef>::new());

    let enriched_spec: SpecReply = parse_reply(
        None,
        r#"{"test_paths": ["tests/b.rs"], "non_goals": ["perf"], "scenario_tests": [{"scenario": "offline", "test": "tests::offline"}]}"#,
    )?;
    assert_eq!(enriched_spec.test_paths, vec!["tests/b.rs"]);
    assert_eq!(enriched_spec.non_goals, vec!["perf"]);
    assert_eq!(
        enriched_spec.scenario_tests,
        vec![ScenarioTestRef {
            scenario: "offline".to_owned(),
            test: "tests::offline".to_owned(),
        }]
    );

    assert!(
        parse_reply::<BuildReply>(
            Some(&json!({"summary": "x", "scenario_tests": [{"scenario": "only"}]})),
            "",
        )
        .is_err()
    );
    assert!(
        parse_reply::<SpecReply>(
            Some(&json!({"test_paths": ["tests/a.rs"], "scenario_tests": "not-an-array"})),
            "",
        )
        .is_err()
    );
    assert!(
        parse_reply::<SpecReply>(
            Some(&json!({"test_paths": ["tests/a.rs"], "scenario_tests": [{"test": "only"}]})),
            "",
        )
        .is_err()
    );
    Ok(())
}
