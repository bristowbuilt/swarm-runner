//! Opt-in, disposable two-repository proof. See docs/factory-replay.md.
//! The real loopback Hub is exercised by separate not-Hermes processes.
//! No live driver, external token, publication or shared service is used.
mod supplemental;
mod workers;
use workers::Job;

use crate::common::{Res, base_engine_opts, executable, git, init_git_repo, write};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::{MetadataExt as _, PermissionsExt as _},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, OnceLock, atomic::Ordering},
    time::{Duration, Instant},
};
use swarm_app::{AppService, bind_loopback, serve_loopback};
use swarm_checks::ProjectCheckRegistry;
use swarm_core::{ids::RunId, ports::DriverKind, scheduler::RunState};
use swarm_drivers::MockDriverExecutor;
use swarm_github::MockGithubClient;
use tokio::{process::Command, task::JoinHandle};

const CONFIG: &str = r#"[sandbox]
mode="off"
[budget]
max_cost_usd=10.0
max_council_fix_rounds=0
"#;
const PROFILE: &str = include_str!("../../../../models.example.toml");

struct Lane {
    job: Job,
    who: &'static str,
    repo: PathBuf,
    hub: PathBuf,
    service: Arc<AppService>,
    port: u16,
    server: JoinHandle<()>,
    repo_id: String,
    audit: Arc<workers::Audit>,
}

