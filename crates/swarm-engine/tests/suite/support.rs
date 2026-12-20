//! Shared helpers for engine integration drills (cards, quota faults, jigs, review batches,
//! and restart fixtures).

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use swarm_core::controls::Actor;
use swarm_core::gates::{DecisionCard, DecisionKind};
use swarm_core::ids::RunId;
use swarm_core::ports::{TurnOutcome, TurnRequest, TurnStatus};
use swarm_core::scheduler::RunState;
use swarm_core::types::{RoleId, UsageMetrics, VerifierLens};
use swarm_drivers::{DriverError, DriverExecutor, MockDriverExecutor};
use swarm_engine::{DecisionResolution, EngineManager};
use tokio::sync::{Notify, watch};

use crate::common::{Harness, Res, commit_all, git, write};

pub(crate) const QUOTA: &str = "Individual quota reached. Resets in 6h.";

pub(crate) struct ReleaseOnDrop {
    flag: Arc<AtomicBool>,
    release_value: bool,
}

impl ReleaseOnDrop {
    pub(crate) fn set_true(flag: Arc<AtomicBool>) -> Self {
        Self {
            flag,
            release_value: true,
        }
    }

    pub(crate) fn set_false(flag: Arc<AtomicBool>) -> Self {
        Self {
            flag,
            release_value: false,
        }
    }
}

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.flag.store(self.release_value, Ordering::SeqCst);
    }
}

pub(crate) fn io_err(e: impl std::fmt::Display) -> DriverError {
    DriverError::Protocol(format!("test fs: {e}"))
}

pub(crate) fn ok_json(session: &str, val: &serde_json::Value) -> TurnOutcome {
    MockDriverExecutor::completed(session, &val.to_string(), UsageMetrics::default())
}

pub(crate) fn quota(req: &TurnRequest) -> TurnOutcome {
    TurnOutcome {
        session_id: Some(format!("sess-{}", req.member)),
        final_text: QUOTA.to_owned(),
        status: TurnStatus::QuotaExhausted,
        usage: UsageMetrics::default(),
        error: Some(QUOTA.to_owned()),
    }
}

pub(crate) fn quota_msg(msg: &str) -> TurnOutcome {
    TurnOutcome {
        session_id: None,
        final_text: String::new(),
        status: TurnStatus::QuotaExhausted,
        usage: UsageMetrics::default(),
        error: Some(msg.to_owned()),
    }
}

pub(crate) fn jig(h: &Harness, dir: &Path, body: &str) -> Res<()> {
    let full = format!(
        "#!/bin/sh\nDRILL='{}'\n{body}",
        dir.to_string_lossy().replace('\\', "/")
    );
    write(&h.repo, ".swarm/jigs/sh/check", &full)?;
    commit_all(&h.repo, "drill jig")
}

pub(crate) async fn wait_env_card(h: &Harness, run: &RunId) -> Res<DecisionCard> {
    let snap = h
        .wait_until(run, |s| {
            s.state == RunState::Completed
                || s.pending_card()
                    .is_some_and(|c| c.kind == DecisionKind::EnvironmentFault)
        })
        .await?;
    assert_eq!(snap.state, RunState::Paused);
    Ok(snap.pending_card().ok_or("no env card")?.clone())
}

pub(crate) async fn approve_card(
    engine: &EngineManager,
    run: &RunId,
    card: &DecisionCard,
    choice: Option<&str>,
) -> Res<()> {
    engine
        .resolve_decision(
            run,
            &card.id,
            DecisionResolution {
                approved: true,
                choice: choice.map(ToOwned::to_owned),
                ..DecisionResolution::default()
            },
            Actor::Owner,
        )
        .await?;
    Ok(())
}

pub(crate) async fn wait_rerun_ok(engine: &EngineManager, run: &RunId, step: &str) -> Res<()> {
    for _ in 0..50 {
        match engine.rerun_step(run, step, Actor::Owner).await {
            Ok(()) => return Ok(()),
            Err(e) if e.to_string().contains("in flight") => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(e) => return Err(e.into()),
        }
    }
    Err(format!("rerun_step({step}) remained blocked as in flight").into())
}

