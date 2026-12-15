//! PDD Specification for `fix/council-spec-authority` (`council-spec-authority`):
//! Authoritative-Spec Authority, Dedicated Blind Council-Judge Prompt & Diff Artifact,
//! `[spec-dispute]` Anti-Hack Protocol, Dual-Assertion Fault Specs, and Strict Rule 5.
//!
//! Invariants:
//! - INV-CSA-1: Dedicated `packs/roles/council-judge.md` embedded/on-disk parity, 3-tier
//!   precedence via `PacksLoader::load_council_judge_persona`, 5 binding blind-audit mandates
//!   (authoritative specs first, `.council-diff/` inspection, implementation + tests treated as
//!   untrusted claims, spec-contradicting tests flagged as P1, read-only static inspection via
//!   `council_submit`), and live `build_member_system_prompt` routing (`council-judge-*` gets
//!   `council-judge.md` without `reviewer.md`, playbooks, jig hints, or checker `run_check` rules;
//!   normal `@reviewer` / `@whole-run-reviewer` keep `reviewer.md`).
//! - INV-CSA-2: `materialize_blind_snapshot_with_base` and
//!   `refresh_blind_snapshot_with_base_in_place` generate `.council-diff/CHANGED_FILES.txt` and
//!   `.council-diff/DIFF.patch` (bounded cleanly with a truncation footer when huge) for
//!   `base..HEAD` while strictly excluding `.swarm/**` from both the snapshot tree and diff
//!   artifacts, keeping legacy `materialize_blind_snapshot` / `None` base backward-compatible,
//!   and wired end-to-end into `SwarmBroker::launch_blind_council` (judge briefs + snapshot) and
//!   `SwarmBroker::start_council_fix_round` (in-place refresh).
//! - INV-CSA-3: Strict Rule 5 (`RULE_5_BASELINE_DELTA_TEXT`, `default_council_rubric_markdown`,
//!   `ensure_rule_5_enforced`, `resolve_council_rubric`) restricts `Spec Conflict` (`0 pt`) ONLY
//!   to visual design board / UI mockup vs authoritative written backend/product spec
//!   contradictions, and explicitly declares brief/plan/implementation/test vs authoritative-spec
//!   contradictions to be real `P0`/`P1` violations deducted normally (with seeded `proptest`
//!   idempotence).
//! - INV-CSA-4: Embedded vs on-disk parity, project-agnostic hygiene, and binding mandates across
//!   `spec-author.md`, `reviewer.md`, `builder.md`, `coordinator.md`, and live Advisor boot
//!   context (`compose_advisor_boot_context`): authoritative-spec precedence, hard anti-hack rule,
//!   `[spec-dispute]` -> `<spec_id>-v2` descendant re-pin fast-path, and dual-assertion ("no
//!   silent success" / `Unsynced`) fault mandates.
//! - INV-CSA-5: Cross-platform Windows + macOS CI hygiene (every test `git init` persists
//!   `core.autocrlf false` and `core.eol lf`, zero multi-line `sh -c`, zero temp snapshot leaks).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "PDD acceptance specification asserts exact pass and fail paths explicitly"
)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use proptest::prelude::*;
use proptest::test_runner::{Config as ProptestConfig, RngSeed};
use tempfile::TempDir;

use swarm_runner::adapters::broker::{AddWorkerParams, SwarmBroker};
use swarm_runner::adapters::council::{
    materialize_blind_snapshot, materialize_blind_snapshot_with_base,
    refresh_blind_snapshot_with_base_in_place,
};
use swarm_runner::adapters::packs_loader::{PacksLoader, resolve_council_rubric};
use swarm_runner::adapters::supervisor::build_member_system_prompt;
use swarm_runner::core::advisor::compose_advisor_boot_context;
use swarm_runner::core::council::{
    CouncilFinding, CouncilSubmitPayload, CouncilVerdict, DEFAULT_COUNCIL_RUBRIC_CATEGORIES,
    FindingSeverity, JudgeSubmission, RULE_5_BASELINE_DELTA_TEXT, Rule5Tag, TraceAuditSubmission,
    TriageDisposition, TriageEntry, default_council_rubric_markdown, ensure_rule_5_enforced,
};
use swarm_runner::core::providers::{
    CouncilConfig, FailoverConfig, ModelFamily, ModelsConfig, ProviderId, RoleModelTarget,
};
use swarm_runner::core::types::{MemberName, RoleId, Seq, WorkflowMode, WorkspaceMode};

const FORBIDDEN_PROJECT_TOKENS: [&str; 2] = ["vortadesign", "vorta"];

fn fixed_proptest_config() -> ProptestConfig {
    ProptestConfig {
        cases: 256,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_C5A0_0005_0001),
        ..ProptestConfig::default()
    }
}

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

fn load_tier3_council_judge_persona() -> String {
    let tmp = TempDir::new().expect("tempdir for tier-3 council judge fallback");
    let empty_target = tmp.path().join("empty-target");
    fs::create_dir_all(&empty_target).expect("mkdir empty target");
    let loader = PacksLoader::new(tmp.path().join("nonexistent-packs"));
    loader.load_council_judge_persona(&empty_target)
}

fn contains_any_ci(haystack_lower: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| haystack_lower.contains(n))
}

fn has_name_status_line(changed_files: &str, status_prefix: &str, rel_path: &str) -> bool {
    changed_files.lines().any(|line| {
        let mut parts = line.split_whitespace();
        let Some(status) = parts.next() else {
            return false;
        };
        status.starts_with(status_prefix) && parts.any(|p| p == rel_path)
    })
}

fn write_f(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("mkdir parent");
    }
    fs::write(path, body).expect("write file");
}