impl Lane {
    async fn open(job: Job, root: &Path, cases: &Value) -> Res<Self> {
        let who = job.owner();
        let repo = root.join(who);
        let hub = root.join(format!("{who}-hub"));
        init_git_repo(&repo, None)?;
        write(
            &repo,
            ".swarm.toml",
            "[project]\njigs=[\"sh\"]\nrigour=\"standard\"\n",
        )?;
        write(&repo, "records.json", &cases.to_string())?;
        write(&repo, ".swarm/jigs/sh/check", "")?;
        let jig = format!("#!/bin/sh\n{}\n", workers::RUN_TESTS);
        executable(&repo.join(".swarm/jigs/sh/check"), &jig)?;
        if who == "coach" {
            write(&repo, "contract.json", r#"{"malformed":"ignore"}"#)?;
        }
        if job == Job::Extraction {
            workers::seed_extraction(&repo)?;
        }
        git(&repo, &["add", "-A"])?;
        git(&repo, &["commit", "-qm", "before"])?;
        let profile = PROFILE.replace("# auto_failover = true", "auto_failover = true");
        write(&hub, "owner-config.toml", &format!("{CONFIG}{profile}"))?;
        let audit = Arc::new(workers::Audit::default());
        let (service, server, port) =
            Self::serve(&hub, 0, workers::driver(job, Arc::clone(&audit))).await?;
        let repo_id = service
            .engine()
            .register_repo(&repo, None)
            .await?
            .id
            .to_string();
        Ok(Self {
            job,
            who,
            repo,
            hub,
            service,
            port,
            server,
            repo_id,
            audit,
        })
    }

    async fn serve(
        home: &Path,
        port: u16,
        driver: Arc<MockDriverExecutor>,
    ) -> Res<(Arc<AppService>, JoinHandle<()>, u16)> {
        let mut opts = base_engine_opts(
            home,
            vec![
                DriverKind::ClaudeCli,
                DriverKind::Acp,
                DriverKind::CodexCli,
                DriverKind::PiRpc,
            ],
        );
        opts.recovery.max_rate_limit_retries = 0;
        opts.spec_test_command = Some(vec!["sh".into(), "-c".into(), workers::RUN_TESTS.into()]);
        let svc = Arc::new(
            AppService::open(
                opts,
                driver,
                ProjectCheckRegistry::new(),
                Arc::new(MockGithubClient::new()),
            )
            .await?,
        );
        let listener = bind_loopback(port).await?;
        let port = listener.local_addr()?.port();
        let s = Arc::clone(&svc);
        let server = tokio::spawn(async move {
            let _result = serve_loopback(s, listener).await;
        });
        Ok((svc, server, port))
    }

    async fn close(&mut self) {
        self.server.abort();
        let _closed = (&mut self.server).await;
        self.service.shutdown().await;
    }

    async fn restart(&mut self) -> Res<()> {
        self.close().await;
        (self.service, self.server, self.port) = Self::serve(
            &self.hub,
            self.port,
            workers::driver(self.job, Arc::clone(&self.audit)),
        )
        .await?;
        Ok(())
    }

    fn tip(&self) -> Res<String> {
        git(&self.repo, &["rev-parse", "HEAD"])
    }
    fn endpoint(&self) -> Res<Value> {
        Ok(
            json!({"repo":self.repo_id,"base":self.tip()?,"cwd":self.repo,
            "hubUrl":format!("http://127.0.0.1:{}",self.port)}),
        )
    }

    fn authorize(&self, batch: &Value, pins: &Value, fallback: bool) -> Res<()> {
        let who = self.who;
        let ws = format!("work-{who}");
        let actions = if fallback {
            json!(["retry", "reassign", "extra_fix_round"])
        } else {
            json!(["extra_fix_round"])
        };
        let policy = json!({"minimum_rigour":"standard","require_approval_ref":true,"max_retries":2,
            "max_concurrent":1,"actions":actions,"policy_version":"v1"});
        let responders = ["a", "b"].map(|r| {
            json!({"principal":format!("{who}-{r}"),
            "token":format!("mock-{who}-{r}-{}","p".repeat(32))})
        });
        let sec = json!({"enabled":true,"workspace_id":ws,"repo_id":self.repo_id,"policy":policy,"proofs":[],
            "dispatcher":{"principal":who,"token":format!("replay-{who}-{}","d".repeat(32))},"responders":responders});
        let secret = self.hub.join("secrets.json");
        fs::write(&secret, sec.to_string())?;
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o600))?;
        let source = &batch["source"];
        let review = &batch["review"];
        let key = review["approval_ref"].as_str().ok_or("approval")?;
        let revision = &review["design_revision"];
        assert_eq!(source["repo"], self.repo_id);
        assert_eq!(source["base"], self.tip()?);
        assert_eq!(source["policy_revision"], "v1");
        let issues = source["issues"]
            .as_object()
            .ok_or("issues")?
            .iter()
            .map(|(id, issue)| {
                (
                    id.clone(),
                    json!(
                        issue["requirements"]
                            .as_object()
                            .map(|m| m.keys().collect::<Vec<_>>())
                    ),
                )
            })
            .collect::<serde_json::Map<_, _>>();
        let tests = if self.job == Job::Extraction {
            let hash = git(&self.repo, &["rev-parse", "HEAD:tests/t2.sh"])?;
            json!({"kind":"extraction","tests":{"tests/t2.sh":hash}})
        } else if who == "coach" {
            json!({"kind":"coach","council":{"alpha":"review-alpha","beta":"review-beta","gamma":"review-gamma"}})
        } else {
            json!({"kind":"feature"})
        };
        let approval = json!({"approval_ref":key,"repo_id":self.repo_id,"workspace_id":ws,"policy_version":"v1",
            "base_sha":self.tip()?,"design_revision":revision,"design_floor":"standard","active":true,"require_approval_ref":true,
            "delivery_scope":{"base_sha":self.tip()?,"policy_version":"v1","design_revision":revision,"issues":issues,"verification":tests}});
        let slots = json!({"provider":1,"simulator":0,"xcode":0});
        let m = self.hub.metadata()?;
        let bundle = json!({"policy":policy,"slots":slots,"paths":["."],"mount":self.hub,"mount_identity":[m.dev(),m.ino()],
            "max_cost_usd":10.0,"large_build":false,"prerequisites":pins,
            "recovery":{"auto_rotate_reviewers":fallback,"private_only":["extra_fix_round"],"models":["anthropic/claude-opus-5-6","antigravity/gemini-4-neon-medium","antigravity/gemini-4-neon-high","openai/gpt-6.3-astra","deepseek/deepseek/deepseek-flash"],"owned_paths":source["allowed_paths"],
                "max_cost_usd":10.0,"direct_principal":who,"private_inbound":format!("{who}-a"),"private_outbound":format!("{who}-b")}});
        let resources = json!({"capacity":slots,"approvals":{(key):approval},
            "approved_designs":{(key):{"source":source,"design":review["design"]}},
            "repos":{(self.repo_id.as_str()):bundle}});
        write(&self.hub, "resources.json", &resources.to_string())
    }

    async fn run_until(&self, expected: RunState) -> Res<RunId> {
        let entries = self.service.engine().list_runs(None).await?;
        assert_eq!(entries.len(), 1);
        let run = entries[0].id.clone();
        let mut updates = self.service.engine().subscribe_events();
        let wait = async {
            loop {
                let snap = self.service.engine().snapshot(&run).await?;
                if snap.state == RunState::Paused && expected == RunState::Paused {
                    assert!(snap.delivery_blocker().is_some());
                    return Ok(run.clone());
                }
                if snap.state == RunState::Completed {
                    assert_eq!(expected, RunState::Completed);
                    assert_eq!(snap.delivery_blocker(), None);
                    return Ok(run.clone());
                }
                if snap.state == RunState::Paused || snap.state == RunState::Cancelled {
                    eprintln!(
                        "pause: families={:?} seats={:?} usage={:?} unpriced={}",
                        snap.healthy_families,
                        snap.council.as_ref().map(|c| &c.expected_judges),
                        snap.usage,
                        snap.unreported_cost_turns
                    );
                    let why = snap.pending_card().map(|c| (&c.title, &c.body));
                    return Err(format!("{} paused or cancelled: {why:?}", self.who).into());
                }
                let _event = updates.recv().await?;
            }
        };
        tokio::time::timeout(Duration::from_secs(100), wait).await?
    }
}

