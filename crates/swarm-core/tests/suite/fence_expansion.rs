//! Unit/state-machine tests for bounded `TicketFenceExpanded` (`DF-1`).

use swarm_core::error::CoreError;
use swarm_core::gates::{DecisionCard, DecisionKind, DecisionStatus};
use swarm_core::ids::DecisionCardId;
use swarm_core::paths::verify_owned_paths;
use swarm_core::scheduler::{
    MAX_FENCE_EXPANSION_PATHS_PER_CALL, MAX_TICKET_OWNED_PATHS, RunSnapshot, RunState,
    SchedulerAction, SchedulerEvent, StepRerun,
};
use swarm_core::spec::SpecState;
use swarm_core::ticket::TicketState;
use swarm_core::types::{Rigour, RoleId};

use crate::support::{
    R, adv, commit, finish_ticket, launch, lock_spec, sha, snapshot, ticket, tid, two_families,
};

fn expand(
    snap: &mut RunSnapshot,
    ticket_id: &str,
    add_paths: &[&str],
    reason: &str,
    frozen_paths: &[&str],
    protected_check_paths: &[&str],
) -> Result<Vec<SchedulerAction>, CoreError> {
    adv(
        snap,
        SchedulerEvent::TicketFenceExpanded {
            ticket_id: tid(ticket_id)?,
            add_paths: add_paths.iter().map(|s| (*s).to_owned()).collect(),
            reason: reason.to_owned(),
            frozen_paths: frozen_paths.iter().map(|s| (*s).to_owned()).collect(),
            protected_check_paths: protected_check_paths
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
        },
    )
}

fn running_t1() -> R<RunSnapshot> {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/t1.rs"], &[])?])?;
    assert_eq!(snap.tickets[0].state, TicketState::Building);
    Ok(snap)
}

#[test]
fn fence_expansion_happy_path_normalizes_resets_prunes_and_dispatches() -> R {
    let mut snap = running_t1()?;
    let t1 = tid("t1")?;
    // Simulate a previous commit and revision count plus a pending moot env-fault card rerun.
    let _ = commit(&mut snap, "t1", 'a')?;
    snap.tickets[0].state = TicketState::Building;
    snap.tickets[0].revision_count = 2;
    let card_id = DecisionCardId::parse("card-moot")?;
    snap.decisions.push(DecisionCard {
        id: card_id.clone(),
        run_id: snap.run_id.clone(),
        kind: DecisionKind::EnvironmentFault,
        gate_id: None,
        code_tree_oid: None,
        title: "fast check fault".to_owned(),
        body: "transient".to_owned(),
        options: vec!["Approve & Re-run".to_owned()],
        status: DecisionStatus::Pending,
        resolution_choice: None,
        resolution_note: None,
        reruns: vec![StepRerun::new(
            "proof-1".to_owned(),
            SchedulerAction::RunFastCheck {
                ticket_id: t1.clone(),
                commit_sha: sha('a')?,
                uncached: false,
            },
        )],
    });

    let actions = expand(
        &mut snap,
        "t1",
        &["./src//seam.rs"],
        "1-file compile seam",
        &[],
        &[],
    )?;
    assert_eq!(
        actions,
        vec![SchedulerAction::DispatchBuilder { ticket_id: t1 }]
    );
    let updated = &snap.tickets[0];
    assert_eq!(updated.owned_paths, vec!["src/t1.rs", "src/seam.rs"]);
    assert_eq!(updated.head_sha, None);
    assert_eq!(updated.revision_count, 0);
    assert_eq!(
        snap.decisions[0].status,
        DecisionStatus::Approved,
        "moot card rerun should be pruned and auto-resolved"
    );
    Ok(())
}

#[test]
fn fence_expansion_rejects_empty_reason_batch_cap_and_total_cap() -> R {
    let mut snap = running_t1()?;
    assert!(matches!(
        expand(&mut snap, "t1", &[], "reason", &[], &[]),
        Err(CoreError::InvalidConfig(_))
    ));
    assert!(matches!(
        expand(&mut snap, "t1", &["src/seam.rs"], "   ", &[], &[]),
        Err(CoreError::InvalidConfig(_))
    ));
    assert_eq!(MAX_FENCE_EXPANSION_PATHS_PER_CALL, 5);
    assert!(matches!(
        expand(
            &mut snap,
            "t1",
            &[
                "src/a.rs", "src/b.rs", "src/c.rs", "src/d.rs", "src/e.rs", "src/f.rs"
            ],
            "too many",
            &[],
            &[]
        ),
        Err(CoreError::InvalidConfig(_))
    ));

    // Total cap of 32 owned_paths.
    let owned: Vec<String> = (0..31).map(|i| format!("src/p{i}.rs")).collect();
    snap.tickets[0].owned_paths = owned;
    assert_eq!(MAX_TICKET_OWNED_PATHS, 32);
    assert!(matches!(
        expand(
            &mut snap,
            "t1",
            &["src/extra1.rs", "src/extra2.rs"],
            "exceeds 32",
            &[],
            &[]
        ),
        Err(CoreError::InvalidConfig(_))
    ));
    assert_eq!(snap.tickets[0].owned_paths.len(), 31);
    assert!(expand(&mut snap, "t1", &["src/extra1.rs"], "fits 32", &[], &[]).is_ok());
    assert_eq!(snap.tickets[0].owned_paths.len(), 32);
    Ok(())
}

