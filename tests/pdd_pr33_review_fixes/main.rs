//! PDD Contract spec for #33 review fixes (B1, B2, S1–S5, copy fixes, overlap notice).
//!
//! - `INV-33-B1`: Completion gate blocks `[done]` while any ticket has `merged_sha == None` and
//!   never had a builder assigned, reporting `"ticket tN was added but never started"`.
//! - `INV-33-B1-PHASE`: Final-phase check catches 1-ticket `quick_fix` and `design_iteration` runs
//!   where the final auditor `@reviewer` is live on `t1`.
//! - `INV-33-B2`: A refused mid-run add leaves `coordinator.last_read_seq` completely unchanged.
//! - `INV-33-S1`: Per-repo add mutex serializes concurrent disjoint and overlapping adds so at most
//!   one overlapping add succeeds and no `plan.json` track is lost.
//! - `INV-33-S2-S5`: Corrupt `plan.json` refuses mid-run add cleanly without overwriting `plan.json`
//!   or leaving an orphan ticket in the broker.
//! - `INV-33-S3`: Single-brief synthesized coordinator goal omits the whole-run
//!   `@seam-reviewer` / `@qa` review rule; `2..=16`-ticket batches keep it.
//! - `INV-33-S4`: Active legacy pre-Batch runs with no stored tickets refuse mid-run adds cleanly.
//! - `INV-33-COPY-OVERLAP`: Refusals say `"launch it after this run finishes"` (never `"queue"`),
//!   and adding a brief with no file paths includes `"no files detected, overlap not checked"`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::similar_names,
    reason = "PDD proof suite assertions use expect/unwrap/panic for direct counterexample diagnostics"
)]

mod harness;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Barrier};

use chrono::Utc;
use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use tempfile::TempDir;

use swarm_runner::adapters::broker::SwarmBroker;
use swarm_runner::adapters::hub::{AdvisorStore, HubError, RunRecord};
use swarm_runner::core::advisor::{BriefProposal, BriefStatus};
use swarm_runner::core::campaign::{compose_campaign_goal, validate_and_build_campaign};
use swarm_runner::core::providers::ModelsConfig;
use swarm_runner::core::ticket::Ticket;
use swarm_runner::core::types::{MemberName, ProofTier, RoleId, Seq, WorkflowMode};

use harness::{
    LiveHub, add_worker, assert_no_queue_copy, commit_in_worktree, init_git_repo, name, read_plan,
};

