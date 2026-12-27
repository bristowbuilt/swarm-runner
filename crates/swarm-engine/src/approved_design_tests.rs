//! The trusted entry's limits, and which launches it refuses. End-to-end enforcement is covered by
//! `swarm-app`'s `approved_design` suite.

use super::*;
use serde_json::json;
use swarm_core::types::Rigour;

type R<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const ISSUE: &str = "11111111-1111-4111-8111-111111111111";
const OTHER: &str = "22222222-2222-4222-8222-222222222222";

fn entry(issue: &str) -> Value {
    let source = json!({
        "batch": "batch-1", "repo": "repo-1", "base": "0".repeat(40), "spec_revision": "spec-1",
        "policy_revision": "v1", "minimum_mode": "standard", "allowed_paths": ["src/a.rs"],
        "issues": {issue: {"key": "EX-1", "requirements": {"R1": "Keep the row."}}}
    });
    json!({"source": source, "design": {
        "schema": "astra-design/v1", "source": source, "mode": "standard", "rationale": "Small.",
        "scope": ["src/a.rs"], "reuse": ["src/a.rs"], "complexity": "None.", "infrastructure": [],
        "non_goals": ["No cache."],
        "steps": [{"owner": "rows", "paths": ["src/a.rs"], "requires": ["R1"], "change": "Hold it."}],
        "proofs": {"R1": {"invariant": "The row survives.", "before": "Record.", "check": "Test.",
                          "expected": "The row is there.", "recovery": "Retry."}},
        "review": "Read it.", "stop": ["Ownership changes."], "rollback": "Revert.", "formal": null
    }})
}

fn record(key: &str, repo: &str, active: bool) -> Value {
    json!({"approval_ref": key, "repo_id": repo, "workspace_id": "ws", "policy_version": "v1",
           "active": active, "base_sha": "0".repeat(40), "design_revision": "rev-1",
           "design_floor": "standard"})
}

/// A Hub home whose inventory holds one approval per `(ref, repo, active, entry)`.
fn home(approvals: &[(&str, &str, bool, Option<Value>)]) -> R<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let mut all = json!({"approvals": {}, "approved_designs": {}});
    for (key, repo, active, entry) in approvals {
        all["approvals"][*key] = record(key, repo, *active);
        if let Some(entry) = entry {
            all["approved_designs"][*key] = entry.clone();
        }
    }
    std::fs::write(dir.path().join("resources.json"), all.to_string())?;
    Ok(dir)
}

fn bound(key: Option<&str>) -> R<BoundRigourMetadata> {
    Ok(BoundRigourMetadata {
        minimum_rigour: Rigour::Standard,
        actual_rigour: Rigour::Standard,
        approval_ref: key
            .map(|k| ApprovalRef::try_from(k.to_owned()))
            .transpose()?,
        design_revision: key.map(|_| "rev-1".to_owned()),
        formal_proof: None,
        delivery_scope: None,
        supersedes_approval_ref: None,
    })
}

fn claim(issue: &str, key: Option<&str>) -> R<Binding> {
    let mut claim = Binding {
        claim_key: "key".into(),
        run_id: swarm_core::ids::RunId::parse("run-1")?,
        identity: json!({
            "workspace_id": "ws", "repo_id": "repo-1", "issue_uuid": issue,
            "brief_revision": "rev-1", "base_sha": "0".repeat(40), "attempt": 1,
            "correlation_id": "corr-1", "policy_version": "v1"
        }),
        policy: json!({}),
    };
    claim.set_rigour_binding(&bound(key)?)?;
    Ok(claim)
}

/// `Ok` for an accepted check, or the reason it was refused.
fn reason(result: Result<(), EngineError>) -> String {
    result.map_or_else(|e| e.to_string(), |()| "ok".to_owned())
}

#[test]
fn an_entry_is_limited_by_its_own_size() -> R {
    let decode = |padding: usize| -> R<Result<Option<ApprovedDesign>, EngineError>> {
        let mut entry = entry(ISSUE);
        let rest = entry.to_string().len() - "Small.".len();
        entry["design"]["rationale"] = json!("x".repeat(padding - rest));
        let designs: Designs = serde_json::from_value(json!({"apr-1": entry}))?;
        Ok(designs.decode(&ApprovalRef::try_from("apr-1".to_owned())?, "rev-1"))
    };
    assert!(decode(MAX_APPROVED_DESIGN_BYTES)??.is_some());
    let over = decode(MAX_APPROVED_DESIGN_BYTES + 1)?
        .err()
        .ok_or("accepted")?;
    assert!(over.to_string().contains("65537 bytes"), "{over}");
    Ok(())
}