fn member(name: &str) -> MemberName {
    MemberName::parse_any(name).expect("valid member name")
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
    run_git(&["config", "user.email", "council-spec-authority@local"]);
    run_git(&["config", "user.name", "Council Spec Authority"]);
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

fn two_family_models_config() -> ModelsConfig {
    let mut roles = BTreeMap::new();
    roles.insert(
        "reviewer".to_owned(),
        target("claude", "claude", "claude-opus-4-6"),
    );
    roles.insert(
        "builder".to_owned(),
        target("codex", "codex", "gpt-5.3-codex"),
    );
    ModelsConfig {
        defaults: target("claude", "claude", "claude-opus-4-6"),
        roles,
        failover: FailoverConfig::default(),
        council: CouncilConfig::default(),
        ..ModelsConfig::default()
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

struct SnapshotCleanupGuard<'a>(&'a SwarmBroker);

impl Drop for SnapshotCleanupGuard<'_> {
    fn drop(&mut self) {
        self.0.cleanup_blind_council_snapshot();
    }
}

fn assert_strict_rule_5(label: &str, text: &str) {
    let low = text.to_ascii_lowercase();
    assert!(
        text.contains("Inherited / Baseline Gap"),
        "{label}: Rule 5 must preserve `Inherited / Baseline Gap`:\n{text}"
    );
    assert!(
        text.contains("Spec Conflict"),
        "{label}: Rule 5 must reference `Spec Conflict`:\n{text}"
    );
    assert!(
        low.contains("0 pt"),
        "{label}: Rule 5 must specify `0 pt` deduction rules:\n{text}"
    );

    // 1. Spec Conflict (0 pt) applies ONLY to visual design board / UI mockup vs
    //    authoritative written backend/product spec contradictions.
    assert!(
        low.contains("only"),
        "{label}: Rule 5 must explicitly restrict `Spec Conflict` using `ONLY`:\n{text}"
    );
    assert!(
        contains_any_ci(&low, &["visual", "mockup", "design board"]),
        "{label}: Rule 5 must restrict `Spec Conflict` to visual design board / UI mockup contradictions:\n{text}"
    );
    assert!(
        low.contains("authoritative") && contains_any_ci(&low, &["written", "backend", "product"]),
        "{label}: Rule 5 must contrast visual boards/mockups against authoritative written backend/product specs:\n{text}"
    );

    // 2. Contradictions between a brief/plan/implementation/test and an authoritative
    //    repo spec are NEVER a `Spec Conflict` — they are real P0/P1 violations deducted normally.
    assert!(
        low.contains("never"),
        "{label}: Rule 5 must state that brief/impl/test contradictions are NEVER a `Spec Conflict`:\n{text}"
    );
    let subject_hits = ["brief", "plan", "implementation", "test"]
        .iter()
        .filter(|needle| low.contains(**needle))
        .count();
    assert!(
        subject_hits >= 3,
        "{label}: Rule 5 must explicitly cover ticket brief, plan, implementation, and unit tests (matched {subject_hits}/4):\n{text}"
    );
    assert!(
        low.contains("p0") && low.contains("p1"),
        "{label}: Rule 5 must classify brief/impl/test vs authoritative-spec contradictions as real P0/P1 violations:\n{text}"
    );
    assert!(
        contains_any_ci(&low, &["deduct", "violation"]),
        "{label}: Rule 5 must state that brief/impl/test spec contradictions are deducted normally as real violations:\n{text}"
    );
}

// =========================================================================
// INV-CSA-1: Dedicated Blind Council-Judge Persona & System Prompt Routing
// =========================================================================

#[test]
fn inv_csa_1_council_judge_role_pack_parity_precedence_and_mandates() {
    let disk_path = packs_roles_dir().join("council-judge.md");
    assert!(
        disk_path.is_file(),
        "dedicated role file `packs/roles/council-judge.md` must exist on disk"
    );
    let on_disk = fs::read_to_string(&disk_path).expect("read packs/roles/council-judge.md");
    assert!(
        !on_disk.trim().is_empty(),
        "packs/roles/council-judge.md must not be empty"
    );

    assert!(
        PacksLoader::verify_embedded_packs_available(),
        "PacksLoader::verify_embedded_packs_available() must remain true with embedded council-judge.md"
    );

    // Tier-3 embedded fallback must match on-disk byte-for-byte.
    let embedded = load_tier3_council_judge_persona();
    assert_eq!(
        embedded, on_disk,
        "Tier-3 embedded EMBEDDED_ROLE_COUNCIL_JUDGE must match packs/roles/council-judge.md byte-for-byte"
    );

    // Verify 3-tier precedence: .swarm/roles/council-judge.md > packs_root/roles/council-judge.md > embedded.
    let tmp = TempDir::new().expect("tempdir");
    let target_repo = tmp.path().join("target-repo");
    let packs_root = tmp.path().join("packs-root");
    fs::create_dir_all(&target_repo).expect("mkdir target");
    fs::create_dir_all(&packs_root).expect("mkdir packs_root");
    let loader = PacksLoader::new(packs_root.clone());

    assert_eq!(loader.load_council_judge_persona(&target_repo), on_disk);

    let disk_override = "# Disk Override Council Judge\nRead authoritative specs first.\n";
    write_f(&packs_root.join("roles/council-judge.md"), disk_override);
    assert_eq!(
        loader.load_council_judge_persona(&target_repo),
        disk_override
    );

    let repo_override = "# Repo Override Council Judge\nCheck .council-diff/DIFF.patch.\n";
    write_f(
        &target_repo.join(".swarm/roles/council-judge.md"),
        repo_override,
    );
    assert_eq!(
        loader.load_council_judge_persona(&target_repo),
        repo_override
    );

    // Project-agnostic hygiene.
    let low = on_disk.to_ascii_lowercase();
    for forbidden in FORBIDDEN_PROJECT_TOKENS {
        assert!(
            !low.contains(forbidden),
            "packs/roles/council-judge.md must stay project-agnostic (found '{forbidden}')"
        );
    }

    // 1. Read authoritative repo specs FIRST (not ticket plan or board chatter).
    assert!(
        low.contains("authoritative")
            && contains_any_ci(&low, &["spec", "contract"])
            && low.contains("first"),
        "council-judge.md must instruct reading authoritative repo specs FIRST:\n{on_disk}"
    );

    // 2. Inspect `.council-diff/CHANGED_FILES.txt` and `.council-diff/DIFF.patch`.
    assert!(
        on_disk.contains(".council-diff/CHANGED_FILES.txt")
            && on_disk.contains(".council-diff/DIFF.patch"),
        "council-judge.md must instruct inspecting `.council-diff/CHANGED_FILES.txt` and `.council-diff/DIFF.patch`:\n{on_disk}"
    );

    // 3. Treat BOTH implementation AND newly added tests as untrusted claims (never ground truth).
    assert!(
        low.contains("untrusted")
            && low.contains("implementation")
            && contains_any_ci(&low, &["test", "tests"])
            && contains_any_ci(&low, &["ground truth", "claim"]),
        "council-judge.md must instruct treating both implementation and newly added tests as untrusted claims, never ground truth:\n{on_disk}"
    );

    // 4. Flag any test asserting behavior contradicting an authoritative repo spec as a P1 finding.
    assert!(
        low.contains("p1")
            && contains_any_ci(&low, &["contradict", "violat"])
            && contains_any_ci(&low, &["test", "tests"]),
        "council-judge.md must instruct flagging any test contradicting an authoritative repo spec as a P1 finding:\n{on_disk}"
    );

    // 5. Read-only static inspection only (no heavy builds, no record_signoff, no run_check),
    //    submitting structured JSON exclusively via `council_submit`.
    assert!(
        contains_any_ci(&low, &["read-only", "static inspection"])
            && on_disk.contains("council_submit")
            && contains_any_ci(&low, &["judge"])
            && contains_any_ci(&low, &["appeal", "fix_verify"]),
        "council-judge.md must enforce read-only static inspection and submission via council_submit (judge/appeal/fix_verify):\n{on_disk}"
    );
    let prohibition_markers = [
        "never", "do not", "don't", "must not", "no ", "forbid", "prohibit",
    ];
    let has_prohibition_line = |needle: &str| {
        on_disk.lines().any(|line| {
            let line_low = line.to_ascii_lowercase();
            line_low.contains(needle) && contains_any_ci(&line_low, &prohibition_markers)
        })
    };
    assert!(
        has_prohibition_line("record_signoff")
            && has_prohibition_line("run_check")
            && has_prohibition_line("build"),
        "council-judge.md must explicitly prohibit `record_signoff`, `run_check`, and heavy builds on the line(s) referencing them:\n{on_disk}"
    );
}

#[test]
fn inv_csa_1_build_member_system_prompt_routes_council_judges_away_from_reviewer() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    init_temp_git_repo(&repo);
    write_f(
        &repo.join(".swarm.toml"),
        "[project]\nname = \"demo\"\nproof_tier = \"standard\"\ndomains = [\"cli-devtools\"]\narchitecture = \"cli-library\"\njigs = [\"rust\"]\n",
    );
    write_f(&repo.join("README.md"), "# demo\n");
    commit_all(&repo, "init");

    let run_dir = tmp.path().join("run-dir");
    fs::create_dir_all(&run_dir).expect("mkdir run_dir");
    let (broker, _tok) = SwarmBroker::open_in_memory_with_models_config(
        repo.clone(),
        run_dir,
        two_family_models_config(),
    )
    .expect("open broker");

    let expected_judge_persona = load_tier3_council_judge_persona();
    assert!(
        !expected_judge_persona.trim().is_empty(),
        "embedded council-judge persona must be non-empty"
    );
    let expected_reviewer_persona = load_tier3_role_persona(RoleId::Reviewer);

    for judge_name in ["council-judge-1", "council-judge-2", "council_judge_1"] {
        let prompt = build_member_system_prompt(&broker, &member(judge_name), RoleId::Reviewer);
        assert!(
            prompt.contains(expected_judge_persona.trim()),
            "judge `{judge_name}` system prompt must include council-judge.md persona:\n{prompt}"
        );

        // Must NEVER receive reviewer.md, reviewer playbooks, jig hints, or checker run_check rules.
        for forbidden in [
            "# Role: Reviewer",
            "Does the change do what was asked",
            "verify{action:\"record_signoff\"",
            "verify{action:\"record_blast_radius\"",
            "verify{action:\"run_spec_tests\"",
            "pdd{action:\"approve_invariants\"",
            "## Checks for this project",
            "## Craft playbooks",
            "Use `run_check{mode:\"fast\"}` while you edit",
        ] {
            assert!(
                !prompt.contains(forbidden),
                "judge `{judge_name}` system prompt must NEVER contain reviewer/checker boilerplate `{forbidden}`:\n{prompt}"
            );
        }

        // Outside the council-judge persona body itself, the system prompt wrapper must NOT
        // inject any mention of record_signoff, run_check, record_blast_radius, or approve_invariants.
        let wrapper_only = prompt.replace(expected_judge_persona.trim(), "");
        for leaked in [
            "record_signoff",
            "run_check",
            "record_blast_radius",
            "approve_invariants",
        ] {
            assert!(
                !wrapper_only.contains(leaked),
                "judge `{judge_name}` prompt wrapper leaked `{leaked}`:\n{wrapper_only}"
            );
        }
    }

    // Normal @reviewer and @whole-run-reviewer MUST continue receiving reviewer.md + playbooks + jigs.
    for reviewer_name in ["reviewer", "whole-run-reviewer"] {
        let prompt = build_member_system_prompt(&broker, &member(reviewer_name), RoleId::Reviewer);
        assert!(
            prompt.contains(expected_reviewer_persona.trim()),
            "`@{reviewer_name}` must still receive packs/roles/reviewer.md:\n{prompt}"
        );
        assert!(
            prompt.contains("Does the change do what was asked, and only that?"),
            "`@{reviewer_name}` must retain reviewer diff review prompt"
        );
        assert!(
            prompt.contains("record_signoff"),
            "`@{reviewer_name}` must retain record_signoff instructions"
        );
        assert!(
            prompt.contains("## Craft playbooks") && prompt.contains("## Checks for this project"),
            "`@{reviewer_name}` must still receive craft playbooks and project jig hints"
        );
    }

    // Repo-local `.swarm/roles/council-judge.md` override applies ONLY to council judges, not @reviewer.
    let custom_judge_persona = "# Custom Local Judge Persona\nAudit docs/SPEC.md strictly.\n";
    write_f(
        &repo.join(".swarm/roles/council-judge.md"),
        custom_judge_persona,
    );
    let overridden_judge =
        build_member_system_prompt(&broker, &member("council-judge-1"), RoleId::Reviewer);
    assert!(
        overridden_judge.contains("Custom Local Judge Persona"),
        "build_member_system_prompt must honor repo-local .swarm/roles/council-judge.md override"
    );
    let unaffected_reviewer =
        build_member_system_prompt(&broker, &member("reviewer"), RoleId::Reviewer);
    assert!(
        !unaffected_reviewer.contains("Custom Local Judge Persona")
            && unaffected_reviewer.contains("# Role: Reviewer"),
        "repo-local council-judge.md override must not affect normal @reviewer"
    );
}