#[test]
fn fence_expansion_rejects_invalid_paths_wildcards_swarm_and_gitattributes() -> R {
    let mut snap = running_t1()?;
    let rejected = [
        "../escape.rs",
        "/abs/path.rs",
        r"C:\win\x.rs",
        ".",
        "",
        "**",
        "*",
        "**/*.rs",
        "*/x.rs",
        ".swarm/**",
        ".swarm/config.toml",
        ".swarm.toml",
        ".SWARM.TOML",
        ".gitattributes",
        "sub/.gitattributes",
        ".GitAttributes",
        ".*",
        "src/*.gitattributes",
        "src/.gitattributes*",
        "src/**",
        "src/*",
    ];
    for bad in rejected {
        let res = expand(&mut snap, "t1", &[bad], "needed", &[], &[]);
        assert!(
            matches!(res, Err(CoreError::InvalidConfig(_))),
            "expected '{bad}' to be rejected, got {res:?}"
        );
    }
    assert_eq!(snap.tickets[0].owned_paths, vec!["src/t1.rs"]);
    assert!(expand(&mut snap, "t1", &["src/*.rs"], "safe glob", &[], &[]).is_ok());
    Ok(())
}

#[test]
fn fence_expansion_rejects_frozen_and_protected_check_paths() -> R {
    let mut snap = running_t1()?;
    for bad in ["frozen/x.rs", "frozen/**", "FROZEN/Y.rs"] {
        let res = expand(&mut snap, "t1", &[bad], "frozen", &["frozen/**"], &[]);
        assert!(
            matches!(res, Err(CoreError::InvalidConfig(_))),
            "frozen check missed '{bad}': {res:?}"
        );
    }
    for bad in [
        "scripts/check.sh",
        "scripts/CHECK.sh",
        "scripts/*.sh",
        "scripts/**",
    ] {
        let res = expand(
            &mut snap,
            "t1",
            &[bad],
            "protected",
            &[],
            &["scripts/check.sh"],
        );
        assert!(
            matches!(res, Err(CoreError::InvalidConfig(_))),
            "protected check missed '{bad}': {res:?}"
        );
    }
    Ok(())
}

#[test]
fn fence_expansion_guards_locked_specs_but_allows_superseded() -> R {
    let mut snap = snapshot(Rigour::Formal, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t1", &["src/t1.rs"], &[])?])?;
    lock_spec(&mut snap, "t1", "spec-1")?;
    let locked_path = snap.specs[0].test_paths[0].clone();
    assert!(matches!(
        expand(&mut snap, "t1", &[&locked_path], "edit spec", &[], &[]),
        Err(CoreError::InvalidConfig(_))
    ));
    let upper = locked_path.to_ascii_uppercase();
    assert!(matches!(
        expand(&mut snap, "t1", &[&upper], "edit spec case", &[], &[]),
        Err(CoreError::InvalidConfig(_))
    ));

    // Once superseded, the path is no longer locked and can be expanded if not otherwise blocked.
    snap.specs[0].state = SpecState::Superseded;
    assert!(expand(&mut snap, "t1", &[&locked_path], "after respec", &[], &[]).is_ok());
    Ok(())
}

#[test]
fn fence_expansion_rejects_duplicates_and_active_overlaps_but_allows_finished_tickets() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    launch(
        &mut snap,
        vec![
            ticket("done", &["src/done.rs"], &[])?,
            ticket("dropped", &["src/dropped.rs"], &[])?,
            ticket("t1", &["src/t1.rs"], &[])?,
            ticket("t2", &["src/t2.rs"], &[])?,
            ticket("seam", &["src/root.rs"], &["t1", "t2"])?,
        ],
    )?;
    finish_ticket(&mut snap, "done", "s-done", 'a')?;
    adv(
        &mut snap,
        SchedulerEvent::TicketCancelled {
            ticket_id: tid("dropped")?,
            actor: swarm_core::controls::Actor::Owner,
        },
    )?;

    // Duplicate of existing owned path or within add_paths (including ASCII case-insensitive).
    assert!(matches!(
        expand(&mut snap, "t1", &["./src/t1.rs"], "dup", &[], &[]),
        Err(CoreError::InvalidConfig(_))
    ));
    assert!(matches!(
        expand(&mut snap, "t1", &["src/T1.rs"], "dup case", &[], &[]),
        Err(CoreError::InvalidConfig(_))
    ));
    assert!(matches!(
        expand(
            &mut snap,
            "t1",
            &["src/x.rs", "./src//x.rs"],
            "dup batch",
            &[],
            &[]
        ),
        Err(CoreError::InvalidConfig(_))
    ));
    assert!(matches!(
        expand(
            &mut snap,
            "t1",
            &["src/Foo.rs", "src/foo.rs"],
            "dup batch case",
            &[],
            &[]
        ),
        Err(CoreError::InvalidConfig(_))
    ));

    // Overlaps Building sibling (`t2`, incl. case-insensitive) and WaitingDeps seam (`seam`).
    assert!(matches!(
        expand(&mut snap, "t1", &["src/t2.rs"], "sibling", &[], &[]),
        Err(CoreError::InvalidConfig(_))
    ));
    assert!(matches!(
        expand(&mut snap, "t1", &["src/T2.rs"], "sibling case", &[], &[]),
        Err(CoreError::InvalidConfig(_))
    ));
    assert!(matches!(
        expand(&mut snap, "t1", &["src/root.rs"], "seam", &[], &[]),
        Err(CoreError::InvalidConfig(_))
    ));

    // Previously owned by Merged (`done`) or Cancelled (`dropped`) ticket is allowed.
    assert!(
        expand(
            &mut snap,
            "t1",
            &["src/done.rs", "src/dropped.rs"],
            "reused from finished tickets",
            &[],
            &[]
        )
        .is_ok()
    );
    Ok(())
}

