//! The approved design in an execution claim, its successor, and a run's own database.

use serde_json::{Value, json};
use swarm_core::approved_design::ApprovedDesign;
use swarm_core::ids::RunId;
use swarm_core::types::Rigour;
use swarm_store::RunStore;
use swarm_store::execution::Binding;

use crate::admission::{formal_meta, open_hub, plain_meta, seed_terminal, tla_proof};
use crate::common::{Res, TestResult, populated_snapshot, raw, run_store};

const ISSUE: &str = "11111111-1111-4111-8111-111111111111";

type Edit = fn(&mut Binding);

fn design(approval: &str, revision: &str) -> Res<ApprovedDesign> {
    let source = json!({
        "batch": "b-1", "repo": "repo-a", "base": "a".repeat(40), "spec_revision": "s-1",
        "policy_revision": "v1", "minimum_mode": "formal", "allowed_paths": ["src/a.rs"],
        "issues": {ISSUE: {"key": "EX-1", "requirements": {"R1": "Keep the row."}}}
    });
    let bound: ApprovedDesign = serde_json::from_value(json!({
        "approval_ref": approval, "design_revision": revision,
        "design": {
            "schema": "astra-design/v1", "source": source, "mode": "formal", "rationale": "r",
            "scope": ["src/a.rs"], "reuse": ["r"], "complexity": "c", "infrastructure": [],
            "non_goals": ["n"], "review": "r", "stop": ["s"], "rollback": "r",
            "steps": [{"owner": "o", "paths": ["src/a.rs"], "requires": ["R1"], "change": "c"}],
            "proofs": {"R1": {"invariant": "i", "before": "b", "check": "c", "expected": "e",
                              "recovery": "r"}},
            "formal": {"proof": "p", "red_test": "t", "counterexample": "c", "route": "r",
                       "binding": {"R1": "keeps_the_row"}}
        }
    }))?;
    bound.validate()?;
    Ok(bound)
}

fn claim(id: &str, approval: &str, revision: &str, supersedes: Option<&str>) -> Res<Binding> {
    let mut binding = Binding {
        claim_key: id.into(),
        run_id: RunId::parse(id)?,
        identity: json!({
            "workspace_id": "ws", "repo_id": "repo-a", "issue_uuid": ISSUE,
            "base_sha": "a".repeat(40), "policy_version": "v1", "brief_revision": revision
        }),
        policy: json!({"resource": "scope", "issue_requirements": {ISSUE: ["R1"]}}),
    };
    let mut meta = formal_meta(approval, revision, Some(tla_proof()), supersedes)?;
    meta.delivery_scope = Some(serde_json::from_value(json!({
        "base_sha":"a".repeat(40), "policy_version":"v1", "design_revision":revision,
        "issues": {ISSUE: ["R1"]}, "verification":{"kind":"feature"}
    }))?);
    binding.set_rigour_binding(&meta)?;
    Ok(binding)
}

#[test]
fn a_claim_carries_the_design_it_was_approved_for() -> TestResult {
    let approved = design("apr-1", "rev-1")?;
    let mut binding = claim("run-a", "apr-1", "rev-1", None)?;
    assert_eq!(binding.approved_design()?, None);
    binding.set_approved_design(&approved)?;
    assert_eq!(binding.approved_design()?, Some(approved.clone()));
    assert_eq!(binding.policy["issue_requirements"], json!({ISSUE: ["R1"]}));

    // Every field that ties the claim to its approval is checked again on each read.
    let edits: [(&str, Edit); 12] = [
        ("delivery scope", |b| {
            b.policy["rigour_binding"]["delivery_scope"] = Value::Null;
        }),
        ("delivery scope", |b| {
            b.policy["rigour_binding"]["delivery_scope"]["issues"][ISSUE] = json!(["R2"]);
        }),
        ("repository", |b| b.identity["repo_id"] = json!("repo-b")),
        ("base", |b| b.identity["base_sha"] = json!("b".repeat(40))),
        ("policy version", |b| {
            b.identity["policy_version"] = json!("v2");
        }),
        ("brief revision", |b| {
            b.identity["brief_revision"] = json!("rev-2");
        }),
        ("issue is not in", |b| {
            b.identity["issue_uuid"] = json!("22222222-2222-4222-8222-222222222222");
        }),
        ("requirements differ", |b| {
            b.policy["issue_requirements"] = json!({ISSUE: ["R1", "R2"]});
        }),
        ("another approval", |b| {
            b.policy["rigour_binding"]["approval_ref"] = json!("apr-2");
        }),
        ("below the approved", |b| {
            b.policy["rigour_binding"]["minimum_rigour"] = json!("standard");
        }),
        ("exceeds the approved paths", |b| {
            b.policy["approved_design"]["design"]["scope"] = json!(["src/store.rs"]);
        }),
        ("malformed", |b| {
            b.policy["approved_design"]["extra"] = json!(1);
        }),
    ];
    for (want, edit) in edits {
        let mut bad = binding.clone();
        edit(&mut bad);
        let error = bad.approved_design().err().ok_or(want)?.to_string();
        assert!(error.contains(want), "expected '{want}', got: {error}");
    }
    let mut mapped = claim("run-b", "apr-1", "rev-1", None)?;
    mapped.policy["issue_requirements"] = json!({ISSUE: []});
    assert!(mapped.set_approved_design(&approved).is_err());
    Ok(())
}

