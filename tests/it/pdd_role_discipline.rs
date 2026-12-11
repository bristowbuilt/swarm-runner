//! PDD regression tests for Role-Discipline Rules (`campaign-t1-harden-role-discipline-rules`).
//!
//! Covers:
//! - INV-RD1: Tier-3 `PacksLoader::load_role_persona` matches on-disk `packs/roles/*.md` and preserves
//!   all existing checked role-persona contracts verbatim
//! - INV-RD2: Async race & concurrency barrier rules in `spec-author.md` and `reviewer.md`
//! - INV-RD3: Hard "Never downgrade to non-blocking" waiver floor in `reviewer.md` (`## Findings`)
//! - INV-RD4: Frozen design-system / shared UI-primitive `owned_paths` & escalation rules in
//!   `coordinator.md` (`## How to run the team`) and `builder.md` (`## How to build`)
//! - INV-RD5: Live `swarm-runner render-prompt` with empty `SWARM_RUNNER_PACKS` (Tier-3 fallback)
//!   emits all new role-discipline rules and preserves existing contracts
//! - INV-RD6: 100% project-agnostic `packs/roles/*.md` and Tier-3 personas (zero `VortaDesign`/`vorta`)

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "PDD regression tests use expect/unwrap for direct failure diagnostics"
)]

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

use swarm_runner::adapters::packs_loader::PacksLoader;
use swarm_runner::core::types::RoleId;

const TARGET_ROLES: [(RoleId, &str, &str); 4] = [
    (RoleId::SpecAuthor, "spec-author", "spec-author.md"),
    (RoleId::Reviewer, "reviewer", "reviewer.md"),
    (RoleId::Coordinator, "coordinator", "coordinator.md"),
    (RoleId::Builder, "builder", "builder.md"),
];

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

/// Loads a role persona strictly from Tier-3 embedded assets (nonexistent `packs_root`, empty target).
fn load_tier3_role_persona(role: RoleId) -> String {
    let tmp = TempDir::new().expect("create temp dir for Tier-3 fallback");
    let empty_target = tmp.path().join("empty-target");
    fs::create_dir_all(&empty_target).expect("create empty target dir");
    let nonexistent_packs = tmp.path().join("nonexistent-packs");
    let loader = PacksLoader::new(nonexistent_packs);
    loader.load_role_persona(&empty_target, role)
}

/// Extracts the body of an H2 markdown section (`## <heading>`) up to the next `## ` heading or `---`.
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
    if collecting {
        Some(lines.join("\n"))
    } else {
        None
    }
}

/// Groups markdown list items (bullets `- ` or numbered `1. `) within a section, keeping wrapped
/// continuation lines together with their parent item.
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

fn contains_any_ascii_ci(haystack_lower: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack_lower.contains(needle))
}

fn contains_silent_catch_return(section: &str) -> bool {
    let compact: String = section
        .chars()
        .filter(|ch| !ch.is_whitespace() && *ch != '`')
        .flat_map(char::to_lowercase)
        .collect();
    compact.contains("catch{return}")
}

fn find_forbidden_project_token(text: &str) -> Option<&'static str> {
    let lower = text.to_ascii_lowercase();
    FORBIDDEN_PROJECT_TOKENS
        .into_iter()
        .find(|token| lower.contains(token))
}

fn assert_no_project_specific_strings(label: &str, text: &str) {
    let found = find_forbidden_project_token(text);
    assert!(
        found.is_none(),
        "project-specific token '{found:?}' leaked into {label}"
    );
}

fn require_h2_section(label: &str, doc: &str, heading: &str) -> String {
    let section = extract_h2_section(doc, heading);
    assert!(section.is_some(), "{label}: missing `## {heading}` section");
    section.unwrap_or_default()
}

fn read_role_file(path: &Path) -> String {
    let res = fs::read_to_string(path);
    assert!(
        res.is_ok(),
        "failed to read {}: {:?}",
        path.display(),
        res.as_ref().err()
    );
    res.unwrap_or_default()
}

