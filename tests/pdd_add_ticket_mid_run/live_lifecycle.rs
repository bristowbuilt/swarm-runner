//! Stateful live Hub & Broker append lifecycle proof tests (`INV-A4`).

use std::path::PathBuf;
use std::process::Command;

use tempfile::TempDir;

use swarm_runner::adapters::broker::{AddWorkerParams, SwarmBroker};
use swarm_runner::adapters::config::save_global_models_config;
use swarm_runner::adapters::hub::{AdvisorStore, HubEvent};
use swarm_runner::core::advisor::BriefStatus;
use swarm_runner::core::providers::ModelsConfig;
use swarm_runner::core::ticket::Ticket;
use swarm_runner::core::types::{
    CampaignTrackStatus, MemberName, ProofTier, RoleId, Seq, WorkflowMode, WorkspaceMode,
};

use crate::harness::{MidRunHarness, channels_map, init_git_repo, read_plan};

#[test]
fn inv_a4_broker_append_ticket_is_atomic_and_preserves_existing_state() {
    let tmp = TempDir::new().expect("tempdir");
    let repo_dir = tmp.path().join("repo-atomic");
    let run_dir = repo_dir.join(".swarm").join("runs").join("run-atomic-1");
    let hub_home = tmp.path().join("hub-home");
    init_git_repo(&repo_dir);
    save_global_models_config(&hub_home, &ModelsConfig::default()).expect("save models");

    let (broker, _) = SwarmBroker::open_for_hub(repo_dir, run_dir, &hub_home).expect("open broker");
    let mut t1 = Ticket::new("t1", "Alpha", WorkflowMode::Standard, Vec::new());
    t1.builders
        .push(MemberName::parse_worker("builder-t1").expect("b1"));
    t1.reviewers
        .push(MemberName::parse_worker("reviewer-t1").expect("r1"));
    t1.merged_sha = Some("deadbeef1234".to_owned());
    broker.set_tickets(&[t1.clone()]).expect("seed t1");

    let t2 = Ticket::new("t2", "Beta", WorkflowMode::Standard, vec!["t1".to_owned()]);
    let updated = broker.append_ticket(t2.clone()).expect("append t2");
    assert_eq!(updated.len(), 2);
    assert_eq!(updated[0], t1, "existing ticket t1 must be untouched");
    assert_eq!(updated[1], t2);
    assert_eq!(broker.get_tickets().expect("get"), updated);

    let dup = broker.append_ticket(Ticket::new("t2", "Dup", WorkflowMode::Standard, Vec::new()));
    assert!(dup.is_err(), "duplicate ticket id must be rejected");
    assert_eq!(broker.get_tickets().expect("unchanged"), updated);
}

