use std::collections::BTreeMap;

use proptest::prelude::*;
use swarm_core::error::CoreError;
use swarm_core::ids::{CommitSha, MemberName, SpecId, TicketId};
use swarm_core::paths::{is_code_tree_excluded, paths_overlap, verify_owned_paths};
use swarm_core::ports::{
    ConfigLayer, DriverKind, EffectiveConfig, RoleModelOverride, merge_config_layers,
};
use swarm_core::spec::{
    CriterionVerdict, RedTestEvidence, SpecRecord, SpecVerdict, check_non_hollow_test_source,
};
use swarm_core::ticket::{
    MAX_BATCH_TICKETS, Ticket, TicketDag, TicketState, compose_ticket_prompt,
};
use swarm_core::types::{Rigour, RoleId, SandboxMode};

fn ticket(id: &str, owned: &[&str], deps: &[&str]) -> Result<Ticket, CoreError> {
    Ok(Ticket {
        id: TicketId::parse(id)?,
        title: format!("Title {id}"),
        goal: format!("Goal for {id}"),
        state: TicketState::WaitingDeps,
        owned_paths: owned.iter().map(|s| (*s).to_owned()).collect(),
        depends_on: deps
            .iter()
            .map(|s| TicketId::parse(s))
            .collect::<Result<Vec<_>, _>>()?,
        base_sha: None,
        head_sha: None,
        merged_sha: None,
        revision_count: 0,
    })
}

#[test]
fn dag_rejects_cycles_unknown_deps_limit_empty_and_parallel_overlaps()
-> Result<(), Box<dyn std::error::Error>> {
    // Unknown dependency.
    assert!(matches!(
        TicketDag::new(vec![ticket("t1", &["src/a.rs"], &["missing"])?]),
        Err(CoreError::UnknownTicket(_))
    ));

    // Cyclic dependency.
    assert!(matches!(
        TicketDag::new(vec![
            ticket("t1", &["src/a.rs"], &["t2"])?,
            ticket("t2", &["src/b.rs"], &["t1"])?,
        ]),
        Err(CoreError::CyclicDependency { .. })
    ));

    // > 16 tickets rejected.
    let mut too_many = Vec::new();
    for i in 0..=MAX_BATCH_TICKETS {
        too_many.push(ticket(&format!("t{i}"), &[&format!("src/f{i}.rs")], &[])?);
    }
    assert!(matches!(
        TicketDag::new(too_many),
        Err(CoreError::InvalidConfig(_))
    ));

    // Empty owned_paths rejected.
    assert!(matches!(
        TicketDag::new(vec![ticket("t1", &[], &[])?]),
        Err(CoreError::InvalidConfig(_))
    ));

    // Parallel overlapping paths rejected.
    assert!(matches!(
        TicketDag::new(vec![
            ticket("t1", &["src/core/**"], &[])?,
            ticket("t2", &["src/core/mod.rs"], &[])?,
        ]),
        Err(CoreError::PathOverlap { .. })
    ));

    // Dependent overlapping paths ALLOWED because t2 waits for t1 to merge.
    let dag = TicketDag::new(vec![
        ticket("t1", &["src/core/**"], &[])?,
        ticket("t2", &["src/core/mod.rs"], &["t1"])?,
    ])?;
    assert_eq!(dag.tickets().len(), 2);
    Ok(())
}

#[test]
fn owned_paths_and_code_tree_exclusions_protect_swarm_config() {
    // Wildcard src/** must not allow mutating .swarm/jigs/rust/check or .swarm.toml.
    let bad_swarm = verify_owned_paths(&[".swarm/jigs/rust/check".to_owned()], &["**".to_owned()]);
    assert!(bad_swarm.is_err());

    let bad_toml = verify_owned_paths(&[".swarm.toml".to_owned()], &["**".to_owned()]);
    assert!(bad_toml.is_err());

    // Explicit .swarm/formal/** ownership succeeds.
    assert!(
        verify_owned_paths(
            &[".swarm/formal/Spec.tla".to_owned()],
            &[".swarm/formal/**".to_owned()],
        )
        .is_ok()
    );

    assert!(is_code_tree_excluded(".swarm/formal/Spec.tla"));
    assert!(is_code_tree_excluded(".swarm/bench/hotpath/bench"));
    assert!(!is_code_tree_excluded("src/lib.rs"));
}

#[test]
fn ticket_prompt_is_strictly_scoped_to_ticket_and_direct_deps()
-> Result<(), Box<dyn std::error::Error>> {
    let t1 = ticket("t1", &["src/a.rs"], &[])?;
    let t2 = ticket("t2", &["src/b.rs"], &["t1"])?;
    let t3 = ticket("t3", &["src/c.rs"], &[])?;
    let all = vec![t1, t2.clone(), t3];

    let prompt = compose_ticket_prompt(&t2, &all);
    assert!(prompt.contains("Goal for t2"));
    assert!(prompt.contains("Title t1"));
    assert!(!prompt.contains("Goal for t1"));
    assert!(!prompt.contains("t3"));
    Ok(())
}

