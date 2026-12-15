//! PDD Specification for Ticket T1 (`feat-c0-jev-classifier`):
//! Unified `TypeSafe` Jev (`typesafe/jev-1.14`) Decision Classifier — Brief, Spec & PR Triage.
//!
//! Invariants:
//! - INV-JEV-1: Pure core types, defaults (`typesafe/jev-1.14`, `0.80`, `3000ms`), and built-in
//!   question builders for `t=0` (9 questions), `t=spec` (3 questions), and `t=pr` (1 question).
//! - INV-JEV-2: `t=spec` fault-matrix criteria explicitly distinguish runtime code implementing
//!   the behavior from prompt/doc/policy rules describing it.
//! - INV-JEV-3: Confidence gating (`>= threshold` -> `Locked`, `< threshold` / invalid / fallback
//!   -> `Advisory` + deterministic Rust defaults), including seeded `proptest` over `0.0..=1.0`.
//! - INV-JEV-4: Hermetic local HTTP mock server proves single batched requests for `t=0`, `t=spec`,
//!   and `t=pr`, parsing `OpenRouter` Decisions payloads accurately.
//! - INV-JEV-5: Strict fail-open on missing key, disabled policy, HTTP 401/429/500, malformed JSON,
//!   and bounded timeout (barrier/notify-gated, no blind sleep), with zero API key leakage.
//! - INV-JEV-6: `t=0` and `t=spec` receipts persist across cold `SwarmBroker` reopen in `run.db`
//!   and surface cleanly in `verify{action:"status"}` and `plan.json`.
//! - INV-JEV-7: Strict 4-tier override precedence (explicit user/CLI/`.swarm.toml` overrides in
//!   both force-ON and force-OFF directions, deterministic `.swarm/formal/**` & `.swarm/bench/**`
//!   diff triggers, Jev locked `>= 0.80`, deterministic defaults) verified via unit + seeded proptest
//!   and CLI flag parsing (`--no-jev`, `--benchmark`, `--council`, `--no-council`, `--proof-tier`).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::float_cmp,
    reason = "PDD specification test suite"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::routing::post;
use axum::{Json, Router};
use clap::Parser;
use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tower::ServiceExt;

use swarm_runner::adapters::broker::SwarmBroker;
use swarm_runner::adapters::jev::{
    JevDecisionClient, apply_launch_plan, parse_swarm_jev_env, parse_swarm_toml_jev_config,
    resolve_openrouter_api_key,
};
use swarm_runner::adapters::mcp::build_mcp_router;
use swarm_runner::adapters::secrets::set_secret;
use swarm_runner::cli::{Cli, launch_overrides_from_cli};
use swarm_runner::core::jev::{
    DEFAULT_JEV_CONFIDENCE_THRESHOLD, DEFAULT_JEV_MODEL, DEFAULT_JEV_TIMEOUT_MS, DecisionSource,
    DeterministicDiffTriggers, JevAnswer, JevDecisionReceipt, JevGatedDecision, JevPhase,
    JevPolicy, LaunchOverrides, PrCommentDisposition, ReviewGateMode, build_launch_questions,
    build_pr_triage_questions, build_spec_fault_matrix_questions, gate_answer, resolve_launch_plan,
    resolve_pr_comment_disposition,
};
use swarm_runner::core::providers::ModelsConfig;
use swarm_runner::core::types::{MemberName, ProofTier, SwarmPlan, WorkflowMode};

fn fixed_proptest_config() -> ProptestConfig {
    ProptestConfig {
        cases: 256,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_00C0_0001_0001),
        ..ProptestConfig::default()
    }
}

fn make_answer(choice: &str, confidence: f64) -> JevAnswer {
    let mut probabilities = BTreeMap::new();
    probabilities.insert(choice.to_owned(), confidence);
    JevAnswer {
        choice: choice.to_owned(),
        probabilities,
        confidence,
    }
}

fn make_receipt(
    phase: JevPhase,
    answers: BTreeMap<String, JevAnswer>,
    fallback_used: bool,
) -> JevDecisionReceipt {
    JevDecisionReceipt {
        id: "dec_test_001".to_owned(),
        model: DEFAULT_JEV_MODEL.to_owned(),
        phase,
        answers,
        latency_ms: 42,
        cost_usd: 0.00027,
        fallback_used,
        fallback_reason: fallback_used.then(|| "test fallback".to_owned()),
    }
}

/// Initializes a hermetic git repo with explicit LF/autocrlf settings in `.git/config`
/// for cross-platform CI hygiene (Windows + macOS).
fn init_temp_git_repo(dir: &Path) {
    let run_git = |args: &[&str]| {
        let output = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("spawn git");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    };
    run_git(&["init", "-q", "-b", "main"]);
    run_git(&["config", "core.autocrlf", "false"]);
    run_git(&["config", "core.eol", "lf"]);
    run_git(&["config", "user.email", "jev-spec@example.com"]);
    run_git(&["config", "user.name", "Jev Spec"]);
    std::fs::write(dir.join("README.md"), "# jev spec fixture\n").expect("write README");
    run_git(&["add", "README.md"]);
    run_git(&["commit", "-q", "-m", "init"]);
}

async fn spawn_mock_server(app: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock listener");
    let addr = listener.local_addr().expect("local addr");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}/api/alpha/decisions"), handle)
}

async fn call_mcp_verify_status(broker: Arc<SwarmBroker>, token: &str) -> Value {
    let app = build_mcp_router(broker);
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "verify",
            "arguments": { "action": "status" }
        }
    });
    let req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::from(
            serde_json::to_vec(&body).expect("serialize req"),
        ))
        .expect("build mcp req");
    let resp = app.oneshot(req).await.expect("mcp oneshot");
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .expect("read body");
    let rpc: Value = serde_json::from_slice(&bytes).expect("parse rpc json");
    let text = rpc["result"]["content"][0]["text"]
        .as_str()
        .expect("mcp content[0].text string");
    serde_json::from_str(text).expect("parse verify status payload")
}

// ============================================================================
// INV-JEV-1: Pure core defaults & built-in question schemas
// ============================================================================

