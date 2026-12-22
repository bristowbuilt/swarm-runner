use swarm_core::ids::{CommitSha, RepoId, RunId, TreeOid};
use swarm_core::scheduler::RunSnapshot;
use swarm_core::types::{BudgetConfig, ModelFamily, Rigour};

use super::{
    JudgeBriefFacts, OVERRIDE_REASON_BYTES, compose_blind_judge_brief_with_facts,
    final_check_lines, render_anonymized_acceptance_scenarios, run_fact_lines,
};
use crate::review_input::{ReviewFile, ReviewPacket};

fn sample_packet() -> ReviewPacket {
    ReviewPacket {
        hand_written: vec![ReviewFile {
            path: "src/lib.rs".to_owned(),
            added_lines: Some(1),
            deleted_lines: Some(0),
            is_binary: false,
            diff: "diff --git a/src/lib.rs b/src/lib.rs\n+pub fn x() {}\n".to_owned(),
        }],
        generated: Vec::new(),
    }
}

fn sample_snap(run_id: &str, rigour: Rigour) -> Result<RunSnapshot, Box<dyn std::error::Error>> {
    Ok(RunSnapshot::new(
        RepoId::parse("repo")?,
        RunId::parse(run_id)?,
        rigour,
        CommitSha::parse(&"a".repeat(40))?,
        TreeOid::parse(&"b".repeat(40))?,
        vec![ModelFamily::Claude, ModelFamily::OpenAi],
        Vec::new(),
        BudgetConfig::default(),
    )?)
}

#[test]
fn override_reason_is_bounded_in_the_judge_brief() -> Result<(), Box<dyn std::error::Error>> {
    let mut snap = sample_snap("run-1", Rigour::Fast)?;
    snap.cli_override_reason = Some("x".repeat(10 * OVERRIDE_REASON_BYTES));
    let lines = final_check_lines(&snap);
    let line = lines.last().ok_or("no override line")?;
    assert!(
        line.len() < 2 * OVERRIDE_REASON_BYTES,
        "{} bytes",
        line.len()
    );
    assert!(line.ends_with("[truncated]"));
    Ok(())
}

#[test]
fn run_facts_print_only_when_present_and_stay_blind() -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(
        run_fact_lines(&JudgeBriefFacts::default()),
        Vec::<String>::new()
    );
    let facts = JudgeBriefFacts {
        baseline_failures: vec!["cargo test: 2 existing tests failing".to_owned()],
        family_rule_overrides: 1,
        reduced_council: Some((2, 3)),
        wiring_audit: None,
        ..JudgeBriefFacts::default()
    };
    let lines = run_fact_lines(&facts);
    assert_eq!(lines.len(), 3);
    assert!(lines[0].contains("baseline check failure"));
    assert!(lines[1].contains("overridden by owner for 1 reassignment"));
    assert!(lines[2].contains("2 of 3 configured judge"));
    let snap = sample_snap("run-2", Rigour::Fast)?;
    let packet = sample_packet();
    let batches = packet.batches(1024);
    let brief = compose_blind_judge_brief_with_facts(
        "Ship feature",
        &snap,
        &facts,
        &packet,
        &batches[0],
        1,
        1,
        None,
    );
    assert!(brief.contains("## Run facts"));
    assert!(!brief.contains("## Mechanical Wiring Audit"));
    for forbidden in [
        "claude",
        "codex",
        "gemini",
        "anthropic",
        "openai",
        "judge-1-1",
    ] {
        assert!(
            !brief.to_ascii_lowercase().contains(forbidden),
            "brief leaked {forbidden}"
        );
    }
    Ok(())
}

