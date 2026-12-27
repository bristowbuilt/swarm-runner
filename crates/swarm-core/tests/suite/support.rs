//! Shared builders and event drivers for the `swarm-core` integration tests.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use swarm_core::controls::Actor;

use swarm_core::council::{AuditVerdict, FindingSeverity, JudgeFindingInput};
use swarm_core::error::CoreError;
use swarm_core::gates::{DecisionStatus, ProofKind};
use swarm_core::ids::{
    CommitSha, DecisionCardId, MemberName, RepoId, RunId, SpecId, TicketId, TreeOid,
};
use swarm_core::ports::{CheckStatus, RunRootState};
use swarm_core::scheduler::{RunSnapshot, SchedulerAction, SchedulerEvent, WorkflowScheduler};
use swarm_core::spec::{CriterionVerdict, RedTestEvidence, SpecState, SpecVerdict};
use swarm_core::ticket::{Ticket, TicketState, ticket_requires_diff_review};
use swarm_core::types::{BudgetConfig, ModelFamily, Rigour, UsageMetrics};

pub(crate) type R<T = ()> = Result<T, Box<dyn std::error::Error>>;
pub(crate) type Actions = Vec<SchedulerAction>;

pub(crate) const TS: &str = "2026-12-15T00:00:00Z";
pub(crate) const BUILDER: &str = "builder-1";
pub(crate) const SPEC_AUTHOR: &str = "spec-author-1";

/// Full 40-char lowercase hex commit SHA made of one repeated hex digit.
pub(crate) fn sha(ch: char) -> Result<CommitSha, CoreError> {
    CommitSha::parse(&ch.to_string().repeat(40))
}

/// Full 40-char lowercase hex tree OID made of one repeated hex digit.
pub(crate) fn tree(ch: char) -> Result<TreeOid, CoreError> {
    TreeOid::parse(&ch.to_string().repeat(40))
}

pub(crate) fn member(name: &str) -> Result<MemberName, CoreError> {
    MemberName::parse(name)
}

pub(crate) fn tid(id: &str) -> Result<TicketId, CoreError> {
    TicketId::parse(id)
}

pub(crate) fn ticket(id: &str, owned: &[&str], deps: &[&str]) -> Result<Ticket, CoreError> {
    Ok(Ticket {
        id: tid(id)?,
        title: format!("Title {id}"),
        goal: format!("Goal for {id}"),
        state: TicketState::WaitingDeps,
        owned_paths: owned.iter().map(|s| (*s).to_owned()).collect(),
        depends_on: deps.iter().map(|d| tid(d)).collect::<Result<_, _>>()?,
        acceptance_scenarios: Vec::new(),
        covers_requirements: Vec::new(),
        must_haves: Vec::new(),
        reference_files: Vec::new(),
        wiring: Vec::new(),
        handoff_summary: None,
        base_sha: None,
        head_sha: None,
        merged_sha: None,
        revision_count: 0,
    })
}

pub(crate) fn snapshot(
    rigour: Rigour,
    families: &[ModelFamily],
    checks: &[&str],
) -> R<RunSnapshot> {
    Ok(RunSnapshot::new(
        RepoId::parse("repo-1")?,
        RunId::parse("run-1")?,
        rigour,
        sha('0')?,
        tree('0')?,
        families.to_vec(),
        checks.iter().map(|c| (*c).to_owned()).collect(),
        BudgetConfig::default(),
    )?)
}

pub(crate) fn two_families() -> Vec<ModelFamily> {
    vec![ModelFamily::Claude, ModelFamily::Gemini]
}

pub(crate) fn three_families() -> Vec<ModelFamily> {
    vec![
        ModelFamily::Claude,
        ModelFamily::Gemini,
        ModelFamily::OpenAi,
    ]
}

pub(crate) fn adv(snap: &mut RunSnapshot, event: SchedulerEvent) -> Result<Actions, CoreError> {
    WorkflowScheduler::advance(snap, event)
}