#[test]
fn inv_jev_1_policy_defaults_and_question_builders_schema() {
    let policy = JevPolicy::default();
    assert_eq!(policy.model, DEFAULT_JEV_MODEL);
    assert_eq!(policy.model, "typesafe/jev-1.14");
    assert_eq!(
        policy.confidence_threshold,
        DEFAULT_JEV_CONFIDENCE_THRESHOLD
    );
    assert_eq!(policy.confidence_threshold, 0.80);
    assert_eq!(policy.timeout_ms, DEFAULT_JEV_TIMEOUT_MS);
    assert_eq!(policy.timeout_ms, 3000);
    assert!(policy.enabled);

    // t=0 launch questions: exact 9 keys and exact choice options
    let launch = build_launch_questions();
    let expected_launch: [(&str, &[&str]); 9] = [
        (
            "workflow_mode",
            &["quick_fix", "standard", "design_iteration", "formal"],
        ),
        ("needs_scouts", &["yes", "no"]),
        ("ticket_shape", &["single_builder", "multi_ticket_batch"]),
        (
            "review_gate",
            &["single_cross_family_reviewer", "two_judge_council"],
        ),
        ("needs_formal", &["yes", "no"]),
        ("needs_visual_critic", &["yes", "no"]),
        ("needs_verify_pack_extension", &["yes", "no"]),
        ("needs_exploratory_qa", &["yes", "no"]),
        ("needs_benchmark", &["yes", "no"]),
    ];
    assert_eq!(launch.len(), expected_launch.len());
    for (q_key, expected_opts) in expected_launch {
        assert!(
            launch.contains_key(q_key),
            "missing launch question '{q_key}'"
        );
        let q = &launch[q_key];
        assert_eq!(q.kind, "choice", "question '{q_key}' must have type choice");
        assert!(
            !q.instructions.trim().is_empty(),
            "question '{q_key}' must have non-empty instructions"
        );
        let actual_opts: BTreeSet<&str> = q.criteria.keys().map(String::as_str).collect();
        let wanted_opts: BTreeSet<&str> = expected_opts.iter().copied().collect();
        assert_eq!(
            actual_opts, wanted_opts,
            "question '{q_key}' criteria keys mismatch"
        );
        for (opt, desc) in &q.criteria {
            assert!(
                !desc.trim().is_empty(),
                "question '{q_key}' option '{opt}' must have non-empty criteria text"
            );
        }
        // Verify wire JSON uses `"type": "choice"`
        let wire = serde_json::to_value(q).expect("serialize question");
        assert_eq!(wire["type"], json!("choice"));
    }

    // t=spec fault-matrix questions: exact 3 keys
    let spec_qs = build_spec_fault_matrix_questions();
    let expected_spec = [
        "needs_concurrency_barrier",
        "needs_compound_fault",
        "needs_reopen_persistence",
    ];
    assert_eq!(spec_qs.len(), expected_spec.len());
    for q_key in expected_spec {
        assert!(
            spec_qs.contains_key(q_key),
            "missing spec question '{q_key}'"
        );
        let q = &spec_qs[q_key];
        assert_eq!(q.kind, "choice");
        let opts: BTreeSet<&str> = q.criteria.keys().map(String::as_str).collect();
        assert_eq!(opts, BTreeSet::from(["yes", "no"]));
    }

    // t=pr triage question
    let pr_qs = build_pr_triage_questions();
    assert_eq!(pr_qs.len(), 1);
    let pr_q = pr_qs
        .get("pr_comment_disposition")
        .expect("missing pr_comment_disposition question");
    assert_eq!(pr_q.kind, "choice");
    let pr_opts: BTreeSet<&str> = pr_q.criteria.keys().map(String::as_str).collect();
    assert_eq!(
        pr_opts,
        BTreeSet::from([
            "actionable_fix",
            "needs_human_answer",
            "non_blocking_nit",
            "resolved",
        ])
    );

    // PrCommentDisposition parser round-trip
    for disp in [
        PrCommentDisposition::ActionableFix,
        PrCommentDisposition::NeedsHumanAnswer,
        PrCommentDisposition::NonBlockingNit,
        PrCommentDisposition::Resolved,
    ] {
        assert_eq!(PrCommentDisposition::parse(disp.as_str()), Some(disp));
    }
    assert_eq!(PrCommentDisposition::parse("unknown_value"), None);
}

// ============================================================================
// INV-JEV-2: Runtime-code vs prompt/doc/policy criteria distinction
// ============================================================================

#[test]
fn inv_jev_2_spec_fault_matrix_criteria_distinguish_runtime_code_from_docs_prompts() {
    let spec_qs = build_spec_fault_matrix_questions();
    for key in [
        "needs_concurrency_barrier",
        "needs_compound_fault",
        "needs_reopen_persistence",
    ] {
        assert!(spec_qs.contains_key(key), "missing spec question '{key}'");
        let q = &spec_qs[key];
        let combined = format!(
            "{} {} {}",
            q.instructions,
            q.criteria.get("yes").map_or("", String::as_str),
            q.criteria.get("no").map_or("", String::as_str)
        )
        .to_ascii_lowercase();

        assert!(
            combined.contains("runtime"),
            "spec question '{key}' must explicitly require runtime code implementing the behavior"
        );
        let mentions_non_runtime_exclusion = combined.contains("prompt")
            || combined.contains("doc")
            || combined.contains("policy")
            || combined.contains("markdown");
        assert!(
            mentions_non_runtime_exclusion,
            "spec question '{key}' must explicitly exclude prompt/doc/policy rules describing the behavior"
        );
        let no_text = q
            .criteria
            .get("no")
            .expect("no criterion")
            .to_ascii_lowercase();
        assert!(
            no_text.contains("prompt")
                || no_text.contains("doc")
                || no_text.contains("policy")
                || no_text.contains("rule")
                || no_text.contains("markdown"),
            "spec question '{key}' 'no' criterion must explicitly cover prompt/doc/policy-only changes"
        );
    }
}

// ============================================================================
// INV-JEV-3: Confidence gating & seeded proptest over 0.0..=1.0
// ============================================================================

#[test]
fn inv_jev_3_confidence_gating_unit_boundaries_and_pr_disposition() {
    let policy = JevPolicy::default();

    // Exact 0.80 locks
    let at_threshold = make_answer("standard", 0.80);
    assert_eq!(
        gate_answer(Some(&at_threshold), policy.confidence_threshold, false),
        JevGatedDecision::Locked {
            choice: "standard".to_owned(),
            confidence: 0.80,
        }
    );

    // Just below 0.80 is advisory
    let below = make_answer("quick_fix", 0.7999);
    assert_eq!(
        gate_answer(Some(&below), policy.confidence_threshold, false),
        JevGatedDecision::Advisory {
            choice: Some("quick_fix".to_owned()),
            confidence: 0.7999,
            fallback: false,
        }
    );

    // Fallback flag ALWAYS prevents locking even at confidence 1.00
    let perfect = make_answer("formal", 1.00);
    assert_eq!(
        gate_answer(Some(&perfect), policy.confidence_threshold, true),
        JevGatedDecision::Advisory {
            choice: Some("formal".to_owned()),
            confidence: 1.00,
            fallback: true,
        }
    );

    // Missing answer is advisory + fallback
    assert_eq!(
        gate_answer(None, policy.confidence_threshold, false),
        JevGatedDecision::Advisory {
            choice: None,
            confidence: 0.0,
            fallback: true,
        }
    );

    // Non-finite or out-of-range confidence never locks
    for invalid_conf in [f64::NAN, f64::INFINITY, -0.01, 1.01] {
        let bad = make_answer("standard", invalid_conf);
        assert!(
            matches!(
                gate_answer(Some(&bad), policy.confidence_threshold, false),
                JevGatedDecision::Advisory { .. }
            ),
            "invalid confidence {invalid_conf:?} must not lock"
        );
    }

    // PR disposition gating
    let high_pr = make_receipt(
        JevPhase::PrTriage,
        BTreeMap::from([(
            "pr_comment_disposition".to_owned(),
            make_answer("non_blocking_nit", 0.91),
        )]),
        false,
    );
    let (disp, gated) = resolve_pr_comment_disposition(Some(&high_pr), &policy);
    assert_eq!(disp, Some(PrCommentDisposition::NonBlockingNit));
    assert!(matches!(gated, JevGatedDecision::Locked { .. }));

    let low_pr = make_receipt(
        JevPhase::PrTriage,
        BTreeMap::from([(
            "pr_comment_disposition".to_owned(),
            make_answer("non_blocking_nit", 0.72),
        )]),
        false,
    );
    let (disp_low, gated_low) = resolve_pr_comment_disposition(Some(&low_pr), &policy);
    assert_eq!(disp_low, None);
    assert!(matches!(
        gated_low,
        JevGatedDecision::Advisory {
            fallback: false,
            ..
        }
    ));

    let fb_pr = make_receipt(JevPhase::PrTriage, BTreeMap::new(), true);
    let (disp_fb, gated_fb) = resolve_pr_comment_disposition(Some(&fb_pr), &policy);
    assert_eq!(disp_fb, None);
    assert!(matches!(
        gated_fb,
        JevGatedDecision::Advisory { fallback: true, .. }
    ));
}

proptest! {
    #![proptest_config(fixed_proptest_config())]

    #[test]
    fn inv_jev_3_proptest_confidence_gating_boundary(
        confidence in 0.0f64..=1.0f64,
        threshold in 0.05f64..=0.99f64,
        fallback_used in any::<bool>(),
    ) {
        let ans = make_answer("yes", confidence);
        let decision = gate_answer(Some(&ans), threshold, fallback_used);
        if fallback_used {
            let is_fallback_advisory = matches!(
                decision,
                JevGatedDecision::Advisory { fallback: true, .. }
            );
            prop_assert!(
                is_fallback_advisory,
                "fallback_used must always produce Advisory(fallback=true), got {decision:?}"
            );
        } else if confidence >= threshold {
            prop_assert_eq!(
                decision,
                JevGatedDecision::Locked {
                    choice: "yes".to_owned(),
                    confidence,
                }
            );
        } else {
            prop_assert_eq!(
                decision,
                JevGatedDecision::Advisory {
                    choice: Some("yes".to_owned()),
                    confidence,
                    fallback: false,
                }
            );
        }
    }
}

