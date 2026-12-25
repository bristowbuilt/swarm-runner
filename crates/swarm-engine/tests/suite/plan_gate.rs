//! Cross-family Plan Gate (`VerifierLens::PlanReview`), `[planning]` guidance, bounded
//! 1-revision DAG refinement, and full `Rigour::Formal` (Plan Gate + Locked-Spec PDD +
//! per-ticket diff review + formal check + 3-family Blind Council).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use swarm_core::controls::Actor;

use swarm_checks::{FormalCheck, ProjectCheckRegistry};
use swarm_core::council::CouncilStatus;
use swarm_core::gates::ProofKind;
use swarm_core::ports::DriverKind;
use swarm_core::scheduler::RunState;
use swarm_core::spec::SpecState;
use swarm_core::ticket::TicketState;
use swarm_core::types::{ModelFamily, Rigour, RoleId, VerifierLens};
use swarm_drivers::MockDriverExecutor;
use swarm_engine::EngineManager;

use crate::common::{Res, Script, WAIT, commit_all, engine_options, git, respond, spec, write};

const FIRST_REVISE_FEEDBACK: &str =
    "Split monolithic mono1 into parallel slices slice1/slice2 plus seam";
const SECOND_REVISE_FEEDBACK: &str = "Still missing UI section breakdown for seam";

const THREE_FAMILIES_CONFIG: &str = "\
[sandbox]
mode = \"off\"

[models.default]
driver = \"claude_cli\"
provider = \"anthropic\"
model = \"claude-sonnet\"

[models.roles.verifier]
driver = \"acp\"
provider = \"antigravity\"
model = \"gemini-pro\"

[models.roles.spec_author]
driver = \"pi_rpc\"
provider = \"deepseek\"
model = \"deepseek-v3\"
";

fn setup_planning_repo(repo: &Path, home: &Path) -> Res<PathBuf> {
    std::fs::create_dir_all(repo)?;
    git(repo, &["init", "-q", "-b", "main"])?;
    for (k, v) in [
        ("user.name", "Owner"),
        ("user.email", "owner@example.com"),
        ("commit.gpgsign", "false"),
    ] {
        git(repo, &["config", k, v])?;
    }
    write(
        repo,
        ".swarm.toml",
        "[project]\njigs = [\"sh\"]\n\n\
         [checks]\nfast = [[\"sh\", \"scripts/verify.sh\"]]\n\
         [planning]\nfrozen_paths = [\"legacy/**\"]\n\
         integration_paths = [\"src/app_shell.txt\", \"ios/project.yml\"]\n\
         notes = \"Assign AppShell and project.yml to the final seam ticket.\"\n",
    )?;
    write(repo, ".swarm/jigs/sh/check", "#!/bin/sh\nexit 0\n")?;
    write(
        repo,
        "scripts/verify.sh",
        "#!/bin/sh\ntest -f src/base.txt\n",
    )?;
    write(repo, "src/base.txt", "base\n")?;
    commit_all(repo, "initial")?;

    let cfg = home.join("owner-config.toml");
    write(home, "owner-config.toml", THREE_FAMILIES_CONFIG)?;
    Ok(cfg)
}