pub(crate) fn batch_diff_files(prompt: &str) -> Vec<String> {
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

pub(crate) fn clean_judge_reply(req: &TurnRequest) -> TurnOutcome {
    ok_json(
        "sess-j2",
        &serde_json::json!({
            "findings": [],
            "reviewed_files": batch_diff_files(&req.prompt),
        }),
    )
}

/// Extracts the hand-written file paths listed in a reviewer prompt's manifest section.
pub(crate) fn manifest_review_files(prompt: &str) -> Vec<String> {
    prompt
        .split_once("### Hand-written files to review")
        .into_iter()
        .flat_map(|(_, r)| {
            r.lines()
                .skip(1)
                .take_while(|l| !l.starts_with('#') && !l.trim().is_empty())
        })
        .filter_map(|l| Some(l.strip_prefix("- `")?.split_once('`')?.0.to_owned()))
        .collect()
}

pub(crate) fn is_spec_brief_turn(req: &TurnRequest) -> bool {
    req.prompt.contains("tool `submit_spec_brief`")
}

pub(crate) fn spec_brief_json() -> String {
    serde_json::json!({
        "requirements": [{"id": "R1", "summary": "Deliver requested change", "source": "goal"}],
        "invariants": [{"id": "I1", "rule": "Follow repository rules", "source": "goal"}],
        "existing_patterns": [{"existing_path": "src/base.txt", "pattern": "Existing base file"}],
        "non_goals": []
    })
    .to_string()
}

pub(crate) fn spec_brief_reply() -> TurnOutcome {
    MockDriverExecutor::completed("sess-brief", &spec_brief_json(), UsageMetrics::default())
}

pub(crate) fn coord_plan_or_brief(req: &TurnRequest, id: &str) -> TurnOutcome {
    if is_spec_brief_turn(req) {
        spec_brief_reply()
    } else {
        two_file_plan(id)
    }
}

pub(crate) fn two_file_plan(id: &str) -> TurnOutcome {
    ok_json(
        "sess-plan",
        &serde_json::json!({
            "tickets": [{
                "id": id,
                "title": "Two files",
                "goal": "write files",
                "owned_paths": ["src/**"],
                "covers_requirements": ["R1"],
                "must_haves": ["writes files", "keeps base intact"],
                "acceptance_scenarios": ["happy", "edge", "error"],
            }]
        }),
    )
}

pub(crate) fn contract_requires_scenario_tests(prompt: &str) -> bool {
    prompt
        .split_once("\n# Reply\n")
        .is_some_and(|(_, reply)| reply.contains("scenario_tests"))
}

pub(crate) fn prompt_scenarios(prompt: &str) -> Vec<String> {
    prompt
        .split_once("## Acceptance Scenarios\n")
        .into_iter()
        .flat_map(|(_, rest)| rest.lines().take_while(|l| l.starts_with("- ")))
        .filter_map(|l| l.strip_prefix("- ").map(|s| s.trim().to_owned()))
        .filter(|s| !s.is_empty())
        .collect()
}

pub(crate) fn rust_scenario_tests(scenarios: &[String]) -> (String, serde_json::Value) {
    let mut code = String::from("\n#[cfg(test)]\nmod scenario_mod {\n");
    let mut refs = Vec::with_capacity(scenarios.len());
    for (i, s) in scenarios.iter().enumerate() {
        let name = format!("test_scenario_{i}");
        let _ = writeln!(
            code,
            "    #[test]\n    fn {name}() {{ let got = {i} + 1; assert_eq!(got, {}); }}",
            i + 1
        );
        refs.push(serde_json::json!({"scenario": s, "test": name}));
    }
    code.push_str("}\n");
    (code, serde_json::Value::Array(refs))
}

pub(crate) fn maybe_write_scenario_test(
    req: &TurnRequest,
    ws: &Path,
    id: &str,
) -> Result<(), DriverError> {
    if contract_requires_scenario_tests(&req.prompt)
        && !req.prompt.contains("MODE:delspec")
        && !ws.join("tests").join(format!("{id}.sh")).exists()
    {
        let body = scenario_test_body(id, "");
        write(ws, &format!("tests/{id}.sh"), &body).map_err(io_err)?;
    }
    Ok(())
}

pub(crate) fn scenario_test_body(id: &str, version_comment: &str) -> String {
    let fn_id = id.replace('-', "_");
    format!(
        "{version_comment}check() {{ grep -q \"$2\" \"$1\"; }}\n\
         test_{fn_id}_happy() {{ check src/{id}.txt done-{id}; }}\n\
         test_{fn_id}_offline() {{ check src/{id}.txt done-{id}; }}\n\
         test_{fn_id}_nav() {{ check src/{id}.txt done-{id}; }}\n\
         test_{fn_id}_happy\n"
    )
}

pub(crate) fn scenario_tests_json(id: &str) -> serde_json::Value {
    let fn_id = id.replace('-', "_");
    serde_json::json!([
        {"scenario": format!("scenario-{id}-happy"), "test": format!("test_{fn_id}_happy")},
        {"scenario": format!("scenario-{id}-offline"), "test": format!("test_{fn_id}_offline")},
        {"scenario": format!("scenario-{id}-nav"), "test": format!("test_{fn_id}_nav")},
    ])
}

pub(crate) fn run_judge_turn(
    req: &TurnRequest,
    session_id: String,
    findings: &serde_json::Value,
) -> TurnOutcome {
    let rf = manifest_review_files(&req.prompt);
    TurnOutcome {
        session_id: Some(session_id),
        final_text: serde_json::json!({"findings": findings, "reviewed_files": rf}).to_string(),
        status: TurnStatus::Completed,
        usage: UsageMetrics::default(),
        error: None,
    }
}

pub(crate) fn traced_spec_author_reply(req: &TurnRequest) -> Result<TurnOutcome, DriverError> {
    let ws = Path::new(&req.workspace_path);
    let id = req.member.as_str().trim_start_matches("spec-");
    let (stem, spec_rel) = (id.replace('-', "_"), format!("tests/{id}.sh"));
    let mut body = String::from("check() { test -f \"$1\"; }\n");
    let refs: Vec<_> = prompt_scenarios(&req.prompt)
        .into_iter()
        .enumerate()
        .map(|(i, s)| {
            let f = format!("test_{stem}_{i}");
            let _ = writeln!(body, "{f}() {{ check src/{id}.rs; }}");
            serde_json::json!({"scenario": s, "test": f})
        })
        .collect();
    write(ws, &spec_rel, &format!("{body}check src/{id}.rs\n")).map_err(io_err)?;
    Ok(ok_json(
        "sess-spec",
        &serde_json::json!({ "test_paths": [spec_rel], "scenario_tests": refs }),
    ))
}

pub(crate) fn write_files_builder(
    req: &TurnRequest,
    files: &[(&str, &str)],
) -> Result<TurnOutcome, DriverError> {
    let ws = Path::new(&req.workspace_path);
    let scenarios = if contract_requires_scenario_tests(&req.prompt) {
        prompt_scenarios(&req.prompt)
    } else {
        Vec::new()
    };
    let (test_code, refs) = if scenarios.is_empty() {
        (String::new(), serde_json::json!([]))
    } else {
        rust_scenario_tests(&scenarios)
    };
    let test_idx = files.iter().rposition(|(rel, _)| {
        Path::new(rel)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("rs"))
    });
    for (idx, (rel, body)) in files.iter().enumerate() {
        if !test_code.is_empty() && Some(idx) == test_idx {
            write(ws, rel, &format!("{body}{test_code}")).map_err(io_err)?;
        } else {
            write(ws, rel, body).map_err(io_err)?;
        }
    }
    let reply = serde_json::json!({"summary": "wrote files", "scenario_tests": refs}).to_string();
    Ok(MockDriverExecutor::completed(
        "sess-build",
        &reply,
        UsageMetrics::default(),
    ))
}

