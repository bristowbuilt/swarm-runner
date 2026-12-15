//! PDD Specification for Ticket T1 (`feat-c2-council-engine`):
//! 2-Judge Blind Whole-Run Council Engine & Surgical Remediation Gate.
//!
//! Invariants:
//! - INV-C2-1: Hard council panel cap of `2` distinct flagship model families (rejects `> 2`,
//!   same-family explicit pairs, and unbounded fix rounds), `[council]` TOML config round-trip,
//!   C0-respecting trigger precedence (`--council` / `--no-council` / single-ticket vs multi-ticket
//!   / hardened tier), and honest missing-provider handling (fail loudly on explicit `--council`,
//!   escalate cleanly on auto-trigger with 1 family; never silently substitute unavailable providers).
//! - INV-C2-2: Hard structural blinding — Stage 1 snapshot physically excludes `.swarm/` even when
//!   tracked or untracked in the repo, pure path guard rejects `.swarm/**` variants, and broker MCP
//!   exposes typed `council_submit` while blocking board-history reads for council judge roles.
//! - INV-C2-3: 4-tier rubric resolver precedence (`council.rubric_path` -> `.swarm/council-rubric.md`
//!   -> `docs/BAKEOFF-RUBRIC.md` -> built-in 100-pt 7-category default) with mandatory Rule 5
//!   (Baseline-Delta & Spec-Conflict Rule) always enforced and idempotent.
//! - INV-C2-4: Stage 3 anonymizer sanitizer/validator rejects model/provider names, `swarm-runner`,
//!   and agent role labels (`@builder`, `@coordinator`, `@reviewer`, etc.) while accepting objective
//!   `file:line` citations.
//! - INV-C2-5: End-to-end 3-stage surgical state machine & completion gate integration:
//!   clean pass -> `[done]`; `BASELINE_PROVEN` -> withdrawn without Stage 3 -> `[done]`;
//!   `APPEAL_DEFENSIBLE` -> Stage 3 sent ONLY to raising judge (`uphold` -> `[done]`, `dismiss` ->
//!   bounded Fix Round 1 -> narrow `fix_verify` `resolved` -> `[done]`, `still_open` -> `EscalateToOwner`
//!   with zero infinite loops).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::float_cmp,
    clippy::similar_names,
    reason = "PDD specification test suite"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

use swarm_runner::adapters::broker::{AddWorkerParams, SwarmBroker};
use swarm_runner::adapters::config::{load_effective_models_config, save_global_models_config};
use swarm_runner::adapters::council::materialize_blind_snapshot;
use swarm_runner::adapters::mcp::build_mcp_router;
use swarm_runner::adapters::packs_loader::resolve_council_rubric;
use swarm_runner::core::check_mode::CheckMode;
use swarm_runner::core::completion::{
    CompletionGateContext, ProofDetail, ProofKind, ProofRecord, SafetyProof, VerificationLedger,
    evaluate_completion_gate,
};
use swarm_runner::core::council::{
    AppealBullet, AppealDecision, AppealRuling, AppealSubmission, CouncilConfig, CouncilFinding,
    CouncilGateDecision, CouncilJudgeSpec, CouncilPanelSelection, CouncilState,
    CouncilTriggerDecision, CouncilTriggerInput, CouncilVerdict, DEFAULT_COUNCIL_RUBRIC_CATEGORIES,
    DEFAULT_MAX_FIX_ROUNDS, DEFAULT_RUBRIC_MAX_SCORE, FindingSeverity, FixVerifyItem,
    FixVerifyStatus, FixVerifySubmission, HARD_MAX_FIX_ROUNDS, JudgeSubmission, MAX_COUNCIL_JUDGES,
    RubricSource, Rule5Tag, TraceAuditSubmission, TriageDisposition, TriageEntry,
    check_council_judge_mcp_access, default_council_rubric_markdown, ensure_rule_5_enforced,
    is_council_judge_path_allowed, resolve_council_trigger, select_council_judges,
    validate_anonymized_appeal_text, validate_appeal_bullets,
};
use swarm_runner::core::pdd::{InvariantSignOff, PddSpec, SignOffMode};
use swarm_runner::core::providers::{
    FailoverConfig, ModelFamily, ModelsConfig, ProviderId, RoleModelTarget, classify_model_family,
};
use swarm_runner::core::types::{MemberName, ProofTier, RoleId, WorkflowMode, WorkspaceMode};

fn fixed_proptest_config() -> ProptestConfig {
    ProptestConfig {
        cases: 256,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_00C2_0001_0001),
        ..ProptestConfig::default()
    }
}

fn target(driver: &str, provider: &str, model: &str) -> RoleModelTarget {
    RoleModelTarget {
        driver: driver.to_owned(),
        provider: provider.to_owned(),
        model: model.to_owned(),
        command: Vec::new(),
        reasoning_effort: None,
        billing: None,
        fallbacks: Vec::new(),
    }
}

fn judge_spec(driver: &str, provider: &str, model: &str) -> CouncilJudgeSpec {
    CouncilJudgeSpec {
        driver: driver.to_owned(),
        provider: provider.to_owned(),
        model: model.to_owned(),
        command: Vec::new(),
        reasoning_effort: None,
        billing: None,
    }
}

fn valid_scores(total_deduction: u32) -> BTreeMap<String, u32> {
    let mut map = BTreeMap::new();
    let mut rem = total_deduction;
    for (name, max_pts) in DEFAULT_COUNCIL_RUBRIC_CATEGORIES {
        let ded = rem.min(max_pts);
        rem -= ded;
        map.insert(name.to_owned(), max_pts - ded);
    }
    map
}

fn clean_judge_submission(judge_id: &str, family: ModelFamily, deduction: u32) -> JudgeSubmission {
    JudgeSubmission {
        judge_id: judge_id.to_owned(),
        family,
        verdict: if deduction <= 10 {
            CouncilVerdict::Ship
        } else {
            CouncilVerdict::ShipWithCleanup
        },
        category_scores: valid_scores(deduction),
        findings: Vec::new(),
        strengths: vec!["Clean layering".to_owned()],
        weaknesses: Vec::new(),
    }
}

fn p1_finding(id: &str, file: &str, line: u32, mechanism: &str) -> CouncilFinding {
    CouncilFinding {
        id: id.to_owned(),
        severity: FindingSeverity::P1,
        file: file.to_owned(),
        line: Some(line),
        mechanism: mechanism.to_owned(),
        trigger_scenario: Some(
            "Call the cited code path with the input the mechanism names".to_owned(),
        ),
        root_cause: Some("The cited line does not enforce the stated contract".to_owned()),
        suggested_fix: None,
        rule5_tag: Rule5Tag::None,
    }
}

/// Cross-platform hermetic git repo initializer persisting LF line endings in `.git/config`.
fn init_temp_git_repo(dir: &Path) {
    fs::create_dir_all(dir).expect("mkdir repo");
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init", "-q"]);
    run_git(&["config", "core.autocrlf", "false"]);
    run_git(&["config", "core.eol", "lf"]);
    run_git(&["config", "user.email", "council-spec@local"]);
    run_git(&["config", "user.name", "Council Spec"]);
}

fn commit_all(dir: &Path, msg: &str) -> String {
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    run_git(&["add", "-A"]);
    run_git(&["commit", "-q", "-m", msg]);
    run_git(&["rev-parse", "HEAD"])
}

fn locked_standard_spec(spec_id: &str) -> PddSpec {
    let author = MemberName::parse_any("spec-author").unwrap();
    let mut spec = PddSpec::new(
        spec_id.to_owned(),
        ProofTier::Standard,
        author,
        vec!["council invariants".to_owned()],
        vec!["tests/pdd_council_engine.rs".to_owned()],
    );
    spec.record_sign_off(InvariantSignOff {
        mode: SignOffMode::Autonomous,
        approver: "reviewer".to_owned(),
        approved_at_utc: "2026-12-12T00:00:00Z".to_owned(),
    })
    .unwrap();
    spec.lock("abc1234".to_owned()).unwrap();
    spec
}

