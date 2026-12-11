//! Stateful Hub lifecycle proof tests for T1 (`INV-B4`, `INV-B5`).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::Utc;
use serde_json::json;

use swarm_runner::adapters::broker::SwarmBroker;
use swarm_runner::adapters::hub::{AdvisorStore, HubEvent, RunRecord, SwarmHub};
use swarm_runner::core::advisor::BriefStatus;
use swarm_runner::core::integrations::{GitHubRepoBinding, RepoIntegrationsConfig};
use swarm_runner::core::types::{MemberName, ProofTier, WorkflowMode};

use crate::batch_support::{BatchHubHarness, NoopExec, channels_map, read_plan};

fn seed_legacy_run(
    hub: &SwarmHub<NoopExec>,
    repo_dir: &Path,
    run_id: &str,
    title: &str,
    status: &str,
    tier: ProofTier,
) -> PathBuf {
    let run_dir = repo_dir.join(".swarm").join("runs").join(run_id);
    {
        let (broker, _) =
            SwarmBroker::open_for_hub(repo_dir.to_path_buf(), run_dir.clone(), hub.hub_home())
                .expect("legacy broker");
        broker.set_proof_tier(tier).expect("tier");
        broker
            .set_workflow_mode(WorkflowMode::Standard)
            .expect("mode");
        broker
            .set_title(&MemberName::coordinator(), title)
            .expect("title");
        broker
            .post_message(&MemberName::coordinator(), Some("main"), "[fyi] Legacy.")
            .expect("post");
    }
    AdvisorStore::open(repo_dir)
        .expect("store")
        .upsert_run_record(&RunRecord {
            run_id: run_id.to_owned(),
            title: title.to_owned(),
            goal: format!("# {title}\n\nLegacy single-brief goal."),
            run_dir: run_dir.to_string_lossy().into_owned(),
            proof_tier: tier,
            workflow_mode: WorkflowMode::Standard,
            status: status.to_owned(),
            started_at_utc: Utc::now().to_rfc3339(),
            finished_at_utc: Some(Utc::now().to_rfc3339()),
            summary: "Legacy single-brief run.".to_owned(),
        })
        .expect("upsert");
    run_dir
}

