//! E2E integration tests for mechanical wiring audits and scenario-to-test traceability.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::json;
use swarm_checks::ProjectCheckRegistry;
use swarm_core::controls::Actor;
use swarm_core::ports::{TurnOutcome, TurnRequest};
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, RoleId, VerifierLens};
use swarm_drivers::DriverError;

use crate::common::{Harness, Res, commit_all, spec, write};
use crate::support::{
    contract_requires_scenario_tests, io_err, is_spec_brief_turn, manifest_review_files, ok_json,
    rust_scenario_tests, scenario_test_body, scenario_tests_json, spec_brief_reply,
};

fn take_prompts(log: &Mutex<Vec<String>>) -> Vec<String> {
    log.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

fn push_prompt(log: &Mutex<Vec<String>>, prompt: &str) {
    log.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(prompt.to_owned());
}

fn take_audit_table(prompt: &str) -> &str {
    prompt
        .split_once("\n## Mechanical Wiring Audit\n")
        .map_or("", |(_, tail)| {
            tail.split_once("\n## ").map_or(tail, |(sec, _)| sec)
        })
}

fn review_ok(req: &TurnRequest, lens: VerifierLens) -> TurnOutcome {
    let rf = manifest_review_files(&req.prompt);
    let body = match lens {
        VerifierLens::PlanReview => json!({"verdict": "approve"}),
        VerifierLens::SpecReview => json!({
            "correctness": "pass",
            "simplicity": "pass",
            "scope_fit": "pass",
            "reviewed_files": rf,
        }),
        VerifierLens::BlindJudge => json!({"findings": [], "reviewed_files": rf}),
        _ => json!({"approved": true, "summary": "ok", "reviewed_files": rf}),
    };
    ok_json(&format!("s-{}", req.member), &body)
}

async fn run_to_done(
    title: &str,
    rigour: Rigour,
    handler: impl Fn(&TurnRequest) -> Result<TurnOutcome, DriverError> + Send + Sync + 'static,
) -> Res<Harness> {
    let h = Harness::with_handler(true, ProjectCheckRegistry::new(), handler, |_| {}).await?;
    let run = h
        .engine
        .launch_run(
            spec(&h.repo_entry.id, title, title, rigour, None),
            Actor::Owner,
        )
        .await?;
    let snap = h
        .wait_until(&run, |s| s.state == RunState::Completed)
        .await?;
    assert_eq!(snap.state, RunState::Completed);
    Ok(h)
}

fn write_synthetic_polyglot(ws: &Path) -> Result<(), DriverError> {
    let files = [
        (
            "Sources/App/UnwiredView.swift",
            "public struct UnwiredSettingsCardView {\n    public var localTitle: String = \"\"\n    public let localCount: Int = 0\n}\n",
        ),
        (
            "Sources/App/UnwiredService.swift",
            "public struct HelperData {}\npublic func fetchOrphanProfile() -> Int { 1 }\n",
        ),
        (
            "src/orphan_api.rs",
            "pub struct IgnoredRsType;\npub fn orphan_export_endpoint() -> u32 { 42 }\n",
        ),
        (
            "web/orphanWidget.ts",
            "export interface IgnoredTsIface {}\nexport function renderOrphanBanner(): string { return \"x\"; }\n",
        ),
        (
            "Sources/App/WiredModel.swift",
            "public struct WiredCardView {}\n",
        ),
        (
            "Sources/App/WiredConsumer.swift",
            "let wiredConsumerRef = WiredCardView()\n",
        ),
        (
            "src/wired_helper.rs",
            "pub fn wired_helper_fn() -> u32 { 7 }\n",
        ),
        (
            "src/wired_caller.rs",
            "fn call_helper() -> u32 { wired_helper_fn() }\n",
        ),
        (
            "web/wiredUtil.ts",
            "export function wiredFormatValue(): string { return \"ok\"; }\n",
        ),
        (
            "web/wiredConsumer.ts",
            "import { wiredFormatValue } from \"./wiredUtil\";\nwiredFormatValue();\n",
        ),
        (
            "Tests/AppTests.swift",
            "public func testOnlyHelperSwift() {}\n",
        ),
        ("web/foo.test.ts", "export function testOnlyHelperTs() {}\n"),
        (
            "src/inline_mod.rs",
            "#[cfg(test)]\nmod tests {\n    pub fn inline_test_only() {}\n}\n",
        ),
        ("src/trivial.rs", "pub fn new() {}\n"),
    ];
    for (rel, body) in files {
        write(ws, rel, body).map_err(io_err)?;
    }
    Ok(())
}

/// Scenario 1: synthetic Swift+Rust+TS diff yields 100% recall on 4 unwired public symbols
/// and 0 false positives across wired, test-only, `#[cfg(test)]`, and trivial symbols.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn diff_review_wiring_audit_catches_all_four_unwired_with_zero_false_positives() -> Res<()> {
    let diff_prompts = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&diff_prompts);
    let h = run_to_done("wiring-audit", Rigour::Fast, move |req| {
        match (req.role, req.lens) {
            (RoleId::Coordinator, _) => Ok(ok_json(
                "s-plan",
                &json!({"tickets": [{
                    "id": "poly",
                    "title": "Polyglot wiring",
                    "goal": "add swift rust ts files",
                    "owned_paths": ["Sources/**", "Tests/**", "src/**", "web/**"],
                    "wiring": ["UnwiredService -> UnwiredView"]
                }]}),
            )),
            (RoleId::Builder, _) => {
                write_synthetic_polyglot(Path::new(&req.workspace_path))?;
                Ok(ok_json(
                    "s-build",
                    &json!({"summary": "wrote polyglot fixture"}),
                ))
            }
            (RoleId::Verifier, Some(lens @ VerifierLens::DiffReview)) => {
                push_prompt(&captured, &req.prompt);
                Ok(review_ok(req, lens))
            }
            _ => Err(DriverError::Protocol(format!("unexpected {:?}", req.role))),
        }
    })
    .await?;

    let prompts = take_prompts(&diff_prompts);
    let prompt = prompts.first().ok_or("missing diff review prompt")?;
    assert!(prompt.contains("\n## Mechanical Wiring Audit\n"));
    let table = take_audit_table(prompt);
    for (kind, unwired) in [
        ("swift_view", "UnwiredSettingsCardView"),
        ("swift_func", "fetchOrphanProfile"),
        ("rust_fn", "orphan_export_endpoint"),
        ("ts_export", "renderOrphanBanner"),
    ] {
        assert!(
            table.contains(&format!("`{kind}`")) && table.contains(unwired),
            "missing {kind} {unwired}:\n{table}"
        );
    }
    for clean in [
        "localTitle",
        "localCount",
        "HelperData",
        "IgnoredRsType",
        "IgnoredTsIface",
        "WiredCardView",
        "wired_helper_fn",
        "wiredFormatValue",
        "testOnlyHelperSwift",
        "testOnlyHelperTs",
        "inline_test_only",
        "`new`",
    ] {
        assert!(!table.contains(clean), "false positive {clean}:\n{table}");
    }
    h.engine.shutdown().await;
    Ok(())
}