#[tokio::test]
async fn inv_a4_add_ticket_mid_run_updates_broker_plan_store_notice_and_merges_independently() {
    let h = MidRunHarness::start().await;
    let repo_id = h.register().await;
    let store = AdvisorStore::open(&h.repo_dir).expect("store");

    let b1 = h
        .hub
        .create_brief_proposal(
            &repo_id,
            "Alpha Core",
            "Implement alpha in `src/alpha.txt`.",
            &["Keep alpha isolated".to_owned()],
            ProofTier::Stateful,
        )
        .expect("b1");
    let run = h
        .hub
        .launch_brief(&repo_id, &b1.id, None, None, None)
        .expect("launch b1");
    h.wait_coordinator_turns(1).await;
    let turns_before = h.exec.coordinator_turns();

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
                brief: "Build alpha".to_owned(),
                model: None,
                workspace: WorkspaceMode::Share,
                channels: vec!["t1-alpha-core".to_owned()],
                fork: None,
                owned_paths: vec!["src/alpha.txt".to_owned()],
            },
            Some("t1"),
        )
        .expect("add builder-t1");
    broker
        .add_worker_on_ticket(
            &coord,
            AddWorkerParams {
                name: "reviewer-t1".to_owned(),
                role: RoleId::Reviewer,
                brief: "Review alpha".to_owned(),
                model: None,
                workspace: WorkspaceMode::Inherit,
                channels: vec!["t1-alpha-core".to_owned()],
                fork: None,
                owned_paths: Vec::new(),
            },
            Some("t1"),
        )
        .expect("add reviewer-t1");

    let b2 = h
        .hub
        .create_brief_proposal(
            &repo_id,
            "Beta Extension",
            "Add beta in `src/beta.txt`.",
            &["Wait for t1 before merging".to_owned()],
            ProofTier::Stateful,
        )
        .expect("b2");
    let mut events = h.hub.subscribe_events();
    let added2 = h
        .hub
        .add_ticket_to_running_batch(&repo_id, &run.run_id, &b2.id, Some(vec!["t1".to_owned()]))
        .expect("add t2 mid-run");

    assert_eq!(added2.run_id, run.run_id);
    assert_eq!(added2.ticket_id, "t2");
    assert_eq!(added2.brief_id, b2.id);
    assert_eq!(added2.title, "Beta Extension");
    assert!(added2.channel.starts_with("t2-"));
    assert_eq!(added2.spec_id, format!("campaign-{}", added2.channel));
    assert_eq!(added2.depends_on, vec!["t1".to_owned()]);
    assert_eq!(added2.ticket_count, 2);
    assert!(added2.notice_seq > Seq::ZERO);

    let chs = channels_map(&broker);
    assert_eq!(
        chs.get(&added2.channel).map(String::as_str),
        Some("Beta Extension")
    );

    let tickets = broker.get_tickets().expect("tickets");
    assert_eq!(tickets.len(), 2);
    assert_eq!(tickets[0].id, "t1");
    assert!(
        tickets[0]
            .builders
            .iter()
            .any(|m| m.as_str() == "builder-t1")
    );
    assert!(
        tickets[0]
            .reviewers
            .iter()
            .any(|m| m.as_str() == "reviewer-t1")
    );
    assert_eq!(tickets[1].id, "t2");
    assert_eq!(tickets[1].title, "Beta Extension");
    assert_eq!(tickets[1].depends_on, vec!["t1".to_owned()]);

    let plan = read_plan(&run.run_dir);
    assert_eq!(plan.goal.line, "Batch (2 tickets)");
    assert_eq!(plan.tasks.get("t1").map(String::as_str), Some("Alpha Core"));
    assert_eq!(
        plan.tasks.get("t2").map(String::as_str),
        Some("Beta Extension")
    );
    assert_eq!(plan.tracks.len(), 2);
    assert_eq!(plan.tracks[1].ticket_id, "t2");
    assert_eq!(plan.tracks[1].brief_id, b2.id);
    assert_eq!(plan.tracks[1].channel, added2.channel);
    assert_eq!(
        plan.tracks[1].spec_id.as_deref(),
        Some(added2.spec_id.as_str())
    );
    assert_eq!(plan.tracks[1].status, CampaignTrackStatus::Spec);
    assert_eq!(plan.tracks[1].depends_on, vec!["t1".to_owned()]);
    assert!(plan.threads.iter().any(|th| th.id == added2.channel));

    let saved_b2 = store.get_brief_proposal(&b2.id).expect("saved b2");
    assert_eq!(saved_b2.status, BriefStatus::Launched);
    assert_eq!(
        saved_b2.launched_run_id.as_deref(),
        Some(run.run_id.as_str())
    );

    let (mut saw_brief, mut saw_repos) = (false, false);
    while let Ok(ev) = events.try_recv() {
        match ev {
            HubEvent::BriefUpdated {
                repo_id: rid,
                brief,
            } if rid == repo_id && brief.id == b2.id && brief.status == BriefStatus::Launched => {
                saw_brief = true;
            }
            HubEvent::ReposUpdated => saw_repos = true,
            _ => {}
        }
    }
    assert!(saw_brief, "must emit HubEvent::BriefUpdated");
    assert!(saw_repos, "must emit HubEvent::ReposUpdated");

    let notice = broker
        .post_at(added2.notice_seq)
        .expect("post_at")
        .expect("notice post exists");
    assert_eq!(notice.channel.as_str(), "main");
    assert!(
        notice
            .signals
            .addressed_members
            .iter()
            .any(|m| m == "coordinator"),
        "notice must wake @coordinator: {}",
        notice.text
    );
    for needle in [
        "t2",
        b2.id.as_str(),
        &format!("#{}", added2.channel),
        added2.spec_id.as_str(),
        "t1",
        "Add beta in `src/beta.txt`.",
        "Wait for t1 before merging",
    ] {
        assert!(
            notice.text.contains(needle),
            "notice missing '{needle}': {}",
            notice.text
        );
    }
    h.wait_coordinator_turns(turns_before + 1).await;

    // Independent ticket t3 completes builder -> reviewer -> merge while t1 carries on uninterrupted.
    let b3 = h
        .hub
        .create_brief_proposal(
            &repo_id,
            "Gamma Independent",
            "Create `src/gamma.txt` independently.",
            &["Zero overlap with alpha or beta".to_owned()],
            ProofTier::Stateful,
        )
        .expect("b3");
    let added3 = h
        .hub
        .add_ticket_to_running_batch(&repo_id, &run.run_id, &b3.id, None)
        .expect("add t3 mid-run");
    assert_eq!(added3.ticket_id, "t3");
    assert_eq!(added3.ticket_count, 3);

    let w3 = broker
        .add_worker_on_ticket(
            &coord,
            AddWorkerParams {
                name: "builder-t3".to_owned(),
                role: RoleId::Builder,
                brief: "Build gamma".to_owned(),
                model: None,
                workspace: WorkspaceMode::Share,
                channels: vec![added3.channel.clone()],
                fork: None,
                owned_paths: vec!["src/gamma.txt".to_owned()],
            },
            Some("t3"),
        )
        .expect("add builder-t3");
    broker
        .add_worker_on_ticket(
            &coord,
            AddWorkerParams {
                name: "reviewer-t3".to_owned(),
                role: RoleId::Reviewer,
                brief: "Review gamma".to_owned(),
                model: None,
                workspace: WorkspaceMode::Inherit,
                channels: vec![added3.channel.clone()],
                fork: None,
                owned_paths: Vec::new(),
            },
            Some("t3"),
        )
        .expect("add reviewer-t3");

    let wt3 = PathBuf::from(&w3.workspace_path);
    std::fs::create_dir_all(wt3.join("src")).expect("mkdir src");
    std::fs::write(wt3.join("src").join("gamma.txt"), "gamma landed mid-run\n")
        .expect("write gamma");
    for args in [
        &["add", "."][..],
        &["commit", "-q", "-m", "feat: gamma"][..],
    ] {
        let st = Command::new("git")
            .args(args)
            .current_dir(&wt3)
            .status()
            .expect("git");
        assert!(st.success());
    }

    let r3 = MemberName::parse_worker("reviewer-t3").expect("r3");
    let b3_name = MemberName::parse_worker("builder-t3").expect("b3_name");
    let (_signoff, merge_rep) = broker
        .record_signoff_and_merge(&r3, Some(&b3_name), false, true, "LGTM", "checked", vec![])
        .expect("signoff and merge t3");
    let merge_rep = merge_rep.expect("merge report");
    assert!(
        merge_rep
            .builders
            .iter()
            .any(|s| s.builder == b3_name && s.status == "merged"),
        "t3 must merge cleanly via merge queue: {merge_rep:?}"
    );
    assert!(
        h.repo_dir.join("src").join("gamma.txt").is_file(),
        "gamma.txt must exist on repo root branch after t3 merges"
    );
    let after_tickets = broker.get_tickets().expect("after tickets");
    assert!(after_tickets[0].merged_sha.is_none(), "t1 still unmerged");
    assert!(after_tickets[2].merged_sha.is_some(), "t3 marked merged");

    h.stop_and_wait(&repo_id).await;
}
