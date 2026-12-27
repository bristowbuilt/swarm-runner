//! Stage-2 trace audit. Publish only a complete, validated set of verdicts.
use super::{ReviewScope, describe, review_scope};
use crate::context::RunCtx;
use crate::council_audit_brief::{
    blocking_confirmed_ids, format_trace_audit_brief, p0_finding_ids, pending_audit_findings,
    trace_audit_avoid_families, trace_audit_batch_note,
};
use crate::error::EngineError;
use crate::prompts::{AuditItem, AuditReply, SUBMIT_AUDIT_VERDICTS, reply_contract};
use crate::review_input::{MAX_REVIEW_BATCH_BYTES, ReviewPacket};
use crate::supervisor::TurnSpec;
use crate::time::scoped_name;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::sync::Arc;
use swarm_core::council::{AuditVerdict, CouncilFinding};
use swarm_core::ids::MemberName;
use swarm_core::scheduler::{SchedulerAction, SchedulerEvent};
use swarm_core::types::{RoleId, VerifierLens};

type Resolution = (u64, AuditVerdict, Option<String>);

fn prose_duplicate(id: u64, note: &str) -> bool {
    let lower = note.to_ascii_lowercase();
    let words = lower.split_whitespace().collect::<Vec<_>>().join(" ");
    let numbered = format!("finding {id} ");
    let tagged = format!("#{id} ");
    words.split(['.', ';', '!', '?']).any(|sentence| {
        let sentence = sentence.trim();
        let subject = sentence.strip_prefix(&numbered).or_else(|| {
            sentence
                .strip_prefix("finding ")
                .unwrap_or(sentence)
                .strip_prefix(&tagged)
        });
        let claim = subject.map_or(sentence, |rest| rest.strip_prefix("is ").unwrap_or(rest));
        duplicate_claim(claim)
    })
}

fn duplicate_claim(words: &str) -> bool {
    let claim = ["this finding is ", "this issue is ", "this is ", "this "]
        .iter()
        .find_map(|prefix| words.strip_prefix(prefix))
        .unwrap_or(words);
    let claim = claim
        .strip_prefix("a ")
        .or_else(|| claim.strip_prefix("the "))
        .unwrap_or(claim);
    [
        "duplicate of ",
        "dupe of",
        "dup of",
        "duplicates finding",
        "duplicates #",
        "duplicate #",
        "duplicate finding #",
        "dup #",
        "dupe #",
        "same as finding",
        "same as #",
    ]
    .iter()
    .any(|phrase| claim.starts_with(phrase))
}

pub(crate) fn validate_audit_item(item: &AuditItem) -> Result<(), EngineError> {
    let invalid = match item.duplicate_of {
        None => {
            item.verdict == AuditVerdict::Duplicate
                || item
                    .note
                    .as_deref()
                    .is_some_and(|note| prose_duplicate(item.finding_id, note))
        }
        Some(id) => id == item.finding_id || item.verdict == AuditVerdict::OutOfScope,
    };
    if invalid {
        return Err(EngineError::InvalidInput(format!(
            "finding {}: use duplicate with duplicate_of pointing to another confirmed finding in this round",
            item.finding_id
        )));
    }
    Ok(())
}

pub(super) fn resolve_audit_verdicts(
    ids: &[u64],
    p0_ids: &BTreeSet<u64>,
    confirmed: &BTreeSet<u64>,
    items: &BTreeMap<u64, AuditItem>,
) -> Result<Vec<Resolution>, Vec<u64>> {
    let mut unresolved = Vec::new();
    let mut resolved = Vec::new();
    for &id in ids {
        let Some(item) = items.get(&id).filter(|i| validate_audit_item(i).is_ok()) else {
            unresolved.push(id);
            continue;
        };
        if item.duplicate_of.is_none() {
            resolved.push((id, item.verdict, item.note.clone()));
        } else if let Some(root) = canonical_duplicate_target(id, ids, confirmed, items) {
            if p0_ids.contains(&id) && !p0_ids.contains(&root) {
                resolved.push((id, AuditVerdict::Confirmed, item.note.clone()));
            } else {
                resolved.push((
                    id,
                    AuditVerdict::Duplicate,
                    Some(duplicate_note(root, item.note.as_deref())),
                ));
            }
        } else {
            unresolved.push(id);
        }
    }
    if unresolved.is_empty() {
        Ok(resolved)
    } else {
        Err(unresolved)
    }
}