// =========================================================================
// INV-CSA-2: Blind Snapshot `.council-diff/` Artifact & Live Broker Wiring
// =========================================================================

#[test]
fn inv_csa_2_materialize_and_refresh_blind_snapshot_with_base_emit_swarm_free_diff_artifact() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    init_temp_git_repo(&repo);

    write_f(
        &repo.join("src/auth.rs"),
        "pub fn login() -> &'static str { \"ok\" }\n",
    );
    write_f(&repo.join("src/legacy.rs"), "pub fn old_helper() {}\n");
    write_f(
        &repo.join("docs/SECURITY_SPEC.md"),
        "# Security Spec\nEmail login attempts MUST be logged, not blocked.\n",
    );
    write_f(
        &repo.join(".swarm/advisor.md"),
        "SWARM_SECRET_BASE_SENTINEL\n",
    );
    write_f(&repo.join(".swarm/plan.json"), "{\"goal\":\"secret\"}\n");
    write_f(
        &repo.join("nested/.swarm/inner.txt"),
        "SWARM_NESTED_SECRET_BASE\n",
    );
    let base_sha = commit_all(&repo, "base commit");

    // Head 1: modify auth.rs, add session_revoke.rs, delete legacy.rs, plus tracked + untracked .swarm files.
    write_f(
        &repo.join("src/auth.rs"),
        "pub fn login() -> &'static str { \"ok\" }\npub fn audit_email_login_event() -> &'static str { \"logged_not_blocked\" }\n",
    );
    write_f(
        &repo.join("src/session_revoke.rs"),
        "pub fn revoke_whole_account_sessions() -> bool { true }\n",
    );
    fs::remove_file(repo.join("src/legacy.rs")).expect("remove legacy.rs");
    write_f(
        &repo.join(".swarm/advisor.md"),
        "SWARM_SECRET_HEAD1_SENTINEL\n",
    );
    write_f(
        &repo.join(".swarm/runs/r1/notes.md"),
        "SWARM_RUN_NOTES_SENTINEL\n",
    );
    write_f(
        &repo.join("nested/.swarm/inner.txt"),
        "SWARM_NESTED_SECRET_HEAD1\n",
    );
    let head1 = commit_all(&repo, "head1 changes");
    // Also add an untracked `.swarm/` file in the working tree.
    write_f(
        &repo.join(".swarm/untracked.db"),
        "SWARM_UNTRACKED_DB_SENTINEL\n",
    );

    // 1. Legacy `materialize_blind_snapshot` stays backward-compatible (no `.council-diff/`).
    let compat_dest = tmp.path().join("snap-compat");
    let compat =
        materialize_blind_snapshot(&repo, &head1, &compat_dest).expect("legacy materialize");
    assert_eq!(compat.commit_sha, head1);
    assert!(!compat_dest.join(".swarm").exists());
    assert!(!compat_dest.join(".git").exists());
    assert!(!compat_dest.join("nested/.swarm").exists());
    assert!(!compat_dest.join(".council-diff").exists());

    // 2. `materialize_blind_snapshot_with_base` with `None` or empty base succeeds without `.council-diff/`.
    for empty_base in [None, Some(""), Some("   ")] {
        let dest = tmp.path().join(format!(
            "snap-no-base-{}",
            empty_base.map_or("none", |s| if s.is_empty() { "empty" } else { "ws" })
        ));
        let snap = materialize_blind_snapshot_with_base(&repo, empty_base, &head1, &dest)
            .expect("materialize with empty base");
        assert_eq!(snap.commit_sha, head1);
        assert!(!dest.join(".swarm").exists());
        assert!(!dest.join(".council-diff").exists());
    }

    // 3. `materialize_blind_snapshot_with_base` with real `base_sha` generates `.council-diff/`.
    let snap_dest = tmp.path().join("snap-with-base");
    let snap = materialize_blind_snapshot_with_base(&repo, Some(&base_sha), &head1, &snap_dest)
        .expect("materialize with base");
    assert_eq!(snap.commit_sha, head1);
    assert!(!snap_dest.join(".swarm").exists());
    assert!(!snap_dest.join(".git").exists());
    assert!(!snap_dest.join("nested/.swarm").exists());
    assert!(snap_dest.join("src/auth.rs").is_file());
    assert!(snap_dest.join("src/session_revoke.rs").is_file());
    assert!(!snap_dest.join("src/legacy.rs").exists());

    let changed_path = snap_dest.join(".council-diff/CHANGED_FILES.txt");
    let patch_path = snap_dest.join(".council-diff/DIFF.patch");
    assert!(
        changed_path.is_file(),
        "CHANGED_FILES.txt must exist in .council-diff/"
    );
    assert!(
        patch_path.is_file(),
        "DIFF.patch must exist in .council-diff/"
    );

    let changed_files = fs::read_to_string(&changed_path).expect("read CHANGED_FILES.txt");
    let diff_patch = fs::read_to_string(&patch_path).expect("read DIFF.patch");

    assert!(
        has_name_status_line(&changed_files, "M", "src/auth.rs")
            && has_name_status_line(&changed_files, "A", "src/session_revoke.rs")
            && has_name_status_line(&changed_files, "D", "src/legacy.rs"),
        "CHANGED_FILES.txt must use `git diff --name-status` listing M/A/D production files:\n{changed_files}"
    );
    assert!(
        diff_patch.contains("audit_email_login_event")
            && diff_patch.contains("revoke_whole_account_sessions"),
        "DIFF.patch must contain real production diff hunks:\n{diff_patch}"
    );

    for leaked in [
        ".swarm",
        "advisor.md",
        "plan.json",
        "notes.md",
        "untracked.db",
        "SWARM_SECRET_BASE_SENTINEL",
        "SWARM_SECRET_HEAD1_SENTINEL",
        "SWARM_RUN_NOTES_SENTINEL",
        "SWARM_UNTRACKED_DB_SENTINEL",
    ] {
        assert!(
            !changed_files.contains(leaked),
            "CHANGED_FILES.txt must NEVER leak `{leaked}`:\n{changed_files}"
        );
        assert!(
            !diff_patch.contains(leaked),
            "DIFF.patch must NEVER leak `{leaked}`:\n{diff_patch}"
        );
    }

    // 4. `refresh_blind_snapshot_with_base_in_place` updates both snapshot files and `.council-diff/`
    //    against `base_sha..head2` in the exact same directory while still excluding `.swarm/**`.
    write_f(
        &repo.join("src/auth.rs"),
        "pub fn login() -> &'static str { \"ok\" }\npub fn audit_email_login_event() -> &'static str { \"logged_not_blocked\" }\npub fn fix_round_guard() -> bool { true }\n",
    );
    write_f(
        &repo.join("src/fix_extra.rs"),
        "pub fn fix_extra_symbol() -> u8 { 42 }\n",
    );
    write_f(
        &repo.join(".swarm/runs/r1/notes.md"),
        "SWARM_FIX_ROUND_SECRET_SENTINEL\n",
    );
    let head2 = commit_all(&repo, "head2 fix round");

    let refreshed =
        refresh_blind_snapshot_with_base_in_place(&repo, Some(&base_sha), &head2, &snap_dest)
            .expect("refresh in place with base");
    assert_eq!(refreshed.root, snap_dest);
    assert_eq!(refreshed.commit_sha, head2);
    assert!(!snap_dest.join(".swarm").exists());
    assert!(!snap_dest.join("nested/.swarm").exists());
    assert!(
        fs::read_to_string(snap_dest.join("src/auth.rs"))
            .expect("read refreshed auth.rs")
            .contains("fix_round_guard")
    );

    let refreshed_changed = fs::read_to_string(snap_dest.join(".council-diff/CHANGED_FILES.txt"))
        .expect("read refreshed CHANGED_FILES.txt");
    let refreshed_patch = fs::read_to_string(snap_dest.join(".council-diff/DIFF.patch"))
        .expect("read refreshed DIFF.patch");

    assert!(
        has_name_status_line(&refreshed_changed, "M", "src/auth.rs")
            && has_name_status_line(&refreshed_changed, "A", "src/session_revoke.rs")
            && has_name_status_line(&refreshed_changed, "A", "src/fix_extra.rs")
            && has_name_status_line(&refreshed_changed, "D", "src/legacy.rs"),
        "refreshed CHANGED_FILES.txt must use `git diff --name-status` for full base..head2 delta:\n{refreshed_changed}"
    );
    assert!(
        refreshed_patch.contains("+pub fn audit_email_login_event()")
            && refreshed_patch.contains("+pub fn fix_round_guard()")
            && refreshed_patch.contains("fix_extra_symbol"),
        "refreshed DIFF.patch must cover full base..head2 delta (including head1 additions as `+` lines plus head2 fixes):\n{refreshed_patch}"
    );
    for leaked in [
        ".swarm",
        "advisor.md",
        "notes.md",
        "SWARM_FIX_ROUND_SECRET_SENTINEL",
    ] {
        assert!(
            !refreshed_changed.contains(leaked),
            "refreshed CHANGED_FILES.txt must NEVER leak `{leaked}`:\n{refreshed_changed}"
        );
        assert!(
            !refreshed_patch.contains(leaked),
            "refreshed DIFF.patch must NEVER leak `{leaked}`:\n{refreshed_patch}"
        );
    }
}

