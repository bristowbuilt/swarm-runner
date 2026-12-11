//! PDD specification tests for T1 (`campaign-t1-harden-ownershipfence-locked`):
//!
//! 1. `OwnershipFence` untouched locked-spec ancestor exemption (`src/adapters/jigs.rs`):
//!    - INV-OF1: Linear rebase/fast-forward, diverged merge, and multi-spec sequential merge
//!      exempt untouched files introduced by ancestor locked-spec commits from `owned_paths`.
//!    - INV-OF2: Modifying an inherited unowned spec file (dirty or committed), adding/modifying
//!      an unowned file not in `spec_introduced`, or referencing a non-ancestor `locked_commit`
//!      still fails `ownership_violations` and `FindingKind::OwnershipViolation`.
//!    - INV-OF3: `blast_radius.files_changed` and `blast_radius.modules_touched` remain computed
//!      from unfiltered `owner_changed`, and `locked_spec_violations` checking stays untouched.
//! 2. Concurrency-barrier bounded timeout & no-`sleep` rules (`packs/roles/spec-author.md`,
//!    `packs/roles/reviewer.md`).
//! 3. Scoped `<=30`-line blocking floor (`packs/roles/reviewer.md`) + 100% project-agnostic hygiene.
//! 4. Repo-local `.swarm/jigs/<name>/prompt-hints.md` discovery in Advisor (`src/core/repo_levers.rs`,
//!    `src/core/advisor.rs`, `src/adapters/hub/advisor/levers.rs`).

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "PDD specification tests use expect/unwrap for direct failure diagnostics"
)]

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use tempfile::TempDir;
use tokio::sync::mpsc;

use swarm_runner::adapters::config::{ModelsConfig, ProjectConfig, save_global_models_config};
use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::hub::SwarmHub;
use swarm_runner::adapters::jigs::{CheckStatus, OwnershipFence, run_check_suite_with_fence};
use swarm_runner::adapters::packs_loader::PacksLoader;
use swarm_runner::core::advisor::{
    DiscoveredBenchLever, DiscoveredJigLever, MAX_JIG_HINTS_CHARS, RepoLeversSummary,
    compose_advisor_boot_context_with_levers, format_repo_levers_context,
    normalize_jig_prompt_hints,
};
use swarm_runner::core::checks::{FindingKind, compute_modules_touched};
use swarm_runner::core::pdd::PddSpec;
use swarm_runner::core::types::{MemberName, ProofTier, RoleId};

// ============================================================================
// Shared portable helpers (Windows + macOS)
// ============================================================================

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=pdd-spec",
            "-c",
            "user.email=pdd-spec@swarm-runner.local",
            "-c",
            "core.autocrlf=false",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(path, content).expect("write file");
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(path).expect("metadata").permissions();
    perms.set_mode(mode);
    fs::set_permissions(path, perms).expect("set_permissions");
}

#[cfg(unix)]
fn make_executable(path: &Path) {
    set_mode(path, 0o755);
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) {}

fn commit_files(dir: &Path, files: &[(&str, &str)], message: &str) -> String {
    for (rel, body) in files {
        write_file(&dir.join(rel), body);
    }
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", message]);
    git(dir, &["rev-parse", "HEAD"])
}

fn init_fence_repo() -> (TempDir, PathBuf, String) {
    let tmp = TempDir::new().expect("create temp repo dir");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    git(&repo, &["init", "-q"]);
    let c0 = commit_files(
        &repo,
        &[
            ("src/core/lib.rs", "pub fn core_val() -> u32 { 1 }\n"),
            (
                "src/adapters/shared.rs",
                "pub fn adapter_val() -> u32 { 1 }\n",
            ),
            ("src/cli/main_cmd.rs", "pub fn cli_val() -> u32 { 1 }\n"),
        ],
        "initial baseline",
    );
    (tmp, repo, c0)
}

fn locked_spec(id: &str, commit: Option<&str>, locked_paths: &[&str]) -> PddSpec {
    let mut spec = PddSpec::new(
        id.to_owned(),
        ProofTier::Standard,
        MemberName::parse_any("spec-author").expect("valid member name"),
        vec!["spec invariant".to_owned()],
        locked_paths.iter().map(|p| (*p).to_owned()).collect(),
    );
    spec.locked_commit = commit.map(ToOwned::to_owned);
    spec
}

fn run_fence_check(
    repo: &Path,
    base_sha: Option<&str>,
    owner_base_sha: &str,
    owned_paths: &[String],
    locked_specs: &[PddSpec],
) -> swarm_runner::adapters::jigs::CheckSuiteReport {
    let config = ProjectConfig::default();
    let packs = PacksLoader::new(repo.join("no-packs"));
    run_check_suite_with_fence(
        repo,
        &config,
        &packs,
        base_sha,
        locked_specs,
        false,
        OwnershipFence {
            owned_paths,
            base_sha: Some(owner_base_sha),
        },
    )
}

// ============================================================================
// Item 1: OwnershipFence untouched locked-spec ancestors (all 6 cases)
// ============================================================================

