//! PDD Specification for Ticket T2 (`feat-c1-pdd-fault-matrix-roles`):
//!
//! 1. **Role Pack Parity & Mandates (`INV-T2-1`)**:
//!    - Tier-3 embedded `spec-author.md`, `reviewer.md`, and `coordinator.md` (via `PacksLoader`
//!      and live `swarm-runner render-prompt` with empty `SWARM_RUNNER_PACKS`) match on-disk
//!      `packs/roles/*.md` byte-for-byte, remain project-agnostic, and preserve existing contracts.
//!    - `spec-author.md` adds binding compound-fault and persistence-across-reopen mandates.
//!    - `reviewer.md` blocks `approve_invariants` when qualifying specs omit compound-fault or
//!      reopen-persistence tests and checks `t=spec` Jev fault-matrix checklists when present.
//!    - `coordinator.md` adds cross-family `whole-run-reviewer` selection and default
//!      `@visual-critic` across `frontend-ui`/`ios`/`swiftui`/`mobile-ui`/`desktop-ui` with
//!      explicit coordinator waiver.
//! 2. **Cross-Family Single-Ticket `whole-run-reviewer` Selection (`INV-T2-2`)**:
//!    - Pure `classify_model_family` and `select_whole_run_reviewer` unit + `proptest` invariants:
//!      distinct flagship model family whenever >= 2 healthy configured families exist, clean
//!      single-family fallback with explicit note, and never substituting an unconfigured or
//!      unhealthy provider.
//!    - `SwarmBroker` spawn integration verifying cross-family resolution for `whole-run-reviewer`.
//! 3. **Default `@visual-critic` on UI Profiles with Explicit Waiver (`INV-T2-3`)**:
//!    - Pure `is_ui_profile`, `has_ui_profile`, `is_ui_file`, `VisualWaiver`, and
//!      `validate_visual_waiver` unit + `proptest` invariants.
//!    - Note on harness detection: no separate visual/simulator harness config field exists in
//!      `ProjectConfig` today, so configuring a UI-profile domain (`frontend-ui`, `ios`, `swiftui`,
//!      `mobile-ui`, `desktop-ui`) in `[project] domains` counts as having the visual/simulator
//!      harness configured by default.
//!    - Note on single source of truth: `broker_gates.rs` must replace its private web-only
//!      `is_ui_file` helper with `core::completion::is_ui_file` (never keep two).
//!    - Pure `CompletionGateContext` / `evaluate_completion_gate` invariants, including HEAD-bound
//!      waiver staleness and preserving `design_iteration`'s screenshot requirement (`ProofKind::VisualQa`).
//!    - Real `SwarmBroker` + git repo integration tests for `frontend-ui`, `ios`, and `swiftui`
//!      profiles (blocking without `@visual-critic`, passing on `@visual-critic` sign-off or
//!      HEAD-anchored persisted non-empty coordinator waiver across broker reopen, re-blocking as
//!      stale when a later UI commit moves HEAD, rejecting empty waivers and non-coordinator
//!      waiver attempts, and skipping non-UI Swift/TS logic edits).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "PDD spec tests assert exact failure and pass paths explicitly"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use proptest::prelude::*;
use proptest::test_runner::{Config as ProptestConfig, RngSeed};
use tempfile::TempDir;

use swarm_runner::adapters::broker::{AddWorkerParams, SwarmBroker};
use swarm_runner::adapters::packs_loader::PacksLoader;
use swarm_runner::core::check_mode::CheckMode;
use swarm_runner::core::completion::{
    BuilderTip, CompletionGateContext, ObligationStatus, ProofDetail, ProofKind, ProofRecord,
    SafetyProof, TicketGateStatus, UI_PROFILE_DOMAINS, VerificationLedger, VisualWaiver,
    evaluate_completion_gate, has_ui_profile, is_ui_file, is_ui_profile, validate_visual_waiver,
};
use swarm_runner::core::pdd::{InvariantSignOff, PddSpec, SignOffMode};
use swarm_runner::core::providers::{
    FailoverConfig, ModelFamily, ModelsConfig, ProviderId, RoleModelTarget, classify_model_family,
    select_whole_run_reviewer,
};
use swarm_runner::core::types::{
    CoreError, MemberName, ProofTier, RoleId, WorkflowMode, WorkspaceMode,
};

// =========================================================================
// Shared Helpers (Cross-Platform Windows + macOS CI Hygiene)
// =========================================================================

const FORBIDDEN_PROJECT_TOKENS: [&str; 2] = ["vortadesign", "vorta"];

fn packs_roles_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("packs/roles")
}

fn load_tier3_role_persona(role: RoleId) -> String {
    let tmp = TempDir::new().expect("tempdir for tier-3 fallback");
    let empty_target = tmp.path().join("empty-target");
    fs::create_dir_all(&empty_target).expect("mkdir empty target");
    let loader = PacksLoader::new(tmp.path().join("nonexistent-packs"));
    loader.load_role_persona(&empty_target, role)
}

fn render_prompt_tier3(repo: &Path, empty_packs: &Path, role: &str) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_swarm-runner"))
        .args([
            "render-prompt",
            "--target",
            repo.to_str().expect("repo path utf-8"),
            "--role",
            role,
            "--name",
            &format!("{role}-1"),
            "--brief",
            "verify T2 role pack mandates",
        ])
        .env("SWARM_RUNNER_PACKS", empty_packs)
        .output()
        .expect("run swarm-runner render-prompt");
    assert!(
        out.status.success(),
        "render-prompt failed for {role}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn extract_h2_section(doc: &str, heading: &str) -> Option<String> {
    let target = format!("## {heading}");
    let mut collecting = false;
    let mut lines = Vec::new();
    for line in doc.lines() {
        let trimmed = line.trim();
        if trimmed == target {
            collecting = true;
            continue;
        }
        if collecting && (trimmed.starts_with("## ") || trimmed == "---") {
            break;
        }
        if collecting {
            lines.push(line);
        }
    }
    collecting.then(|| lines.join("\n"))
}

fn extract_markdown_items(section: &str) -> Vec<String> {
    let mut items: Vec<String> = Vec::new();
    for line in section.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let starts_numbered = trimmed.split_once(". ").is_some_and(|(prefix, _)| {
            !prefix.is_empty() && prefix.bytes().all(|b| b.is_ascii_digit())
        });
        if trimmed.starts_with("- ") || trimmed.starts_with("* ") || starts_numbered {
            items.push(trimmed.to_owned());
        } else if let Some(last) = items.last_mut() {
            last.push(' ');
            last.push_str(trimmed);
        } else {
            items.push(trimmed.to_owned());
        }
    }
    items
}

fn contains_any_ci(haystack_lower: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| haystack_lower.contains(n))
}

fn write_f(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("mkdir parent");
    }
    fs::write(path, body).expect("write file");
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t2-spec", "-c", "user.email=t2@test.local"])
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
}

fn init_repo_with_domains(dir: &Path, domains: &[&str]) -> String {
    let domain_list = domains
        .iter()
        .map(|d| format!("\"{d}\""))
        .collect::<Vec<_>>()
        .join(", ");
    write_f(&dir.join("README.md"), "# t2 visual gate fixture\n");
    write_f(
        &dir.join(".swarm/project.toml"),
        &format!("[project]\nproof_tier = \"fast\"\ndomains = [{domain_list}]\njigs = []\n"),
    );
    git(dir, &["init", "-q"]);
    git(dir, &["config", "core.autocrlf", "false"]);
    git(dir, &["config", "core.eol", "lf"]);
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", "init"]);
    git(dir, &["rev-parse", "HEAD"])
}