#[test]
fn inv_csa_2_huge_diff_patch_is_cleanly_bounded_with_truncation_footer() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    init_temp_git_repo(&repo);
    write_f(&repo.join("src/lib.rs"), "pub fn base() {}\n");
    let base_sha = commit_all(&repo, "base");

    // Generate a ~3 MiB diff file + a tracked `.swarm/` file.
    let line = "pub const FILLER_PAYLOAD_LINE: &str = \"0123456789abcdef0123456789abcdef0123456789abcdef\";\n";
    let huge_body = line.repeat(35_000);
    assert!(huge_body.len() > 3_000_000);
    write_f(&repo.join("src/huge_generated.rs"), &huge_body);
    write_f(
        &repo.join(".swarm/secret_huge.txt"),
        "SWARM_HUGE_SECRET_SENTINEL\n",
    );
    let head_sha = commit_all(&repo, "add huge generated file");

    let snap_dest = tmp.path().join("snap-huge");
    materialize_blind_snapshot_with_base(&repo, Some(&base_sha), &head_sha, &snap_dest)
        .expect("materialize huge diff snapshot");

    let changed = fs::read_to_string(snap_dest.join(".council-diff/CHANGED_FILES.txt"))
        .expect("read CHANGED_FILES.txt");
    let patch =
        fs::read_to_string(snap_dest.join(".council-diff/DIFF.patch")).expect("read DIFF.patch");

    assert!(
        changed.contains("src/huge_generated.rs"),
        "CHANGED_FILES.txt must still list huge file:\n{changed}"
    );
    assert!(
        !changed.contains(".swarm") && !changed.contains("secret_huge.txt"),
        "CHANGED_FILES.txt must exclude .swarm/:\n{changed}"
    );
    assert!(
        patch.len() < 2_000_000,
        "DIFF.patch must be cleanly bounded for huge diffs (got {} bytes)",
        patch.len()
    );
    assert!(
        patch.to_ascii_lowercase().contains("truncat"),
        "bounded DIFF.patch must end with a clear truncation footer"
    );
    assert!(
        !patch.contains("SWARM_HUGE_SECRET_SENTINEL") && !patch.contains(".swarm/"),
        "bounded DIFF.patch must never leak .swarm/ content"
    );
}