#[test]
fn full_later_round_ignores_prior_reduced_councils_and_followup_brief_names_subset()
-> Result<(), Box<dyn std::error::Error>> {
    use swarm_core::controls::ReducedCouncilRecord;
    use swarm_core::council::CouncilRound;
    use swarm_core::ids::MemberName;

    let mut snap = sample_snap("run-3", Rigour::Standard)?;
    snap.reduced_councils.push(ReducedCouncilRecord {
        round_id: "council-1".to_owned(),
        configured_judges: 2,
        active_judges: 1,
        dropped_judges: Vec::new(),
        degraded_single_family: true,
    });
    let full_round = CouncilRound::new(
        "council-2".to_owned(),
        CommitSha::parse(&"c".repeat(40))?,
        TreeOid::parse(&"d".repeat(40))?,
        1,
        3,
        vec![
            (MemberName::parse("judge-2-1")?, ModelFamily::Claude),
            (MemberName::parse("judge-2-2")?, ModelFamily::OpenAi),
        ],
        false,
    )?;
    let facts = super::extract_run_facts(&snap, Some(&full_round));
    assert_eq!(facts.reduced_council, None);

    let packet = ReviewPacket {
        hand_written: ["src/one.rs", "src/two.rs"]
            .into_iter()
            .map(|p| ReviewFile {
                path: p.to_owned(),
                added_lines: Some(1),
                deleted_lines: Some(0),
                is_binary: false,
                diff: format!("diff --git a/{p} b/{p}\n+pub fn x() {{}}\n"),
            })
            .collect(),
        generated: Vec::new(),
    };
    let missing = vec!["src/two.rs".to_owned()];
    let batches = packet.batches_for_paths(&missing, 1024);
    assert_eq!(batches.len(), 1);
    let brief = compose_blind_judge_brief_with_facts(
        "Ship feature",
        &snap,
        &facts,
        &packet,
        &batches[0],
        1,
        1,
        Some(&missing),
    );
    assert!(!brief.contains("Every hand-written changed file's complete diff"));
    assert!(brief.contains("remaining hand-written file(s) (`src/two.rs`)"));
    Ok(())
}

#[test]
fn wiring_audit_emits_after_run_facts_and_omits_when_empty()
-> Result<(), Box<dyn std::error::Error>> {
    let snap = sample_snap("run-4", Rigour::Fast)?;
    let packet = sample_packet();
    let batches = packet.batches(1024);
    let audit = "## Mechanical Wiring Audit\n| File | Line | Kind | Symbol |\n| `src/lib.rs` | 1 | `fn` | `x` |\n";
    let facts = JudgeBriefFacts {
        baseline_failures: vec!["cargo test: 1 failing".to_owned()],
        family_rule_overrides: 0,
        reduced_council: None,
        wiring_audit: Some(audit.to_owned()),
        ..JudgeBriefFacts::default()
    };
    let brief = compose_blind_judge_brief_with_facts(
        "Wire action",
        &snap,
        &facts,
        &packet,
        &batches[0],
        1,
        1,
        None,
    );
    let run_facts_pos = brief.find("## Run facts").ok_or("missing Run facts")?;
    let audit_pos = brief
        .find("## Mechanical Wiring Audit")
        .ok_or("missing wiring audit")?;
    let manifest_pos = brief
        .find("## Changed files manifest")
        .ok_or("missing manifest")?;
    assert!(run_facts_pos < audit_pos && audit_pos < manifest_pos);
    for forbidden in ["claude", "codex", "gemini", "anthropic", "openai", "judge-"] {
        assert!(
            !brief.to_ascii_lowercase().contains(forbidden),
            "brief leaked {forbidden}"
        );
    }

    let blank_facts = JudgeBriefFacts {
        wiring_audit: Some("   \n ".to_owned()),
        ..JudgeBriefFacts::default()
    };
    let blank_brief = compose_blind_judge_brief_with_facts(
        "Wire action",
        &snap,
        &blank_facts,
        &packet,
        &batches[0],
        1,
        1,
        None,
    );
    assert!(!blank_brief.contains("## Mechanical Wiring Audit"));
    Ok(())
}

#[test]
fn blind_brief_anonymizes_scenarios_and_encourages_cross_file_verification()
-> Result<(), Box<dyn std::error::Error>> {
    use swarm_core::ticket::Ticket;

    let mut snap = sample_snap("run-5", Rigour::Standard)?;
    assert_eq!(render_anonymized_acceptance_scenarios(&snap), None);
    let specs = [
        (
            "secret-alpha",
            "Secret Alpha Title",
            "merged",
            vec!["  returns X-Command-Id header  ", "   "],
        ),
        (
            "secret-beta",
            "Secret Beta Title",
            "merged",
            vec!["rejects malformed payload"],
        ),
        (
            "cancelled-t",
            "Cancelled Title",
            "cancelled",
            vec!["cancelled scenario"],
        ),
    ];
    for (id, title, state, sc) in specs {
        snap.tickets
            .push(serde_json::from_value::<Ticket>(serde_json::json!({
                "id": id, "title": title, "goal": "g", "state": state,
                "owned_paths": ["src/lib.rs"], "depends_on": [],
                "acceptance_scenarios": sc, "revision_count": 0
            }))?);
    }
    let rendered = render_anonymized_acceptance_scenarios(&snap).ok_or("missing scenarios")?;
    assert_eq!(
        rendered,
        "## Acceptance scenarios to audit\n- returns X-Command-Id header\n- rejects malformed payload\n"
    );
    let (packet, facts) = (sample_packet(), JudgeBriefFacts::default());
    let batches = packet.batches(1024);
    let brief = compose_blind_judge_brief_with_facts(
        "Ship API",
        &snap,
        &facts,
        &packet,
        &batches[0],
        1,
        1,
        None,
    );
    assert!(brief.contains(&rendered) && brief.contains("cross-file callers and imports"));
    for req in "run_command|bash|immediately aborts the turn|read_file|search_export|list_export_files|Glob|Grep".split('|') {
        assert!(brief.contains(req), "brief missing {req}");
    }
    for forbidden in [
        "secret-alpha",
        "Secret Alpha Title",
        "secret-beta",
        "Secret Beta Title",
        "cancelled-t",
        "Cancelled Title",
        "cancelled scenario",
        "### `",
    ] {
        assert!(!brief.contains(forbidden), "brief leaked {forbidden}");
    }
    Ok(())
}