pub(crate) fn launch(snap: &mut RunSnapshot, tickets: Vec<Ticket>) -> Result<Actions, CoreError> {
    let head = match snap.run_root_head.clone() {
        Some(h) => h,
        None => sha('0')?,
    };
    let code_tree = match snap.code_tree_oid.clone() {
        Some(t) => t,
        None => tree('0')?,
    };
    let _baseline = adv(
        snap,
        SchedulerEvent::RunLaunched {
            pre_split_tickets: Some(tickets),
        },
    )?;
    adv(
        snap,
        SchedulerEvent::BaselineChecked {
            commit_sha: head,
            code_tree_oid: code_tree,
            actor: member("broker")?,
            status: CheckStatus::Passed,
            summary: "baseline ok".to_owned(),
            output: None,
            duration_ms: 0,
            env_keys: Vec::new(),
            failure_signature: None,
            timestamp_utc: TS.to_owned(),
        },
    )
}

pub(crate) fn red_ok() -> RedTestEvidence {
    RedTestEvidence {
        compiled: true,
        total_tests: 2,
        failed_tests: 2,
        non_hollow: true,
        detail: "red ok".to_owned(),
    }
}

pub(crate) fn pass_verdict(reviewer: &str) -> Result<SpecVerdict, CoreError> {
    Ok(SpecVerdict {
        correctness: CriterionVerdict::Pass,
        simplicity: CriterionVerdict::Pass,
        scope_fit: CriterionVerdict::Pass,
        reviewer: member(reviewer)?,
        reviewed_at_utc: TS.to_owned(),
    })
}

pub(crate) fn test_path(ticket_id: &str) -> String {
    format!("tests/{ticket_id}_spec.rs")
}

/// Deterministic 40-hex blob OID derived from a (short) path.
pub(crate) fn blob(path: &str) -> String {
    let hex = path.bytes().fold(String::new(), |mut acc, b| {
        let _ = write!(acc, "{b:02x}");
        acc
    });
    format!("{hex:0<40}").chars().take(40).collect()
}

/// Submits, red-tests, and locks a spec for `ticket_id`.
pub(crate) fn lock_spec(snap: &mut RunSnapshot, ticket_id: &str, spec_id: &str) -> R {
    let path = test_path(ticket_id);
    adv(
        snap,
        SchedulerEvent::SpecSubmitted {
            ticket_id: tid(ticket_id)?,
            spec_id: SpecId::parse(spec_id)?,
            author: member(SPEC_AUTHOR)?,
            commit_sha: sha('5')?,
            test_paths: vec![path.clone()],
            non_goals: vec![],
        },
    )?;
    adv(
        snap,
        SchedulerEvent::RedTestEvaluated {
            ticket_id: tid(ticket_id)?,
            spec_id: SpecId::parse(spec_id)?,
            evidence: red_ok(),
            check: None,
        },
    )?;
    adv(
        snap,
        SchedulerEvent::SpecVerdictSubmitted {
            ticket_id: tid(ticket_id)?,
            spec_id: SpecId::parse(spec_id)?,
            verdict: pass_verdict("spec-rev-1")?,
            file_hashes: BTreeMap::from([(path.clone(), blob(&path))]),
        },
    )?;
    Ok(())
}

pub(crate) fn commit(
    snap: &mut RunSnapshot,
    ticket_id: &str,
    seed: char,
) -> Result<Actions, CoreError> {
    adv(
        snap,
        SchedulerEvent::BuilderCommitted {
            ticket_id: tid(ticket_id)?,
            builder: member(BUILDER)?,
            commit_sha: sha(seed)?,
            handoff_summary: None,
        },
    )
}

pub(crate) fn fast_check(
    snap: &mut RunSnapshot,
    ticket_id: &str,
    seed: char,
    status: CheckStatus,
) -> Result<Actions, CoreError> {
    adv(
        snap,
        SchedulerEvent::FastCheckCompleted {
            ticket_id: tid(ticket_id)?,
            commit_sha: sha(seed)?,
            code_tree_oid: tree(seed)?,
            actor: member(BUILDER)?,
            status,
            summary: "fast check".to_owned(),
            output: None,
            duration_ms: 0,
            env_keys: Vec::new(),
            timestamp_utc: TS.to_owned(),
        },
    )
}

