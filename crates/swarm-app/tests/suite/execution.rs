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
async fn stream(t: &HubMcpTarget, name: &str, args: Value, credential: &str) -> Res<Value> {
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
    assert_eq!(
        rpc(t, "", json!({}))
            .await?
            .as_array()
            .ok_or("missing tools")?
            .len(),
        4
    );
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
