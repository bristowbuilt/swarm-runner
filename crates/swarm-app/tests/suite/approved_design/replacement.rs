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