fn assert_spec_author_concurrency_rule(label: &str, doc: &str) {
    let what = require_h2_section(label, doc, "What gets a spec");
    let how = require_h2_section(label, doc, "How to write it");
    let combined = format!("{what}\n{how}");
    let lower = combined.to_ascii_lowercase();

    assert!(
        lower.contains("in-flight") && lower.contains("cancel"),
        "{label}: must specify in-flight cancel rule under `## What gets a spec` or `## How to write it`"
    );
    assert!(
        contains_any_ascii_ci(&lower, &["rate limit", "rate-limit"]),
        "{label}: must cover rate limits under `## What gets a spec` or `## How to write it`"
    );
    for sql_lock in ["FOR UPDATE", "FOR SHARE", "pg_advisory_xact_lock"] {
        assert!(
            combined.contains(sql_lock),
            "{label}: must name database/row lock `{sql_lock}` under `## What gets a spec` or `## How to write it`"
        );
    }
    for barrier_api in [
        "CheckedContinuation",
        "URLProtocol",
        "tokio::sync::Barrier",
        "tokio::spawn",
    ] {
        assert!(
            combined.contains(barrier_api),
            "{label}: must name real synchronization barrier `{barrier_api}`"
        );
    }
    assert!(
        lower.contains("barrier")
            && contains_any_ascii_ci(&lower, &["deferred", "promise"])
            && lower.contains("python")
            && contains_any_ascii_ci(&lower, &["js", "ts", "javascript", "typescript"]),
        "{label}: must mention equivalent barrier/deferred-promise gate for JS/TS/Python"
    );
    assert!(
        lower.contains("idle")
            && lower.contains("sequential")
            && contains_any_ascii_ci(&lower, &["never", "reject"]),
        "{label}: must explicitly reject idle-state or sequential tests as proof of in-flight cancel or race guards"
    );
    assert!(
        lower.contains("bounded")
            && lower.contains("timeout")
            && contains_any_ascii_ci(&lower, &["tokio::time::timeout", "xctest", "expectation"]),
        "{label}: concurrency-barrier rule must require a bounded timeout on barrier awaits / expectation waits"
    );
    assert!(
        lower.contains("sleep")
            && contains_any_ascii_ci(&lower, &["never", "forbid", "do not", "don't", "no sleep"])
            && contains_any_ascii_ci(&lower, &["fail fast", "fail-fast", "hang"]),
        "{label}: concurrency-barrier rule must forbid `sleep` so buggy implementations fail fast instead of hanging"
    );
}

fn assert_reviewer_concurrency_rule(label: &str, doc: &str) {
    let section = require_h2_section(label, doc, "Reviewing and challenging specs");
    let lower = section.to_ascii_lowercase();

    assert!(
        lower.contains("in-flight") && lower.contains("cancel"),
        "{label}: `## Reviewing and challenging specs` must require challenging in-flight cancel specs"
    );
    assert!(
        contains_any_ascii_ci(&lower, &["rate limit", "rate-limit"]) && lower.contains("lock"),
        "{label}: `## Reviewing and challenging specs` must cover rate limits and locks"
    );
    assert!(
        lower.contains("sequential") && lower.contains("idle"),
        "{label}: `## Reviewing and challenging specs` must reject sequential or idle-state tests"
    );
    assert!(
        lower.contains("concurren") && lower.contains("barrier"),
        "{label}: `## Reviewing and challenging specs` must require a real concurrency barrier"
    );
    assert!(
        contains_any_ascii_ci(&lower, &["challenge", "reject"]),
        "{label}: `## Reviewing and challenging specs` must instruct reviewer to challenge/reject barrier-less specs"
    );
    assert!(
        lower.contains("bounded") && lower.contains("timeout") && lower.contains("sleep"),
        "{label}: `## Reviewing and challenging specs` must reject barrier specs omitting a bounded timeout or relying on `sleep`"
    );
}

fn assert_reviewer_waiver_floor_rule(label: &str, doc: &str) {
    let section = require_h2_section(label, doc, "Findings");
    let lower = section.to_ascii_lowercase();

    assert!(
        lower.contains("never downgrade") && lower.contains("non-blocking"),
        "{label}: `## Findings` must include a hard `Never downgrade to non-blocking` rule"
    );
    assert!(
        section.contains("401")
            && lower.contains("single-flight")
            && contains_any_ascii_ci(&lower, &["sign-out", "sign out"])
            && lower.contains("auth")
            && lower.contains("baseline"),
        "{label}: `## Findings` waiver floor must cover missing baseline auth-lifecycle wiring (`401` single-flight renewal, sign-out cleanup)"
    );
    assert!(
        contains_any_ascii_ci(&lower, &["visual board", "visual-board"])
            && lower.contains("contradiction"),
        "{label}: `## Findings` waiver floor must cover user-facing control/state disagreements with an approved visual board without an explicit spec contradiction"
    );
    assert!(
        contains_silent_catch_return(&section)
            && lower.contains("silent")
            && lower.contains("validation")
            && lower.contains("network"),
        "{label}: `## Findings` waiver floor must forbid downgrading silent `catch {{ return }}` swallowing validation or network errors"
    );
    assert!(
        contains_any_ascii_ci(&lower, &["<=30", "<= 30", "≤30", "≤ 30"])
            && lower.contains("line")
            && lower.contains("block")
            && lower.contains("builder"),
        "{label}: `## Findings` waiver floor must state that `<=30`-line fixes block merge and must be fixed by the builder now"
    );
    let tail_after_never = lower
        .split_once("never downgrade")
        .map_or(lower.as_str(), |(_, tail)| tail);
    assert!(
        contains_any_ascii_ci(tail_after_never, &["defect", "real bug"])
            && tail_after_never.contains("style")
            && tail_after_never.contains("nit")
            && tail_after_never.contains("speculative")
            && tail_after_never.contains("refactor")
            && contains_any_ascii_ci(
                tail_after_never,
                &["not ", "never ", "excluding ", "except "],
            ),
        "{label}: `## Findings` `<=30`-line blocking floor must scope to defects/real bugs and exclude style nits or speculative refactors"
    );
}

