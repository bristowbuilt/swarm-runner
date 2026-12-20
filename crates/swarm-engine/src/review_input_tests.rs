use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

use swarm_core::ids::{CommitSha, RepoId, RunId, TreeOid};
use swarm_core::scheduler::RunSnapshot;
use swarm_core::types::{BudgetConfig, ModelFamily, Rigour};

use super::{
    DiffBatch, DiffChunk, MAX_REVIEW_BATCH_BYTES, ReviewFile, ReviewPacket, batch_coverage,
    strip_line_col_suffix,
};
use crate::council_brief::{JudgeBriefFacts, compose_blind_judge_brief_with_facts};
use crate::review_batches::{format_diff_review_batch_prompt, multi_batch_reply_reminder};
use crate::review_generated::{OVERSIZED_JSON_BLOB_BYTES, classify_oversized_json_blob};

type R<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn git(dir: &Path, args: &[&str]) -> R<String> {
    let out = Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .stdin(Stdio::null())
        .output()?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned().into());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn commit_files(dir: &Path, files: &[(&str, String)], msg: &str) -> R<String> {
    for (rel, body) in files {
        let full = dir.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(full, body)?;
    }
    git(dir, &["add", "-A"])?;
    git(dir, &["commit", "-q", "-m", msg])?;
    git(dir, &["rev-parse", "HEAD"])
}

fn packet_with(paths: &[&str]) -> ReviewPacket {
    ReviewPacket {
        hand_written: paths
            .iter()
            .map(|p| ReviewFile {
                path: (*p).to_owned(),
                added_lines: Some(1),
                deleted_lines: Some(0),
                is_binary: false,
                diff: format!("diff --git a/{p} b/{p}\n+fn f() {{}}\n"),
            })
            .collect(),
        generated: Vec::new(),
    }
}

fn sample_snap() -> R<RunSnapshot> {
    Ok(RunSnapshot::new(
        RepoId::parse("repo")?,
        RunId::parse("run-batch")?,
        Rigour::Standard,
        CommitSha::parse(&"a".repeat(40))?,
        TreeOid::parse(&"b".repeat(40))?,
        vec![ModelFamily::Claude, ModelFamily::OpenAi],
        Vec::new(),
        BudgetConfig::default(),
    )?)
}

#[test]
fn strip_line_col_suffix_handles_numeric_and_non_numeric_paths() {
    assert_eq!(strip_line_col_suffix("src/foo.rs:42"), "src/foo.rs");
    assert_eq!(strip_line_col_suffix("src/foo.rs:42:10"), "src/foo.rs");
    assert_eq!(
        strip_line_col_suffix("  ./src/foo.rs:7:3  "),
        "./src/foo.rs"
    );
    assert_eq!(strip_line_col_suffix("src/foo.rs"), "src/foo.rs");
    assert_eq!(strip_line_col_suffix("src/foo:bar.rs"), "src/foo:bar.rs");
    assert_eq!(strip_line_col_suffix("src/foo.rs:abc"), "src/foo.rs:abc");
    assert_eq!(strip_line_col_suffix("src/foo.rs:"), "src/foo.rs:");
    assert_eq!(strip_line_col_suffix("dir:42/foo.rs"), "dir:42/foo.rs");
    assert_eq!(strip_line_col_suffix("src/foo:bar:99"), "src/foo:bar");
    assert_eq!(strip_line_col_suffix(":42"), ":42");
}

#[test]
fn prioritize_paths_strips_line_and_col_suffixes_and_preserves_order() {
    let mut packet = packet_with(&[
        "src/a.rs",
        "src/b.rs",
        "src/c.rs",
        "src/d:colon.rs",
        "src/e.rs",
    ]);
    packet.prioritize_paths(&[
        "src/c.rs:42".to_owned(),
        "./src/e.rs:10:4".to_owned(),
        "src/d:colon.rs".to_owned(),
    ]);
    assert_eq!(
        packet.review_paths(),
        vec![
            "src/c.rs",
            "src/d:colon.rs",
            "src/e.rs",
            "src/a.rs",
            "src/b.rs"
        ]
    );
}

#[test]
fn prioritize_paths_ignores_unmatched_non_numeric_suffixes_and_empty_priority() {
    let mut packet = packet_with(&["src/a.rs", "src/b.rs"]);
    packet.prioritize_paths(&["src/b.rs:notanumber".to_owned(), ":42".to_owned()]);
    assert_eq!(packet.review_paths(), vec!["src/a.rs", "src/b.rs"]);

    packet.prioritize_paths(&[]);
    assert_eq!(packet.review_paths(), vec!["src/a.rs", "src/b.rs"]);
}