// Tests for `crate::wiring_check` live here to keep `wiring_check.rs` within the 500-LOC cap
// without adding files outside this ticket's `owned_paths`.
async fn git_ok(r: &std::path::Path, a: &[&str]) -> Result<String, Box<dyn std::error::Error>> {
    let out = crate::wiring_check::run_git(r, a).await.ok_or("git")?;
    assert!(out.status.success(), "{a:?}");
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

#[test]
fn wiring_check_extract_sym_matches_rust_and_ts_patterns() {
    use crate::wiring_check::{Lang, extract_sym};

    let cases = [
        (
            Lang::Rs,
            "pub async fn sync_now() {}",
            Some(("rust_fn", "sync_now")),
        ),
        (
            Lang::Rs,
            "pub unsafe extern \"C\" fn abi_call() {}",
            Some(("rust_fn", "abi_call")),
        ),
        (
            Lang::Rs,
            "pub const unsafe fn cu_fn() {}",
            Some(("rust_fn", "cu_fn")),
        ),
        (Lang::Rs, "#[inline] pub struct W;", None),
        (Lang::Rs, "pub enum E { A }", None),
        (Lang::Rs, "pub trait T {}", None),
        (Lang::Rs, "pub type Alias = u8;", None),
        (Lang::Rs, "pub const LIMIT: usize = 3;", None),
        (Lang::Rs, "pub static mut C: u8 = 0;", None),
        (Lang::Rs, "pub(crate) fn i() {}", None),
        (Lang::Rs, "pub(super) struct P;", None),
        (Lang::Rs, "pub(in crate::a) enum E {}", None),
        (Lang::Rs, "pub use foo::Bar;", None),
        (
            Lang::Ts,
            "export default function D() {}",
            Some(("ts_export", "D")),
        ),
        (
            Lang::Ts,
            "export function* gen() {}",
            Some(("ts_export", "gen")),
        ),
        (
            Lang::Ts,
            "export const API_URL = \"/\";",
            Some(("ts_export", "API_URL")),
        ),
        (
            Lang::Ts,
            "export const enumValue = 1;",
            Some(("ts_export", "enumValue")),
        ),
        (Lang::Ts, "export const enum F { A }", None),
        (Lang::Ts, "export class C {}", None),
        (Lang::Ts, "export interface I {}", None),
        (Lang::Ts, "export type T = string;", None),
        (Lang::Ts, "export enum E { A }", None),
        (Lang::Ts, "export let x = 1;", None),
        (Lang::Ts, "export var y = 1;", None),
        (Lang::Ts, "export { foo };", None),
    ];
    for (lang, src, exp) in cases {
        assert_eq!(
            extract_sym(lang, src),
            exp.map(|(k, n)| (k, n.to_owned())),
            "{src}"
        );
    }
}

#[test]
fn wiring_check_extract_sym_matches_swift_patterns() {
    use crate::wiring_check::{Lang, extract_sym};

    let cases = [
        (
            "public struct SettingsView: View {}",
            Some(("swift_view", "SettingsView")),
        ),
        ("public struct View {}", None),
        ("public struct HelperModel {}", None),
        (
            "@MainActor public final class ProfileViewModel {}",
            Some(("swift_vm", "ProfileViewModel")),
        ),
        (
            "public class AuthViewModel {}",
            Some(("swift_vm", "AuthViewModel")),
        ),
        ("public class ViewModel {}", None),
        ("@MainActor public final class A {}", None),
        (
            "public var onDismiss: (() -> Void)?",
            Some(("swift_callback", "onDismiss")),
        ),
        (
            "public private(set) var onSelect: (Int) -> Void",
            Some(("swift_callback", "onSelect")),
        ),
        ("public var title: String = \"\"", None),
        ("public var online: Bool = false", None),
        ("public var on: Bool = false", None),
        ("public let onTap: (() -> Void)?", None),
        ("public let id: Int = 0", None),
        ("public enum State { case idle }", None),
        ("public protocol Serving {}", None),
        ("public actor Store {}", None),
        ("public typealias ID = String", None),
        ("public class func sh() {}", Some(("swift_func", "sh"))),
        ("open func ov() {}", Some(("swift_func", "ov"))),
        ("private func hidden() {}", None),
    ];
    for (src, exp) in cases {
        assert_eq!(
            extract_sym(Lang::Sw, src),
            exp.map(|(k, n)| (k, n.to_owned())),
            "{src}"
        );
    }
}

#[test]
fn wiring_check_extracts_filters_dedups_and_formats() {
    use crate::wiring_check::{
        Lang, UnusedPublicSymbol as Sym, clean_src, extract_diff_symbols, format_wiring_audit,
        is_test_path,
    };

    let mk = |s: &str, l| Sym {
        file: "src/a.rs".into(),
        line: l,
        kind: "rust_fn",
        symbol: s.into(),
    };
    let diff = "diff --git a/src/a.rs b/src/a.rs\n+++ b/src/a.rs\n@@ -0,0 +1,4 @@\n+pub fn new() {}\n+pub fn orphan() {}\n+pub fn orphan() {}\n+pub(crate) fn p() {}\ndiff --git a/src/a_tests.rs b/src/a_tests.rs\n+++ b/src/a_tests.rs\n@@ -0,0 +1 @@\n+pub fn t() {}\ndiff --git a/Generated/G.swift b/Generated/G.swift\n+++ b/Generated/G.swift\n@@ -0,0 +1 @@\n+public func g() {}\n";
    assert_eq!(extract_diff_symbols(diff, &[]), vec![mk("orphan", 2)]);
    assert!(is_test_path("ios/VortaTests/F.swift"));
    assert!(is_test_path("a.test.tsx"));
    assert!(!is_test_path("src/contest/r.rs"));
    let (clean, _) = clean_src(
        "pub fn live() {}\n#[cfg(test)]\nmod t { pub fn h() { dead(); } }\npub fn ok() {}\n",
        Some(Lang::Rs),
    );
    assert!(clean.contains("live") && clean.contains("ok"));
    assert!(!clean.contains("dead") && !clean.contains("h()"));
    assert_eq!(format_wiring_audit(&[], 10), None);
    assert_eq!(format_wiring_audit(&[mk("a", 1)], 0), None);
    let md = format_wiring_audit(&[mk("a", 1), mk("b", 2), mk("c", 3)], 2).unwrap_or_default();
    assert!(md.contains("## Mechanical Wiring Audit"));
    assert!(md.contains("`a`") && md.contains("`b`") && !md.contains("`c`"));
    assert!(md.contains("1 more omitted"));
}

#[tokio::test]
async fn wiring_check_scans_commits_on_non_checked_out_branch()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::wiring_check::{UnusedPublicSymbol as Sym, scan_unwired_public_symbols};

    let dir = tempfile::tempdir()?;
    let r = dir.path();
    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "t@e.com"],
        &["config", "user.name", "t"],
    ] {
        git_ok(r, args).await?;
    }
    std::fs::create_dir_all(r.join("src"))?;
    std::fs::write(r.join("src/lib.rs"), "pub fn base_fn() {}\n")?;
    git_ok(r, &["add", "."]).await?;
    git_ok(r, &["commit", "-m", "base"]).await?;
    let base = git_ok(r, &["rev-parse", "HEAD"]).await?;

    std::fs::write(
        r.join("src/api.rs"),
        "pub fn wired_fn() {}\npub fn orphan_fn() {}\npub(crate) fn priv_fn() {}\n#[cfg(test)]\nmod t { pub fn cfg_fn() {} fn call() { orphan_fn(); } }\n",
    )?;
    std::fs::write(
        r.join("src/caller.rs"),
        "fn call() { crate::api::wired_fn(); }\n#[cfg(test)]\nmod tests { fn t() { crate::api::orphan_fn(); } }\n",
    )?;
    git_ok(r, &["add", "."]).await?;
    git_ok(r, &["commit", "-m", "feat"]).await?;
    let head = git_ok(r, &["rev-parse", "HEAD"]).await?;
    git_ok(r, &["checkout", &base]).await?;

    assert_eq!(
        scan_unwired_public_symbols(r, &base, &head, &[]).await,
        vec![Sym {
            file: "src/api.rs".into(),
            line: 2,
            kind: "rust_fn",
            symbol: "orphan_fn".into(),
        }]
    );
    assert_eq!(
        scan_unwired_public_symbols(r, "badref", &head, &[]).await,
        Vec::new()
    );
    Ok(())
}