fn member(name: &str) -> MemberName {
    MemberName::parse_any(name).expect("valid member name")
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

fn locked_spec(id: &str, tier: ProofTier) -> PddSpec {
    let mut spec = PddSpec::new(
        id.to_owned(),
        tier,
        member("spec-author"),
        vec!["T2 invariant".to_owned()],
        vec!["tests/pdd_fault_matrix_roles.rs".to_owned()],
    );
    spec.record_sign_off(InvariantSignOff {
        mode: SignOffMode::Autonomous,
        approver: "reviewer".to_owned(),
        approved_at_utc: "2026-12-12T00:00:00Z".to_owned(),
    })
    .expect("signoff");
    spec.lock("base0001".to_owned()).expect("lock");
    spec
}

fn full_check_rec(head: &str, passed: bool) -> ProofRecord {
    ProofRecord {
        kind: ProofKind::FullCheck,
        commit_sha: Some(head.to_owned()),
        runner: member("qa"),
        runner_role: RoleId::Qa,
        passed,
        summary: "full check".to_owned(),
        recorded_at_utc: "2026-12-12T00:00:00Z".to_owned(),
        detail: ProofDetail::FullCheck {
            mode: CheckMode::Full,
            clean_commit: true,
            on_repo_root: true,
        },
    }
}

fn spec_test_rec(spec_id: &str, head: &str, passed: bool) -> ProofRecord {
    ProofRecord {
        kind: ProofKind::SpecTests,
        commit_sha: Some(head.to_owned()),
        runner: member("qa"),
        runner_role: RoleId::Qa,
        passed,
        summary: "spec tests".to_owned(),
        recorded_at_utc: "2026-12-12T00:00:00Z".to_owned(),
        detail: ProofDetail::SpecTests {
            spec_id: spec_id.to_owned(),
            target_member: None,
            command: Some("cargo test".to_owned()),
        },
    }
}

fn blast_rec(head: &str) -> ProofRecord {
    ProofRecord {
        kind: ProofKind::BlastRadius,
        commit_sha: Some(head.to_owned()),
        runner: member("reviewer"),
        runner_role: RoleId::Reviewer,
        passed: true,
        summary: "blast radius".to_owned(),
        recorded_at_utc: "2026-12-12T00:00:00Z".to_owned(),
        detail: ProofDetail::BlastRadius {
            proofs: vec![SafetyProof {
                surface: "visual-gate".to_owned(),
                safety_fact: "enforces visual critic or non-empty waiver".to_owned(),
                proof_step: 4,
                command: "cargo test --test pdd_fault_matrix_roles".to_owned(),
                exit_code: 0,
                observed: "all assertions passed".to_owned(),
            }],
        },
    }
}

fn signoff_rec(
    verifier: &str,
    role: RoleId,
    builder: Option<&str>,
    head: &str,
    approved: bool,
) -> ProofRecord {
    ProofRecord {
        kind: ProofKind::ReviewSignOff,
        commit_sha: Some(head.to_owned()),
        runner: member(verifier),
        runner_role: role,
        passed: approved,
        summary: if approved { "approved" } else { "rejected" }.to_owned(),
        recorded_at_utc: "2026-12-12T00:00:00Z".to_owned(),
        detail: ProofDetail::ReviewSignOff {
            builder: builder.map(member),
            ticket: None,
            evidence: "checked".to_owned(),
            checks_run: Vec::new(),
        },
    }
}

fn visual_qa_rec(verifier: &str, role: RoleId, head: &str, passed: bool) -> ProofRecord {
    ProofRecord {
        kind: ProofKind::VisualQa,
        commit_sha: Some(head.to_owned()),
        runner: member(verifier),
        runner_role: role,
        passed,
        summary: if passed { "visual ok" } else { "visual fail" }.to_owned(),
        recorded_at_utc: "2026-12-12T00:00:00Z".to_owned(),
        detail: ProofDetail::VisualQa {
            screenshots: vec!["qa/desktop-light.png".to_owned()],
        },
    }
}

fn base_ui_ctx<'a>(
    head: Option<&'a str>,
    specs: &'a [PddSpec],
    ledger: &'a VerificationLedger,
    builders: &'a [BuilderTip],
    tickets: &'a [TicketGateStatus],
    visual_waiver: Option<&'a VisualWaiver>,
) -> CompletionGateContext<'a> {
    CompletionGateContext {
        workflow_mode: WorkflowMode::Standard,
        proof_tier: ProofTier::Standard,
        current_head_sha: head,
        changed_files_count: 1,
        has_builders: true,
        builders,
        tickets,
        specs,
        ledger,
        frontend_ui_active: true,
        ui_files_changed: true,
        visual_waiver,
        formal_files_changed: false,
        override_reason: None,
        min_mutation_kill_rate: None,
        unreviewed_commits: &[],
        discovered_verification_packs: &[],
        bench_files_changed: false,
        benchmark_opt_in: false,
        discovered_benchmarks: &[],
        council_gate: None,
    }
}

fn add_worker_with_model(
    broker: &SwarmBroker,
    name: &str,
    role: RoleId,
    workspace: WorkspaceMode,
    model: Option<&str>,
    ticket: Option<&str>,
) {
    broker
        .add_worker_on_ticket(
            &MemberName::coordinator(),
            AddWorkerParams {
                name: name.to_owned(),
                role,
                brief: format!("Role {name}"),
                model: model.map(ToOwned::to_owned),
                workspace,
                channels: vec!["main".to_owned()],
                fork: None,
                owned_paths: Vec::new(),
            },
            ticket,
        )
        .expect("add worker");
}

// =========================================================================
// INV-T2-1: Role Packs Parity & Binding Mandates
// =========================================================================

fn assert_spec_author_t2_mandates(label: &str, doc: &str) {
    let section_opt = extract_h2_section(doc, "What gets a spec");
    assert!(
        section_opt.is_some(),
        "{label}: missing `## What gets a spec` section"
    );
    let section = section_opt.expect("checked above");
    let items = extract_markdown_items(&section);

    // 1. Compound-fault coverage mandate.
    let compound_opt = items.iter().find(|item| {
        let low = item.to_ascii_lowercase();
        low.contains("compound") && low.contains("fault")
    });
    assert!(
        compound_opt.is_some(),
        "{label}: `## What gets a spec` must have a dedicated compound-fault mandate"
    );
    let compound_item = compound_opt.expect("checked above");
    let compound_low = compound_item.to_ascii_lowercase();
    assert!(
        compound_low.contains("must"),
        "{label}: compound-fault rule must use binding normative language (`must`): {compound_item}"
    );
    for (topic, needles) in [
        ("auth/session renewal", &["auth", "session", "renewal"][..]),
        ("offline outbox/sync", &["outbox", "offline", "sync"][..]),
        (
            "multi-step uploads/mutations",
            &["multi-step", "upload", "mutation"][..],
        ),
        (
            "compound fault example (401/503/cancel/close)",
            &["401", "503", "empty cache", "mid-flight", "store close"][..],
        ),
    ] {
        assert!(
            contains_any_ci(&compound_low, needles),
            "{label}: compound-fault mandate must cover {topic}: {compound_item}"
        );
    }

    // 2. Persistence-across-reopen coverage mandate.
    let reopen_opt = items.iter().find(|item| {
        let low = item.to_ascii_lowercase();
        (low.contains("reopen") || low.contains("cold-reopen"))
            && (low.contains("persist") || low.contains("cache") || low.contains("sqlite"))
    });
    assert!(
        reopen_opt.is_some(),
        "{label}: `## What gets a spec` must have a dedicated persistence-across-reopen mandate"
    );
    let reopen_item = reopen_opt.expect("checked above");
    let reopen_low = reopen_item.to_ascii_lowercase();
    assert!(
        reopen_low.contains("must"),
        "{label}: reopen-persistence rule must use binding normative language (`must`): {reopen_item}"
    );
    for (topic, needles) in [
        (
            "local cache / SQLite",
            &["sqlite", "local cache", "cache"][..],
        ),
        ("paginated views / cursors", &["paginat", "cursor"][..]),
        (
            "tear down and reconstruct fresh from disk",
            &[
                "tear down",
                "teardown",
                "reconstruct",
                "from disk",
                "cold-reopen",
            ][..],
        ),
        (
            "queued commands / mutations surviving",
            &["queued", "mutation", "survive"][..],
        ),
    ] {
        assert!(
            contains_any_ci(&reopen_low, needles),
            "{label}: reopen-persistence mandate must cover {topic}: {reopen_item}"
        );
    }

    // Preserve existing concurrency-barrier mandate.
    assert!(
        section.to_ascii_lowercase().contains("barrier")
            && section.to_ascii_lowercase().contains("timeout"),
        "{label}: must preserve existing concurrency-barrier + timeout mandate"
    );
}

