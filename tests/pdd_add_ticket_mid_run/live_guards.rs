//! Stateful live refusal guards & zero-mutation proof tests (`INV-A5`).

use std::collections::BTreeMap;

use swarm_runner::adapters::broker::AddWorkerParams;
use swarm_runner::adapters::hub::{AdvisorStore, HubError};
use swarm_runner::core::advisor::BriefStatus;
use swarm_runner::core::ticket::Ticket;
use swarm_runner::core::types::{
    MemberName, ProofTier, RoleId, SwarmPlan, WorkflowMode, WorkspaceMode,
};

use crate::assert_plain_words_refusal;
use crate::harness::{MidRunHarness, channels_map, main_post_count, read_plan};

#[tokio::test]
async fn inv_a5_live_refusal_guards_mutate_nothing_and_allow_merged_overlap() {
    let h = MidRunHarness::start().await;
    let repo_id = h.register().await;
    let store = AdvisorStore::open(&h.repo_dir).expect("store");

    let b1 = h
        .hub
        .create_brief_proposal(
            &repo_id,
            "Campaign Core",
            "Edit `src/core/campaign.rs`.",
            &[],
            ProofTier::None,
        )
        .expect("b1");
    let run = h
        .hub
        .launch_brief(&repo_id, &b1.id, None, None, None)
        .expect("launch none-tier standard batch");
    let broker = h
        .hub
        .resolve_run_broker(&repo_id, &run.run_id)
        .expect("broker");
    let coord = MemberName::coordinator();
    broker
        .add_worker_on_ticket(
            &coord,
            AddWorkerParams {
                name: "builder-t1".to_owned(),
                role: RoleId::Builder,
                brief: "Build campaign core".to_owned(),
                model: None,
                workspace: WorkspaceMode::Share,
                channels: vec!["t1-campaign-core".to_owned()],
                fork: None,
                owned_paths: vec!["src/core/campaign.rs".to_owned()],
            },
            Some("t1"),
        )
        .expect("add builder-t1");

    let overlap_brief = h
        .hub
        .create_brief_proposal(
            &repo_id,
            "Overlapping Brief",
            "Modify `src/core/campaign.rs` again.",
            &[],
            ProofTier::None,
        )
        .expect("overlap brief");
    let wrong_tier_brief = h
        .hub
        .create_brief_proposal(
            &repo_id,
            "Stateful Brief",
            "Add `src/stateful_only.rs`.",
            &[],
            ProofTier::Stateful,
        )
        .expect("wrong tier");
    let wrong_mode_raw = h
        .hub
        .create_brief_proposal(
            &repo_id,
            "Quick Fix Brief",
            "Fix `src/quick.rs`.",
            &[],
            ProofTier::None,
        )
        .expect("wrong mode");
    let wrong_mode_brief = h
        .hub
        .set_brief_workflow_mode(&repo_id, &wrong_mode_raw.id, WorkflowMode::QuickFix)
        .expect("set quick_fix");
    let dismissed_brief = h
        .hub
        .create_brief_proposal(
            &repo_id,
            "Dismissed Brief",
            "Touch `src/dismissed.rs`.",
            &[],
            ProofTier::None,
        )
        .expect("dismissed");
    h.hub
        .dismiss_brief(&repo_id, &dismissed_brief.id)
        .expect("dismiss");
    let valid_brief = h
        .hub
        .create_brief_proposal(
            &repo_id,
            "Clean Brief",
            "Add `src/clean.rs`.",
            &[],
            ProofTier::None,
        )
        .expect("clean");

    let assert_no_mutation = |label: &str,
                              before_tickets: &[Ticket],
                              before_ch: &BTreeMap<String, String>,
                              before_plan: &SwarmPlan,
                              before_posts: usize,
                              brief_id: &str,
                              expected_status: BriefStatus| {
        assert_eq!(
            broker.get_tickets().expect("tk"),
            before_tickets,
            "{label}: tickets mutated"
        );
        assert_eq!(
            &channels_map(&broker),
            before_ch,
            "{label}: channels mutated"
        );
        assert_eq!(
            &read_plan(&run.run_dir),
            before_plan,
            "{label}: plan.json mutated"
        );
        assert_eq!(
            main_post_count(&broker),
            before_posts,
            "{label}: #main mutated"
        );
        let b = store.get_brief_proposal(brief_id).expect("brief");
        assert_eq!(b.status, expected_status, "{label}: brief status mutated");
    };

    let checks: Vec<(&str, &str, Option<Vec<String>>, BriefStatus, bool)> = vec![
        (
            "overlap unmerged",
            &overlap_brief.id,
            None,
            BriefStatus::Pending,
            true,
        ),
        (
            "proof tier mismatch",
            &wrong_tier_brief.id,
            None,
            BriefStatus::Pending,
            true,
        ),
        (
            "workflow mode mismatch",
            &wrong_mode_brief.id,
            None,
            BriefStatus::Pending,
            true,
        ),
        (
            "dismissed brief",
            &dismissed_brief.id,
            None,
            BriefStatus::Dismissed,
            false,
        ),
        (
            "unknown dep",
            &valid_brief.id,
            Some(vec!["t99".to_owned()]),
            BriefStatus::Pending,
            false,
        ),
    ];
    for (label, bid, deps, expected_st, expect_conflict) in checks {
        let bt = broker.get_tickets().expect("bt");
        let bc = channels_map(&broker);
        let bp = read_plan(&run.run_dir);
        let bm = main_post_count(&broker);

        let err = h
            .hub
            .add_ticket_to_running_batch(&repo_id, &run.run_id, bid, deps)
            .expect_err(&format!("{label} must be refused"));
        if expect_conflict {
            assert!(
                matches!(err, HubError::BatchAddConflict(_)),
                "{label}: expected BatchAddConflict, got {err:?}"
            );
        }
        let msg = err.to_string();
        assert_plain_words_refusal(&msg, label);
        if label == "overlap unmerged" {
            assert!(
                msg.contains("t1") && msg.contains("src/core/campaign.rs"),
                "overlap error must name t1 and src/core/campaign.rs: {msg}"
            );
        }
        assert_no_mutation(label, &bt, &bc, &bp, bm, bid, expected_st);
    }

    // Positive overlap case: once t1 is merged, adding overlap_brief MUST succeed.
    let mut tks = broker.get_tickets().expect("tks");
    tks[0].merged_sha = Some("cafe1234deadbeef".to_owned());
    broker.set_tickets(&tks).expect("mark t1 merged");
    let merged_ok = h
        .hub
        .add_ticket_to_running_batch(&repo_id, &run.run_id, &overlap_brief.id, None)
        .expect("overlap with already-merged t1 must succeed");
    assert_eq!(merged_ok.ticket_id, "t2");

    // Guard 1 (16-ticket cap): fill tickets to 16 and verify 17th is refused with zero side effects.
    let mut capped = broker.get_tickets().expect("capped");
    while capped.len() < 16 {
        let n = capped.len() + 1;
        capped.push(Ticket::new(
            &format!("t{n}"),
            &format!("Fill {n}"),
            WorkflowMode::Standard,
            Vec::new(),
        ));
    }
    broker.set_tickets(&capped).expect("seed 16 tickets");
    let bt = broker.get_tickets().expect("bt");
    let bc = channels_map(&broker);
    let bp = read_plan(&run.run_dir);
    let bm = main_post_count(&broker);
    let cap_err = h
        .hub
        .add_ticket_to_running_batch(&repo_id, &run.run_id, &valid_brief.id, None)
        .expect_err("17th ticket must be refused");
    assert!(matches!(cap_err, HubError::BatchAddConflict(_)));
    assert_plain_words_refusal(&cap_err.to_string(), "live 16-ticket cap");
    assert_no_mutation(
        "live cap",
        &bt,
        &bc,
        &bp,
        bm,
        &valid_brief.id,
        BriefStatus::Pending,
    );

    // Guard 2 (final whole-run review via seam-reviewer): refused with zero side effects.
    capped.truncate(2);
    broker.set_tickets(&capped).expect("restore 2 tickets");
    broker
        .add_worker_on_ticket(
            &coord,
            AddWorkerParams {
                name: "seam-reviewer".to_owned(),
                role: RoleId::SeamReviewer,
                brief: "Final whole-run audit".to_owned(),
                model: None,
                workspace: WorkspaceMode::Inherit,
                channels: vec!["main".to_owned()],
                fork: None,
                owned_paths: Vec::new(),
            },
            None,
        )
        .expect("add seam-reviewer");
    let bt = broker.get_tickets().expect("bt");
    let bc = channels_map(&broker);
    let bp = read_plan(&run.run_dir);
    let bm = main_post_count(&broker);
    let rev_err = h
        .hub
        .add_ticket_to_running_batch(&repo_id, &run.run_id, &valid_brief.id, None)
        .expect_err("final whole-run review must refuse new tickets");
    assert!(matches!(rev_err, HubError::BatchAddConflict(_)));
    assert_plain_words_refusal(&rev_err.to_string(), "live final review");
    assert_no_mutation(
        "live final review",
        &bt,
        &bc,
        &bp,
        bm,
        &valid_brief.id,
        BriefStatus::Pending,
    );

    // Guard 2 (stopped/closing run): refused with zero side effects.
    h.stop_and_wait(&repo_id).await;
    let stopped_err = h
        .hub
        .add_ticket_to_running_batch(&repo_id, &run.run_id, &valid_brief.id, None)
        .expect_err("stopped run must refuse new tickets");
    assert!(matches!(stopped_err, HubError::BatchAddConflict(_)));
    assert_plain_words_refusal(&stopped_err.to_string(), "stopped run");
    assert_eq!(
        store
            .get_brief_proposal(&valid_brief.id)
            .expect("still pending")
            .status,
        BriefStatus::Pending
    );
}
