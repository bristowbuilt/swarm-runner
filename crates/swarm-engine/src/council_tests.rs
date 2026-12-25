use std::collections::{BTreeMap, BTreeSet};

use swarm_core::council::{
    AuditVerdict, CouncilFinding, CouncilScopeDisposition as Scope, FindingSeverity,
};
use swarm_core::ids::MemberName;
use swarm_core::types::ModelFamily;

use super::council_audit::{collect_audit, resolve_audit_verdicts};
use super::describe;
use crate::prompts::{AuditItem, AuditReply};

fn item(id: u64, verdict: AuditVerdict, dup: Option<u64>, note: Option<&str>) -> AuditItem {
    AuditItem {
        finding_id: id,
        verdict,
        note: note.map(ToOwned::to_owned),
        duplicate_of: dup,
    }
}

fn map(items: impl IntoIterator<Item = AuditItem>) -> BTreeMap<u64, AuditItem> {
    items.into_iter().map(|i| (i.finding_id, i)).collect()
}

#[test]
fn deduplicates_valid_and_chained_duplicates_preserving_notes() {
    use AuditVerdict::{Confirmed, Duplicate, FalsePositive};
    let verdicts = map([
        item(1, Confirmed, None, Some("root cause")),
        item(2, Confirmed, Some(1), Some("same branch")),
        item(3, Duplicate, Some(2), None),
        item(4, FalsePositive, Some(3), Some("   ")),
        item(5, Duplicate, Some(10), Some("prior batch")),
    ]);
    assert_eq!(
        resolve_audit_verdicts(
            &[1, 2, 3, 4, 5],
            &BTreeSet::new(),
            &BTreeSet::from([10]),
            &verdicts
        ),
        Ok(vec![
            (1, Confirmed, Some("root cause".into())),
            (
                2,
                Duplicate,
                Some("duplicate of finding #1; same branch".into())
            ),
            (3, Duplicate, Some("duplicate of finding #1".into())),
            (4, Duplicate, Some("duplicate of finding #1".into())),
            (
                5,
                Duplicate,
                Some("duplicate of finding #10; prior batch".into())
            ),
        ])
    );
}

#[test]
fn cycles_missing_and_non_confirmed_targets_never_drop_findings() {
    use AuditVerdict::{Confirmed, Duplicate, FalsePositive, OutOfScope};
    let verdicts = map([
        item(1, Duplicate, Some(1), None),
        item(2, Duplicate, Some(3), None),
        item(3, Confirmed, Some(2), None),
        item(4, FalsePositive, Some(2), None),
        item(5, Duplicate, Some(99), None),
        item(6, FalsePositive, None, None),
        item(7, Duplicate, Some(6), None),
        item(8, OutOfScope, None, None),
        item(9, Duplicate, Some(8), None),
        item(10, Duplicate, None, None),
        item(11, Duplicate, Some(12), None),
        item(99, Confirmed, None, None), // outside this round
    ]);
    let ids = (1..=12).collect::<Vec<_>>();
    assert_eq!(
        resolve_audit_verdicts(&ids, &BTreeSet::new(), &BTreeSet::new(), &verdicts),
        Err(vec![1, 2, 3, 4, 5, 7, 9, 10, 11, 12])
    );
}

fn expected_pair() -> Vec<(u64, AuditVerdict, Option<String>)> {
    vec![
        (1, AuditVerdict::Confirmed, None),
        (
            2,
            AuditVerdict::Duplicate,
            Some("duplicate of finding #1".into()),
        ),
    ]
}

fn audit_fixture(id: u64) -> Result<CouncilFinding, Box<dyn std::error::Error>> {
    Ok(CouncilFinding {
        id,
        judge_member: MemberName::parse("judge-secret")?,
        judge_family: ModelFamily::Claude,
        severity: FindingSeverity::P1,
        file_path: "a.rs".into(),
        summary: format!("issue {id}"),
        auditor: None,
        audit_verdict: None,
        audit_note: None,
    })
}

#[tokio::test]
async fn later_batches_see_anonymous_confirmed_candidates() -> Result<(), Box<dyn std::error::Error>>
{
    use AuditVerdict::{Confirmed, Duplicate};
    let round = [audit_fixture(1)?, audit_fixture(2)?];
    let result = collect_audit(
        &[1, 2],
        &round,
        &BTreeSet::new(),
        &BTreeSet::new(),
        2,
        |idx, text| async move {
            let entry = if idx == 0 {
                item(1, Confirmed, None, None)
            } else {
                let (pending, references) = text
                    .split_once("Confirmed canonical candidates")
                    .ok_or_else(|| super::EngineError::InvalidInput(text.clone()))?;
                assert!(pending.contains("issue 2") && !pending.contains("issue 1"));
                assert!(references.contains("finding 1 [P1] `a.rs`: issue 1"));
                assert!(!text.contains("judge-secret") && !text.contains("Claude"));
                item(2, Duplicate, Some(1), None)
            };
            Ok(Some(AuditReply {
                verdicts: vec![entry],
            }))
        },
    )
    .await?;
    assert_eq!(result.ok_or("missing verdicts")?, expected_pair());
    Ok(())
}

