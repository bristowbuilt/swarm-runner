//! A cancelled batch keeps its open findings and rejected repairs, whichever of its issues asks
//! for it next. Each request either starts a run that owes all of them, or starts no run.

use std::time::Duration;

use serde_json::{Value, json};
use swarm_core::{
    controls::Actor,
    ids::RunId,
    scheduler::{RunSnapshot, RunState},
};
use swarm_store::StoreError;

use super::env::{EMPTY, Env, Faults, ISSUE_B, UNRELATED, edited};
use crate::common::{Res, WAIT, git};

/// What a run still owes, labelled so a failure names what was lost.
fn debts(s: &RunSnapshot) -> Value {
    json!({
        "findings": s.delivery_status().blockers,
        "repairs": s.repair_attempts,
        "fix_rounds": s.completed_council_fix_rounds,
        "reviewed_head": s.prev_council_head,
    })
}

async fn runs(e: &Env) -> Res<usize> {
    Ok(e.svc.engine().hub().list_runs(None).await?.len())
}

fn attempt(e: &Env, n: u32) -> Value {
    let mut request = e.request();
    request["attempt"] = json!(n);
    request
}

/// The same approved batch, asked for by its second issue.
fn other_issue(e: &Env) -> Value {
    edited(e.request(), |r| r["issue_uuid"] = json!(ISSUE_B))
}

/// Cancels `id`, waits until its resources are free and returns its checkpoint.
async fn cancel(e: &Env, id: &RunId) -> Res<RunSnapshot> {
    let engine = e.svc.engine();
    engine.cancel_run(id, Actor::Owner).await?;
    tokio::time::timeout(WAIT, async {
        while engine.hub().scoped_owner(id.clone()).await?.is_some() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok::<_, StoreError>(())
    })
    .await??;
    let snapshot = engine.snapshot(id).await?;
    assert_eq!(snapshot.state, RunState::Cancelled);
    Ok(snapshot)
}

/// Issue A's run, cancelled with one confirmed finding and one rejected repair. Real workers
/// leave both: the only fix round allowed adds an unapproved file.
async fn cancelled_with_open_work() -> Res<(Env, RunSnapshot)> {
    let e = Env::open().await?;
    let config = e.home.join("owner-config.toml");
    let text = std::fs::read_to_string(&config)?;
    let one_round = text.replace("[budget]\n", "[budget]\nmax_council_fix_rounds=1\n");
    std::fs::write(&config, one_round)?;
    e.play(Faults {
        council: true,
        ..Faults::default()
    });
    let id = e.admit(e.request()).await?;
    e.wait(&id, RunState::Paused).await?;
    let prior = cancel(&e, &id).await?;
    assert_eq!(
        (
            prior.delivery_status().blockers.len(),
            prior.repair_attempts.len(),
            prior.completed_council_fix_rounds,
        ),
        (1, 1, 1),
        "the fixture must leave open work"
    );
    Ok((e, prior))
}