fn passing_hard_gates_ledger(head: &str) -> VerificationLedger {
    let mut ledger = VerificationLedger::default();
    let qa = MemberName::parse_any("qa").unwrap();
    let rev = MemberName::parse_any("reviewer").unwrap();
    ledger.record(ProofRecord {
        kind: ProofKind::FullCheck,
        commit_sha: Some(head.to_owned()),
        runner: qa.clone(),
        runner_role: RoleId::Qa,
        passed: true,
        summary: "full check passed".to_owned(),
        recorded_at_utc: "2026-12-12T00:00:00Z".to_owned(),
        detail: ProofDetail::FullCheck {
            mode: CheckMode::Full,
            clean_commit: true,
            on_repo_root: true,
        },
    });
    ledger.record(ProofRecord {
        kind: ProofKind::SpecTests,
        commit_sha: Some(head.to_owned()),
        runner: qa,
        runner_role: RoleId::Qa,
        passed: true,
        summary: "spec tests passed".to_owned(),
        recorded_at_utc: "2026-12-12T00:00:00Z".to_owned(),
        detail: ProofDetail::SpecTests {
            spec_id: "s-council".to_owned(),
            target_member: None,
            command: Some("cargo test --test pdd_council_engine".to_owned()),
        },
    });
    ledger.record(ProofRecord {
        kind: ProofKind::BlastRadius,
        commit_sha: Some(head.to_owned()),
        runner: rev.clone(),
        runner_role: RoleId::Reviewer,
        passed: true,
        summary: "step 4 proof passed".to_owned(),
        recorded_at_utc: "2026-12-12T00:00:00Z".to_owned(),
        detail: ProofDetail::BlastRadius {
            proofs: vec![SafetyProof {
                surface: "council".to_owned(),
                safety_fact: "zero surviving p0/p1".to_owned(),
                proof_step: 4,
                command: "cargo test --test pdd_council_engine".to_owned(),
                exit_code: 0,
                observed: "all invariants passed".to_owned(),
            }],
        },
    });
    ledger.record(ProofRecord {
        kind: ProofKind::ReviewSignOff,
        commit_sha: Some(head.to_owned()),
        runner: rev,
        runner_role: RoleId::Reviewer,
        passed: true,
        summary: "whole run reviewed".to_owned(),
        recorded_at_utc: "2026-12-12T00:00:00Z".to_owned(),
        detail: ProofDetail::ReviewSignOff {
            builder: None,
            ticket: None,
            evidence: "verified".to_owned(),
            checks_run: vec!["cargo test".to_owned()],
        },
    });
    ledger
}

async fn post_mcp(
    router: &axum::Router,
    token: &str,
    method: &str,
    params: Value,
) -> (StatusCode, Value) {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    });
    let req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let val: Value = serde_json::from_slice(&bytes).unwrap();
    (status, val)
}

// =========================================================================
// INV-C2-1: Config Hard Cap (<= 2), TOML Persistence, Trigger & Panel Selection
// =========================================================================

#[test]
fn inv_c2_1_council_config_validation_hard_caps_and_toml_roundtrip() {
    assert_eq!(MAX_COUNCIL_JUDGES, 2);
    assert_eq!(DEFAULT_MAX_FIX_ROUNDS, 1);

    let default_cfg = CouncilConfig::default();
    assert!(default_cfg.enabled);
    assert_eq!(default_cfg.max_judges, 2);
    assert_eq!(default_cfg.max_fix_rounds, 1);
    assert_eq!(default_cfg.judges.len(), 0);
    assert!(default_cfg.rubric_path.is_none());
    assert!(
        default_cfg.validate().is_ok(),
        "default CouncilConfig must validate cleanly"
    );

    // Reject max_judges == 0 and max_judges > 2 (never 3-judge redundant panels).
    let zero_judges = CouncilConfig {
        max_judges: 0,
        ..CouncilConfig::default()
    };
    assert!(zero_judges.validate().is_err(), "max_judges=0 must fail");

    let three_judges = CouncilConfig {
        max_judges: 3,
        ..CouncilConfig::default()
    };
    assert!(three_judges.validate().is_err(), "max_judges=3 must fail");

    // Reject 3 explicit judges (e.g., carbon + opus + fable).
    let three_explicit = CouncilConfig {
        max_judges: 2,
        judges: vec![
            judge_spec("acp", "antigravity", "carbon"),
            judge_spec("claude", "claude", "opus"),
            judge_spec("claude", "claude", "fable"),
        ],
        ..CouncilConfig::default()
    };
    assert!(
        three_explicit.validate().is_err(),
        "3 explicit judges must be rejected"
    );

    // Reject redundant same-family pair (opus + claude-sonnet-4-5 are both Anthropic).
    let redundant_pair = CouncilConfig {
        max_judges: 2,
        judges: vec![
            judge_spec("claude", "claude", "opus"),
            judge_spec("acp", "omp", "claude-sonnet-4-5"),
        ],
        ..CouncilConfig::default()
    };
    assert!(
        redundant_pair.validate().is_err(),
        "same-family 2-judge pair must be rejected"
    );

    // Reject unbounded max_fix_rounds (> HARD_MAX_FIX_ROUNDS).
    let unbounded_fixes = CouncilConfig {
        max_fix_rounds: HARD_MAX_FIX_ROUNDS + 1,
        ..CouncilConfig::default()
    };
    assert!(
        unbounded_fixes.validate().is_err(),
        "max_fix_rounds above hard cap must be rejected"
    );

    // Reject path traversal or absolute rubric_path.
    for bad_path in ["", "   ", "../secret.md", "/etc/passwd"] {
        let bad_rubric = CouncilConfig {
            rubric_path: Some(bad_path.to_owned()),
            ..CouncilConfig::default()
        };
        assert!(
            bad_rubric.validate().is_err(),
            "unsafe rubric_path '{bad_path}' must be rejected"
        );
    }

    // ModelsConfig::validate() must enforce CouncilConfig validation too.
    let mut bad_models = ModelsConfig::default();
    bad_models.council.max_judges = 3;
    assert!(
        bad_models.validate().is_err(),
        "ModelsConfig::validate() must reject invalid [council] block"
    );

    // Valid explicit 2-judge distinct-family config round-trips via models.toml.
    let tmp = TempDir::new().unwrap();
    let hub_home = tmp.path().join("hub-home");
    let good_models = ModelsConfig {
        council: CouncilConfig {
            enabled: true,
            max_judges: 2,
            judges: vec![
                judge_spec("acp", "antigravity", "carbon"),
                judge_spec("claude", "claude", "opus"),
            ],
            max_fix_rounds: 1,
            rubric_path: Some(".swarm/custom-rubric.md".to_owned()),
            ..CouncilConfig::default()
        },
        ..ModelsConfig::default()
    };
    assert!(good_models.validate().is_ok());
    save_global_models_config(&hub_home, &good_models).expect("save valid council models.toml");
    let (loaded, _) = load_effective_models_config(None, &hub_home, None).expect("load models");
    assert_eq!(loaded.council, good_models.council);
}

