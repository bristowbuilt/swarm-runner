//! PDD Specification for Ticket T1 (`feat-spec-council`):
//! Lightweight Parallel `/council` Spec Review on Every `standard`/`formal` Ticket
//! + Cross-Family Spec Reviewer.
//!
//! Invariants:
//! - INV-SC-1: `select_spec_reviewer(models_config, spec_author_target, healthy_providers)`
//!   reuses the same model-family classification and resolvable-target discipline as
//!   `select_whole_run_reviewer` (never choosing targets hidden only in another role's fallbacks
//!   and never silently substituting an unavailable or unconfigured provider): picks a distinct
//!   flagship model family from `@spec-author` whenever `>= 2` healthy distinct families exist,
//!   falls back cleanly with a non-empty `fallback_note` when only 1 healthy family exists, and
//!   wires into `SwarmBroker` worker model resolution for `@reviewer` without regressing
//!   `whole-run-reviewer` selection.
//! - INV-SC-2: `CouncilConfig` exposes `spec_council: bool` (default `true`) and
//!   `spec_council_max_delegates: usize` (default `3`, clamped `2..=3` via
//!   `effective_spec_council_max_delegates`), CLI `swarm-runner run` exposes `--no-spec-council`
//!   persisted in `run.db` `meta` across cold reopen with C0 explicit override precedence, and
//!   `resolve_spec_council_trigger(proof_tier, workflow_mode, cli_no_spec_council,
//!   config_spec_council)` is Active on every `Standard` and `Formal` ticket in `Standard` mode
//!   and Off on `Fast`, `quick_fix`, `design_iteration`, `--no-spec-council`, or
//!   `council.spec_council = false`.
//! - INV-SC-3: Dedicated `packs/roles/spec-challenger.md` has byte-for-byte Tier-3 embedded
//!   parity and 3-tier `.swarm/roles/spec-challenger.md` repo override via
//!   `PacksLoader::load_spec_challenger_persona`; `build_member_system_prompt` routes
//!   `spec-council-*` (`is_spec_challenger_name`) exclusively to `spec-challenger.md` (NEVER
//!   `reviewer.md`, NEVER `council-judge.md`, omitting playbooks/jigs/checker `run_check` rules);
//!   `coordinator.md` and `reviewer.md` document `spec_start` + single-gatekeeper synthesis; and
//!   the MCP blind/read-only guard blocks `read_board`, `pdd`, `run_check`, `verify`, and all
//!   non-`spec_review` tools/stages while allowing only `council_submit{stage:"spec_review"}`.
//! - INV-SC-4: Live `SwarmBroker` + `/mcp` end-to-end: `council_submit{stage:"spec_start"}`
//!   (coordinator-only) spawns 2..=3 distinct-family parallel `spec-council-*` delegates in an
//!   out-of-repo `.swarm/`-free blind snapshot containing `.council-diff/CHANGED_FILES.txt` and
//!   `.council-diff/DIFF.patch` (excluding `.swarm/**`); `stage:"spec_review"` enforces
//!   bearer-token identity binding (`actor == delegate_id`), rejects `score_out_of_10 > 10`,
//!   `findings.len() > 3`, and `.swarm/**` paths without poisoning persisted state; persists
//!   per-`spec_id` `SpecCouncilState` cleanly across cold broker reopen and multi-spec batches;
//!   synthesizes and posts a compact deduplicated advisory packet to `@reviewer` once all
//!   delegates submit; keeps `@reviewer` as the sole caller of `approve_invariants` (rejecting
//!   delegates at both MCP and broker layers with zero schema change to `PddSpec.sign_off`); and
//!   degrades cleanly to `SingleFamilySkipped` when only 1 healthy family exists.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "PDD acceptance specification asserts exact pass and fail paths explicitly"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use clap::Parser;
use proptest::prelude::*;
use proptest::test_runner::{Config as ProptestConfig, RngSeed};
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

use swarm_runner::adapters::broker::{AddWorkerParams, SwarmBroker};
use swarm_runner::adapters::config::{load_effective_models_config, save_global_models_config};
use swarm_runner::adapters::jev::classify_and_apply_launch;
use swarm_runner::adapters::mcp::build_mcp_router;
use swarm_runner::adapters::packs_loader::PacksLoader;
use swarm_runner::adapters::supervisor::build_member_system_prompt;
use swarm_runner::cli::{Cli, launch_overrides_from_cli};
use swarm_runner::core::council::{
    DEFAULT_SPEC_COUNCIL_MAX_DELEGATES, MAX_SPEC_COUNCIL_DELEGATES, MAX_SPEC_COUNCIL_FINDINGS,
    MAX_SPEC_COUNCIL_SCORE, MIN_SPEC_COUNCIL_DELEGATES, SpecCouncilFinding,
    SpecCouncilFindingCategory, SpecCouncilPanelSelection, SpecCouncilStatus,
    SpecCouncilTriggerDecision, SpecReviewSubmission, check_spec_challenger_mcp_access,
    is_spec_challenger_name, resolve_spec_council_trigger, select_spec_council_delegates,
};
use swarm_runner::core::jev::DeterministicDiffTriggers;
use swarm_runner::core::providers::{
    CouncilConfig, FailoverConfig, ModelFamily, ModelsConfig, ProviderId, RoleModelTarget,
    classify_model_family, select_spec_reviewer,
};
use swarm_runner::core::types::{MemberName, ProofTier, RoleId, Seq, WorkflowMode, WorkspaceMode};

fn fixed_proptest_config(seed: u64) -> ProptestConfig {
    ProptestConfig {
        cases: 256,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(seed),
        ..ProptestConfig::default()
    }
}

fn packs_roles_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("packs/roles")
}

fn member(name: &str) -> MemberName {
    MemberName::parse_any(name).expect("valid member name")
}

fn add_ticket_worker(
    broker: &SwarmBroker,
    name: &str,
    role: RoleId,
    brief: &str,
    ticket: Option<&str>,
) -> swarm_runner::adapters::broker::AddedWorker {
    broker
        .add_worker_on_ticket_with_options(
            &MemberName::coordinator(),
            AddWorkerParams {
                name: name.to_owned(),
                role,
                brief: brief.to_owned(),
                model: None,
                workspace: WorkspaceMode::Inherit,
                channels: vec![],
                fork: None,
                owned_paths: vec![],
            },
            ticket,
            true,
        )
        .expect("add worker")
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

fn three_family_models_config(max_delegates: usize) -> ModelsConfig {
    let mut roles = BTreeMap::new();
    roles.insert(
        "reviewer".to_owned(),
        target("claude", "claude", "claude-opus-4-6"),
    );
    roles.insert(
        "spec-author".to_owned(),
        target("acp", "antigravity", "neon"),
    );
    roles.insert(
        "builder".to_owned(),
        target("codex", "codex", "gpt-5.3-codex"),
    );
    ModelsConfig {
        defaults: target("claude", "claude", "claude-opus-4-6"),
        roles,
        failover: FailoverConfig::default(),
        council: CouncilConfig {
            spec_council: true,
            spec_council_max_delegates: max_delegates,
            ..CouncilConfig::default()
        },
        ..ModelsConfig::default()
    }
}

fn single_family_claude_config() -> ModelsConfig {
    let opus = target("claude", "claude", "claude-opus-4-6");
    let mut roles = BTreeMap::new();
    roles.insert("reviewer".to_owned(), opus.clone());
    roles.insert("spec-author".to_owned(), opus.clone());
    roles.insert("builder".to_owned(), opus.clone());
    ModelsConfig {
        defaults: opus,
        roles,
        failover: FailoverConfig::default(),
        council: CouncilConfig::default(),
        ..ModelsConfig::default()
    }
}

fn write_f(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("mkdir parent");
    }
    fs::write(path, body).expect("write file");
}

/// Cross-platform hermetic git initializer persisting LF endings in `.git/config`.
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
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init", "-q"]);
    run_git(&["config", "core.autocrlf", "false"]);
    run_git(&["config", "core.eol", "lf"]);
    run_git(&["config", "user.email", "spec-council@local"]);
    run_git(&["config", "user.name", "Spec Council Test"]);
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
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    run_git(&["add", "-A"]);
    run_git(&["commit", "-q", "-m", msg]);
    run_git(&["rev-parse", "HEAD"])
}

fn contains_any_ci(haystack_lower: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| haystack_lower.contains(n))
}

fn load_tier3_role_persona(role: RoleId) -> String {
    let tmp = TempDir::new().expect("tempdir for tier-3 fallback");
    let empty_target = tmp.path().join("empty-target");
    fs::create_dir_all(&empty_target).expect("mkdir empty target");
    let loader = PacksLoader::new(tmp.path().join("nonexistent-packs"));
    loader.load_role_persona(&empty_target, role)
}

fn load_tier3_spec_challenger_persona() -> String {
    let tmp = TempDir::new().expect("tempdir for tier-3 spec-challenger fallback");
    let empty_target = tmp.path().join("empty-target");
    fs::create_dir_all(&empty_target).expect("mkdir empty target");
    let loader = PacksLoader::new(tmp.path().join("nonexistent-packs"));
    loader.load_spec_challenger_persona(&empty_target)
}

struct SpecSnapshotCleanupGuard<'a>(&'a SwarmBroker);

impl Drop for SpecSnapshotCleanupGuard<'_> {
    fn drop(&mut self) {
        self.0.cleanup_spec_council_snapshots();
    }
}

async fn mcp_call(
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
        .body(Body::from(serde_json::to_vec(&body).expect("json body")))
        .expect("build request");
    let resp = router.clone().oneshot(req).await.expect("oneshot");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    let val: Value = serde_json::from_slice(&bytes).expect("parse json");
    (status, val)
}

fn mcp_is_error(resp: &Value) -> bool {
    resp.get("error").is_some()
        || resp
            .pointer("/result/isError")
            .and_then(Value::as_bool)
            .unwrap_or(false)
}

// =========================================================================
// INV-SC-1: Cross-Family Spec Reviewer (`select_spec_reviewer` + Broker)
// =========================================================================