fn assert_coordinator_frozen_ds_rule(label: &str, doc: &str) {
    let section = require_h2_section(label, doc, "How to run the team");
    let items = extract_markdown_items(&section);

    let has_rule_item = items.iter().any(|item| {
        let lower = item.to_ascii_lowercase();
        lower.contains("frozen")
            && contains_any_ascii_ci(&lower, &["design-system", "design system"])
            && contains_any_ascii_ci(&lower, &["ui-primitive", "ui primitive"])
            && item.contains("owned_paths")
            && lower.contains("unless")
            && lower.contains("brief")
            && contains_any_ascii_ci(&lower, &["not", "exclude", "keep", "never"])
    });
    assert!(
        has_rule_item,
        "{label}: `## How to run the team` must contain a planning rule excluding frozen design-system / shared UI-primitive packages from feature/UI builders' `owned_paths` unless the brief explicitly asks to create or modify design-system primitives"
    );
}

fn assert_builder_frozen_ds_rule(label: &str, doc: &str) {
    let section = require_h2_section(label, doc, "How to build");

    let has_single_line_rule = section.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        lower.contains("frozen")
            && contains_any_ascii_ci(&lower, &["design-system", "design system"])
            && contains_any_ascii_ci(&lower, &["ui-primitive", "ui primitive"])
            && lower.contains("never")
            && lower.contains("extend")
            && lower.contains("escalate")
            && line.contains("@coordinator")
            && line.contains("@advisor")
    });
    assert!(
        has_single_line_rule,
        "{label}: `## How to build` must include a concise 1-line rule to never quietly extend a frozen design-system or shared UI-primitive package and to escalate to `@coordinator` / `@advisor` instead"
    );
}