pub(crate) fn plan_or_build_large_files(
    req: &TurnRequest,
    ticket_id: &str,
    count: usize,
) -> Option<Result<TurnOutcome, DriverError>> {
    match req.role {
        RoleId::Coordinator if is_spec_brief_turn(req) => Some(Ok(spec_brief_reply())),
        RoleId::Coordinator => Some(Ok(two_file_plan(ticket_id))),
        RoleId::Builder if !req.member.as_str().starts_with("fix-") => {
            let ws = Path::new(&req.workspace_path);
            let scenarios = if contract_requires_scenario_tests(&req.prompt) {
                prompt_scenarios(&req.prompt)
            } else {
                Vec::new()
            };
            let (test_code, refs) = if scenarios.is_empty() {
                (String::new(), serde_json::json!([]))
            } else {
                rust_scenario_tests(&scenarios)
            };
            for idx in 1..=count {
                let extra = if idx == 1 { test_code.as_str() } else { "" };
                let body = format!(
                    "{}// PART-{idx}\n{extra}",
                    format!("// pad-{idx}-padding\n").repeat(6500)
                );
                if let Err(e) = write(ws, &format!("src/part{idx}.rs"), &body) {
                    return Some(Err(io_err(e)));
                }
            }
            let reply = serde_json::json!({"summary": "wrote large files", "scenario_tests": refs})
                .to_string();
            Some(Ok(MockDriverExecutor::completed(
                "sess-build",
                &reply,
                UsageMetrics::default(),
            )))
        }
        _ => None,
    }
}