#[test]
fn inv_c2_1_trigger_policy_and_panel_selection_never_silently_substitute() {
    // 1. Single-ticket Standard -> keeps single cross-family reviewer ($0 extra cost).
    let single_std = resolve_council_trigger(&CouncilTriggerInput {
        merged_ticket_count: 1,
        proof_tier: ProofTier::Standard,
        cli_council: None,
        jev_council: None,
        config_enabled: true,
        hardened_tier: false,
    });
    assert!(
        matches!(
            single_std,
            CouncilTriggerDecision::SingleCrossFamilyReviewer { .. }
        ),
        "single-ticket standard must stay single cross-family reviewer: {single_std:?}"
    );

    // 2. Multi-ticket batch (>= 2) -> automatically triggers 2-judge blind council.
    let multi = resolve_council_trigger(&CouncilTriggerInput {
        merged_ticket_count: 2,
        proof_tier: ProofTier::Standard,
        cli_council: None,
        jev_council: None,
        config_enabled: true,
        hardened_tier: false,
    });
    assert!(
        matches!(
            multi,
            CouncilTriggerDecision::TwoJudgeCouncil {
                explicit: false,
                ..
            }
        ),
        "multi-ticket batch must auto-trigger 2-judge council: {multi:?}"
    );

    // 3. Hardened / Formal tier -> automatically triggers 2-judge blind council.
    let hardened = resolve_council_trigger(&CouncilTriggerInput {
        merged_ticket_count: 1,
        proof_tier: ProofTier::Standard,
        cli_council: None,
        jev_council: None,
        config_enabled: true,
        hardened_tier: true,
    });
    assert!(matches!(
        hardened,
        CouncilTriggerDecision::TwoJudgeCouncil {
            explicit: false,
            ..
        }
    ));

    // 4. Explicit --no-council overrides multi-ticket AND hardened AND Jev.
    let opt_out = resolve_council_trigger(&CouncilTriggerInput {
        merged_ticket_count: 4,
        proof_tier: ProofTier::Formal,
        cli_council: Some(false),
        jev_council: Some(true),
        config_enabled: true,
        hardened_tier: true,
    });
    assert!(matches!(
        opt_out,
        CouncilTriggerDecision::SingleCrossFamilyReviewer { .. }
    ));

    // 5. Explicit --council overrides single-ticket AND config_enabled=false.
    let explicit_on = resolve_council_trigger(&CouncilTriggerInput {
        merged_ticket_count: 1,
        proof_tier: ProofTier::Standard,
        cli_council: Some(true),
        jev_council: Some(false),
        config_enabled: false,
        hardened_tier: false,
    });
    assert!(matches!(
        explicit_on,
        CouncilTriggerDecision::TwoJudgeCouncil { explicit: true, .. }
    ));

    // 6. Auto-selection picks 2 distinct flagship families, prioritizing families that did NOT review tickets.
    let mut roles = BTreeMap::new();
    roles.insert("reviewer".to_owned(), target("claude", "claude", "opus"));
    roles.insert("builder".to_owned(), target("codex", "codex", "gpt-5.4"));
    let cfg = ModelsConfig {
        defaults: target("acp", "antigravity", "carbon"),
        roles,
        failover: FailoverConfig::default(),
        tools: BTreeMap::new(),
        council: CouncilConfig::default(),
    };
    let sel = select_council_judges(
        &cfg,
        &[
            ProviderId::Antigravity,
            ProviderId::Codex,
            ProviderId::Claude,
        ],
        &[ModelFamily::Anthropic],
        false,
    )
    .expect("3 healthy families should produce a 2-judge panel");
    match sel {
        CouncilPanelSelection::Ready { judges } => {
            assert_eq!(judges.len(), 2, "council must select strictly 2 judges");
            let fams: Vec<ModelFamily> = judges
                .iter()
                .map(|j| classify_model_family(&j.provider, &j.model))
                .collect();
            assert_ne!(fams[0], fams[1], "judges must belong to distinct families");
            assert!(
                !fams.contains(&ModelFamily::Anthropic),
                "must prioritize families that did NOT review tickets (Google + OpenAI over Anthropic): {fams:?}"
            );
        }
        other => panic!("expected Ready with 2 distinct judges, got {other:?}"),
    }

    // 6b. Reviewed families are DEPRIORITIZED, never excluded: healthy [Claude, Codex] with
    //     ticket_reviewer_families=[Anthropic] must still produce Ready (Anthropic + OpenAI).
    let deprioritized_sel = select_council_judges(
        &cfg,
        &[ProviderId::Claude, ProviderId::Codex],
        &[ModelFamily::Anthropic],
        false,
    )
    .expect("2 healthy families including reviewed family must still be Ready");
    match deprioritized_sel {
        CouncilPanelSelection::Ready { judges } => {
            assert_eq!(judges.len(), 2);
            let fams: BTreeSet<ModelFamily> = judges
                .iter()
                .map(|j| classify_model_family(&j.provider, &j.model))
                .collect();
            assert_eq!(
                fams,
                BTreeSet::from([ModelFamily::Anthropic, ModelFamily::OpenAi]),
                "reviewed family must be deprioritized, not excluded: {fams:?}"
            );
        }
        other => panic!("expected Ready with Anthropic + OpenAI, got {other:?}"),
    }

    // 7. Missing provider + explicit --council -> PreflightError (fail loudly, never substitute!).
    let explicit_missing = select_council_judges(&cfg, &[ProviderId::Claude], &[], true)
        .expect("selection returns structured PreflightError");
    assert!(
        matches!(
            explicit_missing,
            CouncilPanelSelection::PreflightError { .. }
        ),
        "explicit --council with < 2 healthy families must fail loudly: {explicit_missing:?}"
    );

    // 8. Missing provider + auto-triggered -> EscalateSingleFamily (never silently duplicate!).
    let auto_single = select_council_judges(&cfg, &[ProviderId::Claude], &[], false)
        .expect("selection returns structured EscalateSingleFamily");
    match auto_single {
        CouncilPanelSelection::EscalateSingleFamily {
            single_candidate,
            family,
            reason,
        } => {
            assert_eq!(single_candidate.provider, "claude");
            assert_eq!(family, ModelFamily::Anthropic);
            assert_ne!(reason.trim(), "");
        }
        other => panic!("expected EscalateSingleFamily on 1 healthy family, got {other:?}"),
    }

    // 9. Explicit [council].judges naming an UNHEALTHY provider must never silently substitute.
    let mut explicit_cfg = cfg.clone();
    explicit_cfg.council.judges = vec![
        judge_spec("claude", "claude", "opus"),
        judge_spec("codex", "codex", "gpt-5.4"),
    ];
    let missing_explicit_judge = select_council_judges(
        &explicit_cfg,
        &[ProviderId::Claude, ProviderId::Antigravity],
        &[],
        true,
    )
    .expect("explicit judge check");
    assert!(
        matches!(
            missing_explicit_judge,
            CouncilPanelSelection::PreflightError { .. }
        ),
        "explicitly configured unavailable judge (codex) must NOT be silently substituted: {missing_explicit_judge:?}"
    );
}

proptest! {
    #![proptest_config(fixed_proptest_config())]

    #[test]
    fn inv_c2_1_proptest_panel_size_never_exceeds_two_and_respects_cli_overrides(
        bad_max in 3usize..=25,
        tickets in 0usize..=8,
        tier_idx in 0usize..=2,
        cli_mode in 0usize..=2,
        jev_mode in 0usize..=2,
        config_enabled in any::<bool>(),
        hardened_tier in any::<bool>(),
    ) {
        let bad_cfg = CouncilConfig {
            max_judges: bad_max,
            ..CouncilConfig::default()
        };
        prop_assert!(bad_cfg.validate().is_err());

        let proof_tier = match tier_idx {
            0 => ProofTier::Fast,
            1 => ProofTier::Standard,
            _ => ProofTier::Formal,
        };
        let cli_council = match cli_mode {
            0 => None,
            1 => Some(true),
            _ => Some(false),
        };
        let jev_council = match jev_mode {
            0 => None,
            1 => Some(true),
            _ => Some(false),
        };

        let decision = resolve_council_trigger(&CouncilTriggerInput {
            merged_ticket_count: tickets,
            proof_tier,
            cli_council,
            jev_council,
            config_enabled,
            hardened_tier,
        });

        match cli_council {
            Some(false) => {
                let is_single = matches!(
                    decision,
                    CouncilTriggerDecision::SingleCrossFamilyReviewer { .. }
                );
                prop_assert!(is_single, "expected single reviewer, got {:?}", decision);
            }
            Some(true) => {
                let is_explicit = matches!(
                    decision,
                    CouncilTriggerDecision::TwoJudgeCouncil { explicit: true, .. }
                );
                prop_assert!(is_explicit, "expected explicit council, got {:?}", decision);
            }
            None => {
                let should_trigger = config_enabled
                    && (tickets >= 2
                        || hardened_tier
                        || proof_tier == ProofTier::Formal
                        || jev_council == Some(true));
                if should_trigger {
                    let is_auto = matches!(
                        decision,
                        CouncilTriggerDecision::TwoJudgeCouncil {
                            explicit: false,
                            ..
                        }
                    );
                    prop_assert!(is_auto, "expected auto council, got {:?}", decision);
                } else {
                    let is_single = matches!(
                        decision,
                        CouncilTriggerDecision::SingleCrossFamilyReviewer { .. }
                    );
                    prop_assert!(is_single, "expected single reviewer, got {:?}", decision);
                }
            }
        }
    }
}

// =========================================================================
// INV-C2-2: Hard Structural Blinding (.swarm/ excluded) & MCP Guard
// =========================================================================