#[test]
fn inv_sc_1_select_spec_reviewer_unit_and_no_fallback_substitution() {
    // 1. Two-family config where both spec-author and reviewer default to Anthropic,
    //    while builder uses OpenAI -> select_spec_reviewer must pick OpenAI (distinct family).
    let opus = target("claude", "claude", "claude-opus-4-6");
    let codex = target("codex", "codex", "gpt-5.3-codex");
    let mut roles = BTreeMap::new();
    roles.insert("spec-author".to_owned(), opus.clone());
    roles.insert("reviewer".to_owned(), opus.clone());
    roles.insert("builder".to_owned(), codex.clone());
    let two_fam = ModelsConfig {
        defaults: opus.clone(),
        roles,
        ..ModelsConfig::default()
    };

    let sel = select_spec_reviewer(
        &two_fam,
        &opus,
        Some(&[ProviderId::Claude, ProviderId::Codex]),
    )
    .expect("two healthy distinct families must succeed");
    assert_eq!(sel.spec_author_family, ModelFamily::Anthropic);
    assert_eq!(sel.selected_family, ModelFamily::OpenAi);
    assert_eq!(sel.target, codex);
    assert!(sel.cross_family);
    assert!(
        sel.fallback_note.is_none(),
        "cross-family selection must not carry a fallback note"
    );

    // 2. Three-family config where reviewer is ALREADY distinct from spec-author ->
    //    preserves reviewer's configured target first.
    let three_fam = three_family_models_config(3);
    let neon = target("acp", "antigravity", "neon");
    let rev_sel = select_spec_reviewer(
        &three_fam,
        &neon,
        Some(&[
            ProviderId::Claude,
            ProviderId::Antigravity,
            ProviderId::Codex,
        ]),
    )
    .expect("three healthy families must succeed");
    assert_eq!(rev_sel.spec_author_family, ModelFamily::Google);
    assert_eq!(rev_sel.selected_family, ModelFamily::Anthropic);
    assert_eq!(rev_sel.target.model, "claude-opus-4-6");
    assert!(rev_sel.cross_family);
    assert!(rev_sel.fallback_note.is_none());

    // 3. When the other configured family is NOT healthy, never silently substitute it:
    //    fall back cleanly to the single healthy family with a non-empty fallback_note.
    let single_healthy = select_spec_reviewer(&two_fam, &opus, Some(&[ProviderId::Claude]))
        .expect("single healthy family must fall back cleanly");
    assert_eq!(single_healthy.spec_author_family, ModelFamily::Anthropic);
    assert_eq!(single_healthy.selected_family, ModelFamily::Anthropic);
    assert_eq!(single_healthy.target.provider, "claude");
    assert!(!single_healthy.cross_family);
    assert!(
        single_healthy
            .fallback_note
            .as_deref()
            .is_some_and(|n| !n.trim().is_empty()),
        "single-family fallback must carry an explicit non-empty fallback_note"
    );

    // 4. Zero healthy configured providers -> explicit Err (never invent an unconfigured target).
    assert!(
        select_spec_reviewer(&two_fam, &opus, Some(&[])).is_err(),
        "empty healthy_providers must return Err"
    );
    assert!(
        select_spec_reviewer(&two_fam, &opus, Some(&[ProviderId::Antigravity])).is_err(),
        "healthy provider absent from ModelsConfig must return Err instead of substituting"
    );

    // 5. Resolvable-target discipline: a cross-family target hidden ONLY in another role's
    //    `fallbacks` must NOT be chosen because `configured_target` cannot resolve it at turn time.
    let mut fallback_only_roles = BTreeMap::new();
    fallback_only_roles.insert("reviewer".to_owned(), opus.clone());
    fallback_only_roles.insert("spec-author".to_owned(), opus.clone());
    let mut builder_with_fallback = target("claude", "claude", "claude-sonnet-4-6");
    builder_with_fallback.fallbacks = vec![neon];
    fallback_only_roles.insert("builder".to_owned(), builder_with_fallback);
    let fallback_only_cfg = ModelsConfig {
        defaults: opus.clone(),
        roles: fallback_only_roles,
        ..ModelsConfig::default()
    };
    let fb_sel = select_spec_reviewer(
        &fallback_only_cfg,
        &opus,
        Some(&[ProviderId::Claude, ProviderId::Antigravity]),
    )
    .expect("fallback-only config must still fall back to healthy primary target");
    assert_eq!(fb_sel.selected_family, ModelFamily::Anthropic);
    assert!(
        !fb_sel.cross_family,
        "must not select an unresolvable target from another role's fallbacks"
    );
    assert!(
        fb_sel
            .fallback_note
            .as_deref()
            .is_some_and(|n| !n.trim().is_empty())
    );
}

#[test]
fn inv_sc_1_select_spec_reviewer_proptest() {
    let pool: [RoleModelTarget; 4] = [
        target("claude", "claude", "claude-opus-4-6"),
        target("acp", "antigravity", "neon"),
        target("codex", "codex", "gpt-5.3-codex"),
        target("claude", "claude", "claude-sonnet-4-6"),
    ];
    let providers_pool: [ProviderId; 3] = [
        ProviderId::Claude,
        ProviderId::Antigravity,
        ProviderId::Codex,
    ];

    let mut runner =
        proptest::test_runner::TestRunner::new(fixed_proptest_config(0x5EED_5C01_0001));
    let strat = (
        0usize..4,
        0usize..4,
        0usize..4,
        0usize..4,
        0usize..4,
        proptest::collection::vec(any::<bool>(), 3),
    );
    runner
        .run(
            &strat,
            |(def_i, rev_i, spec_i, bld_i, author_i, healthy_mask)| {
                let mut roles = BTreeMap::new();
                roles.insert("reviewer".to_owned(), pool[rev_i].clone());
                roles.insert("spec-author".to_owned(), pool[spec_i].clone());
                roles.insert("builder".to_owned(), pool[bld_i].clone());
                let cfg = ModelsConfig {
                    defaults: pool[def_i].clone(),
                    roles,
                    ..ModelsConfig::default()
                };
                let spec_author_target = &pool[author_i];
                let author_fam =
                    classify_model_family(&spec_author_target.provider, &spec_author_target.model);

                let healthy: Vec<ProviderId> = providers_pool
                    .iter()
                    .zip(healthy_mask.iter())
                    .filter_map(|(p, &ok)| ok.then_some(*p))
                    .collect();

                let primary_candidates = [&pool[rev_i], &pool[def_i], &pool[spec_i], &pool[bld_i]];
                let healthy_primary: Vec<&RoleModelTarget> = primary_candidates
                    .into_iter()
                    .filter(|c| {
                        healthy
                            .iter()
                            .any(|p| p.as_str().eq_ignore_ascii_case(c.provider.as_str()))
                    })
                    .collect();

                let res = select_spec_reviewer(&cfg, spec_author_target, Some(&healthy));
                if healthy_primary.is_empty() {
                    prop_assert!(
                        res.is_err(),
                        "must return Err when no configured primary target is healthy"
                    );
                } else {
                    let sel = res.expect("must succeed when >=1 configured target is healthy");
                    prop_assert!(
                        healthy_primary.iter().any(|c| **c == sel.target),
                        "selected target {:?} must be drawn strictly from healthy primary targets",
                        sel.target
                    );
                    let actual_fam = classify_model_family(&sel.target.provider, &sel.target.model);
                    prop_assert_eq!(&sel.selected_family, &actual_fam);
                    prop_assert_eq!(&sel.spec_author_family, &author_fam);
                    prop_assert_eq!(sel.cross_family, sel.selected_family != author_fam);

                    let distinct_exists = healthy_primary
                        .iter()
                        .any(|c| classify_model_family(&c.provider, &c.model) != author_fam);
                    if distinct_exists {
                        prop_assert!(sel.cross_family);
                        prop_assert!(sel.fallback_note.is_none());
                    } else {
                        prop_assert!(!sel.cross_family);
                        prop_assert!(
                            sel.fallback_note
                                .as_deref()
                                .is_some_and(|n| !n.trim().is_empty())
                        );
                    }
                }
                Ok(())
            },
        )
        .expect("select_spec_reviewer proptest failed");
}

#[test]
fn inv_sc_1_broker_spawns_cross_family_ticket_reviewer_against_spec_author() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    init_temp_git_repo(&repo);
    write_f(&repo.join("README.md"), "# Spec Council Test\n");
    commit_all(&repo, "init");

    // 1. Both spec-author and reviewer configured to Anthropic, while builder is OpenAI.
    //    When @spec-author is added first, adding @reviewer-t1 must auto-select OpenAI!
    let opus = target("claude", "claude", "claude-opus-4-6");
    let codex = target("codex", "codex", "gpt-5.3-codex");
    let mut roles = BTreeMap::new();
    roles.insert("spec-author".to_owned(), opus.clone());
    roles.insert("reviewer".to_owned(), opus.clone());
    roles.insert("builder".to_owned(), codex);
    let multi_cfg = ModelsConfig {
        defaults: opus,
        roles,
        ..ModelsConfig::default()
    };

    let (broker, _) = SwarmBroker::open_in_memory_with_models_config(
        repo.clone(),
        tmp.path().join("run-multi"),
        multi_cfg.clone(),
    )
    .expect("open multi-family broker");

    add_ticket_worker(
        &broker,
        "spec-author",
        RoleId::SpecAuthor,
        "Author T1 spec",
        Some("t1"),
    );
    let rev = add_ticket_worker(
        &broker,
        "reviewer-t1",
        RoleId::Reviewer,
        "Review T1 spec",
        Some("t1"),
    );

    let rev_default = multi_cfg.resolve(RoleId::Reviewer);
    let rev_target = multi_cfg
        .configured_target(&rev_default, &rev.model)
        .expect("reviewer model must resolve to a configured target");
    assert_eq!(
        classify_model_family(&rev_target.provider, &rev_target.model),
        ModelFamily::OpenAi,
        "ticket reviewer must automatically pick a distinct family from @spec-author (got {})",
        rev.model
    );

    // 2. Single-family config falls back cleanly to Anthropic without failing spawn.
    let single_cfg = single_family_claude_config();
    let (single_broker, _) = SwarmBroker::open_in_memory_with_models_config(
        repo,
        tmp.path().join("run-single"),
        single_cfg,
    )
    .expect("open single-family broker");
    add_ticket_worker(
        &single_broker,
        "spec-author",
        RoleId::SpecAuthor,
        "Author spec",
        Some("t1"),
    );
    let single_rev = add_ticket_worker(
        &single_broker,
        "reviewer-t1",
        RoleId::Reviewer,
        "Review spec",
        Some("t1"),
    );
    assert_eq!(single_rev.model, "claude-opus-4-6");
}

