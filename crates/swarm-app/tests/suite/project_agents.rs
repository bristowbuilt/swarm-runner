//! The same project credentials and MCP frames work in process and over the live Hub.
use crate::common::{Hub, Res, WAIT, git};
use axum::http::{HeaderMap, header::AUTHORIZATION};
use serde_json::{Value, json};
use std::{fs, path::Path, sync::Arc};
use swarm_app::{HubHttpClient, HubMcpTarget, bind_loopback, serve_hub_session, serve_loopback};
use swarm_core::{ids::RunId, scheduler::RunState};

fn save(path: &Path, value: &Value) -> Res<()> {
    fs::write(path, serde_json::to_vec(value)?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}
fn bind(home: &Path, repo: &str, principal: &str, held: bool) -> Res<HeaderMap> {
    let token = format!("{principal}-{}", "a".repeat(48));
    let dir = home.join("project-agents");
    fs::create_dir_all(&dir)?;
    save(
        &dir.join(format!("{repo}.json")),
        &json!({"repo_id":repo,"principal":principal,"token":token,"held":held}),
    )?;
    let mut h = HeaderMap::new();
    h.insert(
        AUTHORIZATION,
        format!("SwarmProject {repo}.{token}").parse()?,
    );
    Ok(h)
}
async fn rpc(t: &HubMcpTarget, h: &HeaderMap, method: &str, p: Value) -> Res<Value> {
    let req = json!({"jsonrpc":"2.0","method":method,"id":4,"params":p});
    let mut out = vec![];
    serve_hub_session(t, format!("{req}\n").as_bytes(), &mut out, Some(h.clone())).await?;
    Ok(serde_json::from_slice(&out)?)
}
async fn call(t: &HubMcpTarget, h: &HeaderMap, name: &str, args: Value) -> Res<Value> {
    let response = rpc(t, h, "tools/call", json!({"name":name,"arguments":args})).await?;
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .ok_or("no authorized response")?;
    if response["result"]["isError"] == true {
        return Err(text.to_owned().into());
    }
    Ok(serde_json::from_str(text)?)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_peer_decides_cost_card_and_survives_credential_recheck() -> Res<()> {
    let hub = Hub::new().await?;
    let id = hub.register().await?;
    let h = bind(&hub.home, &id, "engineer", false)?;
    let other = bind(&hub.home, "other", "coach", false)?;
    let listener = bind_loopback(0).await?;
    let url = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
    let server = tokio::spawn(serve_loopback(Arc::clone(&hub.service), listener));
    let t = HubMcpTarget::Http(HubHttpClient::new(&url)?);
    let list = rpc(&t, &h, "tools/list", json!({})).await?;
    let tools = list["result"]["tools"]
        .as_array()
        .ok_or("missing schemas")?;
    for name in [
        "resolve_decision",
        "launch_run",
        "land_pr",
        "restart_pr_babysitter",
    ] {
        assert!(tools.iter().any(|v| v["name"] == name));
    }
    for name in ["merge_pr", "apply_run", "register_repo", "gc_workspaces"] {
        assert!(!tools.iter().any(|v| v["name"] == name));
        assert!(call(&t, &h, name, json!({})).await.is_err());
    }
    let req = json!({"repo_id":id,"goal":"existing behavior","work_kind":"routine","rigour":"fast","max_cost_usd":1.5});
    assert!(call(&t, &other, "launch_run", req.clone()).await.is_err());
    let started = call(&t, &h, "launch_run", req.clone()).await?;
    let run = started["run_id"].as_str().ok_or("not launched")?;
    hub.wait_state(run, |s| s == RunState::Paused).await?;
    let cards = call(&t, &h, "list_decisions", json!({})).await?;
    let card = &cards["decisions"][0]["card"];
    assert!(card["id"].is_string());
    assert_eq!(
        call(&t, &other, "list_decisions", json!({})).await?["decisions"],
        json!([])
    );
    assert!(
        call(&t, &other, "run_snapshot", json!({"run_id":run}))
            .await
            .is_err()
    );
    let resolution = json!({"run_id":run,"card_id":card["id"],"approved":true,"choice":card["options"][0],
        "new_max_cost_usd":100.0,"note":"remaining cost verified"});
    assert!(
        call(&t, &other, "resolve_decision", resolution.clone())
            .await
            .is_err()
    );
    for (arg, value) in [
        ("choice", json!("invented")),
        ("note", json!(" ")),
        ("actor", json!("owner")),
        ("override_family_rule", json!(true)),
    ] {
        let mut invalid = resolution.clone();
        invalid[arg] = value;
        assert!(call(&t, &h, "resolve_decision", invalid).await.is_err());
    }
    bind(&hub.home, &id, "engineer", true)?;
    assert!(
        call(&t, &h, "resolve_decision", resolution.clone())
            .await
            .is_err()
    );
    assert_eq!(call(&t, &h, "list_repos", json!({})).await?["held"], true);
    bind(&hub.home, &id, "engineer", false)?;
    call(&t, &h, "resolve_decision", resolution.clone()).await?;
    assert!(call(&t, &h, "resolve_decision", resolution).await.is_err());
    assert_eq!(
        hub.wait_state(run, RunState::is_terminal).await?,
        RunState::Completed
    );
    let snap = hub.service.engine().snapshot(&RunId::parse(run)?).await?;
    assert_eq!(
        snap.decisions[0].resolution_note.as_deref(),
        Some("[engineer] remaining cost verified")
    );
    bind(&hub.home, &id, "rotated", false)?;
    assert!(rpc(&t, &h, "tools/list", json!({})).await?["error"].is_object());
    server.abort();
    hub.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_new_designs_need_matching_direct_signoff_before_launch() -> Res<()> {
    let hub = Hub::new().await?;
    let id = hub.register().await?;
    let h = bind(&hub.home, &id, "coach", false)?;
    let t = HubMcpTarget::Local(Arc::clone(&hub.service));
    let mut req = json!({"repo_id":id,"goal":"approved scope v1","rigour":"tweak"});
    assert!(call(&t, &h, "launch_run", req.clone()).await.is_err());
    let dir = hub.home.join("project-agents");
    for kind in ["new_ui", "new_architecture", "new_ui_and_architecture"] {
        req["work_kind"] = json!(kind);
        let err = call(&t, &h, "launch_run", req.clone())
            .await
            .err()
            .ok_or("started early")?
            .to_string();
        let reference = err.split("decision_id=").nth(1).ok_or("no reference")?;
        assert_eq!(reference.len(), 16);
        let proposal: Value =
            serde_json::from_slice(&fs::read(dir.join(format!("proposal-{reference}.json")))?)?;
        let mut accepted = req.clone();
        accepted["decision_id"] = json!(reference);
        assert!(call(&t, &h, "launch_run", accepted.clone()).await.is_err());
        save(
            &dir.join(format!("approved-{reference}.json")),
            &json!({"message_id":"direct-1","proposal":proposal}),
        )?;
        let mut changed = accepted.clone();
        changed["goal"] = json!("changed scope v2");
        assert!(call(&t, &h, "launch_run", changed).await.is_err());
        assert_eq!(
            call(&t, &h, "list_runs", json!({})).await?["runs"],
            json!([])
        );
        if kind == "new_ui_and_architecture" {
            let result = call(&t, &h, "launch_run", accepted).await?;
            let run = result["run_id"].as_str().ok_or("missing run id")?;
            assert_eq!(
                hub.wait_state(run, RunState::is_terminal).await?,
                RunState::Completed
            );
        }
    }
    hub.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn assigned_peer_opens_refreshes_and_watches_without_touching_main() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let (repo, github, _, svc, id) =
        crate::env_and_landing::open_with_toggles(tmp.path(), true, true).await?;
    let svc = Arc::new(svc);
    let home = &svc.engine().options().hub_home;
    let h = bind(home, id.as_str(), "engineer", false)?;
    let other = bind(home, "second", "coach", false)?;
    let t = HubMcpTarget::Local(Arc::clone(&svc));
    let main = git(&repo, &["rev-parse", "origin/main"])?;
    let start = call(
        &t,
        &h,
        "launch_run",
        json!({"repo_id":id,"goal":"scoped fix","work_kind":"routine","rigour":"tweak"}),
    )
    .await?;
    let run = RunId::parse(start["run_id"].as_str().ok_or("missing id")?)?;
    assert_eq!(
        svc.engine().wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    assert_eq!(github.pr_count(), 0, "auto-land must defer to the peer");
    let args = json!({"run_id":run});
    assert!(call(&t, &other, "land_pr", args.clone()).await.is_err());
    let pr = call(&t, &h, "land_pr", args.clone()).await?;
    assert_eq!(pr["number"], 1);
    assert_eq!(pr["babysitter"]["state"], "watching", "{pr}");
    let watcher = json!({"id":pr["babysitter"]["id"]});
    assert_eq!(call(&t, &h, "land_pr", args).await?["number"], 1);
    assert_eq!(github.pr_count(), 1);
    for op in [
        "step_pr_babysitter",
        "stop_pr_babysitter",
        "restart_pr_babysitter",
    ] {
        assert!(call(&t, &other, op, watcher.clone()).await.is_err());
    }
    assert_eq!(
        call(&t, &h, "stop_pr_babysitter", watcher.clone()).await?["state"],
        "failed"
    );
    assert_eq!(
        call(&t, &h, "restart_pr_babysitter", watcher.clone()).await?["state"],
        "watching"
    );
    call(&t, &h, "step_pr_babysitter", watcher).await?;
    assert_eq!(git(&repo, &["rev-parse", "origin/main"])?, main);
    assert!(!github.calls().iter().any(|c| c.starts_with("merge ")));
    svc.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn draft_before_any_run_tracks_green_ci_and_protects_the_base() -> Res<()> {
    use swarm_github::{CiCheckSummary, MergeableState, PrDetails};
    let tmp = tempfile::tempdir()?;
    let (repo, github, _, svc, id) =
        crate::env_and_landing::open_with_toggles(tmp.path(), true, true).await?;
    let svc = Arc::new(svc);
    let home = &svc.engine().options().hub_home;
    let h = bind(home, id.as_str(), "coach", false)?;
    let t = HubMcpTarget::Local(Arc::clone(&svc));
    let main = git(&repo, &["rev-parse", "origin/main"])?;
    git(&repo, &["switch", "-qc", "fix/first"])?;
    git(
        &repo,
        &["commit", "--allow-empty", "-qm", "work in progress"],
    )?;
    let head = git(&repo, &["rev-parse", "HEAD"])?;
    let mut args = json!({"branch":"main","head_sha":main,"title":"Partial change","body":"CI pending","draft":true});
    assert!(call(&t, &h, "open_pr", args.clone()).await.is_err());
    args["branch"] = json!("fix/first");
    assert!(call(&t, &h, "open_pr", args.clone()).await.is_err());
    assert_eq!(github.pr_count(), 0);
    args["head_sha"] = json!(head);
    let pr = call(&t, &h, "open_pr", args.clone()).await?;
    assert_eq!(pr["is_draft"], true);
    assert_eq!(pr["babysitter"]["state"], "watching");
    let watch = json!({"id":pr["babysitter"]["id"]});
    let mut info: swarm_github::PullRequestInfo = serde_json::from_value(pr)?;
    info.mergeable = MergeableState::Mergeable;
    for (status, state) in [("pending", "watching"), ("completed", "ready")] {
        github.set_pr_state(PrDetails {
            info: info.clone(),
            checks: vec![CiCheckSummary {
                name: "ci".into(),
                status: status.into(),
                conclusion: (status == "completed").then(|| "success".into()),
                details_url: None,
            }],
            review_threads: vec![],
            reviews_approved_count: 0,
            reviews_changes_requested_count: 0,
        });
        let result = call(&t, &h, "step_pr_babysitter", watch.clone()).await?;
        assert_eq!(result["record"]["state"], state, "{result}");
    }
    git(&repo, &["commit", "--allow-empty", "-qm", "follow-up"])?;
    args["head_sha"] = json!(git(&repo, &["rev-parse", "HEAD"])?);
    let updated = call(&t, &h, "open_pr", args).await?;
    assert_eq!(updated["number"], 1);
    assert_eq!(updated["babysitter"]["state"], "watching");
    assert_eq!(github.pr_count(), 1);
    assert_eq!(git(&repo, &["rev-parse", "origin/main"])?, main);
    assert_eq!(
        call(&t, &h, "list_runs", json!({})).await?["runs"],
        json!([])
    );
    svc.shutdown().await;
    Ok(())
}