#[test]
fn inv_of1_case1_linear_rebase_onto_locked_spec_exempts_untouched_and_preserves_blast_radius() {
    let (_tmp, repo, c0) = init_fence_repo();

    // Locked spec introduces a new test file AND modifies a pre-existing unowned outline file.
    let s1 = commit_files(
        &repo,
        &[
            ("tests/pdd_spec.rs", "#[test] fn spec_case() {}\n"),
            (
                "src/adapters/shared.rs",
                "pub fn adapter_val() -> u32 { 2 }\n",
            ),
        ],
        "spec commit s1",
    );

    // Builder fast-forwards / rebases linearly onto s1 and edits only its owned path.
    let _b1 = commit_files(
        &repo,
        &[("src/core/lib.rs", "pub fn core_val() -> u32 { 42 }\n")],
        "builder work on core",
    );

    let owned = vec!["src/core/**".to_owned()];
    let specs = [locked_spec("s1", Some(&s1), &["tests/pdd_spec.rs"])];
    let expected_unfiltered_files = vec![
        "src/adapters/shared.rs".to_owned(),
        "src/core/lib.rs".to_owned(),
        "tests/pdd_spec.rs".to_owned(),
    ];
    let expected_modules = compute_modules_touched(
        &ProjectConfig::default().boundaries,
        &expected_unfiltered_files,
    );

    // Check both base_sha = None (exercises owner_changed -> blast_radius branch) and Some(&c0).
    for base_sha in [None, Some(c0.as_str())] {
        let report = run_fence_check(&repo, base_sha, &c0, &owned, &specs);
        assert!(
            report.blast_radius.ownership_violations.is_empty(),
            "base_sha={base_sha:?}: linear rebase onto locked spec must have zero ownership_violations, got {:?}",
            report.blast_radius.ownership_violations
        );
        assert!(
            !report
                .static_findings
                .iter()
                .any(|f| f.kind == FindingKind::OwnershipViolation),
            "base_sha={base_sha:?}: static_findings must have zero OwnershipViolation findings, got {:?}",
            report.static_findings
        );
        assert!(
            report.locked_spec_violations.is_empty(),
            "base_sha={base_sha:?}: locked_spec_violations must stay empty, got {:?}",
            report.locked_spec_violations
        );
        assert_eq!(
            report.status,
            CheckStatus::Pass,
            "base_sha={base_sha:?}: check status must pass, findings={:?}",
            report.static_findings
        );
        assert_eq!(
            report.blast_radius.files_changed,
            expected_unfiltered_files.len(),
            "base_sha={base_sha:?}: blast_radius.files_changed must stay unfiltered"
        );
        assert_eq!(
            report.blast_radius.modules_touched, expected_modules,
            "base_sha={base_sha:?}: blast_radius.modules_touched must stay unfiltered"
        );
    }
}

#[test]
fn inv_of1_case2_diverged_merge_of_locked_spec_passes_ownership_fence() {
    let (_tmp, repo, c0) = init_fence_repo();
    let default_branch = git(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]);

    // Spec branch diverges from c0 across TWO commits so `src/adapters/spec_stub.rs` is only
    // covered by `merge_base(owner_sha, s1)..s1` (catching lazy `s1^..s1` / `git show s1` diffs).
    git(&repo, &["checkout", "-qb", "spec-branch", &c0]);
    let _s1_commit_a = commit_files(
        &repo,
        &[("src/adapters/spec_stub.rs", "pub fn stub() -> u32 { 0 }\n")],
        "diverged spec commit A (outline stub)",
    );
    let s1 = commit_files(
        &repo,
        &[("tests/pdd_spec.rs", "#[test] fn diverged_spec() {}\n")],
        "diverged spec commit B (locked spec test)",
    );

    // Builder branch diverges from c0, edits owned core file, then merges spec-branch.
    git(&repo, &["checkout", "-q", &default_branch]);
    let _b1 = commit_files(
        &repo,
        &[("src/core/lib.rs", "pub fn core_val() -> u32 { 7 }\n")],
        "builder diverged edit",
    );
    git(&repo, &["merge", "-q", "--no-edit", "spec-branch"]);

    let owned = vec!["src/core/**".to_owned()];
    let specs = [locked_spec("s1", Some(&s1), &["tests/pdd_spec.rs"])];
    let report = run_fence_check(&repo, None, &c0, &owned, &specs);

    assert!(
        report.blast_radius.ownership_violations.is_empty(),
        "diverged merge of locked spec must pass ownership_violations, got {:?}",
        report.blast_radius.ownership_violations
    );
    assert!(
        report.locked_spec_violations.is_empty(),
        "diverged merge must have zero locked_spec_violations, got {:?}",
        report.locked_spec_violations
    );
    assert_eq!(report.status, CheckStatus::Pass);
    assert_eq!(
        report.blast_radius.files_changed, 3,
        "blast_radius.files_changed must remain unfiltered after diverged merge"
    );
}

#[test]
fn inv_of1_case3_multi_spec_sequential_merge_passes_ownership_fence() {
    let (_tmp, repo, c0) = init_fence_repo();
    let default_branch = git(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]);

    // First independent spec branch off c0.
    git(&repo, &["checkout", "-qb", "spec-1", &c0]);
    let s1 = commit_files(
        &repo,
        &[
            ("tests/pdd_spec_1.rs", "#[test] fn s1() {}\n"),
            ("src/adapters/outline_1.rs", "pub fn o1() -> u32 { 1 }\n"),
        ],
        "spec commit s1",
    );

    // Second independent spec branch off c0.
    git(&repo, &["checkout", "-qb", "spec-2", &c0]);
    let s2 = commit_files(
        &repo,
        &[
            ("tests/pdd_spec_2.rs", "#[test] fn s2() {}\n"),
            ("src/cli/outline_2.rs", "pub fn o2() -> u32 { 2 }\n"),
        ],
        "spec commit s2",
    );

    // Builder edits owned path, sequentially merges spec-1 then spec-2, and edits owned path again.
    git(&repo, &["checkout", "-q", &default_branch]);
    let _b1 = commit_files(
        &repo,
        &[("src/core/lib.rs", "pub fn core_val() -> u32 { 10 }\n")],
        "builder work before merges",
    );
    git(&repo, &["merge", "-q", "--no-edit", "spec-1"]);
    git(&repo, &["merge", "-q", "--no-edit", "spec-2"]);
    let _b2 = commit_files(
        &repo,
        &[("src/core/lib.rs", "pub fn core_val() -> u32 { 20 }\n")],
        "builder work after merges",
    );

    let owned = vec!["src/core/**".to_owned()];
    let spec1 = locked_spec("s1", Some(&s1), &["tests/pdd_spec_1.rs"]);
    let spec2 = locked_spec("s2", Some(&s2), &["tests/pdd_spec_2.rs"]);

    let report = run_fence_check(&repo, None, &c0, &owned, &[spec1.clone(), spec2]);
    assert!(
        report.blast_radius.ownership_violations.is_empty(),
        "multi-spec sequential merge must pass ownership_violations, got {:?}",
        report.blast_radius.ownership_violations
    );
    assert!(
        report.locked_spec_violations.is_empty(),
        "multi-spec merge must have zero locked_spec_violations, got {:?}",
        report.locked_spec_violations
    );
    assert_eq!(report.status, CheckStatus::Pass);
    assert_eq!(
        report.blast_radius.files_changed, 5,
        "blast_radius.files_changed must include all 5 unfiltered files across both specs + builder"
    );

    // Without spec2 in locked_specs, spec2's unowned files must NOT be exempt.
    let partial = run_fence_check(&repo, None, &c0, &owned, &[spec1]);
    let partial_set: BTreeSet<&str> = partial
        .blast_radius
        .ownership_violations
        .iter()
        .map(String::as_str)
        .collect();
    assert!(
        partial_set.contains("tests/pdd_spec_2.rs")
            && partial_set.contains("src/cli/outline_2.rs")
            && !partial_set.contains("tests/pdd_spec_1.rs")
            && !partial_set.contains("src/adapters/outline_1.rs"),
        "only files introduced by provided locked_specs may be exempted, got {partial_set:?}"
    );
}

