//! Stateful live Hub & Broker append lifecycle proof tests (`INV-A4`).

use std::path::PathBuf;

use tempfile::TempDir;

use swarm_runner::adapters::broker::SwarmBroker;
use swarm_runner::adapters::config::save_global_models_config;
use swarm_runner::adapters::hub::{AdvisorStore, HubEvent};
use swarm_runner::core::advisor::BriefStatus;
use swarm_runner::core::providers::ModelsConfig;
use swarm_runner::core::ticket::Ticket;
use swarm_runner::core::types::{
    CampaignTrackStatus, MemberName, ProofTier, RoleId, Seq, WorkflowMode,
};

use crate::batch_support::{
    BatchHubHarness, add_worker, channels_map, git, init_git_repo, read_plan,
};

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
    assert_eq!(updated, vec![t1, t2]);
    assert!(
        broker
            .append_ticket(Ticket::new("t2", "Dup", WorkflowMode::Standard, Vec::new()))
            .is_err()
    );
    assert_eq!(broker.get_tickets().expect("unchanged"), updated);
}

#[tokio::test]
async fn inv_a4_add_ticket_mid_run_updates_broker_plan_store_notice_and_merges_independently() {
    let h = BatchHubHarness::start(false).await;
    let repo_id = h.register_path(&h.repo_dir).await;
    let store = AdvisorStore::open(&h.repo_dir).expect("store");

    let b1 = h
        .hub
        .create_brief_proposal(
            &repo_id,
            "Alpha Core",
            "Implement alpha in `src/alpha.txt`.",
            &["Keep alpha isolated".into()],
            ProofTier::Stateful,
        )
        .expect("b1");
    let run = h
        .hub
        .launch_brief(&repo_id, &b1.id, None, None, None)
        .expect("launch b1");
    h.wait_coordinator_turns(1).await;
    let turns_before = h.exec.coordinator_turns();

    // Single-ticket Standard run with a reviewer on t1 must still accept a mid-run add.
    let broker = h
        .hub
        .resolve_run_broker(&repo_id, &run.run_id)
        .expect("broker");
    add_worker(
        &broker,
        "builder-t1",
        RoleId::Builder,
        "t1-alpha-core",
        vec!["src/alpha.txt".into()],
        Some("t1"),
    );
    add_worker(
        &broker,
        "reviewer-t1",
        RoleId::Reviewer,
        "t1-alpha-core",
        Vec::new(),
        Some("t1"),
    );

    let b2 = h
        .hub
        .create_brief_proposal(
            &repo_id,
            "Beta Extension",
            "Add beta in `src/beta.txt`.",
            &["Wait for t1 before merging".into()],
            ProofTier::Stateful,
        )
        .expect("b2");
    let mut events = h.hub.subscribe_events();
    let added2 = h
        .hub
        .add_ticket_to_running_batch(&repo_id, &run.run_id, &b2.id, Some(vec!["t1".into()]))
        .expect("add t2");
    assert_eq!(
        (
            added2.run_id.as_str(),
            added2.ticket_id.as_str(),
            added2.brief_id.as_str(),
            added2.ticket_count
        ),
        (run.run_id.as_str(), "t2", b2.id.as_str(), 2)
    );
    assert!(
        added2.channel.starts_with("t2-")
            && added2.spec_id == format!("campaign-{}", added2.channel)
            && added2.notice_seq > Seq::ZERO
    );
    assert_eq!(
        channels_map(&broker)
            .get(&added2.channel)
            .map(String::as_str),
        Some("Beta Extension")
    );

    let tickets = broker.get_tickets().expect("tickets");
    assert_eq!(tickets.len(), 2);
    assert!(
        tickets[0]
            .builders
            .iter()
            .any(|m| m.as_str() == "builder-t1")
            && tickets[0]
                .reviewers
                .iter()
                .any(|m| m.as_str() == "reviewer-t1")
    );
    assert_eq!(
        (tickets[1].id.as_str(), tickets[1].depends_on.as_slice()),
        ("t2", &["t1".to_owned()][..])
    );

    let plan = read_plan(&run.run_dir);
    assert_eq!(
        (
            plan.goal.line.as_str(),
            plan.tracks.len(),
            plan.tracks[1].status
        ),
        ("Batch (2 tickets)", 2, CampaignTrackStatus::Spec)
    );
    assert!(plan.threads.iter().any(|th| th.id == added2.channel));
    assert_eq!(
        store.get_brief_proposal(&b2.id).expect("b2").status,
        BriefStatus::Launched
    );

    let (mut saw_brief, mut saw_repos) = (false, false);
    while let Ok(ev) = events.try_recv() {
        match ev {
            HubEvent::BriefUpdated {
                repo_id: rid,
                brief,
            } if rid == repo_id && brief.id == b2.id => saw_brief = true,
            HubEvent::ReposUpdated => saw_repos = true,
            _ => {}
        }
    }
    assert!(saw_brief && saw_repos);

    let notice = broker
        .post_at(added2.notice_seq)
        .expect("post_at")
        .expect("notice");
    assert!(
        notice.channel.as_str() == "main"
            && notice
                .signals
                .addressed_members
                .iter()
                .any(|m| m == "coordinator")
    );
    for needle in [
        "t2",
        b2.id.as_str(),
        &format!("#{}", added2.channel),
        added2.spec_id.as_str(),
        "Wait for t1 before merging",
    ] {
        assert!(notice.text.contains(needle), "notice missing '{needle}'");
    }
    h.wait_coordinator_turns(turns_before + 1).await;

    // Independent ticket t3 completes builder -> reviewer -> merge while t1 carries on uninterrupted.
    let b3 = h.brief(
        &repo_id,
        "Gamma Independent",
        "Create `src/gamma.txt` independently.",
        ProofTier::Stateful,
    );
    let added3 = h
        .hub
        .add_ticket_to_running_batch(&repo_id, &run.run_id, &b3.id, None)
        .expect("add t3");
    let w3 = add_worker(
        &broker,
        "builder-t3",
        RoleId::Builder,
        &added3.channel,
        vec!["src/gamma.txt".into()],
        Some("t3"),
    );
    add_worker(
        &broker,
        "reviewer-t3",
        RoleId::Reviewer,
        &added3.channel,
        Vec::new(),
        Some("t3"),
    );

    let wt3 = PathBuf::from(&w3.workspace_path);
    std::fs::create_dir_all(wt3.join("src")).expect("mkdir src");
    std::fs::write(wt3.join("src").join("gamma.txt"), "gamma landed mid-run\n")
        .expect("write gamma");
    git(&wt3, &["add", "."]);
    git(&wt3, &["commit", "-q", "-m", "feat: gamma"]);

    let (r3, b3_name) = (
        MemberName::parse_worker("reviewer-t3").expect("r3"),
        MemberName::parse_worker("builder-t3").expect("b3"),
    );
    let (_, merge_rep) = broker
        .record_signoff_and_merge(&r3, Some(&b3_name), false, true, "LGTM", "checked", vec![])
        .expect("merge t3");
    assert!(
        merge_rep
            .expect("rep")
            .builders
            .iter()
            .any(|s| s.builder == b3_name && s.status == "merged")
    );
    assert!(h.repo_dir.join("src").join("gamma.txt").is_file());
    let after = broker.get_tickets().expect("after");
    assert!(after[0].merged_sha.is_none() && after[2].merged_sha.is_some());
    h.stop_and_wait(&repo_id).await;
}

