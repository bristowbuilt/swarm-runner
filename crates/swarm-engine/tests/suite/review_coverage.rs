//! Real-path drills for Part 1: unclipped review input, generated-file filtering, coverage
//! enforcement & follow-ups, incomplete-council escalation, verifier sign-off, and blinding.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use swarm_core::controls::Actor;

use swarm_checks::ProjectCheckRegistry;
use swarm_core::council::{CouncilOutcome, CouncilStatus};
use swarm_core::gates::DecisionKind;
use swarm_core::ports::{TurnOutcome, TurnRequest};
use swarm_core::scheduler::{PauseReason, RunState};
use swarm_core::types::{Rigour, RoleId, UsageMetrics, VerifierLens};
use swarm_drivers::DriverError;

use crate::common::{
    Harness, Res, Script, WAIT, commit_all, manifest_review_files, respond, spec, write,
};

fn ok_json(session: &str, val: &serde_json::Value) -> TurnOutcome {
    swarm_drivers::MockDriverExecutor::completed(session, &val.to_string(), UsageMetrics::default())
}

fn io(e: impl std::fmt::Display) -> DriverError {
    DriverError::Protocol(format!("test fs: {e}"))
}

/// Returns the files listed inside the current batch's ` ```diff ` block.
fn batch_diff_files(prompt: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in prompt.lines() {
        if let Some(rest) = line.strip_prefix("diff --git a/")
            && let Some((path, _)) = rest.split_once(" b/")
            && !out.iter().any(|p| p == path)
        {
            out.push(path.to_owned());
        }
    }
    out
}