// ============================================================================
// INV-JEV-4: Hermetic local HTTP mock server — single batched calls
// ============================================================================

#[derive(Default)]
struct CaptureMockState {
    calls: AtomicUsize,
    last_auth: std::sync::Mutex<Option<String>>,
    last_body: std::sync::Mutex<Option<Value>>,
}

#[tokio::test]
async fn inv_jev_4_hermetic_mock_server_batched_launch_spec_and_pr_calls() {
    let state = Arc::new(CaptureMockState::default());

    let app = Router::new()
        .route(
            "/api/alpha/decisions",
            post(
                |State(st): State<Arc<CaptureMockState>>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    st.calls.fetch_add(1, Ordering::SeqCst);
                    let auth = headers
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .map(ToOwned::to_owned);
                    *st.last_auth.lock().unwrap() = auth;
                    *st.last_body.lock().unwrap() = Some(body.clone());

                    let questions = body["questions"].as_object().expect("questions map");
                    if questions.contains_key("workflow_mode") {
                        // t=0 launch response: mix of >=0.80 locked and <0.80 borderline
                        Json(json!({
                            "id": "dec_launch_batched",
                            "model": "typesafe/jev-1.14",
                            "object": "decisions.response",
                            "answers": {
                                "workflow_mode": {
                                    "type": "choice",
                                    "value": "design_iteration",
                                    "probabilities": { "design_iteration": 0.93, "standard": 0.05, "quick_fix": 0.01, "formal": 0.01 }
                                },
                                "needs_scouts": {
                                    "type": "choice",
                                    "value": "yes",
                                    "probabilities": { "yes": 0.88, "no": 0.12 }
                                },
                                "ticket_shape": {
                                    "type": "choice",
                                    "value": "multi_ticket_batch",
                                    "probabilities": { "multi_ticket_batch": 0.84, "single_builder": 0.16 }
                                },
                                "review_gate": {
                                    "type": "choice",
                                    "value": "two_judge_council",
                                    "probabilities": { "two_judge_council": 0.62, "single_cross_family_reviewer": 0.38 }
                                },
                                "needs_formal": {
                                    "type": "choice",
                                    "value": "yes",
                                    "probabilities": { "yes": 0.55, "no": 0.45 }
                                },
                                "needs_visual_critic": {
                                    "type": "choice",
                                    "value": "yes",
                                    "probabilities": { "yes": 0.95, "no": 0.05 }
                                },
                                "needs_verify_pack_extension": {
                                    "type": "choice",
                                    "value": "no",
                                    "probabilities": { "no": 0.82, "yes": 0.18 }
                                },
                                "needs_exploratory_qa": {
                                    "type": "choice",
                                    "value": "yes",
                                    "probabilities": { "yes": 0.81, "no": 0.19 }
                                },
                                "needs_benchmark": {
                                    "type": "choice",
                                    "value": "yes",
                                    "probabilities": { "yes": 0.79, "no": 0.21 }
                                }
                            },
                            "usage": { "prompt_tokens": 210, "completion_tokens": 0, "cost": 0.00027 }
                        }))
                    } else if questions.contains_key("needs_concurrency_barrier") {
                        // t=spec fault-matrix response
                        Json(json!({
                            "id": "dec_spec_batched",
                            "model": "typesafe/jev-1.14",
                            "object": "decisions.response",
                            "answers": {
                                "needs_concurrency_barrier": {
                                    "type": "choice",
                                    "value": "yes",
                                    "probabilities": { "yes": 0.96, "no": 0.04 }
                                },
                                "needs_compound_fault": {
                                    "type": "choice",
                                    "value": "yes",
                                    "probabilities": { "yes": 0.89, "no": 0.11 }
                                },
                                "needs_reopen_persistence": {
                                    "type": "choice",
                                    "value": "no",
                                    "probabilities": { "no": 0.92, "yes": 0.08 }
                                }
                            },
                            "usage": { "prompt_tokens": 180, "completion_tokens": 0, "cost": 0.00021 }
                        }))
                    } else {
                        // t=pr comment triage response
                        Json(json!({
                            "id": "dec_pr_triage",
                            "model": "typesafe/jev-1.14",
                            "object": "decisions.response",
                            "answers": {
                                "pr_comment_disposition": {
                                    "type": "choice",
                                    "value": "actionable_fix",
                                    "probabilities": {
                                        "actionable_fix": 0.94,
                                        "needs_human_answer": 0.03,
                                        "non_blocking_nit": 0.02,
                                        "resolved": 0.01
                                    }
                                }
                            },
                            "usage": { "prompt_tokens": 90, "completion_tokens": 0, "cost": 0.00011 }
                        }))
                    }
                },
            ),
        )
        .with_state(Arc::clone(&state));

    let (endpoint, server_handle) = spawn_mock_server(app).await;
    let policy = JevPolicy::default();
    let client = JevDecisionClient::with_endpoint(
        policy.clone(),
        Some("or-test-key-123".to_owned()),
        endpoint,
    );

    // 1. Single batched t=0 launch call
    let launch_goal = "Redesign the dashboard layout with responsive mobile cards";
    let launch_receipt = client.classify_launch(launch_goal).await;
    assert_eq!(
        state.calls.load(Ordering::SeqCst),
        1,
        "t=0 must be 1 batched HTTP call"
    );
    assert_eq!(
        state.last_auth.lock().unwrap().as_deref(),
        Some("Bearer or-test-key-123")
    );
    let sent_body = state
        .last_body
        .lock()
        .unwrap()
        .clone()
        .expect("captured body");
    assert_eq!(sent_body["model"], json!("typesafe/jev-1.14"));
    let sent_launch_state = sent_body["state"]
        .as_str()
        .expect("t=0 request state must be a string");
    assert!(
        sent_launch_state.contains(launch_goal),
        "t=0 request state must carry the launch goal text; got: {sent_launch_state:?}"
    );
    assert_eq!(
        sent_body["questions"].as_object().expect("questions").len(),
        9
    );

    assert!(!launch_receipt.fallback_used);
    assert_eq!(launch_receipt.id, "dec_launch_batched");
    assert_eq!(launch_receipt.phase, JevPhase::Launch);
    assert_eq!(launch_receipt.answers.len(), 9);
    assert!((launch_receipt.cost_usd - 0.00027).abs() < 1e-9);

    // Verify locked (>= 0.80) vs advisory (< 0.80 -> deterministic default)
    let plan = resolve_launch_plan(
        &LaunchOverrides::default(),
        &DeterministicDiffTriggers::default(),
        Some(&launch_receipt),
        &policy,
    );
    assert_eq!(plan.workflow_mode, WorkflowMode::DesignIteration);
    assert_eq!(plan.workflow_mode_source, DecisionSource::JevLocked);
    assert!(plan.needs_scouts);
    assert_eq!(plan.needs_scouts_source, DecisionSource::JevLocked);
    assert!(plan.multi_ticket_batch);
    assert_eq!(plan.multi_ticket_batch_source, DecisionSource::JevLocked);
    assert!(plan.needs_visual_critic);
    assert_eq!(plan.needs_visual_critic_source, DecisionSource::JevLocked);
    assert!(plan.needs_exploratory_qa);
    assert_eq!(plan.needs_exploratory_qa_source, DecisionSource::JevLocked);

    // Borderline (< 0.80) answers MUST NOT hard-lock; they stay Advisory & fall back to defaults
    assert_eq!(plan.review_gate, ReviewGateMode::SingleCrossFamilyReviewer);
    assert_eq!(
        plan.review_gate_source,
        DecisionSource::DeterministicDefault
    );
    assert!(matches!(
        plan.gated.get("review_gate"),
        Some(JevGatedDecision::Advisory {
            fallback: false,
            ..
        })
    ));
    assert!(!plan.needs_formal);
    assert_eq!(
        plan.needs_formal_source,
        DecisionSource::DeterministicDefault
    );
    assert!(!plan.needs_benchmark);
    assert_eq!(
        plan.needs_benchmark_source,
        DecisionSource::DeterministicDefault
    );
    assert!(matches!(
        plan.gated.get("needs_benchmark"),
        Some(JevGatedDecision::Advisory {
            fallback: false,
            ..
        })
    ));

    // 2. Single batched t=spec call
    let spec_brief = "Implement in-flight cancel with SQLite outbox sync";
    let spec_receipt = client.classify_spec_fault_matrix(spec_brief).await;
    assert_eq!(
        state.calls.load(Ordering::SeqCst),
        2,
        "t=spec must be 1 batched HTTP call"
    );
    let sent_spec_body = state
        .last_body
        .lock()
        .unwrap()
        .clone()
        .expect("captured spec body");
    let sent_spec_state = sent_spec_body["state"]
        .as_str()
        .expect("t=spec request state must be a string");
    assert!(
        sent_spec_state.contains(spec_brief),
        "t=spec request state must carry the brief text; got: {sent_spec_state:?}"
    );
    let sent_spec_keys: BTreeSet<&str> = sent_spec_body["questions"]
        .as_object()
        .expect("t=spec questions object")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        sent_spec_keys,
        BTreeSet::from([
            "needs_concurrency_barrier",
            "needs_compound_fault",
            "needs_reopen_persistence",
        ]),
        "t=spec request must contain exactly the 3 fault-matrix question keys"
    );
    assert!(!spec_receipt.fallback_used);
    assert_eq!(spec_receipt.phase, JevPhase::Spec);
    assert_eq!(spec_receipt.answers.len(), 3);
    assert_eq!(
        spec_receipt.answers["needs_concurrency_barrier"].choice,
        "yes"
    );
    assert!(spec_receipt.answers["needs_concurrency_barrier"].confidence >= 0.80);

    // 3. t=pr comment triage call
    let pr_comment = "Please handle the nil error return in parse_token before merging";
    let pr_receipt = client.classify_pr_comment(pr_comment).await;
    assert_eq!(state.calls.load(Ordering::SeqCst), 3);
    let sent_pr_body = state
        .last_body
        .lock()
        .unwrap()
        .clone()
        .expect("captured pr body");
    let sent_pr_state = sent_pr_body["state"]
        .as_str()
        .expect("t=pr request state must be a string");
    assert!(
        sent_pr_state.contains(pr_comment),
        "t=pr request state must carry the PR comment text; got: {sent_pr_state:?}"
    );
    let sent_pr_keys: BTreeSet<&str> = sent_pr_body["questions"]
        .as_object()
        .expect("t=pr questions object")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        sent_pr_keys,
        BTreeSet::from(["pr_comment_disposition"]),
        "t=pr request must contain only pr_comment_disposition"
    );
    assert!(!pr_receipt.fallback_used);
    assert_eq!(pr_receipt.phase, JevPhase::PrTriage);
    let (disp, gated) = resolve_pr_comment_disposition(Some(&pr_receipt), &policy);
    assert_eq!(disp, Some(PrCommentDisposition::ActionableFix));
    assert!(matches!(gated, JevGatedDecision::Locked { .. }));

    server_handle.abort();
}