#[tokio::test]
async fn inv_c2_2_structural_blinding_omits_swarm_dir_and_blocks_judge_mcp_leaks() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    init_temp_git_repo(&repo);

    // Populate real source AND sensitive `.swarm/` artifacts (both tracked and untracked!).
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("src/lib.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();
    fs::create_dir_all(repo.join(".swarm/notes")).unwrap();
    fs::write(repo.join(".swarm/advisor.md"), "SECRET ADVISOR NOTES").unwrap();
    fs::write(repo.join(".swarm/plan.json"), "{\"goal\":\"internal\"}").unwrap();
    fs::write(repo.join(".swarm/notes/scout.md"), "scout chatter").unwrap();
    let head_sha = commit_all(&repo, "initial commit with tracked .swarm");

    // Also drop untracked run.db and live notes on disk.
    fs::write(repo.join(".swarm/run.db"), "sqlite-bytes").unwrap();
    fs::write(repo.join(".swarm/notes/builder.md"), "builder chatter").unwrap();

    let snap_dir = tmp.path().join("blind-snapshot");
    let snap = materialize_blind_snapshot(&repo, "HEAD", &snap_dir)
        .expect("materialize_blind_snapshot must succeed");
    assert_eq!(snap.commit_sha, head_sha);
    assert!(
        snap.root.join("src/lib.rs").is_file(),
        "blind snapshot must contain real repository source files"
    );
    assert!(
        !snap.root.join(".swarm").exists(),
        "blind snapshot MUST physically omit .swarm/ directory"
    );
    for forbidden in [
        ".swarm/run.db",
        ".swarm/plan.json",
        ".swarm/advisor.md",
        ".swarm/notes/scout.md",
        ".swarm/notes/builder.md",
    ] {
        assert!(
            !snap.root.join(forbidden).exists(),
            "blind snapshot MUST NOT contain {forbidden}"
        );
    }

    // Pure path blinding guard rejects every .swarm variant and allows normal source files.
    for blocked in [
        ".swarm",
        ".swarm/run.db",
        ".swarm/plan.json",
        ".swarm/notes/scout.md",
        "./.swarm/advisor.md",
        "src/../.swarm/run.db",
        ".SWARM/run.db",
        ".swarm\\run.db",
        "sub/.swarm/secret.md",
    ] {
        assert!(
            !is_council_judge_path_allowed(blocked),
            "path guard must reject '{blocked}'"
        );
    }
    for allowed in [
        "src/lib.rs",
        "src/core/council.rs",
        "docs/BAKEOFF-RUBRIC.md",
        "src/swarm_helpers.rs",
    ] {
        assert!(
            is_council_judge_path_allowed(allowed),
            "path guard must allow '{allowed}'"
        );
    }

    // Defense-in-depth MCP guard blocks board-history reads & `.swarm/**` arguments for judges.
    assert!(
        check_council_judge_mcp_access("council-judge-1", "read_board", &json!({})).is_err(),
        "council judge must be refused read_board"
    );
    assert!(
        check_council_judge_mcp_access(
            "council-judge-2",
            "impact_scan",
            &json!({ "targets": [".swarm/plan.json"] })
        )
        .is_err(),
        "council judge must be refused .swarm/** targets"
    );
    assert!(
        check_council_judge_mcp_access(
            "council-judge-1",
            "council_submit",
            &json!({ "stage": "judge" })
        )
        .is_ok(),
        "council judge must be allowed to call council_submit"
    );

    // Live broker `/mcp` exposes `council_submit` in tools/list and blocks `read_board` for a judge.
    let run_dir = tmp.path().join("run");
    let (broker, coord_token) = SwarmBroker::open(repo.clone(), run_dir).expect("open broker");
    let broker = Arc::new(broker);
    let judge_member = broker
        .add_worker(
            &MemberName::coordinator(),
            AddWorkerParams {
                name: "council-judge-1".to_owned(),
                role: RoleId::Reviewer,
                model: Some("opus".to_owned()),
                workspace: WorkspaceMode::Inherit,
                brief: "blind council judge".to_owned(),
                channels: vec![],
                fork: None,
                owned_paths: vec![],
            },
        )
        .expect("add council-judge-1");
    let judge_token = judge_member.auth_token;

    let normal_reviewer = broker
        .add_worker(
            &MemberName::coordinator(),
            AddWorkerParams {
                name: "reviewer-1".to_owned(),
                role: RoleId::Reviewer,
                model: Some("opus".to_owned()),
                workspace: WorkspaceMode::Inherit,
                brief: "ordinary ticket reviewer".to_owned(),
                channels: vec![],
                fork: None,
                owned_paths: vec![],
            },
        )
        .expect("add normal reviewer");
    let normal_rev_token = normal_reviewer.auth_token;

    let router = build_mcp_router(Arc::clone(&broker));
    let (st, list_resp) = post_mcp(&router, &coord_token, "tools/list", json!({})).await;
    assert_eq!(st, StatusCode::OK);
    let tools = list_resp["result"]["tools"]
        .as_array()
        .expect("tools array");
    assert!(
        tools.iter().any(|t| t["name"] == "council_submit"),
        "broker MCP tools/list must register `council_submit`"
    );

    // Council judge calling `read_board` over live `/mcp` must be refused (`isError == true`).
    let (st_rb, rb_resp) = post_mcp(
        &router,
        &judge_token,
        "tools/call",
        json!({ "name": "read_board", "arguments": {} }),
    )
    .await;
    assert_eq!(st_rb, StatusCode::OK);
    assert_eq!(
        rb_resp["result"]["isError"],
        json!(true),
        "live broker MCP must reject read_board for council judge: {rb_resp}"
    );

    // Negative control: normal non-judge reviewer and coordinator STILL read the board cleanly!
    for (label, tok) in [
        ("normal reviewer", normal_rev_token.as_str()),
        ("coordinator", coord_token.as_str()),
    ] {
        let (st_ok, ok_resp) = post_mcp(
            &router,
            tok,
            "tools/call",
            json!({ "name": "read_board", "arguments": {} }),
        )
        .await;
        assert_eq!(st_ok, StatusCode::OK);
        assert_eq!(
            ok_resp["result"]["isError"],
            json!(false),
            "{label} must still be allowed to call read_board: {ok_resp}"
        );
    }
}

// =========================================================================
// INV-C2-3: Rubric Resolver Precedence & Mandatory Rule 5
// =========================================================================

#[test]
fn inv_c2_3_rubric_resolver_precedence_and_rule5_enforcement() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();

    // Built-in default 7-category 100-pt rubric sums to 100 and includes Rule 5.
    let builtin_sum: u32 = DEFAULT_COUNCIL_RUBRIC_CATEGORIES
        .iter()
        .map(|(_, pts)| *pts)
        .sum();
    assert_eq!(builtin_sum, DEFAULT_RUBRIC_MAX_SCORE);
    assert_eq!(DEFAULT_COUNCIL_RUBRIC_CATEGORIES.len(), 7);
    let builtin_md = default_council_rubric_markdown();
    assert!(
        builtin_md.contains("Spec & Product")
            && builtin_md.contains("Arch & Security")
            && builtin_md.contains("Code Quality"),
        "default rubric must list built-in categories"
    );
    assert!(
        builtin_md.contains("Inherited / Baseline Gap") && builtin_md.contains("Spec Conflict"),
        "default rubric must include Rule 5"
    );

    // Tier 4: Built-in default when no repo files exist.
    let r4 = resolve_council_rubric(&repo, None).expect("builtin fallback");
    assert_eq!(r4.source, RubricSource::BuiltinDefault);
    assert_eq!(r4.max_score, 100);
    assert_eq!(r4.categories.len(), 7);
    assert!(r4.content.contains("Inherited / Baseline Gap"));
    assert!(r4.content.contains("Spec Conflict"));

    // Tier 3: `<repo>/docs/BAKEOFF-RUBRIC.md` overrides built-in, Rule 5 still appended!
    fs::create_dir_all(repo.join("docs")).unwrap();
    fs::write(
        repo.join("docs/BAKEOFF-RUBRIC.md"),
        "# Bakeoff Rubric\n- Custom Bakeoff Criteria\n",
    )
    .unwrap();
    let r3 = resolve_council_rubric(&repo, None).expect("bakeoff rubric");
    assert_eq!(r3.source, RubricSource::RepoBakeoffRubric);
    assert!(r3.content.contains("Custom Bakeoff Criteria"));
    assert!(
        r3.content.contains("Inherited / Baseline Gap") && r3.content.contains("Spec Conflict"),
        "Rule 5 must always be appended when missing from custom rubric"
    );

    // Tier 2: `<repo>/.swarm/council-rubric.md` overrides `docs/BAKEOFF-RUBRIC.md`.
    fs::create_dir_all(repo.join(".swarm")).unwrap();
    fs::write(
        repo.join(".swarm/council-rubric.md"),
        "# Repo Swarm Rubric\n- Repo Swarm Criteria\n",
    )
    .unwrap();
    let r2 = resolve_council_rubric(&repo, None).expect("repo swarm rubric");
    assert_eq!(r2.source, RubricSource::RepoSwarmRubric);
    assert!(r2.content.contains("Repo Swarm Criteria"));
    assert!(r2.content.contains("Inherited / Baseline Gap"));

    // Tier 1: Configured `council.rubric_path` overrides `.swarm/council-rubric.md`.
    fs::write(
        repo.join("docs/CUSTOM-COUNCIL.md"),
        "# Configured Rubric\n- Explicit Override Criteria\n",
    )
    .unwrap();
    let r1 =
        resolve_council_rubric(&repo, Some("docs/CUSTOM-COUNCIL.md")).expect("configured rubric");
    assert_eq!(r1.source, RubricSource::ConfiguredPath);
    assert!(r1.content.contains("Explicit Override Criteria"));
    assert!(r1.content.contains("Inherited / Baseline Gap"));

    // Idempotence of ensure_rule_5_enforced (non-hollow: once must actually add Rule 5).
    let once = ensure_rule_5_enforced("# Plain Rubric\n");
    assert!(
        once.contains("Inherited / Baseline Gap") && once.contains("Spec Conflict"),
        "ensure_rule_5_enforced must append Rule 5 when missing:\n{once}"
    );
    let twice = ensure_rule_5_enforced(&once);
    assert_eq!(
        once, twice,
        "ensure_rule_5_enforced must be idempotent when Rule 5 is already present"
    );
}

// =========================================================================
// INV-C2-4: Anonymizer Validator for Stage 3 Appeals
// =========================================================================

