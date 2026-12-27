use crate::common::{Hub, Res, git};
use axum::http::{HeaderMap, header::AUTHORIZATION};
use serde_json::{Value, json};
use std::sync::{Arc, atomic::Ordering};
use swarm_app::{HubHttpClient, HubMcpTarget, bind_loopback, serve_hub_session, serve_loopback};
use swarm_core::{controls::Actor, ids::RunId, types::Rigour};

const TOKEN: &str = "synthetic-dispatch-0123456789abcdef";
fn config(repo: &str) -> Value {
    json!({"enabled":true,"workspace_id":"ws","repo_id":repo,
"policy":{"policy_version":"v1","max_retries":1,"max_concurrent":1,"actions":["retry"]},
"dispatcher":{"principal":"dispatcher","token":TOKEN},
"responders":[{"principal":"a","token":"a".repeat(40)},{"principal":"b","token":"b".repeat(40)}],"proofs":[]})
}
fn inventory(h: &Hub, repo: &str) -> Res<()> {
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt as _;
        let meta = h.home.metadata()?;
        (meta.dev(), meta.ino())
    };
    #[cfg(not(unix))]
    let identity = (0, 0);
    git(&h.repo, &["config", "core.autocrlf", "false"])?;
    git(&h.repo, &["config", "core.eol", "lf"])?;
    let slots = json!({"provider":1,"xcode":0,"simulator":0});
    let bundle = json!({"policy":config(repo)["policy"],"paths":["."],"slots":slots,"max_cost_usd":10,"mount":h.home,"mount_identity":identity,"large_build":false,"prerequisites":[],
        "recovery":{"models":["anthropic/claude-sonnet"],"owned_paths":["src/**"],"max_cost_usd":10,
 "direct_principal":"dispatcher","private_inbound":"a","private_outbound":"b"}});
    std::fs::write(
        h.home.join("resources.json"),
        json!({"capacity":slots,"repos":{repo:bundle}}).to_string(),
    )?;
    Ok(())
}
fn save(h: &Hub, v: &Value) -> Res<()> {
    let path = h.home.join("secrets.json");
    std::fs::write(&path, v.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}
async fn rpc(t: &HubMcpTarget, name: &str, args: Value) -> Res<Value> {
    stream(t, name, args, &format!("SwarmDispatcher {TOKEN}")).await
}
pub(crate) async fn stream(
    t: &HubMcpTarget,
    name: &str,
    args: Value,
    credential: &str,
) -> Res<Value> {
    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, credential.parse()?);
    let msg = json!({"jsonrpc":"2.0","id":1,"method":if name.is_empty(){"tools/list"}else{"tools/call"},"params":{"name":name,"arguments":args}});
    let mut output = vec![];
    serve_hub_session(t, format!("{msg}\n").as_bytes(), &mut output, Some(headers)).await?;
    assert!(!String::from_utf8_lossy(&output).contains(TOKEN));
    assert!(
        !String::from_utf8_lossy(&output)
            .contains(credential.split_whitespace().last().ok_or("credential")?)
    );
    let reply: Value = serde_json::from_slice(&output)?;
    if name.is_empty() {
        return Ok(reply["result"]["tools"].clone());
    }
    let r = &reply["result"];
    if r["isError"] == true {
        return Ok(Value::Null);
    }
    Ok(serde_json::from_str(
        r["content"][0]["text"].as_str().ok_or("missing text")?,
    )?)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn isolated_reconnect_and_replay() -> Res<()> {
    for http in [false, true] {
        let h = Hub::new().await?;
        h.hold.store(true, Ordering::SeqCst);
        let repo = h.register().await?;
        let listener = bind_loopback(0).await?;
        let url = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(serve_loopback(Arc::clone(&h.service), listener));
        let t = if http {
            HubMcpTarget::Http(
                HubHttpClient::connect_scoped(&url, &h.home)
                    .await?
                    .ok_or("missing Hub")?,
            )
        } else {
            HubMcpTarget::Local(Arc::clone(&h.service))
        };
        isolation(&h, &t, &repo).await?;
        inventory(&h, &repo)?;
        let mut c = json!({"workspace_id":"ws","repo_id":repo,"policy_version":"v1","attempt":1,"issue_uuid":"71a29442-b59a-4508-99cf-0865702f6301","brief_revision":"rev","base_sha":git(&h.repo,&["rev-parse","HEAD"])?,"correlation_id":"c"});
        let mut admit = c.clone();
        admit["title"] = json!("Synthetic");
        admit["goal"] = json!("private fixture goal");
        let legacy: swarm_engine::execution::AdmitRunRequest =
            serde_json::from_value(admit.clone())?;
        assert_eq!(
            serde_json::to_vec(&serde_json::to_value(legacy)?)?,
            serde_json::to_vec(&admit)?
        );
        let mut bad = admit.clone();
        bad["owner"] = Value::Null;
        for (name, args) in [
            ("list_runs", json!({})),
            ("admit_run_v1", bad),
            ("relay_decision_v1", json!({})),
            ("admit_run_v1", Value::Null),
        ] {
            assert!(rpc(&t, name, args).await?.is_null());
        }
        let first = rpc(&t, "admit_run_v1", admit.clone()).await?;
        let retry = rpc(&t, "admit_run_v1", admit.clone()).await?;
        let id = RunId::parse(retry["run_id"].as_str().ok_or("no admission")?)?;
        assert_eq!(first["run_id"], retry["run_id"]);
        assert_eq!(
            HubMcpTarget::Local(Arc::clone(&h.service))
                .list_runs(None)
                .await?
                .runs
                .len(),
            1
        );
        assert_eq!(
            h.service.engine().snapshot(&id).await?.rigour,
            Rigour::Standard
        );
        c["run_id"] = retry["run_id"].clone();
        h.service.engine().pause_run(&id, Actor::Owner).await?;
        let snap = rpc(&t, "execution_snapshot_v1", c.clone()).await?;
        assert_eq!(snap["state"], "paused");
        assert_eq!(snap["leases"].as_array().ok_or("missing lease")?.len(), 1);
        admit["attempt"] = json!(2);
        assert!(rpc(&t, "admit_run_v1", admit).await?.is_null());
        let mut cursor = 0;
        while cursor < snap["cursor"].as_u64().ok_or("missing cursor")? {
            c["after_cursor"] = json!(cursor);
            c["limit"] = json!(1);
            let page = rpc(&t, "execution_events_v1", c.clone()).await?;
            assert_eq!(page["gap"], false);
            assert_eq!(page["events"][0]["run_id"], retry["run_id"]);
            assert!(!page.to_string().contains("private fixture goal"));
            let next = page["next_cursor"].as_u64().ok_or("cursor")?;
            assert!(next > cursor);
            cursor = next;
        }
        assert!(cursor > 0);
        h.service.engine().cancel_run(&id, Actor::Owner).await?;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !h
                .service
                .engine()
                .hub()
                .execution_leases(&id, chrono::Utc::now().timestamp_millis())
                .await?
                .is_empty()
            {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            Ok::<_, swarm_store::StoreError>(())
        })
        .await??;
        save(&h, &json!({}))?;
        assert!(rpc(&t, "", json!({})).await?.is_null());
        server.abort();
        h.shutdown().await;
    }
    Ok(())
}
async fn isolation(h: &Hub, t: &HubMcpTarget, repo: &str) -> Res<()> {
    assert!(rpc(t, "", json!({})).await?.is_null());
    let mut settings = config(repo);
    save(h, &settings)?;
    let tools = rpc(t, "", json!({})).await?;
    let tools = tools.as_array().ok_or("missing tools")?;
    assert_eq!(
        tools.iter().map(|v| &v["name"]).collect::<Vec<_>>(),
        [
            "admit_run_v1",
            "execution_snapshot_v1",
            "execution_events_v1",
            "recover_run_v1"
        ]
    );
    let schema = &tools[0]["inputSchema"];
    assert_eq!(schema["additionalProperties"], false);
    for (key, kind) in [
        ("predecessor_run_id", "string"),
        ("issue_requirements", "object"),
    ] {
        assert_eq!(schema["properties"][key]["type"], kind);
        assert!(
            !schema["required"]
                .as_array()
                .ok_or("required")?
                .contains(&json!(key))
        );
    }
    assert_eq!(schema["required"].as_array().ok_or("required")?.len(), 10);
    for user in ["a", "b"] {
        let credential = format!("SwarmPrivate {}", user.repeat(40));
        let tools = stream(t, "", json!({}), &credential).await?;
        assert_eq!(tools.as_array().ok_or("private discovery")?.len(), 1);
        assert_eq!(tools[0]["name"], "relay_decision_v1");
        assert!(
            stream(t, "list_runs", json!({}), &credential)
                .await?
                .is_null()
        );
    }
    settings["dispatcher"]["token"] = json!("x".repeat(40));
    save(h, &settings)?;
    assert!(rpc(t, "", json!({})).await?.is_null());
    save(h, &config(repo))?;
    Ok(())
}
mod lifecycle;
mod shared_capacity;

