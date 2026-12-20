//! End-to-end integration tests for consumer-aware `DiffReview` context composition,
//! upstream `handoff_summary` + `wiring` propagation across `run.db` reopen, UTF-8 truncation,
//! and the `c2-cross-layer-contract-mismatch` fixture verifier.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use serde_json::json;
use swarm_checks::ProjectCheckRegistry;
use swarm_core::controls::Actor;
use swarm_core::ids::TicketId;
use swarm_core::ports::{TurnOutcome, TurnRequest};
use swarm_core::scheduler::RunState;
use swarm_core::ticket::MAX_DEP_SUMMARY_CHARS;
use swarm_core::types::{Rigour, RoleId, UsageMetrics, VerifierLens};
use swarm_drivers::{DriverError, MockDriverExecutor};

use crate::common::{Harness, Res, Script, WAIT, open_engine, respond, spec, write};
use crate::support::{io_err, is_spec_brief_turn, ok_json};

const HANDOFF_SUMMARY: &str = "Added POST /x with X-Command-Id + idempotency_receipts";
const FOUNDATION_WIRING: &str = "POST /x -> X-Command-Id + idempotency_receipts";

fn diamond_brief() -> serde_json::Value {
    json!({
        "requirements": [{"id": "R1", "summary": "Ship idempotent POST /x", "source": "goal"}],
        "invariants": [{
            "id": "INV-CMD-ID",
            "rule": "POST /x must return X-Command-Id header",
            "source": "docs/CONTRACT.md"
        }],
        "existing_patterns": [{"existing_path": "src/base.txt", "pattern": "Existing base"}],
        "non_goals": ["Do not alter src/health.rs metrics TODO"]
    })
}

fn diamond_plan() -> serde_json::Value {
    json!({
        "tickets": [
            {
                "id": "foundation",
                "title": "Foundation API",
                "goal": "Implement POST /x handler",
                "owned_paths": ["src/foundation.rs"],
                "depends_on": [],
                "covers_requirements": ["R1"],
                "must_haves": ["emit X-Command-Id", "persist idempotency_receipts"],
                "wiring": [FOUNDATION_WIRING],
                "acceptance_scenarios": ["happy", "duplicate", "invalid"]
            },
            {
                "id": "slice-a",
                "title": "Client Slice A",
                "goal": "SLICE_A_SECRET_GOAL",
                "owned_paths": ["src/slice_a.rs"],
                "depends_on": ["foundation"],
                "covers_requirements": ["R1"],
                "must_haves": ["slice-a parses X-Command-Id", "slice-a retries safely"],
                "wiring": ["slice_a::submit -> POST /x"],
                "acceptance_scenarios": ["happy", "retry", "offline"]
            },
            {
                "id": "slice-b",
                "title": "Client Slice B",
                "goal": "SLICE_B_SECRET_GOAL",
                "owned_paths": ["src/slice_b.rs"],
                "depends_on": ["foundation"],
                "covers_requirements": ["R1"],
                "must_haves": ["slice-b reads receipt id", "slice-b surfaces error"],
                "wiring": ["slice_b::sync -> idempotency_receipts"],
                "acceptance_scenarios": ["happy", "error", "lifecycle"]
            },
            {
                "id": "integration",
                "title": "Integration Seam",
                "goal": "INTEGRATION_ONLY_GOAL",
                "owned_paths": ["src/integration.rs"],
                "depends_on": ["slice-a", "slice-b"],
                "covers_requirements": ["R1"],
                "must_haves": ["INTEGRATION_ONLY_MUST", "wire slices into app"],
                "wiring": ["app::router -> slice_a + slice_b"],
                "acceptance_scenarios": ["e2e-happy", "e2e-err", "e2e-cold"]
            }
        ]
    })
}