#[test]
fn inv_c2_4_anonymizer_rejects_models_harness_and_roles_accepts_objective_citations() {
    let forbidden_samples = [
        "Claude Opus missed the guard script at src/core/council.rs:12",
        "Gemini Carbon already verified this in the prior round",
        "As swarm-runner noted in the run plan, this is out of scope",
        "The @builder explained this tradeoff in notes/builder.md",
        "The @coordinator approved this exception on #main",
        "Per @reviewer signoff, the backend spec takes precedence",
        "OpenAI gpt-5.4 and Codex agreed with this pattern",
        "trace-auditor checked run.db and saw no regression",
    ];
    for sample in forbidden_samples {
        assert!(
            validate_anonymized_appeal_text(sample).is_err(),
            "anonymizer must reject leaking appeal text: '{sample}'"
        );
        let bullets = vec![AppealBullet {
            file: "src/core/council.rs".to_owned(),
            line: Some(12),
            citation: "base:src/core/council.rs:12".to_owned(),
            rationale: sample.to_owned(),
        }];
        assert!(
            validate_appeal_bullets(&bullets).is_err(),
            "validate_appeal_bullets must reject leaking bullet rationale: '{sample}'"
        );
        let leaking_citation = vec![AppealBullet {
            file: "src/core/council.rs".to_owned(),
            line: Some(12),
            citation: sample.to_owned(),
            rationale: "Objective base comparison at line 12.".to_owned(),
        }];
        assert!(
            validate_appeal_bullets(&leaking_citation).is_err(),
            "validate_appeal_bullets must reject leaking bullet citation: '{sample}'"
        );
    }

    // Stage 2 submit_trace_audit MUST enforce anonymization on APPEAL_DEFENSIBLE bullets.
    let mut leak_state = CouncilState::new(
        "sha_leak_check".to_owned(),
        1,
        vec!["judge-1".to_owned(), "judge-2".to_owned()],
    )
    .expect("init leak state");
    let mut j1 = clean_judge_submission("judge-1", ModelFamily::Google, 12);
    j1.findings.push(p1_finding(
        "f-leak-1",
        "src/core/council.rs",
        12,
        "Boundary check issue",
    ));
    leak_state.submit_judge(j1).expect("j1");
    leak_state
        .submit_judge(clean_judge_submission("judge-2", ModelFamily::Anthropic, 4))
        .expect("j2");
    assert!(
        leak_state
            .submit_trace_audit(TraceAuditSubmission {
                entries: vec![TriageEntry {
                    finding_id: "f-leak-1".to_owned(),
                    judge_id: "judge-1".to_owned(),
                    severity: FindingSeverity::P1,
                    disposition: TriageDisposition::AppealDefensible,
                    rationale: "Spec conflict".to_owned(),
                    appeal_bullets: vec![AppealBullet {
                        file: "src/core/council.rs".to_owned(),
                        line: Some(12),
                        citation: "Claude Opus and swarm-runner verified line 12".to_owned(),
                        rationale: "Pre-existing behavior".to_owned(),
                    }],
                }],
            })
            .is_err(),
        "submit_trace_audit must reject APPEAL_DEFENSIBLE entries with non-anonymized bullets"
    );

    // Objective, strictly anonymized citations pass cleanly.
    let clean_bullets = vec![
        AppealBullet {
            file: "docs/api-spec.md".to_owned(),
            line: Some(44),
            citation: "docs/api-spec.md:44 defines HTTP 409 as canonical conflict status".to_owned(),
            rationale: "Visual mockup listed 400, but authoritative backend specification requires 409 (Spec Conflict)."
                .to_owned(),
        },
        AppealBullet {
            file: "src/adapters/store.rs".to_owned(),
            line: Some(88),
            citation: "git show base:src/adapters/store.rs:88 shows identical schema column".to_owned(),
            rationale: "Unchanged from base commit; pre-existing behavior outside diff scope."
                .to_owned(),
        },
    ];
    assert!(
        validate_appeal_bullets(&clean_bullets).is_ok(),
        "clean objective file:line citations must pass anonymizer"
    );

    // Empty file or empty citation is rejected.
    let missing_citation = vec![AppealBullet {
        file: String::new(),
        line: None,
        citation: String::new(),
        rationale: "Looks fine".to_owned(),
    }];
    assert!(
        validate_appeal_bullets(&missing_citation).is_err(),
        "appeal bullets without file/citation must be rejected"
    );
}

proptest! {
    #![proptest_config(fixed_proptest_config())]

    #[test]
    fn inv_c2_4_proptest_anonymizer_always_rejects_injected_forbidden_tokens(
        prefix in "[a-z0-9 ,.:_-]{0,30}",
        suffix in "[a-z0-9 ,.:_-]{0,30}",
        tok_idx in 0usize..12,
    ) {
        let forbidden = [
            "claude", "opus", "sonnet", "gemini", "carbon", "neon",
            "gpt-5", "codex", "swarm-runner", "@builder", "@coordinator", "@reviewer",
        ][tok_idx];
        let payload = format!("{prefix} {forbidden} {suffix}");
        prop_assert!(
            validate_anonymized_appeal_text(&payload).is_err(),
            "anonymizer failed to reject '{forbidden}' inside '{payload}'"
        );
    }
}

// =========================================================================
// INV-C2-5: End-to-End 3-Stage Surgical State Machine & Completion Gate
// =========================================================================

#[test]
fn inv_c2_5_state_machine_clean_pass_and_baseline_proven_bypass_stage3() {
    let head = "sha_clean_001";
    let expected = vec!["judge-1".to_owned(), "judge-2".to_owned()];

    // --- Scenario A: Clean 0-P0/P1 pass -> allows [done] only when Hard Gates also pass ---
    let mut state = CouncilState::new(head.to_owned(), 1, expected.clone()).expect("init council");
    state
        .submit_judge(clean_judge_submission("judge-1", ModelFamily::Google, 4))
        .expect("judge-1");
    state
        .submit_judge(clean_judge_submission("judge-2", ModelFamily::Anthropic, 6))
        .expect("judge-2");

    // Stage 1 validation: a 3rd judge must be rejected.
    assert!(
        state
            .submit_judge(clean_judge_submission("judge-3", ModelFamily::OpenAi, 2))
            .is_err(),
        "3rd judge submission must be rejected"
    );

    let outcome = state
        .submit_trace_audit(TraceAuditSubmission { entries: vec![] })
        .expect("empty trace audit for clean findings");
    assert!(!outcome.needs_stage3_appeal);
    assert!(outcome.appeal_targets.is_empty());

    // Hard Gates failing blocks [done] even with 0 P0/P1 findings.
    let blocked_hg = state.evaluate_gate(false);
    assert!(
        matches!(blocked_hg, CouncilGateDecision::BlockedHardGates { .. }),
        "failing Hard Gates must block council pass: {blocked_hg:?}"
    );

    let allow = state.evaluate_gate(true);
    match &allow {
        CouncilGateDecision::AllowDone {
            panel_mean,
            hard_gates_passed,
        } => {
            assert!(*hard_gates_passed);
            assert!(
                (*panel_mean - 95.0).abs() < 0.01,
                "expected mean 95.0, got {panel_mean}"
            );
        }
        other => panic!("expected AllowDone, got {other:?}"),
    }

    // Completion gate integration: passes when council_gate == AllowDone & Hard Gates pass.
    let specs = [locked_standard_spec("s-council")];
    let ledger = passing_hard_gates_ledger(head);
    let gate_ok = evaluate_completion_gate(&CompletionGateContext {
        workflow_mode: WorkflowMode::Standard,
        proof_tier: ProofTier::Standard,
        current_head_sha: Some(head),
        changed_files_count: 2,
        has_builders: true,
        builders: &[],
        tickets: &[],
        specs: &specs,
        ledger: &ledger,
        frontend_ui_active: false,
        ui_files_changed: false,
        visual_waiver: None,
        formal_files_changed: false,
        override_reason: None,
        min_mutation_kill_rate: None,
        unreviewed_commits: &[],
        discovered_verification_packs: &[],
        bench_files_changed: false,
        benchmark_opt_in: false,
        discovered_benchmarks: &[],
        council_gate: Some(&allow),
    });
    assert!(
        gate_ok.passed,
        "completion gate must allow [done] when council AllowDone + Hard Gates pass: {gate_ok:?}"
    );

    // --- Scenario B: BASELINE_PROVEN P1 -> mechanically downgraded without Stage 3 -> AllowDone ---
    let mut base_state = CouncilState::new(head.to_owned(), 1, expected).expect("init baseline");
    let mut j1 = clean_judge_submission("judge-1", ModelFamily::Google, 12);
    j1.findings.push(p1_finding(
        "f-base-1",
        "src/legacy.rs",
        55,
        "Pre-existing helper lacks pagination",
    ));
    base_state.submit_judge(j1).expect("j1");
    base_state
        .submit_judge(clean_judge_submission("judge-2", ModelFamily::Anthropic, 5))
        .expect("j2");

    let base_triage = base_state
        .submit_trace_audit(TraceAuditSubmission {
            entries: vec![TriageEntry {
                finding_id: "f-base-1".to_owned(),
                judge_id: "judge-1".to_owned(),
                severity: FindingSeverity::P1,
                disposition: TriageDisposition::BaselineProven,
                rationale: "git show base:src/legacy.rs:55 is byte-identical".to_owned(),
                appeal_bullets: vec![],
            }],
        })
        .expect("baseline triage");
    assert!(
        !base_triage.needs_stage3_appeal,
        "BASELINE_PROVEN must NOT invoke Stage 3"
    );
    assert!(base_triage.appeal_targets.is_empty());
    assert_eq!(base_triage.baseline_withdrawn, vec!["f-base-1".to_owned()]);
    assert!(
        matches!(
            base_state.evaluate_gate(true),
            CouncilGateDecision::AllowDone { .. }
        ),
        "BASELINE_PROVEN P1 must allow [done] immediately"
    );
}