// =========================================================================
// INV-SC-2: Config, Clamping, CLI `--no-spec-council`, Persistence & Trigger
// =========================================================================

#[test]
fn inv_sc_2_council_config_spec_fields_clamping_and_toml_roundtrip() {
    assert_eq!(MIN_SPEC_COUNCIL_DELEGATES, 2);
    assert_eq!(MAX_SPEC_COUNCIL_DELEGATES, 3);
    assert_eq!(DEFAULT_SPEC_COUNCIL_MAX_DELEGATES, 3);

    let default_cfg = CouncilConfig::default();
    assert!(default_cfg.spec_council);
    assert_eq!(default_cfg.spec_council_max_delegates, 3);
    assert_eq!(default_cfg.effective_spec_council_max_delegates(), 3);
    assert!(default_cfg.validate().is_ok());

    for (raw, expected) in [(0, 2), (1, 2), (2, 2), (3, 3), (4, 3), (99, 3)] {
        let cfg = CouncilConfig {
            spec_council_max_delegates: raw,
            ..CouncilConfig::default()
        };
        assert_eq!(
            cfg.effective_spec_council_max_delegates(),
            expected,
            "spec_council_max_delegates={raw} must clamp to {expected}"
        );
    }

    // Legacy TOML without spec_council fields deserializes cleanly to defaults.
    let legacy: CouncilConfig = toml::from_str("enabled = true\nmax_judges = 2\n")
        .expect("legacy [council] TOML must deserialize");
    assert!(legacy.spec_council);
    assert_eq!(legacy.spec_council_max_delegates, 3);
    assert_eq!(legacy.effective_spec_council_max_delegates(), 3);

    // Full save/load round-trip preserves explicit spec_council settings.
    let tmp = TempDir::new().expect("tempdir");
    let hub_home = tmp.path().join("hub-home");
    let custom = ModelsConfig {
        council: CouncilConfig {
            spec_council: false,
            spec_council_max_delegates: 2,
            ..CouncilConfig::default()
        },
        ..ModelsConfig::default()
    };
    save_global_models_config(&hub_home, &custom).expect("save models.toml");
    let (loaded, _) = load_effective_models_config(None, &hub_home, None).expect("load models");
    assert!(!loaded.council.spec_council);
    assert_eq!(loaded.council.spec_council_max_delegates, 2);
    assert_eq!(loaded.council.effective_spec_council_max_delegates(), 2);
}

#[tokio::test]
async fn inv_sc_2_cli_no_spec_council_flag_and_run_db_meta_persistence() {
    // B5: `--no-spec-council` flows through the real `launch_overrides_from_cli` -> `LaunchOverrides`
    // -> `classify_and_apply_launch` pipeline (the exact path `cmd_run` -> `supervisor.run_with_overrides` uses).
    let default_cli = Cli::try_parse_from(["swarm-runner", "run", "Ship feature"])
        .expect("parse default run CLI");
    let default_overrides =
        launch_overrides_from_cli(&default_cli).expect("extract default launch overrides");
    assert_eq!(
        default_overrides.spec_council, None,
        "default `swarm-runner run` must leave LaunchOverrides::spec_council as None"
    );

    let disabled_cli = Cli::try_parse_from([
        "swarm-runner",
        "run",
        "Ship feature",
        "--proof-tier",
        "formal",
        "--no-jev",
        "--no-spec-council",
    ])
    .expect("parse --no-spec-council CLI");
    let disabled_overrides =
        launch_overrides_from_cli(&disabled_cli).expect("extract --no-spec-council overrides");
    assert_eq!(
        disabled_overrides.spec_council,
        Some(false),
        "`--no-spec-council` must map to LaunchOverrides::spec_council = Some(false)"
    );

    // Persisted run.db meta override via `classify_and_apply_launch` survives cold reopen,
    // enforces C0 precedence, and is honored by `launch_spec_council` (B2).
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    init_temp_git_repo(&repo);
    write_f(&repo.join("README.md"), "# Test\n");
    let spec_sha = commit_all(&repo, "init");
    let run_dir = tmp.path().join("run-persist");
    let hub_home = tmp.path().join("hub-home");

    {
        let (broker, _) = SwarmBroker::open_with_models_config(
            repo.clone(),
            run_dir.clone(),
            three_family_models_config(3),
        )
        .expect("open broker");
        let _cleanup = SpecSnapshotCleanupGuard(&broker);

        assert_eq!(
            broker
                .get_spec_council_override()
                .expect("read default override"),
            None
        );

        // Apply CLI overrides through the exact launch pipeline used by `cmd_run`.
        classify_and_apply_launch(
            &broker,
            &hub_home,
            "Ship feature",
            &disabled_overrides,
            &DeterministicDiffTriggers::default(),
        )
        .await
        .expect("classify_and_apply_launch with --no-jev --no-spec-council");

        assert_eq!(
            broker.get_spec_council_override().expect("read override"),
            Some(false),
            "classify_and_apply_launch must persist LaunchOverrides::spec_council=Some(false) in run.db"
        );
        assert!(
            !broker
                .resolve_spec_council_trigger()
                .expect("overridden trigger")
                .is_active(),
            "explicit --no-spec-council must override Formal + config spec_council=true (C0)"
        );

        // B2: `launch_spec_council` MUST respect the disabled trigger (no delegates, no state).
        let coord = MemberName::coordinator();
        let spec_author = add_ticket_worker(
            &broker,
            "spec-author",
            RoleId::SpecAuthor,
            "Author spec",
            Some("t1"),
        );
        broker
            .submit_pdd_spec(
                &spec_author.name,
                "pdd_override_off".to_owned(),
                vec!["INV-1".to_owned()],
                vec!["tests/off.rs".to_owned()],
                Some(ProofTier::Formal),
                Some("cargo test --test off".to_owned()),
                Some("cargo test --test off --no-run".to_owned()),
            )
            .expect("submit spec");

        let off_res = broker.launch_spec_council(
            &coord,
            "pdd_override_off",
            Some(&spec_sha),
            Some(&[ProviderId::Claude, ProviderId::Codex]),
        );
        if let Ok(ref val) = off_res {
            let st = val
                .get("status")
                .or_else(|| val.get("outcome"))
                .and_then(Value::as_str)
                .unwrap_or("");
            assert_eq!(
                st, "off",
                "launch_spec_council under --no-spec-council must return status='off' or Err, got {val}"
            );
        }
        assert!(
            !broker
                .list_members()
                .expect("members")
                .iter()
                .any(|m| is_spec_challenger_name(m.name.as_str())),
            "launch_spec_council under --no-spec-council must spawn 0 spec-council delegates"
        );
        assert_eq!(
            broker
                .get_spec_council_state("pdd_override_off")
                .expect("read state"),
            None,
            "launch_spec_council under --no-spec-council must not persist a spec-council state"
        );
    }

    // Cold reopen from disk must preserve the override and keep spec council Off.
    let (reopened, _) =
        SwarmBroker::open_with_models_config(repo.clone(), run_dir, three_family_models_config(3))
            .expect("cold reopen broker");
    let _cleanup_reopened = SpecSnapshotCleanupGuard(&reopened);
    assert_eq!(
        reopened
            .get_spec_council_override()
            .expect("read reopened override"),
        Some(false)
    );
    assert!(
        !reopened
            .resolve_spec_council_trigger()
            .expect("reopened trigger")
            .is_active(),
        "persisted --no-spec-council override must survive cold reopen"
    );

    // Clearing the override restores Formal -> Active; switching to Fast disables trigger AND `launch_spec_council` (B2).
    reopened
        .set_spec_council_override(None)
        .expect("clear override");
    assert!(
        reopened
            .resolve_spec_council_trigger()
            .expect("restored formal trigger")
            .is_active()
    );
    reopened
        .set_proof_tier(ProofTier::Fast)
        .expect("set fast tier");
    assert!(
        !reopened
            .resolve_spec_council_trigger()
            .expect("fast tier trigger")
            .is_active()
    );
    let fast_res = reopened.launch_spec_council(
        &MemberName::coordinator(),
        "pdd_fast_off",
        Some(&spec_sha),
        Some(&[ProviderId::Claude, ProviderId::Codex]),
    );
    if let Ok(ref val) = fast_res {
        let st = val
            .get("status")
            .or_else(|| val.get("outcome"))
            .and_then(Value::as_str)
            .unwrap_or("");
        assert_eq!(
            st, "off",
            "launch_spec_council on ProofTier::Fast must return status='off' or Err, got {val}"
        );
    }
    assert!(
        !reopened
            .list_members()
            .expect("members")
            .iter()
            .any(|m| is_spec_challenger_name(m.name.as_str())),
        "launch_spec_council on ProofTier::Fast must spawn 0 spec-council delegates"
    );
    assert_eq!(
        reopened
            .get_spec_council_state("pdd_fast_off")
            .expect("read fast state"),
        None
    );

    // B2: `council.spec_council = false` in config must also keep `launch_spec_council` Off.
    let mut cfg_off = three_family_models_config(3);
    cfg_off.council.spec_council = false;
    let (cfg_off_broker, _) = SwarmBroker::open_in_memory_with_models_config(
        repo,
        tmp.path().join("run-cfg-off"),
        cfg_off,
    )
    .expect("open cfg-off broker");
    let cfg_off_res = cfg_off_broker.launch_spec_council(
        &MemberName::coordinator(),
        "pdd_cfg_off",
        Some(&spec_sha),
        Some(&[ProviderId::Claude, ProviderId::Codex]),
    );
    if let Ok(ref val) = cfg_off_res {
        let st = val
            .get("status")
            .or_else(|| val.get("outcome"))
            .and_then(Value::as_str)
            .unwrap_or("");
        assert_eq!(
            st, "off",
            "launch_spec_council with council.spec_council=false must return status='off' or Err, got {val}"
        );
    }
    assert!(
        !cfg_off_broker
            .list_members()
            .expect("members")
            .iter()
            .any(|m| is_spec_challenger_name(m.name.as_str())),
        "launch_spec_council with council.spec_council=false must spawn 0 delegates"
    );
    assert_eq!(
        cfg_off_broker
            .get_spec_council_state("pdd_cfg_off")
            .expect("read cfg-off state"),
        None
    );
}

