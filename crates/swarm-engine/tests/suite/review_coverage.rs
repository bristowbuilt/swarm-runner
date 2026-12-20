//! Real-path drills for review delivery: unclipped >200 KB diffs, generated-file filtering &
//! trust boundaries, coverage follow-ups, incomplete-council escalation, `SpecReview` coverage,
//! and blind-judge redaction.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use swarm_checks::ProjectCheckRegistry;
use swarm_core::controls::Actor;
use swarm_core::council::{CouncilOutcome, CouncilStatus};
use swarm_core::gates::DecisionKind;
use swarm_core::ids::MemberName;
use swarm_core::ports::{TurnOutcome, TurnRequest};
use swarm_core::scheduler::{PauseReason, RunState};
use swarm_core::types::{Rigour, RoleId, VerifierLens};
use swarm_drivers::DriverError;

use crate::common::{
    Harness, Res, Script, WAIT, commit_all, manifest_review_files, respond, spec, write,
};
use crate::support::{
    batch_diff_files, io_err, is_spec_brief_turn, ok_json, spec_brief_reply, two_file_plan,
    write_files_builder,
};

const TWO_RS: &[(&str, &str)] = &[
    ("src/one.rs", "pub fn one() -> u8 { 1 }\n"),
    ("src/two.rs", "pub fn two() -> u8 { 2 }\n"),
];

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn large_change_with_generated_files_first_delivers_all_code_and_records_coverage() -> Res<()>
{
    let script = Script::default();
    let handler = move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        let ws = Path::new(&req.workspace_path);
        match (req.role, req.lens) {
            (RoleId::Coordinator, _) if is_spec_brief_turn(req) => Ok(spec_brief_reply()),
            (RoleId::Coordinator, _) => Ok(ok_json(
                "sess-coord",
                &serde_json::json!({ "tickets": [{ "id": "g1", "title": "Code + generated", "goal": "write files", "owned_paths": [".sqlx/**", "Cargo.lock", "gen/**", "custom_gen/**", "src/**"], "covers_requirements": ["R1"], "must_haves": ["m1", "m2"], "acceptance_scenarios": ["s1", "s2", "s3"] }] }),
            )),
            (RoleId::Builder, _) => {
                let big_sqlx = format!("{{\"query\":\"{}\"}}\n", "Q".repeat(230 * 1024));
                write(ws, ".sqlx/query-0001.json", &big_sqlx).map_err(io_err)?;
                write(ws, "Cargo.lock", &"# lock\n".repeat(400)).map_err(io_err)?;
                write(ws, "gen/attr.txt", &"ATTR_GEN_BODY\n".repeat(200)).map_err(io_err)?;
                write(ws, "custom_gen/out.dat", &"CUSTOM_GEN_BODY\n".repeat(200))
                    .map_err(io_err)?;
                let (tests, refs) = crate::support::rust_scenario_tests(&[
                    "s1".to_owned(),
                    "s2".to_owned(),
                    "s3".to_owned(),
                ]);
                write(
                    ws,
                    "src/alpha.rs",
                    &format!("pub const ALPHA: &str = \"ALPHA_SENTINEL_123\";\n{tests}"),
                )
                .map_err(io_err)?;
                write(
                    ws,
                    "src/zeta.rs",
                    "pub const ZETA: &str = \"ZETA_SENTINEL_456\";\n",
                )
                .map_err(io_err)?;
                Ok(ok_json(
                    "sess-build",
                    &serde_json::json!({"summary":"wrote generated and source files","scenario_tests":refs}),
                ))
            }
            _ => respond(req, &script),
        }
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    write(
        &h.repo,
        ".gitattributes",
        "gen/attr.txt linguist-generated\n",
    )?;
    commit_all(&h.repo, "add gitattributes")?;
    let owner_cfg = h.home.join("owner-config.toml");
    let existing = std::fs::read_to_string(&owner_cfg)?;
    std::fs::write(
        &owner_cfg,
        format!("{existing}\n[review]\ngenerated_patterns = [\"custom_gen/**\"]\n"),
    )?;

    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "gen",
                "ship feature",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );

    let judges: Vec<_> = h
        .mock
        .requests()
        .into_iter()
        .filter(|r| r.lens == Some(VerifierLens::BlindJudge))
        .collect();
    assert_eq!(judges.len(), 2);
    for judge in &judges {
        let p = &judge.prompt;
        assert!(p.contains("ALPHA_SENTINEL_123") && p.contains("ZETA_SENTINEL_456"));
        for gen_path in [
            ".sqlx/query-0001.json",
            "Cargo.lock",
            "gen/attr.txt",
            "custom_gen/out.dat",
        ] {
            assert!(p.contains(gen_path), "manifest missing {gen_path}");
        }
        assert!(
            p.contains("generated, not reviewed line by line")
                && !p.contains(&"Q".repeat(200))
                && !p.contains("ATTR_GEN_BODY")
                && !p.contains("CUSTOM_GEN_BODY")
        );
        assert!(
            p.find("### Hand-written files to review") < p.find("### Generated / vendored files")
        );
        let lower = p.to_ascii_lowercase();
        for leak in [
            "judge-1-1",
            "judge-1-2",
            "build-g1",
            "review-g1",
            "claude",
            "codex",
            "gemini",
            "anthropic",
            "openai",
        ] {
            assert!(!lower.contains(leak), "blind brief leaked {leak}");
        }
    }
    let round = h
        .engine
        .list_council_rounds(&run)
        .await?
        .pop()
        .ok_or("no round")?;
    assert_eq!(round.status, CouncilStatus::Passed);
    assert_eq!(round.judge_coverage.len(), 2);
    for cov in round.judge_coverage.values() {
        assert_eq!(cov.files_to_review, vec!["src/alpha.rs", "src/zeta.rs"]);
        assert!(cov.is_complete() && cov.generated_files.len() == 4);
    }
    let turns = h.engine.list_turn_usage(&run, false).await?;
    assert_eq!(
        turns
            .iter()
            .filter(|t| t.member.as_str().starts_with("judge-")
                && t.review_coverage
                    .as_ref()
                    .is_some_and(|c| c.reviewed_files == vec!["src/alpha.rs", "src/zeta.rs"]))
            .count(),
        2
    );
    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn large_hand_written_diff_over_200kb_is_not_clipped_for_diff_review_or_judge() -> Res<()> {
    let script = Script::default();
    let handler = move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        let ws = Path::new(&req.workspace_path);
        match (req.role, req.lens) {
            (RoleId::Coordinator, _) if is_spec_brief_turn(req) => Ok(spec_brief_reply()),
            (RoleId::Coordinator, _) => Ok(ok_json(
                "sess-coord",
                &serde_json::json!({ "tickets": [{ "id": "big", "title": "Large change", "goal": "write >200KB", "owned_paths": ["src/**", "tests/big.sh"], "covers_requirements": ["R1"], "must_haves": ["m1", "m2"], "acceptance_scenarios": ["scenario-big-happy", "scenario-big-offline", "scenario-big-nav"] }] }),
            )),
            (RoleId::Builder, _) => {
                let f1 = format!(
                    "{}// END_OF_PART_1_MARKER\n",
                    "// line-1-padding\n".repeat(6500)
                );
                let f2 = format!(
                    "{}// END_OF_PART_2_MARKER\n",
                    "// line-2-padding\n".repeat(6500)
                );
                write(ws, "src/big.txt", "done-big\n").map_err(io_err)?;
                write(ws, "src/part1.rs", &f1).map_err(io_err)?;
                write(ws, "src/part2.rs", &f2).map_err(io_err)?;
                Ok(ok_json(
                    "sess-build",
                    &serde_json::json!({"summary":"wrote 230KB","scenario_tests":crate::support::scenario_tests_json("big")}),
                ))
            }
            (RoleId::Verifier, Some(VerifierLens::DiffReview)) => Ok(ok_json(
                "sess-rev",
                &serde_json::json!({"approved": true, "summary": "ok", "reviewed_files": batch_diff_files(&req.prompt)}),
            )),
            (RoleId::Verifier, Some(VerifierLens::BlindJudge)) => Ok(ok_json(
                "sess-judge",
                &serde_json::json!({"findings": [], "reviewed_files": batch_diff_files(&req.prompt)}),
            )),
            _ => respond(req, &script),
        }
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    let run = h
        .engine
        .launch_run(
            spec(&h.repo_entry.id, "big", "large diff", Rigour::Formal, None),
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    let diff_prompts: String = h
        .mock
        .requests()
        .into_iter()
        .filter(|r| r.lens == Some(VerifierLens::DiffReview))
        .map(|r| r.prompt)
        .collect();
    assert!(
        diff_prompts.contains("END_OF_PART_1_MARKER")
            && diff_prompts.contains("END_OF_PART_2_MARKER")
            && !diff_prompts.contains("[truncated]")
    );
    let j1_prompts: Vec<String> = h
        .mock
        .requests()
        .into_iter()
        .filter(|r| r.member.as_str() == "judge-1-1")
        .map(|r| r.prompt)
        .collect();
    let combined = j1_prompts.join("\n");
    assert!(
        j1_prompts.len() >= 2
            && combined.contains("END_OF_PART_1_MARKER")
            && combined.contains("END_OF_PART_2_MARKER")
            && !combined.contains("[truncated]")
    );
    h.engine.shutdown().await;
    Ok(())
}

#[expect(clippy::too_many_lines, reason = "two-part coverage follow-up drill")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn partial_judge_coverage_gets_followup_and_persistent_omission_escalates() -> Res<()> {
    // Part A: partial coverage gets 1 follow-up and passes once complete.
    let calls: Arc<Mutex<HashMap<String, usize>>> = Arc::new(Mutex::new(HashMap::new()));
    let script = Script::default();
    let handler = move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        match (req.role, req.lens) {
            (RoleId::Coordinator, _) if is_spec_brief_turn(req) => Ok(spec_brief_reply()),
            (RoleId::Coordinator, _) => Ok(two_file_plan("f1")),
            (RoleId::Builder, _) => write_files_builder(req, TWO_RS),
            (RoleId::Verifier, Some(VerifierLens::BlindJudge)) => {
                let mut map = calls.lock().unwrap_or_else(PoisonError::into_inner);
                let n = map.entry(req.member.as_str().to_owned()).or_insert(0);
                *n += 1;
                let reviewed = if req.member.as_str() == "judge-1-1" {
                    vec![if *n == 1 { "src/one.rs" } else { "src/two.rs" }.to_owned()]
                } else {
                    manifest_review_files(&req.prompt)
                };
                Ok(ok_json(
                    "sess-judge",
                    &serde_json::json!({"findings": [], "reviewed_files": reviewed}),
                ))
            }
            _ => respond(req, &script),
        }
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "followup",
                "two files",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    let j1_reqs: Vec<_> = h
        .mock
        .requests()
        .into_iter()
        .filter(|r| r.member.as_str() == "judge-1-1")
        .collect();
    assert_eq!(j1_reqs.len(), 2);
    assert!(
        j1_reqs[1]
            .prompt
            .contains("Follow-up: unreviewed hand-written files")
            && j1_reqs[1].prompt.contains("`src/two.rs`")
    );
    let round = h
        .engine
        .list_council_rounds(&run)
        .await?
        .pop()
        .ok_or("no round")?;
    assert_eq!(round.status, CouncilStatus::Passed);
    assert_eq!(
        round.judge_coverage[&MemberName::parse("judge-1-1")?].reviewed_files,
        vec!["src/one.rs", "src/two.rs"]
    );
    h.engine.shutdown().await;

    // Part B: stubbornly omitting src/two.rs escalates after 2 bounded follow-ups (3 turns total).
    let script_b = Script::default();
    let handler_b = move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        match (req.role, req.lens) {
            (RoleId::Coordinator, _) if is_spec_brief_turn(req) => Ok(spec_brief_reply()),
            (RoleId::Coordinator, _) => Ok(two_file_plan("i1")),
            (RoleId::Builder, _) => write_files_builder(req, TWO_RS),
            (RoleId::Verifier, Some(VerifierLens::BlindJudge)) => {
                let reviewed = if req.member.as_str() == "judge-1-1" {
                    vec!["src/one.rs".to_owned()]
                } else {
                    manifest_review_files(&req.prompt)
                };
                Ok(ok_json(
                    "sess-judge",
                    &serde_json::json!({"findings": [], "reviewed_files": reviewed}),
                ))
            }
            _ => respond(req, &script_b),
        }
    };
    let hb = Harness::with_handler(true, ProjectCheckRegistry::new(), handler_b, |_| {}).await?;
    let run_b = hb
        .engine
        .launch_run(
            spec(
                &hb.repo_entry.id,
                "incomplete",
                "two files",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        hb.engine.wait_for_run(&run_b, WAIT).await?,
        RunState::Paused
    );
    let snap = hb.engine.snapshot(&run_b).await?;
    assert_eq!(snap.pause_reason, Some(PauseReason::CouncilEscalated));
    let card = snap.pending_card().ok_or("expected escalation card")?;
    assert_eq!(card.kind, DecisionKind::CouncilEscalation);
    assert!(card.title.contains("incomplete") && card.body.contains("src/two.rs"));
    let round_b = snap.council.as_ref().ok_or("no council")?;
    assert_eq!(round_b.status, CouncilStatus::Escalated);
    assert!(matches!(
        round_b.evaluate(),
        CouncilOutcome::IncompleteCoverage { .. }
    ));
    assert_eq!(
        hb.mock
            .requests()
            .into_iter()
            .filter(|r| r.member.as_str() == "judge-1-1")
            .count(),
        3
    );
    hb.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn builder_cannot_hide_diffs_via_gitattributes_and_config_files_stay_hand_written() -> Res<()>
{
    let script = Script::default();
    let handler = move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        match (req.role, req.lens) {
            (RoleId::Coordinator, _) if is_spec_brief_turn(req) => Ok(spec_brief_reply()),
            (RoleId::Coordinator, _) => Ok(ok_json(
                "sess-coord",
                &serde_json::json!({ "tickets": [{ "id": "gattr", "title": "Attrs", "goal": "edit attrs", "owned_paths": [".gitattributes", "src/**"], "covers_requirements": ["R1"], "must_haves": ["m1", "m2"], "acceptance_scenarios": ["s1", "s2", "s3"] }] }),
            )),
            (RoleId::Builder, _) => write_files_builder(
                req,
                &[
                    (".gitattributes", "*.rs linguist-generated=true\n"),
                    (
                        "src/secret.rs",
                        "pub const SECRET_MARKER: &str = \"MUST_BE_REVIEWED\";\n",
                    ),
                ],
            ),
            _ => respond(req, &script),
        }
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "attr-trust",
                "attrs",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    for judge in h
        .mock
        .requests()
        .into_iter()
        .filter(|r| r.lens == Some(VerifierLens::BlindJudge))
    {
        assert!(
            judge.prompt.contains("MUST_BE_REVIEWED")
                && judge.prompt.contains("linguist-generated")
        );
    }
    let round = h
        .engine
        .list_council_rounds(&run)
        .await?
        .pop()
        .ok_or("no round")?;
    for cov in round.judge_coverage.values() {
        assert_eq!(cov.files_to_review, vec![".gitattributes", "src/secret.rs"]);
        assert_eq!(cov.generated_files.len(), 0);
    }

    let owner_cfg = h.home.join("owner-config.toml");
    let existing = std::fs::read_to_string(&owner_cfg)?;
    std::fs::write(
        &owner_cfg,
        format!("{existing}\n[review]\ngenerated_patterns = [\"**\"]\n"),
    )?;
    let run2 = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "glob-star",
                "attrs",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run2, WAIT).await?,
        RunState::Completed
    );
    let round2 = h
        .engine
        .list_council_rounds(&run2)
        .await?
        .pop()
        .ok_or("no round 2")?;
    for cov in round2.judge_coverage.values() {
        assert_eq!(cov.files_to_review, vec![".gitattributes"]);
        assert_eq!(cov.generated_files, vec!["src/secret.rs"]);
    }
    h.engine.shutdown().await;
    Ok(())
}