fn assert_reviewer_t2_mandates(label: &str, doc: &str) {
    let section_opt = extract_h2_section(doc, "Reviewing and challenging specs");
    assert!(
        section_opt.is_some(),
        "{label}: missing `## Reviewing and challenging specs` section"
    );
    let section = section_opt.expect("checked above");
    let items = extract_markdown_items(&section);

    let fault_matrix_opt = items.iter().find(|item| {
        let low = item.to_ascii_lowercase();
        (low.contains("compound") && low.contains("fault"))
            && (low.contains("reopen") || low.contains("persistence"))
    });
    assert!(
        fault_matrix_opt.is_some(),
        "{label}: `## Reviewing and challenging specs` must require blocking specs lacking compound-fault or reopen-persistence tests"
    );
    let fault_matrix_item = fault_matrix_opt.expect("checked above");
    let fm_low = fault_matrix_item.to_ascii_lowercase();
    assert!(
        contains_any_ci(&fm_low, &["block", "reject", "must"]),
        "{label}: reviewer fault-matrix rule must be binding (block/reject/must): {fault_matrix_item}"
    );
    assert!(
        fm_low.contains("approve_invariants"),
        "{label}: reviewer fault-matrix rule must explicitly block `approve_invariants`: {fault_matrix_item}"
    );

    // Must mention checking `t=spec` Jev fault-matrix checklist when present.
    let section_low = section.to_ascii_lowercase();
    assert!(
        section_low.contains("jev") && section_low.contains("t=spec"),
        "{label}: `## Reviewing and challenging specs` must instruct reviewer to check `t=spec` Jev fault-matrix checklist when present"
    );

    // Preserve existing critical reviewer phrases.
    for phrase in [
        "impact_scan",
        "including single-ticket runs",
        "verify{action:\"record_blast_radius\"",
        "verify{action:\"record_signoff\"",
    ] {
        assert!(
            doc.contains(phrase),
            "{label}: must preserve existing phrase `{phrase}`"
        );
    }
}

fn assert_coordinator_t2_mandates(label: &str, doc: &str) {
    let low = doc.to_ascii_lowercase();

    // 1. Cross-family whole-run-reviewer selection rule.
    assert!(
        contains_any_ci(
            &low,
            &[
                "cross-family",
                "different model family",
                "different flagship model family",
                "distinct model family",
                "different provider family"
            ]
        ),
        "{label}: coordinator.md must specify cross-family model selection for whole-run-reviewer"
    );
    assert!(
        contains_any_ci(
            &low,
            &["whole-run-reviewer", "whole-run reviewer", "whole run"]
        ),
        "{label}: coordinator.md cross-family rule must apply to whole-run-reviewer"
    );
    assert!(
        contains_any_ci(
            &low,
            &[
                "single-family",
                "single provider family",
                "one provider family",
                "explicit note"
            ]
        ) && contains_any_ci(
            &low,
            &["unavailable", "unconfigured", "never silently substitute"]
        ),
        "{label}: coordinator.md must document single-family fallback note and forbid silently substituting an unavailable provider"
    );

    // 2. Default `@visual-critic` across UI profiles + explicit waiver.
    for profile in UI_PROFILE_DOMAINS {
        assert!(
            low.contains(profile),
            "{label}: coordinator.md must include UI profile `{profile}` for default @visual-critic"
        );
    }
    assert!(
        low.contains("@visual-critic") && low.contains("waiver"),
        "{label}: coordinator.md must specify default `@visual-critic` sign-off with an explicit waiver reason"
    );

    // Preserve existing mode lines required by `src/core/packs.rs`.
    assert!(
        doc.contains("`quick_fix` (roles:") && doc.contains("`design_iteration` (roles:"),
        "{label}: coordinator.md must preserve `quick_fix` and `design_iteration` mode lines"
    );
}

#[test]
fn inv_t2_role_packs_tier3_parity_and_compound_fault_reopen_mandates() {
    let roles_dir = packs_roles_dir();

    // 1. Disk == Tier-3 embedded parity for all 3 T2 role packs.
    let spec_disk =
        fs::read_to_string(roles_dir.join("spec-author.md")).expect("read spec-author.md");
    let spec_t3 = load_tier3_role_persona(RoleId::SpecAuthor);
    assert_eq!(
        spec_t3, spec_disk,
        "Tier-3 embedded spec-author.md must match packs/roles/spec-author.md"
    );
    assert_spec_author_t2_mandates("tier3:spec-author", &spec_t3);

    let rev_disk = fs::read_to_string(roles_dir.join("reviewer.md")).expect("read reviewer.md");
    let rev_t3 = load_tier3_role_persona(RoleId::Reviewer);
    assert_eq!(
        rev_t3, rev_disk,
        "Tier-3 embedded reviewer.md must match packs/roles/reviewer.md"
    );
    assert_reviewer_t2_mandates("tier3:reviewer", &rev_t3);

    let coord_disk =
        fs::read_to_string(roles_dir.join("coordinator.md")).expect("read coordinator.md");
    let coord_t3 = load_tier3_role_persona(RoleId::Coordinator);
    assert_eq!(
        coord_t3, coord_disk,
        "Tier-3 embedded coordinator.md must match packs/roles/coordinator.md"
    );
    assert_coordinator_t2_mandates("tier3:coordinator", &coord_t3);

    // 2. Live `swarm-runner render-prompt` with empty SWARM_RUNNER_PACKS (Tier-3 fallback).
    let tmp = TempDir::new().expect("tempdir");
    let empty_packs = tmp.path().join("empty-packs");
    let target_repo = tmp.path().join("target-repo");
    fs::create_dir_all(&empty_packs).expect("mkdir empty packs");
    write_f(
        &target_repo.join(".swarm/project.toml"),
        "[project]\nproof_tier = \"standard\"\njigs = []\n",
    );

    assert_spec_author_t2_mandates(
        "render-prompt:spec-author",
        &render_prompt_tier3(&target_repo, &empty_packs, "spec-author"),
    );
    assert_reviewer_t2_mandates(
        "render-prompt:reviewer",
        &render_prompt_tier3(&target_repo, &empty_packs, "reviewer"),
    );
    assert_coordinator_t2_mandates(
        "render-prompt:coordinator",
        &render_prompt_tier3(&target_repo, &empty_packs, "coordinator"),
    );

    // 3. Project-agnostic hygiene.
    for (name, text) in [
        ("spec-author", &spec_t3),
        ("reviewer", &rev_t3),
        ("coordinator", &coord_t3),
    ] {
        let low = text.to_ascii_lowercase();
        for forbidden in FORBIDDEN_PROJECT_TOKENS {
            assert!(
                !low.contains(forbidden),
                "{name}.md must remain project-agnostic (found forbidden token `{forbidden}`)"
            );
        }
    }
}

// =========================================================================
// INV-T2-2: Cross-Family Whole-Run Reviewer Selection
// =========================================================================