#[test]
fn inv_c2_5_appeal_targeted_to_raising_judge_and_bounded_fix_round_escalation() {
    let head = "sha_appeal_001";
    let expected = vec!["judge-1".to_owned(), "judge-2".to_owned()];

    let make_appealed_state = || {
        let mut st = CouncilState::new(head.to_owned(), 1, expected.clone()).expect("init");
        let mut j1 = clean_judge_submission("judge-1", ModelFamily::Google, 15);
        j1.findings.push(p1_finding(
            "f-app-1",
            "src/core/auth.rs",
            91,
            "Missing token scope check on refresh endpoint",
        ));
        j1.findings.push(p1_finding(
            "f-j1-base",
            "src/legacy.rs",
            10,
            "Unchanged baseline helper",
        ));
        let mut j2 = clean_judge_submission("judge-2", ModelFamily::Anthropic, 6);
        j2.findings.push(p1_finding(
            "f-j2-base",
            "src/old.rs",
            22,
            "Another unchanged baseline helper",
        ));
        st.submit_judge(j1).expect("j1");
        st.submit_judge(j2).expect("j2");
        let outcome = st
            .submit_trace_audit(TraceAuditSubmission {
                entries: vec![
                    TriageEntry {
                        finding_id: "f-app-1".to_owned(),
                        judge_id: "judge-1".to_owned(),
                        severity: FindingSeverity::P1,
                        disposition: TriageDisposition::AppealDefensible,
                        rationale: "Scope is validated at middleware boundary".to_owned(),
                        appeal_bullets: vec![AppealBullet {
                            file: "src/adapters/middleware.rs".to_owned(),
                            line: Some(40),
                            citation: "src/adapters/middleware.rs:40 enforces scope before handler"
                                .to_owned(),
                            rationale: "Handler is unreachable without verified token scope."
                                .to_owned(),
                        }],
                    },
                    TriageEntry {
                        finding_id: "f-j1-base".to_owned(),
                        judge_id: "judge-1".to_owned(),
                        severity: FindingSeverity::P1,
                        disposition: TriageDisposition::BaselineProven,
                        rationale: "git show base:src/legacy.rs:10 matches".to_owned(),
                        appeal_bullets: vec![],
                    },
                    TriageEntry {
                        finding_id: "f-j2-base".to_owned(),
                        judge_id: "judge-2".to_owned(),
                        severity: FindingSeverity::P1,
                        disposition: TriageDisposition::BaselineProven,
                        rationale: "git show base:src/old.rs:22 matches".to_owned(),
                        appeal_bullets: vec![],
                    },
                ],
            })
            .expect("trace audit");
        assert!(outcome.needs_stage3_appeal);
        let targeted: BTreeSet<&str> = outcome.appeal_targets.keys().map(String::as_str).collect();
        assert_eq!(
            targeted,
            BTreeSet::from(["judge-1"]),
            "Stage 3 appeal MUST target ONLY the raising judge (judge-1), never judge-2"
        );
        assert_eq!(
            outcome.appeal_targets.get("judge-1"),
            Some(&vec!["f-app-1".to_owned()]),
            "judge-1 appeal payload must scope strictly to its APPEAL_DEFENSIBLE finding"
        );
        st
    };

    // 1. Non-raising judge (judge-2) submitting a Stage 3 appeal must be rejected.
    let mut wrong_judge = make_appealed_state();
    assert!(
        wrong_judge
            .submit_appeal(AppealSubmission {
                judge_id: "judge-2".to_owned(),
                decisions: vec![AppealDecision {
                    finding_id: "f-app-1".to_owned(),
                    ruling: AppealRuling::Uphold,
                    rationale: "ok".to_owned(),
                    score_delta: 0,
                }],
                adjusted_total_score: None,
            })
            .is_err(),
        "non-raising judge-2 must not be accepted for Stage 3 appeal"
    );

    // 2. Appeal UPHELD by raising judge-1 -> finding withdrawn -> AllowDone!
    let mut upheld = make_appealed_state();
    upheld
        .submit_appeal(AppealSubmission {
            judge_id: "judge-1".to_owned(),
            decisions: vec![AppealDecision {
                finding_id: "f-app-1".to_owned(),
                ruling: AppealRuling::Uphold,
                rationale: "Middleware citation confirmed".to_owned(),
                score_delta: 5,
            }],
            adjusted_total_score: Some(90),
        })
        .expect("uphold appeal");
    assert!(
        matches!(
            upheld.evaluate_gate(true),
            CouncilGateDecision::AllowDone { .. }
        ),
        "upheld appeal must withdraw P1 and allow [done]"
    );

    // 3. Appeal DISMISSED -> triggers bounded Fix Round 1 -> narrow fix_verify ONLY on judge-1!
    let mut dismissed = make_appealed_state();
    dismissed
        .submit_appeal(AppealSubmission {
            judge_id: "judge-1".to_owned(),
            decisions: vec![AppealDecision {
                finding_id: "f-app-1".to_owned(),
                ruling: AppealRuling::Dismiss,
                rationale: "Direct route bypasses middleware in tests".to_owned(),
                score_delta: 0,
            }],
            adjusted_total_score: None,
        })
        .expect("dismiss appeal");

    let rem_decision = dismissed.evaluate_gate(true);
    match &rem_decision {
        CouncilGateDecision::TriggerRemediation {
            fix_round,
            surviving_findings,
            raising_judges,
        } => {
            assert_eq!(*fix_round, 1);
            assert_eq!(surviving_findings.len(), 1);
            assert_eq!(surviving_findings[0].finding_id, "f-app-1");
            assert_eq!(raising_judges, &vec!["judge-1".to_owned()]);
        }
        other => panic!("expected TriggerRemediation, got {other:?}"),
    }

    // Completion gate MUST block [done] while TriggerRemediation is active.
    let specs = [locked_standard_spec("s-council")];
    let ledger = passing_hard_gates_ledger(head);
    let gate_blocked = evaluate_completion_gate(&CompletionGateContext {
        workflow_mode: WorkflowMode::Standard,
        proof_tier: ProofTier::Standard,
        current_head_sha: Some(head),
        changed_files_count: 2,
        has_builders: true,
        builders: &[],
        tickets: &[],
        specs: &specs,
        ledger: &ledger,
        frontend_ui_active: false,
        ui_files_changed: false,
        visual_waiver: None,
        formal_files_changed: false,
        override_reason: None,
        min_mutation_kill_rate: None,
        unreviewed_commits: &[],
        discovered_verification_packs: &[],
        bench_files_changed: false,
        benchmark_opt_in: false,
        discovered_benchmarks: &[],
        council_gate: Some(&rem_decision),
    });
    assert!(
        !gate_blocked.passed,
        "completion gate must block [done] when surviving P1 requires remediation"
    );

    // Branch 3a: Fix Round 1 -> narrow fix_verify -> Resolved -> AllowDone!
    let mut resolved_branch = dismissed.clone();
    let dispatch = resolved_branch
        .start_fix_round("sha_fix_round_1".to_owned())
        .expect("start fix round 1");
    assert_eq!(dispatch.fix_round, 1);
    assert_eq!(
        dispatch.target_judges.keys().cloned().collect::<Vec<_>>(),
        vec!["judge-1".to_owned()],
        "narrow fix_verify must target ONLY raising judge-1, never full re-council"
    );
    resolved_branch
        .submit_fix_verify(FixVerifySubmission {
            judge_id: "judge-1".to_owned(),
            fix_round: 1,
            items: vec![FixVerifyItem {
                finding_id: "f-app-1".to_owned(),
                status: FixVerifyStatus::Resolved,
                note: "Scope check added directly in refresh handler".to_owned(),
            }],
        })
        .expect("submit fix_verify resolved");
    assert!(
        matches!(
            resolved_branch.evaluate_gate(true),
            CouncilGateDecision::AllowDone { .. }
        ),
        "resolved fix_verify must allow [done]"
    );

    // Branch 3b: Fix Round 1 -> StillOpen after max_fix_rounds=1 -> EscalateToOwner (NO 2nd loop!).
    let mut escalate_branch = dismissed;
    escalate_branch
        .start_fix_round("sha_fix_round_1b".to_owned())
        .expect("start fix round 1b");
    escalate_branch
        .submit_fix_verify(FixVerifySubmission {
            judge_id: "judge-1".to_owned(),
            fix_round: 1,
            items: vec![FixVerifyItem {
                finding_id: "f-app-1".to_owned(),
                status: FixVerifyStatus::StillOpen,
                note: "Scope guard still bypassed on fallback branch".to_owned(),
            }],
        })
        .expect("submit fix_verify still_open");

    let esc = escalate_branch.evaluate_gate(true);
    match &esc {
        CouncilGateDecision::EscalateToOwner {
            surviving_findings,
            summary,
            reason,
        } => {
            assert_eq!(surviving_findings.len(), 1);
            assert_eq!(surviving_findings[0].finding_id, "f-app-1");
            assert_ne!(reason.trim(), "");
            assert!(
                !summary.judges.is_empty(),
                "escalation summary must include judges"
            );
        }
        other => panic!("expected EscalateToOwner after max_fix_rounds=1, got {other:?}"),
    }
    assert!(
        escalate_branch
            .start_fix_round("sha_fix_round_2".to_owned())
            .is_err(),
        "must refuse to loop past max_fix_rounds=1"
    );
}

