//! Shared fixtures: ids, a fully populated `RunSnapshot`, and temp databases.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use swarm_core::config::{ResolvedRunModels, RoleModelOverride};
use swarm_core::council::{
    AuditVerdict, CouncilFinding, CouncilRound, CouncilStatus, FindingSeverity, PriorCouncilFinding,
};
use swarm_core::gates::{DecisionCard, DecisionKind, DecisionStatus, ProofKind, ProofRecord};
use swarm_core::ids::{
    CommitSha, DecisionCardId, MemberName, RepoId, RunId, SpecId, TicketId, TreeOid,
};
use swarm_core::ports::{CheckStatus, DriverKind};
use swarm_core::scheduler::{PauseReason, RunSnapshot, RunState};
use swarm_core::spec::{CriterionVerdict, RedTestEvidence, SpecRecord, SpecState, SpecVerdict};
use swarm_core::spec_brief::{RunSpecBrief, SpecInvariant, SpecPattern, SpecRequirement};
use swarm_core::ticket::{Ticket, TicketState};
use swarm_core::types::{
    BudgetConfig, ModelFamily, Rigour, RoleId, SandboxMode, UsageMetrics, VerifierLens,
};
use swarm_store::{HubStore, RunStore};
use tempfile::TempDir;

pub(crate) type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;
pub(crate) type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub(crate) fn sha(n: u8) -> Res<CommitSha> {
    Ok(CommitSha::parse(&format!("{n:02x}").repeat(20))?)
}

pub(crate) fn tree(n: u8) -> Res<TreeOid> {
    Ok(TreeOid::parse(&format!("{n:02x}").repeat(32))?)
}

pub(crate) fn member(raw: &str) -> Res<MemberName> {
    Ok(MemberName::parse(raw)?)
}

pub(crate) fn tid(raw: &str) -> Res<TicketId> {
    Ok(TicketId::parse(raw)?)
}

pub(crate) fn run_id() -> Res<RunId> {
    Ok(RunId::parse("run-1")?)
}

pub(crate) fn repo_id() -> Res<RepoId> {
    Ok(RepoId::parse("repo-1")?)
}

/// A temp dir plus the db path inside a not-yet-existing subfolder
/// (proves `open` creates parent directories).
pub(crate) fn temp_db(file: &str) -> Res<(TempDir, PathBuf)> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("nested").join(file);
    Ok((dir, path))
}

pub(crate) async fn run_store() -> Res<(TempDir, PathBuf, RunStore)> {
    let (dir, path) = temp_db("run.db")?;
    let store = RunStore::open(&path).await?;
    Ok((dir, path, store))
}

pub(crate) async fn hub_store() -> Res<(TempDir, PathBuf, HubStore)> {
    let (dir, path) = temp_db("hub.db")?;
    let store = HubStore::open(&path).await?;
    Ok((dir, path, store))
}

/// Raw read-write connection for planting corrupt rows behind the store's back.
pub(crate) fn raw(path: &PathBuf) -> Res<rusqlite::Connection> {
    let conn = rusqlite::Connection::open(path)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    Ok(conn)
}

fn ticket(id: &str, state: TicketState, deps: &[&str], path: &str) -> Res<Ticket> {
    Ok(Ticket {
        id: tid(id)?,
        title: format!("Ticket {id}"),
        goal: format!("Goal for {id}\nwith a second line"),
        state,
        owned_paths: vec![path.to_owned(), format!("{path}/extra.rs")],
        depends_on: deps.iter().map(|d| tid(d)).collect::<Res<_>>()?,
        acceptance_scenarios: vec![
            format!("happy path for {id}"),
            format!("offline reload for {id}"),
        ],
        covers_requirements: vec!["R1".to_owned()],
        must_haves: vec![format!("keep {id} pure"), format!("validate {id} errors")],
        reference_files: vec![format!("{path}/lib.rs")],
        wiring: vec![format!("wire {id} entry point")],
        handoff_summary: (state != TicketState::WaitingDeps).then(|| format!("handed off {id}")),
        base_sha: Some(sha(1)?),
        head_sha: (state != TicketState::WaitingDeps)
            .then(|| sha(2))
            .transpose()?,
        merged_sha: (state == TicketState::Merged).then(|| sha(3)).transpose()?,
        revision_count: 2,
    })
}