/// Drill 1: >200 KB change with large generated files (`.sqlx/`, `Cargo.lock`, `.gitattributes`
/// `linguist-generated`, and owner `~/.swarm-runner/config.toml` `[review].generated_patterns`) sorting before real
/// code. Generated files are listed not pasted, hand-written files come first and are delivered
/// completely, blinding holds, and coverage is recorded on step records and the council round.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn large_change_with_generated_files_first_delivers_all_code_and_records_coverage() -> Res<()>
{
    let script = Script::default();
    let handler = move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        let ws = Path::new(&req.workspace_path);
        match (req.role, req.lens) {
            (RoleId::Coordinator, _) => Ok(swarm_drivers::MockDriverExecutor::completed(
                "sess-coord",
                &serde_json::json!({
                    "tickets": [{
                        "id": "g1",
                        "title": "Add code and generated artifacts",
                        "goal": "write generated and hand-written files",
                        "owned_paths": [".sqlx/**", "Cargo.lock", "gen/**", "custom_gen/**", "src/**"],
                        "acceptance_scenarios": ["hand-written files work"],
                    }]
                })
                .to_string(),
                UsageMetrics::default(),
            )),
            (RoleId::Builder, _) => {
                // 230 KB generated .sqlx JSON sorts before src/ and exceeds the old 200 KB clip.
                let big_sqlx = format!("{{\"query\":\"{}\"}}\n", "Q".repeat(230 * 1024));
                write(ws, ".sqlx/query-0001.json", &big_sqlx).map_err(io)?;
                write(ws, "Cargo.lock", "# lock\n".repeat(400).as_str()).map_err(io)?;
                write(ws, "gen/attr.txt", "ATTR_GEN_BODY\n".repeat(200).as_str()).map_err(io)?;
                write(ws, "custom_gen/out.dat", "CUSTOM_GEN_BODY\n".repeat(200).as_str())
                    .map_err(io)?;
                write(ws, "src/alpha.rs", "pub const ALPHA: &str = \"ALPHA_SENTINEL_123\";\n")
                    .map_err(io)?;
                write(ws, "src/zeta.rs", "pub const ZETA: &str = \"ZETA_SENTINEL_456\";\n")
                    .map_err(io)?;
                Ok(swarm_drivers::MockDriverExecutor::completed(
                    "sess-build",
                    r#"{"summary":"wrote generated and source files"}"#,
                    UsageMetrics::default(),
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
        assert!(
            p.contains("ALPHA_SENTINEL_123"),
            "missing src/alpha.rs diff"
        );
        assert!(p.contains("ZETA_SENTINEL_456"), "missing src/zeta.rs diff");
        // Generated files are listed in the manifest as generated, NEVER pasted into the diff.
        for gen_path in [
            ".sqlx/query-0001.json",
            "Cargo.lock",
            "gen/attr.txt",
            "custom_gen/out.dat",
        ] {
            assert!(p.contains(gen_path), "manifest missing {gen_path}");
        }
        assert!(p.contains("generated, not reviewed line by line"));
        assert!(
            !p.contains(&"Q".repeat(200)),
            ".sqlx body must not be pasted"
        );
        assert!(
            !p.contains("ATTR_GEN_BODY"),
            "linguist-generated body must not be pasted"
        );
        assert!(
            !p.contains("CUSTOM_GEN_BODY"),
            "config-generated body must not be pasted"
        );
        // Hand-written section appears before generated section.
        let hw_pos = p
            .find("### Hand-written files to review")
            .ok_or("no hw header")?;
        let gen_pos = p
            .find("### Generated / vendored files")
            .ok_or("no gen header")?;
        assert!(hw_pos < gen_pos, "hand-written files must come first");
        // Blinding check: no member names or model/provider names anywhere in the judge brief.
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

    let rounds = h.engine.list_council_rounds(&run).await?;
    let round = rounds.last().ok_or("no council round")?;
    assert_eq!(round.status, CouncilStatus::Passed);
    assert_eq!(round.judge_coverage.len(), 2);
    for cov in round.judge_coverage.values() {
        assert_eq!(cov.files_to_review, vec!["src/alpha.rs", "src/zeta.rs"]);
        assert_eq!(cov.reviewed_files, vec!["src/alpha.rs", "src/zeta.rs"]);
        assert!(cov.is_complete());
        assert_eq!(cov.generated_files.len(), 4);
    }

    let turns = h.engine.list_turn_usage(&run, false).await?;
    let judge_turns: Vec<_> = turns
        .iter()
        .filter(|t| t.member.as_str().starts_with("judge-"))
        .collect();
    assert_eq!(judge_turns.len(), 2);
    for t in judge_turns {
        let cov = t
            .review_coverage
            .as_ref()
            .ok_or("missing turn review_coverage")?;
        assert_eq!(cov.reviewed_files, vec!["src/alpha.rs", "src/zeta.rs"]);
        assert_eq!(cov.files_to_review.len(), 2);
    }
    h.engine.shutdown().await;
    Ok(())
}

/// Drill 2: >200 KB of pure hand-written code across two large files is delivered completely
/// across batches to BOTH the ticket diff verifier (`DiffReview`) and the blind council judges
/// without clipping a single byte.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn large_hand_written_diff_over_200kb_is_not_clipped_for_diff_review_or_judge() -> Res<()> {
    let script = Script::default();
    let handler = move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        let ws = Path::new(&req.workspace_path);
        match (req.role, req.lens) {
            (RoleId::Coordinator, _) => Ok(swarm_drivers::MockDriverExecutor::completed(
                "sess-coord",
                &serde_json::json!({
                    "tickets": [{
                        "id": "big",
                        "title": "Large hand-written change",
                        "goal": "write two >110 KB source files",
                        "owned_paths": ["src/**", "tests/big.sh"],
                        "acceptance_scenarios": ["big-1", "big-2", "big-3"],
                    }]
                })
                .to_string(),
                UsageMetrics::default(),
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
                write(ws, "src/big.txt", "done-big\n").map_err(io)?;
                write(ws, "src/part1.rs", &f1).map_err(io)?;
                write(ws, "src/part2.rs", &f2).map_err(io)?;
                Ok(swarm_drivers::MockDriverExecutor::completed(
                    "sess-build",
                    r#"{"summary":"wrote 230KB of source"}"#,
                    UsageMetrics::default(),
                ))
            }
            (RoleId::Verifier, Some(VerifierLens::DiffReview)) => Ok(ok_json(
                "sess-rev",
                &serde_json::json!({
                    "approved": true,
                    "summary": "batch ok",
                    "reviewed_files": batch_diff_files(&req.prompt),
                }),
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
        diff_prompts.contains("END_OF_PART_1_MARKER"),
        "diff review clipped part 1"
    );
    assert!(
        diff_prompts.contains("END_OF_PART_2_MARKER"),
        "diff review clipped part 2"
    );
    assert!(
        !diff_prompts.contains("[truncated]"),
        "diff review must never clip diffs"
    );

    let judge1_prompts: Vec<String> = h
        .mock
        .requests()
        .into_iter()
        .filter(|r| r.member.as_str() == "judge-1-1")
        .map(|r| r.prompt)
        .collect();
    assert!(
        judge1_prompts.len() >= 2,
        "expected batched delivery for >200KB hand-written diff"
    );
    let combined = judge1_prompts.join("\n");
    assert!(combined.contains("END_OF_PART_1_MARKER"));
    assert!(combined.contains("END_OF_PART_2_MARKER"));
    assert!(!combined.contains("[truncated]"));

    h.engine.shutdown().await;
    Ok(())
}

/// Drill 3: a judge that reviews only 1 of 2 hand-written files gets a follow-up turn for the
/// remaining file; once it covers that file, the council records full coverage and passes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn partial_judge_coverage_gets_followup_and_passes_once_complete() -> Res<()> {
    let calls: Arc<Mutex<HashMap<String, usize>>> = Arc::new(Mutex::new(HashMap::new()));
    let calls_ref = Arc::clone(&calls);
    let script = Script::default();
    let handler = move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        let ws = Path::new(&req.workspace_path);
        match (req.role, req.lens) {
            (RoleId::Coordinator, _) => Ok(swarm_drivers::MockDriverExecutor::completed(
                "sess-coord",
                &serde_json::json!({
                    "tickets": [{"id": "f1", "title": "Two files", "goal": "write two", "owned_paths": ["src/**"]}]
                })
                .to_string(),
                UsageMetrics::default(),
            )),
            (RoleId::Builder, _) => {
                write(ws, "src/one.rs", "pub fn one() -> u8 { 1 }\n").map_err(io)?;
                write(ws, "src/two.rs", "pub fn two() -> u8 { 2 }\n").map_err(io)?;
                Ok(swarm_drivers::MockDriverExecutor::completed(
                    "sess-build",
                    r#"{"summary":"wrote two files"}"#,
                    UsageMetrics::default(),
                ))
            }
            (RoleId::Verifier, Some(VerifierLens::BlindJudge)) => {
                let mut map = calls_ref.lock().unwrap_or_else(PoisonError::into_inner);
                let n = map.entry(req.member.as_str().to_owned()).or_insert(0);
                *n += 1;
                let reviewed = if req.member.as_str() == "judge-1-1" {
                    if *n == 1 {
                        vec!["src/one.rs".to_owned()]
                    } else {
                        vec!["src/two.rs".to_owned()]
                    }
                } else {
                    manifest_review_files(&req.prompt)
                };
                Ok(swarm_drivers::MockDriverExecutor::completed(
                    "sess-judge",
                    &serde_json::json!({"findings": [], "reviewed_files": reviewed}).to_string(),
                    UsageMetrics::default(),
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
    assert_eq!(
        j1_reqs.len(),
        2,
        "judge-1-1 should get exactly one follow-up turn"
    );
    assert!(
        j1_reqs[1]
            .prompt
            .contains("Follow-up: unreviewed hand-written files")
    );
    assert!(j1_reqs[1].prompt.contains("`src/two.rs`"));

    let rounds = h.engine.list_council_rounds(&run).await?;
    let round = rounds.last().ok_or("no council round")?;
    assert_eq!(round.status, CouncilStatus::Passed);
    let cov = round
        .judge_coverage
        .get(&swarm_core::ids::MemberName::parse("judge-1-1")?)
        .ok_or("missing judge-1-1 coverage")?;
    assert_eq!(cov.reviewed_files, vec!["src/one.rs", "src/two.rs"]);
    assert!(cov.is_complete());
    h.engine.shutdown().await;
    Ok(())
}

/// Drill 4: a judge that still omits a hand-written file after bounded follow-ups produces an
/// incomplete council that escalates to the owner via `CouncilEscalation` and NEVER passes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn persistent_incomplete_coverage_escalates_council_and_never_passes() -> Res<()> {
    let script = Script::default();
    let handler = move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        let ws = Path::new(&req.workspace_path);
        match (req.role, req.lens) {
            (RoleId::Coordinator, _) => Ok(swarm_drivers::MockDriverExecutor::completed(
                "sess-coord",
                &serde_json::json!({
                    "tickets": [{"id": "i1", "title": "Two files", "goal": "write two", "owned_paths": ["src/**"]}]
                })
                .to_string(),
                UsageMetrics::default(),
            )),
            (RoleId::Builder, _) => {
                write(ws, "src/one.rs", "pub fn one() -> u8 { 1 }\n").map_err(io)?;
                write(ws, "src/two.rs", "pub fn two() -> u8 { 2 }\n").map_err(io)?;
                Ok(swarm_drivers::MockDriverExecutor::completed(
                    "sess-build",
                    r#"{"summary":"wrote two files"}"#,
                    UsageMetrics::default(),
                ))
            }
            (RoleId::Verifier, Some(VerifierLens::BlindJudge)) => {
                let reviewed = if req.member.as_str() == "judge-1-1" {
                    // Stubbornly only reviews src/one.rs even on follow-ups.
                    vec!["src/one.rs".to_owned()]
                } else {
                    manifest_review_files(&req.prompt)
                };
                Ok(swarm_drivers::MockDriverExecutor::completed(
                    "sess-judge",
                    &serde_json::json!({"findings": [], "reviewed_files": reviewed}).to_string(),
                    UsageMetrics::default(),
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
                "incomplete",
                "two files",
                Rigour::Standard,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    assert_eq!(h.engine.wait_for_run(&run, WAIT).await?, RunState::Paused);

    let snap = h.engine.snapshot(&run).await?;
    assert_eq!(snap.pause_reason, Some(PauseReason::CouncilEscalated));
    let card = snap.pending_card().ok_or("expected escalation card")?;
    assert_eq!(card.kind, DecisionKind::CouncilEscalation);
    assert!(card.title.contains("incomplete"), "{}", card.title);
    assert!(card.body.contains("src/two.rs"), "{}", card.body);

    let round = snap.council.as_ref().ok_or("no council round")?;
    assert_eq!(round.status, CouncilStatus::Escalated);
    assert!(matches!(
        round.evaluate(),
        CouncilOutcome::IncompleteCoverage { .. }
    ));

    // 1 initial turn + 2 bounded follow-ups = 3 turns for judge-1-1.
    let j1_count = h
        .mock
        .requests()
        .into_iter()
        .filter(|r| r.member.as_str() == "judge-1-1")
        .count();
    assert_eq!(j1_count, 3, "follow-ups must be bounded at 2");
    h.engine.shutdown().await;
    Ok(())
}