#[test]
fn inv_csa_2_broker_launch_and_fix_round_populate_council_diff_and_judge_briefs() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    init_temp_git_repo(&repo);

    write_f(&repo.join("src/auth.rs"), "pub fn login() -> u32 { 0 }\n");
    write_f(
        &repo.join("docs/SECURITY_SPEC.md"),
        "# Authoritative Security Spec\nRevoke all account sessions on refresh token reuse.\n",
    );
    write_f(
        &repo.join(".swarm/advisor.md"),
        "SWARM_BROKER_SECRET_BASE\n",
    );
    let base_sha = commit_all(&repo, "base");

    let run_dir = tmp.path().join("run-dir");
    fs::create_dir_all(&run_dir).expect("mkdir run_dir");
    let (broker, _tok) = SwarmBroker::open_in_memory_with_models_config(
        repo.clone(),
        run_dir,
        two_family_models_config(),
    )
    .expect("open broker at base_sha");
    let _cleanup = SnapshotCleanupGuard(&broker);

    assert_eq!(
        broker.base_sha().expect("read base_sha").as_deref(),
        Some(base_sha.as_str()),
        "broker must record base_sha at run start"
    );

    // Land production commit + `.swarm/` commit after run start.
    write_f(
        &repo.join("src/auth.rs"),
        "pub fn login() -> u32 { 1 }\npub fn live_broker_change() -> u32 { 1 }\n",
    );
    write_f(
        &repo.join(".swarm/advisor.md"),
        "SWARM_BROKER_SECRET_HEAD1\n",
    );
    let head1 = commit_all(&repo, "head1");

    let coord = MemberName::coordinator();
    let auditor = broker
        .add_worker(
            &coord,
            AddWorkerParams {
                name: "trace-auditor".to_owned(),
                role: RoleId::Reviewer,
                brief: "audit".to_owned(),
                model: None,
                workspace: WorkspaceMode::Inherit,
                channels: vec!["main".to_owned()],
                fork: None,
                owned_paths: Vec::new(),
            },
        )
        .expect("add trace-auditor");

    let launched = broker
        .launch_blind_council(
            &coord,
            Some(&[ProviderId::Claude, ProviderId::Codex]),
            Some(true),
        )
        .expect("launch blind council");
    assert_eq!(launched["status"], "started");

    let snap_root = PathBuf::from(
        launched["snapshot_path"]
            .as_str()
            .expect("snapshot_path string"),
    );
    assert!(snap_root.is_dir(), "blind snapshot dir must exist");
    assert!(!snap_root.join(".swarm").exists(), ".swarm must be absent");

    let changed1 = fs::read_to_string(snap_root.join(".council-diff/CHANGED_FILES.txt"))
        .expect("launch_blind_council must populate .council-diff/CHANGED_FILES.txt");
    let patch1 = fs::read_to_string(snap_root.join(".council-diff/DIFF.patch"))
        .expect("launch_blind_council must populate .council-diff/DIFF.patch");
    assert!(
        changed1.contains("src/auth.rs") && !changed1.contains(".swarm"),
        "launch CHANGED_FILES.txt must list src/auth.rs and exclude .swarm/:\n{changed1}"
    );
    assert!(
        patch1.contains("live_broker_change")
            && !patch1.contains(".swarm")
            && !patch1.contains("SWARM_BROKER_SECRET"),
        "launch DIFF.patch must include live_broker_change and exclude .swarm/:\n{patch1}"
    );

    // Check posted judge briefs on `#main`.
    let posts = broker
        .read_board(&coord, Seq::ZERO, Some("main"), 100)
        .expect("read board");
    let short_base = &base_sha[..base_sha.len().min(8)];
    let short_head1 = &head1[..head1.len().min(8)];
    for judge_id in ["council-judge-1", "council-judge-2"] {
        let brief_post_opt = posts
            .iter()
            .find(|p| p.text.contains(&format!("@{judge_id}")));
        assert!(
            brief_post_opt.is_some(),
            "missing board brief post for {judge_id}"
        );
        let brief_post = brief_post_opt.expect("checked above");
        let low = brief_post.text.to_ascii_lowercase();
        assert!(
            brief_post.text.contains(short_base) && brief_post.text.contains(short_head1),
            "{judge_id} brief must include base..head commit range ({short_base}..{short_head1}):\n{}",
            brief_post.text
        );
        assert!(
            brief_post.text.contains(".council-diff/CHANGED_FILES.txt")
                && brief_post.text.contains(".council-diff/DIFF.patch"),
            "{judge_id} brief must point at .council-diff/CHANGED_FILES.txt and .council-diff/DIFF.patch:\n{}",
            brief_post.text
        );
        assert!(
            low.contains("authoritative") && low.contains("spec"),
            "{judge_id} brief must direct auditing against authoritative repository specs:\n{}",
            brief_post.text
        );
    }

    // Drive Stage 1 (one P1 finding) -> Stage 2 (concede) -> Fix Round 1 and verify `.council-diff/`
    // refreshes in place with `base_sha..head2` while continuing to exclude `.swarm/**`.
    let j1 = member("council-judge-1");
    let j2 = member("council-judge-2");
    broker
        .submit_council(
            &j1,
            CouncilSubmitPayload::Judge(JudgeSubmission {
                judge_id: "council-judge-1".to_owned(),
                family: ModelFamily::Anthropic,
                verdict: CouncilVerdict::Rework,
                category_scores: valid_scores(15),
                findings: vec![CouncilFinding {
                    id: "f-spec-1".to_owned(),
                    severity: FindingSeverity::P1,
                    file: "src/auth.rs".to_owned(),
                    line: Some(2),
                    mechanism: "contradicts docs/SECURITY_SPEC.md".to_owned(),
                    trigger_scenario: Some(
                        "Call login() and compare with docs/SECURITY_SPEC.md".to_owned(),
                    ),
                    root_cause: Some("login() returns a value the spec forbids".to_owned()),
                    suggested_fix: None,
                    rule5_tag: Rule5Tag::None,
                }],
                strengths: vec![],
                weaknesses: vec!["spec mismatch".to_owned()],
            }),
        )
        .expect("submit judge 1");
    broker
        .submit_council(
            &j2,
            CouncilSubmitPayload::Judge(JudgeSubmission {
                judge_id: "council-judge-2".to_owned(),
                family: ModelFamily::OpenAi,
                verdict: CouncilVerdict::Ship,
                category_scores: valid_scores(2),
                findings: vec![],
                strengths: vec!["clean".to_owned()],
                weaknesses: vec![],
            }),
        )
        .expect("submit judge 2");
    broker
        .submit_council(
            &auditor.name,
            CouncilSubmitPayload::TraceAudit(TraceAuditSubmission {
                entries: vec![TriageEntry {
                    finding_id: "f-spec-1".to_owned(),
                    judge_id: "council-judge-1".to_owned(),
                    severity: FindingSeverity::P1,
                    disposition: TriageDisposition::Concede,
                    rationale: "confirmed against docs/SECURITY_SPEC.md".to_owned(),
                    appeal_bullets: vec![],
                }],
            }),
        )
        .expect("submit trace audit");

    write_f(
        &repo.join("src/auth.rs"),
        "pub fn login() -> u32 { 2 }\npub fn live_broker_change() -> u32 { 1 }\npub fn live_broker_fix() -> u32 { 2 }\n",
    );
    write_f(
        &repo.join(".swarm/advisor.md"),
        "SWARM_BROKER_SECRET_HEAD2\n",
    );
    // A fix round must carry a regression test.
    write_f(
        &repo.join("tests/auth_regression.rs"),
        "#[test]\nfn live_broker_fix_returns_two() {}\n",
    );
    let head2 = commit_all(&repo, "head2 fix");

    let dispatch = broker
        .start_council_fix_round(&coord, Some(head2.clone()))
        .expect("start_council_fix_round");
    assert_eq!(dispatch.fix_round, 1);
    assert_eq!(dispatch.head_sha, head2);

    let changed2 = fs::read_to_string(snap_root.join(".council-diff/CHANGED_FILES.txt"))
        .expect("fix round must refresh .council-diff/CHANGED_FILES.txt");
    let patch2 = fs::read_to_string(snap_root.join(".council-diff/DIFF.patch"))
        .expect("fix round must refresh .council-diff/DIFF.patch");
    assert!(
        changed2.contains("src/auth.rs") && !changed2.contains(".swarm"),
        "fix round CHANGED_FILES.txt must reflect base..head2 without .swarm/:\n{changed2}"
    );
    assert!(
        patch2.contains("-pub fn login() -> u32 { 0 }")
            && patch2.contains("+pub fn live_broker_change() -> u32 { 1 }")
            && patch2.contains("+pub fn live_broker_fix() -> u32 { 2 }")
            && !patch2.contains(".swarm")
            && !patch2.contains("SWARM_BROKER_SECRET"),
        "fix round DIFF.patch must diff from run base_sha..head2 (not head1..head2) and exclude .swarm/:\n{patch2}"
    );
}