async fn check_events(target: &HubMcpTarget, mut args: Value, approved: bool) -> Res<()> {
    let snapshot = rpc(target, "execution_snapshot_v1", args.clone()).await?;
    assert_eq!(
        snapshot["leases"],
        json!([format!("scope:{}", args["run_id"].as_str().ok_or("id")?)])
    );
    args["limit"] = json!(10);
    let mut cursor = 0;
    let mut kinds = vec![];
    while cursor < snapshot["cursor"].as_u64().ok_or("cursor")? {
        args["after_cursor"] = json!(cursor);
        let page = rpc(target, "execution_events_v1", args.clone()).await?;
        assert_eq!(page["gap"], false);
        for event in page["events"].as_array().ok_or("events")? {
            cursor += 1;
            assert_eq!(event["cursor"], cursor);
            if event["actor"] == "execution" {
                kinds.push(event["kind"].clone());
            }
        }
        assert_ne!(page["events"], json!([]));
    }
    assert!(kinds.contains(&json!("decision_pending")));
    if approved {
        assert!(kinds.contains(&json!("recovery_claimed")));
        assert!(kinds.contains(&json!("recovery_applied")));
    } else {
        assert!(kinds.contains(&json!("decision_refused")));
    }
    Ok(())
}

async fn execution_hub(quota: bool) -> Res<Hub> {
    use swarm_core::{
        ports::DriverKind,
        types::{RoleId, UsageMetrics, VerifierLens},
    };
    use swarm_drivers::{DriverError, MockDriverExecutor};
    let mut h = Hub::new().await?;
    h.shutdown().await;
    let driver = MockDriverExecutor::with_handler(move |req| {
        if quota {
            let mut result = MockDriverExecutor::quota_exhausted();
            result.usage.cost_usd = Some(0.01);
            return Ok(result);
        }
        let text = match (req.role, req.lens) {
            (RoleId::Coordinator, _) if req.prompt.contains("tool `submit_spec_brief`") => {
                json!({"requirements":[{"id":"R1","summary":"Deliver task","source":"goal"}],"invariants":[{"id":"I1","rule":"Keep clean","source":"goal"}],"existing_patterns":[],"non_goals":[]})
            }
            (RoleId::Coordinator, _) => {
                json!({"tickets":[{"id":"t1","title":"Ticket","goal":"build","owned_paths":["src/t1.*"],"covers_requirements":["R1"],"must_haves":["m1","m2"],"acceptance_scenarios":["s1","s2","s3"]}]})
            }
            (RoleId::Builder, _) => {
                std::fs::write(std::path::Path::new(&req.workspace_path).join("src/t1.rs"),
                "fn value()->u8{1}\n#[test] fn test_s1(){assert_eq!(value(),1);}\n#[test] fn test_s2(){assert_ne!(value(),0);}\n#[test] fn test_s3(){assert!(value()>0);}\n")
                    .map_err(|e|DriverError::Protocol(e.to_string()))?;
                json!({"summary":"built","scenario_tests":[{"scenario":"s1","test":"test_s1"},{"scenario":"s2","test":"test_s2"},{"scenario":"s3","test":"test_s3"}]})
            }
            (_, Some(VerifierLens::PlanReview)) => json!({"verdict":"approve"}),
            (_, Some(VerifierLens::BlindJudge)) => {
                json!({"findings":[],"reviewed_files":["src/t1.rs"]})
            }
            _ => json!({"approved":true,"summary":"ok","reviewed_files":["src/t1.rs"]}),
        };
        Ok(MockDriverExecutor::completed(
            &format!("sess-{}", req.member),
            &text.to_string(),
            UsageMetrics {
                cost_usd: Some(0.01),
                ..UsageMetrics::default()
            },
        ))
    });
    h.service = Arc::new(
        swarm_app::AppService::open(
            crate::common::base_engine_opts(&h.home, vec![DriverKind::ClaudeCli]),
            Arc::new(driver),
            swarm_checks::ProjectCheckRegistry::new(),
            Arc::clone(&h.github) as Arc<dyn swarm_github::GithubClient>,
        )
        .await?,
    );
    Ok(h)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn batch_receipt_requires_every_issue() -> Res<()> {
    for (http, quota) in [(false, false), (true, false), (false, true), (true, true)] {
        let h = execution_hub(quota).await?;
        let repo = h
            .service
            .engine()
            .register_repo(&h.repo, None)
            .await?
            .id
            .to_string();
        inventory(&h, &repo)?;
        save(&h, &config(&repo))?;
        let listener = bind_loopback(0).await?;
        let url = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(serve_loopback(Arc::clone(&h.service), listener));
        let target = if http {
            HubMcpTarget::Http(
                HubHttpClient::connect_scoped(&url, &h.home)
                    .await?
                    .ok_or("hub")?,
            )
        } else {
            HubMcpTarget::Local(Arc::clone(&h.service))
        };
        let first = "71a29442-b59a-4508-99cf-0865702f6301";
        let second = "81a29442-b59a-4508-99cf-0865702f6301";
        let mut c = json!({"workspace_id":"ws","repo_id":repo,"policy_version":"v1","attempt":1,"issue_uuid":first,"brief_revision":"rev","base_sha":git(&h.repo,&["rev-parse","HEAD"])?,"correlation_id":"c"});
        let mut admit = c.clone();
        admit["title"] = json!("Batch");
        admit["goal"] = json!("Deliver task");
        admit["issue_requirements"] = json!({(first):["R1"],(second):["R2"]});
        let reply = rpc(&target, "admit_run_v1", admit.clone()).await?;
        let id = reply["run_id"].as_str().ok_or("admission")?;
        assert_eq!(rpc(&target, "admit_run_v1", admit).await?["run_id"], id);
        c["run_id"] = json!(id);
        h.wait_state(id, |s| {
            s == swarm_core::scheduler::RunState::Paused || s.is_terminal()
        })
        .await?;
        let raw = rpc(&target, "execution_snapshot_v1", c).await?;
        if quota {
            assert_eq!(raw["decisions"][0]["private_only"], false, "{raw}");
            assert_eq!(raw["decisions"][0]["blocker_reason"], "environment_fault");
            server.abort();
            h.shutdown().await;
            continue;
        }
        let mut view: swarm_engine::execution::ExecutionSnapshotReply =
            serde_json::from_value(raw.clone())?;
        let receipt = view
            .receipt
            .as_mut()
            .ok_or_else(|| format!("missing receipt {raw}"))?;
        assert_eq!(receipt.issue_evidence.len(), 2);
        assert_eq!(json!(receipt.issue_evidence[0].issue_uuid), first);
        assert!(receipt.issue_evidence[0].covered);
        assert_eq!(json!(receipt.issue_evidence[1].issue_uuid), second);
        assert!(!receipt.issue_evidence[1].covered);
        // Isolate the coverage gate from the fixture's single-family council and landing.
        receipt.landed = true;
        receipt.approved = true;
        for verdict in &mut receipt.verdicts {
            verdict.status = "approved".into();
        }
        let (base, head) = (receipt.base_sha.clone(), receipt.result_sha.clone());
        view.state = swarm_engine::execution::ExecutionState::Completed;
        view.decisions.clear();
        assert!(!view.verified_delivery(&base, &head));
        view.receipt.as_mut().ok_or("receipt")?.issue_evidence[1].covered = true;
        assert!(view.verified_delivery(&base, &head));
        server.abort();
        h.shutdown().await;
    }
    Ok(())
}

struct OwnerProfile {
    workspace_id: &'static str,
    dispatcher: &'static str,
    token: &'static str,
    responders: [(&'static str, &'static str); 2],
    rigour: &'static str,
    approval_ref: &'static str,
    design_revision: &'static str,
    formal: bool,
}

const VORTA_REBUILD: OwnerProfile = OwnerProfile {
    workspace_id: "vorta-rebuild",
    dispatcher: "engineer",
    token: "vorta-rebuild-engineer-0123456789abcdef",
    responders: [
        ("engineer-a", "vorta-rebuild-private-a-0123456789abcdef"),
        ("engineer-b", "vorta-rebuild-private-b-0123456789abcdef"),
    ],
    rigour: "formal",
    approval_ref: "apr-vorta-rebuild-1",
    design_revision: "rev-rebuild-1",
    formal: true,
};

const VORTA_COACH: OwnerProfile = OwnerProfile {
    workspace_id: "vorta-coach",
    dispatcher: "coach",
    token: "vorta-coach-dispatcher-0123456789abcdef",
    responders: [
        ("coach-a", "vorta-coach-private-a-0123456789abcdef"),
        ("coach-b", "vorta-coach-private-b-0123456789abcdef"),
    ],
    rigour: "standard",
    approval_ref: "apr-vorta-coach-1",
    design_revision: "rev-coach-1",
    formal: false,
};

async fn profile_hub(p: &OwnerProfile) -> Res<(Hub, String, String)> {
    use swarm_checks::{FormalCheck, FormalToolchain, ProjectCheckRegistry};
    use swarm_core::ports::DriverKind;
    use swarm_drivers::MockDriverExecutor;

    let mut h = Hub::new().await?;
    h.shutdown().await;
    let cfg = "[sandbox]\nmode = \"off\"\n\n\
[models.default]\ndriver = \"claude_cli\"\nprovider = \"anthropic\"\nmodel = \"claude-sonnet\"\n\n\
[models.roles.verifier]\ndriver = \"acp\"\nprovider = \"antigravity\"\nmodel = \"gemini-pro\"\n";
    crate::common::write(&h.home, "owner-config.toml", cfg)?;
    let mut checks = ProjectCheckRegistry::new();
    if p.formal {
        crate::common::write(
            &h.repo,
            ".swarm/formal/RigourFloor.tla",
            "---- MODULE RigourFloor ----\n====\n",
        )?;
        crate::common::write(&h.repo, ".swarm/formal/RigourFloor.cfg", "INIT Init\n")?;
        git(&h.repo, &["add", "-A"])?;
        git(&h.repo, &["commit", "-q", "-m", "formal model"])?;
        let tlc = h.home.join("fake-tlc");
        crate::common::executable(&tlc, "#!/bin/sh\nexit 0\n")?;
        let tc = FormalToolchain {
            tlc: Some(tlc),
            ..FormalToolchain::default()
        };
        checks.register(Arc::new(FormalCheck::with_toolchain(tc)))?;
    }
    let hold = Arc::clone(&h.hold);
    let drv = MockDriverExecutor::with_handler(move |req| {
        while hold.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        Ok(MockDriverExecutor::completed(
            &format!("sess-{}", req.member),
            "{}",
            swarm_core::types::UsageMetrics::default(),
        ))
    });
    let opts =
        crate::common::base_engine_opts(&h.home, vec![DriverKind::ClaudeCli, DriverKind::Acp]);
    h.service = Arc::new(
        swarm_app::AppService::open(
            opts,
            Arc::new(drv),
            checks,
            Arc::clone(&h.github) as Arc<dyn swarm_github::GithubClient>,
        )
        .await?,
    );
    let repo = h
        .service
        .engine()
        .register_repo(&h.repo, None)
        .await?
        .id
        .to_string();
    let base_sha = git(&h.repo, &["rev-parse", "HEAD"])?;
    write_profile_files(&h, p, &repo, &base_sha)?;
    Ok((h, repo, base_sha))
}

fn write_profile_files(h: &Hub, p: &OwnerProfile, repo: &str, base_sha: &str) -> Res<()> {
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt as _;
        let meta = h.home.metadata()?;
        (meta.dev(), meta.ino())
    };
    #[cfg(not(unix))]
    let identity = (0_u64, 0_u64);
    let policy = json!({
        "policy_version": "v1",
        "max_retries": 1,
        "max_concurrent": 1,
        "actions": ["retry"],
        "minimum_rigour": p.rigour,
        "require_approval_ref": true
    });
    let mut approval = json!({
        "approval_ref": p.approval_ref,
        "repo_id": repo,
        "workspace_id": p.workspace_id,
        "policy_version": "v1",
        "base_sha": base_sha,
        "design_revision": p.design_revision,
        "design_floor": p.rigour,
        "active": true,
        "require_approval_ref": true
    });
    if p.formal {
        approval["formal_proof"] = json!({
            "kind": "tla_pair",
            "tla_path": ".swarm/formal/RigourFloor.tla",
            "cfg_path": ".swarm/formal/RigourFloor.cfg"
        });
    }
    let slots = json!({"provider": 1, "xcode": 0, "simulator": 0});
    let bundle = json!({
        "policy": policy,
        "paths": ["."],
        "slots": slots,
        "max_cost_usd": 10,
        "mount": h.home,
        "mount_identity": identity,
        "large_build": false,
        "prerequisites": [],
        "recovery": {
            "models": ["anthropic/claude-sonnet", "antigravity/gemini-pro"],
            "owned_paths": ["src/**"],
            "max_cost_usd": 10,
            "direct_principal": p.dispatcher,
            "private_inbound": p.responders[0].0,
            "private_outbound": p.responders[1].0
        }
    });
    std::fs::write(
        h.home.join("resources.json"),
        json!({"capacity": slots, "repos": {repo: bundle}, "approvals": {p.approval_ref: approval}})
            .to_string(),
    )?;
    let settings = json!({
        "enabled": true,
        "workspace_id": p.workspace_id,
        "repo_id": repo,
        "policy": policy,
        "dispatcher": {"principal": p.dispatcher, "token": p.token},
        "responders": [
            {"principal": p.responders[0].0, "token": p.responders[0].1},
            {"principal": p.responders[1].0, "token": p.responders[1].1}
        ],
        "proofs": []
    });
    save(h, &settings)
}