async fn run_plan_review_case(
    second_revise: Option<(&'static str, Option<bool>)>,
) -> Res<(
    Vec<swarm_core::ports::TurnRequest>,
    swarm_core::scheduler::RunSnapshot,
    Vec<swarm_store::BoardMessage>,
)> {
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("hub");
    let cfg = setup_planning_repo(&repo, &home)?;

    let review_calls = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&review_calls);
    let mock = Arc::new(MockDriverExecutor::with_handler(move |req| {
        let script = if req.lens == Some(VerifierLens::PlanReview) {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            let (feedback, blocking) = if n == 0 {
                (Some(FIRST_REVISE_FEEDBACK), None)
            } else if let Some((fb, blk)) = second_revise {
                (Some(fb), blk)
            } else {
                (None, None)
            };
            Script {
                revise_plan_feedback: feedback,
                revise_plan_blocking: blocking,
                ..Script::default()
            }
        } else {
            Script::default()
        };
        respond(req, &script)
    }));
    let mut opts = engine_options(&home, &cfg);
    opts.available_drivers = Some(vec![
        DriverKind::ClaudeCli,
        DriverKind::Acp,
        DriverKind::PiRpc,
    ]);
    let engine =
        EngineManager::open(opts, Arc::clone(&mock) as _, ProjectCheckRegistry::new()).await?;
    let repo_entry = engine.register_repo(&repo, None).await?;
    let goal = "tickets: mono1\nrevised: slice1 slice2 seam";
    let run = engine
        .launch_run(
            spec(&repo_entry.id, "diamond", goal, Rigour::Standard, None),
            Actor::Owner,
        )
        .await?;
    let expect_pause = matches!(second_revise, Some((_, None | Some(true))));
    let expected_state = if expect_pause {
        RunState::Paused
    } else {
        RunState::Completed
    };
    assert_eq!(engine.wait_for_run(&run, WAIT).await?, expected_state);

    let reqs = mock.requests();
    let snap = engine.snapshot(&run).await?;
    let owner_msgs = engine.list_messages(&run, Some("owner"), None).await?;
    engine.shutdown().await;
    Ok((reqs, snap, owner_msgs))
}

fn reply_json(prompt: &str) -> serde_json::Value {
    let value = prompt
        .trim_end()
        .lines()
        .next_back()
        .and_then(|line| serde_json::from_str(line).ok());
    assert!(value.is_some(), "missing JSON reply contract");
    value.unwrap_or_default()
}