// =========================================================================
// INV-CSA-3: Strict Rule 5 (`Spec Conflict`) in `src/core/council.rs`
// =========================================================================

#[test]
fn inv_csa_3_rule_5_strictly_scopes_spec_conflict_and_rejects_brief_or_test_excuses() {
    assert_strict_rule_5("RULE_5_BASELINE_DELTA_TEXT", RULE_5_BASELINE_DELTA_TEXT);

    let builtin = default_council_rubric_markdown();
    assert_strict_rule_5("default_council_rubric_markdown", &builtin);

    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");

    // Built-in default via resolve_council_rubric.
    let resolved_default = resolve_council_rubric(&repo, None).expect("resolve default rubric");
    assert_strict_rule_5("resolve_council_rubric(default)", &resolved_default.content);

    // Custom plain rubric via resolve_council_rubric gets strict Rule 5 appended.
    write_f(
        &repo.join("docs/BAKEOFF-RUBRIC.md"),
        "# Custom Rubric\n- Correctness: 50 pts\n",
    );
    let resolved_custom = resolve_council_rubric(&repo, None).expect("resolve custom rubric");
    assert_strict_rule_5("resolve_council_rubric(custom)", &resolved_custom.content);
}

proptest! {
    #![proptest_config(fixed_proptest_config())]

    #[test]
    fn inv_csa_3_proptest_ensure_rule_5_enforced_preserves_strict_wording_and_idempotence(
        heading in "[A-Za-z0-9 _-]{1,32}",
        body in "[A-Za-z0-9 ,.:;\\n-]{0,120}",
    ) {
        let raw = format!("# {heading}\n{body}\n");
        let once = ensure_rule_5_enforced(&raw);
        prop_assert!(once.starts_with(&raw));
        let low = once.to_ascii_lowercase();
        prop_assert!(once.contains("Inherited / Baseline Gap"));
        prop_assert!(once.contains("Spec Conflict"));
        prop_assert!(low.contains("only"));
        prop_assert!(low.contains("never"));
        prop_assert!(low.contains("p0") && low.contains("p1"));
        let twice = ensure_rule_5_enforced(&once);
        prop_assert_eq!(once, twice);
    }
}

