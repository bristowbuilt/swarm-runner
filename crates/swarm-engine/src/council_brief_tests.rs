use swarm_core::ids::{CommitSha, RepoId, RunId, TreeOid};
use swarm_core::scheduler::RunSnapshot;
use swarm_core::types::{BudgetConfig, ModelFamily, Rigour};

use super::{
    JudgeBriefFacts, OVERRIDE_REASON_BYTES, compose_blind_judge_brief_with_facts,
    final_check_lines, run_fact_lines,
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