/// Scenario 2: `Standard` build bounces missing `scenario_tests` before `BuilderCommitted`
/// (so `fast_check` does not run on the bounced attempt), then passes when real tests match.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn standard_build_bounces_missing_scenario_tests_before_fast_check() -> Res<()> {
    let build_turns = Arc::new(AtomicUsize::new(0));
    let build_prompts = Arc::new(Mutex::new(Vec::new()));
    let marker = Arc::new(Mutex::new(None::<PathBuf>));
    let (bt, bp, mk) = (
        Arc::clone(&build_turns),
        Arc::clone(&build_prompts),
        Arc::clone(&marker),
    );
    let h = Harness::with_handler(
        true,
        ProjectCheckRegistry::new(),
        move |req| {
            let ws = Path::new(&req.workspace_path);
            match (req.role, req.lens) {
                (RoleId::Coordinator, _) if is_spec_brief_turn(req) => Ok(spec_brief_reply()),
                (RoleId::Coordinator, _) => Ok(ok_json(
                    "s-plan",
                    &json!({"tickets": [{
                        "id": "t1",
                        "title": "Build traced",
                        "goal": "implement feature",
                        "owned_paths": ["src/**", "tests/**"],
                        "covers_requirements": ["R1"],
                        "must_haves": ["m1", "m2"],
                        "acceptance_scenarios": ["happy path", "error path", "edge case"]
                    }]}),
                )),
                (RoleId::Builder, _) => {
                    push_prompt(&bp, &req.prompt);
                    write(ws, "src/t1.rs", "pub fn calc(x: i32) -> i32 { x + 1 }\n")
                        .map_err(io_err)?;
                    if bt.fetch_add(1, Ordering::SeqCst) == 0 {
                        return Ok(ok_json("s-build", &json!({"summary": "missing refs"})));
                    }
                    if let Some(p) = mk.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
                        assert!(!p.exists(), "fast_check must not run after bounce");
                    }
                    write(
                        ws,
                        "tests/t1.rs",
                        "#[test] fn test_happy() { assert_eq!(calc(1), 2); }\n\
                         #[test] fn test_error() { assert_ne!(calc(1), 0); }\n\
                         #[test] fn test_edge() { assert_eq!(calc(0), 1); }\n",
                    )
                    .map_err(io_err)?;
                    Ok(ok_json(
                        "s-build",
                        &json!({
                            "summary": "added traced tests",
                            "scenario_tests": [
                                {"scenario": "happy path", "test": "test_happy"},
                                {"scenario": "error path", "test": "test_error"},
                                {"scenario": "edge case", "test": "test_edge"}
                            ]
                        }),
                    ))
                }
                (RoleId::Verifier, Some(lens)) => Ok(review_ok(req, lens)),
                _ => Err(DriverError::Protocol(format!("unexpected {:?}", req.role))),
            }
        },
        |_| {},
    )
    .await?;

    let fast_marker = h.home.join("fast-check-ran");
    *marker.lock().unwrap_or_else(PoisonError::into_inner) = Some(fast_marker.clone());
    let jig = format!(
        "#!/bin/sh\nif [ \"$SWARM_CHECK_MODE\" = \"fast\" ]; then echo ran > '{}'; fi\nexit 0\n",
        fast_marker.display()
    );
    write(&h.repo, ".swarm/jigs/sh/check", &jig)?;
    commit_all(&h.repo, "fast marker jig")?;

    let run = h
        .engine
        .launch_run(
            spec(&h.repo_entry.id, "std", "bounce", Rigour::Standard, None),
            Actor::Owner,
        )
        .await?;
    let snap = h
        .wait_until(&run, |s| s.state == RunState::Completed)
        .await?;
    assert_eq!(snap.state, RunState::Completed);
    assert_eq!(build_turns.load(Ordering::SeqCst), 2);
    let prompts = take_prompts(&build_prompts);
    assert!(prompts[0].contains("scenario_tests"));
    assert!(prompts[1].contains("Scenario test traceability rejected"));
    assert!(
        fast_marker.exists(),
        "fast_check should run after passing turn"
    );
    h.engine.shutdown().await;
    Ok(())
}