#[test]
fn inv_a4_batch_lifecycle_lock_serializes_done_gate_and_plan_writes() {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use swarm_runner::core::types::{PlanGoal, SwarmPlan};

    let tmp = TempDir::new().expect("tempdir");
    let (repo_dir, run_dir) = (tmp.path().join("repo-lock"), tmp.path().join("run-lock"));
    init_git_repo(&repo_dir);

    let (broker, _) =
        SwarmBroker::open_in_memory_with_models_config(repo_dir, run_dir, ModelsConfig::default())
            .expect("open broker");
    broker
        .set_workflow_mode(WorkflowMode::QuickFix)
        .expect("mode");
    broker.set_proof_tier(ProofTier::None).expect("tier");
    broker
        .set_tickets(&[Ticket::new("t1", "Alpha", WorkflowMode::QuickFix, vec![])])
        .expect("seed t1");
    let w1 = add_worker(
        &broker,
        "builder-t1",
        RoleId::Builder,
        "main",
        vec![],
        Some("t1"),
    );
    add_worker(
        &broker,
        "rev-t1",
        RoleId::Reviewer,
        "main",
        vec![],
        Some("t1"),
    );
    let wt1 = PathBuf::from(&w1.workspace_path);
    std::fs::create_dir_all(wt1.join("src")).expect("mkdir src");
    std::fs::write(wt1.join("src").join("a.txt"), "a\n").expect("write");
    git(&wt1, &["add", "."]);
    git(&wt1, &["commit", "-q", "-m", "feat: a"]);
    broker
        .record_signoff_and_merge(
            &MemberName::parse_worker("rev-t1").expect("r1"),
            Some(&MemberName::parse_worker("builder-t1").expect("b1")),
            false,
            true,
            "ok",
            "",
            vec![],
        )
        .expect("merge t1");

    // Hold the broker's batch lifecycle lock, simulating an in-flight mid-run add.
    let broker = Arc::new(broker);
    let guard = broker.lock_batch_lifecycle().expect("acquire lock");
    let done_finished = Arc::new(AtomicBool::new(false));
    let plan_finished = Arc::new(AtomicBool::new(false));

    let (b_done, f_done) = (Arc::clone(&broker), Arc::clone(&done_finished));
    let done_handle = std::thread::spawn(move || {
        let res = b_done.post_message_with_gate(
            &MemberName::coordinator(),
            Some("main"),
            "[done] Shipped.",
            None,
        );
        f_done.store(true, Ordering::SeqCst);
        res
    });

    let (b_plan, f_plan) = (Arc::clone(&broker), Arc::clone(&plan_finished));
    let plan_handle = std::thread::spawn(move || {
        let plan = SwarmPlan {
            goal: PlanGoal {
                title: "Updated".to_owned(),
                line: "Batch (2 tickets)".to_owned(),
            },
            tasks: BTreeMap::new(),
            threads: Vec::new(),
            tracks: Vec::new(),
        };
        let res = b_plan.set_plan(&MemberName::coordinator(), plan);
        f_plan.store(true, Ordering::SeqCst);
        res
    });

    std::thread::sleep(Duration::from_millis(50));
    assert!(
        !done_finished.load(Ordering::SeqCst),
        "terminal [done] must wait for batch_lifecycle_lock"
    );
    assert!(
        !plan_finished.load(Ordering::SeqCst),
        "coordinator set_plan must wait for batch_lifecycle_lock"
    );

    // Append t2 before releasing the lock: waiting [done] must see t2 and be refused.
    broker
        .append_ticket(Ticket::new("t2", "Added", WorkflowMode::QuickFix, vec![]))
        .expect("append t2");
    drop(guard);

    let done_err = done_handle
        .join()
        .expect("join done")
        .expect_err("[done] must be refused once t2 was appended under the lock");
    assert!(
        done_err
            .to_string()
            .contains("ticket t2 was added but never started"),
        "unexpected done error: {done_err}"
    );
    plan_handle
        .join()
        .expect("join plan")
        .expect("plan write must succeed once lock releases");
}