fn canonical_duplicate_target(
    id: u64,
    finding_ids: &[u64],
    already_confirmed: &BTreeSet<u64>,
    verdicts: &BTreeMap<u64, AuditItem>,
) -> Option<u64> {
    let mut next = verdicts.get(&id).and_then(|v| v.duplicate_of)?;
    let mut visited = BTreeSet::from([id]);
    loop {
        if !visited.insert(next) {
            return None;
        }
        if !finding_ids.contains(&next) {
            return already_confirmed.contains(&next).then_some(next);
        }
        let item = verdicts.get(&next)?;
        validate_audit_item(item).ok()?;
        match item.duplicate_of {
            Some(further) => next = further,
            None => return (item.verdict == AuditVerdict::Confirmed).then_some(next),
        }
    }
}

fn duplicate_note(orig_id: u64, original: Option<&str>) -> String {
    let prefix = format!("duplicate of finding #{orig_id}");
    match original.map(str::trim).filter(|s| !s.is_empty()) {
        Some(existing)
            if existing
                .to_ascii_lowercase()
                .strip_prefix(&prefix)
                .is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_digit())) =>
        {
            existing.to_owned()
        }
        Some(existing) => format!("{prefix}; {existing}"),
        None => prefix,
    }
}

fn audit_prompt_findings(
    pending: &[&CouncilFinding],
    round: &[CouncilFinding],
    confirmed: &BTreeSet<u64>,
    items: &BTreeMap<u64, AuditItem>,
) -> String {
    let mut text = describe(pending);
    for f in pending.iter().filter(|f| f.is_inherited_check()) {
        let _ = write!(
            text,
            "\nFinding {} comes from a predecessor. Inspect the current tree, including the original path and its callers. Absence from the diff alone proves nothing. Only dismiss as false_positive with a note explaining why the defect is absent on this exact tree.\n",
            f.id
        );
    }
    let candidates: Vec<_> = round
        .iter()
        .filter(|f| {
            confirmed.contains(&f.id)
                || items.get(&f.id).is_some_and(|i| {
                    i.verdict == AuditVerdict::Confirmed
                        && i.duplicate_of.is_none()
                        && validate_audit_item(i).is_ok()
                })
        })
        .collect();
    if !candidates.is_empty() {
        text.push_str("\nConfirmed canonical candidates (reference only, do not resubmit):\n");
        text.push_str(&describe(&candidates));
    }
    text
}

pub(super) async fn collect_audit<Fut>(
    ids: &[u64],
    round: &[CouncilFinding],
    p0_ids: &BTreeSet<u64>,
    confirmed: &BTreeSet<u64>,
    batches: usize,
    mut submit: impl FnMut(usize, String) -> Fut,
) -> Result<Option<Vec<Resolution>>, EngineError>
where
    Fut: Future<Output = Result<Option<AuditReply>, EngineError>> + Send,
{
    let findings: Vec<_> = round.iter().filter(|f| ids.contains(&f.id)).collect();
    let mut items = BTreeMap::new();
    let mut attempt = 0;
    loop {
        let seen = items.keys().copied().collect();
        let pending = pending_audit_findings(&findings, &seen);
        let mut text = audit_prompt_findings(&pending, round, confirmed, &items);
        if attempt >= batches {
            text.push_str("\nCorrection: verdicts above were missing or invalid. Resolve every pending finding now. Check duplicate_of for missing, cyclic or unconfirmed targets.\n");
        }
        let Some(reply) = submit(attempt.min(batches.saturating_sub(1)), text).await? else {
            return Ok(None);
        };
        for item in reply.verdicts {
            if findings.iter().any(|f| {
                f.id == item.finding_id && !f.needs_audit_note(item.verdict, item.note.as_deref())
            }) && validate_audit_item(&item).is_ok()
            {
                items.entry(item.finding_id).or_insert(item);
            }
        }
        match resolve_audit_verdicts(ids, p0_ids, confirmed, &items) {
            Ok(result) => return Ok(Some(result)),
            Err(missing) if attempt > batches => {
                return Err(EngineError::InvalidInput(format!(
                    "trace audit unresolved after two corrective retries for finding IDs {missing:?}"
                )));
            }
            Err(missing) if attempt + 1 >= batches || items.len() == ids.len() => {
                for id in missing {
                    items.remove(&id);
                }
            }
            Err(_) => {}
        }
        attempt += 1;
    }
}