fn assert_bounded_two_turn_review(
    reqs: &[swarm_core::ports::TurnRequest],
    snap: &swarm_core::scheduler::RunSnapshot,
    expect_merged: bool,
) {
    let coord_turns: Vec<_> = reqs
        .iter()
        .filter(|r| r.role == RoleId::Coordinator)
        .collect();
    assert_eq!(
        coord_turns.len(),
        3,
        "Stage 1 spec brief + initial plan + at most 1 bounded revision pass"
    );
    for turn in reqs
        .iter()
        .filter(|r| r.role == RoleId::Coordinator || r.lens == Some(VerifierLens::PlanReview))
    {
        for value in [
            "`src/app_shell.txt`",
            "`legacy/**`",
            "`scripts/verify.sh`",
            "Assign AppShell and project.yml to the final seam ticket.",
        ] {
            assert!(
                turn.prompt.contains(value),
                "missing {value} for {:?}",
                turn.role
            );
        }
    }
    let grounding = &coord_turns[0].prompt;
    assert_eq!(grounding.matches("MCP tool `submit_spec_brief`").count(), 1);
    assert!(grounding.contains("16 KiB"));
    let example = reply_json(grounding);
    assert_eq!(example.as_object().map(serde_json::Map::len), Some(4));
    for field in [
        "requirements",
        "invariants",
        "existing_patterns",
        "non_goals",
    ] {
        assert!(example[field].is_array());
    }
    assert!(!grounding.contains("Read the repository (read-only) and ground"));
    assert!(!coord_turns[1].prompt.contains("Stage 2 requirements:"));
    assert!(coord_turns[1].prompt.contains("Locked Run Spec Brief"));
    assert!(coord_turns[2].prompt.contains(FIRST_REVISE_FEEDBACK));

    let plan_reviews: Vec<_> = reqs
        .iter()
        .filter(|r| r.lens == Some(VerifierLens::PlanReview))
        .collect();
    assert_eq!(
        plan_reviews.len(),
        2,
        "initial plan_review + 1 bounded post-revision re-check"
    );
    for review in &plan_reviews {
        assert_eq!(
            review.provider, "antigravity",
            "plan_review routed to a distinct model family from @coordinator"
        );
        assert!(review.sandbox.read_only);
        assert!(!review.prompt.contains("against all 6 criteria"));
        assert!(review.prompt.contains("MCP tool `submit_plan_review`"));
        let schema = reply_json(&review.prompt);
        assert_eq!(
            schema["properties"]["verdict"]["enum"],
            serde_json::json!(["approve", "revise"])
        );
        assert!(!review.prompt.contains(r#""verdict": "approve""#));
        assert!(review.prompt.contains("UI section"));
        assert!(review.prompt.contains("Trace the highest-risk boundary"));
        assert!(review.prompt.contains("acceptance_scenarios"));
        assert!(review.prompt.contains("Locked Run Spec Brief"));
    }
    assert!(plan_reviews[0].prompt.contains("mono1"));
    assert!(plan_reviews[0].prompt.contains("src/app_shell.txt"));
    assert!(plan_reviews[1].prompt.contains("Follow-up Verification"));
    assert!(plan_reviews[1].prompt.contains(FIRST_REVISE_FEEDBACK));
    assert!(plan_reviews[1].prompt.contains("slice1"));
    assert!(plan_reviews[1].prompt.contains("slice2"));
    assert!(plan_reviews[1].prompt.contains("seam"));

    if expect_merged {
        let ids: Vec<&str> = snap.tickets.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, vec!["slice1", "slice2", "seam"]);
        assert!(snap.tickets.iter().all(|t| t.state == TicketState::Merged));
        assert!(
            snap.tickets
                .iter()
                .all(|t| t.acceptance_scenarios.len() == 3)
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn plan_gate_revise_then_approve_runs_two_review_turns() -> Res<()> {
    let (reqs, snap, owner_msgs) = run_plan_review_case(None).await?;
    assert_bounded_two_turn_review(&reqs, &snap, true);
    assert!(
        owner_msgs
            .iter()
            .all(|m| !m.body.contains("Remaining feedback:")),
        "no unresolved plan_review warning posted when re-check approves"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn plan_gate_revise_then_non_blocking_revise_posts_board_feedback_and_proceeds() -> Res<()> {
    let (reqs, snap, owner_msgs) =
        run_plan_review_case(Some((SECOND_REVISE_FEEDBACK, Some(false)))).await?;
    assert_bounded_two_turn_review(&reqs, &snap, true);
    assert!(
        owner_msgs.iter().any(|m| {
            m.sender == "hub"
                && m.body.contains(SECOND_REVISE_FEEDBACK)
                && m.body.contains("revised DAG")
        }),
        "remaining non-blocking plan_review feedback posted to owner board after second Revise"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn plan_gate_revise_then_blocking_revise_pauses_with_plan_review_card() -> Res<()> {
    let (reqs, snap, _owner_msgs) =
        run_plan_review_case(Some((SECOND_REVISE_FEEDBACK, None))).await?;
    assert_bounded_two_turn_review(&reqs, &snap, false);
    assert_eq!(snap.state, RunState::Paused);
    assert_eq!(
        snap.pause_reason,
        Some(swarm_core::scheduler::PauseReason::PlanReviewPending)
    );
    let card = snap
        .pending_card()
        .ok_or("expected pending plan_review card")?;
    assert_eq!(card.kind, swarm_core::gates::DecisionKind::PlanReview);
    assert_eq!(
        card.options,
        vec!["Approve & Proceed", "Revise Plan", "Cancel Run"]
    );
    assert!(card.body.contains(SECOND_REVISE_FEEDBACK));
    Ok(())
}

fn assert_three_family_formal(
    snap: &swarm_core::scheduler::RunSnapshot,
    reqs: &[swarm_core::ports::TurnRequest],
) -> Res<()> {
    assert_eq!(snap.specs.len(), 2);
    assert!(snap.specs.iter().all(|s| s.state == SpecState::Locked));
    assert!(
        snap.specs
            .iter()
            .all(|s| s.red_test.as_ref().is_some_and(|r| r.failed_tests > 0))
    );
    assert_eq!(snap.unreviewed_commits, 0);
    assert!(
        snap.proofs
            .iter()
            .any(|p| p.kind == ProofKind::SpecTests && p.passed)
    );
    assert!(
        snap.proofs
            .iter()
            .any(|p| { p.kind == ProofKind::ProjectCheck("formal".to_owned()) && p.passed })
    );
    let round = snap.council.as_ref().ok_or("no council")?;
    assert_eq!(round.id, "council-2");
    assert_eq!(round.status, CouncilStatus::Passed);
    assert_eq!(
        round.expected_judges.len(),
        3,
        "3-judge cross-family council"
    );
    let families: Vec<&ModelFamily> = round.expected_judges.iter().map(|(_, f)| f).collect();
    assert!(families.contains(&&ModelFamily::Claude));
    assert!(families.contains(&&ModelFamily::Gemini));
    assert!(families.contains(&&ModelFamily::DeepSeek));

    assert_eq!(
        reqs.iter()
            .filter(|r| r.lens == Some(VerifierLens::PlanReview))
            .count(),
        1
    );
    let judges: Vec<_> = reqs
        .iter()
        .filter(|r| r.lens == Some(VerifierLens::BlindJudge))
        .collect();
    assert_eq!(judges.len(), 6, "3 judges per round across 2 rounds");
    for j in &judges {
        assert!(j.prompt.contains("`full_check` passed:"));
        assert!(j.prompt.contains("`spec_tests` passed:"));
        assert!(j.prompt.contains("`project_check:formal` passed:"));
        assert!(j.prompt.contains("scenario-f1-happy"));
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn formal_runs_plan_gate_locked_spec_pdd_formal_check_and_three_family_council() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("hub");
    std::fs::create_dir_all(&repo)?;
    git(&repo, &["init", "-q", "-b", "main"])?;
    for (k, v) in [
        ("user.name", "Owner"),
        ("user.email", "owner@example.com"),
        ("commit.gpgsign", "false"),
    ] {
        git(&repo, &["config", k, v])?;
    }
    write(&repo, ".swarm.toml", "[project]\njigs = [\"sh\"]\n")?;
    write(&repo, ".swarm/jigs/sh/check", "#!/bin/sh\nexit 0\n")?;
    write(&repo, ".swarm/formal/check", "#!/bin/sh\nexit 0\n")?;
    write(&repo, "src/base.txt", "base\n")?;
    commit_all(&repo, "initial")?;

    let cfg = home.join("owner-config.toml");
    write(&home, "owner-config.toml", THREE_FAMILIES_CONFIG)?;

    let script = Script {
        p1_in_first_council: true,
        ..Script::default()
    };
    let mock = Arc::new(MockDriverExecutor::with_handler(move |req| {
        respond(req, &script)
    }));
    let mut opts = engine_options(&home, &cfg);
    opts.available_drivers = Some(vec![
        DriverKind::ClaudeCli,
        DriverKind::Acp,
        DriverKind::PiRpc,
    ]);
    let mut checks = ProjectCheckRegistry::new();
    checks.register(Arc::new(FormalCheck::default()))?;
    let engine = EngineManager::open(opts, Arc::clone(&mock) as _, checks).await?;
    let repo_entry = engine.register_repo(&repo, None).await?;
    let run = engine
        .launch_run(
            spec(
                &repo_entry.id,
                "formal-3fam",
                "tickets: f1 f2",
                Rigour::Formal,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    assert_eq!(engine.wait_for_run(&run, WAIT).await?, RunState::Completed);

    let snap = engine.snapshot(&run).await?;
    assert_three_family_formal(&snap, &mock.requests())?;

    let run_root = engine.get_run(&run).await?.run_root_path;
    for f in [
        "src/f1.txt",
        "src/f2.txt",
        "src/fix.txt",
        "tests/f1.sh",
        "tests/f2.sh",
    ] {
        assert!(Path::new(&run_root).join(f).exists(), "{f} landed");
    }
    engine.shutdown().await;
    Ok(())
}