#[test]
fn inv_of2_case4_modifying_inherited_spec_file_dirty_and_committed_still_fails() {
    let (_tmp, repo, c0) = init_fence_repo();

    let s1 = commit_files(
        &repo,
        &[
            ("tests/pdd_spec.rs", "#[test] fn locked_spec_test() {}\n"),
            (
                "src/adapters/inherited_unowned.rs",
                "pub fn inherited() -> u32 { 1 }\n",
            ),
        ],
        "spec commit s1",
    );
    let _b1 = commit_files(
        &repo,
        &[("src/core/lib.rs", "pub fn core_val() -> u32 { 99 }\n")],
        "builder owned edit",
    );

    let owned = vec!["src/core/**".to_owned()];
    let specs = [locked_spec("s1", Some(&s1), &["tests/pdd_spec.rs"])];

    // Baseline before touching inherited files must pass.
    let clean = run_fence_check(&repo, None, &c0, &owned, &specs);
    assert!(
        clean.blast_radius.ownership_violations.is_empty(),
        "baseline before dirty edit must pass, got {:?}",
        clean.blast_radius.ownership_violations
    );

    // 4a: Uncommitted / dirty edit to inherited unowned file must fail ownership_violations.
    write_file(
        &repo.join("src/adapters/inherited_unowned.rs"),
        "pub fn inherited() -> u32 { 2 }\n",
    );
    let dirty = run_fence_check(&repo, None, &c0, &owned, &specs);
    assert_eq!(
        dirty.blast_radius.ownership_violations,
        vec!["src/adapters/inherited_unowned.rs".to_owned()],
        "dirty modification of inherited unowned spec file must fail ownership_violations"
    );
    assert!(
        dirty.static_findings.iter().any(|f| {
            f.kind == FindingKind::OwnershipViolation
                && f.path == "src/adapters/inherited_unowned.rs"
        }),
        "expected OwnershipViolation finding for dirty inherited file"
    );
    assert!(
        dirty.locked_spec_violations.is_empty(),
        "dirty non-locked edit must not trigger locked_spec_violations, got {:?}",
        dirty.locked_spec_violations
    );
    assert_eq!(dirty.status, CheckStatus::CodeFailure);

    // 4b: Committed edit to inherited unowned file must STILL fail ownership_violations.
    git(&repo, &["add", "src/adapters/inherited_unowned.rs"]);
    git(
        &repo,
        &[
            "commit",
            "-q",
            "-m",
            "builder modified inherited unowned file",
        ],
    );
    let committed = run_fence_check(&repo, None, &c0, &owned, &specs);
    assert_eq!(
        committed.blast_radius.ownership_violations,
        vec!["src/adapters/inherited_unowned.rs".to_owned()],
        "committed modification of inherited unowned spec file must fail ownership_violations"
    );
    assert!(
        committed.locked_spec_violations.is_empty(),
        "committed non-locked edit must not trigger locked_spec_violations, got {:?}",
        committed.locked_spec_violations
    );
    assert_eq!(committed.status, CheckStatus::CodeFailure);

    // 4c: Modifying a file in locked_paths must fail BOTH ownership_violations and locked_spec_violations.
    let _tamper = commit_files(
        &repo,
        &[("tests/pdd_spec.rs", "#[test] fn weakened() {}\n")],
        "tamper with locked spec",
    );
    let tampered = run_fence_check(&repo, None, &c0, &owned, &specs);
    assert!(
        tampered
            .blast_radius
            .ownership_violations
            .iter()
            .any(|p| p == "tests/pdd_spec.rs"),
        "modified locked spec file must lose ownership exemption, got {:?}",
        tampered.blast_radius.ownership_violations
    );
    assert!(
        !tampered.locked_spec_violations.is_empty(),
        "locked_spec_violations checking must remain completely untouched"
    );
    // Even if owned_paths covers tests/**, locked_spec_violations must still fire.
    let broad_owned = vec!["src/**".to_owned(), "tests/**".to_owned()];
    let tampered_broad = run_fence_check(&repo, None, &c0, &broad_owned, &specs);
    assert!(
        !tampered_broad.locked_spec_violations.is_empty(),
        "locked_spec_violations must still fail regardless of owned_paths"
    );
}

#[test]
fn inv_of2_case5_adding_or_modifying_non_spec_unowned_file_still_fails() {
    let (_tmp, repo, c0) = init_fence_repo();

    let s1 = commit_files(
        &repo,
        &[("tests/pdd_spec.rs", "#[test] fn s1() {}\n")],
        "spec commit s1",
    );
    let _b1 = commit_files(
        &repo,
        &[
            ("src/core/lib.rs", "pub fn core_val() -> u32 { 3 }\n"),
            (
                "src/adapters/shared.rs",
                "pub fn adapter_val() -> u32 { 999 }\n",
            ),
            ("src/cli/sneaky.rs", "pub fn sneaky() -> u32 { 1 }\n"),
        ],
        "builder touches unowned files outside spec_introduced",
    );

    let owned = vec!["src/core/**".to_owned()];
    let specs = [locked_spec("s1", Some(&s1), &["tests/pdd_spec.rs"])];
    let report = run_fence_check(&repo, None, &c0, &owned, &specs);

    let violations: BTreeSet<&str> = report
        .blast_radius
        .ownership_violations
        .iter()
        .map(String::as_str)
        .collect();
    assert_eq!(
        violations,
        BTreeSet::from(["src/adapters/shared.rs", "src/cli/sneaky.rs"]),
        "unowned files outside spec_introduced must fail while untouched spec file stays exempt"
    );
    assert_eq!(report.status, CheckStatus::CodeFailure);
}

