//! Delivery cases independent of the installed host or any external account.
use super::{Arc, Job, Lane, Res, RunId, RunState, Value, git, json, workers};
use crate::execution::stream;
use serde_json::Map;
use swarm_app::HubMcpTarget;
use swarm_core::gates::ProofKind;

fn issue(id: usize) -> String {
    format!("{id:08}-1111-4111-8111-111111111111")
}

fn design(lane: &Lane) -> Res<(Value, Value)> {
    let mut issues = Map::new();
    let mut proofs = Map::new();
    let mut requirements = Map::new();
    let mut steps = vec![];
    let mut paths = vec![];
    for &i in lane.job.ids() {
        let goal = workers::GOALS[i - 1];
        let name = format!("R{i}");
        let files = lane.job.scope(i);
        issues.insert(
            issue(i),
            json!({"key":format!("F-{i}"),"requirements":{(name.clone()):goal}}),
        );
        steps.push(json!({"owner":lane.who,"paths":files,"requires":[name],"change":goal}));
        paths.extend(files);
        proofs.insert(
            name.clone(),
            json!({"invariant":"Reject malformed records",
            "before":"Exercise the approved record examples","expected":goal,
            "check":"Check quoted and malformed input","recovery":"Retry the input"}),
        );
        requirements.insert(issue(i), json!([name]));
    }
    let source = json!({"batch":"records","repo":lane.repo_id,"base":lane.tip()?,
        "policy_revision":"v1","spec_revision":"spec-1","minimum_mode":"standard",
        "allowed_paths":paths,"issues":issues});
    let record = json!({"schema":"astra-design/v1","source":source,"mode":"standard",
        "rationale":"Local converter using the existing format","scope":paths,
        "reuse":["Reuse records.json"],"complexity":"One format boundary",
        "infrastructure":[],"non_goals":["No live services"],"steps":steps,"proofs":proofs,
        "review":"Independent review of the final diff","stop":["A new store or service"],
        "rollback":"Revert this batch","formal":null});
    let batch = json!({"source":source,"review":{"approval_ref":"approved-1",
        "design_revision":"rev-1","design":record}});
    Ok((batch, Value::Object(requirements)))
}

async fn rpc(lane: &Lane, method: &str, args: Value) -> Res<Value> {
    let key = format!("SwarmDispatcher replay-{}-{}", lane.who, "d".repeat(32));
    stream(
        &HubMcpTarget::Local(Arc::clone(&lane.service)),
        method,
        args,
        &key,
    )
    .await
}

async fn reject_mutable_suite(lane: &Lane, batch: &Value, req: &Value) -> Res<()> {
    let mut bad = batch.clone();
    let files = json!(["json.py", "tests/t2.sh"]);
    bad["source"]["allowed_paths"] = files.clone();
    let source = bad["source"].clone();
    let record = &mut bad["review"]["design"];
    record["source"] = source;
    record["scope"] = files.clone();
    record["steps"][0]["paths"] = files;
    lane.authorize(&bad, &json!([]), true)?;
    assert!(rpc(lane, "admit_run_v1", req.clone()).await?.is_null());
    assert_eq!(lane.service.engine().list_runs(None).await?.len(), 0);
    lane.authorize(batch, &json!([]), true)
}

#[derive(Copy, Clone)]
enum Landing {
    Apply,
    StampLost,
    MergeReadback,
}