fn write_ticket_file(req: &TurnRequest, summary: &str) -> Result<TurnOutcome, DriverError> {
    let ws = Path::new(&req.workspace_path);
    let id = req.member.as_str().trim_start_matches("build-");
    let stem = id.replace('-', "_");
    let scenarios = crate::support::prompt_scenarios(&req.prompt);
    let (test_code, refs) = if ws.join(format!("tests/{id}.sh")).exists() {
        let r = scenarios
            .iter()
            .enumerate()
            .map(|(i, s)| json!({"scenario": s, "test": format!("test_{stem}_{i}")}))
            .collect();
        (String::new(), serde_json::Value::Array(r))
    } else if scenarios.is_empty() {
        (String::new(), json!([]))
    } else {
        crate::support::rust_scenario_tests(&scenarios)
    };
    write(
        ws,
        &format!("src/{stem}.rs"),
        &format!("pub fn {stem}() {{}}\n{test_code}"),
    )
    .map_err(io_err)?;
    Ok(MockDriverExecutor::completed(
        &format!("sess-{}", req.member),
        &json!({ "summary": summary, "scenario_tests": refs }).to_string(),
        UsageMetrics::default(),
    ))
}

fn assert_foundation_review_prompt(p: &str) {
    for expected in [
        "# Ticket `foundation`: Foundation API",
        "## Run-Level Invariants & Prohibitions",
        "INV-CMD-ID",
        "docs/CONTRACT.md",
        "POST /x must return X-Command-Id header",
        "## Downstream Consumers & Contract Expectations",
        "### `slice-a` — Client Slice A",
        "`src/slice_a.rs`",
        "slice-a parses X-Command-Id",
        "slice_a::submit -> POST /x",
        "### `slice-b` — Client Slice B",
        "`src/slice_b.rs`",
        "slice-b reads receipt id",
        "slice_b::sync -> idempotency_receipts",
        "## Non-Goals (Out of Scope — Do Not Demand)",
        "Do not alter src/health.rs metrics TODO",
    ] {
        assert!(
            p.contains(expected),
            "foundation DiffReview missing: {expected}"
        );
    }
    for forbidden in [
        "## Run-Level Wiring Contracts",
        "INTEGRATION_ONLY_GOAL",
        "INTEGRATION_ONLY_MUST",
        "src/integration.rs",
        "app::router -> slice_a + slice_b",
        "SLICE_A_SECRET_GOAL",
        "SLICE_B_SECRET_GOAL",
    ] {
        assert!(
            !p.contains(forbidden),
            "foundation DiffReview leaked: {forbidden}"
        );
    }
}