#[tokio::test]
async fn prose_duplicate_requires_structured_correction() -> Result<(), Box<dyn std::error::Error>>
{
    use AuditVerdict::{Confirmed, Duplicate};
    let mut attempts = 0;
    let result = collect_audit(
        &[1, 2],
        &[audit_fixture(1)?, audit_fixture(2)?],
        &BTreeSet::new(),
        &BTreeSet::new(),
        1,
        |_, text| {
            attempts += 1;
            let verdicts = if attempts == 1 {
                vec![
                    item(1, Confirmed, None, None),
                    item(2, Confirmed, None, Some("Duplicate of finding #1")),
                ]
            } else {
                assert!(text.contains("Correction") && text.contains("issue 2"));
                vec![item(2, Duplicate, Some(1), None)]
            };
            std::future::ready(Ok(Some(AuditReply { verdicts })))
        },
    )
    .await?;
    assert_eq!(attempts, 2);
    assert_eq!(result.ok_or("missing verdicts")?, expected_pair());
    Ok(())
}

#[test]
fn describe_includes_only_non_empty_audit_notes() -> Result<(), Box<dyn std::error::Error>> {
    let mut f1 = audit_fixture(1)?;
    f1.audit_note = Some("  line 42  ".into());
    let mut f2 = audit_fixture(2)?;
    f2.audit_note = Some("   ".into());
    let f3 = audit_fixture(3)?;
    let text = describe(&[&f1, &f2, &f3]);
    assert!(text.contains("- finding 1 [P1] `a.rs`: issue 1 (audit note: line 42)\n"));
    assert!(text.contains("- finding 2 [P1] `a.rs`: issue 2\n"));
    assert!(text.contains("- finding 3 [P1] `a.rs`: issue 3\n"));
    assert_eq!(text.matches("audit note:").count(), 1);
    Ok(())
}

#[test]
fn trace_audit_brief_includes_anonymized_scenarios_invariants_non_goals_and_baseline()
-> Result<(), Box<dyn std::error::Error>> {
    use swarm_core::baseline::{BaselineFailure, BaselineState, FailureSignature};
    use swarm_core::gates::ProofKind;
    use swarm_core::ids::{CommitSha, RepoId, RunId, TicketId, TreeOid};
    use swarm_core::scheduler::RunSnapshot;
    use swarm_core::spec_brief::{RunSpecBrief, SpecInvariant};
    use swarm_core::ticket::{Ticket, TicketState};
    use swarm_core::types::{BudgetConfig, Rigour};

    let mut snap = RunSnapshot::new(
        RepoId::parse("repo-1")?,
        RunId::parse("run-audit-1")?,
        Rigour::Standard,
        CommitSha::parse(&"a".repeat(40))?,
        TreeOid::parse(&"b".repeat(40))?,
        vec![ModelFamily::Claude],
        vec![],
        BudgetConfig::default(),
    )?;
    snap.tickets.push(Ticket {
        id: TicketId::parse("fix-secret-bug")?,
        title: "Secret Fix Ticket Title".to_owned(),
        goal: "internal".to_owned(),
        state: TicketState::Merged,
        owned_paths: vec!["src/a.rs".to_owned()],
        depends_on: vec![],
        acceptance_scenarios: vec!["POST /x returns X-Command-Id".to_owned()],
        covers_requirements: vec![],
        must_haves: vec![],
        reference_files: vec![],
        wiring: vec![],
        handoff_summary: None,
        base_sha: None,
        head_sha: None,
        merged_sha: None,
        revision_count: 0,
    });
    snap.spec_brief = Some(RunSpecBrief {
        requirements: vec![],
        invariants: vec![SpecInvariant {
            id: "INV-1".to_owned(),
            rule: "Never skip receipt idempotency".to_owned(),
            source: "docs/CONTRACT.md".to_owned(),
        }],
        existing_patterns: vec![],
        non_goals: vec!["No /metrics histogram".to_owned()],
    });
    snap.baseline = BaselineState::Proceeded {
        failures: vec![BaselineFailure {
            step: "proof-1".to_owned(),
            signature: FailureSignature {
                kind: ProofKind::FullCheck,
                failed_commands: vec!["swift".to_owned()],
                failed_stages: vec![],
                failed_tests: vec!["swift_jig".to_owned()],
                output_lines: vec![],
                truncated: false,
                unparsed: false,
            },
            summary: "swift_jig timed out on base".to_owned(),
            output_excerpt: None,
        }],
    };
    let text = crate::council_audit_brief::format_trace_audit_brief(
        "Ship receipts",
        &snap,
        "original",
        "base1",
        Scope::Scoped,
        "head1",
        "manifest",
        "",
        "diff",
        "findings",
    );
    assert!(text.contains("- POST /x returns X-Command-Id"));
    assert!(!text.contains("fix-secret-bug"));
    assert!(!text.contains("Secret Fix Ticket Title"));
    assert!(text.contains("[INV-1] Never skip receipt idempotency"));
    assert!(text.contains("receipt idempotency (source: docs/CONTRACT.md)"));
    assert!(text.contains("Original run base SHA: original"));
    assert!(text.contains("Unified diff (base1..head1)"));
    assert!(text.contains("Scoped post-fix re-verification"));
    assert!(text.contains("- No /metrics histogram"));
    assert!(text.contains("- swift_jig timed out on base"));
    Ok(())
}