async fn exercise_landing(
    lane: &Lane,
    run: &RunId,
    context: &Value,
    r: &Value,
    mode: Landing,
) -> Res<()> {
    let head = r["result_sha"].as_str().ok_or("result")?;
    let engine = lane.service.engine();
    let entry = engine.get_run(run).await?;
    let branch = format!("refs/heads/{}", entry.run_branch);
    match mode {
        Landing::Apply => {
            engine.apply_run(run).await?;
            assert_eq!(lane.tip()?, head);
        }
        Landing::StampLost => {
            // Simulate a crash immediately after Git succeeds, before the Hub writes its stamp.
            git(&lane.repo, &["merge", "--ff-only", head])?;
            assert!(engine.get_run(run).await?.applied_at_utc.is_none());
            engine.apply_run(run).await?;
            assert_eq!(lane.tip()?, head);
        }
        Landing::MergeReadback => {
            git(
                &lane.repo,
                &[
                    "commit",
                    "--allow-empty",
                    "-qm",
                    "independent base progress",
                ],
            )?;
            let moved = lane.tip()?;
            let stale = rpc(lane, "execution_snapshot_v1", context.clone()).await?;
            assert_eq!(stale["receipt"]["landed"], false, "{stale}");
            assert_eq!(stale["receipt"]["landing_hold"], "base_moved");
            assert_eq!(stale["receipt"]["quality"], r["quality"]);
            assert!(engine.apply_run(run).await.is_err());
            assert!(engine.reviewed_result(run).await.is_err());
            assert_eq!(lane.tip()?, moved);
            assert!(engine.get_run(run).await?.applied_at_utc.is_none());
            // Identical trees are insufficient. A squash does not include the tested commit.
            git(&lane.repo, &["merge", "--squash", head])?;
            git(
                &lane.repo,
                &["commit", "-qm", "squash without reviewed history"],
            )?;
            assert_eq!(
                git(&lane.repo, &["rev-parse", "HEAD^{tree}"])?,
                git(&lane.repo, &["rev-parse", &format!("{head}^{{tree}}")])?
            );
            let squash = rpc(lane, "execution_snapshot_v1", context.clone()).await?;
            assert_eq!(squash["receipt"]["landing_hold"], "base_moved");
            assert_eq!(squash["receipt"]["landed"], false);
            assert!(engine.get_run(run).await?.applied_at_utc.is_none());
            assert!(engine.apply_run(run).await.is_err());
            // Only the actual merge contains the reviewed commit.
            git(
                &lane.repo,
                &["merge", "--no-ff", "-m", "owner merged outside Hub", head],
            )?;
            git(&lane.repo, &["update-ref", "-d", &branch, head])?;
        }
    }
    Ok(())
}

async fn verify_history(
    lane: &Lane,
    run: &RunId,
    context: Value,
    r: &Value,
    mode: Landing,
) -> Res<()> {
    let head = r["result_sha"].as_str().ok_or("result")?;
    let engine = lane.service.engine();
    let branch = format!("refs/heads/{}", engine.get_run(run).await?.run_branch);
    let landed = rpc(lane, "execution_snapshot_v1", context.clone()).await?;
    assert_eq!(landed["receipt"]["landed"], true);
    assert_eq!(landed["receipt"]["quality"], r["quality"]);
    assert_eq!(
        landed["receipt"]["issue_evidence"]
            .as_array()
            .ok_or("issues")?
            .len(),
        lane.job.ids().len()
    );
    let stamp = engine
        .get_run(run)
        .await?
        .applied_at_utc
        .ok_or("lost applied stamp")?;
    if !matches!(mode, Landing::MergeReadback) {
        git(&lane.repo, &["update-ref", "-d", &branch, head])?;
    }
    assert_eq!(
        rpc(lane, "execution_snapshot_v1", context.clone()).await?["receipt"],
        landed["receipt"]
    );
    assert_eq!(
        engine.get_run(run).await?.applied_at_utc.as_ref(),
        Some(&stamp)
    );
    // Revocation prevents *new* delivery. It cannot unland an exact commit
    // already on the branch or erase that receipt from read-only history.
    let file = lane.hub.join("resources.json");
    let mut inventory: Value = serde_json::from_slice(&std::fs::read(&file)?)?;
    inventory["approvals"]["approved-1"]["active"] = json!(false);
    std::fs::write(file, inventory.to_string())?;
    assert_eq!(
        rpc(lane, "execution_snapshot_v1", context).await?["receipt"],
        landed["receipt"]
    );
    Ok(())
}

