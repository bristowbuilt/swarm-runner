use crate::prompt_slicing::{CoordinatorStage, JigPromptHint, slice_role_prompt};
use serde_json::json;
use swarm_checks::{JigRegistry, JigSource};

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
fn prompt_has_each_part_once() -> R {
    let rules = vec![("rules/style.md".to_owned(), "Rule-q7.".to_owned())];
    let hints = ["Hint-q7.", "  "].map(|s| hint(JigSource::BuiltIn, s));
    let prompt = compose_prompt(&PromptInput {
        role: RoleId::Verifier,
        coordinator_stage: None,
        builder_preamble_only: false,
        has_locked_spec: false,
        lens: Some(VerifierLens::DiffReview),
        rules: &rules,
        jig_hints: &hints,
        brief: "Brief-q7.",
        contract: "Contract-q7.",
    })?;
    let lens = "acting through the `diff_review` lens";
    for part in [lens, "Rule-q7.", "Hint-q7.", "Brief-q7.", "Contract-q7."] {
        assert_eq!(prompt.matches(part).count(), 1, "{part}");
    }
    Ok(())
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

fn hint(source: JigSource, body: &str) -> JigPromptHint {
    JigPromptHint {
        source,
        body: body.to_owned(),
    }
}

fn input(role: RoleId) -> PromptInput<'static> {
    PromptInput {
        role,
        lens: None,
        coordinator_stage: None,
        builder_preamble_only: false,
        has_locked_spec: false,
        rules: &[],
        jig_hints: &[],
        brief: "task",
        contract: "contract",
    }
}

#[test]
fn embedded_appendix_and_preserved_jigs_match_snapshots() -> R {
    // FNV-1a snapshots include whitespace and final newlines.
    let fingerprint = |s: &str| {
        s.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        })
    };
    for (role, expected) in [
        (RoleId::Coordinator, 0x93d2_3191_b6ec_0d85),
        (RoleId::Builder, 0x3e0f_9ed4_58ff_ac9f),
        (RoleId::SpecAuthor, 0x9e87_f782_2d22_2fe6),
        (RoleId::Verifier, 0xb6de_bb1d_1ca8_4fba),
    ] {
        assert_eq!(fingerprint(super::role_prompt(role)), expected, "{role:?}");
    }
    for (id, expected) in [
        ("go", 0x1bf8_b2c4_15cd_3948),
        ("rust", 0xeabc_e15c_bbc1_007c),
        ("python", 0xba38_e7ac_340f_de23),
        ("swift", 0x1463_1ced_2f05_0c09),
        ("typescript", 0xfdab_d2e4_4a9c_63b6),
        ("openapi", 0x3771_021e_4a44_c589),
        ("sql-migrations", 0x6829_9057_84aa_4f57),
    ] {
        let body = JigRegistry::builtin(id)
            .and_then(|j| j.prompt_hints)
            .ok_or("missing hints")?;
        assert_eq!(fingerprint(&body), expected, "{id}");
    }
    Ok(())
}

#[test]
fn active_sections_are_exact_and_isolated() -> R {
    let mut coordinator = input(RoleId::Coordinator);
    assert!(compose_prompt(&coordinator).is_err());
    for (stage, heading) in [
        (
            CoordinatorStage::Grounding,
            "## Stage 1 (Grounding & Architecture)",
        ),
        (
            CoordinatorStage::Planning,
            "## Stage 2 (Ticket Decomposition)",
        ),
        (CoordinatorStage::Exception, "## Runtime Exceptions"),
    ] {
        coordinator.coordinator_stage = Some(stage);
        verify_section(coordinator, heading)?;
    }
    let mut verifier = input(RoleId::Verifier);
    assert!(compose_prompt(&verifier).is_err());
    for (lens, heading) in [
        (VerifierLens::PlanReview, "## Plan Review"),
        (VerifierLens::SpecReview, "## Spec Review"),
        (VerifierLens::DiffReview, "## Diff Review"),
        (VerifierLens::BlindJudge, "## Blind Judge"),
        (VerifierLens::TraceAudit, "## Trace Audit"),
    ] {
        verifier.lens = Some(lens);
        verify_section(verifier, heading)?;
    }
    for role in [RoleId::Builder, RoleId::SpecAuthor] {
        let turn = input(role);
        assert!(compose_prompt(&turn)?.starts_with(super::role_prompt(role)));
    }
    let mut builder = input(RoleId::Builder);
    builder.builder_preamble_only = true;
    let prompt = compose_prompt(&builder)?;
    assert!(prompt.contains("wire schemas"));
    assert!(!prompt.contains("## Ticket Implementation"));
    assert!(slice_role_prompt("## Ticket Implementation extra", &builder).is_err());
    assert!(
        slice_role_prompt(
            "## Ticket Implementation\n## Ticket Implementation",
            &builder
        )
        .is_err()
    );
    Ok(())
}