async fn invoke(
    node: &Path,
    home: &Path,
    initiator: &str,
    phase: &str,
    coach: &Lane,
    engineer: &Lane,
) -> Res<Value> {
    static START: OnceLock<Instant> = OnceLock::new();
    let clock = START.get_or_init(Instant::now);
    let cfg = json!({"home":home,"initiator":initiator,"phase":phase,
        "endpoints":{"coach":coach.endpoint()?,"engineer":engineer.endpoint()?}});
    write(home, "input.json", &cfg.to_string())?;
    let input = fs::File::open(home.join("input.json"))?;
    let child = Command::new("node")
        .current_dir(node)
        .env_clear()
        .env("HOME", home)
        .env("PATH", std::env::var("PATH")?)
        .env("TMPDIR", home)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::from(input))
        .kill_on_drop(true)
        .args(["--import", "tsx", "test/factory-replay.ts"])
        .output();
    let output = tokio::time::timeout(Duration::from_secs(50), child).await??;
    if !output.status.success() {
        return Err(format!(
            "{phase} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    let v: Value = serde_json::from_slice(&output.stdout)?;
    eprintln!(
        "CHECKPOINT {}",
        json!({"ms": clock.elapsed().as_millis(), "initiator": initiator, "phase":phase,
          "state":v["result"]["state"], "progress": v["result"]["progress"], "hold": v["result"]["hold"],
          "requests":v["requests"], "private_messages":v["messages"].as_array().map(Vec::len),
          "comments":v["posts"].as_array().map(Vec::len)})
    );
    if !v["rejection"].is_null() {
        return Err("Hub rejected synthetic request".into());
    }
    Ok(v)
}

// Simulate the independent private verifier. Its Hub authority and synthetic
// sender never enter the host's public plan or the coordinator's tool surface.
fn provision_vote(home: &Path, engineer: &Lane, run: &RunId) -> Res<()> {
    let dir = home.join("factory/proofs");
    let mut files = fs::read_dir(&dir)?.collect::<Result<Vec<_>, _>>()?;
    assert_eq!(files.len(), 1);
    let file = files.pop().ok_or("missing proof")?;
    let record: Value = serde_json::from_slice(&fs::read(file.path())?)?;
    let mut request = record["request"].clone();
    let reply = &record["reply"];
    assert_eq!(reply["messageId"], "test-approval");
    assert_eq!(request["run_id"], run.as_str());
    assert_eq!(request["action"], "extra_fix_round");
    assert_eq!(request["approved"], true);
    let name = format!(
        "{}.json",
        request["request_id"].as_str().ok_or("request id")?
    );
    request["decision_ref"] = json!("test-ref");
    let envelope = json!({"channel":"private","sender":"engineer-a","recipient":"engineer-b","request":request});
    let secret = engineer.hub.join("secrets.json");
    let mut auth: Value = serde_json::from_slice(&fs::read(&secret)?)?;
    auth["proofs"] = json!([envelope]);
    fs::write(secret, auth.to_string())?;
    let proof = json!({"message_id":reply["messageId"],"sender_id":reply["senderId"],"space_id":reply["spaceId"],
        "owner":reply["owner"],"timestamp":reply["timestamp"],"approval_code":reply["approvalCode"],"envelope":envelope});
    write(&dir, &name, &proof.to_string())
}

async fn approve_one_repair(
    src: &Path,
    home: &Path,
    initiator: &str,
    coach: &Lane,
    engineer: &Lane,
) -> Res<Value> {
    let run = engineer.run_until(RunState::Paused).await?;
    let engine = engineer.service.engine();
    let snap = engine.snapshot(&run).await?;
    let card = snap.pending_card().ok_or("decision")?;
    assert_eq!(
        card.kind,
        swarm_core::gates::DecisionKind::CouncilEscalation,
        "{card:?}"
    );
    let counts = snap.council.ok_or("round")?.summary();
    assert_eq!(
        (counts.confirmed_p1, counts.duplicates, counts.advisories),
        (1, 1, 1)
    );
    let prior = engineer.tip()?;
    assert!(engine.apply_run(&run).await.is_err());
    assert_eq!(engineer.tip()?, prior);
    for phase in ["decision", "vote"] {
        let result = invoke(src, home, initiator, phase, coach, engineer).await?;
        assert_eq!(
            result["messages"].as_array().map(Vec::len),
            Some(1),
            "{result}"
        );
        assert!(
            result["messages"][0]
                .as_str()
                .is_some_and(|s| s.contains("/approve ")),
            "{result}"
        );
        assert_eq!(result["posts"].as_array().map(Vec::len), Some(4));
        assert!(engine.snapshot(&run).await?.pending_card().is_some());
    }
    provision_vote(home, engineer, &run)?;
    let lost = invoke(src, home, initiator, "relay", coach, engineer).await?;
    assert!(lost["vote"].is_string(), "{lost}");
    let repeated = invoke(src, home, initiator, "retry-vote", coach, engineer).await?;
    assert_eq!(repeated["replayedVote"], true, "{repeated}");
    let resolved = engine.snapshot(&run).await?;
    assert_eq!(
        resolved
            .decisions
            .iter()
            .filter(
                |d| d.kind == swarm_core::gates::DecisionKind::CouncilEscalation
                    && d.status == swarm_core::gates::DecisionStatus::Approved
            )
            .count(),
        1
    );
    Ok(json!(counts))
}

async fn consume_prerequisite(
    src: &Path,
    home: &Path,
    initiator: &str,
    coach: &Lane,
    engineer: &Lane,
) -> Res<()> {
    let pin = json!({"producer":coach.repo_id,"sha":coach.tip()?,"version":workers::CONTRACT,
        "contract":"contract.json","fixtures":{"records.json":git(&coach.repo,&["rev-parse","HEAD:records.json"])?},"pin":"pin.json"});
    write(&engineer.repo, "pin.json", &pin.to_string())?;
    git(&engineer.repo, &["add", "pin.json"])?;
    git(
        &engineer.repo,
        &["commit", "-qm", "Consume reviewed producer"],
    )?;
    let registered = engineer
        .service
        .engine()
        .register_repo(&coach.repo, None)
        .await?;
    assert_eq!(registered.id.as_str(), &coach.repo_id);
    let pinned = invoke(src, home, initiator, "pin", coach, engineer).await?;
    engineer.authorize(&pinned["batch"], &json!([pin]), true)?;
    let missing = invoke(src, home, initiator, "writeback", coach, engineer).await?;
    assert_eq!(missing["lostWrite"], true, "{missing}");
    assert_eq!(engineer.service.engine().list_runs(None).await?.len(), 0);
    let next = invoke(src, home, initiator, "reconcile", coach, engineer).await?;
    assert_eq!(
        next["admissions"].as_array().map(Vec::len),
        Some(3),
        "{next}"
    );
    Ok(())
}

async fn replay(src: &Path, initiator: &str) -> Res<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let home = root.join("orchestrator");
    write(&home, "fixture-marker", "isolated-replay")?;
    let fixture: Value =
        serde_json::from_slice(&fs::read(src.join("test/fixtures/factory-scenario.json"))?)?;
    let mut coach = Lane::open(Job::Contract, &root, &fixture["cases"]).await?;
    let mut engineer = Lane::open(Job::Converters, &root, &fixture["cases"]).await?;
    let config = invoke(src, &home, initiator, "prepare", &coach, &engineer).await?;
    coach.authorize(&config["plan"]["batches"][0], &json!([]), true)?;
    // Time the first accepted goal through readback of the final receipt.
    let started = Instant::now();
    let start = invoke(src, &home, initiator, "start", &coach, &engineer).await?;
    assert_eq!(start["lost"], true, "{start}");
    let producer = coach.run_until(RunState::Completed).await?;
    assert_eq!(coach.audit.outages.load(Ordering::SeqCst), 1);
    assert_eq!(coach.audit.replacements.load(Ordering::SeqCst), 1);
    coach.restart().await?;
    for phase in ["pause", "after-pause", "resume"] {
        let current = invoke(src, &home, initiator, phase, &coach, &engineer).await?;
        assert_ne!(current["result"]["state"], "delivered");
        if phase == "resume" {
            assert_eq!(current["receipts"]["coach"]["approved"], true, "{current}");
            assert_eq!(current["receipts"]["coach"]["landed"], false);
        }
    }
    coach.service.engine().apply_run(&producer).await?;
    consume_prerequisite(src, &home, initiator, &coach, &engineer).await?;
    let verdict = approve_one_repair(src, &home, initiator, &coach, &engineer).await?;
    let consumer = engineer.run_until(RunState::Completed).await?;
    let completed = engineer.service.engine().snapshot(&consumer).await?;
    assert_eq!(completed.completed_council_fix_rounds, 1);
    assert_eq!(completed.unresolved_defects.len(), 0);
    assert_eq!(
        engineer.audit.csv.load(Ordering::SeqCst),
        2,
        "escaping was not repaired exactly once"
    );
    engineer.service.engine().apply_run(&consumer).await?;
    assert!(workers::round_trips_cr(&engineer.repo)?);
    let end = invoke(src, &home, initiator, "deliver", &coach, &engineer).await?;
    let elapsed_ms = started.elapsed().as_millis();
    assert_eq!(end["result"]["state"], "delivered", "{end}");
    let claims = end["admissions"].as_array().ok_or("claims")?;
    assert_eq!(claims[0], claims[1]);
    assert_eq!(claims[0]["id"], producer.as_str());
    assert_eq!(claims[2]["id"], consumer.as_str());
    assert_eq!(end["reviews"].as_array().map(Vec::len), Some(1));
    assert_eq!(end["posts"].as_array().map(Vec::len), Some(6));
    assert_eq!(
        end["messages"].as_array().map(Vec::len),
        Some(2),
        "Unnecessary interruption: {}",
        end["messages"]
    );
    assert_eq!(
        end["messages"]
            .as_array()
            .ok_or("messages")?
            .iter()
            .filter(|m| m
                .as_str()
                .is_some_and(|s| s.contains("Verified and landed")))
            .count(),
        1
    );
    for (lane, n) in [(&coach, 1), (&engineer, 2)] {
        let receipt = &end["receipts"][lane.who];
        assert_eq!(receipt["landed"], true);
        assert_eq!(receipt["result_sha"], lane.tip()?);
        assert_eq!(receipt["quality"]["tested_head"], lane.tip()?);
        assert_eq!(receipt["issue_evidence"].as_array().map(Vec::len), Some(n));
        assert_eq!(lane.service.engine().list_runs(None).await?.len(), 1);
    }
    for phase in ["stop", "after-stop"] {
        let stopped = invoke(src, &home, initiator, phase, &coach, &engineer).await?;
        if phase == "after-stop" {
            assert_eq!(stopped["stoppedWake"], true);
        }
        assert_eq!(stopped["posts"], end["posts"]);
        assert_eq!(stopped["messages"], end["messages"]);
    }
    let evidence = json!({"initiator":initiator,"fixture":config["fixtureHash"],"elapsed_ms":elapsed_ms,
        "rotation":end["rotation"],"status_replies":2,"stale_wake_suppressed":true,
        "admissions":claims,"receipts":end["receipts"],"messages":{"decision":1,"completion":1},"write_count":6,
        "repairs":2,"ticket_retries":1,"council_fixes":1,"decisions":1,"findings":verdict,"unresolved":0,"reviewer_outages":1,"authorized_replacements":1,
        "simulated_turns":coach.audit.turns.load(Ordering::SeqCst)+engineer.audit.turns.load(Ordering::SeqCst),
        "live_spend_usd":null,"unpriced_live_turns":null,"post_stop_effects":0,"scripted_workers":true});
    engineer.close().await;
    coach.close().await;
    temp.close()?;
    eprintln!("REPLAY_EVIDENCE {evidence}");
    Ok(())
}

async fn no_fallback(src: &Path, initiator: &str) -> Res<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let home = root.join("host");
    write(&home, "fixture-marker", "isolated-replay")?;
    let fixture: Value =
        serde_json::from_slice(&fs::read(src.join("test/fixtures/factory-scenario.json"))?)?;
    let mut coach = Lane::open(Job::Contract, &root, &fixture["cases"]).await?;
    let mut engineer = Lane::open(Job::Converters, &root, &fixture["cases"]).await?;
    let config = invoke(src, &home, initiator, "prepare", &coach, &engineer).await?;
    coach.authorize(&config["plan"]["batches"][0], &json!([]), false)?;
    let start = invoke(src, &home, initiator, "start", &coach, &engineer).await?;
    assert_eq!(start["lost"], true);
    let paused = coach.run_until(RunState::Paused).await?;
    assert_eq!(coach.audit.outages.load(Ordering::SeqCst), 1);
    assert_eq!(coach.audit.replacements.load(Ordering::SeqCst), 0);
    let first = invoke(src, &home, initiator, "blocked", &coach, &engineer).await?;
    assert_eq!(
        first["messages"].as_array().map(Vec::len),
        Some(1),
        "{}",
        first["messages"]
    );
    assert!(
        first["messages"][0]
            .as_str()
            .is_some_and(|s| s.contains(paused.as_str()) && !s.contains("/approve"))
    );
    let replay = invoke(src, &home, initiator, "blocked-again", &coach, &engineer).await?;
    for phase in ["stop", "after-stop"] {
        let result = invoke(src, &home, initiator, phase, &coach, &engineer).await?;
        assert_eq!(result["result"]["state"], "accepted");
        assert!(result["result"]["hold"].is_string());
        assert_eq!(result["messages"], first["messages"]);
        assert_eq!(result["requests"], replay["requests"]);
        assert_eq!(result["admissions"], first["admissions"]);
        assert_eq!(result["posts"], first["posts"]);
    }
    assert_eq!(engineer.service.engine().list_runs(None).await?.len(), 0);
    assert_eq!(
        coach.service.engine().snapshot(&paused).await?.state,
        RunState::Paused
    );
    engineer.close().await;
    coach.close().await;
    temp.close()?;
    eprintln!(
        "STOP_EVIDENCE {}",
        json!({"initiator":initiator,"fixture":config["fixtureHash"],
        "blocked_run":paused,"notices":1,"unauthorized_replacements":0,"post_stop_effects":0,
        "held_after_restart":true,"cleanup":true})
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a local not-Hermes checkout with test dependencies and Node 24"]
async fn factory_replay_both_directions() -> Res<()> {
    let src = PathBuf::from(std::env::var("NOT_HERMES_FIXTURE_CHECKOUT")?).canonicalize()?;
    for owner in ["engineer", "coach"] {
        no_fallback(&src, owner).await?;
        replay(&src, owner).await?;
    }
    Ok(())
}
