//! Stateful Hub lifecycle proof tests for T1 (`INV-B4`, `INV-B5`).

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use serde_json::{Value, json};
use tempfile::TempDir;

use swarm_runner::adapters::broker::SwarmBroker;
use swarm_runner::adapters::config::save_global_models_config;
use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::hub::{AdvisorStore, HubEvent, RunRecord, SwarmHub};
use swarm_runner::adapters::hub_web::build_hub_router;
use swarm_runner::core::advisor::BriefStatus;
use swarm_runner::core::integrations::{GitHubRepoBinding, RepoIntegrationsConfig};
use swarm_runner::core::providers::ModelsConfig;
use swarm_runner::core::types::{MemberName, ProofTier, SwarmPlan, WorkflowMode};

fn init_git_repo(dir: &Path) {
    std::fs::create_dir_all(dir).expect("mkdir repo");
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "pdd@test.local"][..],
        &["config", "user.name", "PDD Test"][..],
    ] {
        let st = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git");
        assert!(st.success());
    }
    std::fs::write(dir.join("README.md"), "# batch-1 test\n").expect("write readme");
    for args in [&["add", "."][..], &["commit", "-q", "-m", "init"][..]] {
        let st = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git");
        assert!(st.success());
    }
}

#[derive(Debug, Default)]
struct NoopExec {
    recorded: Mutex<Vec<TurnRequest>>,
}