fn spec(id: &str, ticket: &str, state: SpecState, verdict: Option<SpecVerdict>) -> Res<SpecRecord> {
    let locked = state == SpecState::Locked;
    Ok(SpecRecord {
        id: SpecId::parse(id)?,
        ticket_id: tid(ticket)?,
        version: 3,
        author: member("spec-author")?,
        commit_sha: sha(4)?,
        test_paths: vec!["tests/a.rs".to_owned(), "tests/b.rs".to_owned()],
        non_goals: vec!["no ui".to_owned()],
        locked_hashes: if locked {
            BTreeMap::from([
                ("tests/a.rs".to_owned(), "ab".repeat(20)),
                ("tests/b.rs".to_owned(), "cd".repeat(20)),
            ])
        } else {
            BTreeMap::new()
        },
        state,
        red_test: (state != SpecState::Draft).then(|| RedTestEvidence {
            compiled: true,
            total_tests: 5,
            failed_tests: 5,
            non_hollow: true,
            detail: "5 red".to_owned(),
        }),
        verdict,
    })
}

fn verdict(pass: bool) -> Res<SpecVerdict> {
    Ok(SpecVerdict {
        correctness: CriterionVerdict::Pass,
        simplicity: if pass {
            CriterionVerdict::Pass
        } else {
            CriterionVerdict::Revise("too clever".to_owned())
        },
        scope_fit: if pass {
            CriterionVerdict::Pass
        } else {
            CriterionVerdict::Revise("{\"brace\": 1}".to_owned())
        },
        reviewer: member("spec-reviewer")?,
        reviewed_at_utc: "2026-12-01T00:00:00Z".to_owned(),
    })
}

fn proof(ticket: Option<&str>, kind: ProofKind, passed: bool) -> Res<ProofRecord> {
    Ok(ProofRecord {
        ticket_id: ticket.map(tid).transpose()?,
        kind,
        commit_sha: sha(3)?,
        code_tree_oid: tree(9)?,
        actor: member("checker")?,
        passed,
        status: if passed {
            CheckStatus::Passed
        } else {
            CheckStatus::Failed
        },
        summary: format!("passed={passed}"),
        output: None,
        duration_ms: 0,
        env_keys: Vec::new(),
        inherited_from_baseline: false,
        created_at_utc: "2026-12-02T00:00:00Z".to_owned(),
    })
}

fn card(id: &str, kind: DecisionKind, status: DecisionStatus) -> Res<DecisionCard> {
    Ok(DecisionCard {
        id: DecisionCardId::parse(id)?,
        run_id: run_id()?,
        kind,
        gate_id: (kind == DecisionKind::GateOverride).then(|| "full_check_on_head".to_owned()),
        code_tree_oid: (kind != DecisionKind::BudgetPause)
            .then(|| tree(9))
            .transpose()?,
        title: format!("Card {id}"),
        body: "Body".to_owned(),
        options: vec!["approve".to_owned(), "reject".to_owned()],
        status,
        resolution_choice: (status != DecisionStatus::Pending).then(|| "approve".to_owned()),
        resolution_note: (status == DecisionStatus::Rejected).then(|| "nope".to_owned()),
        reruns: vec![swarm_core::scheduler::StepRerun::new(
            "proof-1".to_owned(),
            swarm_core::scheduler::SchedulerAction::kickoff(),
        )],
    })
}