// ============================================================================
// INV-JEV-5: Fail-open on missing key / 401 / 429 / 500 / malformed JSON / timeout
//            + zero API key leakage + vault/env helpers
// ============================================================================

#[tokio::test]
async fn inv_jev_5_fail_open_all_failure_modes_and_zero_secret_leakage() {
    let secret_key = "sk-or-v1-super-secret-do-not-leak-9876543210";
    let hit_count = Arc::new(AtomicUsize::new(0));
    let timeout_arrived = Arc::new(Notify::new());
    let timeout_release = Arc::new(Notify::new());

    let app = Router::new()
        .route(
            "/err401",
            post({
                let hits = Arc::clone(&hit_count);
                move |headers: HeaderMap| async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    // Deliberately echo the Authorization header in the error body to test redaction!
                    let echoed = headers
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("none")
                        .to_owned();
                    (
                        StatusCode::UNAUTHORIZED,
                        format!("unauthorized token: {echoed}"),
                    )
                }
            }),
        )
        .route(
            "/err500",
            post({
                let hits = Arc::clone(&hit_count);
                move |headers: HeaderMap| async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    let echoed = headers
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("none")
                        .to_owned();
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("upstream error while using {echoed}"),
                    )
                }
            }),
        )
        .route(
            "/err429",
            post(|| async { (StatusCode::TOO_MANY_REQUESTS, "rate limited") }),
        )
        .route(
            "/malformed",
            post(|| async { (StatusCode::OK, "{not valid json") }),
        )
        .route("/empty_json", post(|| async { (StatusCode::OK, "{}") }))
        .route(
            "/hang",
            post({
                let arrived = Arc::clone(&timeout_arrived);
                let release = Arc::clone(&timeout_release);
                move || async move {
                    arrived.notify_one();
                    let _ = tokio::time::timeout(Duration::from_secs(5), release.notified()).await;
                    (StatusCode::OK, "{}")
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fail-open mock");
    let addr = listener.local_addr().expect("local addr");
    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let base = format!("http://{addr}");

    let assert_fail_open_no_leak =
        |client: &JevDecisionClient, receipt: &JevDecisionReceipt, label: &str| {
            assert!(
                receipt.fallback_used,
                "{label}: must fail open with fallback_used == true"
            );
            let debug_client = format!("{client:?}");
            assert!(
                !debug_client.contains(secret_key),
                "{label}: Debug output of client leaked secret key"
            );
            let serialized = serde_json::to_string(receipt).expect("serialize receipt");
            assert!(
                !serialized.contains(secret_key),
                "{label}: serialized receipt leaked secret key: {serialized}"
            );
            if let Some(reason) = &receipt.fallback_reason {
                assert!(
                    !reason.contains(secret_key),
                    "{label}: fallback_reason leaked secret key: {reason}"
                );
            }
            // Fallback receipt must produce safe deterministic defaults without blocking launch
            let plan = resolve_launch_plan(
                &LaunchOverrides::default(),
                &DeterministicDiffTriggers::default(),
                Some(receipt),
                client.policy(),
            );
            assert_eq!(plan.workflow_mode, WorkflowMode::Standard);
            assert_eq!(plan.proof_tier, ProofTier::Standard);
            assert!(!plan.needs_formal);
            assert!(!plan.needs_benchmark);
        };

    // 1. Missing API key (None and whitespace) -> 0 network requests
    let no_key_client =
        JevDecisionClient::with_endpoint(JevPolicy::default(), None, format!("{base}/err500"));
    let r_missing = no_key_client.classify_launch("test goal").await;
    assert_fail_open_no_leak(&no_key_client, &r_missing, "missing_key");
    assert_eq!(
        hit_count.load(Ordering::SeqCst),
        0,
        "missing key must not make HTTP calls"
    );

    let blank_key_client = JevDecisionClient::with_endpoint(
        JevPolicy::default(),
        Some("   \t\n ".to_owned()),
        format!("{base}/err500"),
    );
    let r_blank = blank_key_client.classify_launch("test goal").await;
    assert_fail_open_no_leak(&blank_key_client, &r_blank, "blank_key");
    assert_eq!(hit_count.load(Ordering::SeqCst), 0);

    // 2. Disabled policy -> 0 network requests
    let disabled_policy = JevPolicy {
        enabled: false,
        ..JevPolicy::default()
    };
    let disabled_client = JevDecisionClient::with_endpoint(
        disabled_policy,
        Some(secret_key.to_owned()),
        format!("{base}/err500"),
    );
    let r_disabled = disabled_client.classify_launch("test goal").await;
    assert_fail_open_no_leak(&disabled_client, &r_disabled, "disabled_policy");
    assert_eq!(hit_count.load(Ordering::SeqCst), 0);

    // 3. HTTP 401, 429, 500, malformed JSON, empty JSON
    for (route, label) in [
        ("/err401", "http_401"),
        ("/err429", "http_429"),
        ("/err500", "http_500"),
        ("/malformed", "malformed_json"),
        ("/empty_json", "empty_json"),
    ] {
        let client = JevDecisionClient::with_endpoint(
            JevPolicy::default(),
            Some(secret_key.to_owned()),
            format!("{base}{route}"),
        );
        let receipt = client.classify_launch("test goal").await;
        assert_fail_open_no_leak(&client, &receipt, label);
    }

    // 4. Timeout (> timeout_ms) using Notify gate + outer bound <= 1200ms (well under the 3000ms
    //    default so a client ignoring policy.timeout_ms fails fast).
    let fast_timeout_policy = JevPolicy {
        timeout_ms: 120,
        ..JevPolicy::default()
    };
    let timeout_client = JevDecisionClient::with_endpoint(
        fast_timeout_policy,
        Some(secret_key.to_owned()),
        format!("{base}/hang"),
    );
    let receipt_timeout = tokio::time::timeout(
        Duration::from_millis(1_200),
        timeout_client.classify_launch("test timeout"),
    )
    .await
    .expect(
        "timeout client must honour policy.timeout_ms (120ms) and fail open well within 1200ms",
    );
    timeout_release.notify_waiters();
    assert_fail_open_no_leak(&timeout_client, &receipt_timeout, "timeout");

    server_handle.abort();

    // 5. Vault resolution & SWARM_JEV env parsing
    let tmp_hub = TempDir::new().expect("temp hub");
    set_secret(tmp_hub.path(), "OPENROUTER_API_KEY", secret_key).expect("store vault secret");
    assert_eq!(
        resolve_openrouter_api_key(tmp_hub.path()).as_deref(),
        Some(secret_key)
    );

    assert_eq!(parse_swarm_jev_env(Some("false")), Some(false));
    assert_eq!(parse_swarm_jev_env(Some("0")), Some(false));
    assert_eq!(parse_swarm_jev_env(Some("off")), Some(false));
    assert_eq!(parse_swarm_jev_env(Some("no")), Some(false));
    assert_eq!(parse_swarm_jev_env(Some("FALSE")), Some(false));
    assert_eq!(parse_swarm_jev_env(Some("true")), Some(true));
    assert_eq!(parse_swarm_jev_env(Some("1")), Some(true));
    assert_eq!(parse_swarm_jev_env(Some("on")), Some(true));
    assert_eq!(parse_swarm_jev_env(Some("yes")), Some(true));
    assert_eq!(parse_swarm_jev_env(None), None);
    assert_eq!(parse_swarm_jev_env(Some("  ")), None);
}

// ============================================================================
// INV-JEV-6: run.db receipt persistence across cold broker reopen + surfacing
// ============================================================================

#[tokio::test]
async fn inv_jev_6_run_db_receipt_persistence_across_reopen_and_surfacing() {
    let tmp = TempDir::new().expect("temp workspace");
    let repo_dir = tmp.path().join("repo");
    let run_dir = tmp.path().join("run");
    std::fs::create_dir_all(&repo_dir).expect("mkdir repo");
    std::fs::create_dir_all(&run_dir).expect("mkdir run");
    init_temp_git_repo(&repo_dir);

    let launch_receipt = JevDecisionReceipt {
        id: "dec_persist_launch".to_owned(),
        model: DEFAULT_JEV_MODEL.to_owned(),
        phase: JevPhase::Launch,
        answers: BTreeMap::from([
            ("workflow_mode".to_owned(), make_answer("standard", 0.91)),
            ("needs_scouts".to_owned(), make_answer("yes", 0.86)),
            ("needs_benchmark".to_owned(), make_answer("yes", 0.61)),
        ]),
        latency_ms: 280,
        cost_usd: 0.00027,
        fallback_used: false,
        fallback_reason: None,
    };

    let spec_receipt = JevDecisionReceipt {
        id: "dec_persist_spec".to_owned(),
        model: DEFAULT_JEV_MODEL.to_owned(),
        phase: JevPhase::Spec,
        answers: BTreeMap::from([
            (
                "needs_concurrency_barrier".to_owned(),
                make_answer("yes", 0.95),
            ),
            ("needs_compound_fault".to_owned(), make_answer("yes", 0.88)),
            (
                "needs_reopen_persistence".to_owned(),
                make_answer("yes", 0.92),
            ),
        ]),
        latency_ms: 215,
        cost_usd: 0.00019,
        fallback_used: false,
        fallback_reason: None,
    };

    // Session 1: persist both t=0 and t=spec receipts into run.db, then drop broker completely
    let coord_token = {
        let (broker, tok) = SwarmBroker::open_with_models_config(
            repo_dir.clone(),
            run_dir.clone(),
            ModelsConfig::default(),
        )
        .expect("open broker 1");
        assert!(
            broker.get_jev_receipts().expect("initial empty").is_empty(),
            "fresh run.db should have zero Jev receipts"
        );
        broker
            .append_jev_receipt(&launch_receipt)
            .expect("append launch receipt");
        broker
            .append_jev_receipt(&spec_receipt)
            .expect("append spec receipt");
        tok
    };

    // Session 2: cold reopen from the same run.db
    let (reopened, reopened_tok) = SwarmBroker::open_with_models_config(
        repo_dir.clone(),
        run_dir.clone(),
        ModelsConfig::default(),
    )
    .expect("reopen broker 2");
    let token = if reopened_tok.is_empty() {
        coord_token
    } else {
        reopened_tok
    };

    let loaded = reopened
        .get_jev_receipts()
        .expect("load persisted receipts");
    assert_eq!(loaded.len(), 2, "both t=0 and t=spec receipts must persist");
    assert_eq!(loaded[0], launch_receipt);
    assert_eq!(loaded[1], spec_receipt);

    // Surface in plan.json (construct SwarmPlan via JSON so builder adding optional fields compiles)
    let plan: SwarmPlan = serde_json::from_value(json!({
        "goal": { "title": "Jev persistence check", "line": "Verify plan.json surfaces Jev" },
        "tasks": {},
        "threads": []
    }))
    .expect("construct SwarmPlan");
    reopened
        .set_plan(&MemberName::coordinator(), plan)
        .expect("set_plan");
    let plan_raw = std::fs::read_to_string(run_dir.join("plan.json")).expect("read plan.json");
    let plan_json: Value = serde_json::from_str(&plan_raw).expect("parse plan.json");
    assert!(
        plan_json.get("jev").is_some_and(|v| !v.is_null()),
        "plan.json must surface Jev decisions/receipts cleanly; got: {plan_json}"
    );
    let plan_jev_text = serde_json::to_string(&plan_json["jev"]).expect("serialize plan jev");
    assert!(
        plan_jev_text.contains("dec_persist_launch") && plan_jev_text.contains("dec_persist_spec"),
        "plan.json 'jev' must include both persisted receipt IDs (not an empty object); got: {plan_jev_text}"
    );

    // Surface in verify{action:"status"}
    let status = call_mcp_verify_status(Arc::new(reopened), &token).await;
    assert!(
        status.get("jev").is_some_and(|v| !v.is_null()),
        "verify status must expose 'jev' summary; got: {status}"
    );
    let jev_section = &status["jev"];
    let jev_text = serde_json::to_string(jev_section).expect("serialize jev status");
    assert!(
        jev_text.contains("dec_persist_launch") && jev_text.contains("dec_persist_spec"),
        "verify status 'jev' must include both persisted receipts; got: {jev_text}"
    );

    // Adapter application test: applying ResolvedLaunchPlan persists proof_tier, workflow_mode,
    // and benchmark_required into run.db across a cold reopen.
    let run_dir_apply = tmp.path().join("run_apply");
    std::fs::create_dir_all(&run_dir_apply).expect("mkdir run_apply");
    let applied_plan = resolve_launch_plan(
        &LaunchOverrides {
            proof_tier: Some(ProofTier::Formal),
            workflow_mode: Some(WorkflowMode::DesignIteration),
            benchmark: Some(true),
            ..LaunchOverrides::default()
        },
        &DeterministicDiffTriggers::default(),
        None,
        &JevPolicy::default(),
    );
    {
        let (broker, _tok) = SwarmBroker::open_with_models_config(
            repo_dir.clone(),
            run_dir_apply.clone(),
            ModelsConfig::default(),
        )
        .expect("open broker apply 1");
        apply_launch_plan(&broker, &applied_plan).expect("apply_launch_plan");
    }
    let (reopened_apply, _tok) = SwarmBroker::open_with_models_config(
        repo_dir.clone(),
        run_dir_apply.clone(),
        ModelsConfig::default(),
    )
    .expect("reopen broker apply 2");
    assert_eq!(
        reopened_apply.get_proof_tier().expect("get proof_tier"),
        ProofTier::Formal
    );
    assert_eq!(
        reopened_apply
            .get_workflow_mode()
            .expect("get workflow_mode"),
        WorkflowMode::DesignIteration
    );
    assert!(
        reopened_apply
            .get_benchmark_required()
            .expect("get benchmark_required")
    );
}

// ============================================================================
// INV-JEV-7: Strict override precedence (unit + seeded proptest + .swarm.toml + CLI)
// ============================================================================

#[test]
fn inv_jev_7_strict_override_precedence_unit_both_directions_and_toml_and_cli() {
    let policy = JevPolicy::default();

    // Contradictory Jev receipt where every single answer is confidence == 1.00
    let jev_all_off = make_receipt(
        JevPhase::Launch,
        BTreeMap::from([
            ("workflow_mode".to_owned(), make_answer("quick_fix", 1.00)),
            ("needs_scouts".to_owned(), make_answer("no", 1.00)),
            (
                "ticket_shape".to_owned(),
                make_answer("single_builder", 1.00),
            ),
            (
                "review_gate".to_owned(),
                make_answer("single_cross_family_reviewer", 1.00),
            ),
            ("needs_formal".to_owned(), make_answer("no", 1.00)),
            ("needs_visual_critic".to_owned(), make_answer("no", 1.00)),
            (
                "needs_verify_pack_extension".to_owned(),
                make_answer("no", 1.00),
            ),
            ("needs_exploratory_qa".to_owned(), make_answer("no", 1.00)),
            ("needs_benchmark".to_owned(), make_answer("no", 1.00)),
        ]),
        false,
    );

    let jev_all_on = make_receipt(
        JevPhase::Launch,
        BTreeMap::from([
            ("workflow_mode".to_owned(), make_answer("formal", 1.00)),
            ("needs_scouts".to_owned(), make_answer("yes", 1.00)),
            (
                "ticket_shape".to_owned(),
                make_answer("multi_ticket_batch", 1.00),
            ),
            (
                "review_gate".to_owned(),
                make_answer("two_judge_council", 1.00),
            ),
            ("needs_formal".to_owned(), make_answer("yes", 1.00)),
            ("needs_visual_critic".to_owned(), make_answer("yes", 1.00)),
            (
                "needs_verify_pack_extension".to_owned(),
                make_answer("yes", 1.00),
            ),
            ("needs_exploratory_qa".to_owned(), make_answer("yes", 1.00)),
            ("needs_benchmark".to_owned(), make_answer("yes", 1.00)),
        ]),
        false,
    );

    // Direction A (Force-ON): explicit user overrides ALWAYS beat Jev "no @ 1.00"
    let force_on = LaunchOverrides {
        proof_tier: Some(ProofTier::Formal),
        workflow_mode: Some(WorkflowMode::DesignIteration),
        benchmark: Some(true),
        council: Some(true),
        no_jev: false,
        needs_scouts: Some(true),
        needs_visual_critic: Some(true),
        needs_verify_pack_extension: Some(true),
        needs_exploratory_qa: Some(true),
        ..LaunchOverrides::default()
    };
    let resolved_on = resolve_launch_plan(
        &force_on,
        &DeterministicDiffTriggers::default(),
        Some(&jev_all_off),
        &policy,
    );
    assert_eq!(resolved_on.proof_tier, ProofTier::Formal);
    assert_eq!(
        resolved_on.proof_tier_source,
        DecisionSource::ExplicitOverride
    );
    assert!(resolved_on.needs_formal);
    assert_eq!(
        resolved_on.needs_formal_source,
        DecisionSource::ExplicitOverride
    );
    assert_eq!(resolved_on.workflow_mode, WorkflowMode::DesignIteration);
    assert_eq!(
        resolved_on.workflow_mode_source,
        DecisionSource::ExplicitOverride
    );
    assert!(resolved_on.needs_benchmark);
    assert_eq!(
        resolved_on.needs_benchmark_source,
        DecisionSource::ExplicitOverride
    );
    assert_eq!(resolved_on.review_gate, ReviewGateMode::TwoJudgeCouncil);
    assert_eq!(
        resolved_on.review_gate_source,
        DecisionSource::ExplicitOverride
    );
    assert!(resolved_on.needs_scouts);
    assert!(resolved_on.needs_visual_critic);
    assert!(resolved_on.needs_verify_pack_extension);
    assert!(resolved_on.needs_exploratory_qa);

    // Direction B (Force-OFF): explicit user opt-outs ALWAYS beat Jev "yes @ 1.00"
    let force_off = LaunchOverrides {
        proof_tier: Some(ProofTier::Fast),
        workflow_mode: Some(WorkflowMode::QuickFix),
        benchmark: Some(false),
        council: Some(false),
        no_jev: false,
        needs_scouts: Some(false),
        needs_visual_critic: Some(false),
        needs_verify_pack_extension: Some(false),
        needs_exploratory_qa: Some(false),
        ..LaunchOverrides::default()
    };
    let resolved_off = resolve_launch_plan(
        &force_off,
        &DeterministicDiffTriggers::default(),
        Some(&jev_all_on),
        &policy,
    );
    assert_eq!(resolved_off.proof_tier, ProofTier::Fast);
    assert_eq!(
        resolved_off.proof_tier_source,
        DecisionSource::ExplicitOverride
    );
    assert!(!resolved_off.needs_formal);
    assert_eq!(
        resolved_off.needs_formal_source,
        DecisionSource::ExplicitOverride
    );
    assert_eq!(resolved_off.workflow_mode, WorkflowMode::QuickFix);
    assert_eq!(
        resolved_off.workflow_mode_source,
        DecisionSource::ExplicitOverride
    );
    assert!(!resolved_off.needs_benchmark);
    assert_eq!(
        resolved_off.needs_benchmark_source,
        DecisionSource::ExplicitOverride
    );
    assert_eq!(
        resolved_off.review_gate,
        ReviewGateMode::SingleCrossFamilyReviewer
    );
    assert_eq!(
        resolved_off.review_gate_source,
        DecisionSource::ExplicitOverride
    );
    assert!(!resolved_off.needs_scouts);
    assert!(!resolved_off.needs_visual_critic);
    assert!(!resolved_off.needs_verify_pack_extension);
    assert!(!resolved_off.needs_exploratory_qa);

    // --no-jev ignores all Jev 1.00 decisions while keeping defaults (and explicit overrides/diff triggers)
    let no_jev_resolved = resolve_launch_plan(
        &LaunchOverrides {
            no_jev: true,
            ..LaunchOverrides::default()
        },
        &DeterministicDiffTriggers::default(),
        Some(&jev_all_on),
        &policy,
    );
    assert_eq!(no_jev_resolved.proof_tier, ProofTier::Standard);
    assert_eq!(
        no_jev_resolved.proof_tier_source,
        DecisionSource::DeterministicDefault
    );
    assert!(!no_jev_resolved.needs_formal);
    assert!(!no_jev_resolved.needs_benchmark);
    assert_eq!(
        no_jev_resolved.review_gate,
        ReviewGateMode::SingleCrossFamilyReviewer
    );
    assert!(!no_jev_resolved.needs_scouts);
    assert!(!no_jev_resolved.multi_ticket_batch);

    // Deterministic diff triggers (.swarm/formal/** and .swarm/bench/**) ALWAYS beat Jev "no @ 1.00"
    let diff_resolved = resolve_launch_plan(
        &LaunchOverrides::default(),
        &DeterministicDiffTriggers {
            formal_files_changed: true,
            bench_files_changed: true,
        },
        Some(&jev_all_off),
        &policy,
    );
    assert!(diff_resolved.needs_formal);
    assert_eq!(diff_resolved.proof_tier, ProofTier::Formal);
    assert_eq!(
        diff_resolved.needs_formal_source,
        DecisionSource::DeterministicDiffTrigger
    );
    assert!(diff_resolved.needs_benchmark);
    assert_eq!(
        diff_resolved.needs_benchmark_source,
        DecisionSource::DeterministicDiffTrigger
    );

    // Pinned override vs diff-trigger conflict: touching .swarm/formal/** or .swarm/bench/**
    // ALWAYS keeps needs_formal=true / needs_benchmark=true (source=DeterministicDiffTrigger)
    // matching the completion gate, even if an explicit override sets proof_tier=Fast or benchmark=false.
    let diff_vs_override = resolve_launch_plan(
        &LaunchOverrides {
            proof_tier: Some(ProofTier::Fast),
            benchmark: Some(false),
            ..LaunchOverrides::default()
        },
        &DeterministicDiffTriggers {
            formal_files_changed: true,
            bench_files_changed: true,
        },
        Some(&jev_all_off),
        &policy,
    );
    assert_eq!(diff_vs_override.proof_tier, ProofTier::Fast);
    assert_eq!(
        diff_vs_override.proof_tier_source,
        DecisionSource::ExplicitOverride
    );
    assert!(diff_vs_override.needs_formal);
    assert_eq!(
        diff_vs_override.needs_formal_source,
        DecisionSource::DeterministicDiffTrigger
    );
    assert!(diff_vs_override.needs_benchmark);
    assert_eq!(
        diff_vs_override.needs_benchmark_source,
        DecisionSource::DeterministicDiffTrigger
    );

    // .swarm.toml explicit vs omitted settings
    let (p_empty, ov_empty) =
        parse_swarm_toml_jev_config("[project]\nname = \"demo\"\n").expect("parse minimal toml");
    assert!(p_empty.enabled);
    assert_eq!(ov_empty.proof_tier, None);
    assert_eq!(ov_empty.benchmark, None);
    assert!(!ov_empty.no_jev);

    let (p_formal, ov_formal) =
        parse_swarm_toml_jev_config("[project]\nproof_tier = \"formal\"\nbenchmarks = true\n")
            .expect("parse formal+bench toml");
    assert_eq!(ov_formal.proof_tier, Some(ProofTier::Formal));
    assert_eq!(ov_formal.benchmark, Some(true));
    let res_toml_on = resolve_launch_plan(
        &ov_formal,
        &DeterministicDiffTriggers::default(),
        Some(&jev_all_off),
        &p_formal,
    );
    assert_eq!(res_toml_on.proof_tier, ProofTier::Formal);
    assert!(res_toml_on.needs_formal);
    assert!(res_toml_on.needs_benchmark);

    let (p_off, ov_off) = parse_swarm_toml_jev_config(
        "[project]\nproof_tier = \"fast\"\nbenchmarks = false\n\n[jev]\nenabled = false\n",
    )
    .expect("parse fast+no-bench+jev-disabled toml");
    assert!(!p_off.enabled);
    assert!(ov_off.no_jev);
    assert_eq!(ov_off.proof_tier, Some(ProofTier::Fast));
    assert_eq!(ov_off.benchmark, Some(false));
    let res_toml_off = resolve_launch_plan(
        &ov_off,
        &DeterministicDiffTriggers::default(),
        Some(&jev_all_on),
        &p_off,
    );
    assert_eq!(res_toml_off.proof_tier, ProofTier::Fast);
    assert!(!res_toml_off.needs_formal);
    assert!(!res_toml_off.needs_benchmark);

    // CLI flag surface + mapping to LaunchOverrides contract
    let cli_default =
        Cli::try_parse_from(["swarm-runner", "run", "ship feature"]).expect("parse bare run");
    let ov_default = launch_overrides_from_cli(&cli_default).expect("map bare run");
    assert_eq!(ov_default, LaunchOverrides::default());

    let cli_no_jev = Cli::try_parse_from(["swarm-runner", "run", "ship feature", "--no-jev"])
        .expect("CLI must accept --no-jev on `run`");
    let ov_no_jev = launch_overrides_from_cli(&cli_no_jev).expect("map --no-jev");
    assert!(ov_no_jev.no_jev);
    assert_eq!(ov_no_jev.proof_tier, None);
    assert_eq!(ov_no_jev.benchmark, None);
    assert_eq!(ov_no_jev.council, None);

    let cli_on = Cli::try_parse_from([
        "swarm-runner",
        "run",
        "ship feature",
        "--benchmark",
        "--council",
        "--proof-tier",
        "formal",
    ])
    .expect("CLI must accept --benchmark, --council, and --proof-tier on `run`");
    let ov_cli_on = launch_overrides_from_cli(&cli_on).expect("map force-on flags");
    assert!(!ov_cli_on.no_jev);
    assert_eq!(ov_cli_on.benchmark, Some(true));
    assert_eq!(ov_cli_on.council, Some(true));
    assert_eq!(ov_cli_on.proof_tier, Some(ProofTier::Formal));

    let cli_off = Cli::try_parse_from([
        "swarm-runner",
        "run",
        "ship feature",
        "--no-council",
        "--proof-tier",
        "fast",
    ])
    .expect("CLI must accept --no-council and --proof-tier fast on `run`");
    let ov_cli_off = launch_overrides_from_cli(&cli_off).expect("map force-off flags");
    assert_eq!(ov_cli_off.council, Some(false));
    assert_eq!(ov_cli_off.proof_tier, Some(ProofTier::Fast));
    assert_eq!(ov_cli_off.benchmark, None);

    let cli_bad_tier = Cli::try_parse_from([
        "swarm-runner",
        "run",
        "ship feature",
        "--proof-tier",
        "nonexistent",
    ])
    .expect("clap parses string before domain validation");
    assert!(
        launch_overrides_from_cli(&cli_bad_tier).is_err(),
        "invalid --proof-tier must return typed error"
    );

    assert!(
        Cli::try_parse_from([
            "swarm-runner",
            "run",
            "ship feature",
            "--council",
            "--no-council",
        ])
        .is_err(),
        "CLI must reject conflicting --council and --no-council together"
    );
}

fn arb_opt_proof_tier() -> impl Strategy<Value = Option<ProofTier>> {
    prop_oneof![
        Just(None),
        Just(Some(ProofTier::Fast)),
        Just(Some(ProofTier::Standard)),
        Just(Some(ProofTier::Formal)),
    ]
}

fn arb_opt_workflow_mode() -> impl Strategy<Value = Option<WorkflowMode>> {
    prop_oneof![
        Just(None),
        Just(Some(WorkflowMode::Standard)),
        Just(Some(WorkflowMode::DesignIteration)),
        Just(Some(WorkflowMode::QuickFix)),
    ]
}

fn arb_jev_workflow_choice() -> impl Strategy<Value = &'static str> {
    prop_oneof![
        Just("quick_fix"),
        Just("standard"),
        Just("design_iteration"),
        Just("formal"),
    ]
}

fn arb_yes_no() -> impl Strategy<Value = &'static str> {
    prop_oneof![Just("yes"), Just("no")]
}

fn arb_review_choice() -> impl Strategy<Value = &'static str> {
    prop_oneof![
        Just("single_cross_family_reviewer"),
        Just("two_judge_council"),
    ]
}