#[test]
fn a_formal_proof_names_every_file_of_its_target() {
    let pair = FormalProofSpec::TlaPair {
        tla_path: ".swarm/formal/Rows.tla".into(),
        cfg_path: ".swarm/formal/Rows.cfg".into(),
    };
    let script = FormalProofSpec::BaseScript {
        script_path: ".swarm/formal/check".into(),
    };
    for (proof, target, named) in [
        (
            "TLC on .swarm/formal/Rows.tla and .swarm/formal/Rows.cfg",
            &pair,
            true,
        ),
        ("TLC on .swarm/formal/Rows.{tla,cfg}", &pair, true),
        ("TLC on .swarm/formal/RowsFast.tla", &pair, false),
        ("TLC on .swarm/formal/Rows.tla", &pair, false),
        ("TLC on .swarm/formal/Rows.txt", &pair, false),
        ("TLC on other/.swarm/formal/Rows.{tla,cfg}", &pair, false),
        ("Run .swarm/formal/check-unrelated", &script, false),
        ("TLC on Rows", &pair, false),
        ("Run .swarm/formal/check", &script, true),
        ("Run the check", &script, false),
    ] {
        assert_eq!(names_target(proof, target), named, "{proof}");
    }
}

#[test]
fn an_ordinary_launch_cannot_stand_in_for_approved_work() -> R {
    let repo = RepoId::parse("repo-1")?;
    let check = |home: &tempfile::TempDir, actor, key| -> R<String> {
        Ok(reason(guard_ordinary(
            home.path(),
            &repo,
            actor,
            &bound(key)?,
        )))
    };
    let live = home(&[("apr-1", "repo-1", true, Some(entry(ISSUE)))])?;
    assert!(check(&live, Actor::Agent, None)?.contains("admit_run_v1"));
    assert_eq!(check(&live, Actor::Owner, None)?, "ok");
    assert!(check(&live, Actor::Owner, Some("apr-1"))?.contains("admit_run_v1"));
    // Retired approvals, other repositories and approvals without a design refuse nothing.
    let idle = home(&[
        ("apr-1", "repo-1", false, Some(entry(ISSUE))),
        ("apr-2", "repo-2", true, Some(entry(ISSUE))),
        ("apr-3", "repo-1", true, None),
    ])?;
    assert_eq!(check(&idle, Actor::Agent, Some("apr-3"))?, "ok");
    let empty = tempfile::tempdir()?;
    assert_eq!(check(&empty, Actor::Agent, None)?, "ok");
    Ok(())
}

#[test]
fn an_unbound_claim_is_refused_only_for_work_a_design_covers() -> R {
    let check = |home: &tempfile::TempDir, issue, key| -> R<String> {
        Ok(reason(guard_unbound(home.path(), &claim(issue, key)?)))
    };
    let live = home(&[
        ("apr-1", "repo-1", true, Some(entry(ISSUE))),
        ("apr-2", "repo-1", true, None),
    ])?;
    assert!(check(&live, ISSUE, None)?.contains("needs its approval_ref"));
    assert_eq!(check(&live, OTHER, None)?, "ok");
    let mut hidden = claim(OTHER, None)?;
    hidden.policy["issue_requirements"] = json!({ISSUE:["R1"]});
    assert!(guard_unbound(live.path(), &hidden).is_err());
    assert!(check(&live, OTHER, Some("apr-2"))?.contains("no design entry"));
    // An unreadable active entry might cover this issue, so it holds unbound claims as well.
    let broken = home(&[("apr-1", "repo-1", true, Some(json!({})))])?;
    assert!(check(&broken, OTHER, None)?.contains("missing field"));
    let retired = home(&[("apr-1", "repo-1", false, Some(json!({})))])?;
    assert_eq!(check(&retired, OTHER, None)?, "ok");
    Ok(())
}