pub(crate) fn signoff(
    snap: &mut RunSnapshot,
    ticket_id: &str,
    seed: char,
    approved: bool,
) -> Result<Actions, CoreError> {
    adv(
        snap,
        SchedulerEvent::DiffSignoffSubmitted {
            ticket_id: tid(ticket_id)?,
            reviewer: member("diff-rev-1")?,
            builder: member(BUILDER)?,
            commit_sha: sha(seed)?,
            code_tree_oid: tree(seed)?,
            approved,
            summary: "review".to_owned(),
            timestamp_utc: TS.to_owned(),
        },
    )
}

/// Hashes of every locked spec file exactly as locked (an untampered run-root).
pub(crate) fn locked_hashes(snap: &RunSnapshot) -> BTreeMap<String, String> {
    snap.specs
        .iter()
        .filter(|s| s.state == SpecState::Locked)
        .flat_map(|s| s.locked_hashes.clone())
        .collect()
}

pub(crate) fn merge_with(
    snap: &mut RunSnapshot,
    ticket_id: &str,
    seed: char,
    unreviewed_commits: u32,
    spec_file_hashes: &BTreeMap<String, String>,
) -> Result<Actions, CoreError> {
    let run_root = run_root(seed, unreviewed_commits, 1, spec_file_hashes)?;
    adv(
        snap,
        SchedulerEvent::MergeCompleted {
            ticket_id: tid(ticket_id)?,
            merged_sha: sha(seed)?,
            run_root,
            check: None,
        },
    )
}

/// Post-merge run-root at `seed`, parsing every spec blob OID.
pub(crate) fn run_root(
    seed: char,
    unreviewed_commits: u32,
    changed_file_count: usize,
    spec_file_hashes: &BTreeMap<String, String>,
) -> Result<RunRootState, CoreError> {
    Ok(RunRootState {
        run_root_head: sha(seed)?,
        code_tree_oid: tree(seed)?,
        unreviewed_commits,
        changed_file_count,
        spec_file_hashes: spec_file_hashes
            .iter()
            .map(|(path, oid)| Ok((path.clone(), CommitSha::parse(oid)?)))
            .collect::<Result<_, CoreError>>()?,
    })
}

/// Drives one ticket from dispatch to merge with an untampered run-root.
pub(crate) fn finish_ticket(
    snap: &mut RunSnapshot,
    ticket_id: &str,
    spec_id: &str,
    seed: char,
) -> R<Actions> {
    if snap.rigour.requires_spec() {
        lock_spec(snap, ticket_id, spec_id)?;
    }
    commit(snap, ticket_id, seed)?;
    fast_check(snap, ticket_id, seed, CheckStatus::Passed)?;
    if ticket_requires_diff_review(snap.rigour, &tid(ticket_id)?, &snap.tickets) {
        signoff(snap, ticket_id, seed, true)?;
    }
    let hashes = locked_hashes(snap);
    Ok(merge_with(snap, ticket_id, seed, 0, &hashes)?)
}

pub(crate) fn final_check(
    snap: &mut RunSnapshot,
    kind: ProofKind,
    status: CheckStatus,
) -> R<Actions> {
    let (Some(head), Some(code_tree)) = (snap.run_root_head.clone(), snap.code_tree_oid.clone())
    else {
        return Err("run has no run-root head".into());
    };
    Ok(adv(
        snap,
        SchedulerEvent::FinalChecksCompleted {
            results: vec![swarm_core::scheduler::FinalCheckOutcome {
                kind,
                commit_sha: head,
                new_run_root_head: None,
                code_tree_oid: code_tree,
                actor: member("broker")?,
                status,
                summary: "final check".to_owned(),
                output: None,
                duration_ms: 0,
                env_keys: Vec::new(),
                failure_signature: None,
                timestamp_utc: TS.to_owned(),
            }],
        },
    )?)
}

/// Passes every final check the run requires; returns the last batch of actions.
pub(crate) fn pass_final_checks(snap: &mut RunSnapshot) -> R<Actions> {
    let mut kinds = vec![ProofKind::FullCheck];
    if snap.rigour.requires_spec() {
        kinds.push(ProofKind::SpecTests);
    }
    let mut checks = snap.required_project_checks.clone();
    if snap.rigour.requires_formal_check() && !checks.iter().any(|c| c == "formal") {
        checks.push("formal".to_owned());
    }
    kinds.extend(checks.into_iter().map(ProofKind::ProjectCheck));
    let mut last = Vec::new();
    for kind in kinds {
        last = final_check(snap, kind, CheckStatus::Passed)?;
    }
    Ok(last)
}