pub(crate) async fn audit(
    ctx: &Arc<RunCtx>,
    round_id: &str,
    finding_ids: &[u64],
) -> Result<(), EngineError> {
    let Some(ReviewScope {
        round,
        diff_from,
        disposition,
    }) = review_scope(ctx, round_id).await?
    else {
        return Ok(());
    };
    let snap = ctx.snap();
    let findings: Vec<&CouncilFinding> = round
        .findings
        .iter()
        .filter(|f| finding_ids.contains(&f.id))
        .collect();
    let mut packet = ReviewPacket::build(
        ctx.repo_path(),
        ctx.base_sha.as_str(),
        diff_from.as_str(),
        round.head_sha.as_str(),
        &ctx.config.review.generated_patterns,
    )
    .await?;
    let finding_paths: Vec<String> = findings.iter().map(|f| f.file_path.clone()).collect();
    packet.prioritize_paths(&finding_paths);
    let manifest = packet.format_manifest();
    let batches = packet.batches(MAX_REVIEW_BATCH_BYTES);
    let auditor = MemberName::parse(&scoped_name("audit", round_id))?;
    let worktree = ctx.workspaces.run_root_path().to_path_buf();
    let step = SchedulerAction::StartTraceAudit {
        round_id: round_id.to_owned(),
        finding_ids: finding_ids.to_vec(),
    };
    let mut turn = TurnSpec::new(auditor.clone(), RoleId::Verifier, worktree, step);
    turn.lens = Some(VerifierLens::TraceAudit);
    turn.extra_avoid_families = trace_audit_avoid_families(&snap, &round, finding_ids);
    turn.contract = reply_contract(
        SUBMIT_AUDIT_VERDICTS,
        r#"{"verdicts": [{"finding_id": 1, "verdict": "confirmed", "note": "...", "duplicate_of": null}]}"#,
    );

    let confirmed = blocking_confirmed_ids(&round);
    let p0_ids = p0_finding_ids(&round);
    let result = collect_audit(
        finding_ids,
        &round.findings,
        &p0_ids,
        &confirmed,
        batches.len(),
        |idx, text| {
            let mut turn = turn.clone();
            let batch_note = trace_audit_batch_note(idx + 1, batches.len());
            turn.brief = format_trace_audit_brief(
                &ctx.goal,
                &snap,
                ctx.base_sha.as_str(),
                diff_from.as_str(),
                disposition,
                round.head_sha.as_str(),
                &manifest,
                &batch_note,
                &batches[idx].render_diff(),
                &text,
            );
            async move { ctx.run_turn_parsed::<AuditReply>(&turn).await }
        },
    )
    .await?;
    let Some(result) = result else {
        return Ok(());
    };
    for (finding_id, verdict, note) in result {
        ctx.send(SchedulerEvent::CouncilAuditSubmitted {
            round_id: round_id.to_owned(),
            finding_id,
            auditor: auditor.clone(),
            verdict,
            note,
        });
    }
    Ok(())
}

#[test]
fn canonical_notes_may_discuss_duplicates() {
    for note in [
        "root cause; finding 2 is a duplicate of this",
        "not a duplicate of #3",
        "inserts a duplicate of the row",
        "finding 2 is a duplicate of this",
    ] {
        assert!(
            validate_audit_item(&AuditItem {
                finding_id: 1,
                verdict: AuditVerdict::Confirmed,
                note: Some(note.into()),
                duplicate_of: None
            })
            .is_ok()
        );
    }
    for claim in [
        "Duplicate of #2",
        "This finding is a duplicate of finding 3",
        " same as #4",
    ] {
        assert!(prose_duplicate(1, claim));
    }
}