#[test]
fn inv_of2_case6_non_ancestor_locked_commit_grants_zero_exemption() {
    let (_tmp, repo, c0) = init_fence_repo();
    let default_branch = git(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]);

    // Create a locked spec on a separate branch that is NEVER merged into builder's HEAD.
    git(&repo, &["checkout", "-qb", "unmerged-spec", &c0]);
    let s_unrelated = commit_files(
        &repo,
        &[
            ("tests/pdd_spec.rs", "#[test] fn unrelated() {}\n"),
            ("src/adapters/other.rs", "pub fn other() -> u32 { 1 }\n"),
        ],
        "unmerged spec commit",
    );

    // Return to default branch at c0 and manually recreate the exact same files without merging.
    git(&repo, &["checkout", "-q", &default_branch]);
    let _b1 = commit_files(
        &repo,
        &[
            ("src/core/lib.rs", "pub fn core_val() -> u32 { 5 }\n"),
            ("tests/pdd_spec.rs", "#[test] fn unrelated() {}\n"),
            ("src/adapters/other.rs", "pub fn other() -> u32 { 1 }\n"),
        ],
        "builder adds files without inheriting locked spec",
    );

    let owned = vec!["src/core/**".to_owned()];
    let specs = [
        locked_spec("unmerged", Some(&s_unrelated), &["tests/pdd_spec.rs"]),
        locked_spec("empty-sha", Some(""), &["tests/pdd_spec.rs"]),
        locked_spec("no-sha", None, &["tests/pdd_spec.rs"]),
    ];
    let report = run_fence_check(&repo, None, &c0, &owned, &specs);

    let violations: BTreeSet<&str> = report
        .blast_radius
        .ownership_violations
        .iter()
        .map(String::as_str)
        .collect();
    assert_eq!(
        violations,
        BTreeSet::from(["src/adapters/other.rs", "tests/pdd_spec.rs"]),
        "non-ancestor or empty locked_commit must grant zero exemption"
    );
    assert_eq!(report.status, CheckStatus::CodeFailure);
}

// ============================================================================
// Items 2 & 3: Concurrency-barrier timeout/no-sleep & <=30-line floor scope
// ============================================================================

const ALL_BUILTIN_ROLES: [(RoleId, &str); 9] = [
    (RoleId::Builder, "builder.md"),
    (RoleId::Coordinator, "coordinator.md"),
    (RoleId::FormalVerifier, "formal-verifier.md"),
    (RoleId::Mechanic, "mechanic.md"),
    (RoleId::Qa, "qa.md"),
    (RoleId::Reviewer, "reviewer.md"),
    (RoleId::Scout, "scout.md"),
    (RoleId::SpecAuthor, "spec-author.md"),
    (RoleId::VisualCritic, "visual-critic.md"),
];

const FORBIDDEN_PROJECT_TOKENS: [&str; 2] = ["vortadesign", "vorta"];

fn packs_roles_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("packs/roles")
}

fn load_tier3_role_persona(role: RoleId) -> String {
    let tmp = TempDir::new().expect("create temp dir for Tier-3 fallback");
    let empty_target = tmp.path().join("empty-target");
    fs::create_dir_all(&empty_target).expect("create empty target");
    let loader = PacksLoader::new(tmp.path().join("nonexistent-packs"));
    loader.load_role_persona(&empty_target, role)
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

fn contains_silent_catch_return(section: &str) -> bool {
    let compact: String = section
        .chars()
        .filter(|ch| !ch.is_whitespace() && *ch != '`')
        .flat_map(char::to_lowercase)
        .collect();
    compact.contains("catch{return}")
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
            "verify hardened role discipline rules",
        ])
        .env("SWARM_RUNNER_PACKS", empty_packs)
        .output()
        .expect("invoke swarm-runner render-prompt");
    assert!(
        out.status.success(),
        "render-prompt --role {role} failed (exit {:?}): {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("render-prompt stdout utf-8")
}

fn require_h2_section(label: &str, doc: &str, heading: &str) -> String {
    let section = extract_h2_section(doc, heading);
    assert!(section.is_some(), "{label}: missing `## {heading}`");
    section.unwrap()
}

fn require_item<'a, F>(label: &str, desc: &str, items: &'a [String], pred: F) -> &'a str
where
    F: Fn(&str) -> bool,
{
    let found = items.iter().find(|item| pred(item));
    assert!(found.is_some(), "{label}: missing {desc}");
    found.unwrap().as_str()
}

fn assert_spec_author_barrier_timeout_and_no_sleep(label: &str, doc: &str) {
    let section = require_h2_section(label, doc, "What gets a spec");
    let items = extract_markdown_items(&section);
    let barrier_item = require_item(
        label,
        "concurrency-barrier bullet under `## What gets a spec`",
        &items,
        |item| {
            let low = item.to_ascii_lowercase();
            low.contains("in-flight") && low.contains("cancel") && low.contains("barrier")
        },
    );
    let low = barrier_item.to_ascii_lowercase();

    // Preserve all existing checked barrier APIs & lock names.
    for token in [
        "FOR UPDATE",
        "FOR SHARE",
        "pg_advisory_xact_lock",
        "CheckedContinuation",
        "URLProtocol",
        "tokio::sync::Barrier",
        "tokio::spawn",
    ] {
        assert!(
            barrier_item.contains(token),
            "{label}: concurrency-barrier bullet must preserve `{token}`"
        );
    }
    assert!(
        contains_any_ci(&low, &["rate limit", "rate-limit"])
            && contains_any_ci(&low, &["deferred", "promise"])
            && low.contains("python")
            && contains_any_ci(&low, &["js", "ts", "javascript", "typescript"])
            && low.contains("idle")
            && low.contains("sequential")
            && contains_any_ci(&low, &["never", "reject"]),
        "{label}: concurrency-barrier bullet must preserve JS/TS/Python & idle/sequential rules"
    );

    // New Item 2 requirements: bounded timeout + forbid `sleep` + fail-fast / no hang.
    assert!(
        low.contains("bounded")
            && low.contains("timeout")
            && contains_any_ci(&low, &["tokio::time::timeout", "xctest", "expectation"]),
        "{label}: `## What gets a spec` concurrency-barrier bullet must require a bounded timeout (e.g. `tokio::time::timeout` / `XCTest` expectation timeout): {barrier_item}"
    );
    assert!(
        low.contains("sleep")
            && contains_any_ci(&low, &["never", "forbid", "do not", "don't", "no sleep"])
            && contains_any_ci(&low, &["fail fast", "fail-fast", "hang"]),
        "{label}: `## What gets a spec` concurrency-barrier bullet must forbid `sleep` so buggy implementations fail fast instead of hanging: {barrier_item}"
    );

    // Preserve existing spec-author lifecycle contracts.
    for phrase in ["withdraw_spec", "supersedes"] {
        assert!(doc.contains(phrase), "{label}: must preserve `{phrase}`");
    }
}