#[test]
fn inv_t2_classify_model_family_handles_direct_and_multi_model_harnesses() {
    assert_eq!(
        classify_model_family("claude", "opus"),
        ModelFamily::Anthropic
    );
    assert_eq!(
        classify_model_family("claude", "sonnet"),
        ModelFamily::Anthropic
    );
    assert_eq!(
        classify_model_family("omp", "claude-sonnet-4-5"),
        ModelFamily::Anthropic
    );
    assert_eq!(
        classify_model_family("pi", "claude-opus-4-6"),
        ModelFamily::Anthropic
    );

    assert_eq!(
        classify_model_family("antigravity", "neon"),
        ModelFamily::Google
    );
    assert_eq!(
        classify_model_family("antigravity", "carbon"),
        ModelFamily::Google
    );
    assert_eq!(
        classify_model_family("omp", "gemini-2.5-pro"),
        ModelFamily::Google
    );

    assert_eq!(
        classify_model_family("codex", "gpt-5.4"),
        ModelFamily::OpenAi
    );
    assert_eq!(classify_model_family("codex", "o3"), ModelFamily::OpenAi);
    assert_eq!(
        classify_model_family("omp", "gpt-5-codex"),
        ModelFamily::OpenAi
    );

    assert_ne!(
        classify_model_family("claude", "opus"),
        classify_model_family("antigravity", "carbon")
    );
    assert_ne!(
        classify_model_family("claude", "opus"),
        classify_model_family("codex", "gpt-5.4")
    );
}

#[test]
fn inv_t2_cross_family_whole_run_reviewer_unit_scenarios() {
    // 1. Default config (claude/opus reviewer + antigravity/neon defaults):
    //    Ticket reviewer on opus (Anthropic) -> whole-run-reviewer chooses Google (neon).
    let default_cfg = ModelsConfig::default();
    let sel = select_whole_run_reviewer(
        &default_cfg,
        "opus",
        Some(&[ProviderId::Claude, ProviderId::Antigravity]),
    )
    .expect("two healthy families must succeed");
    assert_eq!(sel.ticket_reviewer_family, ModelFamily::Anthropic);
    assert_eq!(sel.selected_family, ModelFamily::Google);
    assert!(sel.cross_family);
    assert!(sel.fallback_note.is_none());
    assert_eq!(sel.target.provider, "antigravity");
    assert_eq!(sel.target.model, "neon");

    // 2. Symmetric direction: ticket reviewer on Gemini/Carbon -> selects Claude Opus.
    let mut roles = BTreeMap::new();
    roles.insert(
        "reviewer".to_owned(),
        target("acp", "antigravity", "carbon"),
    );
    let reverse_cfg = ModelsConfig {
        defaults: target("claude", "claude", "opus"),
        roles,
        failover: FailoverConfig::default(),
        tools: BTreeMap::new(),
        council: swarm_runner::core::council::CouncilConfig::default(),
    };
    let rev_sel = select_whole_run_reviewer(
        &reverse_cfg,
        "carbon",
        Some(&[ProviderId::Antigravity, ProviderId::Claude]),
    )
    .expect("reverse direction must succeed");
    assert_eq!(rev_sel.ticket_reviewer_family, ModelFamily::Google);
    assert_eq!(rev_sel.selected_family, ModelFamily::Anthropic);
    assert!(rev_sel.cross_family);
    assert!(rev_sel.fallback_note.is_none());
    assert_eq!(rev_sel.target.provider, "claude");
    assert_eq!(rev_sel.target.model, "opus");

    // 3. Same-family multi-harness trap: claude/opus + omp/claude-sonnet-4-5 are BOTH Anthropic!
    let mut same_fam_roles = BTreeMap::new();
    same_fam_roles.insert("reviewer".to_owned(), target("claude", "claude", "opus"));
    let same_fam_cfg = ModelsConfig {
        defaults: target("acp", "omp", "claude-sonnet-4-5"),
        roles: same_fam_roles,
        failover: FailoverConfig::default(),
        tools: BTreeMap::new(),
        council: swarm_runner::core::council::CouncilConfig::default(),
    };
    let same_fam_sel = select_whole_run_reviewer(
        &same_fam_cfg,
        "opus",
        Some(&[ProviderId::Claude, ProviderId::Omp]),
    )
    .expect("single effective family must fall back cleanly");
    assert_eq!(same_fam_sel.ticket_reviewer_family, ModelFamily::Anthropic);
    assert_eq!(same_fam_sel.selected_family, ModelFamily::Anthropic);
    assert!(
        !same_fam_sel.cross_family,
        "claude/opus and omp/claude-sonnet-4-5 share Anthropic family and must NOT report cross_family=true"
    );
    assert!(
        same_fam_sel
            .fallback_note
            .as_deref()
            .is_some_and(|n| !n.trim().is_empty()),
        "single-family fallback must carry an explicit non-empty note"
    );

    // 4. Only 1 healthy provider when 2 are configured: MUST NOT pick the unhealthy provider.
    let single_healthy =
        select_whole_run_reviewer(&default_cfg, "opus", Some(&[ProviderId::Claude]))
            .expect("single healthy provider falls back cleanly");
    assert_eq!(single_healthy.target.provider, "claude");
    assert!(!single_healthy.cross_family);
    assert!(
        single_healthy
            .fallback_note
            .as_deref()
            .is_some_and(|n| !n.trim().is_empty())
    );

    // 5. Zero healthy configured providers: MUST return Err (never silently substitute!).
    assert!(
        select_whole_run_reviewer(&default_cfg, "opus", Some(&[])).is_err(),
        "zero healthy providers must fail instead of silently substituting"
    );
    assert!(
        select_whole_run_reviewer(&default_cfg, "opus", Some(&[ProviderId::Codex])).is_err(),
        "unconfigured healthy provider must fail instead of inventing a target"
    );
}

fn arb_configured_target() -> impl Strategy<Value = (ProviderId, RoleModelTarget)> {
    prop_oneof![
        Just((ProviderId::Claude, target("claude", "claude", "opus"))),
        Just((ProviderId::Claude, target("claude", "claude", "sonnet"))),
        Just((
            ProviderId::Antigravity,
            target("acp", "antigravity", "carbon")
        )),
        Just((
            ProviderId::Antigravity,
            target("acp", "antigravity", "neon")
        )),
        Just((ProviderId::Codex, target("codex", "codex", "gpt-5.4"))),
        Just((ProviderId::Omp, target("acp", "omp", "claude-sonnet-4-5"))),
        Just((ProviderId::Omp, target("acp", "omp", "gemini-2.5-pro"))),
        Just((ProviderId::Pi, target("pi", "pi", "claude-sonnet-4-5"))),
    ]
}