#[test]
fn inv_33_b1_completion_gate_blocks_unstarted_added_ticket() {
    let tmp = TempDir::new().expect("tempdir");
    let (repo, run_dir) = (tmp.path().join("repo-b1"), tmp.path().join("run-b1"));
    init_git_repo(&repo);

    let (broker, _) =
        SwarmBroker::open_in_memory_with_models_config(repo, run_dir, ModelsConfig::default())
            .expect("open broker");
    broker
        .set_workflow_mode(WorkflowMode::QuickFix)
        .expect("mode");
    broker.set_proof_tier(ProofTier::None).expect("tier");
    broker
        .set_tickets(&[Ticket::new("t1", "Alpha", WorkflowMode::QuickFix, vec![])])
        .expect("seed t1");

    add_worker(&broker, "builder-t1", RoleId::Builder, Some("t1"));
    add_worker(&broker, "rev-t1", RoleId::Reviewer, Some("t1"));
    commit_in_worktree(&broker, "builder-t1", &["src", "alpha.txt"], "alpha\n");
    broker
        .record_signoff_and_merge(
            &name("rev-t1"),
            Some(&name("builder-t1")),
            false,
            true,
            "ok",
            "",
            vec![],
        )
        .expect("sign and merge t1");
    assert!(broker.get_tickets().expect("tks")[0].merged_sha.is_some());
    assert!(broker.evaluate_completion_gate(None).expect("gate").passed);

    // Append t2 with no builder and merged_sha == None; even with whole-run approval, [done] blocks.
    broker
        .append_ticket(Ticket::new("t2", "Added", WorkflowMode::QuickFix, vec![]))
        .expect("append t2");
    add_worker(&broker, "qa-whole", RoleId::Qa, None);
    let coord = MemberName::coordinator();
    broker.run_checks(&coord, None, true, None).expect("check");
    broker
        .record_signoff_and_merge(&name("qa-whole"), None, true, true, "whole ok", "", vec![])
        .expect("whole run signoff");

    let gate = broker.evaluate_completion_gate(None).expect("gate");
    assert!(!gate.passed, "unstarted added ticket t2 must block gate");
    assert!(
        gate.blockers.iter().any(|b| {
            b.detail.contains("ticket t2 was added but never started")
                || b.title.contains("ticket t2 was added but never started")
        }),
        "expected 'ticket t2 was added but never started', got: {:?}",
        gate.blockers
    );
    let err = broker
        .post_message_with_gate(&coord, Some("main"), "[done] Shipped.", None)
        .expect_err("[done] must be refused while t2 was never started");
    assert!(
        err.to_string()
            .contains("ticket t2 was added but never started"),
        "unexpected refusal: {err}"
    );

    // Once t2 is built, merged, and HEAD is re-signed, the gate passes again.
    add_worker(&broker, "builder-t2", RoleId::Builder, Some("t2"));
    add_worker(&broker, "rev-t2", RoleId::Reviewer, Some("t2"));
    commit_in_worktree(&broker, "builder-t2", &["src", "beta.txt"], "beta\n");
    broker
        .record_signoff_and_merge(
            &name("rev-t2"),
            Some(&name("builder-t2")),
            false,
            true,
            "ok",
            "",
            vec![],
        )
        .expect("sign and merge t2");
    broker.run_checks(&coord, None, true, None).expect("check");
    broker
        .record_signoff_and_merge(&name("qa-whole"), None, true, true, "whole ok", "", vec![])
        .expect("whole run signoff 2");
    assert!(broker.evaluate_completion_gate(None).expect("gate").passed);

    // Adding unstarted t3 blocks [done] naming t3 specifically.
    broker
        .append_ticket(Ticket::new("t3", "Third", WorkflowMode::QuickFix, vec![]))
        .expect("append t3");
    let err3 = broker
        .post_message_with_gate(&coord, Some("main"), "[done] Shipped.", None)
        .expect_err("[done] must be refused while t3 was never started");
    assert!(
        err3.to_string()
            .contains("ticket t3 was added but never started"),
        "expected refusal naming t3, got: {err3}"
    );
}

#[tokio::test]
async fn inv_33_b1_final_phase_blocks_add_in_quick_fix_and_design_iteration_with_reviewer_on_t1() {
    for mode in [WorkflowMode::QuickFix, WorkflowMode::DesignIteration] {
        let h = LiveHub::open(&format!("repo-phase-{}", mode.as_str()));
        let b1 = h.brief_with_mode("Solo Fix", "Touch `src/solo.rs`.", ProofTier::None, mode);
        let run = h.launch(&b1.id);
        let broker = h.broker(&run.run_id);
        add_worker(&broker, "reviewer", RoleId::Reviewer, None);

        let b2 = h.brief_with_mode("Late Add", "Touch `src/late.rs`.", ProofTier::None, mode);
        let err = h
            .hub
            .add_ticket_to_running_batch(&h.repo_id, &run.run_id, &b2.id, None)
            .expect_err(&format!(
                "{}: live @reviewer on t1 must block add",
                mode.as_str()
            ));
        assert!(matches!(err, HubError::BatchAddConflict(_)), "{err:?}");
        assert_no_queue_copy(&err.to_string(), mode.as_str());
        assert_eq!(broker.get_tickets().expect("tks").len(), 1);
        let store = AdvisorStore::open(&h.repo_dir).expect("store");
        assert_eq!(
            store.get_brief_proposal(&b2.id).expect("b2").status,
            BriefStatus::Pending
        );
        h.stop().await;
    }
}

