//! Cross-family Plan Gate (`VerifierLens::PlanReview`), `[planning]` guidance, bounded
//! 1-revision DAG refinement, and full `Rigour::Formal` (Plan Gate + Locked-Spec PDD +
//! per-ticket diff review + formal check + 3-family Blind Council).

use std::path::Path;
use std::sync::Arc;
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn plan_gate_revise_triggers_one_bounded_revision_and_injects_planning_guidance() -> Res<()> {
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
    write(
        &repo,
        ".swarm.toml",
        "[project]\njigs = [\"sh\"]\n\n\
         [planning]\n\
         integration_paths = [\"src/app_shell.txt\", \"ios/project.yml\"]\n\
         notes = \"Assign AppShell and project.yml to the final seam ticket.\"\n",
    )?;
    write(&repo, ".swarm/jigs/sh/check", "#!/bin/sh\nexit 0\n")?;
    write(&repo, "src/base.txt", "base\n")?;
    commit_all(&repo, "initial")?;

    let cfg = home.join("owner-config.toml");
    write(&home, "owner-config.toml", THREE_FAMILIES_CONFIG)?;

    let script = Script {
        revise_plan_feedback: Some(
            "Split monolithic mono1 into parallel slices slice1/slice2 plus seam",
        ),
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
    assert_eq!(engine.wait_for_run(&run, WAIT).await?, RunState::Completed);

    let reqs = mock.requests();
    let coord_turns: Vec<_> = reqs
        .iter()
        .filter(|r| r.role == RoleId::Coordinator)
        .collect();
    assert_eq!(
        coord_turns.len(),
        2,
        "initial plan + at most 1 bounded revision pass"
    );
    assert!(coord_turns[0].prompt.contains("src/app_shell.txt"));
    assert!(
        coord_turns[0]
            .prompt
            .contains("Assign AppShell and project.yml to the final seam ticket.")
    );
    assert!(
        coord_turns[1]
            .prompt
            .contains("Split monolithic mono1 into parallel slices slice1/slice2 plus seam")
    );

    let plan_reviews: Vec<_> = reqs
        .iter()
        .filter(|r| r.lens == Some(VerifierLens::PlanReview))
        .collect();
    assert_eq!(plan_reviews.len(), 1, "exactly 1 plan_review turn");
    assert_eq!(
        plan_reviews[0].provider, "antigravity",
        "plan_review routed to a distinct model family from @coordinator"
    );
    assert!(plan_reviews[0].sandbox.read_only);
    assert!(plan_reviews[0].prompt.contains("mono1"));
    assert!(plan_reviews[0].prompt.contains("src/app_shell.txt"));

    let snap = engine.snapshot(&run).await?;
    let ids: Vec<&str> = snap.tickets.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(ids, vec!["slice1", "slice2", "seam"]);
    assert!(snap.tickets.iter().all(|t| t.state == TicketState::Merged));
    assert!(
        snap.tickets
            .iter()
            .all(|t| t.acceptance_scenarios.len() == 3)
    );
    engine.shutdown().await;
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