pub(crate) fn init_fixture(
    base: &Path,
    swarm_toml: Option<&str>,
) -> Res<(PathBuf, PathBuf, PathBuf)> {
    let repo = base.join("repo");
    std::fs::create_dir_all(&repo)?;
    git(&repo, &["init", "-q", "-b", "main"])?;
    for (k, v) in [
        ("user.name", "Owner"),
        ("user.email", "owner@example.com"),
        ("commit.gpgsign", "false"),
        ("core.autocrlf", "false"),
    ] {
        git(&repo, &["config", k, v])?;
    }
    write(
        &repo,
        ".swarm.toml",
        swarm_toml.unwrap_or("[project]\njigs = [\"sh\"]\n"),
    )?;
    write(&repo, ".swarm/jigs/sh/check", "#!/bin/sh\nexit 0\n")?;
    write(&repo, "src/base.txt", "base\n")?;
    commit_all(&repo, "initial")?;
    let home = base.join("home");
    std::fs::create_dir_all(&home)?;
    let cfg = home.join("owner-config.toml");
    write(
        &home,
        "owner-config.toml",
        "[sandbox]\nmode = \"off\"\n\n\
         [models.default]\ndriver = \"claude_cli\"\nprovider = \"anthropic\"\nmodel = \"claude-sonnet\"\n\n\
         [models.roles.verifier]\ndriver = \"claude_cli\"\nprovider = \"antigravity\"\nmodel = \"gemini-pro\"\n",
    )?;
    Ok((repo, home, cfg))
}

/// Custom driver that parks a selected verifier/judge call until Hub shutdown.
pub(crate) struct ParkingDriver {
    pub inner: Arc<MockDriverExecutor>,
    pub park_lens: VerifierLens,
    pub park_on_call: usize,
    pub seen: AtomicUsize,
    pub parked: Arc<Notify>,
    pub was_parked: AtomicBool,
}

impl DriverExecutor for ParkingDriver {
    fn execute_turn<'a>(
        &'a self,
        request: &'a TurnRequest,
        timeout: Duration,
        mut cancel: watch::Receiver<bool>,
    ) -> swarm_drivers::BoxFuture<'a, Result<TurnOutcome, DriverError>> {
        Box::pin(async move {
            if request.lens == Some(self.park_lens)
                && (self.park_lens != VerifierLens::BlindJudge
                    || request.member.as_str() == "judge-1-1")
                && self.seen.fetch_add(1, Ordering::SeqCst) == self.park_on_call
            {
                self.was_parked.store(true, Ordering::SeqCst);
                self.parked.notify_waiters();
                let _ = cancel.wait_for(|c| *c).await;
                return Ok(TurnOutcome {
                    session_id: None,
                    final_text: String::new(),
                    status: TurnStatus::Cancelled,
                    usage: UsageMetrics::default(),
                    error: Some("cancelled on shutdown".to_owned()),
                });
            }
            self.inner.execute_turn(request, timeout, cancel).await
        })
    }
}