// =========================================================================
// INV-CSA-4: Role Pack & Advisor Parity, Authoritative-Spec Precedence,
//            `[spec-dispute]` Anti-Hack Protocol, and Dual-Assertion Faults
// =========================================================================

#[test]
fn inv_csa_4_role_packs_embedded_parity_and_project_agnostic_hygiene() {
    let pairs = [
        (RoleId::SpecAuthor, "spec-author.md"),
        (RoleId::Reviewer, "reviewer.md"),
        (RoleId::Builder, "builder.md"),
        (RoleId::Coordinator, "coordinator.md"),
    ];
    for (role, filename) in pairs {
        let on_disk =
            fs::read_to_string(packs_roles_dir().join(filename)).expect("read on-disk role pack");
        let embedded = load_tier3_role_persona(role);
        assert_eq!(
            embedded, on_disk,
            "Tier-3 embedded persona for `{filename}` must match on-disk file byte-for-byte"
        );
        let low = on_disk.to_ascii_lowercase();
        for forbidden in FORBIDDEN_PROJECT_TOKENS {
            assert!(
                !low.contains(forbidden),
                "packs/roles/{filename} must stay project-agnostic (found '{forbidden}')"
            );
        }
    }
}

#[test]
fn inv_csa_4_advisor_boot_context_enforces_authoritative_spec_precedence() {
    let boot = compose_advisor_boot_context("demo-repo", "/tmp/demo-repo", "", "", &[], None);
    let low = boot.to_ascii_lowercase();

    assert!(
        low.contains("authoritative")
            && contains_any_ci(&low, &["spec", "contract"])
            && (boot.contains("propose_swarm_brief") || boot.contains("update_swarm_brief")),
        "Advisor boot rules must require checking governing authoritative specs/contracts before drafting briefs:\n{boot}"
    );
    assert!(
        contains_any_ci(&low, &["cite", "exact spec"]),
        "Advisor boot rules must require citing exact spec rules:\n{boot}"
    );
    assert!(
        low.contains("never")
            && contains_any_ci(&low, &["silently contradict", "contradict"])
            && contains_any_ci(&low, &["explicit spec change", "supersedes"]),
        "Advisor boot rules must forbid silently contradicting an authoritative spec without marking an explicit owner-approved override (`explicit spec change:` / `supersedes`):\n{boot}"
    );
}