#[test]
fn oversized_json_classifier_respects_threshold_and_never_hides_source_or_swarm_files() {
    let over = OVERSIZED_JSON_BLOB_BYTES + 1;
    let reason = classify_oversized_json_blob("openapi/vorta-openapi.json", over);
    assert!(
        reason
            .as_deref()
            .is_some_and(|r| r.contains("oversized JSON data blob")),
        "expected oversized JSON reason, got {reason:?}"
    );
    assert!(classify_oversized_json_blob("DATA/SPEC.JSON", over).is_some());
    assert_eq!(
        classify_oversized_json_blob("openapi/vorta-openapi.json", OVERSIZED_JSON_BLOB_BYTES),
        None
    );
    assert_eq!(
        classify_oversized_json_blob("config/small.json", 4096),
        None
    );

    let never_collapsed = [
        "src/lib.rs",
        "ios/Sources/App.swift",
        "ui/src/index.ts",
        "ui/src/App.tsx",
        "scripts/check.py",
        "cmd/server/main.go",
        "migrations/001.sql",
        "Cargo.toml",
        "README.md",
        ".swarm/state.json",
        ".swarm/nested/config.json",
        ".swarm.toml",
        ".gitattributes",
    ];
    for path in never_collapsed {
        assert_eq!(
            classify_oversized_json_blob(path, 1024 * 1024),
            None,
            "{path} must never be collapsed"
        );
    }
}

#[tokio::test]
async fn review_packet_collapses_oversized_json_and_preserves_small_json_and_coverage() -> R {
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path();
    git(repo, &["init", "-q", "-b", "main"])?;
    let base = commit_files(repo, &[("README.md", "# base\n".to_owned())], "base")?;

    let mut big_json = String::from("{\n");
    for i in 0..4500 {
        let _ = writeln!(
            big_json,
            "  \"endpoint_{i:04}\": \"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\","
        );
    }
    big_json.push_str("  \"done\": true\n}\n");
    assert!(big_json.len() > OVERSIZED_JSON_BLOB_BYTES);

    let head = commit_files(
        repo,
        &[
            ("openapi/vorta-openapi.json", big_json),
            ("config/small.json", "{\n  \"ok\": true\n}\n".to_owned()),
            ("src/lib.rs", "pub fn ok() -> bool { true }\n".to_owned()),
        ],
        "add openapi and source",
    )?;

    let packet = ReviewPacket::build(repo, &base, &base, &head, &[]).await?;
    assert_eq!(
        packet.review_paths(),
        vec!["config/small.json", "src/lib.rs"]
    );
    assert_eq!(packet.generated_paths(), vec!["openapi/vorta-openapi.json"]);
    assert!(
        packet.generated[0]
            .reason
            .contains("oversized JSON data blob")
    );

    let manifest = packet.format_manifest();
    assert!(manifest.contains("openapi/vorta-openapi.json"));
    assert!(manifest.contains("oversized JSON data blob"));
    assert!(manifest.contains("config/small.json"));
    assert!(manifest.contains("src/lib.rs"));

    let batches = packet.batches(MAX_REVIEW_BATCH_BYTES);
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0].files, vec!["config/small.json", "src/lib.rs"]);

    let delivered: BTreeSet<String> = batches[0].completed_paths().into_iter().collect();
    let shown: BTreeSet<String> = batches[0].shown_paths().into_iter().collect();
    let cov = batch_coverage(
        &packet.review_paths(),
        &delivered,
        &shown,
        &packet.generated_paths(),
        &["config/small.json".to_owned(), "src/lib.rs".to_owned()],
    );
    assert_eq!(cov.unreviewed_files(), Vec::<String>::new());
    assert_eq!(cov.generated_files, vec!["openapi/vorta-openapi.json"]);
    Ok(())
}

#[tokio::test]
async fn review_packet_never_collapses_oversized_source_or_swarm_json() -> R {
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path();
    git(repo, &["init", "-q", "-b", "main"])?;
    let base = commit_files(repo, &[("README.md", "# base\n".to_owned())], "base")?;

    let big_rs = "pub fn f() -> u64 { 1234567890 }\n".repeat(9000);
    let big_swarm_json = format!("{{\"k\":\"{}\"}}\n", "a".repeat(OVERSIZED_JSON_BLOB_BYTES));
    assert!(big_rs.len() > OVERSIZED_JSON_BLOB_BYTES);
    assert!(big_swarm_json.len() > OVERSIZED_JSON_BLOB_BYTES);

    let head = commit_files(
        repo,
        &[
            ("src/big.rs", big_rs),
            (".swarm/state.json", big_swarm_json),
        ],
        "add large hand-written files",
    )?;

    let packet = ReviewPacket::build(repo, &base, &base, &head, &[]).await?;
    assert_eq!(packet.generated_paths(), Vec::<String>::new());
    assert_eq!(
        packet.review_paths(),
        vec![".swarm/state.json", "src/big.rs"]
    );
    assert!(packet.batches(MAX_REVIEW_BATCH_BYTES).len() > 1);
    Ok(())
}