#[test]
fn numbered_duplicate_claims_follow_submitted_id() {
    for (note, valid) in [
        ("Finding 2 is a duplicate of finding #1", false),
        ("Traced. Finding #2 duplicates finding 1", false),
        ("#2 is the same as #1", false),
        ("Finding 20 is a duplicate of finding #2", true),
        ("Finding 2 is not a duplicate of finding #1", true),
        ("Finding 1 is a duplicate of finding #2", true),
    ] {
        let item = AuditItem {
            finding_id: 2,
            verdict: AuditVerdict::Confirmed,
            note: Some(note.into()),
            duplicate_of: None,
        };
        assert_eq!(validate_audit_item(&item).is_ok(), valid, "{note}");
    }
}

#[cfg(test)]
fn test_item(id: u64, verdict: AuditVerdict, duplicate_of: Option<u64>) -> AuditItem {
    AuditItem {
        finding_id: id,
        verdict,
        note: None,
        duplicate_of,
    }
}

#[test]
fn a_p0_stays_confirmed_when_its_duplicate_target_is_a_lesser_finding() {
    use AuditVerdict::{Confirmed as C, Duplicate as Dup, FalsePositive as Fp};
    let verdicts: BTreeMap<_, _> = [
        test_item(1, C, None),
        test_item(2, C, Some(1)),
        test_item(3, Fp, Some(1)),
        test_item(4, Dup, Some(2)),
    ]
    .into_iter()
    .map(|i| (i.finding_id, i))
    .collect();
    let p0 = BTreeSet::from([2, 3, 4, 5]);
    let res = resolve_audit_verdicts(&[1, 2, 3, 4], &p0, &BTreeSet::from([5]), &verdicts);
    assert!(res.is_ok_and(|rows| rows.iter().all(|(_, v, _)| *v == C)));
    let same = BTreeMap::from([(4, test_item(4, Dup, Some(5)))]);
    let res = resolve_audit_verdicts(&[4], &p0, &BTreeSet::from([5]), &same);
    assert!(res.is_ok_and(|rows| rows[0].1 == Dup));
}

#[tokio::test]
async fn omissions_retry_then_halt_without_partial_results()
-> Result<(), Box<dyn std::error::Error>> {
    use swarm_core::council::FindingSeverity;
    use swarm_core::types::ModelFamily;
    let mk = |id| -> Result<CouncilFinding, Box<dyn std::error::Error>> {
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
    };
    let mut attempts = 0;
    let result = collect_audit(
        &[1, 2],
        &[mk(1)?, mk(2)?],
        &BTreeSet::new(),
        &BTreeSet::new(),
        1,
        |_, text| {
            attempts += 1;
            assert!(text.contains("issue 2"));
            assert_eq!(text.contains("Correction"), attempts > 1);
            let verdicts = vec![test_item(1, AuditVerdict::Confirmed, None)];
            std::future::ready(Ok(Some(AuditReply { verdicts })))
        },
    )
    .await;
    assert_eq!(attempts, 3);
    assert!(
        matches!(result, Err(EngineError::InvalidInput(msg)) if msg.contains("unresolved") && msg.contains("[2]"))
    );
    Ok(())
}

#[tokio::test]
async fn inherited_dismissal_requires_a_reason_before_publication()
-> Result<(), Box<dyn std::error::Error>> {
    use swarm_core::{council::FindingSeverity, types::ModelFamily};
    let prior = CouncilFinding {
        id: 7,
        judge_member: MemberName::parse("inherited-report")?,
        judge_family: ModelFamily::Other("historical".into()),
        severity: FindingSeverity::P1,
        file_path: "src/a.rs:17".into(),
        summary: "lost update".into(),
        auditor: None,
        audit_verdict: None,
        audit_note: None,
    };
    let mut attempts = 0;
    let result = collect_audit(
        &[7],
        &[prior],
        &BTreeSet::new(),
        &BTreeSet::new(),
        1,
        |_, text| {
            attempts += 1;
            assert!(text.contains("predecessor") && text.contains("src/a.rs:17"));
            let mut item = test_item(7, AuditVerdict::FalsePositive, None);
            item.note = Some(
                if attempts == 1 {
                    " "
                } else {
                    "Current tree uses atomic updates"
                }
                .to_owned(),
            );
            std::future::ready(Ok(Some(AuditReply {
                verdicts: vec![item],
            })))
        },
    )
    .await?
    .ok_or("no answer")?;
    assert_eq!(attempts, 2);
    assert_eq!(
        result[0].2.as_deref(),
        Some("Current tree uses atomic updates")
    );
    Ok(())
}