fn finding(
    id: u64,
    judge: &str,
    family: ModelFamily,
    severity: FindingSeverity,
    audit: Option<AuditVerdict>,
) -> Res<CouncilFinding> {
    Ok(CouncilFinding {
        id,
        judge_member: member(judge)?,
        judge_family: family,
        severity,
        file_path: "src/lib.rs".to_owned(),
        summary: format!("finding {id}"),
        auditor: audit.map(|_| member("auditor")).transpose()?,
        audit_verdict: audit,
        audit_note: audit.map(|v| format!("{v:?} note")),
    })
}

pub(crate) fn council(round_id: &str, fix_round: u32) -> Res<CouncilRound> {
    let other = ModelFamily::Other("mistral".to_owned());
    Ok(CouncilRound {
        id: round_id.to_owned(),
        head_sha: sha(5)?,
        code_tree_oid: tree(9)?,
        fix_round,
        max_fix_rounds: 2,
        expected_judges: vec![
            (member("judge-b")?, other.clone()),
            (member("judge-a")?, ModelFamily::Claude),
        ],
        submitted_judges: BTreeSet::from([member("judge-a")?, member("judge-b")?]),
        degraded_single_family: false,
        status: CouncilStatus::Fixing,
        dropped_judges: Vec::new(),
        judge_coverage: BTreeMap::new(),
        scope_disposition: None,
        scope_base_sha: (fix_round >= 1).then(|| sha(4)).transpose()?,
        findings: vec![
            finding(
                3,
                "judge-b",
                other,
                FindingSeverity::P0,
                Some(AuditVerdict::Confirmed),
            )?,
            finding(1, "judge-a", ModelFamily::Claude, FindingSeverity::P2, None)?,
            finding(
                u64::MAX,
                "judge-a",
                ModelFamily::Claude,
                FindingSeverity::P1,
                Some(AuditVerdict::FalsePositive),
            )?,
        ],
    })
}

fn models_override() -> ResolvedRunModels {
    ResolvedRunModels {
        default: Some(RoleModelOverride {
            driver: DriverKind::ClaudeCli,
            provider: "anthropic".to_owned(),
            model: "claude-sonnet-4-5".to_owned(),
            command: None,
        }),
        roles: BTreeMap::from([(
            RoleId::Builder,
            RoleModelOverride {
                driver: DriverKind::CodexCli,
                provider: "openai".to_owned(),
                model: "gpt-5.4".to_owned(),
                command: Some(vec!["/opt/codex".to_owned(), "--profile".to_owned()]),
            },
        )]),
        lenses: BTreeMap::from([(
            VerifierLens::BlindJudge,
            RoleModelOverride {
                driver: DriverKind::Acp,
                provider: "google".to_owned(),
                model: "gemini-2.5-pro".to_owned(),
                command: None,
            },
        )]),
    }
}

fn sample_spec_brief() -> RunSpecBrief {
    RunSpecBrief {
        requirements: vec![SpecRequirement {
            id: "R1".to_owned(),
            summary: "Persist spec brief and enriched tickets".to_owned(),
            source: "goal:1".to_owned(),
        }],
        invariants: vec![SpecInvariant {
            id: "INV1".to_owned(),
            rule: "swarm-core has no std I/O".to_owned(),
            source: "rules/repo.md".to_owned(),
        }],
        existing_patterns: vec![SpecPattern {
            existing_path: "crates/swarm-store/src/run_snapshot.rs".to_owned(),
            pattern: "transactional save/load".to_owned(),
        }],
        non_goals: vec!["no schema downgrade".to_owned()],
    }
}

fn sample_prior_findings() -> Vec<PriorCouncilFinding> {
    vec![PriorCouncilFinding {
        severity: FindingSeverity::P1,
        file_path: "src/lib.rs".to_owned(),
        summary: "missing guard".to_owned(),
        audit_note: Some("confirmed at line 12".to_owned()),
    }]
}

