use super::{JudgeBriefFacts, compose_blind_judge_brief_with_facts, extract_run_facts};
use crate::review_input::{ReviewFile, ReviewPacket};
use swarm_core::ids::{CommitSha, MemberName, RepoId, RunId, TreeOid};
use swarm_core::scheduler::RunSnapshot;
use swarm_core::spec_brief::{RunSpecBrief, SpecInvariant};
use swarm_core::types::{BudgetConfig, ModelFamily, Rigour};

fn snapshot() -> Result<RunSnapshot, Box<dyn std::error::Error>> {
    Ok(RunSnapshot::new(
        RepoId::parse("repo")?,
        RunId::parse("run-scope")?,
        Rigour::Standard,
        CommitSha::parse(&"a".repeat(40))?,
        TreeOid::parse(&"b".repeat(40))?,
        vec![ModelFamily::Claude, ModelFamily::OpenAi],
        vec![],
        BudgetConfig::default(),
    )?)
}

fn render(snap: &RunSnapshot, facts: &JudgeBriefFacts, total: usize) -> String {
    let packet = ReviewPacket {
        hand_written: (0..total)
            .map(|i| ReviewFile {
                path: format!("src/lib{i}.rs"),
                added_lines: Some(50),
                deleted_lines: Some(0),
                is_binary: false,
                diff: "+validate();\n".repeat(50),
            })
            .collect(),
        generated: vec![],
    };
    let batches = packet.batches(1024);
    assert_eq!(batches.len(), total);
    compose_blind_judge_brief_with_facts(
        "Ship validation",
        snap,
        facts,
        &packet,
        &batches[0],
        1,
        total,
        None,
    )
}

#[test]
fn blind_constraints_exclude_attribution_and_private_metadata()
-> Result<(), Box<dyn std::error::Error>> {
    let mut snap = snapshot()?;
    snap.tickets.push(serde_json::from_value(serde_json::json!({
        "id":"secret-ticket", "title":"Hidden title", "goal":"board transcript",
        "state":"merged", "owned_paths":["src/lib.rs"], "depends_on":[],
        "acceptance_scenarios":["Reject invalid input"], "revision_count":0
    }))?);
    snap.ticket_builders.insert(
        snap.tickets[0].id.clone(),
        MemberName::parse("builder-private")?,
    );
    snap.spec_brief = Some(RunSpecBrief {
        invariants: vec![SpecInvariant {
            id: "secret-ticket".into(),
            rule: "  Validate before saving  ".into(),
            source: "builder-private via Anthropic Claude opus-private".into(),
        }],
        non_goals: vec![" No schema migration ".into()],
        ..RunSpecBrief::default()
    });
    let facts = JudgeBriefFacts {
        frozen_paths: vec![" schema/v1 ".into()],
        ..extract_run_facts(&snap, None)
    };
    let text = render(&snap, &facts, 1);
    for expected in [
        "- Reject invalid input",
        "## Run invariants\n- Validate before saving\n",
        "## Non-goals (out of scope)\n- No schema migration\n",
        "## Frozen paths (must remain unchanged)\n- schema/v1\n",
    ] {
        assert!(text.contains(expected), "missing {expected}");
    }
    for secret in [
        "secret-ticket",
        "hidden title",
        "board transcript",
        "builder-private",
        "anthropic",
        "opus-private",
        "claude",
        "openai",
    ] {
        assert!(
            !text.to_ascii_lowercase().contains(secret),
            "leaked {secret}"
        );
    }
    Ok(())
}

#[test]
fn blank_constraints_are_omitted_and_frozen_paths_need_no_spec()
-> Result<(), Box<dyn std::error::Error>> {
    let mut snap = snapshot()?;
    let mut facts = JudgeBriefFacts::default();
    let plain = render(&snap, &facts, 1);
    for absent in [
        "Run invariants",
        "Non-goals",
        "Frozen paths",
        "scope overrides",
        "Re-verification scope",
    ] {
        assert!(!plain.contains(absent));
    }
    facts.frozen_paths.push("contracts/".into());
    assert!(render(&snap, &facts, 1).contains("- contracts/"));
    facts.frozen_paths = vec![" ".into()];
    snap.spec_brief = Some(RunSpecBrief {
        invariants: vec![SpecInvariant {
            id: "INV".into(),
            rule: " ".into(),
            source: "private".into(),
        }],
        non_goals: vec!["\t".into()],
        ..RunSpecBrief::default()
    });
    assert_eq!(render(&snap, &facts, 1), plain);
    Ok(())
}

#[test]
fn batch_limits_coverage_without_excluding_cross_file_defects()
-> Result<(), Box<dyn std::error::Error>> {
    let text = render(&snapshot()?, &JudgeBriefFacts::default(), 2);
    assert!(text.contains("batch 1 of 2 covering: `src/lib0.rs`"));
    assert!(text.contains("scope overrides blanket checks"));
    assert!(text.contains("unchanged file caused by an assigned change counts"));
    assert!(text.contains("Report it against the assigned file in `file_path`"));
    assert!(text.contains("is forbidden and immediately aborts the turn"));
    Ok(())
}