#[test]
fn inv_c2_5_stage1_submission_rejects_invalid_strengths_weaknesses_and_scores() {
    let mut state = CouncilState::new(
        "sha_val".to_owned(),
        1,
        vec!["judge-1".to_owned(), "judge-2".to_owned()],
    )
    .expect("init");

    // > 3 strengths rejected
    let mut too_many_strengths = clean_judge_submission("judge-1", ModelFamily::Google, 0);
    too_many_strengths.strengths = vec![
        "s1".to_owned(),
        "s2".to_owned(),
        "s3".to_owned(),
        "s4".to_owned(),
    ];
    assert!(
        state.submit_judge(too_many_strengths).is_err(),
        "more than 3 strengths must be rejected"
    );

    // > 3 weaknesses rejected
    let mut too_many_weaknesses = clean_judge_submission("judge-1", ModelFamily::Google, 0);
    too_many_weaknesses.weaknesses = vec![
        "w1".to_owned(),
        "w2".to_owned(),
        "w3".to_owned(),
        "w4".to_owned(),
    ];
    assert!(
        state.submit_judge(too_many_weaknesses).is_err(),
        "more than 3 weaknesses must be rejected"
    );

    // Category scores summing above 100 rejected
    let mut inflated = clean_judge_submission("judge-1", ModelFamily::Google, 0);
    inflated
        .category_scores
        .insert("Spec & Product".to_owned(), 50);
    assert!(
        state.submit_judge(inflated).is_err(),
        "category score sum > 100 must be rejected"
    );
}

#[test]
fn inv_c2_5_concede_partial_panel_missing_triage_and_p2_non_blocking() {
    let head = "sha_edge_001";
    let expected = vec!["judge-1".to_owned(), "judge-2".to_owned()];

    // 1. Partial panel (only 1 of 2 judges submitted) -> Pending, never AllowDone.
    let mut partial = CouncilState::new(head.to_owned(), 1, expected.clone()).expect("init");
    partial
        .submit_judge(clean_judge_submission("judge-1", ModelFamily::Google, 2))
        .expect("j1");
    assert!(
        matches!(
            partial.evaluate_gate(true),
            CouncilGateDecision::Pending { .. }
        ),
        "1 of 2 judges must remain Pending, got {:?}",
        partial.evaluate_gate(true)
    );

    // 2. Both judges submitted, but BEFORE trace audit -> Pending, never AllowDone.
    partial
        .submit_judge(clean_judge_submission("judge-2", ModelFamily::Anthropic, 3))
        .expect("j2");
    assert!(
        matches!(
            partial.evaluate_gate(true),
            CouncilGateDecision::Pending { .. }
        ),
        "2 of 2 judges before trace audit must remain Pending, got {:?}",
        partial.evaluate_gate(true)
    );

    // 3. Missing triage entry for an existing Stage 1 P1 MUST return Err (never pass silently).
    let mut missing_triage =
        CouncilState::new(head.to_owned(), 1, expected.clone()).expect("init missing triage");
    let mut j1_p1 = clean_judge_submission("judge-1", ModelFamily::Google, 12);
    j1_p1.findings.push(p1_finding(
        "f-missed-1",
        "src/core/council.rs",
        77,
        "Unhandled edge case",
    ));
    missing_triage.submit_judge(j1_p1).expect("j1");
    missing_triage
        .submit_judge(clean_judge_submission("judge-2", ModelFamily::Anthropic, 4))
        .expect("j2");
    assert!(
        missing_triage
            .submit_trace_audit(TraceAuditSubmission { entries: vec![] })
            .is_err(),
        "submit_trace_audit omitting a Stage 1 P1 must fail"
    );

    // 4. CONCEDE disposition on a P1 -> bypasses Stage 3, records conceded id, triggers remediation.
    let mut concede_state =
        CouncilState::new(head.to_owned(), 1, expected.clone()).expect("init concede");
    let mut j1_concede = clean_judge_submission("judge-1", ModelFamily::Google, 14);
    j1_concede.findings.push(p1_finding(
        "f-concede-1",
        "src/adapters/council.rs",
        33,
        "Missing cleanup on failed archive extraction",
    ));
    concede_state.submit_judge(j1_concede).expect("j1");
    concede_state
        .submit_judge(clean_judge_submission("judge-2", ModelFamily::Anthropic, 5))
        .expect("j2");
    let c_out = concede_state
        .submit_trace_audit(TraceAuditSubmission {
            entries: vec![TriageEntry {
                finding_id: "f-concede-1".to_owned(),
                judge_id: "judge-1".to_owned(),
                severity: FindingSeverity::P1,
                disposition: TriageDisposition::Concede,
                rationale: "Confirmed real cleanup bug".to_owned(),
                appeal_bullets: vec![],
            }],
        })
        .expect("concede trace audit");
    assert!(
        !c_out.needs_stage3_appeal,
        "CONCEDE must go straight to remediation without Stage 3"
    );
    assert!(c_out.appeal_targets.is_empty());
    assert_eq!(c_out.conceded, vec!["f-concede-1".to_owned()]);
    match concede_state.evaluate_gate(true) {
        CouncilGateDecision::TriggerRemediation {
            fix_round,
            surviving_findings,
            raising_judges,
        } => {
            assert_eq!(fix_round, 1);
            assert_eq!(surviving_findings.len(), 1);
            assert_eq!(surviving_findings[0].finding_id, "f-concede-1");
            assert_eq!(raising_judges, vec!["judge-1".to_owned()]);
        }
        other => panic!("CONCEDE P1 must return TriggerRemediation, got {other:?}"),
    }

    // 5. P2-only finding does NOT block [done] (AllowDone).
    let mut p2_only = CouncilState::new(head.to_owned(), 1, expected).expect("init p2");
    let mut j1_p2 = clean_judge_submission("judge-1", ModelFamily::Google, 4);
    j1_p2.findings.push(CouncilFinding {
        id: "f-nit-1".to_owned(),
        severity: FindingSeverity::P2,
        file: "src/core/council.rs".to_owned(),
        line: Some(15),
        mechanism: "Minor naming polish".to_owned(),
        trigger_scenario: None,
        root_cause: None,
        suggested_fix: None,
        rule5_tag: Rule5Tag::None,
    });
    p2_only.submit_judge(j1_p2).expect("j1");
    p2_only
        .submit_judge(clean_judge_submission("judge-2", ModelFamily::Anthropic, 3))
        .expect("j2");
    p2_only
        .submit_trace_audit(TraceAuditSubmission {
            entries: vec![TriageEntry {
                finding_id: "f-nit-1".to_owned(),
                judge_id: "judge-1".to_owned(),
                severity: FindingSeverity::P2,
                disposition: TriageDisposition::Concede,
                rationale: "Non-blocking nit".to_owned(),
                appeal_bullets: vec![],
            }],
        })
        .expect("p2 trace audit");
    assert!(
        matches!(
            p2_only.evaluate_gate(true),
            CouncilGateDecision::AllowDone { .. }
        ),
        "P2-only finding must allow [done], got {:?}",
        p2_only.evaluate_gate(true)
    );
}