proptest! {
    #![proptest_config(fixed_proptest_config())]

    #[test]
    fn inv_jev_7_proptest_override_precedence_all_directions(
        ov_tier in arb_opt_proof_tier(),
        ov_mode in arb_opt_workflow_mode(),
        ov_bench in any::<Option<bool>>(),
        ov_council in any::<Option<bool>>(),
        no_jev in any::<bool>(),
        policy_enabled in any::<bool>(),
        formal_diff in any::<bool>(),
        bench_diff in any::<bool>(),
        jev_mode in arb_jev_workflow_choice(),
        jev_formal in arb_yes_no(),
        jev_bench in arb_yes_no(),
        jev_review in arb_review_choice(),
        jev_scouts in arb_yes_no(),
        jev_conf in 0.0f64..=1.0f64,
        fallback_used in any::<bool>(),
    ) {
        let overrides = LaunchOverrides {
            proof_tier: ov_tier,
            workflow_mode: ov_mode,
            benchmark: ov_bench,
            council: ov_council,
            no_jev,
            ..LaunchOverrides::default()
        };
        let diff_triggers = DeterministicDiffTriggers {
            formal_files_changed: formal_diff,
            bench_files_changed: bench_diff,
        };
        let policy = JevPolicy {
            enabled: policy_enabled,
            ..JevPolicy::default()
        };
        let receipt = make_receipt(
            JevPhase::Launch,
            BTreeMap::from([
                ("workflow_mode".to_owned(), make_answer(jev_mode, jev_conf)),
                ("needs_formal".to_owned(), make_answer(jev_formal, jev_conf)),
                ("needs_benchmark".to_owned(), make_answer(jev_bench, jev_conf)),
                ("review_gate".to_owned(), make_answer(jev_review, jev_conf)),
                ("needs_scouts".to_owned(), make_answer(jev_scouts, jev_conf)),
            ]),
            fallback_used,
        );

        let plan = resolve_launch_plan(&overrides, &diff_triggers, Some(&receipt), &policy);
        let jev_active = !no_jev && policy_enabled && !fallback_used && jev_conf >= policy.confidence_threshold;

        // Rule: when Jev is disabled or opted out or fallback or below threshold, Jev NEVER locks any field
        if !jev_active {
            prop_assert_ne!(plan.workflow_mode_source, DecisionSource::JevLocked);
            prop_assert_ne!(plan.proof_tier_source, DecisionSource::JevLocked);
            prop_assert_ne!(plan.needs_formal_source, DecisionSource::JevLocked);
            prop_assert_ne!(plan.needs_benchmark_source, DecisionSource::JevLocked);
            prop_assert_ne!(plan.review_gate_source, DecisionSource::JevLocked);
            prop_assert_ne!(plan.needs_scouts_source, DecisionSource::JevLocked);
        }

        // workflow_mode precedence (explicit override > Jev locked > deterministic default)
        // Note: Jev workflow_mode="formal" maps to WorkflowMode::Standard (+ ProofTier::Formal when unoverridden).
        if let Some(m) = ov_mode {
            prop_assert_eq!(plan.workflow_mode, m);
            prop_assert_eq!(plan.workflow_mode_source, DecisionSource::ExplicitOverride);
        } else if jev_active {
            let expected_mode = match jev_mode {
                "quick_fix" => WorkflowMode::QuickFix,
                "design_iteration" => WorkflowMode::DesignIteration,
                _ => WorkflowMode::Standard,
            };
            prop_assert_eq!(plan.workflow_mode, expected_mode);
            prop_assert_eq!(plan.workflow_mode_source, DecisionSource::JevLocked);
        } else {
            prop_assert_eq!(plan.workflow_mode, WorkflowMode::Standard);
            prop_assert_eq!(plan.workflow_mode_source, DecisionSource::DeterministicDefault);
        }

        // Explicit council override ALWAYS wins in both directions
        if let Some(c) = ov_council {
            let expected = if c {
                ReviewGateMode::TwoJudgeCouncil
            } else {
                ReviewGateMode::SingleCrossFamilyReviewer
            };
            prop_assert_eq!(plan.review_gate, expected);
            prop_assert_eq!(plan.review_gate_source, DecisionSource::ExplicitOverride);
        } else if jev_active {
            let expected = if jev_review == "two_judge_council" {
                ReviewGateMode::TwoJudgeCouncil
            } else {
                ReviewGateMode::SingleCrossFamilyReviewer
            };
            prop_assert_eq!(plan.review_gate, expected);
            prop_assert_eq!(plan.review_gate_source, DecisionSource::JevLocked);
        } else {
            prop_assert_eq!(plan.review_gate, ReviewGateMode::SingleCrossFamilyReviewer);
            prop_assert_eq!(plan.review_gate_source, DecisionSource::DeterministicDefault);
        }

        // proof_tier precedence: ExplicitOverride > DeterministicDiffTrigger > JevLocked > DeterministicDefault
        if let Some(tier) = ov_tier {
            prop_assert_eq!(plan.proof_tier, tier);
            prop_assert_eq!(plan.proof_tier_source, DecisionSource::ExplicitOverride);
        } else if formal_diff {
            prop_assert_eq!(plan.proof_tier, ProofTier::Formal);
            prop_assert_eq!(plan.proof_tier_source, DecisionSource::DeterministicDiffTrigger);
        } else if jev_active && (jev_formal == "yes" || jev_mode == "formal") {
            prop_assert_eq!(plan.proof_tier, ProofTier::Formal);
            prop_assert_eq!(plan.proof_tier_source, DecisionSource::JevLocked);
        } else {
            prop_assert_eq!(plan.proof_tier, ProofTier::Standard);
            prop_assert_eq!(plan.proof_tier_source, DecisionSource::DeterministicDefault);
        }

        // needs_formal precedence (pinned conflict): DeterministicDiffTrigger unconditionally stays ON
        // to match the completion gate, even if proof_tier override is Fast/Standard.
        if formal_diff {
            prop_assert!(plan.needs_formal);
            prop_assert_eq!(plan.needs_formal_source, DecisionSource::DeterministicDiffTrigger);
        } else if let Some(tier) = ov_tier {
            prop_assert_eq!(plan.needs_formal, tier == ProofTier::Formal);
            prop_assert_eq!(plan.needs_formal_source, DecisionSource::ExplicitOverride);
        } else if jev_active && (jev_formal == "yes" || jev_mode == "formal") {
            prop_assert!(plan.needs_formal);
            prop_assert_eq!(plan.needs_formal_source, DecisionSource::JevLocked);
        } else {
            prop_assert!(!plan.needs_formal);
            prop_assert_eq!(plan.needs_formal_source, DecisionSource::DeterministicDefault);
        }

        // needs_benchmark precedence (pinned conflict): DeterministicDiffTrigger unconditionally stays ON
        // to match the completion gate, even if benchmark override is Some(false).
        if bench_diff {
            prop_assert!(plan.needs_benchmark);
            prop_assert_eq!(
                plan.needs_benchmark_source,
                DecisionSource::DeterministicDiffTrigger
            );
        } else if let Some(b) = ov_bench {
            prop_assert_eq!(plan.needs_benchmark, b);
            prop_assert_eq!(plan.needs_benchmark_source, DecisionSource::ExplicitOverride);
        } else if jev_active {
            prop_assert_eq!(plan.needs_benchmark, jev_bench == "yes");
            prop_assert_eq!(plan.needs_benchmark_source, DecisionSource::JevLocked);
        } else {
            prop_assert!(!plan.needs_benchmark);
            prop_assert_eq!(plan.needs_benchmark_source, DecisionSource::DeterministicDefault);
        }

        // Scouts auto field: locks on Jev when active, otherwise deterministic default (false)
        if jev_active {
            prop_assert_eq!(plan.needs_scouts, jev_scouts == "yes");
            prop_assert_eq!(plan.needs_scouts_source, DecisionSource::JevLocked);
        } else {
            prop_assert!(!plan.needs_scouts);
            prop_assert_eq!(plan.needs_scouts_source, DecisionSource::DeterministicDefault);
        }
    }
}