#[test]
fn spec_verdict_enforces_three_points_separation_and_anti_hollow()
-> Result<(), Box<dyn std::error::Error>> {
    let mut spec = SpecRecord::new_draft(
        SpecId::parse("spec-1")?,
        TicketId::parse("t1")?,
        1,
        MemberName::parse("spec-author")?,
        CommitSha::parse("aaaaaaa")?,
        &["tests/spec.rs".to_owned()],
        vec!["no ui".to_owned()],
    )?;
    spec.record_red_test(RedTestEvidence {
        compiled: true,
        total_tests: 1,
        failed_tests: 1,
        non_hollow: true,
        detail: "failed as expected".to_owned(),
    })?;

    // Author cannot review own spec.
    assert!(matches!(
        spec.record_verdict(
            SpecVerdict {
                correctness: CriterionVerdict::Pass,
                simplicity: CriterionVerdict::Pass,
                scope_fit: CriterionVerdict::Pass,
                reviewer: MemberName::parse("spec-author")?,
                reviewed_at_utc: "2026-12-15T00:00:00Z".to_owned(),
            },
            &[],
        ),
        Err(CoreError::RoleConflict { .. })
    ));

    // Revise on Simplicity blocks lock().
    spec.record_verdict(
        SpecVerdict {
            correctness: CriterionVerdict::Pass,
            simplicity: CriterionVerdict::Revise("overengineered trait layer".to_owned()),
            scope_fit: CriterionVerdict::Pass,
            reviewer: MemberName::parse("spec-rev")?,
            reviewed_at_utc: "2026-12-15T00:00:00Z".to_owned(),
        },
        &[],
    )?;
    let mut hashes = BTreeMap::new();
    hashes.insert("tests/spec.rs".to_owned(), "sha256".to_owned());
    assert!(matches!(
        spec.lock(hashes.clone()),
        Err(CoreError::SpecNotLocked(_))
    ));

    // All three Pass -> lock succeeds and blocks author/reviewer from building.
    spec.record_verdict(
        SpecVerdict {
            correctness: CriterionVerdict::Pass,
            simplicity: CriterionVerdict::Pass,
            scope_fit: CriterionVerdict::Pass,
            reviewer: MemberName::parse("spec-rev")?,
            reviewed_at_utc: "2026-12-15T00:00:01Z".to_owned(),
        },
        &[],
    )?;
    spec.lock(hashes)?;
    assert!(matches!(
        spec.validate_builder_assignment(&MemberName::parse("spec-author")?),
        Err(CoreError::RoleConflict { .. })
    ));
    assert!(matches!(
        spec.validate_builder_assignment(&MemberName::parse("spec-rev")?),
        Err(CoreError::RoleConflict { .. })
    ));
    spec.validate_builder_assignment(&MemberName::parse("builder-1")?)?;

    // Anti-hollow checks reject empty and trivial tautologies.
    assert!(check_non_hollow_test_source("tests/a.rs", "fn f() {}").is_err());
    assert!(
        check_non_hollow_test_source("tests/a.rs", "#[test] fn f() { assert!(true); }").is_err()
    );
    assert!(
        check_non_hollow_test_source("tests/a.rs", "#[test] fn f() { assert_eq!(add(1, 2), 3); }")
            .is_ok()
    );
    Ok(())
}

#[test]
fn hierarchical_config_deep_merges_without_shadowing() {
    let base = EffectiveConfig::default();
    let mut global = ConfigLayer {
        max_turns_per_worker: Some(50),
        extra_writable_caches: vec!["~/.cargo".to_owned()],
        ..ConfigLayer::default()
    };
    global.role_models.insert(
        RoleId::Verifier,
        RoleModelOverride {
            driver: DriverKind::CodexCli,
            provider: "codex".to_owned(),
            model: "gpt-5.4".to_owned(),
        },
    );

    let mut repo = ConfigLayer {
        rigour: Some(Rigour::Formal),
        sandbox_mode: Some(SandboxMode::Off),
        extra_writable_caches: vec!["~/.npm".to_owned()],
        ..ConfigLayer::default()
    };
    repo.role_models.insert(
        RoleId::Builder,
        RoleModelOverride {
            driver: DriverKind::ClaudeCli,
            provider: "claude".to_owned(),
            model: "sonnet".to_owned(),
        },
    );

    let merged = merge_config_layers(&base, &global, &repo);
    assert_eq!(merged.rigour, Rigour::Formal);
    assert_eq!(merged.sandbox_mode, SandboxMode::Off);
    assert_eq!(merged.budget.max_turns_per_worker, 50);
    assert_eq!(merged.extra_writable_caches, vec!["~/.cargo", "~/.npm"]);
    assert!(merged.role_models.contains_key(&RoleId::Verifier));
    assert!(merged.role_models.contains_key(&RoleId::Builder));
}

proptest! {
    #[test]
    fn paths_overlap_is_symmetric(
        a in "[a-z0-9_]{1,8}(/[a-z0-9_]{1,8}){0,3}",
        b in "[a-z0-9_]{1,8}(/[a-z0-9_]{1,8}){0,3}",
    ) {
        prop_assert_eq!(paths_overlap(&a, &b), paths_overlap(&b, &a));
        prop_assert!(paths_overlap(&a, &a));
    }

    #[test]
    fn forward_only_dag_never_cycles(edges in proptest::collection::vec((0usize..6, 0usize..6), 0..10)) {
        let mut tickets = Vec::new();
        for i in 0..6 {
            let mut deps = Vec::new();
            for &(u, v) in &edges {
                if v == i && u < i {
                    let Ok(dep) = TicketId::parse(&format!("t{u}")) else {
                        return Err(TestCaseError::fail("bad dep"));
                    };
                    if !deps.contains(&dep) {
                        deps.push(dep);
                    }
                }
            }
            let Ok(id) = TicketId::parse(&format!("t{i}")) else {
                return Err(TestCaseError::fail("bad id"));
            };
            tickets.push(Ticket {
                id,
                title: format!("T{i}"),
                goal: "g".to_owned(),
                state: TicketState::WaitingDeps,
                owned_paths: vec![format!("src/m{i}.rs")],
                depends_on: deps,
                base_sha: None,
                head_sha: None,
                merged_sha: None,
                revision_count: 0,
            });
        }
        prop_assert!(TicketDag::new(tickets).is_ok());
    }
}