#[test]
fn inv_sc_2_resolve_spec_council_trigger_matrix_and_proptest() {
    // Exhaustive truth table + seeded proptest.
    let tiers = [ProofTier::Fast, ProofTier::Standard, ProofTier::Formal];
    let modes = [
        WorkflowMode::Standard,
        WorkflowMode::QuickFix,
        WorkflowMode::DesignIteration,
    ];

    let mut runner =
        proptest::test_runner::TestRunner::new(fixed_proptest_config(0x5EED_5C02_0002));
    let strat = (0usize..3, 0usize..3, any::<bool>(), any::<bool>());
    runner
        .run(&strat, |(t_i, m_i, cli_no, cfg_on)| {
            let tier = tiers[t_i];
            let mode = modes[m_i];
            let decision = resolve_spec_council_trigger(tier, mode, cli_no, cfg_on);
            let expected_active = matches!(tier, ProofTier::Standard | ProofTier::Formal)
                && mode == WorkflowMode::Standard
                && !cli_no
                && cfg_on;
            prop_assert_eq!(decision.is_active(), expected_active);
            let reason = match &decision {
                SpecCouncilTriggerDecision::Active { reason }
                | SpecCouncilTriggerDecision::Off { reason } => reason,
            };
            prop_assert!(
                !reason.trim().is_empty(),
                "trigger decision must always include a non-empty reason"
            );
            Ok(())
        })
        .expect("resolve_spec_council_trigger proptest failed");

    // Delegate panel selection respects clamped 2..=3 bounds and distinct healthy families.
    let three_fam_3 = three_family_models_config(5); // clamped to 3
    let all_healthy = [
        ProviderId::Claude,
        ProviderId::Antigravity,
        ProviderId::Codex,
    ];
    let sel_3 = select_spec_council_delegates(&three_fam_3, &all_healthy);
    assert!(
        matches!(sel_3, SpecCouncilPanelSelection::Ready { .. }),
        "expected Ready with 3 delegates, got {sel_3:?}"
    );
    if let SpecCouncilPanelSelection::Ready { delegates } = sel_3 {
        assert_eq!(delegates.len(), 3, "5 must clamp to 3 delegates");
        let families: BTreeSet<ModelFamily> = delegates
            .iter()
            .map(|d| classify_model_family(&d.provider, &d.model))
            .collect();
        assert_eq!(
            families.len(),
            3,
            "all 3 selected delegates must be distinct model families"
        );
    }

    let three_fam_1 = three_family_models_config(1); // clamped to 2
    let sel_2 = select_spec_council_delegates(&three_fam_1, &all_healthy);
    assert!(
        matches!(sel_2, SpecCouncilPanelSelection::Ready { .. }),
        "expected Ready with 2 delegates, got {sel_2:?}"
    );
    if let SpecCouncilPanelSelection::Ready { delegates } = sel_2 {
        assert_eq!(delegates.len(), 2, "1 must clamp up to 2 delegates");
        let families: BTreeSet<ModelFamily> = delegates
            .iter()
            .map(|d| classify_model_family(&d.provider, &d.model))
            .collect();
        assert_eq!(families.len(), 2);
    }

    // Only 2 healthy families with max=3 -> selects 2 distinct families (never fakes a 3rd).
    let sel_two_healthy =
        select_spec_council_delegates(&three_fam_3, &[ProviderId::Claude, ProviderId::Codex]);
    assert!(
        matches!(sel_two_healthy, SpecCouncilPanelSelection::Ready { .. }),
        "expected Ready with 2 healthy delegates, got {sel_two_healthy:?}"
    );
    if let SpecCouncilPanelSelection::Ready { delegates } = sel_two_healthy {
        assert_eq!(delegates.len(), 2);
        let families: BTreeSet<ModelFamily> = delegates
            .iter()
            .map(|d| classify_model_family(&d.provider, &d.model))
            .collect();
        assert_eq!(families.len(), 2);
    }

    // Only 1 healthy family -> SingleFamilySkipped with non-empty reason.
    let sel_one_healthy = select_spec_council_delegates(&three_fam_3, &[ProviderId::Claude]);
    assert!(
        matches!(
            sel_one_healthy,
            SpecCouncilPanelSelection::SingleFamilySkipped { .. }
        ),
        "expected SingleFamilySkipped, got {sel_one_healthy:?}"
    );
    if let SpecCouncilPanelSelection::SingleFamilySkipped {
        available_families,
        reason,
    } = sel_one_healthy
    {
        assert_eq!(available_families, vec![ModelFamily::Anthropic]);
        assert_ne!(reason.trim(), "");
    }
}

// =========================================================================
// INV-SC-3: Dedicated `spec-challenger.md` Parity, Routing & MCP Blind Guard
// =========================================================================

#[test]
fn inv_sc_3_spec_challenger_role_tier3_parity_content_and_prompt_routing() {
    // 1. On-disk <-> Tier-3 embedded parity + verify_embedded_packs_available().
    let disk_path = packs_roles_dir().join("spec-challenger.md");
    assert!(
        disk_path.is_file(),
        "packs/roles/spec-challenger.md must exist on disk"
    );
    let on_disk = fs::read_to_string(&disk_path).expect("read packs/roles/spec-challenger.md");
    let tier3 = load_tier3_spec_challenger_persona();
    assert_eq!(
        on_disk, tier3,
        "packs/roles/spec-challenger.md must match Tier-3 EMBEDDED_ROLE_SPEC_CHALLENGER byte-for-byte"
    );
    assert!(PacksLoader::verify_embedded_packs_available());

    // 2. 3-tier repo override (.swarm/roles/spec-challenger.md) takes precedence over embedded.
    let tmp = TempDir::new().expect("tempdir");
    let override_repo = tmp.path().join("override-repo");
    let custom_persona = "# Role: Custom Spec Challenger Override\nUse custom rules.\n";
    write_f(
        &override_repo.join(".swarm/roles/spec-challenger.md"),
        custom_persona,
    );
    let fallback_loader = PacksLoader::new(tmp.path().join("nonexistent-packs"));
    assert_eq!(
        fallback_loader.load_spec_challenger_persona(&override_repo),
        custom_persona,
        "repo-local .swarm/roles/spec-challenger.md must override Tier-3 embedded persona"
    );

    // 3. Mandatory lean spec-challenger prompt content (all 4 blocking classes + no nits).
    let low = on_disk.to_ascii_lowercase();
    assert!(
        low.contains("authoritative") && low.contains("first"),
        "spec-challenger.md must instruct reading authoritative specs/contracts FIRST:\n{on_disk}"
    );
    assert!(
        on_disk.contains(".council-diff/"),
        "spec-challenger.md must instruct inspecting `.council-diff/`:\n{on_disk}"
    );
    assert!(
        on_disk.contains("/10")
            && contains_any_ci(
                &low,
                &["at most 3", "max 3", "maximum 3", "<= 3", "up to 3"]
            ),
        "spec-challenger.md must mandate a compact /10 score and at most 3 blocking findings:\n{on_disk}"
    );
    assert!(
        low.contains("file:line"),
        "spec-challenger.md must require `file:line` citations on blocking findings:\n{on_disk}"
    );
    assert!(
        low.contains("contradict"),
        "spec-challenger.md must cover (1) authoritative-spec contradiction:\n{on_disk}"
    );
    assert!(
        low.contains("hollow")
            && contains_any_ci(&low, &["lazy", "constant", "<=5", "5-line", "5 line"]),
        "spec-challenger.md must cover (2) hollow test (concrete <=5-line lazy/constant impl):\n{on_disk}"
    );
    assert!(
        contains_any_ci(&low, &["positive", "user-visible"])
            && contains_any_ci(&low, &["cold-reopen", "cold reopen"])
            && contains_any_ci(&low, &["barrier", "timeout"]),
        "spec-challenger.md must cover (3) missing positive fault / cold-reopen / barrier-timeout assertion:\n{on_disk}"
    );
    assert!(
        contains_any_ci(&low, &["sibling", "contract", "signature"]),
        "spec-challenger.md must cover (4) sibling-ticket contract/signature mismatch:\n{on_disk}"
    );
    assert!(
        contains_any_ci(&low, &["style nit", "nits", "scope creep"]),
        "spec-challenger.md must explicitly forbid style nits and scope creep:\n{on_disk}"
    );
    assert!(
        on_disk.contains("council_submit") && on_disk.contains("spec_review"),
        "spec-challenger.md must instruct submitting via `council_submit` `spec_review`:\n{on_disk}"
    );

    // 4. `is_spec_challenger_name` classification.
    for yes in [
        "spec-council-1",
        "spec-council-2",
        "spec-council-3",
        "spec-council-t1-1",
        "spec-challenger",
        "SPEC-COUNCIL-1",
    ] {
        assert!(
            is_spec_challenger_name(yes),
            "expected is_spec_challenger_name({yes:?}) == true"
        );
    }
    for no in [
        "reviewer",
        "reviewer-t1",
        "whole-run-reviewer",
        "council-judge-1",
        "spec-author",
        "builder",
        "coordinator",
    ] {
        assert!(
            !is_spec_challenger_name(no),
            "expected is_spec_challenger_name({no:?}) == false"
        );
    }

    // 5. Live `build_member_system_prompt` routes `spec-council-1` strictly to
    //    `spec-challenger.md` — NEVER `reviewer.md`, NEVER `council-judge.md`, and NO
    //    playbooks/jigs/checker `run_check` rules.
    let repo = tmp.path().join("prompt-repo");
    init_temp_git_repo(&repo);
    write_f(
        &repo.join(".swarm.toml"),
        "[project]\nname = \"prompt-test\"\nproof_tier = \"standard\"\ndomains = [\"cli-devtools\"]\njigs = [\"rust\"]\n",
    );
    commit_all(&repo, "init");

    let (broker, _) = SwarmBroker::open_in_memory_with_models_config(
        repo,
        tmp.path().join("run-prompt"),
        three_family_models_config(3),
    )
    .expect("open broker");

    let delegate_prompt =
        build_member_system_prompt(&broker, &member("spec-council-1"), RoleId::Reviewer);
    assert!(
        delegate_prompt.contains(on_disk.trim()),
        "spec-council-1 system prompt must include packs/roles/spec-challenger.md:\n{delegate_prompt}"
    );
    assert!(
        !delegate_prompt.contains("# Role: Reviewer"),
        "spec-council-1 must NEVER receive reviewer.md:\n{delegate_prompt}"
    );
    assert!(
        !delegate_prompt.contains("# Role: Blind Council Judge"),
        "spec-council-1 must NEVER receive council-judge.md:\n{delegate_prompt}"
    );
    assert!(
        !delegate_prompt.contains("## Craft playbooks"),
        "spec-council-1 must omit Craft playbooks:\n{delegate_prompt}"
    );
    assert!(
        !delegate_prompt.contains("## Checks for this project"),
        "spec-council-1 must omit project jig check hints:\n{delegate_prompt}"
    );
    assert!(
        !delegate_prompt.contains("run_check{mode:\"full\"}"),
        "spec-council-1 must omit checker run_check board rule:\n{delegate_prompt}"
    );

    // Control check: normal @reviewer still receives reviewer.md + playbooks + jigs.
    let reviewer_prompt =
        build_member_system_prompt(&broker, &member("reviewer"), RoleId::Reviewer);
    assert!(reviewer_prompt.contains("# Role: Reviewer"));
    assert!(reviewer_prompt.contains("## Craft playbooks"));
    assert!(reviewer_prompt.contains("## Checks for this project"));

    // Control check: council-judge-1 still receives council-judge.md.
    let judge_prompt =
        build_member_system_prompt(&broker, &member("council-judge-1"), RoleId::Reviewer);
    assert!(judge_prompt.contains("# Role: Blind Council Judge"));

    // 6. Coordinator & Reviewer prompts updated (with on-disk <-> Tier-3 parity).
    let coord_disk =
        fs::read_to_string(packs_roles_dir().join("coordinator.md")).expect("read coordinator.md");
    assert_eq!(coord_disk, load_tier3_role_persona(RoleId::Coordinator));
    assert!(
        coord_disk.contains("spec_start") && coord_disk.contains("council_submit"),
        "coordinator.md must document `council_submit{{stage:\"spec_start\", ...}}` on standard/formal spec submissions"
    );

    let rev_disk =
        fs::read_to_string(packs_roles_dir().join("reviewer.md")).expect("read reviewer.md");
    assert_eq!(rev_disk, load_tier3_role_persona(RoleId::Reviewer));
    let rev_low = rev_disk.to_ascii_lowercase();
    assert!(
        rev_low.contains("spec-council") || rev_low.contains("spec council"),
        "reviewer.md must document synthesizing the spec-council advisory packet"
    );
    assert!(
        rev_disk.contains("approve_invariants")
            && contains_any_ci(&rev_low, &["nit", "scope creep", "sole"]),
        "reviewer.md must instruct filtering nits/scope creep and staying sole caller of approve_invariants"
    );
}