fn arb_provider_subset() -> impl Strategy<Value = Vec<ProviderId>> {
    proptest::collection::vec(
        prop_oneof![
            Just(ProviderId::Claude),
            Just(ProviderId::Antigravity),
            Just(ProviderId::Codex),
            Just(ProviderId::Omp),
            Just(ProviderId::Pi),
            Just(ProviderId::Opencode),
        ],
        0..=6,
    )
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 96,
        rng_seed: RngSeed::Fixed(0x5432_C100_0001),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]
    #[test]
    fn inv_t2_cross_family_whole_run_reviewer_proptest(
        defaults_pair in arb_configured_target(),
        reviewer_pair in arb_configured_target(),
        extra_pairs in proptest::collection::vec(arb_configured_target(), 0..=3),
        healthy in arb_provider_subset(),
    ) {
        let mut roles = BTreeMap::new();
        roles.insert("reviewer".to_owned(), reviewer_pair.1.clone());
        for (idx, (_, t)) in extra_pairs.iter().enumerate() {
            roles.insert(format!("role-{idx}"), t.clone());
        }
        let cfg = ModelsConfig {
            defaults: defaults_pair.1.clone(),
            roles,
            failover: FailoverConfig::default(),
            tools: BTreeMap::new(),
            council: swarm_runner::core::council::CouncilConfig::default(),
        };
        let ticket_model = reviewer_pair.1.model.clone();
        let ticket_family = classify_model_family(&reviewer_pair.1.provider, &ticket_model);

        let healthy_names: BTreeSet<&str> = healthy.iter().map(|p| p.as_str()).collect();
        let mut configured_healthy: Vec<&RoleModelTarget> = Vec::new();
        for cand in std::iter::once(&cfg.defaults).chain(cfg.roles.values()) {
            if healthy_names.contains(cand.provider.as_str()) {
                configured_healthy.push(cand);
            }
        }

        let res = select_whole_run_reviewer(&cfg, &ticket_model, Some(&healthy));
        if configured_healthy.is_empty() {
            prop_assert!(
                res.is_err(),
                "must refuse to silently substitute when zero configured targets are healthy"
            );
        } else {
            let sel = res.expect("must succeed when at least one configured target is healthy");
            // 1. Selected target MUST come from configured & healthy targets.
            prop_assert!(
                configured_healthy.iter().any(|c| {
                    c.driver == sel.target.driver
                        && c.provider == sel.target.provider
                        && c.model == sel.target.model
                }),
                "selected target {:?} was not among configured healthy candidates {:?}",
                sel.target,
                configured_healthy
            );
            // 2. Family classification is consistent.
            let actual_fam = classify_model_family(&sel.target.provider, &sel.target.model);
            prop_assert_eq!(&sel.selected_family, &actual_fam);
            prop_assert_eq!(&sel.ticket_reviewer_family, &ticket_family);
            prop_assert_eq!(sel.cross_family, sel.selected_family != sel.ticket_reviewer_family);

            // 3. Cross-family whenever a distinct healthy configured family exists;
            //    otherwise clean single-family fallback with non-empty note.
            let distinct_other_exists = configured_healthy
                .iter()
                .any(|c| classify_model_family(&c.provider, &c.model) != ticket_family);
            if distinct_other_exists {
                prop_assert!(
                    sel.cross_family,
                    "distinct healthy configured family existed, yet selector stayed in {:?}",
                    sel.selected_family
                );
                prop_assert!(sel.fallback_note.is_none());
            } else {
                prop_assert!(!sel.cross_family);
                prop_assert!(
                    sel.fallback_note
                        .as_deref()
                        .is_some_and(|n| !n.trim().is_empty()),
                    "single-family fallback must include a non-empty fallback_note"
                );
            }
        }
    }
}

#[test]
fn inv_t2_broker_spawns_cross_family_whole_run_reviewer() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    init_repo_with_domains(&repo, &["cli-devtools"]);
    let cfg = ModelsConfig::default();
    let rev_default = cfg.resolve(RoleId::Reviewer);

    // 1. Multi-family ModelsConfig::default() forward case:
    //    Ticket reviewer on t1 uses default claude/opus (Anthropic); no-ticket reviewer with a
    //    neutral name (`seam-rev`, NOT named `whole-run-reviewer`) must resolve to Google (`neon`).
    let (broker, _) = SwarmBroker::open_in_memory_with_models_config(
        repo.clone(),
        tmp.path().join("run-multi"),
        ModelsConfig::default(),
    )
    .expect("open multi-family broker");

    add_worker_with_model(
        &broker,
        "reviewer-t1",
        RoleId::Reviewer,
        WorkspaceMode::Inherit,
        None,
        Some("t1"),
    );
    add_worker_with_model(
        &broker,
        "seam-rev",
        RoleId::Reviewer,
        WorkspaceMode::Inherit,
        None,
        None,
    );

    let members = broker.list_members().expect("list members");
    let ticket_rev = members
        .iter()
        .find(|m| m.name.as_str() == "reviewer-t1")
        .expect("ticket reviewer");
    let whole_rev = members
        .iter()
        .find(|m| m.name.as_str() == "seam-rev")
        .expect("no-ticket reviewer");

    let ticket_target = cfg
        .configured_target(&rev_default, &ticket_rev.model)
        .unwrap_or(&rev_default);
    let whole_target = cfg
        .configured_target(&rev_default, &whole_rev.model)
        .expect("whole-run reviewer model must match a configured target");

    assert_eq!(
        classify_model_family(&ticket_target.provider, &ticket_target.model),
        ModelFamily::Anthropic
    );
    assert_eq!(
        classify_model_family(&whole_target.provider, &whole_target.model),
        ModelFamily::Google,
        "broker must spawn no-ticket reviewer on a distinct family from the ticket reviewer (ticket={}, whole={})",
        ticket_rev.model,
        whole_rev.model
    );

    // 2. Owner's reverse case: ticket reviewer on t1 explicitly runs `neon` (Google);
    //    no-ticket reviewer (`audit-rev`, model: None) MUST inspect the actual ticket reviewer's
    //    model and resolve to Anthropic (`opus`), while `reviewer-t1` stays on `neon`.
    let (rev_broker, _) = SwarmBroker::open_in_memory_with_models_config(
        repo.clone(),
        tmp.path().join("run-reverse"),
        ModelsConfig::default(),
    )
    .expect("open reverse-case broker");

    add_worker_with_model(
        &rev_broker,
        "reviewer-t1",
        RoleId::Reviewer,
        WorkspaceMode::Inherit,
        Some("neon"),
        Some("t1"),
    );
    add_worker_with_model(
        &rev_broker,
        "audit-rev",
        RoleId::Reviewer,
        WorkspaceMode::Inherit,
        None,
        None,
    );

    let rev_members = rev_broker.list_members().expect("reverse members");
    let rev_ticket = rev_members
        .iter()
        .find(|m| m.name.as_str() == "reviewer-t1")
        .expect("reverse ticket reviewer");
    let rev_whole = rev_members
        .iter()
        .find(|m| m.name.as_str() == "audit-rev")
        .expect("reverse no-ticket reviewer");

    assert_eq!(
        rev_ticket.model, "neon",
        "ticket reviewer must keep its explicit Google model"
    );
    let rev_whole_target = cfg
        .configured_target(&rev_default, &rev_whole.model)
        .expect("reverse whole-run reviewer model must match a configured target");
    assert_eq!(
        classify_model_family(&rev_whole_target.provider, &rev_whole_target.model),
        ModelFamily::Anthropic,
        "when ticket reviewer used neon (Google), no-ticket reviewer must pick Anthropic (got {})",
        rev_whole.model
    );

    // 3. Single-family ModelsConfig: falls back cleanly without inventing an unconfigured model.
    let opus = target("claude", "claude", "opus");
    let mut single_roles = BTreeMap::new();
    single_roles.insert("reviewer".to_owned(), opus.clone());
    let single_cfg = ModelsConfig {
        defaults: opus,
        roles: single_roles,
        failover: FailoverConfig::default(),
        tools: BTreeMap::new(),
        council: swarm_runner::core::council::CouncilConfig::default(),
    };
    let (single_broker, _) = SwarmBroker::open_in_memory_with_models_config(
        repo,
        tmp.path().join("run-single"),
        single_cfg,
    )
    .expect("open single-family broker");
    add_worker_with_model(
        &single_broker,
        "reviewer-t1",
        RoleId::Reviewer,
        WorkspaceMode::Inherit,
        None,
        Some("t1"),
    );
    add_worker_with_model(
        &single_broker,
        "seam-single",
        RoleId::Reviewer,
        WorkspaceMode::Inherit,
        None,
        None,
    );
    let single_whole = single_broker
        .list_members()
        .expect("single members")
        .into_iter()
        .find(|m| m.name.as_str() == "seam-single")
        .expect("single-family no-ticket reviewer");
    assert_eq!(single_whole.model, "opus");
}

// =========================================================================
// INV-T2-3: UI-Profile Detection, `@visual-critic` Gate & Coordinator Waiver
// =========================================================================