async fn run(job: Job, expected: &str, mode: Landing) -> Res<()> {
    let temp = tempfile::tempdir()?;
    let cases = json!([
        {"input":"1|Amy","json":{"id":1,"name":"Amy"}},
        {"input":"2|Mia, Bee","json":{"id":2,"name":"Mia, Bee"}},
        {"input":"oops","error":true}
    ]);
    let mut lane = Lane::open(job, &temp.path().canonicalize()?, &cases).await?;
    let base = lane.tip()?;
    let (batch, requirements) = design(&lane)?;
    lane.authorize(&batch, &json!([]), true)?;
    let mut context = json!({"workspace_id":format!("work-{}",lane.who),"repo_id":lane.repo_id,
        "issue_uuid":issue(job.ids()[0]),"policy_version":"v1","brief_revision":"rev-1",
        "attempt":1,"correlation_id":"corr-1","base_sha":base});
    let mut req = context.clone();
    req["title"] = json!("Checked records");
    req["goal"] = json!("Preserve the format and check all malformed cases");
    req["rigour"] = json!("standard");
    req["approval_ref"] = json!("approved-1");
    req["design_revision"] = json!("rev-1");
    req["issue_requirements"] = requirements.clone();
    if job == Job::Extraction {
        reject_mutable_suite(&lane, &batch, &req).await?;
    }
    let reply = rpc(&lane, "admit_run_v1", req.clone()).await?;
    let run = RunId::parse(reply["run_id"].as_str().ok_or("no admission")?)?;
    assert_eq!(lane.run_until(RunState::Completed).await?, run);
    lane.restart().await?;
    assert_eq!(
        rpc(&lane, "admit_run_v1", req).await?["run_id"],
        run.as_str()
    );
    assert_eq!(lane.service.engine().list_runs(None).await?.len(), 1);
    context["run_id"] = json!(run);
    let before = rpc(&lane, "execution_snapshot_v1", context.clone()).await?;
    let r = &before["receipt"];
    assert_eq!(r["approved"], true, "{before}");
    assert_eq!(r["landed"], false);
    assert_eq!(r["quality"]["expected"], requirements);
    assert_eq!(r["quality"]["verification"], expected);
    let head = r["result_sha"].as_str().ok_or("result")?;
    let engine = lane.service.engine();
    let snap = engine.snapshot(&run).await?;
    assert_eq!(engine.reviewed_result(&run).await?, snap.run_root_head);
    assert_eq!(snap.tickets.len(), job.ids().len());
    assert_eq!(snap.specs.len(), 0);
    if job == Job::Extraction {
        assert_eq!(
            git(&lane.repo, &["diff", "--name-only", &base, head])?,
            "json.py"
        );
        let baseline = snap
            .proofs
            .iter()
            .find(|p| p.kind == ProofKind::FullCheck && p.commit_sha.as_str() == base)
            .ok_or("baseline")?;
        let (_, suite) = snap
            .exact_final_proof(&ProofKind::SpecTests)
            .ok_or("after")?;
        assert!(baseline.passed && suite.passed && !suite.summary.is_empty());
        assert_eq!(
            baseline
                .summary
                .split_once(swarm_core::delivery::EQUIVALENCE)
                .ok_or("independent suite")?
                .1,
            suite.summary
        );
    }
    exercise_landing(&lane, &run, &context, r, mode).await?;
    verify_history(&lane, &run, context, r, mode).await?;
    lane.close().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn coach_two_issues_share_one_restart_safe_landed_receipt() -> Res<()> {
    run(Job::CoachBatch, "coach_review", Landing::Apply).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unchanged_extraction_replays_existing_checks_on_base_and_landed_head() -> Res<()> {
    run(Job::Extraction, "equivalent", Landing::Apply).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn apply_recovers_the_missing_stamp_without_moving_git_again() -> Res<()> {
    run(Job::Extraction, "equivalent", Landing::StampLost).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn base_drift_preserves_evidence_and_external_merge_recovers_the_stamp() -> Res<()> {
    run(Job::CoachBatch, "coach_review", Landing::MergeReadback).await
}