fn assert_reviewer_barrier_timeout_and_no_sleep(label: &str, doc: &str) {
    let section = require_h2_section(label, doc, "Reviewing and challenging specs");
    let items = extract_markdown_items(&section);
    let barrier_item = require_item(
        label,
        "concurrency-barrier bullet under `## Reviewing and challenging specs`",
        &items,
        |item| {
            let low = item.to_ascii_lowercase();
            low.contains("in-flight") && low.contains("cancel") && low.contains("barrier")
        },
    );
    let low = barrier_item.to_ascii_lowercase();

    // Preserve existing concurrency-barrier review checks.
    assert!(
        contains_any_ci(&low, &["rate limit", "rate-limit"])
            && low.contains("lock")
            && low.contains("sequential")
            && low.contains("idle")
            && low.contains("concurren")
            && contains_any_ci(&low, &["challenge", "reject"]),
        "{label}: reviewer concurrency-barrier bullet must preserve existing rejection criteria: {barrier_item}"
    );

    // New Item 2 requirements: reject barrier specs omitting bounded timeout or relying on `sleep`.
    assert!(
        low.contains("bounded") && low.contains("timeout"),
        "{label}: reviewer concurrency-barrier bullet must reject specs omitting a bounded timeout: {barrier_item}"
    );
    assert!(
        low.contains("sleep"),
        "{label}: reviewer concurrency-barrier bullet must reject specs relying on `sleep`: {barrier_item}"
    );
}

fn assert_reviewer_scoped_blocking_floor(label: &str, doc: &str) {
    let section = require_h2_section(label, doc, "Findings");
    let items = extract_markdown_items(&section);
    let floor_item = require_item(
        label,
        "`Never downgrade to non-blocking` bullet",
        &items,
        |item| {
            let low = item.to_ascii_lowercase();
            low.contains("never downgrade") && low.contains("non-blocking")
        },
    );
    let low = floor_item.to_ascii_lowercase();

    // Preserve all existing waiver-floor contracts.
    assert!(
        floor_item.contains("401")
            && low.contains("single-flight")
            && contains_any_ci(&low, &["sign-out", "sign out"])
            && low.contains("auth")
            && low.contains("baseline"),
        "{label}: waiver floor must preserve baseline auth-lifecycle wiring contract"
    );
    assert!(
        contains_any_ci(&low, &["visual board", "visual-board"]) && low.contains("contradiction"),
        "{label}: waiver floor must preserve approved visual-board contract"
    );
    assert!(
        contains_silent_catch_return(floor_item)
            && low.contains("silent")
            && low.contains("validation")
            && low.contains("network"),
        "{label}: waiver floor must preserve silent `catch {{ return }}` contract"
    );
    assert!(
        contains_any_ci(&low, &["<=30", "<= 30", "≤30", "≤ 30"])
            && low.contains("line")
            && low.contains("block")
            && low.contains("builder"),
        "{label}: waiver floor must preserve `<=30`-line merge block for builder"
    );

    // New Item 3 requirement: explicitly scope <=30-line blocking rule to defects / real bugs
    // and exclude style nits and speculative refactors (checking after "never downgrade" so the
    // leading "Never downgrade" cannot vacuously satisfy the exclusion negation).
    let tail_after_never = low
        .split_once("never downgrade")
        .map_or(low.as_str(), |(_, tail)| tail);
    assert!(
        contains_any_ci(tail_after_never, &["defect", "real bug"])
            && tail_after_never.contains("style")
            && tail_after_never.contains("nit")
            && tail_after_never.contains("speculative")
            && tail_after_never.contains("refactor")
            && contains_any_ci(
                tail_after_never,
                &["not ", "never ", "excluding ", "except "],
            ),
        "{label}: `<=30`-line blocking floor must explicitly scope to defects/real bugs and exclude style nits or speculative refactors: {floor_item}"
    );

    // Preserve existing reviewer audit contracts.
    for phrase in [
        "impact_scan",
        "including single-ticket runs",
        "verify{action:\"record_blast_radius\"",
        "verify{action:\"record_signoff\"",
    ] {
        assert!(doc.contains(phrase), "{label}: must preserve `{phrase}`");
    }
}

#[test]
fn inv_rd_barrier_timeout_no_sleep_and_scoped_blocking_floor() {
    let roles_dir = packs_roles_dir();

    // 1. On-disk & Tier-3 embedded parity + rules for spec-author and reviewer.
    let spec_disk =
        fs::read_to_string(roles_dir.join("spec-author.md")).expect("read spec-author.md");
    let spec_t3 = load_tier3_role_persona(RoleId::SpecAuthor);
    assert_eq!(
        spec_t3, spec_disk,
        "Tier-3 embedded spec-author persona must match packs/roles/spec-author.md"
    );
    assert_spec_author_barrier_timeout_and_no_sleep("tier3:spec-author", &spec_t3);

    let rev_disk = fs::read_to_string(roles_dir.join("reviewer.md")).expect("read reviewer.md");
    let rev_t3 = load_tier3_role_persona(RoleId::Reviewer);
    assert_eq!(
        rev_t3, rev_disk,
        "Tier-3 embedded reviewer persona must match packs/roles/reviewer.md"
    );
    assert_reviewer_barrier_timeout_and_no_sleep("tier3:reviewer", &rev_t3);
    assert_reviewer_scoped_blocking_floor("tier3:reviewer", &rev_t3);

    // 2. Live `swarm-runner render-prompt` with empty SWARM_RUNNER_PACKS (Tier-3 fallback).
    let tmp = TempDir::new().expect("tempdir");
    let empty_packs = tmp.path().join("empty-packs");
    let target_repo = tmp.path().join("target-repo");
    fs::create_dir_all(&empty_packs).expect("mkdir empty packs");
    write_file(
        &target_repo.join(".swarm/project.toml"),
        "[project]\nproof_tier = \"standard\"\njigs = []\n",
    );

    let spec_rendered = render_prompt_tier3(&target_repo, &empty_packs, "spec-author");
    assert_spec_author_barrier_timeout_and_no_sleep("render-prompt:spec-author", &spec_rendered);

    let rev_rendered = render_prompt_tier3(&target_repo, &empty_packs, "reviewer");
    assert_reviewer_barrier_timeout_and_no_sleep("render-prompt:reviewer", &rev_rendered);
    assert_reviewer_scoped_blocking_floor("render-prompt:reviewer", &rev_rendered);

    // 3. 100% project-agnostic hygiene across every built-in role on disk and Tier-3.
    for (role, filename) in ALL_BUILTIN_ROLES {
        let on_disk = fs::read_to_string(roles_dir.join(filename)).expect("read role file");
        let embedded = load_tier3_role_persona(role);
        for (src, text) in [("disk", &on_disk), ("tier3", &embedded)] {
            let low = text.to_ascii_lowercase();
            for forbidden in FORBIDDEN_PROJECT_TOKENS {
                assert!(
                    !low.contains(forbidden),
                    "forbidden project token `{forbidden}` leaked into {src}:{filename}"
                );
            }
        }
    }
}