fn verify_section(turn: PromptInput<'_>, heading: &str) -> R {
    let body = super::role_prompt(turn.role);
    let rules = [("a".to_owned(), heading.to_owned())];
    let hints = [hint(JigSource::BuiltIn, heading)];
    let prompt = compose_prompt(&PromptInput {
        rules: &rules,
        jig_hints: &hints,
        brief: heading,
        ..turn
    })?;
    let (role, rest) = prompt
        .split_once("# Project rules")
        .ok_or("rules missing")?;
    assert!(role.starts_with(body.split_once("## ").ok_or("missing heading")?.0));
    assert_eq!(rest.matches(heading).count(), 3);
    assert_eq!(
        role.lines()
            .filter(|s| s.starts_with("## "))
            .collect::<Vec<_>>(),
        [heading]
    );
    let section = body
        .split_once(heading)
        .ok_or("missing section")?
        .1
        .split("\n## ")
        .next()
        .ok_or("empty")?;
    assert!(role.contains(section.trim()));
    if let Some(lens) = turn.lens {
        assert_eq!(
            role.matches(&format!("acting through the `{}` lens", lens.as_str()))
                .count(),
            1
        );
    }
    for marker in body.lines().filter(|s| s.starts_with("## ")) {
        for replacement in [
            format!(" {marker}"),
            format!("{marker} extra"),
            format!("{marker}\n{marker}"),
        ] {
            assert!(slice_role_prompt(&body.replace(marker, &replacement), &turn).is_err());
        }
    }
    Ok(())
}

#[test]
fn jig_sections_follow_source_role_and_lock_state() -> R {
    let hints = [
        hint(JigSource::BuiltIn, "builtin"),
        hint(JigSource::RepoBaseCommit, "private"),
        hint(
            JigSource::BuiltIn,
            concat!(
                "common\n#### Checks only\ncheck-content\n#### Other\n#### Build only suffix\n",
                "#### Build only\nbuild-content\n#### Formal tests only\nformal-content"
            ),
        ),
    ];
    for (role, lens, locked, checks, build, formal) in [
        (RoleId::Coordinator, None, false, false, false, false),
        (
            RoleId::Verifier,
            Some(VerifierLens::BlindJudge),
            false,
            false,
            false,
            false,
        ),
        (
            RoleId::Verifier,
            Some(VerifierLens::DiffReview),
            false,
            false,
            false,
            false,
        ),
        (RoleId::SpecAuthor, None, false, true, false, true),
        (RoleId::Builder, None, false, true, true, false),
        (RoleId::Builder, None, true, true, true, true),
    ] {
        let turn = PromptInput {
            lens,
            has_locked_spec: locked,
            jig_hints: &hints,
            coordinator_stage: Some(CoordinatorStage::Planning),
            ..input(role)
        };
        let prompt = compose_prompt(&turn)?;
        let (_, tail) = prompt
            .split_once("# Toolchain hints")
            .ok_or("missing hints")?;
        assert!(tail.contains("builtin") && tail.contains("common"));
        assert_eq!(
            tail.contains("private"),
            lens != Some(VerifierLens::BlindJudge)
        );
        for text in ["check-content", "#### Other", "#### Build only suffix"] {
            assert_eq!(tail.contains(text), checks);
        }
        assert_eq!(tail.contains("build-content"), build);
        assert_eq!(tail.contains("formal-content"), formal);
    }
    let empty = [
        hint(JigSource::RepoBaseCommit, "private"),
        hint(JigSource::BuiltIn, "  \n#### Checks only\nchecks"),
    ];
    let blind = PromptInput {
        lens: Some(VerifierLens::BlindJudge),
        jig_hints: &empty,
        ..input(RoleId::Verifier)
    };
    assert!(!compose_prompt(&blind)?.contains("# Toolchain hints"));
    Ok(())
}

#[test]
fn canonical_reply_contract_is_unique() -> R {
    let contract = super::reply_contract(SUBMIT_SPEC_BRIEF, "{}");
    let turn = PromptInput {
        contract: &contract,
        coordinator_stage: Some(CoordinatorStage::Grounding),
        ..input(RoleId::Coordinator)
    };
    let prompt = compose_prompt(&turn)?;
    assert_eq!(prompt.matches("MCP tool `submit_spec_brief`").count(), 1);
    assert_eq!(prompt.matches("# Reply").count(), 1);
    assert!(prompt.trim_end().ends_with(&contract));
    for role in [
        RoleId::Coordinator,
        RoleId::Builder,
        RoleId::SpecAuthor,
        RoleId::Verifier,
    ] {
        assert!(!super::role_prompt(role).contains("submit_"));
    }
    Ok(())
}

#[test]
fn bracketed_literal_findings_parse_but_suffixes_and_globs_do_not() -> R {
    use crate::review_batches::ReviewReply as _;
    let reply = |file: &str| {
        json!({
            "findings":[{"severity":"P1","file_path":file,"summary":"missing item"}],
            "reviewed_files":["app/[id].tsx"]
        })
    };
    for path in ["src/a.rs:12", "app/[id].tsx#L1", "src/*.rs", "src/?.rs"] {
        assert!(parse_reply::<JudgeReply>(Some(&reply(path)), "").is_err());
    }
    let value = reply("app/[id].tsx");
    let from_tool = parse_reply::<JudgeReply>(Some(&value), "")?;
    let from_text = parse_reply::<JudgeReply>(None, &value.to_string())?;
    assert_eq!(from_tool.findings, from_text.findings);
    assert_eq!(from_tool.findings[0].file_path, "app/[id].tsx");
    assert!(
        from_tool
            .check_manifest(&["app/d.tsx".into()], &[])
            .is_err()
    );
    from_tool.check_manifest(&["app/[id].tsx".into()], &[])?;
    Ok(())
}