/// Scenario 3: `Formal` spec-author bounces an unmapped draft before `SpecSubmitted`, then
/// passes once real non-hollow tests cover every scenario.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn formal_spec_author_bounces_unmapped_then_passes() -> Res<()> {
    let spec_turns = Arc::new(AtomicUsize::new(0));
    let spec_prompts = Arc::new(Mutex::new(Vec::new()));
    let (st, sp) = (Arc::clone(&spec_turns), Arc::clone(&spec_prompts));
    let h = run_to_done("formal-trace", Rigour::Formal, move |req| {
        let ws = Path::new(&req.workspace_path);
        match (req.role, req.lens) {
            (RoleId::Coordinator, _) if is_spec_brief_turn(req) => Ok(spec_brief_reply()),
            (RoleId::Coordinator, _) => Ok(ok_json(
                "s-plan",
                &json!({"tickets": [{
                    "id": "f1",
                    "title": "Formal spec trace",
                    "goal": "implement f1",
                    "owned_paths": ["src/f1.*", "tests/f1.sh"],
                    "covers_requirements": ["R1"],
                    "must_haves": ["m1", "m2"],
                    "acceptance_scenarios": [
                        "scenario-f1-happy",
                        "scenario-f1-offline",
                        "scenario-f1-nav"
                    ]
                }]}),
            )),
            (RoleId::SpecAuthor, _) => {
                push_prompt(&sp, &req.prompt);
                if st.fetch_add(1, Ordering::SeqCst) == 0 {
                    write(ws, "tests/f1.sh", "check() { grep -q a src/f1.txt; }\n")
                        .map_err(io_err)?;
                    return Ok(ok_json("s-spec", &json!({"test_paths": ["tests/f1.sh"]})));
                }
                write(ws, "tests/f1.sh", &scenario_test_body("f1", "")).map_err(io_err)?;
                Ok(ok_json(
                    "s-spec",
                    &json!({"test_paths": ["tests/f1.sh"], "scenario_tests": scenario_tests_json("f1")}),
                ))
            }
            (RoleId::Builder, _) => {
                write(ws, "src/f1.txt", "done-f1\n").map_err(io_err)?;
                Ok(ok_json(
                    "s-build",
                    &json!({"summary": "implemented f1", "scenario_tests": scenario_tests_json("f1")}),
                ))
            }
            (RoleId::Verifier, Some(lens)) => Ok(review_ok(req, lens)),
            (RoleId::Verifier, None) => Ok(review_ok(req, VerifierLens::DiffReview)),
        }
    })
    .await?;

    assert_eq!(spec_turns.load(Ordering::SeqCst), 2);
    let prompts = take_prompts(&spec_prompts);
    assert!(prompts[0].contains("scenario_tests"));
    assert!(prompts[1].contains("Scenario test traceability rejected"));
    h.engine.shutdown().await;
    Ok(())
}