#[tokio::test]
async fn inv_sc_3_mcp_guard_blocks_forbidden_tools_and_allows_only_spec_review() {
    // 1. Pure unit guard checks.
    for blocked_tool in [
        "read_board",
        "pdd",
        "run_check",
        "verify",
        "swarm",
        "swarm_wait",
        "write_notes",
        "escalate",
        "post_message",
    ] {
        assert!(
            check_spec_challenger_mcp_access("spec-council-1", blocked_tool, &json!({})).is_err(),
            "spec-council-1 must be blocked from calling '{blocked_tool}'"
        );
    }
    for blocked_stage in [
        "start",
        "spec_start",
        "judge",
        "trace_audit",
        "appeal",
        "fix_verify",
        "downgrade",
        "start_fix_round",
    ] {
        assert!(
            check_spec_challenger_mcp_access(
                "spec-council-1",
                "council_submit",
                &json!({ "stage": blocked_stage })
            )
            .is_err(),
            "spec-council-1 must be blocked from council_submit stage='{blocked_stage}'"
        );
    }
    assert!(
        check_spec_challenger_mcp_access("spec-council-1", "council_submit", &json!({})).is_err(),
        "spec-council-1 must be blocked when stage is missing"
    );
    assert!(
        check_spec_challenger_mcp_access(
            "spec-council-1",
            "council_submit",
            &json!({
                "stage": "spec_review",
                "spec_id": "s1",
                "delegate_id": "spec-council-1",
                "score_out_of_10": 9,
                "findings": []
            })
        )
        .is_ok(),
        "spec-council-1 must be allowed to call council_submit stage='spec_review'"
    );
    assert!(
        check_spec_challenger_mcp_access(
            "spec-council-1",
            "council_submit",
            &json!({
                "stage": "spec_review",
                "spec_id": "s1",
                "delegate_id": "spec-council-1",
                "score_out_of_10": 5,
                "findings": [{
                    "category": "spec_contradiction",
                    "file": ".swarm/runs/1/run.db",
                    "summary": "leaked path"
                }]
            })
        )
        .is_err(),
        "spec-council-1 must be rejected if args reference .swarm/**"
    );
    // Normal reviewer unaffected.
    assert!(check_spec_challenger_mcp_access("reviewer", "read_board", &json!({})).is_ok());
    assert!(check_spec_challenger_mcp_access("reviewer", "pdd", &json!({})).is_ok());

    // 2. Live HTTP `/mcp` router test: tools/list schema + live guard enforcement with Bearer token.
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    init_temp_git_repo(&repo);
    write_f(&repo.join("src/lib.rs"), "pub fn ok() -> bool { true }\n");
    commit_all(&repo, "base");
    write_f(
        &repo.join("tests/spec_sample.rs"),
        "#[test]\nfn sample() { assert!(true); }\n",
    );
    let spec_sha = commit_all(&repo, "spec");

    let (broker, coord_tok) = SwarmBroker::open_with_models_config(
        repo,
        tmp.path().join("run-mcp"),
        three_family_models_config(2),
    )
    .expect("open broker");
    let broker = Arc::new(broker);
    let _cleanup = SpecSnapshotCleanupGuard(broker.as_ref());
    let coord = MemberName::coordinator();
    let spec_author = add_ticket_worker(
        broker.as_ref(),
        "spec-author",
        RoleId::SpecAuthor,
        "Author spec",
        Some("t1"),
    );
    broker
        .submit_pdd_spec(
            &spec_author.name,
            "pdd_guard_spec".to_owned(),
            vec!["INV-1".to_owned()],
            vec!["tests/spec_sample.rs".to_owned()],
            Some(ProofTier::Standard),
            Some("cargo test --test spec_sample".to_owned()),
            Some("cargo test --test spec_sample --no-run".to_owned()),
        )
        .expect("submit spec");

    broker
        .launch_spec_council(
            &coord,
            "pdd_guard_spec",
            Some(&spec_sha),
            Some(&[ProviderId::Claude, ProviderId::Codex]),
        )
        .expect("launch spec council");

    let router = build_mcp_router(Arc::clone(&broker));

    // Verify `tools/list` schema exposes `spec_start` and `spec_review` without `healthy_providers`.
    let (st, list_resp) = mcp_call(&router, &coord_tok, "tools/list", json!({})).await;
    assert_eq!(st, StatusCode::OK);
    let tools = list_resp
        .pointer("/result/tools")
        .and_then(Value::as_array)
        .expect("tools array");
    let council_tool = tools
        .iter()
        .find(|t| t["name"] == "council_submit")
        .expect("council_submit tool descriptor");
    let stages = council_tool
        .pointer("/inputSchema/properties/stage/enum")
        .and_then(Value::as_array)
        .expect("stage enum");
    for stage in ["spec_start", "spec_review"] {
        assert!(
            stages.iter().any(|v| v == stage),
            "council_submit schema missing stage '{stage}': {stages:?}"
        );
    }
    assert!(
        council_tool
            .pointer("/inputSchema/properties/healthy_providers")
            .is_none(),
        "council_submit schema must not expose healthy_providers"
    );

    let delegate_tok = broker
        .list_members_with_tokens()
        .expect("members")
        .into_iter()
        .find(|(m, _)| m.name.as_str() == "spec-council-1")
        .map(|(_, tok)| tok)
        .expect("spec-council-1 token");

    // Forbidden tools must all fail via live MCP router.
    for (tool, args) in [
        ("read_board", json!({})),
        ("pdd", json!({ "action": "status" })),
        (
            "pdd",
            json!({ "action": "approve_invariants", "spec_id": "pdd_guard_spec" }),
        ),
        ("run_check", json!({ "mode": "fast" })),
        ("verify", json!({ "action": "status" })),
        (
            "council_submit",
            json!({ "stage": "spec_start", "spec_id": "pdd_guard_spec" }),
        ),
        ("council_submit", json!({ "stage": "judge" })),
    ] {
        let (code, resp) = mcp_call(
            &router,
            &delegate_tok,
            "tools/call",
            json!({ "name": tool, "arguments": args }),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert!(
            mcp_is_error(&resp),
            "spec-council-1 calling {tool}({args}) must be rejected by MCP guard: {resp}"
        );
    }

    // Allowed `council_submit{stage:"spec_review"}` must succeed via live MCP router.
    let (code, ok_resp) = mcp_call(
        &router,
        &delegate_tok,
        "tools/call",
        json!({
            "name": "council_submit",
            "arguments": {
                "stage": "spec_review",
                "spec_id": "pdd_guard_spec",
                "delegate_id": "spec-council-1",
                "score_out_of_10": 9,
                "findings": []
            }
        }),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert!(
        !mcp_is_error(&ok_resp),
        "spec-council-1 valid spec_review must succeed over MCP: {ok_resp}"
    );

    // B3: Live coordinator MCP route for `council_submit{stage:"spec_start", spec_id}` with no
    // explicit `commit` and no provider override must succeed, default `commit_sha` to repo HEAD,
    // and persist either `Pending` (when >=2 live providers are healthy on host) or
    // `SingleFamilySkipped` (when <2 live providers are healthy on host).
    broker
        .submit_pdd_spec(
            &spec_author.name,
            "pdd_mcp_start_spec".to_owned(),
            vec!["INV-MCP-1".to_owned()],
            vec!["tests/spec_sample.rs".to_owned()],
            Some(ProofTier::Standard),
            Some("cargo test --test spec_sample".to_owned()),
            Some("cargo test --test spec_sample --no-run".to_owned()),
        )
        .expect("submit pdd_mcp_start_spec");
    let (start_code, start_resp) = mcp_call(
        &router,
        &coord_tok,
        "tools/call",
        json!({
            "name": "council_submit",
            "arguments": {
                "stage": "spec_start",
                "spec_id": "pdd_mcp_start_spec"
            }
        }),
    )
    .await;
    assert_eq!(start_code, StatusCode::OK);
    assert!(
        !mcp_is_error(&start_resp),
        "coordinator MCP council_submit stage='spec_start' must succeed: {start_resp}"
    );
    let mcp_state = broker
        .get_spec_council_state("pdd_mcp_start_spec")
        .expect("read mcp_start state")
        .expect("MCP spec_start must persist SpecCouncilState");
    assert!(
        matches!(
            mcp_state.status,
            SpecCouncilStatus::Pending | SpecCouncilStatus::SingleFamilySkipped
        ),
        "MCP spec_start must persist Pending or SingleFamilySkipped, got {:?}",
        mcp_state.status
    );
    assert_eq!(
        mcp_state.commit_sha, spec_sha,
        "MCP spec_start with omitted `commit` must resolve to the spec/repo HEAD SHA"
    );
}

// =========================================================================
// INV-SC-4: Live Broker Fan-Out, Blinding, Cold Reopen, Synthesis & Single-Family
// =========================================================================

#[tokio::test]
async fn inv_sc_4_live_broker_spec_council_end_to_end_cold_reopen_and_single_gatekeeper() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    init_temp_git_repo(&repo);
    write_f(
        &repo.join("docs/AUTH_SPEC.md"),
        "# Authoritative Auth Spec\n- Rule A: Failed sign-ins must never lock out valid logins.\n",
    );
    write_f(&repo.join("src/lib.rs"), "pub fn version() -> u32 { 1 }\n");
    write_f(
        &repo.join(".swarm/secret-board-note.md"),
        "CONFIDENTIAL SWARM BOARD CHATTER BASE\n",
    );
    commit_all(&repo, "base");

    // Spec commit adds spec test + outline and modifies `.swarm/` (which must be excluded).
    write_f(
        &repo.join("src/lib.rs"),
        "pub fn version() -> u32 { 1 }\npub fn check_login(_email: &str) -> bool { false }\n",
    );
    write_f(
        &repo.join("tests/pdd_auth_spec.rs"),
        "#[test]\nfn login_rule_a() { assert!(true); }\n",
    );
    write_f(
        &repo.join(".swarm/secret-board-note.md"),
        "CONFIDENTIAL SWARM BOARD CHATTER UPDATED\n",
    );
    let spec_sha = commit_all(&repo, "spec(auth): add pdd_auth_spec + outline");

    let run_dir = tmp.path().join("run-e2e");
    let cfg = three_family_models_config(3);

    // Phase 1: Launch spec council, verify blinding + diff artifacts + reject malformed/spoofed reviews.
    let (d1_tok, d2_tok, d3_tok);
    {
        let (broker, _) =
            SwarmBroker::open_with_models_config(repo.clone(), run_dir.clone(), cfg.clone())
                .expect("open broker");
        let broker_arc = Arc::new(broker);
        let cleanup = SpecSnapshotCleanupGuard(broker_arc.as_ref());
        let coord = MemberName::coordinator();

        let spec_author = add_ticket_worker(
            broker_arc.as_ref(),
            "spec-author",
            RoleId::SpecAuthor,
            "Write auth spec",
            Some("t1"),
        );
        let reviewer = add_ticket_worker(
            broker_arc.as_ref(),
            "reviewer",
            RoleId::Reviewer,
            "Review auth spec",
            Some("t1"),
        );

        broker_arc
            .submit_pdd_spec(
                &spec_author.name,
                "pdd_auth_spec".to_owned(),
                vec!["INV-AUTH-1".to_owned()],
                vec!["tests/pdd_auth_spec.rs".to_owned()],
                Some(ProofTier::Standard),
                Some("cargo test --test pdd_auth_spec".to_owned()),
                Some("cargo test --test pdd_auth_spec --no-run".to_owned()),
            )
            .expect("submit pdd_auth_spec");

        // Non-coordinator cannot launch spec_start.
        assert!(
            broker_arc
                .launch_spec_council(
                    &reviewer.name,
                    "pdd_auth_spec",
                    Some(&spec_sha),
                    Some(&[
                        ProviderId::Claude,
                        ProviderId::Antigravity,
                        ProviderId::Codex,
                    ]),
                )
                .is_err(),
            "only @coordinator may invoke spec_start"
        );

        let started = broker_arc
            .launch_spec_council(
                &coord,
                "pdd_auth_spec",
                Some(&spec_sha),
                Some(&[
                    ProviderId::Claude,
                    ProviderId::Antigravity,
                    ProviderId::Codex,
                ]),
            )
            .expect("coordinator launch_spec_council must succeed");

        let snap_path = PathBuf::from(
            started
                .get("snapshot_path")
                .and_then(Value::as_str)
                .expect("launch_spec_council must return snapshot_path"),
        );
        assert!(snap_path.is_dir(), "snapshot_path must exist on disk");
        let canon_repo = fs::canonicalize(&repo).expect("canon repo");
        let canon_snap = fs::canonicalize(&snap_path).expect("canon snap");
        assert!(
            !canon_snap.starts_with(&canon_repo),
            "blind snapshot must live strictly OUTSIDE repo_root"
        );
        assert!(
            !snap_path.join(".swarm").exists(),
            "blind snapshot must physically exclude .swarm/"
        );
        assert!(
            snap_path.join("docs/AUTH_SPEC.md").is_file(),
            "blind snapshot must contain authoritative repo specs"
        );
        assert!(
            snap_path.join("tests/pdd_auth_spec.rs").is_file(),
            "blind snapshot must contain submitted spec file"
        );

        let changed_files = fs::read_to_string(snap_path.join(".council-diff/CHANGED_FILES.txt"))
            .expect("read .council-diff/CHANGED_FILES.txt");
        let diff_patch = fs::read_to_string(snap_path.join(".council-diff/DIFF.patch"))
            .expect("read .council-diff/DIFF.patch");
        assert!(
            changed_files.contains("tests/pdd_auth_spec.rs")
                && changed_files.contains("src/lib.rs"),
            "CHANGED_FILES.txt must list spec & outline files:\n{changed_files}"
        );
        assert!(
            !changed_files.contains(".swarm") && !diff_patch.contains("CONFIDENTIAL SWARM BOARD"),
            ".council-diff artifacts must strictly exclude .swarm/**"
        );

        let state = broker_arc
            .get_spec_council_state("pdd_auth_spec")
            .expect("load spec council state")
            .expect("state must be persisted");
        assert_eq!(state.status, SpecCouncilStatus::Pending);
        assert_eq!(
            state.expected_delegates,
            vec!["spec-council-1", "spec-council-2", "spec-council-3"]
        );
        let distinct_families: BTreeSet<ModelFamily> =
            state.delegate_families.values().cloned().collect();
        assert_eq!(
            distinct_families.len(),
            3,
            "all 3 parallel delegates must belong to distinct model families"
        );

        // B1: Verify each spawned `spec-council-N` member actually runs on the distinct model
        // family recorded in `state.delegate_families` AND inside the detached blind snapshot
        // (`canon_snap`), not on the default model or repo root.
        let members_with_tokens = broker_arc.list_members_with_tokens().expect("members");
        let rev_default = cfg.resolve(RoleId::Reviewer);
        let mut live_member_families = BTreeSet::new();
        for delegate_name in ["spec-council-1", "spec-council-2", "spec-council-3"] {
            let rec = members_with_tokens
                .iter()
                .find(|(m, _)| m.name.as_str() == delegate_name)
                .map(|(m, _)| m)
                .expect("expected live spec-council delegate member");
            let resolved_target = cfg
                .configured_target(&rev_default, &rec.model)
                .expect("delegate model must resolve to a configured target");
            let live_family =
                classify_model_family(&resolved_target.provider, &resolved_target.model);
            let expected_family = state
                .delegate_families
                .get(delegate_name)
                .expect("missing delegate_families entry for delegate");
            assert_eq!(
                &live_family, expected_family,
                "delegate '{delegate_name}' live model '{}' family must match delegate_families",
                rec.model
            );
            live_member_families.insert(live_family);

            let ws = broker_arc
                .member_workspace_path(&member(delegate_name))
                .expect("member workspace path");
            let canon_ws = fs::canonicalize(&ws).expect("canon member workspace");
            assert_eq!(
                canon_ws, canon_snap,
                "delegate '{delegate_name}' must be spawned strictly inside the .swarm/-free blind snapshot"
            );
        }
        assert_eq!(
            live_member_families.len(),
            3,
            "all 3 live spawned delegates must execute on 3 distinct model families"
        );

        let tokens: BTreeMap<String, String> = members_with_tokens
            .into_iter()
            .map(|(m, tok)| (m.name.as_str().to_owned(), tok))
            .collect();
        d1_tok = tokens.get("spec-council-1").expect("d1 token").clone();
        d2_tok = tokens.get("spec-council-2").expect("d2 token").clone();
        d3_tok = tokens.get("spec-council-3").expect("d3 token").clone();
        let reviewer_tok = tokens.get("reviewer").expect("reviewer token").clone();
        let spec_author_tok = tokens
            .get("spec-author")
            .expect("spec-author token")
            .clone();

        let router = build_mcp_router(Arc::clone(&broker_arc));

        // B4 (MCP): Non-panel members (`@reviewer`, `@spec-author`) submitting `spec_review`
        // (even matching their own `delegate_id`) MUST be rejected without poisoning state.
        for (outsider_name, outsider_tok) in [
            ("reviewer", reviewer_tok.as_str()),
            ("spec-author", spec_author_tok.as_str()),
        ] {
            let (_, outsider_resp) = mcp_call(
                &router,
                outsider_tok,
                "tools/call",
                json!({
                    "name": "council_submit",
                    "arguments": {
                        "stage": "spec_review",
                        "spec_id": "pdd_auth_spec",
                        "delegate_id": outsider_name,
                        "score_out_of_10": 10,
                        "findings": []
                    }
                }),
            )
            .await;
            assert!(
                mcp_is_error(&outsider_resp),
                "non-panel member '{outsider_name}' must be rejected from submitting spec_review: {outsider_resp}"
            );
            assert!(
                broker_arc
                    .get_spec_council_state("pdd_auth_spec")
                    .expect("state")
                    .expect("some")
                    .submissions
                    .is_empty(),
                "rejected non-panel submission from '{outsider_name}' must not mutate persisted state"
            );
        }

        // Dual-assertion fault #1: Bearer-token spoofing (d1 tries to submit as d2).
        let (_, spoof_resp) = mcp_call(
            &router,
            &d1_tok,
            "tools/call",
            json!({
                "name": "council_submit",
                "arguments": {
                    "stage": "spec_review",
                    "spec_id": "pdd_auth_spec",
                    "delegate_id": "spec-council-2",
                    "score_out_of_10": 9,
                    "findings": []
                }
            }),
        )
        .await;
        assert!(
            mcp_is_error(&spoof_resp),
            "spoofed delegate_id must be rejected: {spoof_resp}"
        );
        assert!(
            broker_arc
                .get_spec_council_state("pdd_auth_spec")
                .expect("state")
                .expect("some")
                .submissions
                .is_empty(),
            "spoofed submission must not poison persisted submissions"
        );

        // Dual-assertion fault #2: score > 10 rejected cleanly without poisoning state.
        let (_, bad_score) = mcp_call(
            &router,
            &d1_tok,
            "tools/call",
            json!({
                "name": "council_submit",
                "arguments": {
                    "stage": "spec_review",
                    "spec_id": "pdd_auth_spec",
                    "delegate_id": "spec-council-1",
                    "score_out_of_10": MAX_SPEC_COUNCIL_SCORE + 1,
                    "findings": []
                }
            }),
        )
        .await;
        assert!(
            mcp_is_error(&bad_score),
            "score > 10 must be rejected: {bad_score}"
        );

        // Dual-assertion fault #3: > 3 findings rejected cleanly without poisoning state.
        let four_findings: Vec<Value> = (1..=(MAX_SPEC_COUNCIL_FINDINGS + 1))
            .map(|i| {
                json!({
                    "category": "hollow_test",
                    "file": "tests/pdd_auth_spec.rs",
                    "line": i,
                    "summary": format!("Finding #{i}")
                })
            })
            .collect();
        let (_, too_many) = mcp_call(
            &router,
            &d1_tok,
            "tools/call",
            json!({
                "name": "council_submit",
                "arguments": {
                    "stage": "spec_review",
                    "spec_id": "pdd_auth_spec",
                    "delegate_id": "spec-council-1",
                    "score_out_of_10": 5,
                    "findings": four_findings
                }
            }),
        )
        .await;
        assert!(
            mcp_is_error(&too_many),
            "> 3 findings must be rejected: {too_many}"
        );
        assert!(
            broker_arc
                .get_spec_council_state("pdd_auth_spec")
                .expect("state")
                .expect("some")
                .submissions
                .is_empty(),
            "rejected score/finding submissions must not mutate persisted state"
        );

        // Delegate 1 submits valid review (score 6, 2 findings including 1 shared with delegate 2).
        let (_, r1) = mcp_call(
            &router,
            &d1_tok,
            "tools/call",
            json!({
                "name": "council_submit",
                "arguments": {
                    "stage": "spec_review",
                    "spec_id": "pdd_auth_spec",
                    "delegate_id": "spec-council-1",
                    "score_out_of_10": 6,
                    "findings": [
                        {
                            "category": "hollow_test",
                            "file": "tests/pdd_auth_spec.rs",
                            "line": 2,
                            "summary": "assert!(true) passes with a no-op stub"
                        },
                        {
                            "category": "missing_assertion",
                            "file": "tests/pdd_auth_spec.rs",
                            "line": 2,
                            "summary": "Missing audit event assertion on failed login"
                        }
                    ]
                }
            }),
        )
        .await;
        assert!(
            !mcp_is_error(&r1),
            "delegate 1 valid spec_review must succeed: {r1}"
        );

        let mid_state = broker_arc
            .get_spec_council_state("pdd_auth_spec")
            .expect("mid state")
            .expect("some");
        assert_eq!(mid_state.status, SpecCouncilStatus::Pending);
        assert_eq!(mid_state.submissions.len(), 1);
        assert!(mid_state.advisory.is_none());
        // Forget cleanup guard here so snapshot remains alive across cold reopen, then clean up in Phase 2.
        std::mem::forget(cleanup);
    }

    // Phase 2: Cold broker reopen from run.db mid-flight; finish delegate 2 & 3 submissions;
    // verify synthesis, deduplication, board advisory to @reviewer, multi-spec isolation, and
    // single-gatekeeper approve_invariants enforcement.
    {
        let (reopened, _) =
            SwarmBroker::open_with_models_config(repo.clone(), run_dir.clone(), cfg.clone())
                .expect("cold reopen broker");
        let broker_arc = Arc::new(reopened);
        let _cleanup = SpecSnapshotCleanupGuard(broker_arc.as_ref());

        let restored = broker_arc
            .get_spec_council_state("pdd_auth_spec")
            .expect("restored state")
            .expect("persisted SpecCouncilState must survive cold reopen");
        assert_eq!(restored.status, SpecCouncilStatus::Pending);
        assert!(restored.submissions.contains_key("spec-council-1"));

        let router = build_mcp_router(Arc::clone(&broker_arc));

        // Delegate 2 submits duplicate of finding #1 + a unique finding (score 8).
        let (_, r2) = mcp_call(
            &router,
            &d2_tok,
            "tools/call",
            json!({
                "name": "council_submit",
                "arguments": {
                    "stage": "spec_review",
                    "spec_id": "pdd_auth_spec",
                    "delegate_id": "spec-council-2",
                    "score_out_of_10": 8,
                    "findings": [
                        {
                            "category": "hollow_test",
                            "file": "tests/pdd_auth_spec.rs",
                            "line": 2,
                            "summary": "assert!(true) passes with a no-op stub"
                        }
                    ]
                }
            }),
        )
        .await;
        assert!(!mcp_is_error(&r2), "delegate 2 review must succeed: {r2}");

        // Delegate 3 submits clean review (score 10, 0 findings) -> triggers synthesis!
        let (_, r3) = mcp_call(
            &router,
            &d3_tok,
            "tools/call",
            json!({
                "name": "council_submit",
                "arguments": {
                    "stage": "spec_review",
                    "spec_id": "pdd_auth_spec",
                    "delegate_id": "spec-council-3",
                    "score_out_of_10": 10,
                    "findings": []
                }
            }),
        )
        .await;
        assert!(!mcp_is_error(&r3), "delegate 3 review must succeed: {r3}");

        let completed = broker_arc
            .get_spec_council_state("pdd_auth_spec")
            .expect("completed state")
            .expect("some");
        assert_eq!(completed.status, SpecCouncilStatus::Completed);
        let advisory = completed
            .advisory
            .as_ref()
            .expect("completed spec council must synthesize SpecCouncilAdvisory");
        assert_eq!(advisory.spec_id, "pdd_auth_spec");
        assert!(
            (advisory.mean_score - 8.0).abs() < 1e-6,
            "expected mean_score 8.0 from [6, 8, 10], got {}",
            advisory.mean_score
        );
        assert_eq!(advisory.delegate_scores.get("spec-council-1"), Some(&6));
        assert_eq!(advisory.delegate_scores.get("spec-council-2"), Some(&8));
        assert_eq!(advisory.delegate_scores.get("spec-council-3"), Some(&10));
        assert_eq!(
            advisory.findings.len(),
            2,
            "duplicate findings across delegates must be deduplicated (expected 2, got {:?})",
            advisory.findings
        );

        // Verify a compact advisory packet was surfaced/posted to @reviewer on #main.
        let posts = broker_arc
            .read_board(&MemberName::coordinator(), Seq::ZERO, Some("main"), 200)
            .expect("read board");
        let reviewer_advisory_post = posts.iter().find(|p| {
            p.text.contains("@reviewer")
                && p.text.contains("pdd_auth_spec")
                && (p.text.contains("8.0") || p.text.contains("8/10") || p.text.contains("8.0/10"))
        });
        assert!(
            reviewer_advisory_post.is_some(),
            "synthesized spec-council advisory must be posted/surfaced to @reviewer; posts: {posts:?}"
        );

        // Single-gatekeeper invariant: spec-council delegates CANNOT call approve_invariants
        // at either the broker layer or the MCP layer; ONLY @reviewer approves invariants.
        assert!(
            broker_arc
                .approve_invariants_as_member(&member("spec-council-1"), "pdd_auth_spec")
                .is_err(),
            "spec-council-1 must be refused by approve_invariants_as_member"
        );
        let spec_before = broker_arc
            .list_pdd_specs()
            .expect("specs")
            .into_iter()
            .find(|s| s.spec_id == "pdd_auth_spec")
            .expect("spec exists");
        assert!(
            spec_before.sign_off.is_none(),
            "PddSpec.sign_off must remain None after delegate rejection"
        );

        let approved = broker_arc
            .approve_invariants_as_member(&member("reviewer"), "pdd_auth_spec")
            .expect("@reviewer must be able to approve_invariants cleanly");
        assert_eq!(
            approved.sign_off.as_ref().map(|s| s.approver.as_str()),
            Some("reviewer")
        );

        // Multi-spec batch isolation: launching a second spec preserves the first spec's state
        // and allocates non-clashing run-wide delegate names starting at the next free index
        // (`spec-council-4`, `spec-council-5`, ...).
        broker_arc
            .submit_pdd_spec(
                &member("spec-author"),
                "pdd_second_spec".to_owned(),
                vec!["INV-2".to_owned()],
                vec!["tests/pdd_auth_spec.rs".to_owned()],
                Some(ProofTier::Standard),
                Some("cargo test --test pdd_auth_spec".to_owned()),
                Some("cargo test --test pdd_auth_spec --no-run".to_owned()),
            )
            .expect("submit second spec");
        broker_arc
            .launch_spec_council(
                &MemberName::coordinator(),
                "pdd_second_spec",
                Some(&spec_sha),
                Some(&[ProviderId::Claude, ProviderId::Codex]),
            )
            .expect("launch second spec council");

        let all_states = broker_arc
            .list_spec_council_states()
            .expect("list spec council states");
        assert!(
            all_states
                .iter()
                .any(|s| s.spec_id == "pdd_auth_spec" && s.status == SpecCouncilStatus::Completed),
            "first spec's Completed state must remain intact when a second spec launches"
        );
        let second_state = all_states
            .iter()
            .find(|s| s.spec_id == "pdd_second_spec")
            .expect("second spec must persist independently under its own spec_id key");
        assert_eq!(second_state.status, SpecCouncilStatus::Pending);
        assert_eq!(
            second_state.expected_delegates,
            vec!["spec-council-4", "spec-council-5"],
            "subsequent specs in a batch must allocate non-clashing run-wide spec-council-N indices"
        );
    }
}

#[test]
fn inv_sc_4_single_family_degrades_cleanly_without_deadlock_or_fake_panel() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    init_temp_git_repo(&repo);
    write_f(&repo.join("src/lib.rs"), "pub fn f() -> u8 { 1 }\n");
    let spec_sha = commit_all(&repo, "init");

    let run_dir = tmp.path().join("run-single-family");
    let single_cfg = single_family_claude_config();

    {
        let (broker, _) =
            SwarmBroker::open_with_models_config(repo.clone(), run_dir.clone(), single_cfg.clone())
                .expect("open broker");
        let _cleanup = SpecSnapshotCleanupGuard(&broker);
        let coord = MemberName::coordinator();

        let spec_author = add_ticket_worker(
            &broker,
            "spec-author",
            RoleId::SpecAuthor,
            "Author spec",
            Some("t1"),
        );
        let reviewer = add_ticket_worker(
            &broker,
            "reviewer",
            RoleId::Reviewer,
            "Review spec",
            Some("t1"),
        );
        broker
            .submit_pdd_spec(
                &spec_author.name,
                "pdd_single_fam".to_owned(),
                vec!["INV-SF-1".to_owned()],
                vec!["tests/sf.rs".to_owned()],
                Some(ProofTier::Standard),
                Some("cargo test --test sf".to_owned()),
                Some("cargo test --test sf --no-run".to_owned()),
            )
            .expect("submit spec");

        let res = broker
            .launch_spec_council(
                &coord,
                "pdd_single_fam",
                Some(&spec_sha),
                Some(&[ProviderId::Claude]),
            )
            .expect("single-family spec_start must degrade cleanly without error/deadlock");
        let status_str = res
            .get("status")
            .or_else(|| res.get("outcome"))
            .and_then(Value::as_str)
            .unwrap_or("");
        assert_eq!(
            status_str, "single_family_skipped",
            "expected single_family_skipped response, got {res}"
        );

        // Zero fake same-family delegates spawned.
        let members = broker.list_members().expect("members");
        assert!(
            !members
                .iter()
                .any(|m| is_spec_challenger_name(m.name.as_str())),
            "must never spawn fake same-family spec-council delegates"
        );

        // Persisted state records SingleFamilySkipped with a non-empty note.
        let state = broker
            .get_spec_council_state("pdd_single_fam")
            .expect("state")
            .expect("persisted single_family_skipped state");
        assert_eq!(state.status, SpecCouncilStatus::SingleFamilySkipped);
        assert!(
            state
                .skip_note
                .as_deref()
                .is_some_and(|n| !n.trim().is_empty()),
            "SingleFamilySkipped state must record a non-empty skip_note"
        );

        // @reviewer can still approve invariants immediately with zero deadlock.
        let approved = broker
            .approve_invariants_as_member(&reviewer.name, "pdd_single_fam")
            .expect(
                "@reviewer must still approve cleanly when spec council is single_family_skipped",
            );
        assert_eq!(
            approved.sign_off.as_ref().map(|s| s.approver.as_str()),
            Some("reviewer")
        );
    }

    // Cold reopen preserves SingleFamilySkipped state cleanly.
    let (reopened, _) =
        SwarmBroker::open_with_models_config(repo, run_dir, single_cfg).expect("reopen broker");
    let state = reopened
        .get_spec_council_state("pdd_single_fam")
        .expect("reopened state")
        .expect("SingleFamilySkipped state must survive cold reopen");
    assert_eq!(state.status, SpecCouncilStatus::SingleFamilySkipped);
    assert!(
        state
            .skip_note
            .as_deref()
            .is_some_and(|n| !n.trim().is_empty())
    );
}