pub(crate) fn round_id(snap: &RunSnapshot) -> R<String> {
    Ok(snap.council.as_ref().ok_or("no council")?.id.clone())
}

pub(crate) fn finding(severity: FindingSeverity, file: &str) -> JudgeFindingInput {
    JudgeFindingInput {
        severity,
        file_path: file.to_owned(),
        summary: format!("defect in {file}"),
    }
}

/// Submits findings as the `idx`-th expected judge of the active round.
pub(crate) fn judge(
    snap: &mut RunSnapshot,
    idx: usize,
    findings: Vec<JudgeFindingInput>,
) -> R<Actions> {
    judge_reviewed(snap, idx, findings, &[])
}

pub(crate) fn judge_reviewed(
    snap: &mut RunSnapshot,
    idx: usize,
    findings: Vec<JudgeFindingInput>,
    paths: &[&str],
) -> R<Actions> {
    let files: Vec<_> = paths.iter().map(|p| (*p).to_owned()).collect();
    let round = snap.council.as_ref().ok_or("no council")?;
    let (name, family) = round.expected_judges.get(idx).cloned().ok_or("no judge")?;
    let round_id = round.id.clone();
    Ok(adv(
        snap,
        SchedulerEvent::CouncilJudgeSubmitted {
            round_id,
            judge: name,
            judge_family: family,
            findings,
            coverage: Some(swarm_core::council::ReviewCoverage::from_submission(
                files.clone(),
                vec![],
                &files,
            )),
        },
    )?)
}

pub(crate) fn audit(
    snap: &mut RunSnapshot,
    finding_id: u64,
    auditor: &str,
    verdict: AuditVerdict,
) -> R<Actions> {
    let round_id = round_id(snap)?;
    Ok(adv(
        snap,
        SchedulerEvent::CouncilAuditSubmitted {
            round_id,
            finding_id,
            auditor: member(auditor)?,
            verdict,
            note: None,
        },
    )?)
}

pub(crate) fn opened_card(actions: &[SchedulerAction]) -> R<DecisionCardId> {
    actions
        .iter()
        .find_map(|a| match a {
            SchedulerAction::OpenDecisionCard { card_id } => Some(card_id.clone()),
            _ => None,
        })
        .ok_or_else(|| format!("expected OpenDecisionCard in {actions:?}").into())
}

pub(crate) fn resolve(
    snap: &mut RunSnapshot,
    card_id: &DecisionCardId,
    status: DecisionStatus,
    new_max_cost_usd: Option<f64>,
) -> Result<Actions, CoreError> {
    adv(
        snap,
        SchedulerEvent::DecisionResolved {
            card_id: card_id.clone(),
            status,
            choice: None,
            note: None,
            new_max_cost_usd,
            new_max_turns_per_worker: None,
            reassignment: None,
            drop_judge: None,
            actor: Actor::Owner,
        },
    )
}

pub(crate) fn usage(cost_usd: f64) -> UsageMetrics {
    UsageMetrics {
        input_tokens: 1000,
        output_tokens: 500,
        cache_read_tokens: 0,
        cost_usd: Some(cost_usd),
        duration_ms: 400,
    }
}

pub(crate) fn no_coordinator_wake(actions: &[SchedulerAction]) -> bool {
    !actions.iter().any(|a| {
        matches!(
            a,
            SchedulerAction::WakeCoordinatorKickoff { .. }
                | SchedulerAction::WakeCoordinatorException(_)
        )
    })
}

pub(crate) fn owner_paused() -> SchedulerEvent {
    SchedulerEvent::OwnerPaused {
        actor: Actor::Owner,
    }
}

pub(crate) fn owner_resumed() -> SchedulerEvent {
    SchedulerEvent::OwnerResumed {
        actor: Actor::Owner,
    }
}

pub(crate) fn owner_cancel_ticket(ticket_id: TicketId) -> SchedulerEvent {
    SchedulerEvent::TicketCancelled {
        ticket_id,
        actor: Actor::Owner,
    }
}

pub(crate) fn owner_retry_ticket(ticket_id: TicketId) -> SchedulerEvent {
    SchedulerEvent::TicketRetried {
        ticket_id,
        actor: Actor::Owner,
    }
}
