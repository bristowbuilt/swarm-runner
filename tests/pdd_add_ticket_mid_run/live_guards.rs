//! Stateful live refusal guards & zero-mutation proof tests (`INV-A5`).

use swarm_runner::adapters::hub::{AdvisorStore, HubError};
use swarm_runner::core::advisor::BriefStatus;
use swarm_runner::core::ticket::Ticket;
use swarm_runner::core::types::{ProofTier, RoleId, WorkflowMode};

use crate::assert_plain_words_refusal;
use crate::batch_support::{BatchHubHarness, add_worker, channels_map, main_post_count, read_plan};

#[tokio::test]
async fn inv_a5_live_refusal_guards_mutate_nothing_and_allow_merged_overlap() {
    let h = BatchHubHarness::start(false).await;
    let repo_id = h.register_path(&h.repo_dir).await;
    let store = AdvisorStore::open(&h.repo_dir).expect("store");

    let b1 = h.brief(
        &repo_id,
        "Campaign Core",
        "Edit `src/core/campaign.rs`.",
        ProofTier::None,
    );
    let run = h
        .hub
        .launch_brief(&repo_id, &b1.id, None, None, None)
        .expect("launch");
    let broker = h
        .hub
        .resolve_run_broker(&repo_id, &run.run_id)
        .expect("broker");
    add_worker(
        &broker,
        "builder-t1",
        RoleId::Builder,
        "t1-campaign-core",
        vec!["src/core/campaign.rs".into()],
        Some("t1"),
    );

    let overlap = h.brief(
        &repo_id,
        "Overlapping",
        "Modify `src/core/campaign.rs` again.",
        ProofTier::None,
    );
    let wrong_tier = h.brief(
        &repo_id,
        "Stateful",
        "Add `src/stateful_only.rs`.",
        ProofTier::Stateful,
    );
    let wrong_mode_raw = h.brief(
        &repo_id,
        "Quick Fix",
        "Fix `src/quick.rs`.",
        ProofTier::None,
    );
    let wrong_mode = h
        .hub
        .set_brief_workflow_mode(&repo_id, &wrong_mode_raw.id, WorkflowMode::QuickFix)
        .expect("qf");
    let dismissed = h.brief(
        &repo_id,
        "Dismissed",
        "Touch `src/dismissed.rs`.",
        ProofTier::None,
    );
    h.hub
        .dismiss_brief(&repo_id, &dismissed.id)
        .expect("dismiss");
    let valid = h.brief(&repo_id, "Clean", "Add `src/clean.rs`.", ProofTier::None);

    let check_refusal =
        |lbl: &str, bid: &str, deps: Option<Vec<String>>, st: BriefStatus, conflict: bool| {
            let before = (
                broker.get_tickets().expect("bt"),
                channels_map(&broker),
                read_plan(&run.run_dir),
                main_post_count(&broker),
            );
            let err = h
                .hub
                .add_ticket_to_running_batch(&repo_id, &run.run_id, bid, deps)
                .expect_err(lbl);
            if conflict {
                assert!(
                    matches!(err, HubError::BatchAddConflict(_)),
                    "{lbl}: {err:?}"
                );
            }
            assert_plain_words_refusal(&err.to_string(), lbl);
            assert_eq!(
                (
                    broker.get_tickets().expect("at"),
                    channels_map(&broker),
                    read_plan(&run.run_dir),
                    main_post_count(&broker)
                ),
                before,
                "{lbl}"
            );
            assert_eq!(
                store.get_brief_proposal(bid).expect("b").status,
                st,
                "{lbl}"
            );
        };

    for (lbl, bid, deps, st, conflict) in [
        (
            "overlap",
            overlap.id.as_str(),
            None,
            BriefStatus::Pending,
            true,
        ),
        (
            "tier",
            wrong_tier.id.as_str(),
            None,
            BriefStatus::Pending,
            true,
        ),
        (
            "mode",
            wrong_mode.id.as_str(),
            None,
            BriefStatus::Pending,
            true,
        ),
        (
            "dismissed",
            dismissed.id.as_str(),
            None,
            BriefStatus::Dismissed,
            false,
        ),
        (
            "bad dep",
            valid.id.as_str(),
            Some(vec!["t99".into()]),
            BriefStatus::Pending,
            false,
        ),
    ] {
        check_refusal(lbl, bid, deps, st, conflict);
    }

    // Once t1 is merged, overlapping brief succeeds.
    let mut tks = broker.get_tickets().expect("tks");
    tks[0].merged_sha = Some("cafe1234deadbeef".to_owned());
    broker.set_tickets(&tks).expect("mark merged");
    assert_eq!(
        h.hub
            .add_ticket_to_running_batch(&repo_id, &run.run_id, &overlap.id, None)
            .expect("merged ok")
            .ticket_id,
        "t2"
    );

    // 16-ticket cap & final whole-run review (seam-reviewer) & stopped run.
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
    broker.set_tickets(&capped).expect("seed 16");
    check_refusal("16 cap", &valid.id, None, BriefStatus::Pending, true);

    capped.truncate(2);
    broker.set_tickets(&capped).expect("restore 2");
    add_worker(
        &broker,
        "seam-reviewer",
        RoleId::SeamReviewer,
        "main",
        Vec::new(),
        None,
    );
    check_refusal("seam review", &valid.id, None, BriefStatus::Pending, true);

    h.stop_and_wait(&repo_id).await;
    let err = h
        .hub
        .add_ticket_to_running_batch(&repo_id, &run.run_id, &valid.id, None)
        .expect_err("stopped");
    assert!(matches!(err, HubError::BatchAddConflict(_)));
    assert_plain_words_refusal(&err.to_string(), "stopped run");
}