#[test]
fn fence_expansion_rejects_wrong_run_stage_and_non_mutable_ticket_states() -> R {
    let mut snap = snapshot(Rigour::Fast, &two_families(), &[])?;
    assert!(matches!(
        expand(&mut snap, "t1", &["src/a.rs"], "planning", &[], &[]),
        Err(CoreError::InvalidTransition { .. })
    ));

    launch(
        &mut snap,
        vec![
            ticket("t1", &["src/t1.rs"], &[])?,
            ticket("t2", &["src/t2.rs"], &["t1"])?,
        ],
    )?;
    for non_mutable in [
        TicketState::WaitingDeps,
        TicketState::SpecReview,
        TicketState::DiffReview,
        TicketState::MergeQueued,
        TicketState::Merged,
        TicketState::Cancelled,
    ] {
        snap.tickets[0].state = non_mutable;
        let res = expand(&mut snap, "t1", &["src/seam.rs"], "state check", &[], &[]);
        assert!(
            matches!(res, Err(CoreError::InvalidTransition { .. })),
            "expected state {non_mutable:?} to reject fence expansion, got {res:?}"
        );
    }

    // SpecAuthoring is allowed and emits DispatchSpecAuthor.
    snap.tickets[0].state = TicketState::SpecAuthoring;
    let actions = expand(&mut snap, "t1", &["src/seam.rs"], "spec seam", &[], &[])?;
    assert_eq!(
        actions,
        vec![SchedulerAction::DispatchSpecAuthor {
            ticket_id: tid("t1")?
        }]
    );

    // FinalVerification run stage rejects expansion.
    snap.state = RunState::FinalVerification;
    assert!(matches!(
        expand(&mut snap, "t1", &["src/other.rs"], "wrong stage", &[], &[]),
        Err(CoreError::InvalidTransition { .. })
    ));
    let _ = RoleId::Coordinator;
    Ok(())
}

#[test]
fn plain_folder_fence_expansion_still_blocks_nested_gitattributes_edits() -> R {
    let mut snap = running_t1()?;
    expand(&mut snap, "t1", &["lib"], "module seam", &[], &[])?;
    let owned = &snap.tickets[0].owned_paths;

    let s = |p: &[&str]| p.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
    assert!(verify_owned_paths(&s(&["lib/seam.rs"]), owned).is_ok());
    for bad in [
        "lib/.gitattributes",
        "lib/sub/.gitattributes",
        "lib/.GitAttributes",
        ".gitattributes",
    ] {
        assert!(
            verify_owned_paths(&s(&[bad]), owned).is_err(),
            "expected '{bad}' to be rejected under plain folder ownership {owned:?}"
        );
    }

    assert!(verify_owned_paths(&s(&[".gitattributes"]), &s(&[".gitattributes", "src/**"])).is_ok());
    assert!(verify_owned_paths(&s(&[".GitAttributes"]), &s(&[".gitattributes"])).is_err());
    assert!(verify_owned_paths(&s(&["src/.gitattributes"]), &s(&["src/**"])).is_err());
    Ok(())
}