#[tokio::test]
async fn inv_33_b2_refused_mid_run_add_preserves_coordinator_last_read_seq() {
    let h = LiveHub::open("repo-b2");
    let b1 = h.brief("Primary", "Edit `src/primary.rs`.", ProofTier::None);
    let run = h.launch(&b1.id);
    h.wait_coordinator_turns(1).await;

    let broker = h.broker(&run.run_id);
    let coord_seq = |br: &SwarmBroker| -> Seq {
        br.list_members()
            .expect("members")
            .into_iter()
            .find(|m| m.name.is_coordinator())
            .expect("coordinator")
            .last_read_seq
    };

    let before_seq = coord_seq(&broker);
    let fyi = broker
        .post_message(&name("owner"), Some("main"), "[fyi] unread worker status")
        .expect("post fyi");
    assert!(fyi.seq > before_seq);
    assert_eq!(coord_seq(&broker), before_seq);

    let bad = h.brief("Bad Tier", "Edit `src/other.rs`.", ProofTier::Stateful);
    let err = h
        .hub
        .add_ticket_to_running_batch(&h.repo_id, &run.run_id, &bad.id, None)
        .expect_err("incompatible proof tier must be refused");
    assert!(matches!(err, HubError::BatchAddConflict(_)));

    let after_seq = coord_seq(&broker);
    assert_eq!(
        after_seq, before_seq,
        "refused mid-run add must not advance coordinator.last_read_seq (was {before_seq}, became {after_seq})"
    );
    assert_no_queue_copy(&err.to_string(), "B2 refusal");
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inv_33_s1_concurrent_adds_serialize_overlap_and_preserve_plan_tracks() {
    let h = LiveHub::open("repo-s1");
    let b1 = h.brief("Initial", "Edit `src/init.rs`.", ProofTier::None);
    let run = h.launch(&b1.id);
    let broker = h.broker(&run.run_id);

    let d1 = h.brief("Disjoint A", "Edit `src/disjoint_a.rs`.", ProofTier::None);
    let d2 = h.brief("Disjoint B", "Edit `src/disjoint_b.rs`.", ProofTier::None);
    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for bid in [d1.id, d2.id] {
        let (hub, repo_id, run_id, b) = (
            Arc::clone(&h.hub),
            h.repo_id.clone(),
            run.run_id.clone(),
            Arc::clone(&barrier),
        );
        handles.push(tokio::task::spawn_blocking(move || {
            b.wait();
            hub.add_ticket_to_running_batch(&repo_id, &run_id, &bid, None)
        }));
    }
    let mut ids = Vec::new();
    for jh in handles {
        ids.push(jh.await.expect("join").expect("disjoint add").ticket_id);
    }
    ids.sort();
    assert_eq!(ids, vec!["t2".to_owned(), "t3".to_owned()]);
    assert_eq!(broker.get_tickets().expect("tks").len(), 3);
    assert_eq!(read_plan(&run.run_dir).tracks.len(), 3);

    let o1 = h.brief(
        "Overlap 1",
        "Modify `src/shared/contested.rs`.",
        ProofTier::None,
    );
    let o2 = h.brief(
        "Overlap 2",
        "Modify `src/shared/contested.rs`.",
        ProofTier::None,
    );
    let barrier2 = Arc::new(Barrier::new(2));
    let mut ov_handles = Vec::new();
    for bid in [o1.id, o2.id] {
        let (hub, repo_id, run_id, b) = (
            Arc::clone(&h.hub),
            h.repo_id.clone(),
            run.run_id.clone(),
            Arc::clone(&barrier2),
        );
        ov_handles.push(tokio::task::spawn_blocking(move || {
            b.wait();
            hub.add_ticket_to_running_batch(&repo_id, &run_id, &bid, None)
        }));
    }
    let (mut ok_count, mut conflict_count) = (0usize, 0usize);
    for jh in ov_handles {
        match jh.await.expect("join") {
            Ok(_) => ok_count += 1,
            Err(HubError::BatchAddConflict(_)) => conflict_count += 1,
            Err(other) => panic!("expected Ok or BatchAddConflict, got {other:?}"),
        }
    }
    assert_eq!((ok_count, conflict_count), (1, 1));
    assert_eq!(broker.get_tickets().expect("tks").len(), 4);
    assert_eq!(read_plan(&run.run_dir).tracks.len(), 4);
    h.stop().await;
}

#[tokio::test]
async fn inv_33_s2_s5_corrupt_plan_json_refuses_add_without_overwriting_or_leaving_orphan_ticket() {
    let h = LiveHub::open("repo-s2");
    let b1 = h.brief("Alpha", "Edit `src/alpha.rs`.", ProofTier::None);
    let run = h.launch(&b1.id);
    let broker = h.broker(&run.run_id);

    let plan_path = PathBuf::from(&run.run_dir).join("plan.json");
    let corrupt = "{not valid plan json";
    std::fs::write(&plan_path, corrupt).expect("corrupt plan.json");

    let b2 = h.brief("Beta", "Edit `src/beta.rs`.", ProofTier::None);
    let err = h
        .hub
        .add_ticket_to_running_batch(&h.repo_id, &run.run_id, &b2.id, None)
        .expect_err("corrupt plan.json must refuse add");
    assert_ne!(err.to_string().trim(), "");
    assert_eq!(std::fs::read_to_string(&plan_path).expect("read"), corrupt);
    assert_eq!(broker.get_tickets().expect("tks").len(), 1);
    let store = AdvisorStore::open(&h.repo_dir).expect("store");
    assert_eq!(
        store.get_brief_proposal(&b2.id).expect("b2").status,
        BriefStatus::Pending
    );
    h.stop().await;
}

fn arb_tier() -> impl Strategy<Value = ProofTier> {
    prop_oneof![
        Just(ProofTier::None),
        Just(ProofTier::Contract),
        Just(ProofTier::Stateful),
        Just(ProofTier::Formal),
    ]
}

fn arb_mode() -> impl Strategy<Value = WorkflowMode> {
    prop_oneof![
        Just(WorkflowMode::Standard),
        Just(WorkflowMode::DesignIteration),
        Just(WorkflowMode::QuickFix),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_0033_F1EE),
        ..ProptestConfig::default()
    })]

    #[test]
    fn inv_33_s3_single_brief_goal_omits_whole_run_review_rule_proptest(
        n in 1usize..=16,
        mode in arb_mode(),
        tier in arb_tier(),
        tag in "[a-z0-9]{4,8}",
    ) {
        let briefs: Vec<_> = (0..n)
            .map(|i| BriefProposal {
                id: format!("b-{tag}-{i}"),
                title: format!("Feature {tag} #{i}"),
                goal: format!("Implement module {tag}_{i}."),
                locked_decisions: vec![format!("Decision-{tag}-{i}")],
                proof_tier: tier,
                workflow_mode: mode,
                status: BriefStatus::Pending,
                launched_run_id: None,
                created_at_utc: "2026-12-08T00:00:00Z".to_owned(),
            })
            .collect();
        let c = validate_and_build_campaign(&briefs, None, &BTreeMap::new()).expect("valid");
        let goal = compose_campaign_goal(&c.title, &c.tickets);
        prop_assert_eq!(&c.composed_goal, &goal);

        if n == 1 {
            prop_assert!(!goal.contains("@seam-reviewer"), "solo goal: {goal}");
            prop_assert!(!goal.contains("@qa"), "solo goal: {goal}");
            prop_assert!(!goal.contains("whole_run:true"), "solo goal: {goal}");
        } else {
            prop_assert!(goal.contains("whole_run:true"), "batch goal: {goal}");
            prop_assert!(goal.contains("@qa"), "batch goal: {goal}");
            let expected = if mode == WorkflowMode::Standard {
                "@seam-reviewer"
            } else {
                "@reviewer"
            };
            prop_assert!(goal.contains(expected), "batch goal missing {expected}: {goal}");
        }
    }
}