// ============================================================================
// Item 4: Repo-local `.swarm/jigs/<name>/prompt-hints.md` discovery in Advisor
// ============================================================================

fn require_pos(haystack: &str, needle: &str, context: &str) -> usize {
    let pos = haystack.find(needle);
    assert!(
        pos.is_some(),
        "missing `{needle}` in {context}:\n{haystack}"
    );
    pos.unwrap()
}

fn require_line<'a>(haystack: &'a str, needle_a: &str, needle_b: &str) -> &'a str {
    let found = haystack
        .lines()
        .find(|l| l.contains(needle_a) && l.contains(needle_b));
    assert!(
        found.is_some(),
        "missing line containing `{needle_a}` and `{needle_b}` in:\n{haystack}"
    );
    found.unwrap()
}

#[test]
fn inv_jig_core_backwards_compat_is_empty_and_formatting() {
    // 1. Backwards-compatible JSON deserialization when "jigs" is omitted.
    let legacy_json = r#"{"verify_packs":[],"formal":null,"benchmarks":[{"name":"parser","skill_path":".swarm/bench/parser/SKILL.md","has_bench":true,"description":"Measures throughput."}]}"#;
    let parsed: RepoLeversSummary = serde_json::from_str(legacy_json)
        .expect("legacy RepoLeversSummary JSON without `jigs` must deserialize");
    assert!(
        parsed.jigs.is_empty(),
        "omitted `jigs` key must default to empty vec, got {:?}",
        parsed.jigs
    );
    assert_eq!(parsed.benchmarks.len(), 1);
    let formatted_without_jigs = format_repo_levers_context(&parsed);
    assert!(
        !formatted_without_jigs.contains("### Repo-Local Jigs"),
        "must not render `### Repo-Local Jigs` when jigs is empty:\n{formatted_without_jigs}"
    );

    // 2. RepoLeversSummary::is_empty() accounts for `jigs`.
    assert!(RepoLeversSummary::default().is_empty());
    let oversized_tail = "OVER_CAP_TAIL_SHOULD_NOT_APPEAR";
    let raw_oversized_hints = format!(
        "  Line one\r\n- Keep design-system frozen.\r\n{}  {oversized_tail}  ",
        "x".repeat(MAX_JIG_HINTS_CHARS + 120)
    );
    let jigs_only = RepoLeversSummary {
        jigs: vec![
            DiscoveredJigLever {
                name: "design-guard".to_owned(),
                hints_path: ".swarm/jigs/design-guard/prompt-hints.md".to_owned(),
                has_check: true,
                prompt_hints: Some(raw_oversized_hints),
            },
            DiscoveredJigLever {
                name: "sql-style".to_owned(),
                hints_path: ".swarm/jigs/sql-style/prompt-hints.md".to_owned(),
                has_check: false,
                prompt_hints: Some("Prefer explicit column lists.".to_owned()),
            },
        ],
        ..RepoLeversSummary::default()
    };
    assert!(
        !jigs_only.is_empty(),
        "RepoLeversSummary with non-empty `jigs` must not report is_empty() == true"
    );

    // Roundtrip serde with `jigs` populated.
    let serialized = serde_json::to_string(&jigs_only).expect("serialize RepoLeversSummary");
    let roundtrip: RepoLeversSummary =
        serde_json::from_str(&serialized).expect("deserialize RepoLeversSummary with jigs");
    assert_eq!(roundtrip, jigs_only);

    // 3. `format_repo_levers_context` preserves H2 header, adds `### Repo-Local Jigs`, and guidance.
    let formatted = format_repo_levers_context(&jigs_only);
    assert!(
        formatted.contains("## Existing Repository Verification, Formal & Benchmark Levers"),
        "exact H2 header must be preserved verbatim:\n{formatted}"
    );
    assert!(
        formatted.contains("### Repo-Local Jigs"),
        "missing `### Repo-Local Jigs` subsection:\n{formatted}"
    );
    assert!(
        !formatted.contains('\r'),
        "formatted jig prompt-hints must normalize CRLF -> LF:\n{formatted}"
    );
    assert!(
        !formatted.contains(oversized_tail),
        "formatted jig prompt-hints must cap oversized text cleanly:\n{formatted}"
    );

    let design_line = require_line(
        &formatted,
        "design-guard",
        ".swarm/jigs/design-guard/prompt-hints.md",
    );
    assert!(
        design_line.to_ascii_lowercase().contains("executable"),
        "has_check=true jig must report executable check status: {design_line}"
    );

    let sql_line = require_line(
        &formatted,
        "sql-style",
        ".swarm/jigs/sql-style/prompt-hints.md",
    );
    assert!(
        !sql_line.to_ascii_lowercase().contains("executable")
            && sql_line.to_ascii_lowercase().contains("missing"),
        "has_check=false jig must report missing check status: {sql_line}"
    );
    assert!(
        formatted.contains("Keep design-system frozen.")
            && formatted.contains("Prefer explicit column lists."),
        "formatted output must include jig prompt-hints content:\n{formatted}"
    );

    let guidance_pos = require_pos(&formatted, "### Advisor Lever Guidance", "formatted levers");
    let guidance = &formatted[guidance_pos..];
    assert!(
        guidance.contains(".swarm/jigs/")
            && guidance.contains("prompt-hints.md")
            && guidance.contains("locked_decisions"),
        "Advisor Lever Guidance must remind Advisor to follow `.swarm/jigs/*/prompt-hints.md` rules when scoping briefs and `locked_decisions`:\n{guidance}"
    );

    // 4. `compose_advisor_boot_context_with_levers` surfaces repo-local jig prompt-hints.
    let mixed = RepoLeversSummary {
        benchmarks: vec![DiscoveredBenchLever {
            name: "hot".to_owned(),
            skill_path: ".swarm/bench/hot/SKILL.md".to_owned(),
            has_bench: true,
            description: Some("Hot benchmark.".to_owned()),
        }],
        jigs: vec![DiscoveredJigLever {
            name: "arch-rules".to_owned(),
            hints_path: ".swarm/jigs/arch-rules/prompt-hints.md".to_owned(),
            has_check: true,
            prompt_hints: Some("Never import adapter crates from core.".to_owned()),
        }],
        ..RepoLeversSummary::default()
    };
    let boot = compose_advisor_boot_context_with_levers(
        "demo",
        "/tmp/demo",
        "# User",
        "# Advisor",
        &[],
        None,
        &mixed,
    );
    for needle in [
        "## Existing Repository Verification, Formal & Benchmark Levers",
        "### Repo-Local Jigs",
        "arch-rules",
        ".swarm/jigs/arch-rules/prompt-hints.md",
        "Never import adapter crates from core.",
    ] {
        assert!(
            boot.contains(needle),
            "compose_advisor_boot_context_with_levers missing `{needle}`:\n{boot}"
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        rng_seed: RngSeed::Fixed(0x5431_4A49_4753_0001),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn inv_jig_prompt_hints_normalization_trim_cap_and_idempotence(
        pad_left in "[ \t\r\n]{0,6}",
        pad_right in "[ \t\r\n]{0,6}",
        lines in prop::collection::vec("[a-zA-Z0-9 _\\-—é]{0,120}", 0..25),
        use_crlf in any::<bool>(),
    ) {
        let sep = if use_crlf { "\r\n" } else { "\n" };
        let raw = format!("{pad_left}{}{pad_right}", lines.join(sep));
        let normalized_input = raw.replace("\r\n", "\n");
        let trimmed = normalized_input.trim();

        let out = normalize_jig_prompt_hints(&raw);
        if trimmed.is_empty() {
            prop_assert_eq!(out, None);
        } else {
            let actual = out.expect("non-empty trimmed input must return Some");
            prop_assert!(!actual.contains('\r'), "must not contain CR");
            prop_assert_eq!(actual.as_str(), actual.trim(), "must be trimmed");
            prop_assert!(
                actual.chars().count() <= MAX_JIG_HINTS_CHARS,
                "char count {} exceeded cap {MAX_JIG_HINTS_CHARS}",
                actual.chars().count()
            );
            if trimmed.chars().count() <= MAX_JIG_HINTS_CHARS {
                prop_assert_eq!(actual.as_str(), trimmed);
            } else {
                prop_assert!(actual.ends_with("..."), "truncated output must end with `...`");
            }
            // Idempotence: normalizing an already-normalized string returns it unchanged.
            let again = normalize_jig_prompt_hints(&actual);
            prop_assert_eq!(again.as_deref(), Some(actual.as_str()));
        }
    }
}

struct CaptureExecutor {
    tx: mpsc::UnboundedSender<String>,
}

impl TurnExecutor for CaptureExecutor {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_> {
        let _ = self.tx.send(req.system_prompt);
        Box::pin(async move {
            Ok(TurnOutcome {
                session_id: Some("sess-jig-spec".to_owned()),
                final_text: "Captured advisor boot prompt.".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

async fn capture_advisor_boot_prompt(repo_dir: &Path) -> String {
    let hub_tmp = TempDir::new().expect("hub home tempdir");
    let hub_home = hub_tmp.path().join("hub-home");
    fs::create_dir_all(&hub_home).expect("mkdir hub_home");
    save_global_models_config(&hub_home, &ModelsConfig::default()).expect("save default models");

    let (tx, mut rx) = mpsc::unbounded_channel();
    let executor = Arc::new(CaptureExecutor { tx });
    let hub = Arc::new(SwarmHub::open(hub_home, executor).expect("open SwarmHub"));
    let repo = hub.register_repo(repo_dir).expect("register repo");

    hub.send_advisor_message(&repo.id, "Scope a new feature brief")
        .expect("send advisor message");

    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("advisor turn must start within 5s bounded timeout")
        .expect("capture channel must deliver system_prompt")
}

fn seed_sorted_jigs_fixture(repo: &Path, alpha_tail: &str) {
    // 1. `zeta` (sorts after `alpha`): CRLF hints, no `check` executable.
    write_file(
        &repo.join(".swarm/jigs/zeta/prompt-hints.md"),
        "\r\n  Zeta rule line 1\r\nZeta rule line 2  \r\n",
    );

    // 2. `alpha` (sorts first): oversized hints (> MAX_JIG_HINTS_CHARS) + executable `check`.
    let alpha_hints = format!(
        "Alpha frozen-path convention:\r\n{}\r\n{alpha_tail}\r\n",
        "a".repeat(MAX_JIG_HINTS_CHARS + 200)
    );
    write_file(
        &repo.join(".swarm/jigs/alpha/prompt-hints.md"),
        &alpha_hints,
    );
    let alpha_check = repo.join(".swarm/jigs/alpha/check");
    write_file(&alpha_check, "#!/bin/sh\nexit 0\n");
    make_executable(&alpha_check);

    // 3. On Unix, also verify a non-executable `check` file reports has_check = false.
    #[cfg(unix)]
    {
        write_file(
            &repo.join(".swarm/jigs/mid-nonexec/prompt-hints.md"),
            "Mid non-exec check hint.\n",
        );
        let mid_check = repo.join(".swarm/jigs/mid-nonexec/check");
        write_file(&mid_check, "#!/bin/sh\nexit 0\n");
        set_mode(&mid_check, 0o644);
    }

    // 4. Dot-prefixed unsafe directory name & jig without prompt-hints.md must be ignored.
    write_file(
        &repo.join(".swarm/jigs/.hidden/prompt-hints.md"),
        "HIDDEN_JIG_MUST_BE_IGNORED\n",
    );
    write_file(
        &repo.join(".swarm/jigs/no-hints/check"),
        "#!/bin/sh\nexit 0\n",
    );
    make_executable(&repo.join(".swarm/jigs/no-hints/check"));
}

#[tokio::test]
async fn inv_jig_advisor_hub_discovers_sorted_jigs_exec_status_and_caps_hints() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo-jigs");
    fs::create_dir_all(&repo).expect("mkdir repo");
    git(&repo, &["init", "-q"]);
    commit_files(&repo, &[("README.md", "# demo\n")], "init");

    let alpha_tail = "ALPHA_UNCAPPED_TAIL_SENTINEL";
    seed_sorted_jigs_fixture(&repo, alpha_tail);

    let sys_prompt = capture_advisor_boot_prompt(&repo).await;

    assert!(
        sys_prompt.contains("## Existing Repository Verification, Formal & Benchmark Levers"),
        "exact H2 header missing from Advisor boot prompt:\n{sys_prompt}"
    );
    let jigs_start = require_pos(&sys_prompt, "### Repo-Local Jigs", "Advisor boot prompt");
    let jigs_section = &sys_prompt[jigs_start..];
    assert!(
        !jigs_section.contains('\r'),
        "discovered jig hints must normalize CRLF -> LF:\n{jigs_section}"
    );

    let pos_alpha = require_pos(
        jigs_section,
        ".swarm/jigs/alpha/prompt-hints.md",
        "Repo-Local Jigs section",
    );
    let pos_zeta = require_pos(
        jigs_section,
        ".swarm/jigs/zeta/prompt-hints.md",
        "Repo-Local Jigs section",
    );
    assert!(
        pos_alpha < pos_zeta,
        "jigs must be sorted alphabetically by name (alpha before zeta):\n{jigs_section}"
    );

    let alpha_line = require_line(jigs_section, "alpha", ".swarm/jigs/alpha/prompt-hints.md");
    assert!(
        alpha_line.to_ascii_lowercase().contains("executable"),
        "alpha with executable check must report executable: {alpha_line}"
    );

    let zeta_line = require_line(jigs_section, "zeta", ".swarm/jigs/zeta/prompt-hints.md");
    assert!(
        !zeta_line.to_ascii_lowercase().contains("executable")
            && zeta_line.to_ascii_lowercase().contains("missing"),
        "zeta without check must report missing: {zeta_line}"
    );

    #[cfg(unix)]
    {
        let pos_mid = require_pos(
            jigs_section,
            ".swarm/jigs/mid-nonexec/prompt-hints.md",
            "Repo-Local Jigs section",
        );
        assert!(
            pos_alpha < pos_mid && pos_mid < pos_zeta,
            "jigs must sort alpha < mid-nonexec < zeta"
        );
        let mid_line = require_line(
            jigs_section,
            "mid-nonexec",
            ".swarm/jigs/mid-nonexec/prompt-hints.md",
        );
        assert!(
            !mid_line.to_ascii_lowercase().contains("executable")
                && mid_line.to_ascii_lowercase().contains("missing"),
            "non-executable 0o644 check must report missing, not executable: {mid_line}"
        );
    }

    assert!(
        jigs_section.contains("Alpha frozen-path convention:")
            && jigs_section.contains("Zeta rule line 1")
            && jigs_section.contains("Zeta rule line 2"),
        "prompt-hints content must be surfaced:\n{jigs_section}"
    );
    assert!(
        !jigs_section.contains(alpha_tail),
        "oversized prompt-hints.md must be capped before `{alpha_tail}`:\n{jigs_section}"
    );
    assert!(
        !jigs_section.contains("HIDDEN_JIG_MUST_BE_IGNORED") && !jigs_section.contains("no-hints"),
        "unsafe dot-prefixed jig dir and jig without prompt-hints.md must be excluded:\n{jigs_section}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn inv_jig_advisor_hub_rejects_symlink_escapes_on_dir_hints_and_check() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().expect("tempdir");
    let outside = tmp.path().join("outside");
    let repo = tmp.path().join("repo-symlinks");
    fs::create_dir_all(&outside).expect("mkdir outside");
    fs::create_dir_all(&repo).expect("mkdir repo");
    git(&repo, &["init", "-q"]);
    commit_files(&repo, &[("README.md", "# symlink test\n")], "init");

    // Secret outside files
    write_file(
        &outside.join("prompt-hints.md"),
        "SECRET_OUTSIDE_JIG_HINT\n",
    );
    let outside_check = outside.join("check");
    write_file(&outside_check, "#!/bin/sh\nexit 0\n");
    make_executable(&outside_check);

    let jigs_dir = repo.join(".swarm/jigs");
    fs::create_dir_all(&jigs_dir).expect("mkdir jigs");

    // 1. Whole jig directory symlinked outside repo root.
    symlink(&outside, jigs_dir.join("escaped-dir")).expect("symlink escaped-dir");

    // 2. Jig directory inside repo, but prompt-hints.md symlinked outside repo root.
    fs::create_dir_all(jigs_dir.join("escaped-hints")).expect("mkdir escaped-hints");
    symlink(
        outside.join("prompt-hints.md"),
        jigs_dir.join("escaped-hints/prompt-hints.md"),
    )
    .expect("symlink escaped prompt-hints.md");

    // 3. Safe jig dir and prompt-hints.md, but `check` symlinked outside repo root.
    write_file(
        &jigs_dir.join("escaped-check/prompt-hints.md"),
        "SAFE_IN_REPO_HINT_ONLY\n",
    );
    symlink(&outside_check, jigs_dir.join("escaped-check/check")).expect("symlink escaped check");

    let sys_prompt = capture_advisor_boot_prompt(&repo).await;

    assert!(
        !sys_prompt.contains("SECRET_OUTSIDE_JIG_HINT"),
        "escaped symlink hint content must never leak into Advisor boot prompt:\n{sys_prompt}"
    );
    assert!(
        !sys_prompt.contains("escaped-dir") && !sys_prompt.contains("escaped-hints"),
        "escaped jig dir and escaped prompt-hints.md must be rejected:\n{sys_prompt}"
    );
    assert!(
        sys_prompt.contains("escaped-check") && sys_prompt.contains("SAFE_IN_REPO_HINT_ONLY"),
        "safe in-repo prompt-hints.md must still be discovered:\n{sys_prompt}"
    );
    let escaped_check_line = sys_prompt
        .lines()
        .find(|l| l.contains(".swarm/jigs/escaped-check/prompt-hints.md"))
        .expect("escaped-check line");
    assert!(
        !escaped_check_line
            .to_ascii_lowercase()
            .contains("executable")
            && escaped_check_line.to_ascii_lowercase().contains("missing"),
        "escaped `check` symlink must be rejected (reported missing, not executable): {escaped_check_line}"
    );
}