fn assert_preserved_existing_contracts(role: RoleId, label: &str, doc: &str) {
    match role {
        RoleId::SpecAuthor => {
            for phrase in ["withdraw_spec", "supersedes"] {
                assert!(
                    doc.contains(phrase),
                    "{label}: existing spec-author phrase `{phrase}` must be preserved verbatim"
                );
            }
        }
        RoleId::Reviewer => {
            for phrase in [
                "impact_scan",
                "including single-ticket runs",
                "verify{action:\"record_blast_radius\"",
                "verify{action:\"record_signoff\"",
            ] {
                assert!(
                    doc.contains(phrase),
                    "{label}: existing reviewer phrase `{phrase}` must be preserved verbatim"
                );
            }
        }
        RoleId::Coordinator => {
            for phrase in [
                "role: \"reviewer\"",
                "formal-verifier",
                "Never assign `.swarm/formal/**` to `@builder`",
                "Never add a 5th `benchmarker` role",
                "ProofKind::Benchmark",
                "run_benchmark",
                "including single-ticket runs",
                "verify{action:\"status\"}",
                "verify{action:\"record_blast_radius\"",
                "withdraw_spec",
            ] {
                assert!(
                    doc.contains(phrase),
                    "{label}: existing coordinator phrase `{phrase}` must be preserved verbatim"
                );
            }
            assert!(
                !doc.contains("seam-reviewer"),
                "{label}: coordinator persona must never reintroduce deleted `seam-reviewer` role"
            );
        }
        RoleId::Builder => {
            for phrase in [
                "workspace:\"share\"",
                "Do not edit or weaken locked spec files",
                "owned_paths",
            ] {
                assert!(
                    doc.contains(phrase),
                    "{label}: existing builder phrase `{phrase}` must be preserved verbatim"
                );
            }
        }
        _ => {}
    }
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
            "verify role discipline rules",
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

// INV-RD1: Tier-3 PacksLoader parity with on-disk `packs/roles/*.md`
#[test]
fn inv_rd1_tier3_embedded_personas_match_disk_and_preserve_existing_contracts() {
    let roles_dir = packs_roles_dir();
    for (role, role_cli, filename) in TARGET_ROLES {
        let on_disk = read_role_file(&roles_dir.join(filename));
        let embedded = load_tier3_role_persona(role);
        assert_eq!(
            embedded, on_disk,
            "Tier-3 embedded persona for {role_cli} must match packs/roles/{filename}"
        );
        assert_preserved_existing_contracts(role, &format!("tier3:{role_cli}"), &embedded);
    }
}

// INV-RD2: Async race & concurrency barrier rules
#[test]
fn inv_rd2_concurrency_barrier_rule_in_spec_author_and_reviewer() {
    assert_spec_author_concurrency_rule(
        "tier3:spec-author",
        &load_tier3_role_persona(RoleId::SpecAuthor),
    );
    assert_reviewer_concurrency_rule("tier3:reviewer", &load_tier3_role_persona(RoleId::Reviewer));
}

// INV-RD3: Tightened reviewer waiver floor (`## Findings`)
#[test]
fn inv_rd3_reviewer_waiver_floor_in_findings() {
    assert_reviewer_waiver_floor_rule("tier3:reviewer", &load_tier3_role_persona(RoleId::Reviewer));
}

// INV-RD4: Frozen design-system / shared UI-primitive boundaries
#[test]
fn inv_rd4_frozen_design_system_boundaries_in_coordinator_and_builder() {
    assert_coordinator_frozen_ds_rule(
        "tier3:coordinator",
        &load_tier3_role_persona(RoleId::Coordinator),
    );
    assert_builder_frozen_ds_rule("tier3:builder", &load_tier3_role_persona(RoleId::Builder));
}

// INV-RD5: Live `swarm-runner render-prompt` Tier-3 fallback verification
#[test]
fn inv_rd5_render_prompt_cli_tier3_emits_role_discipline_rules() {
    let tmp = TempDir::new().expect("create temp workspace");
    let empty_packs = tmp.path().join("empty-packs");
    fs::create_dir_all(&empty_packs).expect("create empty packs dir");

    let target_repo = tmp.path().join("target-repo");
    let swarm_dir = target_repo.join(".swarm");
    fs::create_dir_all(&swarm_dir).expect("create target .swarm dir");
    fs::write(
        swarm_dir.join("project.toml"),
        "[project]\nproof_tier = \"standard\"\njigs = []\n",
    )
    .expect("write project.toml");

    for (role, role_cli, _) in TARGET_ROLES {
        let out = render_prompt_tier3(&target_repo, &empty_packs, role_cli);
        let embedded = load_tier3_role_persona(role);
        let label = format!("render-prompt:{role_cli}");
        assert!(
            out.contains(embedded.trim()),
            "{label}: rendered output must embed Tier-3 persona verbatim"
        );
        match role {
            RoleId::SpecAuthor => assert_spec_author_concurrency_rule(&label, &out),
            RoleId::Reviewer => {
                assert_reviewer_concurrency_rule(&label, &out);
                assert_reviewer_waiver_floor_rule(&label, &out);
            }
            RoleId::Coordinator => assert_coordinator_frozen_ds_rule(&label, &out),
            RoleId::Builder => assert_builder_frozen_ds_rule(&label, &out),
            _ => {}
        }
        assert_preserved_existing_contracts(role, &label, &out);
        assert_no_project_specific_strings(&label, &out);
    }
}

// INV-RD6: 100% project-agnostic `packs/roles/*.md` hygiene
#[test]
fn inv_rd6_role_packs_are_project_agnostic() {
    // Self-check that the detector catches mixed-case forbidden tokens.
    assert!(find_forbidden_project_token("import VortaDesign").is_some());
    assert!(find_forbidden_project_token("packages/vorta/ui").is_some());
    assert!(find_forbidden_project_token("VORTA_TOKEN").is_some());
    assert!(find_forbidden_project_token("frozen design-system primitives").is_none());

    let roles_dir = packs_roles_dir();
    let mut seen_files = BTreeSet::new();
    for entry in fs::read_dir(&roles_dir).expect("read packs/roles directory") {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let filename = path
            .file_name()
            .and_then(|n| n.to_str())
            .expect("utf-8 role filename")
            .to_owned();
        let content = read_role_file(&path);
        assert_no_project_specific_strings(&format!("packs/roles/{filename}"), &content);
        seen_files.insert(filename);
    }

    for (role, expected_file) in ALL_BUILTIN_ROLES {
        assert!(
            seen_files.contains(expected_file),
            "expected built-in role file packs/roles/{expected_file} to exist"
        );
        let embedded = load_tier3_role_persona(role);
        assert_no_project_specific_strings(&format!("tier3:{expected_file}"), &embedded);
    }
}