#[tokio::test]
async fn inv_33_s4_legacy_pre_batch_run_without_stored_tickets_refuses_mid_run_add() {
    let h = LiveHub::open("repo-s4");
    let legacy_id = "run-legacy-prebatch-0001";
    let legacy_dir = h.repo_dir.join(".swarm").join("runs").join(legacy_id);
    {
        let (broker, _) =
            SwarmBroker::open_for_hub(h.repo_dir.clone(), legacy_dir.clone(), h.hub.hub_home())
                .expect("legacy broker");
        broker.set_proof_tier(ProofTier::Contract).expect("tier");
        broker
            .set_workflow_mode(WorkflowMode::Standard)
            .expect("mode");
        broker
            .set_title(&MemberName::coordinator(), "Legacy Solo")
            .expect("title");
        broker
            .post_message(&MemberName::coordinator(), Some("main"), "[fyi] Legacy.")
            .expect("post");
    }
    let store = AdvisorStore::open(&h.repo_dir).expect("store");
    store
        .upsert_run_record(&RunRecord {
            run_id: legacy_id.to_owned(),
            title: "Legacy Solo".to_owned(),
            goal: "Legacy single-brief run.".to_owned(),
            run_dir: legacy_dir.to_string_lossy().into_owned(),
            proof_tier: ProofTier::Contract,
            workflow_mode: WorkflowMode::Standard,
            status: "interrupted".to_owned(),
            started_at_utc: Utc::now().to_rfc3339(),
            finished_at_utc: Some(Utc::now().to_rfc3339()),
            summary: "Legacy run".to_owned(),
        })
        .expect("upsert");

    h.hub
        .resume_run(&h.repo_id, legacy_id)
        .expect("resume legacy");
    let cand = h.brief("Candidate", "Edit `src/candidate.rs`.", ProofTier::Contract);
    let err = h
        .hub
        .add_ticket_to_running_batch(&h.repo_id, legacy_id, &cand.id, None)
        .expect_err("active pre-Batch run without stored tickets must refuse add");
    assert!(matches!(err, HubError::BatchAddConflict(_)), "{err:?}");
    assert_no_queue_copy(&err.to_string(), "S4 legacy pre-Batch");
    assert_eq!(
        store.get_brief_proposal(&cand.id).expect("cand").status,
        BriefStatus::Pending
    );
    assert!(!legacy_dir.join("plan.json").exists());
    h.stop().await;
}