#[tokio::test]
async fn a_successor_keeps_or_formally_supersedes_the_design() -> TestResult {
    let (_dir, hub) = open_hub().await?;
    let mut first = claim("run-1", "apr-1", "rev-1", None)?;
    first.set_approved_design(&design("apr-1", "rev-1")?)?;
    hub.claim_admission(first.clone()).await?;
    // A repeated request attaches to the stored claim; a changed one is refused.
    assert_eq!(
        hub.claim_admission(first.clone()).await?,
        (first.clone(), false)
    );
    let mut dropped = first.clone();
    dropped
        .policy
        .as_object_mut()
        .ok_or("policy")?
        .remove("approved_design");
    assert!(hub.claim_admission(dropped).await.is_err());

    let same = |id: &str| -> Res<Binding> {
        let mut next = claim(id, "apr-1", "rev-1", None)?;
        next.identity["attempt"] = json!(2);
        Ok(next)
    };
    let without = same("run-2")?;
    let error = without
        .check_design_successor(&first)
        .err()
        .ok_or("dropped")?;
    assert!(error.to_string().contains("drops the approved design"));

    let mut edited = design("apr-1", "rev-1")?;
    edited.design.rationale = "Another reason.".into();
    let mut changed = same("run-3")?;
    changed.set_approved_design(&edited)?;
    let error = changed
        .check_design_successor(&first)
        .err()
        .ok_or("changed")?;
    assert!(error.to_string().contains("changes the approved design"));

    let mut kept = same("run-4")?;
    kept.set_approved_design(&design("apr-1", "rev-1")?)?;
    kept.check_design_successor(&first)?;
    let mut renewed = claim("run-5", "apr-2", "rev-2", Some("apr-1"))?;
    renewed.set_approved_design(&design("apr-2", "rev-2")?)?;
    renewed.check_design_successor(&first)?;
    // Unbound predecessors stay unaffected.
    kept.check_design_successor(&claim("run-0", "apr-1", "rev-1", None)?)?;
    Ok(())
}

#[tokio::test]
async fn an_inferred_replacement_cannot_shed_the_design() -> TestResult {
    let (_dir, hub) = open_hub().await?;
    let meta = plain_meta(Rigour::Formal);
    // Seed the finished run through the shared helper, then compare a design-less successor
    // with one that keeps the design, through the real claim transaction.
    seed_terminal(&hub, "other", "other-issue", Some(&meta), Rigour::Formal).await?;
    let mut first = claim("run-1", "apr-1", "rev-1", None)?;
    first.set_approved_design(&design("apr-1", "rev-1")?)?;
    hub.claim_admission(first).await?;
    let mut run = hub
        .get_run(&RunId::parse("other")?)
        .await?
        .ok_or("seeded run")?;
    run.id = RunId::parse("run-1")?;
    hub.create_run(&run).await?;

    let mut bare = claim("run-2", "apr-1", "rev-1", None)?;
    bare.identity["attempt"] = json!(2);
    let error = hub
        .claim_admission(bare.clone())
        .await
        .err()
        .ok_or("shed")?;
    assert!(
        error.to_string().contains("drops the approved design"),
        "{error}"
    );
    bare.set_approved_design(&design("apr-1", "rev-1")?)?;
    let (stored, fresh) = hub.claim_admission(bare).await?;
    assert!(fresh);
    assert_eq!(stored.policy["predecessor_run_id"], "run-1");
    Ok(())
}

#[tokio::test]
async fn a_run_database_fixes_the_design_at_its_first_save() -> TestResult {
    let (_dir, path, store) = run_store().await?;
    let mut bound = populated_snapshot()?;
    bound.approved_design = Some(Box::new(design("apr-1", "rev-1")?));
    store.save_snapshot(&bound).await?;
    drop(store);
    let store = RunStore::open(&path).await?;
    assert_eq!(store.load_snapshot().await?.as_ref(), Some(&bound));
    store.save_snapshot(&bound).await?;

    let mut changed = bound.clone();
    changed.approved_design = None;
    assert!(store.save_snapshot(&changed).await.is_err());
    changed.approved_design = Some(Box::new(design("apr-1", "rev-2")?));
    assert!(store.save_snapshot(&changed).await.is_err());
    assert_eq!(store.load_snapshot().await?.as_ref(), Some(&bound));

    // An unbound run cannot gain a design later, and a v20 file gains only the table.
    let (_dir, path, store) = run_store().await?;
    let mut unbound = populated_snapshot()?;
    store.save_snapshot(&unbound).await?;
    drop(store);
    raw(&path)?.execute_batch("DROP TABLE approved_design;")?;
    // A damaged current database is not a pre-upgrade unbound run.
    assert!(RunStore::open(&path).await?.load_snapshot().await.is_err());
    raw(&path)?.pragma_update(None, "user_version", 20)?;
    let store = RunStore::open(&path).await?;
    assert_eq!(store.load_snapshot().await?.as_ref(), Some(&unbound));
    unbound.approved_design = Some(Box::new(design("apr-1", "rev-1")?));
    assert!(store.save_snapshot(&unbound).await.is_err());

    raw(&path)?.execute(
        "INSERT INTO approved_design VALUES (1, ?1)",
        [Value::Null.to_string()],
    )?;
    assert!(
        store.load_snapshot().await.is_err(),
        "a damaged record must not read as unbound"
    );
    Ok(())
}