/// A snapshot exercising every `RunSnapshot` field, lifecycle state, and ordering edge.
pub(crate) fn populated_snapshot() -> Res<RunSnapshot> {
    let mut snap = RunSnapshot::new(
        repo_id()?,
        run_id()?,
        Rigour::Formal,
        sha(1)?,
        tree(8)?,
        vec![
            ModelFamily::Claude,
            ModelFamily::OpenAi,
            ModelFamily::Other("x y".to_owned()),
        ],
        vec!["formal".to_owned(), "clippy".to_owned()],
        BudgetConfig {
            max_cost_usd: Some(12.345_678_901_234_567),
            max_turns_per_worker: 17,
            max_concurrent_agent_turns: 3,
            max_concurrent_build_jobs: 2,
            max_council_fix_rounds: Some(3),
            turn_timeout_minutes: Some(90),
            judge_turn_timeout_minutes: None,
            turn_inactivity_minutes: Some(0),
        },
    )?;
    snap.state = RunState::Paused;
    snap.paused_from = Some(RunState::BlindCouncil);
    snap.pause_reason = Some(PauseReason::CouncilEscalated);
    // Deliberately non-alphabetical to prove `ord` is honored.
    snap.tickets = vec![
        ticket("zeta", TicketState::Merged, &[], "src/zeta")?,
        ticket("alpha", TicketState::Building, &["zeta"], "src/alpha")?,
        ticket("mid", TicketState::Cancelled, &[], "src/mid")?,
        ticket(
            "beta",
            TicketState::WaitingDeps,
            &["zeta", "alpha"],
            "src/beta",
        )?,
    ];
    snap.specs = vec![
        spec("spec-z2", "zeta", SpecState::Locked, Some(verdict(true)?))?,
        spec(
            "spec-a1",
            "alpha",
            SpecState::Reviewing,
            Some(verdict(false)?),
        )?,
        spec("spec-a2", "alpha", SpecState::Draft, None)?,
        spec(
            "spec-z1",
            "zeta",
            SpecState::Superseded,
            Some(verdict(true)?),
        )?,
    ];
    snap.proofs = vec![
        proof(None, ProofKind::FullCheck, true)?,
        proof(None, ProofKind::ProjectCheck("formal".to_owned()), true)?,
        proof(Some("zeta"), ProofKind::DiffSignoff, true)?,
        proof(None, ProofKind::SpecTests, false)?,
        proof(Some("alpha"), ProofKind::FastCheck, false)?,
    ];
    snap.decisions = vec![
        card(
            "dc-3",
            DecisionKind::CouncilEscalation,
            DecisionStatus::Rejected,
        )?,
        card("dc-1", DecisionKind::GateOverride, DecisionStatus::Approved)?,
        card("dc-2", DecisionKind::BudgetPause, DecisionStatus::Pending)?,
    ];
    snap.council = Some(council("council-1", 1)?);
    snap.usage = UsageMetrics {
        input_tokens: 1_000_000,
        output_tokens: 2_000,
        cache_read_tokens: 30,
        cost_usd: Some(0.1 + 0.2),
        duration_ms: 99,
    };
    snap.run_root_head = Some(sha(6)?);
    snap.code_tree_oid = Some(tree(9)?);
    snap.current_spec_file_hashes = BTreeMap::from([("tests/a.rs".to_owned(), "ab".repeat(20))]);
    snap.ticket_builders = BTreeMap::from([
        (tid("zeta")?, member("builder-1")?),
        (tid("alpha")?, member("builder-2")?),
    ]);
    snap.unreviewed_commits = 2;
    snap.changed_file_count = 7;
    snap.completed_council_fix_rounds = 1;
    snap.cli_override_reason = Some("owner said so".to_owned());
    snap.verify_sandbox_override = Some(SandboxMode::Enforced);
    snap.models_override = Some(models_override());
    snap.spec_brief = Some(sample_spec_brief());
    snap.prev_council_head = Some(sha(4)?);
    snap.prev_council_findings = sample_prior_findings();
    snap.next_decision_seq = 4;
    snap.next_council_seq = 2;
    Ok(snap)
}