#[test]
fn pending_audit_and_blocking_confirmed_helpers_filter_accurately()
-> Result<(), Box<dyn std::error::Error>> {
    use swarm_core::council::CouncilRound;
    use swarm_core::ids::{CommitSha, TreeOid};

    let judge = MemberName::parse("judge-1-1")?;
    let mut f1 = audit_fixture(1)?;
    f1.audit_verdict = Some(AuditVerdict::Confirmed);
    let mut f2 = audit_fixture(2)?;
    f2.severity = FindingSeverity::P2;
    f2.audit_verdict = Some(AuditVerdict::Confirmed);
    let mut f3 = audit_fixture(3)?;
    f3.severity = FindingSeverity::P0;
    let pending =
        crate::council_audit_brief::pending_audit_findings(&[&f1, &f2, &f3], &BTreeSet::from([1]));
    assert_eq!(pending.iter().map(|f| f.id).collect::<Vec<_>>(), vec![2, 3]);

    let mut round = CouncilRound::new(
        "council-1".to_owned(),
        CommitSha::parse(&"a".repeat(40))?,
        TreeOid::parse(&"b".repeat(40))?,
        0,
        1,
        vec![(judge, ModelFamily::Claude)],
        true,
    )?;
    round.findings = vec![f1, f2, f3];
    let blocking = crate::council_audit_brief::blocking_confirmed_ids(&round);
    assert_eq!(blocking, BTreeSet::from([1]));
    Ok(())
}

async fn git_cmd(
    repo: &std::path::Path,
    args: &[&str],
) -> Result<String, Box<dyn std::error::Error>> {
    let out = swarm_sandbox::platform::command_with_path("git")
        .args(args)
        .current_dir(repo)
        .output()
        .await?;
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

#[tokio::test]
async fn resolve_council_diff_base_scopes_valid_ancestor_and_falls_back_on_missing_same_or_unrelated_sha()
-> Result<(), Box<dyn std::error::Error>> {
    use swarm_core::council::CouncilRound;
    use swarm_core::ids::{CommitSha, TreeOid};

    let dir = tempfile::tempdir()?;
    let repo = dir.path();
    let commit = |file: &str, body: &str, msg: &str| {
        let repo = repo.to_path_buf();
        let (file, body, msg) = (file.to_owned(), body.to_owned(), msg.to_owned());
        async move {
            std::fs::write(repo.join(&file), &body)?;
            git_cmd(&repo, &["add", "."]).await?;
            git_cmd(&repo, &["commit", "-q", "-m", &msg]).await?;
            Ok::<_, Box<dyn std::error::Error>>(CommitSha::parse(
                &git_cmd(&repo, &["rev-parse", "HEAD"]).await?,
            )?)
        }
    };
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "user.email", "t@e.com"],
        &["config", "user.name", "t"],
        &["config", "core.autocrlf", "false"],
        &["config", "core.eol", "lf"],
        &["config", "commit.gpgsign", "false"],
    ] {
        git_cmd(repo, args).await?;
    }
    let base_sha = commit("a.txt", "base\n", "base").await?;
    let h1 = commit("a.txt", "c1\n", "c1").await?;
    let h2 = commit("b.txt", "fix\n", "fix").await?;
    git_cmd(repo, &["checkout", "-q", "--orphan", "other"]).await?;
    let orphan = commit("orphan.txt", "o\n", "orphan").await?;
    git_cmd(repo, &["checkout", "-q", "main"]).await?;

    let missing = CommitSha::parse(&"f".repeat(40))?;
    let mk_round = |fix_round: u32,
                    scope: Option<CommitSha>|
     -> Result<CouncilRound, Box<dyn std::error::Error>> {
        let mut r = CouncilRound::new(
            format!("council-{}", fix_round + 1),
            h2.clone(),
            TreeOid::parse(&"b".repeat(40))?,
            fix_round,
            3,
            vec![(MemberName::parse("judge-1-1")?, ModelFamily::Claude)],
            true,
        )?;
        r.scope_base_sha = scope;
        Ok(r)
    };

    let r0 = mk_round(0, Some(h1.clone()))?;
    let r1 = mk_round(1, Some(h1.clone()))?;
    let r1_none = mk_round(1, None)?;
    let r1_same = mk_round(1, Some(h2.clone()))?;
    let r1_orphan = mk_round(1, Some(orphan))?;
    let r1_missing = mk_round(1, Some(missing))?;

    for (round, prev, expected) in [
        (Some(&r0), Some(&h1), (base_sha.clone(), Scope::InitialFull)),
        (Some(&r1), None, (h1.clone(), Scope::Scoped)),
        (Some(&r1_none), Some(&h1), (h1.clone(), Scope::Scoped)),
        (
            Some(&r1_none),
            None,
            (base_sha.clone(), Scope::FallbackMissingPreviousHead),
        ),
        (
            Some(&r1_same),
            Some(&h2),
            (base_sha.clone(), Scope::FallbackIdenticalHead),
        ),
        (
            Some(&r1_orphan),
            None,
            (base_sha.clone(), Scope::FallbackNonAncestor),
        ),
        (
            Some(&r1_missing),
            None,
            (base_sha.clone(), Scope::FallbackAncestryCheckFailed),
        ),
        (None, Some(&h1), (base_sha.clone(), Scope::InitialFull)),
    ] {
        assert_eq!(
            super::resolve_council_diff_base(repo, &base_sha, round, prev, &h2).await,
            expected
        );
    }
    Ok(())
}