#[test]
fn inv_sc_4_pure_spec_council_state_validation_and_deduplication() {
    let mut families = BTreeMap::new();
    families.insert("spec-council-1".to_owned(), ModelFamily::Anthropic);
    families.insert("spec-council-2".to_owned(), ModelFamily::OpenAi);

    let mut state = swarm_runner::core::council::SpecCouncilState::new_pending(
        "spec-pure".to_owned(),
        "abc123".to_owned(),
        vec!["spec-council-1".to_owned(), "spec-council-2".to_owned()],
        families,
        None,
    );

    // Reject spoofed actor.
    let spoof = SpecReviewSubmission {
        spec_id: "spec-pure".to_owned(),
        delegate_id: "spec-council-2".to_owned(),
        score_out_of_10: 8,
        findings: vec![],
    };
    assert!(state.apply_submission("spec-council-1", spoof).is_err());

    // B4: Reject callers outside `expected_delegates` (even when `actor == delegate_id`)
    // AND reject submissions targeting a mismatched `spec_id`.
    let outside_delegate = SpecReviewSubmission {
        spec_id: "spec-pure".to_owned(),
        delegate_id: "spec-council-9".to_owned(),
        score_out_of_10: 9,
        findings: vec![],
    };
    assert!(
        state
            .apply_submission("spec-council-9", outside_delegate)
            .is_err(),
        "delegate outside expected_delegates must be rejected"
    );
    let outside_reviewer = SpecReviewSubmission {
        spec_id: "spec-pure".to_owned(),
        delegate_id: "reviewer".to_owned(),
        score_out_of_10: 9,
        findings: vec![],
    };
    assert!(
        state
            .apply_submission("reviewer", outside_reviewer)
            .is_err(),
        "non-delegate actor matching its own delegate_id must be rejected"
    );
    let wrong_spec = SpecReviewSubmission {
        spec_id: "other-spec".to_owned(),
        delegate_id: "spec-council-1".to_owned(),
        score_out_of_10: 9,
        findings: vec![],
    };
    assert!(
        state
            .apply_submission("spec-council-1", wrong_spec)
            .is_err(),
        "submission with mismatched spec_id must be rejected"
    );
    assert!(
        state.submissions.is_empty(),
        "rejected outside-panel and wrong-spec submissions must leave submissions unchanged"
    );

    // Reject score > 10.
    let over_score = SpecReviewSubmission {
        spec_id: "spec-pure".to_owned(),
        delegate_id: "spec-council-1".to_owned(),
        score_out_of_10: 11,
        findings: vec![],
    };
    assert!(
        state
            .apply_submission("spec-council-1", over_score)
            .is_err()
    );

    // Reject > 3 findings.
    let too_many = SpecReviewSubmission {
        spec_id: "spec-pure".to_owned(),
        delegate_id: "spec-council-1".to_owned(),
        score_out_of_10: 5,
        findings: (1..=4)
            .map(|line| SpecCouncilFinding {
                category: SpecCouncilFindingCategory::ContractMismatch,
                file: "src/lib.rs".to_owned(),
                line: Some(line),
                summary: format!("Mismatch {line}"),
            })
            .collect(),
    };
    assert!(state.apply_submission("spec-council-1", too_many).is_err());
    assert!(state.submissions.is_empty());

    // Valid submissions complete and deduplicate identical findings.
    let shared = SpecCouncilFinding {
        category: SpecCouncilFindingCategory::SpecContradiction,
        file: "tests/pdd_spec.rs".to_owned(),
        line: Some(12),
        summary: "Contradicts docs/SPEC.md Rule A".to_owned(),
    };
    let res1 = state
        .apply_submission(
            "spec-council-1",
            SpecReviewSubmission {
                spec_id: "spec-pure".to_owned(),
                delegate_id: "spec-council-1".to_owned(),
                score_out_of_10: 7,
                findings: vec![shared.clone()],
            },
        )
        .expect("delegate 1 valid");
    assert!(res1.is_none());
    assert_eq!(state.status, SpecCouncilStatus::Pending);

    let res2 = state
        .apply_submission(
            "spec-council-2",
            SpecReviewSubmission {
                spec_id: "spec-pure".to_owned(),
                delegate_id: "spec-council-2".to_owned(),
                score_out_of_10: 9,
                findings: vec![shared],
            },
        )
        .expect("delegate 2 valid")
        .expect("second and final delegate must return synthesized advisory");
    assert_eq!(state.status, SpecCouncilStatus::Completed);
    assert!((res2.mean_score - 8.0).abs() < 1e-6);
    assert_eq!(res2.findings.len(), 1);
}