#[test]
fn inv_csa_4_spec_author_and_reviewer_enforce_spec_precedence_dual_assertion_and_spec_dispute() {
    let spec_author = load_tier3_role_persona(RoleId::SpecAuthor);
    let sa_low = spec_author.to_ascii_lowercase();

    // 1. Spec-author: authoritative-spec precedence.
    assert!(
        sa_low.contains("authoritative")
            && contains_any_ci(&sa_low, &["contradict", "conflict"])
            && contains_any_ci(&sa_low, &["do not encode", "never encode", "not encode"])
            && spec_author.contains("@coordinator")
            && spec_author.contains("@reviewer"),
        "spec-author.md must require reading governing authoritative repo specs and reporting brief-vs-spec contradictions to @coordinator and @reviewer instead of encoding them into tests:\n{spec_author}"
    );

    // 2. Spec-author: dual-assertion ("no silent success") fault mandate.
    assert!(
        contains_any_ci(&sa_low, &["both", "dual-assertion", "dual assertion"])
            && contains_any_ci(&sa_low, &["negative", "crash", "block", "deadlock"])
            && contains_any_ci(&sa_low, &["positive", "user-visible", "persisted"])
            && sa_low.contains("unsynced")
            && contains_any_ci(&sa_low, &["failed", "error", "feedback"])
            && contains_any_ci(&sa_low, &["silently", "appearing saved", "appear saved"]),
        "spec-author.md must require dual-assertion fault tests asserting BOTH negative safety (no crash/block) AND positive user-visible/persisted state (Unsynced/Failed/error feedback, never silent success):\n{spec_author}"
    );

    // 3. Spec-author: `[spec-dispute]` -> `<spec_id>-v2` fast-path.
    assert!(
        spec_author.contains("[spec-dispute]")
            && spec_author.contains("-v2")
            && contains_any_ci(&sa_low, &["descendant", "re-pin", "repin", "lock"]),
        "spec-author.md must document the [spec-dispute] -> <spec_id>-v2 resolution fast-path:\n{spec_author}"
    );

    let reviewer = load_tier3_role_persona(RoleId::Reviewer);
    let rev_low = reviewer.to_ascii_lowercase();

    // 4. Reviewer: authoritative-spec precedence blocking approve_invariants.
    assert!(
        rev_low.contains("authoritative")
            && contains_any_ci(&rev_low, &["contradict", "conflict"])
            && reviewer.contains("approve_invariants")
            && contains_any_ci(&rev_low, &["block", "reject"]),
        "reviewer.md must cross-check brief & spec against authoritative repo specs and block approve_invariants on unapproved contradictions:\n{reviewer}"
    );

    // 5. Reviewer: dual-assertion fault gate blocking approve_invariants.
    assert!(
        contains_any_ci(&rev_low, &["fault", "offline", "corrupt", "rejected"])
            && contains_any_ci(
                &rev_low,
                &["does not crash", "does not block", "returns ok"]
            )
            && contains_any_ci(
                &rev_low,
                &["unsynced", "failed", "user-visible", "persisted"]
            )
            && reviewer.contains("approve_invariants"),
        "reviewer.md must block approve_invariants when a fault/offline/corrupt spec only asserts negative non-crash/non-block without positive user-visible or persisted error/unsynced state:\n{reviewer}"
    );

    // 6. Reviewer: `[spec-dispute]` -> `<spec_id>-v2` fast-path.
    assert!(
        reviewer.contains("[spec-dispute]")
            && reviewer.contains("-v2")
            && reviewer.contains("@spec-author")
            && reviewer.contains("@coordinator"),
        "reviewer.md must document the [spec-dispute] verification -> @spec-author <spec_id>-v2 -> @coordinator lock fast-path:\n{reviewer}"
    );
}

#[test]
fn inv_csa_4_builder_and_coordinator_enforce_anti_hack_and_spec_dispute_v2_repin() {
    let builder = load_tier3_role_persona(RoleId::Builder);
    let b_low = builder.to_ascii_lowercase();

    // 1. Builder: hard anti-hack rule forbidding production API/behavior distortion for wrong locked tests.
    assert!(
        contains_any_ci(&b_low, &["never", "forbid", "do not"])
            && contains_any_ci(
                &b_low,
                &[
                    "production api",
                    "undocumented",
                    "endpoint",
                    "parameter",
                    "fallback"
                ]
            )
            && contains_any_ci(
                &b_low,
                &[
                    "wrong locked test",
                    "buggy locked test",
                    "wrong test",
                    "locked test"
                ]
            ),
        "builder.md must explicitly forbid altering production APIs or adding undocumented endpoints/parameters/fallbacks just to satisfy a wrong locked test:\n{builder}"
    );

    // 2. Builder: `[spec-dispute]` fast-path with file:line evidence to @reviewer and @spec-author.
    assert!(
        builder.contains("[spec-dispute]")
            && builder.contains("file:line")
            && builder.contains("@reviewer")
            && builder.contains("@spec-author")
            && b_low.contains("authoritative"),
        "builder.md must instruct stopping and posting `[spec-dispute]` with exact `file:line` evidence to @reviewer and @spec-author when a locked test contradicts an authoritative spec/contract:\n{builder}"
    );

    let coordinator = load_tier3_role_persona(RoleId::Coordinator);
    let c_low = coordinator.to_ascii_lowercase();

    // 3. Coordinator: `[spec-dispute]` -> `<spec_id>-v2` descendant re-pin fast-path.
    assert!(
        coordinator.contains("[spec-dispute]")
            && coordinator.contains("-v2")
            && coordinator.contains("@spec-author")
            && coordinator.contains("@reviewer")
            && contains_any_ci(&c_low, &["descendant", "re-pin", "repin", "lock"]),
        "coordinator.md must document the `[spec-dispute]` -> `<spec_id>-v2` descendant lock re-pin fast-path:\n{coordinator}"
    );

    // 4. Preserve existing coordinator short-mode role list invariants.
    for mode in [WorkflowMode::QuickFix, WorkflowMode::DesignIteration] {
        let listed = format!(
            "`{}` (roles: {}; no spec)",
            mode.as_str(),
            mode.allowed_roles_list()
        );
        assert!(
            coordinator.contains(&listed),
            "coordinator.md must preserve short-mode role list `{listed}`"
        );
    }
}