#[tokio::test]
async fn inv_b4_single_brief_launch_matches_batch_of_one_and_persists_inline_edits() {
    let h = BatchHubHarness::start(true).await;
    let (ra, rb) = (
        h.register_path(&h.repo_dir).await,
        h.register_path(&h.repo_b).await,
    );
    let dec = vec!["No deps".to_owned()];
    let ba = h
        .hub
        .create_brief_proposal(
            &ra,
            "Add Export Filter",
            "Filter rows.",
            &dec,
            ProofTier::Standard,
        )
        .expect("ba");
    let bb = h
        .hub
        .create_brief_proposal(
            &rb,
            "Add Export Filter",
            "Filter rows.",
            &dec,
            ProofTier::Standard,
        )
        .expect("bb");

    let mut events = h.hub.subscribe_events();
    let run_a = h
        .hub
        .launch_brief(&ra, &ba.id, None, None, None)
        .expect("launch_brief");
    assert_eq!(
        (run_a.title.as_str(), run_a.proof_tier, run_a.workflow_mode),
        (
            "Add Export Filter",
            ProofTier::Standard,
            WorkflowMode::Standard
        )
    );
    assert!(
        run_a.goal.contains("# Campaign: Add Export Filter")
            && run_a.goal.contains("#t1-add-export-filter")
            && run_a.goal.contains("No deps")
    );

    let resp_b = h
        .post(
            &format!("/api/repos/{rb}/briefs/launch-group"),
            &json!({ "brief_ids": [bb.id] }),
        )
        .await;
    assert_eq!(resp_b.status(), 200);
    let run_b: RunRecord = resp_b.json().await.expect("run_b");
    assert_eq!(
        (run_b.title.as_str(), run_b.proof_tier, run_b.workflow_mode),
        (run_a.title.as_str(), run_a.proof_tier, run_a.workflow_mode)
    );

    let br_a = h.hub.resolve_run_broker(&ra, &run_a.run_id).expect("br_a");
    let br_b = h.hub.resolve_run_broker(&rb, &run_b.run_id).expect("br_b");
    assert_eq!(channels_map(&br_a), channels_map(&br_b));
    assert_eq!(
        br_a.get_tickets().expect("tk_a"),
        br_b.get_tickets().expect("tk_b")
    );
    let (pa, pb) = (read_plan(&run_a.run_dir), read_plan(&run_b.run_dir));
    assert_eq!(
        (&pa.goal.title, &pa.tasks, &pa.threads),
        (&pb.goal.title, &pb.tasks, &pb.threads)
    );
    assert_eq!(
        (
            pa.tracks.len(),
            pa.tracks[0].ticket_id.as_str(),
            pa.tracks[0].brief_id.as_str()
        ),
        (1, "t1", ba.id.as_str())
    );
    let (va, vb) = (
        h.hub.run_view(&ra, &run_a.run_id).expect("va"),
        h.hub.run_view(&rb, &run_b.run_id).expect("vb"),
    );
    assert_eq!(
        (va.progress.tickets.len(), va.progress.counts),
        (vb.progress.tickets.len(), vb.progress.counts)
    );

    // Inline overrides + GitHub PR-per-swarm augmentation via HTTP `/briefs/{id}/launch`
    h.stop_and_wait(&ra).await;
    let store_a = AdvisorStore::open(&h.repo_dir).expect("store_a");
    store_a
        .save_repo_integrations(&RepoIntegrationsConfig {
            github: Some(GitHubRepoBinding {
                owner: "acme".into(),
                repo: "widgets".into(),
                pr_per_swarm: true,
                draft_pr_default: true,
                base_branch: Some("main".into()),
                auto_detected: false,
                ..Default::default()
            }),
            linear: None,
        })
        .expect("save gh");
    let b_ed = h.brief(&ra, "Draft Title", "Draft goal.", ProofTier::Standard);
    while events.try_recv().is_ok() {}

    let ed_resp = h
        .post(
            &format!("/api/repos/{ra}/briefs/{}/launch", b_ed.id),
            &json!({ "title": "Edited Export Engine", "goal": "Build edited engine.", "proof_tier": "formal", "workflow_mode": "quick_fix" }),
        )
        .await;
    assert_eq!(ed_resp.status(), 200);
    let ed_run: RunRecord = ed_resp.json().await.expect("ed_run");
    assert_eq!(
        (
            ed_run.title.as_str(),
            ed_run.proof_tier,
            ed_run.workflow_mode
        ),
        (
            "Edited Export Engine",
            ProofTier::Formal,
            WorkflowMode::QuickFix
        )
    );
    assert!(
        ed_run.goal.contains("Build edited engine.")
            && ed_run.goal.contains("## GitHub PR-per-Swarm Target")
    );
    let ed_ch: BTreeSet<_> =
        channels_map(&h.hub.resolve_run_broker(&ra, &ed_run.run_id).expect("br"))
            .into_keys()
            .collect();
    assert!(ed_ch.contains("t1-edited-export-engine"));
    let saved = store_a.get_brief_proposal(&b_ed.id).expect("saved");
    assert_eq!(
        (saved.status, saved.title.as_str(), saved.proof_tier),
        (
            BriefStatus::Launched,
            "Edited Export Engine",
            ProofTier::Formal
        )
    );
    let mut saw_ev = false;
    while let Ok(ev) = events.try_recv() {
        if let HubEvent::BriefUpdated { repo_id, brief } = ev
            && repo_id == ra
            && brief.id == b_ed.id
            && brief.status == BriefStatus::Launched
        {
            saw_ev = true;
        }
    }
    assert!(saw_ev);

    // Boundary rejections on launch-group: 0 briefs, 17 briefs, dismissed brief
    h.stop_and_wait(&rb).await;
    let extra: Vec<_> = (1..=17)
        .map(|i| h.brief(&rb, &format!("I{i}"), &format!("G{i}"), ProofTier::Standard))
        .collect();
    let dis = h.brief(&rb, "Old", "Dismiss", ProofTier::Fast);
    h.hub.dismiss_brief(&rb, &dis.id).expect("dismiss");
    let path_b = format!("/api/repos/{rb}/briefs/launch-group");
    for (lbl, body) in [
        ("0 briefs", json!({ "brief_ids": [] })),
        (
            "17 briefs",
            json!({ "brief_ids": extra.iter().map(|b| &b.id).collect::<Vec<_>>() }),
        ),
        ("dismissed", json!({ "brief_ids": [dis.id] })),
    ] {
        assert_eq!(h.post(&path_b, &body).await.status(), 400, "{lbl}");
        assert!(!h.hub.has_active_swarm(&rb), "{lbl}");
    }
    let store_b = AdvisorStore::open(&h.repo_b).expect("store_b");
    assert!(extra.iter().all(|b| store_b.get_brief_proposal(&b.id).expect("get").status == BriefStatus::Pending));
    h.stop_and_wait(&ra).await;
}

#[tokio::test]
async fn inv_b5_resumes_legacy_single_brief_run_without_tickets_meta_or_plan_json() {
    let h = BatchHubHarness::start(false).await;
    let repo_id = h.register_path(&h.repo_dir).await;
    let legacy_id = "run-legacy-single-0001";
    let legacy_dir = seed_legacy_run(
        &h.hub,
        &h.repo_dir,
        legacy_id,
        "Legacy Solo",
        "interrupted",
        ProofTier::Standard,
    );
    assert!(legacy_dir.join("run.db").is_file() && !legacy_dir.join("plan.json").exists());

    let resumed = h
        .hub
        .resume_run(&repo_id, legacy_id)
        .expect("resume legacy");
    assert_eq!(
        (resumed.run_id.as_str(), resumed.status.as_str()),
        (legacy_id, "running")
    );
    let live = h.hub.run_view(&repo_id, legacy_id).expect("live run_view");
    assert!(live.live && live.progress.tickets.len() == 1 && live.progress.tickets[0].id == "t1");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while h.exec.recorded.lock().expect("lock").is_empty() {
        assert!(tokio::time::Instant::now() < deadline, "turn timeout");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    h.stop_and_wait(&repo_id).await;

    let done_id = "run-legacy-done-0002";
    let done_dir = seed_legacy_run(
        &h.hub,
        &h.repo_dir,
        done_id,
        "Legacy Done",
        "completed",
        ProofTier::Fast,
    );
    let hist = h.hub.run_view(&repo_id, done_id).expect("hist run_view");
    assert!(!hist.live && hist.status == "completed" && hist.progress.tickets.len() == 1);
    assert!(!done_dir.join("plan.json").exists());
}
