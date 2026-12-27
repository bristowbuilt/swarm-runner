use super::*;
use reqwest::StatusCode;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn identical_admission_waits_for_one_shared_slot() -> Res<()> {
    let h = Hub::new().await?;
    h.hold.store(true, Ordering::SeqCst);
    let repo = h.register().await?;
    save(&h, &config(&repo))?;
    inventory(&h, &repo)?;
    let listener = bind_loopback(0).await?;
    let url = format!(
        "http://{}/api/execution/admit_run_v1",
        listener.local_addr()?
    );
    let server = tokio::spawn(serve_loopback(Arc::clone(&h.service), listener));
    let http = reqwest::Client::builder().no_proxy().build()?;
    let send = |body: &Value| {
        http.post(&url)
            .header(AUTHORIZATION, format!("SwarmDispatcher {TOKEN}"))
            .json(body)
            .send()
    };
    let base = git(&h.repo, &["rev-parse", "HEAD"])?;
    let request = |i: u32| {
        json!({"workspace_id":"ws","repo_id":repo,"policy_version":"v1",
        "attempt":1,"issue_uuid":format!("71a29442-b59a-4508-99cf-0865702f630{i}"),
        "brief_revision":"rev","base_sha":base,"correlation_id":format!("corr-{i}"),
        "title":"Synthetic","goal":"private fixture goal"})
    };
    let engine = h.service.engine();
    let a = send(&request(1))
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    let first = RunId::parse(a["run_id"].as_str().ok_or("missing first run")?)?;
    let second = request(2);
    for _ in 0..2 {
        let busy = send(&second).await?;
        assert_eq!(busy.status(), StatusCode::TOO_MANY_REQUESTS);
        let body = busy.text().await?;
        assert!(
            !body.contains("private fixture") && !body.contains(&repo) && !body.contains(TOKEN)
        );
    }
    let key = serde_json::from_value::<swarm_engine::execution::AdmitRunRequest>(second.clone())?
        .claim_key()?;
    let record = engine
        .hub()
        .execution_read(move |r| r.by_key(&key))
        .await?
        .ok_or("second claim")?;
    assert_eq!(record.state.outcomes["admission:denied"], true);
    let expected = record.binding.run_id;
    assert!(engine.hub().get_run(&expected).await?.is_none());
    let mut changed = second.clone();
    changed["goal"] = json!("different");
    assert_eq!(send(&changed).await?.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        http.post(&url).json(&second).send().await?.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(engine.list_runs(None).await?.len(), 1);
    engine.cancel_run(&first, Actor::Owner).await?;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !engine
            .hub()
            .execution_leases(&first, chrono::Utc::now().timestamp_millis())
            .await?
            .is_empty()
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        Res::Ok(())
    })
    .await??;
    for _ in 0..2 {
        let b = send(&second)
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
        assert_eq!(b["run_id"], expected.as_str());
        assert_ne!(b["state"], "held");
    }
    assert_eq!(engine.list_runs(None).await?.len(), 2);
    engine.cancel_run(&expected, Actor::Owner).await?;
    server.abort();
    h.shutdown().await;
    Ok(())
}