#[test]
fn multi_batch_json_reply_reminder_emits_only_for_multi_batch_or_partial_chunk() {
    let single_batch = DiffBatch {
        files: vec!["src/a.rs".to_owned()],
        chunks: vec![DiffChunk {
            path: "src/a.rs".to_owned(),
            part: None,
            diff: "diff --git a/src/a.rs b/src/a.rs\n+pub fn a() {}\n".to_owned(),
        }],
    };
    let partial_chunk_batch = DiffBatch {
        files: vec!["src/big.rs".to_owned()],
        chunks: vec![DiffChunk {
            path: "src/big.rs".to_owned(),
            part: Some((1, 3)),
            diff: "diff --git a/src/big.rs b/src/big.rs\n+pub fn b() {}\n".to_owned(),
        }],
    };
    let final_chunk_batch = DiffBatch {
        files: vec!["src/big.rs".to_owned()],
        chunks: vec![DiffChunk {
            path: "src/big.rs".to_owned(),
            part: Some((3, 3)),
            diff: "diff --git a/src/big.rs b/src/big.rs\n+pub fn c() {}\n".to_owned(),
        }],
    };

    assert_eq!(multi_batch_reply_reminder(&single_batch, 1, 1), "");
    assert_eq!(multi_batch_reply_reminder(&final_chunk_batch, 1, 1), "");

    let multi_rem = multi_batch_reply_reminder(&single_batch, 2, 6);
    assert!(multi_rem.contains("batch 2 of 6"));
    assert!(multi_rem.contains("exact required JSON reply contract"));
    assert!(multi_rem.contains("Ready for batch 2 of 6."));

    let partial_rem = multi_batch_reply_reminder(&partial_chunk_batch, 1, 1);
    assert!(partial_rem.contains("this partial diff batch"));
    assert!(partial_rem.contains("exact required JSON reply contract"));
    assert!(partial_rem.contains("Ready for batch 2 of 6."));

    let packet = packet_with(&["src/a.rs"]);
    let manifest = packet.format_manifest();
    let dr_single = format_diff_review_batch_prompt(
        "Ticket prompt",
        "abc123",
        &manifest,
        &single_batch,
        1,
        1,
        None,
    );
    assert!(!dr_single.contains("IMPORTANT ("));

    let dr_multi = format_diff_review_batch_prompt(
        "Ticket prompt",
        "abc123",
        &manifest,
        &single_batch,
        1,
        6,
        None,
    );
    assert!(dr_multi.contains("IMPORTANT (batch 1 of 6)"));
    assert!(dr_multi.contains("Ready for batch 2 of 6."));

    let dr_followup_partial = format_diff_review_batch_prompt(
        "Ticket prompt",
        "abc123",
        &manifest,
        &partial_chunk_batch,
        1,
        1,
        Some(&["src/big.rs".to_owned()]),
    );
    assert!(dr_followup_partial.contains("IMPORTANT (this partial diff batch)"));
}

#[test]
fn blind_judge_brief_emits_multi_batch_json_reply_reminder() -> R {
    let single_batch = DiffBatch {
        files: vec!["src/a.rs".to_owned()],
        chunks: vec![DiffChunk {
            path: "src/a.rs".to_owned(),
            part: None,
            diff: "diff --git a/src/a.rs b/src/a.rs\n+pub fn a() {}\n".to_owned(),
        }],
    };
    let partial_chunk_batch = DiffBatch {
        files: vec!["src/big.rs".to_owned()],
        chunks: vec![DiffChunk {
            path: "src/big.rs".to_owned(),
            part: Some((1, 3)),
            diff: "diff --git a/src/big.rs b/src/big.rs\n+pub fn b() {}\n".to_owned(),
        }],
    };
    let packet = packet_with(&["src/a.rs"]);
    let snap = sample_snap()?;
    let facts = JudgeBriefFacts::default();
    let bj_single = compose_blind_judge_brief_with_facts(
        "Ship goal",
        &snap,
        &facts,
        &packet,
        &single_batch,
        1,
        1,
        None,
    );
    assert!(!bj_single.contains("IMPORTANT ("));

    let bj_multi = compose_blind_judge_brief_with_facts(
        "Ship goal",
        &snap,
        &facts,
        &packet,
        &single_batch,
        2,
        6,
        None,
    );
    assert!(bj_multi.contains("IMPORTANT (batch 2 of 6)"));
    assert!(bj_multi.contains("exact required JSON reply contract"));
    assert!(bj_multi.contains("Ready for batch 2 of 6."));

    let bj_partial = compose_blind_judge_brief_with_facts(
        "Ship goal",
        &snap,
        &facts,
        &packet,
        &partial_chunk_batch,
        1,
        1,
        None,
    );
    assert!(bj_partial.contains("IMPORTANT (this partial diff batch)"));
    Ok(())
}