#[test]
fn missing_design_catalog_does_not_release_the_approved_issue() -> R {
    let root = tempfile::tempdir()?;
    let path = root.path().join("resources.json");
    let mut grant = record("apr-1", "repo-1", true);
    grant["delivery_scope"] = json!({"base_sha":"0".repeat(40), "policy_version":"v1",
        "design_revision":"rev-1", "issues":{ISSUE:["R1"]}, "verification":{"kind":"feature"}});
    let mut batch = claim(OTHER, None)?;
    batch.policy["issue_requirements"] = json!({ISSUE:["R1"],OTHER:["R2"]});
    let mut selected = bound(Some("apr-1"))?;
    selected.delivery_scope = Some(serde_json::from_value(grant["delivery_scope"].clone())?);
    let repo = RepoId::parse("repo-1")?;
    let mut all = json!({"approvals":{"apr-1":grant}});
    for with_empty_map in [false, true] {
        if with_empty_map {
            all["approved_designs"] = json!({});
        }
        std::fs::write(&path, all.to_string())?;
        assert!(guard_unbound(root.path(), &claim(ISSUE, None)?).is_err());
        assert!(guard_unbound(root.path(), &batch).is_err());
        guard_unbound(root.path(), &claim(OTHER, None)?)?;
        assert!(guard_ordinary(root.path(), &repo, Actor::Agent, &bound(None)?).is_err());
        assert!(guard_ordinary(root.path(), &repo, Actor::Owner, &selected).is_err());
        guard_ordinary(root.path(), &repo, Actor::Owner, &bound(None)?)?;
        guard_ordinary(
            root.path(),
            &RepoId::parse("other")?,
            Actor::Agent,
            &bound(None)?,
        )?;
    }
    all["approvals"]["apr-1"]["active"] = json!(false);
    std::fs::write(&path, all.to_string())?;
    guard_unbound(root.path(), &batch)?;
    guard_ordinary(root.path(), &repo, Actor::Agent, &bound(None)?)?;
    Ok(())
}

#[test]
fn a_claim_is_held_once_its_trusted_entry_differs() -> R {
    let load =
        |entry: Value| -> R<Designs> { Ok(serde_json::from_value(json!({"apr-1": entry}))?) };
    let approved = home(&[("apr-1", "repo-1", true, Some(entry(ISSUE)))])?;
    let mut bound = claim(ISSUE, Some("apr-1"))?;
    assert!(bind(approved.path(), &mut bound.clone(), None).is_err());
    bound.policy["issue_requirements"] = json!({ISSUE:["R1"]});
    bound.policy["rigour_binding"]["delivery_scope"] = json!({
        "base_sha":"0".repeat(40), "policy_version":"v1","design_revision":"rev-1",
        "issues":{ISSUE:["R1"]}, "verification":{"kind":"feature"}
    });
    bind(approved.path(), &mut bound, None)?;
    assert_eq!(reason(revalidate(Some(&load(entry(ISSUE))?), &bound)), "ok");
    let mut edited = entry(ISSUE);
    edited["design"]["review"] = json!("Skip it.");
    for designs in [Some(load(edited)?), Some(Designs::default()), None] {
        assert!(reason(revalidate(designs.as_ref(), &bound)).contains("held"));
    }
    // A repeated request keeps the claim it made: bound stays bound, unbound stays unbound.
    let mut again = claim(ISSUE, Some("apr-1"))?;
    again.policy["issue_requirements"] = bound.policy["issue_requirements"].clone();
    again.policy["rigour_binding"] = bound.policy["rigour_binding"].clone();
    bind(approved.path(), &mut again, Some(&bound))?;
    assert_eq!(again, bound);
    let withdrawn = home(&[("apr-1", "repo-1", true, None)])?;
    let mut later = claim(ISSUE, Some("apr-1"))?;
    let lost = reason(bind(withdrawn.path(), &mut later, Some(&bound)));
    assert!(lost.contains("no longer provisioned"), "{lost}");
    let legacy = claim(ISSUE, Some("apr-1"))?;
    let mut again = legacy.clone();
    bind(approved.path(), &mut again, Some(&legacy))?;
    assert_eq!(again, legacy);
    assert!(revalidate(Some(&load(entry(ISSUE))?), &legacy).is_err());
    Ok(())
}

/// The documented sample is a complete, accepted entry for its own approval record.
#[test]
fn the_documented_sample_is_accepted() -> R {
    let doc = include_str!("../../../docs/execution-v1.md");
    let sample = doc
        .split("```json\n")
        .filter_map(|block| block.split("```").next())
        .find(|block| block.contains("approved_designs"))
        .ok_or("no sample")?;
    let data: rigour_floor::Resources = serde_json::from_str(sample)?;
    let record = data.approvals.values().next().ok_or("no approval")?;
    let mut bound = bound(Some(record.approval_ref.as_str()))?;
    bound.design_revision = Some(record.design_revision.clone());
    bound.formal_proof.clone_from(&record.formal_proof);
    bound.delivery_scope.clone_from(&record.delivery_scope);
    let design = approved(data.approved_designs.as_ref(), &bound)?.ok_or("no design")?;
    assert_eq!(design.source().repo, record.repo_id.as_str());
    assert_eq!(design.source().base, record.base_sha.as_str());
    assert_eq!(design.source().policy_revision, record.policy_version);
    Ok(())
}
