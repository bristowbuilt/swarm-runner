#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "PDD proof suite fixture builders fail loudly on invalid setup"
)]

use std::fs;
use std::path::Path;
use std::process::Command;

use proptest::prelude::*;
use proptest::test_runner::{Config as ProptestConfig, RngSeed, TestRunner};

use swarm_runner::adapters::config::ProjectConfig;
use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::core::blueprint::{
    BlueprintBriefLink, BlueprintKind, BlueprintLayer, BlueprintRulesDraft, BlueprintSpec,
    BlueprintTicketDraft, ChallengeFinding, ChallengeSeverity,
};
use swarm_runner::core::types::{ProofTier, RepoPosture, WorkflowMode};

#[derive(Debug, Default)]
pub(super) struct NoopExecutor;

impl TurnExecutor for NoopExecutor {
    fn execute_turn(&self, _req: TurnRequest) -> BoxTurnFuture<'_> {
        Box::pin(async move {
            Ok(TurnOutcome {
                session_id: Some("noop-t1".to_owned()),
                final_text: "ok".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

pub(super) fn s(v: &str) -> String {
    v.to_owned()
}

pub(super) fn runner(cases: u32, seed: u64) -> TestRunner {
    TestRunner::new(ProptestConfig {
        cases,
        rng_seed: RngSeed::Fixed(seed),
        failure_persistence: None,
        ..ProptestConfig::default()
    })
}

pub(super) fn git_out(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git");
    assert!(out.status.success(), "git {args:?} failed");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

pub(super) fn init_plain_git_repo(dir: &Path) {
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "t1@test.local"][..],
        &["config", "user.name", "T1"][..],
    ] {
        git_out(dir, args);
    }
    fs::write(dir.join("README.md"), "# temp\n").expect("readme");
    git_out(dir, &["add", "."]);
    git_out(dir, &["commit", "-q", "-m", "initial"]);
}

pub(super) fn ticket(key: &str, wave: u32, path: &str, deps: &[&str]) -> BlueprintTicketDraft {
    BlueprintTicketDraft {
        key: s(key),
        wave,
        title: format!("Ticket {key}"),
        goal: format!("Implement slice {key}."),
        owned_paths: vec![s(path)],
        depends_on: deps.iter().map(|d| s(d)).collect(),
        locked_decisions: vec![format!("Keep {key} modular")],
        proof_tier: ProofTier::Standard,
        workflow_mode: WorkflowMode::Standard,
    }
}

pub(super) fn layer(name: &str, path: &str, pure: bool) -> BlueprintLayer {
    BlueprintLayer {
        name: s(name),
        paths: vec![s(path)],
        pure,
        responsibility: format!("{name} layer"),
    }
}

pub(super) fn finding(severity: ChallengeSeverity, title: &str) -> ChallengeFinding {
    ChallengeFinding {
        severity,
        category: s("architecture"),
        title: s(title),
        detail: s("Detail"),
        recommendation: s("Fix it"),
    }
}

pub(super) fn link(
    bp_id: &str,
    brief_id: &str,
    key: &str,
    wave: u32,
    deps: &[&str],
) -> BlueprintBriefLink {
    BlueprintBriefLink {
        blueprint_id: s(bp_id),
        brief_id: s(brief_id),
        ticket_key: s(key),
        wave,
        depends_on_brief_ids: deps.iter().map(|d| s(d)).collect(),
    }
}

pub(super) fn sample_spec(slug: &str, kind: BlueprintKind) -> BlueprintSpec {
    BlueprintSpec {
        title: s("Ledger Engine Blueprint"),
        slug: s(slug),
        kind,
        summary: s("Deterministic core ledger and SQLite adapter."),
        problem: s("Auditable double-entry ledger with strict layer isolation."),
        goals: vec![s("Pure core arithmetic"), s("Atomic SQLite persistence")],
        non_goals: vec![s("Distributed consensus")],
        architecture_overview: s("Adapters depend inward on pure core."),
        contracts: vec![s("LedgerEntry JSON schema v1")],
        invariants: vec![s("Every transaction sums to zero")],
        verification_plan: s("Property tests + SQLite cold-reopen suite."),
        rules: BlueprintRulesDraft {
            posture: RepoPosture::Brownfield,
            proof_tier: ProofTier::Standard,
            domains: vec![s("cli-devtools")],
            architecture: Some(s("cli-library")),
            jigs: vec![s("rust")],
            layers: vec![
                layer("core", "src/core/**", true),
                layer("adapters", "src/adapters/**", false),
            ],
            allowed_edges: vec![[s("adapters"), s("core")]],
            forbidden_edges: vec![[s("core"), s("adapters")]],
            forbidden_core_imports: vec![s("std::fs"), s("rusqlite")],
            max_file_lines: Some(500),
            max_files_per_worker: Some(15),
        },
        tickets: vec![
            ticket("t1", 1, "src/core/ledger.rs", &[]),
            ticket("t2", 1, "src/core/config.rs", &[]),
            ticket("t3", 2, "src/adapters/store.rs", &["t1"]),
        ],
    }
}

pub(super) fn valid_spec_strat() -> impl Strategy<Value = BlueprintSpec> {
    let kind = prop_oneof![
        Just(BlueprintKind::Greenfield),
        Just(BlueprintKind::Feature)
    ];
    let tier = prop_oneof![
        Just(ProofTier::Fast),
        Just(ProofTier::Standard),
        Just(ProofTier::Formal)
    ];
    let posture = prop_oneof![Just(RepoPosture::Greenfield), Just(RepoPosture::Brownfield)];
    (
        "[a-z0-9][a-z0-9_-]{0,20}",
        kind,
        tier,
        posture,
        1usize..=6usize,
        prop::option::of(200usize..=800usize),
        prop::option::of(5usize..=30usize),
    )
        .prop_map(|(slug, kind, tier, posture, count, max_l, max_f)| {
            let mut sp = sample_spec(&slug, kind);
            sp.rules.proof_tier = tier;
            sp.rules.posture = posture;
            sp.rules.max_file_lines = max_l;
            sp.rules.max_files_per_worker = max_f;
            sp.tickets = (0..count)
                .map(|i| {
                    let w = u32::try_from(i / 2 + 1).expect("wave");
                    let mut tk =
                        ticket(&format!("t{}", i + 1), w, &format!("src/s{i}/mod.rs"), &[]);
                    if i >= 2 {
                        tk.depends_on.push(format!("t{}", i - 1));
                    }
                    tk.proof_tier = tier;
                    tk
                })
                .collect();
            sp
        })
}

pub(super) fn check_toml_fields(
    sp: &BlueprintSpec,
    cfg: &ProjectConfig,
) -> Result<(), TestCaseError> {
    let expected_posture = if sp.kind == BlueprintKind::Greenfield {
        RepoPosture::Greenfield
    } else {
        sp.rules.posture
    };
    prop_assert_eq!(cfg.project.posture, expected_posture);
    prop_assert_eq!(cfg.project.proof_tier, sp.rules.proof_tier);
    prop_assert_eq!(&cfg.project.domains, &sp.rules.domains);
    prop_assert_eq!(&cfg.project.architecture, &sp.rules.architecture);
    let parsed_jigs: Vec<&str> = cfg.project.jigs.iter().map(|j| j.kind.as_str()).collect();
    let expected_jigs: Vec<&str> = sp.rules.jigs.iter().map(String::as_str).collect();
    prop_assert_eq!(parsed_jigs, expected_jigs);
    prop_assert_eq!(cfg.boundaries.layers.len(), sp.rules.layers.len());
    for (got, want) in cfg.boundaries.layers.iter().zip(&sp.rules.layers) {
        prop_assert_eq!(&got.name, &want.name);
        prop_assert_eq!(&got.paths, &want.paths);
        prop_assert_eq!(got.pure, want.pure);
    }
    prop_assert_eq!(&cfg.boundaries.allowed_edges, &sp.rules.allowed_edges);
    prop_assert_eq!(&cfg.boundaries.forbidden_edges, &sp.rules.forbidden_edges);
    prop_assert_eq!(
        &cfg.boundaries.forbidden_core_imports,
        &sp.rules.forbidden_core_imports
    );
    prop_assert_eq!(cfg.blast_radius.max_file_lines, sp.rules.max_file_lines);
    prop_assert_eq!(
        cfg.blast_radius.max_files_per_worker,
        sp.rules.max_files_per_worker
    );
    Ok(())
}