#[test]
fn inv_t2_ui_profile_and_ui_file_detection() {
    for domain in [
        "frontend-ui",
        "FRONTEND-UI",
        "ios",
        "iOS",
        "swiftui",
        "SwiftUI",
        "mobile-ui",
        "desktop-ui",
        "  ios  ",
    ] {
        assert!(
            is_ui_profile(domain),
            "expected UI profile `{domain}` to return true"
        );
        assert!(has_ui_profile(&[domain.to_owned()]));
    }
    for non_ui in ["cli-devtools", "analytics-simulation", "backend", "", "   "] {
        assert!(
            !is_ui_profile(non_ui),
            "expected non-UI profile `{non_ui}` to return false"
        );
        assert!(!has_ui_profile(&[non_ui.to_owned()]));
    }

    for ui_path in [
        "ui/hub/index.html",
        "UI/App.swift",
        "src/components/Header.tsx",
        "src/views/Dashboard.vue",
        "src/Card.svelte",
        "styles/theme.scss",
        "Sources/Views/HomeView.swift",
        "App/Screens/ProfileScreen.swift",
        "ios/Main.storyboard",
        "ios/Header.xib",
        "Resources/Assets.xcassets/Icon.imageset/Contents.json",
    ] {
        assert!(
            is_ui_file(ui_path),
            "expected UI file `{ui_path}` to be detected"
        );
    }

    for non_ui_path in [
        "src/core/auth.rs",
        "src/api/client.ts",
        "Sources/Networking/APIClient.swift",
        "Sources/Models/User.swift",
        "App/Services/AuthStore.swift",
        "Package.swift",
        "Cargo.toml",
        "README.md",
        "Tests/AuthTests.swift",
        "docs/design.md",
    ] {
        assert!(
            !is_ui_file(non_ui_path),
            "expected non-UI file `{non_ui_path}` NOT to trigger UI gate"
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        rng_seed: RngSeed::Fixed(0x5432_C100_0002),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]
    #[test]
    fn inv_t2_validate_visual_waiver_rejects_empty_and_whitespace(ws in "[ \t\r\n]{0,24}") {
        prop_assert!(
            validate_visual_waiver(&ws).is_err(),
            "whitespace-only waiver {:?} must be rejected",
            ws
        );
    }

    #[test]
    fn inv_t2_validate_visual_waiver_accepts_non_empty_trimmed(
        lead in "[ \t]{0,4}",
        body in "[a-zA-Z0-9][a-zA-Z0-9 ,./:-]{2,40}",
        trail in "[ \t]{0,4}",
    ) {
        let raw = format!("{lead}{body}{trail}");
        let validated = validate_visual_waiver(&raw).expect("non-empty waiver must succeed");
        prop_assert_eq!(validated, body.trim());
    }
}

#[test]
fn inv_t2_completion_gate_pure_visual_critic_and_waiver_rules() {
    let specs = [locked_spec("s1", ProofTier::Standard)];
    let builders = [BuilderTip {
        name: member("builder-1"),
        live: true,
        tip: Some("h1".to_owned()),
        merged: true,
    }];
    let tickets = [TicketGateStatus {
        id: "t1".to_owned(),
        has_builder: true,
        merged: true,
    }];

    let mut base_ledger = VerificationLedger::default();
    base_ledger.record(full_check_rec("h1", true));
    base_ledger.record(spec_test_rec("s1", "h1", true));
    base_ledger.record(blast_rec("h1"));
    base_ledger.record(signoff_rec(
        "reviewer-1",
        RoleId::Reviewer,
        Some("builder-1"),
        "h1",
        true,
    ));
    base_ledger.record(signoff_rec("qa-1", RoleId::Qa, None, "h1", true));

    // 1. UI-active + UI files changed blocks with `visual_qa_required` despite @reviewer + @qa sign-off.
    let blocked = evaluate_completion_gate(&base_ui_ctx(
        Some("h1"),
        &specs,
        &base_ledger,
        &builders,
        &tickets,
        None,
    ));
    assert!(
        !blocked.passed,
        "UI ticket without @visual-critic must block"
    );
    assert!(
        blocked
            .blockers
            .iter()
            .any(|b| b.code == "visual_qa_required"),
        "expected visual_qa_required blocker, got: {:?}",
        blocked.blockers
    );

    // 2. Empty, whitespace-only, and unanchored waivers MUST be rejected (gate still blocks).
    for bad_waiver in ["", "   ", "\t\n  "] {
        let w = VisualWaiver {
            reason: bad_waiver.to_owned(),
            commit_sha: Some("h1".to_owned()),
        };
        let still_blocked = evaluate_completion_gate(&base_ui_ctx(
            Some("h1"),
            &specs,
            &base_ledger,
            &builders,
            &tickets,
            Some(&w),
        ));
        assert!(
            !still_blocked.passed,
            "empty/whitespace waiver {bad_waiver:?} must NOT satisfy visual gate"
        );
        assert!(
            still_blocked
                .blockers
                .iter()
                .any(|b| b.code == "visual_qa_required")
        );
    }
    let unanchored = VisualWaiver {
        reason: "type/prop rename only, no visual/layout change".to_owned(),
        commit_sha: None,
    };
    let unanchored_blocked = evaluate_completion_gate(&base_ui_ctx(
        Some("h1"),
        &specs,
        &base_ledger,
        &builders,
        &tickets,
        Some(&unanchored),
    ));
    assert!(
        !unanchored_blocked.passed
            && unanchored_blocked
                .blockers
                .iter()
                .any(|b| b.code == "visual_qa_required"),
        "waiver without commit_sha must NOT satisfy visual gate when HEAD is known"
    );

    // 3. Explicit non-empty coordinator waiver anchored to HEAD satisfies the visual gate cleanly.
    let waiver_reason = "type/prop rename only, no visual/layout change";
    let h1_waiver = VisualWaiver {
        reason: waiver_reason.to_owned(),
        commit_sha: Some("h1".to_owned()),
    };
    let waived = evaluate_completion_gate(&base_ui_ctx(
        Some("h1"),
        &specs,
        &base_ledger,
        &builders,
        &tickets,
        Some(&h1_waiver),
    ));
    assert!(
        waived.passed,
        "valid HEAD-anchored non-empty visual waiver must pass: {:?}",
        waived.blockers
    );
    assert!(
        !waived
            .blockers
            .iter()
            .any(|b| b.code == "visual_qa_required")
    );
    let vis_ob = waived
        .obligations
        .iter()
        .find(|o| o.kind == ProofKind::VisualQa)
        .expect("visual obligation present");
    assert!(
        matches!(
            vis_ob.status,
            ObligationStatus::Pass | ObligationStatus::NotRequired
        ),
        "waived visual obligation must be Pass or NotRequired, got {:?}",
        vis_ob.status
    );
    assert!(
        vis_ob.detail.contains(waiver_reason),
        "waived visual obligation detail must record waiver reason: {}",
        vis_ob.detail
    );

    // 3b. Waiver bound to `h1` MUST go Stale and block when HEAD advances to `h2`.
    let mut h2_ledger = base_ledger.clone();
    h2_ledger.record(full_check_rec("h2", true));
    h2_ledger.record(spec_test_rec("s1", "h2", true));
    h2_ledger.record(blast_rec("h2"));
    h2_ledger.record(signoff_rec(
        "reviewer-1",
        RoleId::Reviewer,
        None,
        "h2",
        true,
    ));
    let h2_builders = [BuilderTip {
        name: member("builder-1"),
        live: true,
        tip: Some("h2".to_owned()),
        merged: true,
    }];
    let stale_waiver = evaluate_completion_gate(&base_ui_ctx(
        Some("h2"),
        &specs,
        &h2_ledger,
        &h2_builders,
        &tickets,
        Some(&h1_waiver),
    ));
    assert!(
        !stale_waiver.passed
            && stale_waiver
                .blockers
                .iter()
                .any(|b| b.code == "visual_qa_required"),
        "waiver bound to h1 must NOT cover later commit h2: {:?}",
        stale_waiver.blockers
    );
    assert!(
        stale_waiver
            .obligations
            .iter()
            .any(|o| o.kind == ProofKind::VisualQa && o.status == ObligationStatus::Stale),
        "expected Stale visual obligation when waiver commit_sha != HEAD: {:?}",
        stale_waiver.obligations
    );

    // 4. Independent `@visual-critic` sign-off on HEAD satisfies the visual gate.
    let mut critic_ledger = base_ledger.clone();
    critic_ledger.record(signoff_rec(
        "visual-critic-1",
        RoleId::VisualCritic,
        None,
        "h1",
        true,
    ));
    let approved = evaluate_completion_gate(&base_ui_ctx(
        Some("h1"),
        &specs,
        &critic_ledger,
        &builders,
        &tickets,
        None,
    ));
    assert!(
        approved.passed,
        "@visual-critic sign-off on HEAD must satisfy visual gate: {:?}",
        approved.blockers
    );

    // 5. Advancing HEAD after `@visual-critic` sign-off marks visual gate Stale and blocks.
    let mut stale_ledger = critic_ledger.clone();
    stale_ledger.record(full_check_rec("h2", true));
    stale_ledger.record(spec_test_rec("s1", "h2", true));
    stale_ledger.record(blast_rec("h2"));
    stale_ledger.record(signoff_rec(
        "reviewer-1",
        RoleId::Reviewer,
        None,
        "h2",
        true,
    ));
    let stale_builders = [BuilderTip {
        name: member("builder-1"),
        live: true,
        tip: Some("h2".to_owned()),
        merged: true,
    }];
    let stale = evaluate_completion_gate(&base_ui_ctx(
        Some("h2"),
        &specs,
        &stale_ledger,
        &stale_builders,
        &tickets,
        None,
    ));
    assert!(!stale.passed);
    assert!(
        stale
            .obligations
            .iter()
            .any(|o| o.kind == ProofKind::VisualQa && o.status == ObligationStatus::Stale),
        "expected Stale visual obligation on HEAD advance: {:?}",
        stale.obligations
    );

    // 6. Subsequent `@visual-critic` rejection on same HEAD invalidates prior approval (`Failed`).
    critic_ledger.record(signoff_rec(
        "visual-critic-1",
        RoleId::VisualCritic,
        None,
        "h1",
        false,
    ));
    let rejected = evaluate_completion_gate(&base_ui_ctx(
        Some("h1"),
        &specs,
        &critic_ledger,
        &builders,
        &tickets,
        None,
    ));
    assert!(!rejected.passed);
    assert!(
        rejected
            .obligations
            .iter()
            .any(|o| o.kind == ProofKind::VisualQa && o.status == ObligationStatus::Failed),
        "visual-critic rejection on HEAD must fail visual gate: {:?}",
        rejected.obligations
    );

    // 7. Builder impersonating visual critic never satisfies the visual gate.
    let mut self_sign_ledger = base_ledger.clone();
    self_sign_ledger.record(signoff_rec(
        "builder-1",
        RoleId::VisualCritic,
        None,
        "h1",
        true,
    ));
    let self_blocked = evaluate_completion_gate(&base_ui_ctx(
        Some("h1"),
        &specs,
        &self_sign_ledger,
        &builders,
        &tickets,
        None,
    ));
    assert!(
        !self_blocked.passed
            && self_blocked
                .blockers
                .iter()
                .any(|b| b.code == "visual_qa_required"),
        "builder self-signoff must never satisfy visual gate"
    );

    // 8. Passing `ProofKind::VisualQa` with screenshots continues to pass cleanly.
    let mut vqa_ledger = base_ledger.clone();
    vqa_ledger.record(visual_qa_rec(
        "visual-critic-1",
        RoleId::VisualCritic,
        "h1",
        true,
    ));
    assert!(
        evaluate_completion_gate(&base_ui_ctx(
            Some("h1"),
            &specs,
            &vqa_ledger,
            &builders,
            &tickets,
            None,
        ))
        .passed
    );

    // 9. UI-active with `ui_files_changed == false` does NOT require `@visual-critic`.
    let mut non_ui_ctx = base_ui_ctx(Some("h1"), &specs, &base_ledger, &builders, &tickets, None);
    non_ui_ctx.ui_files_changed = false;
    assert!(evaluate_completion_gate(&non_ui_ctx).passed);

    // 10. `WorkflowMode::DesignIteration` still requires `ProofKind::VisualQa` with screenshots;
    //     a `@visual-critic` `ReviewSignOff` without screenshots must NOT weaken it.
    let mut di_ledger = base_ledger.clone();
    di_ledger.record(signoff_rec(
        "visual-critic-1",
        RoleId::VisualCritic,
        None,
        "h1",
        true,
    ));
    let mut di_ctx = base_ui_ctx(Some("h1"), &[], &di_ledger, &builders, &tickets, None);
    di_ctx.frontend_ui_active = false;
    di_ctx.ui_files_changed = false;
    di_ctx.workflow_mode = WorkflowMode::DesignIteration;
    let di_blocked = evaluate_completion_gate(&di_ctx);
    assert!(
        !di_blocked.passed
            && di_blocked
                .blockers
                .iter()
                .any(|b| b.code == "visual_qa_required"),
        "design_iteration must still require ProofKind::VisualQa screenshots even with @visual-critic signoff"
    );
}

fn setup_ui_repo_broker(
    tmp: &TempDir,
    name: &str,
    domains: &[&str],
    changed_file: &str,
    content: &str,
) -> (PathBuf, PathBuf, SwarmBroker) {
    let repo = tmp.path().join(format!("repo-{name}"));
    let run_dir = tmp.path().join(format!("run-{name}"));
    init_repo_with_domains(&repo, domains);

    let (broker, _) = SwarmBroker::open_with_models_config(
        repo.clone(),
        run_dir.clone(),
        ModelsConfig::default(),
    )
    .expect("open broker");
    broker
        .set_proof_tier(ProofTier::Fast)
        .expect("set fast proof tier");

    add_worker_with_model(
        &broker,
        "builder-1",
        RoleId::Builder,
        WorkspaceMode::Share,
        None,
        None,
    );
    add_worker_with_model(
        &broker,
        "rev-1",
        RoleId::Reviewer,
        WorkspaceMode::Inherit,
        None,
        None,
    );
    add_worker_with_model(
        &broker,
        "critic-1",
        RoleId::VisualCritic,
        WorkspaceMode::Inherit,
        None,
        None,
    );

    let bld = member("builder-1");
    let rev = member("rev-1");
    let wt = broker.member_workspace_path(&bld).expect("builder wt");
    write_f(&wt.join(changed_file), content);
    git(&wt, &["add", "."]);
    git(
        &wt,
        &["commit", "-q", "-m", &format!("edit {changed_file}")],
    );

    broker
        .record_qa_signoff(
            &rev,
            Some(&bld),
            true,
            "diff looks good",
            "reviewed",
            vec![],
        )
        .expect("reviewer signoff + merge");
    broker
        .run_checks(&rev, None, true, None)
        .expect("full check pass");

    (repo, run_dir, broker)
}

#[test]
fn inv_t2_broker_completion_gate_ui_profiles_visual_critic_and_waiver() {
    let tmp = TempDir::new().expect("tempdir");
    let coord = MemberName::coordinator();
    let bld = member("builder-1");
    let rev = member("rev-1");
    let critic = member("critic-1");

    // Case A: `frontend-ui` touching `src/components/Header.tsx`:
    //   blocks without `@visual-critic`, rejects empty & non-coordinator waivers, passes on `@visual-critic` sign-off.
    let (_repo_fe, _run_fe, broker_fe) = setup_ui_repo_broker(
        &tmp,
        "frontend",
        &["frontend-ui"],
        "src/components/Header.tsx",
        "export const Header = () => <header>Hi</header>;\n",
    );
    let err_fe = broker_fe
        .post_message_with_gate(&coord, Some("main"), "[done] frontend without critic", None)
        .expect_err("frontend-ui UI edit must block without @visual-critic");
    assert!(
        err_fe.to_string().contains("visual_qa_required"),
        "expected visual_qa_required, got: {err_fe}"
    );
    assert!(
        broker_fe.record_visual_waiver(&coord, "").is_err(),
        "empty waiver must be rejected"
    );
    assert!(
        broker_fe.record_visual_waiver(&coord, "   \t\n").is_err(),
        "whitespace-only waiver must be rejected"
    );
    let deny_bld = broker_fe
        .record_visual_waiver(&bld, "builder trying to waive")
        .expect_err("builder must not record visual waiver");
    assert!(
        matches!(
            deny_bld,
            swarm_runner::adapters::broker::BrokerError::Core(CoreError::PermissionDenied { .. })
        ),
        "expected PermissionDenied for builder waiver, got: {deny_bld:?}"
    );
    let deny_rev = broker_fe
        .record_visual_waiver(&rev, "reviewer trying to waive")
        .expect_err("reviewer must not record visual waiver");
    assert!(
        matches!(
            deny_rev,
            swarm_runner::adapters::broker::BrokerError::Core(CoreError::PermissionDenied { .. })
        ),
        "expected PermissionDenied for reviewer waiver, got: {deny_rev:?}"
    );
    broker_fe
        .record_signoff_and_merge(
            &critic,
            None,
            true,
            true,
            "visual audit passed",
            "header layout verified",
            vec![],
        )
        .expect("visual critic signoff");
    let done_fe = broker_fe
        .post_message_with_gate(&coord, Some("main"), "[done] frontend verified", None)
        .expect("frontend-ui must pass once @visual-critic signs off");
    assert!(done_fe.signals.is_done());

    // Case B: `ios` touching `Sources/Views/HomeView.swift`:
    //   blocks without `@visual-critic`, passes cleanly via HEAD-anchored persisted coordinator
    //   waiver across broker reopen, then RE-BLOCKS as stale when a later UI commit moves HEAD.
    let (repo_ios, run_ios, broker_ios) = setup_ui_repo_broker(
        &tmp,
        "ios",
        &["ios"],
        "Sources/Views/HomeView.swift",
        "import SwiftUI\nstruct HomeView: View { var body: some View { Text(\"Hi\") } }\n",
    );
    let h1_ios = broker_ios.current_head_sha().expect("ios h1 head sha");
    let err_ios = broker_ios
        .post_message_with_gate(&coord, Some("main"), "[done] ios without critic", None)
        .expect_err("ios UI edit must block without @visual-critic");
    assert!(
        err_ios.to_string().contains("visual_qa_required"),
        "expected visual_qa_required on ios profile, got: {err_ios}"
    );

    let waiver = "type/prop rename only, no visual/layout change";
    let recorded = broker_ios
        .record_visual_waiver(&coord, waiver)
        .expect("coordinator waiver must succeed");
    assert_eq!(recorded.reason, waiver);
    assert_eq!(
        recorded.commit_sha.as_deref(),
        Some(h1_ios.as_str()),
        "waiver must be bound to current HEAD"
    );
    drop(broker_ios);

    // Cold reopen from disk: HEAD-anchored waiver MUST persist in run.db and allow `[done]` at h1.
    let (reopened_ios, _) =
        SwarmBroker::open_with_models_config(repo_ios, run_ios, ModelsConfig::default())
            .expect("reopen ios broker");
    assert_eq!(
        reopened_ios
            .get_visual_waiver()
            .expect("get persisted waiver"),
        Some(VisualWaiver {
            reason: waiver.to_owned(),
            commit_sha: Some(h1_ios.clone()),
        })
    );
    let done_ios = reopened_ios
        .post_message_with_gate(&coord, Some("main"), "[done] ios waived cleanly", None)
        .expect("ios UI edit must pass after persisted coordinator waiver on h1");
    assert!(done_ios.signals.is_done());

    // Merge a second UI commit moving HEAD h1 -> h2: old waiver MUST become stale and block!
    let wt_ios = reopened_ios
        .member_workspace_path(&bld)
        .expect("ios builder wt");
    write_f(
        &wt_ios.join("Sources/Views/HomeView.swift"),
        "import SwiftUI\nstruct HomeView: View { var body: some View { VStack { Text(\"Layout change\") } } }\n",
    );
    git(&wt_ios, &["add", "."]);
    git(&wt_ios, &["commit", "-q", "-m", "real layout change on h2"]);
    reopened_ios
        .record_qa_signoff(
            &rev,
            Some(&bld),
            true,
            "h2 diff reviewed",
            "reviewed",
            vec![],
        )
        .expect("reviewer signoff + merge h2");
    reopened_ios
        .run_checks(&rev, None, true, None)
        .expect("full check pass on h2");
    let h2_ios = reopened_ios.current_head_sha().expect("ios h2 head sha");
    assert_ne!(h1_ios, h2_ios, "second builder commit must advance HEAD");

    let stale_err = reopened_ios
        .post_message_with_gate(
            &coord,
            Some("main"),
            "[done] ios after h2 layout change",
            None,
        )
        .expect_err("waiver recorded at h1 must NOT cover later UI commit h2");
    assert!(
        stale_err.to_string().contains("visual_qa_required"),
        "expected visual_qa_required after HEAD moved past waived commit, got: {stale_err}"
    );

    // Fresh `@visual-critic` sign-off on h2 satisfies the visual gate again.
    reopened_ios
        .record_signoff_and_merge(
            &critic,
            None,
            true,
            true,
            "h2 simulator layout verified",
            "screenshots checked",
            vec![],
        )
        .expect("visual critic signoff on h2");
    let done_ios_h2 = reopened_ios
        .post_message_with_gate(&coord, Some("main"), "[done] ios h2 verified", None)
        .expect("ios h2 must pass after fresh @visual-critic signoff");
    assert!(done_ios_h2.signals.is_done());

    // Case C: `swiftui` touching `App/Screens/ProfileScreen.swift`:
    //   blocks without `@visual-critic`, passes once `@visual-critic` signs off.
    let (_repo_sui, _run_sui, broker_sui) = setup_ui_repo_broker(
        &tmp,
        "swiftui",
        &["swiftui"],
        "App/Screens/ProfileScreen.swift",
        "import SwiftUI\nstruct ProfileScreen: View { var body: some View { Text(\"P\") } }\n",
    );
    let err_sui = broker_sui
        .post_message_with_gate(&coord, Some("main"), "[done] swiftui without critic", None)
        .expect_err("swiftui UI edit must block without @visual-critic");
    assert!(
        err_sui.to_string().contains("visual_qa_required"),
        "expected visual_qa_required on swiftui profile, got: {err_sui}"
    );
    broker_sui
        .record_signoff_and_merge(
            &critic,
            None,
            true,
            true,
            "swiftui visual audit passed",
            "simulator screenshots verified",
            vec![],
        )
        .expect("visual critic signoff on swiftui");
    let done_sui = broker_sui
        .post_message_with_gate(&coord, Some("main"), "[done] swiftui verified", None)
        .expect("swiftui must pass once @visual-critic signs off");
    assert!(done_sui.signals.is_done());

    // Case D: `ios` touching ONLY non-UI Swift networking file `Sources/Networking/APIClient.swift`:
    //   must NOT require `@visual-critic` or waiver.
    let (_repo_non_ui, _run_non_ui, broker_non_ui) = setup_ui_repo_broker(
        &tmp,
        "ios-non-ui",
        &["ios"],
        "Sources/Networking/APIClient.swift",
        "struct APIClient {}\n",
    );
    let done_non_ui = broker_non_ui
        .post_message_with_gate(&coord, Some("main"), "[done] non-ui swift networking", None)
        .expect("non-UI Swift file edit in ios profile must not require @visual-critic");
    assert!(done_non_ui.signals.is_done());
}