/// Scenario 4: `Tweak` and `Fast` skip `scenario_tests` enforcement even when tickets carry
/// `acceptance_scenarios`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tweak_and_fast_skip_scenario_trace_enforcement() -> Res<()> {
    for rigour in [Rigour::Tweak, Rigour::Fast] {
        let saw_contract = Arc::new(AtomicBool::new(false));
        let sc = Arc::clone(&saw_contract);
        let h = run_to_done("skip-trace", rigour, move |req| {
            match (req.role, req.lens) {
                (RoleId::Coordinator, _) => Ok(ok_json(
                    "s-plan",
                    &json!({"tickets": [{
                        "id": "t1",
                        "title": "Skip trace",
                        "goal": "edit file",
                        "owned_paths": ["src/t1.txt"],
                        "acceptance_scenarios": ["must skip enforcement"]
                    }]}),
                )),
                (RoleId::Builder, _) => {
                    if contract_requires_scenario_tests(&req.prompt) {
                        sc.store(true, Ordering::SeqCst);
                    }
                    write(Path::new(&req.workspace_path), "src/t1.txt", "ok\n").map_err(io_err)?;
                    Ok(ok_json("s-build", &json!({"summary": "done without refs"})))
                }
                (RoleId::Verifier, Some(lens @ VerifierLens::DiffReview)) => {
                    Ok(review_ok(req, lens))
                }
                _ => Err(DriverError::Protocol(format!("unexpected {:?}", req.role))),
            }
        })
        .await?;

        assert!(
            !saw_contract.load(Ordering::SeqCst),
            "{rigour:?} required scenario_tests"
        );
        assert_eq!(h.requests_of(RoleId::Builder).len(), 1);
        h.engine.shutdown().await;
    }
    Ok(())
}

/// Scenario 5: `council_brief` renders `## Mechanical Wiring Audit` when unwired public
/// symbols exist and omits the section completely when every new symbol is wired.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn council_brief_renders_when_unwired_and_omits_when_clean() -> Res<()> {
    for include_unwired in [true, false] {
        let judge_prompts = Arc::new(Mutex::new(Vec::new()));
        let jp = Arc::clone(&judge_prompts);
        let h = run_to_done("council-brief", Rigour::Standard, move |req| {
            let ws = Path::new(&req.workspace_path);
            match (req.role, req.lens) {
                (RoleId::Coordinator, _) if is_spec_brief_turn(req) => Ok(spec_brief_reply()),
                (RoleId::Coordinator, _) => Ok(ok_json(
                    "s-plan",
                    &json!({"tickets": [{
                        "id": "c1",
                        "title": "Council wiring",
                        "goal": "check brief",
                        "owned_paths": ["src/**"],
                        "covers_requirements": ["R1"],
                        "must_haves": ["m1", "m2"],
                        "acceptance_scenarios": ["s1", "s2", "s3"]
                    }]}),
                )),
                (RoleId::Builder, _) => {
                    let (tests, refs) =
                        rust_scenario_tests(&["s1".to_owned(), "s2".to_owned(), "s3".to_owned()]);
                    write(
                        ws,
                        "src/wired.rs",
                        &format!("pub fn used_symbol() -> u8 {{ 1 }}\n{tests}"),
                    )
                    .map_err(io_err)?;
                    write(ws, "src/caller.rs", "fn go() -> u8 { used_symbol() }\n")
                        .map_err(io_err)?;
                    if include_unwired {
                        write(ws, "src/dead.rs", "pub fn dangling_symbol() -> u8 { 9 }\n")
                            .map_err(io_err)?;
                    }
                    Ok(ok_json(
                        "s-build",
                        &json!({"summary": "built", "scenario_tests": refs}),
                    ))
                }
                (RoleId::Verifier, Some(lens @ VerifierLens::BlindJudge)) => {
                    push_prompt(&jp, &req.prompt);
                    Ok(review_ok(req, lens))
                }
                (RoleId::Verifier, Some(lens)) => Ok(review_ok(req, lens)),
                _ => Err(DriverError::Protocol(format!("unexpected {:?}", req.role))),
            }
        })
        .await?;

        let prompts = take_prompts(&judge_prompts);
        assert!(!prompts.is_empty(), "expected blind judge prompts");
        for prompt in &prompts {
            if include_unwired {
                assert!(
                    prompt.contains("\n## Mechanical Wiring Audit\n")
                        && take_audit_table(prompt).contains("dangling_symbol"),
                    "expected wiring audit for dangling_symbol:\n{prompt}"
                );
                assert!(!take_audit_table(prompt).contains("used_symbol"));
            } else {
                assert!(
                    !prompt.contains("\n## Mechanical Wiring Audit\n"),
                    "unexpected wiring audit when all symbols are wired:\n{prompt}"
                );
            }
        }
        h.engine.shutdown().await;
    }
    Ok(())
}