/// Sends `request`. Returns its run, which must owe everything `prior` left open, or `None`
/// when it was refused, which must not have started one.
async fn readmit(e: &Env, prior: &RunSnapshot, request: Value) -> Res<Option<RunId>> {
    // The run stops at its second builder, before any review could settle a finding.
    e.play(Faults {
        quota: true,
        ..Faults::default()
    });
    let before = runs(e).await?;
    let reply = e.call("admit_run_v1", request).await?;
    let Some(id) = reply["run_id"].as_str() else {
        assert_eq!(runs(e).await?, before, "a refused request started a run");
        return Ok(None);
    };
    let id = RunId::parse(id)?;
    let next = e.wait(&id, RunState::Paused).await?;
    // A carried repair names the run that made it, so the new run never replays it.
    let mut owed = prior.clone();
    for repair in &mut owed.repair_attempts {
        repair
            .predecessor
            .get_or_insert_with(|| prior.run_id.clone());
    }
    assert_eq!(
        debts(&next),
        debts(&owed),
        "admitted without the open work of cancelled run {}",
        prior.run_id
    );
    Ok(Some(id))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_open_batch_is_not_reset_through_its_other_issue() -> Res<()> {
    let (e, prior) = cancelled_with_open_work().await?;
    let first = readmit(&e, &prior, other_issue(&e)).await?;
    let again = readmit(&e, &prior, other_issue(&e)).await?;
    assert_eq!(again, first, "a duplicate got another answer");
    e.svc.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn naming_the_predecessor_does_not_reset_an_open_batch() -> Res<()> {
    let (e, prior) = cancelled_with_open_work().await?;
    let mut request = other_issue(&e);
    request["predecessor_run_id"] = json!(prior.run_id);
    let first = readmit(&e, &prior, request.clone()).await?;
    let again = readmit(&e, &prior, request).await?;
    assert_eq!(again, first, "a duplicate got another answer");
    e.svc.shutdown().await;
    Ok(())
}

/// A request refused while the recovered run is live must not start clean once that run ends,
/// and the batch keeps one line of runs whichever issue asks next.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_batch_keeps_one_line_of_runs_across_its_issues() -> Res<()> {
    let (e, prior) = cancelled_with_open_work().await?;
    let recovered = readmit(&e, &prior, attempt(&e, 2)).await?;
    let recovered = recovered.ok_or("recovery through the same issue was refused")?;
    let second = readmit(&e, &prior, other_issue(&e)).await?;
    assert_eq!(second, None, "the batch already has a live run");

    let mut last = cancel(&e, &recovered).await?;
    let other = readmit(&e, &last, other_issue(&e)).await?;
    if let Some(id) = &other {
        last = cancel(&e, id).await?;
    }
    match readmit(&e, &last, attempt(&e, 3)).await? {
        Some(id) => {
            let bound = e.binding(&id).await?.policy["predecessor_run_id"].clone();
            assert_eq!(bound, json!(last.run_id), "it skipped the batch's last run");
        }
        None => assert!(other.is_some(), "no issue can recover the batch"),
    }
    e.svc.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recovery_and_duplicates_share_one_claim() -> Res<()> {
    let (e, prior) = cancelled_with_open_work().await?;
    let replay = e.admit(e.request()).await?;
    assert_eq!(replay, prior.run_id, "a replay must attach to its own run");
    assert_eq!(runs(&e).await?, 1);

    e.play(Faults {
        quota: true,
        ..Faults::default()
    });
    let (one, two) = tokio::join!(e.admit(attempt(&e, 2)), e.admit(attempt(&e, 2)));
    let id = one?;
    assert_eq!(two?, id);
    assert_ne!(id, prior.run_id);
    let attached = readmit(&e, &prior, attempt(&e, 2)).await?;
    assert_eq!(attached, Some(id));
    assert_eq!(runs(&e).await?, 2);
    e.svc.shutdown().await;
    Ok(())
}

/// A second approved batch in the same repository, on the same base, files and revisions.
fn with_unrelated_batch(e: &Env) -> Res<Value> {
    let mut entry = e.entry();
    for path in ["/source", "/design/source"] {
        let source = entry.pointer_mut(path).ok_or("source")?;
        source["batch"] = json!("batch-2");
        source["issues"] = json!({UNRELATED: {"key": "EX-3", "requirements": {"C-R1": EMPTY}}});
    }
    let design = &mut entry["design"];
    design["steps"] = json!([{
        "owner": "list", "paths": design["scope"], "requires": ["C-R1"], "change": "Render it."
    }]);
    design["proofs"] = json!({"C-R1": design["proofs"]["B-R1"]});
    design["formal"]["binding"] = json!({"C-R1": "test_shows_empty"});

    let mut all = e.with_design(&e.entry())?;
    let mut approval = all["approvals"]["apr-1"].clone();
    approval["approval_ref"] = json!("apr-2");
    approval["delivery_scope"]["issues"] = json!({UNRELATED: ["C-R1"]});
    all["approvals"]["apr-2"] = approval;
    all["approved_designs"]["apr-2"] = entry;
    Ok(all)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unrelated_batch_neither_owes_nor_settles_the_open_work() -> Res<()> {
    let (e, prior) = cancelled_with_open_work().await?;
    e.save_inventory(&with_unrelated_batch(&e)?)?;
    let request = edited(e.request(), |r| {
        r["issue_uuid"] = json!(UNRELATED);
        r["approval_ref"] = json!("apr-2");
        r["issue_requirements"] = json!({UNRELATED: ["C-R1"]});
    });
    let id = e.admit(request).await?;
    let started = e.svc.engine().snapshot(&id).await?;
    let binding = e.binding(&id).await?;
    let design = binding.approved_design()?.ok_or("unbound")?;
    assert_eq!(design.source().batch, "batch-2");
    assert_eq!(binding.policy.get("predecessor_run_id"), None);
    assert_eq!(
        debts(&started),
        json!({"findings": [], "repairs": [], "fix_rounds": 0, "reviewed_head": null})
    );

    // Its later, clean run must not stand in for the cancelled one.
    cancel(&e, &id).await?;
    let recovered = readmit(&e, &prior, attempt(&e, 2)).await?;
    assert!(recovered.is_some(), "an unrelated run blocked recovery");
    e.svc.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_moved_base_starts_no_run_and_keeps_the_open_work() -> Res<()> {
    let (e, prior) = cancelled_with_open_work().await?;
    let turns = e.driver.requests().len();
    git(
        &e.repo,
        &["commit", "-q", "--allow-empty", "-m", "moved on"],
    )?;
    for request in [attempt(&e, 2), other_issue(&e)] {
        let started = readmit(&e, &prior, request).await?;
        assert_eq!(started, None, "launched from a stale approved base");
    }
    assert_eq!(e.driver.requests().len(), turns);

    git(&e.repo, &["reset", "-q", "--hard", &e.base])?;
    let recovered = readmit(&e, &prior, attempt(&e, 2)).await?;
    assert!(recovered.is_some(), "the refusal blocked recovery");
    e.svc.shutdown().await;
    Ok(())
}

/// `all` plus `apr-2`: the same batch approved again as `rev-2` on `e.base`, replacing `apr-1`.
fn with_renewal(e: &Env, mut all: Value) -> Res<Value> {
    let mut renewed = e.with_design(&e.entry())?;
    let mut approval = renewed["approvals"]["apr-1"].take();
    approval["approval_ref"] = json!("apr-2");
    approval["supersedes_approval_ref"] = json!("apr-1");
    approval["design_revision"] = json!("rev-2");
    approval["delivery_scope"]["design_revision"] = json!("rev-2");
    all["approvals"]["apr-2"] = approval;
    all["approved_designs"]["apr-2"] = renewed["approved_designs"]["apr-1"].take();
    Ok(all)
}

/// Asks for the renewed batch through `issue`, on `e.base`.
fn renewal(e: &Env, issue: &str, n: u32) -> Value {
    let mut request = attempt(e, n);
    request["issue_uuid"] = json!(issue);
    request["approval_ref"] = json!("apr-2");
    for key in ["brief_revision", "design_revision"] {
        request[key] = json!("rev-2");
    }
    request
}

/// A replacement refused before dispatch keeps its key but not the batch. Once the owner approves
/// the batch again on the new base, that approval recovers the work and the old key never can.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_renewed_approval_recovers_work_after_a_moved_base_denial() -> Res<()> {
    use super::env::ISSUE_A;

    // The first case is the control: the same renewal with no denied replacement before it.
    for (issue, denied) in [(ISSUE_A, false), (ISSUE_A, true), (ISSUE_B, true)] {
        let case = format!("through {issue}, denied first: {denied}");
        let (mut e, prior) = cancelled_with_open_work().await?;
        let (old_base, old_request) = (e.base.clone(), attempt(&e, 2));
        let old_inventory = e.with_design(&e.entry())?;
        let turns = e.driver.requests().len();
        git(
            &e.repo,
            &["commit", "-q", "--allow-empty", "-m", "moved on"],
        )?;
        let new_base = git(&e.repo, &["rev-parse", "HEAD"])?;
        if denied {
            let started = readmit(&e, &prior, old_request.clone()).await?;
            assert_eq!(started, None, "launched from a stale base {case}");
        }
        e.restart().await?;
        if denied {
            let started = readmit(&e, &prior, old_request.clone()).await?;
            assert_eq!(started, None, "a restart released the old key {case}");
        }
        assert_eq!(runs(&e).await?, 1, "{case}");
        assert_eq!(e.driver.requests().len(), turns, "{case}");
        let kept = e.svc.engine().snapshot(&prior.run_id).await?;
        assert_eq!(debts(&kept), debts(&prior), "{case}");

        // The old grant stays active, so only the batch's history can refuse the old key.
        e.base.clone_from(&new_base);
        e.save_inventory(&with_renewal(&e, old_inventory)?)?;
        let id = readmit(&e, &prior, renewal(&e, issue, 1)).await?;
        let id = id.ok_or_else(|| format!("the renewal was refused {case}"))?;
        let again = readmit(&e, &prior, renewal(&e, issue, 1)).await?;
        assert_eq!(again.as_ref(), Some(&id), "a duplicate moved {case}");
        let binding = e.binding(&id).await?;
        assert_eq!(
            binding.policy["predecessor_run_id"],
            json!(prior.run_id),
            "{case}"
        );
        let design = binding.approved_design()?.ok_or("unbound")?;
        assert_eq!(design.approval_ref.as_str(), "apr-2", "{case}");
        // Both issues and every requirement, on the new base.
        assert_eq!(serde_json::to_value(design.source())?, e.source(), "{case}");

        // The old key starts nothing while the renewed run lives, nor after it ends, even with
        // the checkout back on the base it was approved for.
        let started = readmit(&e, &prior, old_request.clone()).await?;
        assert_eq!(started, None, "the old key launched beside {id} {case}");
        let last = cancel(&e, &id).await?;
        git(&e.repo, &["reset", "-q", "--hard", &old_base])?;
        let started = readmit(&e, &last, old_request).await?;
        assert_eq!(started, None, "the old key launched after {id} {case}");

        // Nor does it hold up the renewed line, which still owes everything.
        git(&e.repo, &["reset", "-q", "--hard", &new_base])?;
        let next = readmit(&e, &last, renewal(&e, issue, 2)).await?;
        let next = next.ok_or_else(|| format!("the old key blocked the next attempt {case}"))?;
        let bound = e.binding(&next).await?.policy["predecessor_run_id"].clone();
        assert_eq!(bound, json!(last.run_id), "{case}");
        assert_eq!(runs(&e).await?, 3, "{case}");
        e.svc.shutdown().await;
    }
    Ok(())
}

/// Moves the checkout on by one commit and returns the new head.
fn move_head(e: &Env) -> Res<String> {
    git(
        &e.repo,
        &["commit", "-q", "--allow-empty", "-m", "moved on"],
    )?;
    git(&e.repo, &["rev-parse", "HEAD"])
}

/// `all` plus `apr-3`: the same batch approved as `rev-3` on `e.base`, replacing `replaces`.
fn with_second_renewal(e: &Env, mut all: Value, replaces: &str) -> Res<Value> {
    let mut renewed = with_renewal(e, e.with_design(&e.entry())?)?;
    let mut approval = renewed["approvals"]["apr-2"].take();
    approval["approval_ref"] = json!("apr-3");
    approval["supersedes_approval_ref"] = json!(replaces);
    approval["design_revision"] = json!("rev-3");
    approval["delivery_scope"]["design_revision"] = json!("rev-3");
    all["approvals"]["apr-3"] = approval;
    all["approved_designs"]["apr-3"] = renewed["approved_designs"]["apr-2"].take();
    Ok(all)
}

/// `request` starts no run, and the Hub records a denial rather than only refusing it.
async fn assert_denied(e: &Env, prior: &RunSnapshot, request: &Value) -> Res<()> {
    use swarm_engine::execution::AdmitRunRequest;

    assert_eq!(readmit(e, prior, request.clone()).await?, None);
    let key = serde_json::from_value::<AdmitRunRequest>(request.clone())?.claim_key()?;
    let hub = e.svc.engine().hub();
    let record = hub.execution_read(move |r| r.by_key(&key)).await?;
    let record = record.ok_or("the denial kept no claim")?;
    assert_eq!(record.state.outcomes["admission:denied"], json!(true));
    Ok(())
}

/// The base can move again before a renewal starts. Only an approval that replaces the latest
/// denied one recovers the work, and it still recovers it from the run that did the work.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_twice_denied_batch_is_recovered_only_by_the_latest_approval() -> Res<()> {
    use super::env::ISSUE_A;

    let (mut e, prior) = cancelled_with_open_work().await?;
    let turns = e.driver.requests().len();
    let first = (e.base.clone(), attempt(&e, 2));
    let inventory = e.with_design(&e.entry())?;
    e.base = move_head(&e)?;
    assert_denied(&e, &prior, &first.1).await?;

    let inventory = with_renewal(&e, inventory)?;
    e.save_inventory(&inventory)?;
    let second = (e.base.clone(), renewal(&e, ISSUE_A, 1));
    e.base = move_head(&e)?;
    assert_denied(&e, &prior, &second.1).await?;
    e.restart().await?;
    for (base, request) in [&first, &second] {
        let started = readmit(&e, &prior, request.clone()).await?;
        assert_eq!(started, None, "a restart released the key for {base}");
    }

    let mut third = renewal(&e, ISSUE_B, 1);
    third["approval_ref"] = json!("apr-3");
    for key in ["brief_revision", "design_revision"] {
        third[key] = json!("rev-3");
    }
    // The control: one request, and a grant that differs only in the approval it replaces.
    e.save_inventory(&with_second_renewal(&e, inventory.clone(), "apr-1")?)?;
    let skipped = readmit(&e, &prior, third.clone()).await?;
    assert_eq!(skipped, None, "apr-3 skipped the denied apr-2");
    assert_eq!(e.driver.requests().len(), turns);

    e.save_inventory(&with_second_renewal(&e, inventory, "apr-2")?)?;
    let id = readmit(&e, &prior, third.clone()).await?;
    let id = id.ok_or("the second renewal was refused")?;
    let again = readmit(&e, &prior, third.clone()).await?;
    assert_eq!(again.as_ref(), Some(&id), "a duplicate moved");
    let binding = e.binding(&id).await?;
    assert_eq!(binding.policy["predecessor_run_id"], json!(prior.run_id));
    let design = binding.approved_design()?.ok_or("unbound")?;
    assert_eq!(design.approval_ref.as_str(), "apr-3");
    assert_eq!(serde_json::to_value(design.source())?, e.source());

    // Each old grant is still active, so on its own base only the history can refuse its key.
    let last = cancel(&e, &id).await?;
    e.restart().await?;
    for (base, request) in [first, second] {
        git(&e.repo, &["reset", "-q", "--hard", &base])?;
        let started = readmit(&e, &last, request).await?;
        assert_eq!(started, None, "the old key for {base} launched after {id}");
    }
    git(&e.repo, &["reset", "-q", "--hard", &e.base])?;
    assert_eq!(e.admit(third).await?, id, "a replay left its own run");
    assert_eq!(runs(&e).await?, 2);
    e.svc.shutdown().await;
    Ok(())
}