#[tokio::test]
async fn inv_c2_6_live_broker_council_submit_gate_wiring_and_cold_reopen_fail_closed() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("live-council-repo");
    init_temp_git_repo(&repo);
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("src/lib.rs"), "pub fn v() -> u32 { 1 }\n").unwrap();
    let _base_sha = commit_all(&repo, "base commit");

    let run_dir = tmp.path().join("live-run");
    let head_sha: String;

    {
        let (broker, _coord_token) =
            SwarmBroker::open(repo.clone(), run_dir.clone()).expect("open live broker");
        broker.set_proof_tier(ProofTier::Fast).expect("fast tier");
        let broker = Arc::new(broker);

        // Add builder, reviewer (to satisfy non-council Hard Gates), 2 blind judges, and trace-auditor.
        let bld = broker
            .add_worker(
                &MemberName::coordinator(),
                AddWorkerParams {
                    name: "builder-1".to_owned(),
                    role: RoleId::Builder,
                    model: Some("neon".to_owned()),
                    workspace: WorkspaceMode::Share,
                    brief: "implement change".to_owned(),
                    channels: vec![],
                    fork: None,
                    owned_paths: vec![],
                },
            )
            .expect("add builder");
        let rev = broker
            .add_worker(
                &MemberName::coordinator(),
                AddWorkerParams {
                    name: "reviewer-1".to_owned(),
                    role: RoleId::Reviewer,
                    model: Some("opus".to_owned()),
                    workspace: WorkspaceMode::Inherit,
                    brief: "review change".to_owned(),
                    channels: vec![],
                    fork: None,
                    owned_paths: vec![],
                },
            )
            .expect("add reviewer");

        // Land a real commit and satisfy all non-council Hard Gates (FullCheck + whole-run signoff).
        let wt = broker.member_workspace_path(&bld.name).expect("builder wt");
        fs::write(wt.join("src/lib.rs"), "pub fn v() -> u32 { 2 }\n").unwrap();
        let _ = commit_all(&wt, "feature change");
        broker
            .record_qa_signoff(
                &rev.name,
                Some(&bld.name),
                true,
                "approved",
                "checked",
                vec![],
            )
            .expect("builder signoff + merge");
        broker
            .record_qa_signoff(&rev.name, None, true, "whole run ok", "checked", vec![])
            .expect("whole-run signoff");
        broker
            .run_checks(&rev.name, None, true, None)
            .expect("full check pass");

        // Precondition: BEFORE starting a council, completion gate passes cleanly.
        let pre_gate = broker.evaluate_completion_gate(None).expect("pre gate");
        assert!(
            pre_gate.passed,
            "precondition: all non-council Hard Gates must pass before starting council: {pre_gate:?}"
        );

        head_sha = broker.current_head_sha().expect("current HEAD sha");

        let j1 = broker
            .add_worker(
                &MemberName::coordinator(),
                AddWorkerParams {
                    name: "council-judge-1".to_owned(),
                    role: RoleId::Reviewer,
                    model: Some("carbon".to_owned()),
                    workspace: WorkspaceMode::Inherit,
                    brief: "blind judge 1".to_owned(),
                    channels: vec![],
                    fork: None,
                    owned_paths: vec![],
                },
            )
            .expect("add judge-1");
        let j2 = broker
            .add_worker(
                &MemberName::coordinator(),
                AddWorkerParams {
                    name: "council-judge-2".to_owned(),
                    role: RoleId::Reviewer,
                    model: Some("opus".to_owned()),
                    workspace: WorkspaceMode::Inherit,
                    brief: "blind judge 2".to_owned(),
                    channels: vec![],
                    fork: None,
                    owned_paths: vec![],
                },
            )
            .expect("add judge-2");
        let auditor = broker
            .add_worker(
                &MemberName::coordinator(),
                AddWorkerParams {
                    name: "trace-auditor".to_owned(),
                    role: RoleId::Reviewer,
                    model: Some("opus".to_owned()),
                    workspace: WorkspaceMode::Inherit,
                    brief: "stage 2 trace auditor".to_owned(),
                    channels: vec![],
                    fork: None,
                    owned_paths: vec![],
                },
            )
            .expect("add trace-auditor");

        // Start active 2-judge council on HEAD -> gate MUST now fail (Pending)!
        broker
            .start_council(
                head_sha.clone(),
                1,
                vec!["council-judge-1".to_owned(), "council-judge-2".to_owned()],
            )
            .expect("start_council");
        let pending_gate = broker.evaluate_completion_gate(None).expect("pending gate");
        assert!(
            !pending_gate.passed,
            "active council before judge submissions MUST block completion gate: {pending_gate:?}"
        );

        let router = build_mcp_router(Arc::clone(&broker));

        // 1. Valid Stage 1 submission from council-judge-1 raising a P1 -> accepted (`isError == false`).
        let mut j1_payload = clean_judge_submission("council-judge-1", ModelFamily::Google, 14);
        j1_payload.findings.push(p1_finding(
            "f-live-p1",
            "src/lib.rs",
            1,
            "Missing bounds check in v()",
        ));
        let mut j1_args = serde_json::to_value(&j1_payload).unwrap();
        j1_args["stage"] = json!("judge");
        let (st, r1) = post_mcp(
            &router,
            &j1.auth_token,
            "tools/call",
            json!({ "name": "council_submit", "arguments": j1_args }),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(
            r1["result"]["isError"],
            json!(false),
            "valid Stage 1 council_submit must succeed: {r1}"
        );

        // 2. Malformed Stage 1 payload (4 strengths + sum > 100) -> rejected (`isError == true`).
        let mut bad_sub = clean_judge_submission("council-judge-2", ModelFamily::Anthropic, 0);
        bad_sub.strengths = vec![
            "a".to_owned(),
            "b".to_owned(),
            "c".to_owned(),
            "d".to_owned(),
        ];
        bad_sub
            .category_scores
            .insert("Spec & Product".to_owned(), 50);
        let mut bad_args = serde_json::to_value(&bad_sub).unwrap();
        bad_args["stage"] = json!("judge");
        let (_, r_bad) = post_mcp(
            &router,
            &j2.auth_token,
            "tools/call",
            json!({ "name": "council_submit", "arguments": bad_args }),
        )
        .await;
        assert_eq!(
            r_bad["result"]["isError"],
            json!(true),
            "malformed Stage 1 payload must return isError=true: {r_bad}"
        );

        // 3. Spoofed judge_id: council-judge-2 sending judge_id="council-judge-1" -> rejected!
        let mut spoof_args = serde_json::to_value(clean_judge_submission(
            "council-judge-1",
            ModelFamily::Anthropic,
            3,
        ))
        .unwrap();
        spoof_args["stage"] = json!("judge");
        let (_, r_spoof) = post_mcp(
            &router,
            &j2.auth_token,
            "tools/call",
            json!({ "name": "council_submit", "arguments": spoof_args }),
        )
        .await;
        assert_eq!(
            r_spoof["result"]["isError"],
            json!(true),
            "spoofed judge_id mismatching bearer token identity must be rejected: {r_spoof}"
        );

        // 4. Judge trying to submit Stage 2 trace_audit -> rejected!
        let (_, r_role) = post_mcp(
            &router,
            &j2.auth_token,
            "tools/call",
            json!({
                "name": "council_submit",
                "arguments": { "stage": "trace_audit", "entries": [] }
            }),
        )
        .await;
        assert_eq!(
            r_role["result"]["isError"],
            json!(true),
            "blind council judge must not submit stage=trace_audit: {r_role}"
        );

        // 5. Valid Stage 1 submission from council-judge-2 -> accepted.
        let mut j2_args = serde_json::to_value(clean_judge_submission(
            "council-judge-2",
            ModelFamily::Anthropic,
            3,
        ))
        .unwrap();
        j2_args["stage"] = json!("judge");
        let (_, r2) = post_mcp(
            &router,
            &j2.auth_token,
            "tools/call",
            json!({ "name": "council_submit", "arguments": j2_args }),
        )
        .await;
        assert_eq!(
            r2["result"]["isError"],
            json!(false),
            "valid Stage 1 council-judge-2 submit must succeed: {r2}"
        );

        // 6. Trace auditor marks f-live-p1 as CONCEDE -> completion gate MUST STILL FAIL!
        let (_, r_audit) = post_mcp(
            &router,
            &auditor.auth_token,
            "tools/call",
            json!({
                "name": "council_submit",
                "arguments": {
                    "stage": "trace_audit",
                    "entries": [{
                        "finding_id": "f-live-p1",
                        "judge_id": "council-judge-1",
                        "severity": "p1",
                        "disposition": "concede",
                        "rationale": "Confirmed missing bounds check",
                        "appeal_bullets": []
                    }]
                }
            }),
        )
        .await;
        assert_eq!(
            r_audit["result"]["isError"],
            json!(false),
            "trace-auditor CONCEDE submit must succeed: {r_audit}"
        );

        let blocked_gate = broker.evaluate_completion_gate(None).expect("blocked gate");
        assert!(
            !blocked_gate.passed,
            "live broker completion gate MUST block [done] on surviving CONCEDE P1: {blocked_gate:?}"
        );
    }
    // Broker dropped completely (cold teardown).

    // 7. Cold reopen on the exact same run_dir: Stage 1 submissions survive AND gate fails closed!
    {
        let (reopened, _) =
            SwarmBroker::open(repo, run_dir).expect("cold reopen broker mid-council");
        let persisted_state = reopened
            .get_council_state()
            .expect("load council state")
            .expect("active council state must survive broker restart");
        assert_eq!(persisted_state.head_sha, head_sha);
        assert!(
            persisted_state
                .judge_submissions
                .contains_key("council-judge-1")
                && persisted_state
                    .judge_submissions
                    .contains_key("council-judge-2"),
            "Stage 1 submissions must survive cold broker reopen: {:?}",
            persisted_state.judge_submissions.keys().collect::<Vec<_>>()
        );
        let reopened_gate = reopened
            .evaluate_completion_gate(None)
            .expect("reopened gate");
        assert!(
            !reopened_gate.passed,
            "broker restart mid-council MUST fail closed: {reopened_gate:?}"
        );
    }
}