async fn exercise_profile_transport(p: &OwnerProfile, http: bool) -> Res<()> {
    let (h, repo, base_sha) = profile_hub(p).await?;
    h.hold.store(true, Ordering::SeqCst);
    let listener = bind_loopback(0).await?;
    let url = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(serve_loopback(Arc::clone(&h.service), listener));
    let t = if http {
        HubMcpTarget::Http(
            HubHttpClient::connect_scoped(&url, &h.home)
                .await?
                .ok_or("missing Hub")?,
        )
    } else {
        HubMcpTarget::Local(Arc::clone(&h.service))
    };
    let dispatch = format!("SwarmDispatcher {}", p.token);
    let tools = stream(&t, "", json!({}), &dispatch).await?;
    let list = tools.as_array().ok_or("missing tools")?;
    let schema = &list[0]["inputSchema"]["properties"];
    for key in ["rigour", "approval_ref", "design_revision"] {
        assert_eq!(schema[key]["type"], "string", "{key}");
    }
    for (_, priv_tok) in p.responders {
        let cred = format!("SwarmPrivate {priv_tok}");
        let ptools = stream(&t, "", json!({}), &cred).await?;
        assert_eq!(ptools[0]["name"], "relay_decision_v1");
        assert!(stream(&t, "list_runs", json!({}), &cred).await?.is_null());
    }
    let mut ctx = json!({
        "workspace_id": p.workspace_id,
        "repo_id": repo,
        "policy_version": "v1",
        "attempt": 1,
        "issue_uuid": "71a29442-b59a-4508-99cf-0865702f6301",
        "brief_revision": "rev-1",
        "base_sha": base_sha,
        "correlation_id": "corr-profile"
    });
    let mut admit = ctx.clone();
    admit["title"] = json!(format!("Profile {}", p.workspace_id));
    admit["goal"] = json!("Verify profile transport");
    admit["rigour"] = json!(p.rigour);
    admit["approval_ref"] = json!(p.approval_ref);
    admit["design_revision"] = json!(p.design_revision);
    let mut downgraded = admit.clone();
    downgraded["rigour"] = json!(if p.formal { "standard" } else { "fast" });
    assert!(
        stream(&t, "admit_run_v1", downgraded, &dispatch)
            .await?
            .is_null()
    );
    let first = stream(&t, "admit_run_v1", admit.clone(), &dispatch).await?;
    let replay = stream(&t, "admit_run_v1", admit.clone(), &dispatch).await?;
    assert_eq!(first["run_id"], replay["run_id"]);
    let id = RunId::parse(first["run_id"].as_str().ok_or("no run_id")?)?;
    let snap = h.service.engine().snapshot(&id).await?;
    let want = if p.formal {
        Rigour::Formal
    } else {
        Rigour::Standard
    };
    assert_eq!((snap.rigour, snap.minimum_rigour), (want, Some(want)));
    assert_eq!(
        snap.approval_ref
            .as_ref()
            .map(swarm_core::rigour_contract::ApprovalRef::as_str),
        Some(p.approval_ref)
    );
    h.service.engine().pause_run(&id, Actor::Owner).await?;
    ctx["run_id"] = json!(id);
    let view = stream(&t, "execution_snapshot_v1", ctx.clone(), &dispatch).await?;
    assert_eq!(view["state"], "paused");
    assert_eq!(view["leases"].as_array().ok_or("leases")?.len(), 1);
    ctx["after_cursor"] = json!(0);
    ctx["limit"] = json!(10);
    let events = stream(&t, "execution_events_v1", ctx, &dispatch).await?;
    assert_eq!(events["gap"], false);
    h.service.engine().cancel_run(&id, Actor::Owner).await?;
    server.abort();
    h.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn synthetic_owner_profiles_over_local_and_http_transports() -> Res<()> {
    for profile in [&VORTA_REBUILD, &VORTA_COACH] {
        for http in [false, true] {
            exercise_profile_transport(profile, http).await?;
        }
    }
    Ok(())
}