#[test]
fn scoped_reverification_brief_lists_prior_confirmed_findings_and_remains_strictly_blind()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::council_brief::{JudgeBriefFacts, compose_blind_judge_brief_with_facts};
    use crate::review_input::{ReviewFile, ReviewPacket};
    use swarm_core::council::PriorCouncilFinding;
    use swarm_core::ids::{CommitSha, RepoId, RunId, TreeOid};
    use swarm_core::scheduler::RunSnapshot;
    use swarm_core::types::{BudgetConfig, Rigour};

    let snap = RunSnapshot::new(
        RepoId::parse("repo-1")?,
        RunId::parse("run-scoped")?,
        Rigour::Standard,
        CommitSha::parse(&"a".repeat(40))?,
        TreeOid::parse(&"b".repeat(40))?,
        vec![ModelFamily::Claude, ModelFamily::OpenAi],
        Vec::new(),
        BudgetConfig::default(),
    )?;
    let packet = ReviewPacket {
        hand_written: vec![ReviewFile {
            path: "src/fix.txt".to_owned(),
            added_lines: Some(1),
            deleted_lines: Some(0),
            is_binary: false,
            diff: "diff --git a/src/fix.txt b/src/fix.txt\n+fixed\n".to_owned(),
        }],
        generated: Vec::new(),
    };
    let batches = packet.batches(1024);
    let facts = JudgeBriefFacts {
        scoped_reverification: true,
        prior_confirmed_findings: vec![PriorCouncilFinding {
            severity: FindingSeverity::P1,
            file_path: "src/feature_a.rs".to_owned(),
            summary: "missing overflow guard".to_owned(),
            audit_note: Some("reproduced on boundary value".to_owned()),
        }],
        ..JudgeBriefFacts::default()
    };
    let brief = compose_blind_judge_brief_with_facts(
        "Ship fix",
        &snap,
        &facts,
        &packet,
        &batches[0],
        1,
        1,
        None,
    );
    let scope_pos = brief
        .find("## Re-verification scope (post-fix diff only)")
        .ok_or("missing re-verification section")?;
    let manifest_pos = brief
        .find("## Changed files manifest")
        .ok_or("missing manifest section")?;
    assert!(scope_pos < manifest_pos);
    assert!(brief.contains("scope overrides blanket checks"));
    assert!(brief.contains("unchanged file caused by an assigned change counts"));
    assert!(brief.contains("Report it against the assigned file"));
    assert!(brief.contains("is forbidden and immediately aborts the turn"));
    assert!(brief.contains("### Confirmed blocking defects being verified"));
    assert!(brief.contains("- [P1] `src/feature_a.rs`: missing overflow guard (audit note: reproduced on boundary value)"));
    for forbidden in [
        "judge-",
        "audit-",
        "build-",
        "fix-council-",
        "@coordinator",
        "claude",
        "codex",
        "gemini",
        "anthropic",
        "openai",
    ] {
        assert!(
            !brief.to_ascii_lowercase().contains(forbidden),
            "scoped brief leaked {forbidden}"
        );
    }
    Ok(())
}