#[tokio::test]
async fn inv_33_overlap_notice_when_brief_names_no_files() {
    let h = LiveHub::open("repo-overlap-notice");
    let b1 = h.brief("Initial", "Edit `src/initial.rs`.", ProofTier::None);
    let run = h.launch(&b1.id);

    let no_files = h.brief(
        "Prose Only",
        "Improve error messages and clarify operator guidance across the workflow.",
        ProofTier::None,
    );
    let added = h
        .hub
        .add_ticket_to_running_batch(&h.repo_id, &run.run_id, &no_files.id, None)
        .expect("add prose-only brief");
    let json = serde_json::to_string(&added).expect("serialize");
    assert!(
        json.to_ascii_lowercase()
            .contains("no files detected, overlap not checked"),
        "expected no-files overlap notice in response: {json}"
    );

    let with_files = h.brief(
        "Scoped",
        "Update `src/scoped/mod.rs` helper.",
        ProofTier::None,
    );
    let added2 = h
        .hub
        .add_ticket_to_running_batch(&h.repo_id, &run.run_id, &with_files.id, None)
        .expect("add file-scoped brief");
    let json2 = serde_json::to_string(&added2).expect("serialize");
    assert!(
        !json2
            .to_ascii_lowercase()
            .contains("no files detected, overlap not checked"),
        "must omit no-files notice when files are named: {json2}"
    );
    h.stop().await;
}