async fn ticket_after_reopen(
    h: Harness,
    run: &swarm_core::ids::RunId,
    id: &str,
) -> Res<swarm_core::ticket::Ticket> {
    let cfg = h.home.join("owner-config.toml");
    h.engine.shutdown().await;
    let reopened = open_engine(&h.home, &cfg, Arc::clone(&h.mock)).await?;
    let snap = reopened.snapshot(run).await?;
    let tid = TicketId::parse(id)?;
    let ticket = snap
        .tickets
        .into_iter()
        .find(|t| t.id == tid)
        .ok_or_else(|| format!("ticket {id} missing after reopen"))?;
    reopened.shutdown().await;
    Ok(ticket)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn diamond_dag_diff_review_context_and_handoff_survives_reopen() -> Res<()> {
    let script = Script::default();
    let handler = move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        match (req.role, req.lens) {
            (RoleId::Coordinator, _) if is_spec_brief_turn(req) => {
                Ok(ok_json("sess-brief", &diamond_brief()))
            }
            (RoleId::Coordinator, _) => Ok(ok_json("sess-plan", &diamond_plan())),
            (RoleId::Builder, _) => {
                let id = req.member.as_str().trim_start_matches("build-");
                let summary = if id == "foundation" {
                    HANDOFF_SUMMARY
                } else {
                    "implemented slice"
                };
                write_ticket_file(req, summary)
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
                "diamond-contract",
                "Build idempotent command pipeline",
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

    let reviews: Vec<_> = h
        .mock
        .requests()
        .into_iter()
        .filter(|r| r.lens == Some(VerifierLens::DiffReview))
        .collect();
    let mut review_members: Vec<&str> = reviews.iter().map(|r| r.member.as_str()).collect();
    review_members.sort_unstable();
    assert_eq!(
        review_members,
        vec!["review-foundation", "review-slice-a", "review-slice-b"],
        "Standard rigour runs DiffReview on non-leaf tickets only (not leaf integration)"
    );
    let foundation_review = reviews
        .iter()
        .find(|r| r.member.as_str() == "review-foundation")
        .ok_or("missing DiffReview on foundation")?;
    assert_foundation_review_prompt(&foundation_review.prompt);

    for consumer in ["build-slice-a", "build-slice-b"] {
        let req = h
            .requests_of(RoleId::Builder)
            .into_iter()
            .find(|r| r.member.as_str() == consumer)
            .ok_or_else(|| format!("missing builder turn for {consumer}"))?;
        assert!(
            req.prompt.contains(HANDOFF_SUMMARY),
            "{consumer} missing foundation handoff_summary"
        );
        assert!(
            req.prompt.contains(FOUNDATION_WIRING),
            "{consumer} missing foundation wiring"
        );
    }

    let foundation = ticket_after_reopen(h, &run, "foundation").await?;
    assert_eq!(foundation.handoff_summary.as_deref(), Some(HANDOFF_SUMMARY));
    assert_eq!(foundation.wiring, vec![FOUNDATION_WIRING.to_owned()]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn formal_leaf_diff_review_emits_run_level_wiring_contracts() -> Res<()> {
    let script = Script::default();
    let handler = move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        match (req.role, req.lens) {
            (RoleId::Coordinator, _) if is_spec_brief_turn(req) => {
                Ok(ok_json("sess-brief", &diamond_brief()))
            }
            (RoleId::Coordinator, _) => Ok(ok_json(
                "sess-plan",
                &json!({
                    "tickets": [
                        {
                            "id": "producer",
                            "title": "Producer",
                            "goal": "Build producer",
                            "owned_paths": ["src/producer.rs", "tests/producer.sh"],
                            "depends_on": [],
                            "covers_requirements": ["R1"],
                            "must_haves": ["emit header", "write receipt"],
                            "wiring": ["producer -> X-Command-Id"],
                            "acceptance_scenarios": ["happy", "err", "edge"]
                        },
                        {
                            "id": "leaf",
                            "title": "Leaf Integration",
                            "goal": "Consume producer",
                            "owned_paths": ["src/leaf.rs", "tests/leaf.sh"],
                            "depends_on": ["producer"],
                            "covers_requirements": ["R1"],
                            "must_haves": ["parse header", "surface error"],
                            "wiring": ["leaf -> producer"],
                            "acceptance_scenarios": ["happy", "err", "edge"]
                        }
                    ]
                }),
            )),
            (RoleId::SpecAuthor, _) => crate::support::traced_spec_author_reply(req),
            (RoleId::Builder, _) => write_ticket_file(req, "built"),
            _ => respond(req, &script),
        }
    };
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    let run = h
        .engine
        .launch_run(
            spec(
                &h.repo_entry.id,
                "formal-leaf",
                "Verify leaf wiring contracts",
                Rigour::Formal,
                None,
            ),
            Actor::Owner,
        )
        .await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );

    let leaf_rev = h
        .mock
        .requests()
        .into_iter()
        .find(|r| r.lens == Some(VerifierLens::DiffReview) && r.member.as_str() == "review-leaf")
        .ok_or("missing DiffReview on leaf")?;
    let p = &leaf_rev.prompt;
    for expected in [
        "## Run-Level Wiring Contracts",
        "producer -> X-Command-Id",
        "leaf -> producer",
        "## Run-Level Invariants & Prohibitions",
        "INV-CMD-ID",
        "## Non-Goals (Out of Scope — Do Not Demand)",
    ] {
        assert!(p.contains(expected), "leaf DiffReview missing: {expected}");
    }
    assert!(
        !p.contains("## Downstream Consumers & Contract Expectations"),
        "leaf ticket must not render Downstream Consumers"
    );
    h.engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn multibyte_utf8_handoff_summary_truncates_cleanly_and_propagates() -> Res<()> {
    let long_summary = "API契约🚀".repeat(120);
    assert!(long_summary.chars().count() > MAX_DEP_SUMMARY_CHARS);
    let summary_for_builder = long_summary.clone();
    let script = Script::default();

    let handler = move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
        match (req.role, req.lens) {
            (RoleId::Coordinator, _) if is_spec_brief_turn(req) => {
                Ok(ok_json("sess-brief", &diamond_brief()))
            }
            (RoleId::Coordinator, _) => Ok(ok_json(
                "sess-plan",
                &json!({
                    "tickets": [
                        {
                            "id": "up",
                            "title": "Upstream",
                            "goal": "Emit long UTF-8 summary",
                            "owned_paths": ["src/up.rs"],
                            "depends_on": [],
                            "covers_requirements": ["R1"],
                            "must_haves": ["m1", "m2"],
                            "wiring": ["up -> down"],
                            "acceptance_scenarios": ["a", "b", "c"]
                        },
                        {
                            "id": "down",
                            "title": "Downstream",
                            "goal": "Consume upstream",
                            "owned_paths": ["src/down.rs"],
                            "depends_on": ["up"],
                            "covers_requirements": ["R1"],
                            "must_haves": ["m1", "m2"],
                            "wiring": [],
                            "acceptance_scenarios": ["a", "b", "c"]
                        }
                    ]
                }),
            )),
            (RoleId::Builder, _) => {
                let id = req.member.as_str().trim_start_matches("build-");
                let text = if id == "up" {
                    summary_for_builder.as_str()
                } else {
                    "done"
                };
                write_ticket_file(req, text)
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
                "utf8-handoff",
                "Test UTF-8 truncation",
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

    let up_id = TicketId::parse("up")?;
    let snap = h.engine.snapshot(&run).await?;
    let up = snap
        .tickets
        .iter()
        .find(|t| t.id == up_id)
        .ok_or("missing up")?;
    let stored = up
        .handoff_summary
        .as_deref()
        .ok_or("missing handoff_summary")?
        .to_owned();
    assert_eq!(stored.chars().count(), MAX_DEP_SUMMARY_CHARS);
    assert!(stored.ends_with("..."));
    assert!(stored.starts_with("API契约🚀"));

    let down_req = h
        .requests_of(RoleId::Builder)
        .into_iter()
        .find(|r| r.member.as_str() == "build-down")
        .ok_or("missing build-down turn")?;
    assert!(
        down_req.prompt.contains(&stored),
        "downstream prompt must carry the UTF-8-truncated summary"
    );

    let re_up = ticket_after_reopen(h, &run, "up").await?;
    assert_eq!(re_up.handoff_summary.as_deref(), Some(stored.as_str()));
    Ok(())
}

#[test]
fn c2_cross_layer_contract_mismatch_fixture_verifier_passes() -> Res<()> {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .ok_or("cannot resolve workspace root")?;
    let grader = repo_root.join("evals/cases/c2-cross-layer-contract-mismatch/grader/grade.py");
    let out = Command::new("python3")
        .args(["-B"])
        .arg(&grader)
        .args(["--verify-fixtures", "--json"])
        .output()?;
    assert!(
        out.status.success(),
        "grade.py --verify-fixtures failed (exit {:?}): stdout={} stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(
        parsed.get("passed").and_then(serde_json::Value::as_bool),
        Some(true),
        "expected passed: true, got {parsed}"
    );
    let pycache_found = has_pycache(&repo_root.join("evals"))?;
    assert!(!pycache_found, "evals/ must remain free of __pycache__");
    Ok(())
}

fn has_pycache(dir: &Path) -> Res<bool> {
    if !dir.exists() {
        return Ok(false);
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir()
            && (path.file_name().is_some_and(|n| n == "__pycache__") || has_pycache(&path)?)
        {
            return Ok(true);
        }
    }
    Ok(false)
}