impl TurnExecutor for NoopExec {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_> {
        self.recorded.lock().expect("lock").push(req);
        Box::pin(async move {
            Ok(TurnOutcome {
                session_id: Some("coord-batch1".to_owned()),
                final_text: "end_turn".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

struct BatchHarness {
    _tmp: TempDir,
    repo_a: PathBuf,
    repo_b: PathBuf,
    hub: Arc<SwarmHub<NoopExec>>,
    exec: Arc<NoopExec>,
    base_url: String,
    client: reqwest::Client,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for BatchHarness {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl BatchHarness {
    async fn start() -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let (home, repo_a, repo_b) = (
            tmp.path().join("hub-home"),
            tmp.path().join("repo-a"),
            tmp.path().join("repo-b"),
        );
        init_git_repo(&repo_a);
        init_git_repo(&repo_b);
        save_global_models_config(&home, &ModelsConfig::default()).expect("save models");

        let exec = Arc::new(NoopExec::default());
        let hub = Arc::new(SwarmHub::open(home, Arc::clone(&exec)).expect("open hub"));
        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("bind");
        let base_url = format!("http://{}", listener.local_addr().expect("addr"));
        hub.set_base_url(base_url.clone());
        let app = build_hub_router(Arc::clone(&hub));
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            _tmp: tmp,
            repo_a,
            repo_b,
            hub,
            exec,
            base_url,
            client: reqwest::Client::new(),
            server,
        }
    }

    fn url(&self, p: &str) -> String {
        format!("{}{p}", self.base_url)
    }

    async fn register(&self, path: &Path) -> String {
        let r = self
            .client
            .post(self.url("/api/repos"))
            .json(&json!({ "path": path }))
            .send()
            .await
            .expect("register");
        assert_eq!(r.status(), 200);
        let v: Value = r.json().await.expect("json");
        v["id"].as_str().expect("id").to_owned()
    }

    async fn stop_and_wait(&self, repo_id: &str) {
        self.hub.stop_active_swarm(repo_id).expect("stop");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while self.hub.has_active_swarm(repo_id) {
            assert!(tokio::time::Instant::now() < deadline, "stop timeout");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}

fn read_plan(run_dir: &str) -> SwarmPlan {
    let raw = std::fs::read(PathBuf::from(run_dir).join("plan.json")).expect("read plan.json");
    serde_json::from_slice(&raw).expect("parse plan.json")
}

fn channels_map(broker: &SwarmBroker) -> BTreeMap<String, String> {
    broker
        .list_channels()
        .expect("channels")
        .into_iter()
        .map(|c| (c.name.as_str().to_owned(), c.topic))
        .collect()
}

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

// =========================================================================
// INV-B4: `launch_brief` == `launch_brief_group(&[id])`, Inline Edits & Bounds
// =========================================================================

#[tokio::test]
async fn inv_b4_single_brief_launch_matches_batch_of_one_and_persists_inline_edits() {
    let h = BatchHarness::start().await;
    let (ra, rb) = (h.register(&h.repo_a).await, h.register(&h.repo_b).await);
    let dec = vec!["No deps".to_owned()];
    let ba = h
        .hub
        .create_brief_proposal(
            &ra,
            "Add Export Filter",
            "Filter rows.",
            &dec,
            ProofTier::Stateful,
        )
        .expect("ba");
    let bb = h
        .hub
        .create_brief_proposal(
            &rb,
            "Add Export Filter",
            "Filter rows.",
            &dec,
            ProofTier::Stateful,
        )
        .expect("bb");

    let mut events = h.hub.subscribe_events();
    let run_a = h
        .hub
        .launch_brief(&ra, &ba.id, None, None, None)
        .expect("launch_brief");
    assert_eq!(run_a.title, "Add Export Filter");
    assert_eq!(run_a.proof_tier, ProofTier::Stateful);
    assert_eq!(run_a.workflow_mode, WorkflowMode::Standard);
    assert!(
        run_a.goal.contains("# Campaign: Add Export Filter")
            && run_a.goal.contains("#t1-add-export-filter")
            && run_a.goal.contains("No deps"),
        "launch_brief must use unified campaign goal: {}",
        run_a.goal
    );

    let resp_b = h
        .client
        .post(h.url(&format!("/api/repos/{rb}/briefs/launch-group")))
        .json(&json!({ "brief_ids": [bb.id] }))
        .send()
        .await
        .expect("post launch-group");
    assert_eq!(
        resp_b.status(),
        200,
        "launch-group with 1 brief must return 200"
    );
    let run_b: RunRecord = resp_b.json().await.expect("run_b");
    assert_eq!(run_b.title, run_a.title);
    assert_eq!(run_b.proof_tier, run_a.proof_tier);
    assert_eq!(run_b.workflow_mode, run_a.workflow_mode);

    let br_a = h.hub.resolve_run_broker(&ra, &run_a.run_id).expect("br_a");
    let br_b = h.hub.resolve_run_broker(&rb, &run_b.run_id).expect("br_b");
    let ch_a = channels_map(&br_a);
    assert_eq!(
        ch_a.get("t1-add-export-filter").map(String::as_str),
        Some("Add Export Filter")
    );
    assert_eq!(ch_a, channels_map(&br_b));

    let tk_a = br_a.get_tickets().expect("tk_a");
    assert_eq!(tk_a.len(), 1);
    assert_eq!(tk_a[0].id, "t1");
    assert_eq!(tk_a[0].title, "Add Export Filter");
    assert_eq!(tk_a, br_b.get_tickets().expect("tk_b"));

    let (pa, pb) = (read_plan(&run_a.run_dir), read_plan(&run_b.run_dir));
    assert_eq!(pa.goal.title, "Add Export Filter");
    assert_eq!(pa.tasks, pb.tasks);
    assert_eq!(pa.threads, pb.threads);
    assert_eq!(pa.tracks.len(), 1);
    assert_eq!(pb.tracks.len(), 1);
    assert_eq!(pa.tracks[0].ticket_id, "t1");
    assert_eq!(pa.tracks[0].brief_id, ba.id);
    assert_eq!(pa.tracks[0].channel, "t1-add-export-filter");
    assert_eq!(pa.tracks[0].title, pb.tracks[0].title);
    assert_eq!(pa.tracks[0].spec_id, pb.tracks[0].spec_id);

    let va = h.hub.run_view(&ra, &run_a.run_id).expect("va");
    let vb = h.hub.run_view(&rb, &run_b.run_id).expect("vb");
    assert_eq!(va.progress.tickets.len(), 1);
    assert_eq!(va.progress.tickets[0].id, "t1");
    assert_eq!(va.progress.tickets[0].title, "Add Export Filter");
    assert_eq!(va.progress.tickets.len(), vb.progress.tickets.len());
    assert_eq!(va.progress.tickets[0].title, vb.progress.tickets[0].title);
    assert_eq!(va.progress.counts, vb.progress.counts);

    // Inline overrides + GitHub PR-per-swarm augmentation via HTTP `/briefs/{id}/launch`
    h.stop_and_wait(&ra).await;
    let store_a = AdvisorStore::open(&h.repo_a).expect("store_a");
    store_a
        .save_repo_integrations(&RepoIntegrationsConfig {
            github: Some(GitHubRepoBinding {
                owner: "acme".to_owned(),
                repo: "widgets".to_owned(),
                pr_per_swarm: true,
                draft_pr_default: true,
                base_branch: Some("main".to_owned()),
                auto_detected: false,
            }),
            linear: None,
        })
        .expect("save gh");
    let b_ed = h
        .hub
        .create_brief_proposal(
            &ra,
            "Draft Title",
            "Draft goal.",
            &["Keep API".to_owned()],
            ProofTier::Contract,
        )
        .expect("b_ed");
    while events.try_recv().is_ok() {}

    let ed_resp = h
        .client
        .post(h.url(&format!("/api/repos/{ra}/briefs/{}/launch", b_ed.id)))
        .json(&json!({
            "title": "Edited Export Engine",
            "goal": "Build edited engine.",
            "proof_tier": "formal",
            "workflow_mode": "quick_fix"
        }))
        .send()
        .await
        .expect("post launch");
    assert_eq!(ed_resp.status(), 200);
    let ed_run: RunRecord = ed_resp.json().await.expect("ed_run");
    assert_eq!(ed_run.title, "Edited Export Engine");
    assert_eq!(ed_run.proof_tier, ProofTier::Formal);
    assert_eq!(ed_run.workflow_mode, WorkflowMode::QuickFix);
    assert!(ed_run.goal.contains("Build edited engine."));
    assert!(ed_run.goal.contains("## GitHub PR-per-Swarm Target"));

    let ed_br = h
        .hub
        .resolve_run_broker(&ra, &ed_run.run_id)
        .expect("ed_br");
    let ed_ch: BTreeSet<_> = channels_map(&ed_br).into_keys().collect();
    assert!(ed_ch.contains("t1-edited-export-engine"));
    assert_eq!(
        ed_br.get_tickets().expect("tk")[0].title,
        "Edited Export Engine"
    );

    let saved = store_a.get_brief_proposal(&b_ed.id).expect("saved");
    assert_eq!(saved.status, BriefStatus::Launched);
    assert_eq!(
        saved.launched_run_id.as_deref(),
        Some(ed_run.run_id.as_str())
    );
    assert_eq!(saved.title, "Edited Export Engine");
    assert_eq!(saved.goal, "Build edited engine.");
    assert_eq!(saved.proof_tier, ProofTier::Formal);

    let mut saw_ev = false;
    while let Ok(ev) = events.try_recv() {
        if let HubEvent::BriefUpdated { repo_id, brief } = ev
            && repo_id == ra
            && brief.id == b_ed.id
            && brief.status == BriefStatus::Launched
            && brief.title == "Edited Export Engine"
            && brief.proof_tier == ProofTier::Formal
        {
            saw_ev = true;
        }
    }
    assert!(saw_ev, "must emit BriefUpdated with persisted inline edits");

    // Boundary rejections on launch-group: 0 briefs, 17 briefs, dismissed brief
    h.stop_and_wait(&rb).await;
    let extra: Vec<_> = (1..=17)
        .map(|i| {
            h.hub
                .create_brief_proposal(
                    &rb,
                    &format!("I{i}"),
                    &format!("G{i}"),
                    &[],
                    ProofTier::Contract,
                )
                .expect("extra")
        })
        .collect();
    let dis = h
        .hub
        .create_brief_proposal(&rb, "Old", "Dismiss", &[], ProofTier::None)
        .expect("dis");
    h.hub.dismiss_brief(&rb, &dis.id).expect("dismiss");
    let uri_b = h.url(&format!("/api/repos/{rb}/briefs/launch-group"));
    for (lbl, body) in [
        ("0 briefs", json!({ "brief_ids": [] })),
        (
            "17 briefs",
            json!({ "brief_ids": extra.iter().map(|b| &b.id).collect::<Vec<_>>() }),
        ),
        ("dismissed", json!({ "brief_ids": [dis.id] })),
    ] {
        let r = h.client.post(&uri_b).json(&body).send().await.expect("bad");
        assert_eq!(r.status(), 400, "{lbl} must return 400");
        assert!(!h.hub.has_active_swarm(&rb), "{lbl}");
    }
    let store_b = AdvisorStore::open(&h.repo_b).expect("store_b");
    for b in &extra {
        assert_eq!(
            store_b.get_brief_proposal(&b.id).expect("get").status,
            BriefStatus::Pending
        );
    }
    h.stop_and_wait(&ra).await;
}

// =========================================================================
// INV-B5: Backwards-Compatible Resume of Legacy Single-Brief Runs
// =========================================================================

#[tokio::test]
async fn inv_b5_resumes_legacy_single_brief_run_without_tickets_meta_or_plan_json() {
    let h = BatchHarness::start().await;
    let repo_id = h.register(&h.repo_a).await;

    let legacy_id = "run-legacy-single-0001";
    let legacy_dir = seed_legacy_run(
        &h.hub,
        &h.repo_a,
        legacy_id,
        "Legacy Solo",
        "interrupted",
        ProofTier::Contract,
    );
    assert!(legacy_dir.join("run.db").is_file() && !legacy_dir.join("plan.json").exists());

    let resumed = h
        .hub
        .resume_run(&repo_id, legacy_id)
        .expect("resume legacy run");
    assert_eq!(resumed.run_id, legacy_id);
    assert_eq!(resumed.status, "running");
    assert!(h.hub.has_active_swarm(&repo_id));

    let live = h.hub.run_view(&repo_id, legacy_id).expect("live run_view");
    assert!(live.live);
    assert_eq!(live.progress.tickets.len(), 1);
    assert_eq!(live.progress.tickets[0].id, "t1");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while h.exec.recorded.lock().expect("lock").is_empty() {
        assert!(tokio::time::Instant::now() < deadline, "turn timeout");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    h.stop_and_wait(&repo_id).await;

    let done_id = "run-legacy-done-0002";
    let done_dir = seed_legacy_run(
        &h.hub,
        &h.repo_a,
        done_id,
        "Legacy Done",
        "completed",
        ProofTier::None,
    );
    let hist = h.hub.run_view(&repo_id, done_id).expect("hist run_view");
    assert!(!hist.live && hist.status == "completed");
    assert_eq!(hist.progress.tickets.len(), 1);
    assert_eq!(hist.progress.tickets[0].id, "t1");
    assert!(
        !done_dir.join("plan.json").exists(),
        "read-only run_view must not create plan.json"
    );
}
