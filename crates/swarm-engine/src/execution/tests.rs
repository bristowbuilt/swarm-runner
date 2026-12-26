use super::*;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

fn roundtrip<T: DeserializeOwned + Serialize>(v: &Value) -> serde_json::Result<()> {
    let decoded: T = serde_json::from_value(v.clone())?;
    assert_eq!(serde_json::to_value(decoded)?, *v);
    Ok(())
}

fn request<T: DeserializeOwned + Serialize>(v: &Value) -> serde_json::Result<()> {
    roundtrip::<T>(v)?;
    for name in ["actor", "role", "channel", "unknown"] {
        let mut invalid = v.clone();
        invalid[name] = json!("owner");
        assert!(serde_json::from_value::<T>(invalid).is_err(), "{name}");
    }
    if let Value::Object(fields) = v {
        for name in fields.keys() {
            let mut invalid = fields.clone();
            invalid.remove(name);
            assert!(
                serde_json::from_value::<T>(Value::Object(invalid)).is_err(),
                "missing {name}"
            );
            let mut invalid = v.clone();
            invalid[name] = Value::Null;
            assert!(serde_json::from_value::<T>(invalid).is_err(), "null {name}");
        }
    }
    Ok(())
}

const REQUEST_ID: &str = "12345678-1234-4321-8123-123456789abc";
fn context() -> Value {
    json!({
        "workspace_id":"ws-1","repo_id":"alpha",
        "issue_uuid":"71a29442-b59a-4508-99cf-0865702f6301",
        "brief_revision":"rev-2","base_sha":"a".repeat(40),"attempt":1,
        "correlation_id":"corr-1","policy_version":"v1"
    })
}

fn example<T: Tool>(name: &str, input: &Value, output: &Value) -> serde_json::Result<()> {
    assert_eq!(T::NAME, name);
    request::<T>(input)?;
    roundtrip::<T::Reply>(output)
}

fn event() -> Value {
    json!({"cursor":1,"event_id":"e-1","run_id":"run-1","correlation_id":"corr-1",
        "kind":"started","state":"running","actor":"engine"})
}

fn snapshot() -> Value {
    json!({
        "run_id":"run-1","state":"held","cursor":0,
        "leases":["build"],
        "decisions":[{"decision_id":"d-1","action":"retry","revision":"b".repeat(40)}],
        "receipt":null
    })
}

fn receipt() -> Value {
    json!({"base_sha":"a".repeat(40),"result_sha":"b".repeat(64),
        "checks":[{"name":"tests","status":"passed"}],
        "verdicts":[{"name":"review","status":"approved"}],
        "links":["https://example.com/1"],"landed":false,"approved":true})
}

#[test]
fn five_flat_tools_and_invalid_inputs() -> serde_json::Result<()> {
    let mut admit = context();
    admit["title"] = json!("Build release");
    admit["goal"] = json!("build");
    example::<AdmitRunRequest>(
        "admit_run_v1",
        &admit,
        &json!({"run_id":"run-1","state":"admitting"}),
    )?;
    admit["request_id"] = json!(REQUEST_ID);
    assert!(serde_json::from_value::<AdmitRunRequest>(admit).is_err());
    let mut read = context();
    read["run_id"] = json!("run-1");
    example::<ExecutionSnapshotRequest>("execution_snapshot_v1", &read, &snapshot())?;
    let mut completed = snapshot();
    completed["state"] = json!("completed");
    completed["decisions"] = json!([]);
    completed["leases"] = json!([]);
    completed["receipt"] = receipt();
    roundtrip::<ExecutionSnapshotReply>(&completed)?;
    let mut page = read.clone();
    page["after_cursor"] = json!(0);
    page["limit"] = json!(100);
    example::<ExecutionEventsRequest>(
        "execution_events_v1",
        &page,
        &json!({"events":[event()],"next_cursor":1,"gap":false}),
    )?;
    let mut recover = read;
    recover["request_id"] = json!(REQUEST_ID);
    recover["decision_id"] = json!("d-1");
    recover["revision"] = json!("b".repeat(40));
    recover["action"] = json!("retry");
    example::<RecoverRunRequest>(
        "recover_run_v1",
        &recover,
        &json!({"run_id":"run-1","state":"running"}),
    )?;
    let mut relay = recover.clone();
    recover["revision"] = json!(2);
    assert!(serde_json::from_value::<RecoverRunRequest>(recover).is_err());
    relay["approved"] = json!(true);
    relay["decision_ref"] = json!("ref-1");
    example::<RelayDecisionRequest>(
        "relay_decision_v1",
        &relay,
        &json!({"run_id":"run-1","state":"completed"}),
    )?;
    for name in [
        "retry",
        "repair",
        "reassign",
        "extra_fix_round",
        "revise_plan",
    ] {
        relay["action"] = json!(name);
        roundtrip::<RelayDecisionRequest>(&relay)?;
    }
    invalid_relay(&relay);
    for (field, value) in [
        ("limit", json!(0)),
        ("limit", json!(101)),
        ("limit", json!("1")),
        ("after_cursor", json!(-1)),
        ("after_cursor", json!(u64::MAX)),
        ("after_cursor", json!(0.5)),
    ] {
        let mut invalid = page.clone();
        invalid[field] = value;
        assert!(serde_json::from_value::<ExecutionEventsRequest>(invalid).is_err());
    }
    let mut leaked = event();
    leaked["message"] = json!("raw output");
    assert!(serde_json::from_value::<Event>(leaked).is_err());
    Ok(())
}

fn invalid_relay(relay: &Value) {
    for (field, value) in [
        ("workspace_id", json!("../ws")),
        ("issue_uuid", json!("not-uuid")),
        ("brief_revision", json!("")),
        ("policy_version", json!(false)),
        ("correlation_id", json!("bad id")),
        ("attempt", json!(0)),
        ("attempt", json!(1.5)),
        ("attempt", json!("1")),
        ("repo_id", json!("../x")),
        ("run_id", json!("bad id")),
        ("request_id", json!("123")),
        ("decision_id", json!("")),
        ("base_sha", json!("abc123")),
        ("base_sha", json!("z".repeat(40))),
        ("revision", json!(1.5)),
        ("revision", json!(2)),
        ("revision", json!("abc123")),
        ("revision", json!("z".repeat(40))),
        ("approved", json!("true")),
        ("approved", json!(1)),
        ("decision_ref", json!("")),
        ("action", json!("approve")),
        ("action", json!("cancel")),
        ("action", json!("reject")),
        ("action", json!({"retry":null})),
    ] {
        let mut invalid = relay.clone();
        invalid[field] = value;
        assert!(
            serde_json::from_value::<RelayDecisionRequest>(invalid).is_err(),
            "{field}"
        );
    }
}

#[test]
fn rejects_non_contract_replies() {
    for (key, value) in [
        ("pending", json!([])),
        ("workspace_id", json!("ws-1")),
        (
            "leases",
            json!([{"resource":"build","fence":2,"expires_at":42000}]),
        ),
        (
            "decisions",
            json!([{"decision_id":"d-1","action":"retry","revision":2}]),
        ),
        ("state", json!("failed")),
    ] {
        let mut invalid = snapshot();
        invalid[key] = value;
        assert!(
            serde_json::from_value::<ExecutionSnapshotReply>(invalid).is_err(),
            "{key}"
        );
    }
    for key in ["checks", "verdicts"] {
        let mut invalid = receipt();
        invalid[key] = json!(["pass"]);
        assert!(serde_json::from_value::<Receipt>(invalid).is_err());
    }
    assert!(serde_json::from_value::<RunReply>(snapshot()).is_err());
    assert!(
        serde_json::from_value::<ExecutionEventsReply>(
            json!({"run_id":"run-1","events":[],"next_cursor":0,"gap":false})
        )
        .is_err()
    );
}

#[tokio::test]
async fn progress_deduplicates_after_reopen() -> Result<(), Box<dyn std::error::Error>> {
    use swarm_store::{
        HubStore,
        execution::{Binding, ExecutionState as StoredState},
    };
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("hub.db");
    let hub = HubStore::open(&path).await?;
    let binding = Binding {
        run_id: RunId::parse("run-1")?,
        claim_key: "key".into(),
        identity: context(),
        policy: json!({}),
    };
    let b = binding.clone();
    hub.execution_write(move |writer| writer.claim(&b, &StoredState::default()))
        .await?;
    let mut page = ExecutionEventsRequest {
        context: serde_json::from_value(context())?,
        run_id: binding.run_id.clone(),
        after_cursor: Cursor(0),
        limit: Limit(1),
    };
    let mut projection: ExecutionSnapshotReply = serde_json::from_value(snapshot())?;
    projection.state = ExecutionState::Running;
    let record: Event = serde_json::from_value(event())?;
    let mut wrong = record.clone();
    wrong.run_id = RunId::parse("different")?;
    assert!(matches!(
        hub.write(&binding, "runtime", 3, wrong, projection.clone())
            .await,
        Err(crate::EngineError::Conflict(_))
    ));
    let mut wrong_correlation = record.clone();
    wrong_correlation.correlation_id = serde_json::from_value(json!("corr-2"))?;
    assert!(matches!(
        hub.write(
            &binding,
            "runtime",
            3,
            wrong_correlation,
            projection.clone()
        )
        .await,
        Err(crate::EngineError::Conflict(_))
    ));
    hub.write(&binding, "runtime", 3, record.clone(), projection.clone())
        .await?;
    drop(hub);
    let hub = HubStore::open(&path).await?;
    hub.write(&binding, "runtime", 3, record.clone(), projection)
        .await?;
    let reply = hub.read(&binding, &page).await?;
    assert_eq!(reply.events, vec![record]);
    assert!(!reply.gap);
    assert_eq!(reply.next_cursor, Cursor(1));
    page.after_cursor = reply.next_cursor;
    assert_eq!(hub.read(&binding, &page).await?.events, Vec::<Event>::new());
    Ok(())
}

#[test]
fn legacy_and_extended_wire() -> serde_json::Result<()> {
    let mut admit = context();
    admit["title"] = json!("Build");
    admit["goal"] = json!("deliver");
    request::<AdmitRunRequest>(&admit)?;
    admit["predecessor_run_id"] = json!("prior");
    admit["issue_requirements"] = json!({(REQUEST_ID): ["req"]});
    roundtrip::<AdmitRunRequest>(&admit)?;
    let mut view = snapshot();
    view["receipt"] = receipt();
    request::<Pending>(&view["decisions"][0])?;
    request::<Receipt>(&view["receipt"])?;
    roundtrip::<ExecutionSnapshotReply>(&view)?;
    view["decisions"][0]["private_only"] = json!(false);
    view["decisions"][0]["blocker_reason"] = json!("environment_fault");
    view["receipt"]["unresolved_blockers"] = json!(["P1:1"]);
    roundtrip::<ExecutionSnapshotReply>(&view)
}

fn legacy_policy() -> Value {
    json!({
        "policy_version": "v1",
        "max_retries": 3,
        "actions": ["retry", "repair"],
        "max_concurrent": 2
    })
}

fn formal_tla_proof_json() -> Value {
    json!({
        "kind": "tla_pair",
        "tla_path": ".swarm/formal/RigourFloor.tla",
        "cfg_path": ".swarm/formal/RigourFloor.cfg"
    })
}

fn formal_script_proof_json() -> Value {
    json!({
        "kind": "base_script",
        "script_path": ".swarm/formal/check"
    })
}

#[test]
fn legacy_wire_roundtrip_and_rejects_unknown_fields() -> serde_json::Result<()> {
    let mut admit = context();
    admit["title"] = json!("Build release");
    admit["goal"] = json!("deliver");
    roundtrip::<AdmitRunRequest>(&admit)?;

    let policy = legacy_policy();
    roundtrip::<Policy>(&policy)?;

    let rec = receipt();
    roundtrip::<Receipt>(&rec)?;

    for unknown in ["unknown_field", "actor", "extra_rigour"] {
        for (label, mut bad, check) in [
            (
                "AdmitRunRequest",
                admit.clone(),
                (|v| serde_json::from_value::<AdmitRunRequest>(v).is_err()) as fn(Value) -> bool,
            ),
            ("Policy", policy.clone(), |v| {
                serde_json::from_value::<Policy>(v).is_err()
            }),
            ("Receipt", rec.clone(), |v| {
                serde_json::from_value::<Receipt>(v).is_err()
            }),
        ] {
            bad[unknown] = json!("unexpected");
            assert!(check(bad), "{label} must reject unknown field {unknown}");
        }
    }
    Ok(())
}

#[test]
fn extended_wire_roundtrip_and_formal_proof_validation() -> serde_json::Result<()> {
    assert!(Identifier::try_from("apr-2026-01".to_owned()).is_ok());

    for rigour in ["tweak", "fast", "standard", "formal"] {
        let mut admit = context();
        admit["title"] = json!("Ship rigour contracts");
        admit["goal"] = json!("Enforce formal floor");
        admit["rigour"] = json!(rigour);
        admit["approval_ref"] = json!("apr-2026-01");
        admit["design_revision"] = json!("des-rev-1");
        roundtrip::<AdmitRunRequest>(&admit)?;
    }

    for (field, value) in [
        ("rigour", json!("ultra")),
        ("approval_ref", json!("")),
        ("approval_ref", json!("../apr")),
        ("approval_ref", json!("bad ref")),
        ("design_revision", json!("")),
        ("design_revision", json!("../rev")),
    ] {
        let mut bad = context();
        bad["title"] = json!("Ship");
        bad["goal"] = json!("Goal");
        bad[field] = value;
        assert!(
            serde_json::from_value::<AdmitRunRequest>(bad).is_err(),
            "{field}"
        );
    }

    let mut tla_policy = legacy_policy();
    tla_policy["minimum_rigour"] = json!("formal");
    tla_policy["formal_proof"] = formal_tla_proof_json();
    tla_policy["default_approval_ref"] = json!("apr-2026-01");
    tla_policy["require_approval_ref"] = json!(true);
    roundtrip::<Policy>(&tla_policy)?;

    let mut script_policy = legacy_policy();
    script_policy["minimum_rigour"] = json!("formal");
    script_policy["formal_proof"] = formal_script_proof_json();
    roundtrip::<Policy>(&script_policy)?;

    // False default boolean must not emit `"require_approval_ref": false`.
    let mut false_req_policy = legacy_policy();
    false_req_policy["require_approval_ref"] = json!(false);
    let decoded_policy: Policy = serde_json::from_value(false_req_policy)?;
    assert_eq!(serde_json::to_value(decoded_policy)?, legacy_policy());

    for bad_proof in [
        json!({"kind": "tla_pair", "tla_path": "src/Model.tla", "cfg_path": ".swarm/formal/Model.cfg"}),
        json!({"kind": "tla_pair", "tla_path": "/abs/.swarm/formal/Model.tla", "cfg_path": ".swarm/formal/Model.cfg"}),
        json!({"kind": "tla_pair", "tla_path": ".swarm/formal/../escape.tla", "cfg_path": ".swarm/formal/Model.cfg"}),
        json!({"kind": "tla_pair", "tla_path": ".swarm/formal/Model.txt", "cfg_path": ".swarm/formal/Model.cfg"}),
        json!({"kind": "tla_pair", "tla_path": ".swarm/formal/Model.tla", "cfg_path": "src/Model.cfg"}),
        json!({"kind": "tla_pair", "tla_path": ".swarm/formal/Model.tla", "cfg_path": ".swarm/formal/../escape.cfg"}),
        json!({"kind": "tla_pair", "tla_path": ".swarm/formal/Model.tla", "cfg_path": ".swarm/formal/Model.tla"}),
        json!({"kind": "base_script", "script_path": ".swarm/formal/other"}),
        json!({"kind": "base_script", "script_path": "scripts/check"}),
        json!({"kind": "base_script", "script_path": ".swarm/formal/../check"}),
        json!({"kind": "tla_pair", "tla_path": ".swarm/formal/Model.tla", "cfg_path": ".swarm/formal/Model.cfg", "extra": 1}),
    ] {
        let mut bad = legacy_policy();
        bad["formal_proof"] = bad_proof.clone();
        assert!(
            serde_json::from_value::<Policy>(bad).is_err(),
            "{bad_proof}"
        );
    }

    for (field, value) in [
        ("minimum_rigour", json!("ultra")),
        ("default_approval_ref", json!("")),
        ("default_approval_ref", json!("../apr")),
        ("default_approval_ref", json!("bad ref")),
    ] {
        let mut bad = legacy_policy();
        bad[field] = value;
        assert!(serde_json::from_value::<Policy>(bad).is_err(), "{field}");
    }

    let mut ext_receipt = receipt();
    ext_receipt["minimum_rigour"] = json!("formal");
    ext_receipt["actual_rigour"] = json!("formal");
    ext_receipt["approval_ref"] = json!("apr-2026-01");
    roundtrip::<Receipt>(&ext_receipt)?;

    for (field, value) in [
        ("minimum_rigour", json!("ultra")),
        ("actual_rigour", json!("ultra")),
        ("approval_ref", json!("")),
        ("approval_ref", json!("../apr")),
    ] {
        let mut bad = receipt();
        bad[field] = value;
        assert!(serde_json::from_value::<Receipt>(bad).is_err(), "{field}");
    }
    Ok(())
}

#[tokio::test]
async fn binding_policy_preserves_policy_and_prerequisites_alongside_rigour_binding()
-> Result<(), Box<dyn std::error::Error>> {
    use swarm_store::{
        HubStore, StoreError,
        execution::{Binding, ExecutionState as StoredState},
    };

    let mut raw_policy = legacy_policy();
    raw_policy["minimum_rigour"] = json!("formal");
    raw_policy["formal_proof"] = formal_tla_proof_json();
    raw_policy["default_approval_ref"] = json!("apr-2026-01");
    raw_policy["require_approval_ref"] = json!(true);
    let policy: Policy = serde_json::from_value(raw_policy)?;
    let prerequisites = json!({
        "policy": policy,
        "slots": {"xcode": 0, "simulator": 0, "provider": 1},
        "max_cost_usd": 25.0
    });
    let rigour_binding = json!({
        "minimum_rigour": "formal",
        "actual_rigour": "formal",
        "approval_ref": "apr-2026-01",
        "design_revision": "des-rev-1",
        "formal_proof": formal_tla_proof_json()
    });
    let binding = Binding {
        claim_key: "claim-rigour-1".to_owned(),
        run_id: RunId::parse("run-rigour-1")?,
        identity: context(),
        policy: json!({
            "policy": policy,
            "resource": "scope",
            "prerequisites": prerequisites,
            "rigour_binding": rigour_binding
        }),
    };

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("hub.db");
    let hub = HubStore::open(&path).await?;
    let b = binding.clone();
    hub.execution_write(move |w| w.claim(&b, &StoredState::default()))
        .await?;
    drop(hub);

    let reopened = HubStore::open(&path).await?;
    let loaded = reopened
        .execution_read(|r| r.by_key("claim-rigour-1"))
        .await?
        .ok_or("missing persisted binding")?
        .binding;
    assert_eq!(
        serde_json::from_value::<Policy>(loaded.policy["policy"].clone())?,
        policy
    );
    assert_eq!(loaded.policy["prerequisites"], prerequisites);
    assert_eq!(loaded.policy["rigour_binding"], rigour_binding);

    let mut tampered = loaded;
    tampered.policy["rigour_binding"]["actual_rigour"] = json!("standard");
    assert!(matches!(
        reopened.execution_read(move |r| r.checked(&tampered)).await,
        Err(StoreError::ConstraintViolation(_))
    ));
    Ok(())
}

fn completed_snapshot_for_receipt(
    rigour: swarm_core::types::Rigour,
    base: &CommitSha,
    head: &CommitSha,
    formal_proof: Option<Value>,
    formal_summary: Option<&str>,
) -> Result<swarm_core::scheduler::RunSnapshot, Box<dyn std::error::Error>> {
    use std::collections::BTreeSet;
    use swarm_core::council::{CouncilRound, CouncilStatus};
    use swarm_core::gates::{ProofKind, ProofRecord};
    use swarm_core::ids::{MemberName, TreeOid};
    use swarm_core::ports::CheckStatus;
    use swarm_core::scheduler::{RunSnapshot, RunState};
    use swarm_core::types::{BudgetConfig, ModelFamily};

    let tree = TreeOid::parse(&"c".repeat(40))?;
    let actor = MemberName::parse("checker")?;
    let mut snap = RunSnapshot::new(
        RepoId::parse("alpha")?,
        RunId::parse("run-receipt-1")?,
        rigour,
        base.clone(),
        tree.clone(),
        vec![ModelFamily::Claude, ModelFamily::OpenAi],
        Vec::new(),
        BudgetConfig::default(),
    )?;
    snap.state = RunState::Completed;
    snap.run_root_head = Some(head.clone());
    snap.code_tree_oid = Some(tree.clone());

    let mk_proof = |kind: ProofKind, summary: &str| ProofRecord {
        ticket_id: None,
        kind,
        commit_sha: head.clone(),
        code_tree_oid: tree.clone(),
        actor: actor.clone(),
        passed: true,
        status: CheckStatus::Passed,
        summary: summary.to_owned(),
        output: None,
        duration_ms: 10,
        env_keys: Vec::new(),
        inherited_from_baseline: false,
        created_at_utc: "2026-12-01T00:00:00Z".to_owned(),
    };
    snap.proofs
        .push(mk_proof(ProofKind::FullCheck, "full: passed"));
    if rigour.requires_spec() {
        snap.proofs
            .push(mk_proof(ProofKind::SpecTests, "spec: passed"));
    }
    if let Some(summary) = formal_summary {
        snap.proofs.push(mk_proof(
            ProofKind::ProjectCheck("formal".to_owned()),
            summary,
        ));
    }
    let judge_a = MemberName::parse("judge-a")?;
    let judge_b = MemberName::parse("judge-b")?;
    snap.council = Some(CouncilRound {
        id: "council-1".to_owned(),
        head_sha: head.clone(),
        code_tree_oid: tree,
        fix_round: 0,
        max_fix_rounds: 3,
        expected_judges: vec![
            (judge_a.clone(), ModelFamily::Claude),
            (judge_b.clone(), ModelFamily::OpenAi),
        ],
        submitted_judges: BTreeSet::from([judge_a, judge_b]),
        degraded_single_family: false,
        status: CouncilStatus::Passed,
        dropped_judges: Vec::new(),
        judge_coverage: BTreeMap::new(),
        scope_disposition: None,
        scope_base_sha: None,
        findings: Vec::new(),
    });
    if let Some(spec) = formal_proof {
        let mut raw = serde_json::to_value(&snap)?;
        raw["formal_proof"] = spec;
        snap = serde_json::from_value(raw)?;
    }
    Ok(snap)
}

fn assert_swarm_core_is_pure() -> Result<(), Box<dyn std::error::Error>> {
    use std::path::Path;

    let core_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../swarm-core");
    let cargo_toml = std::fs::read_to_string(core_dir.join("Cargo.toml"))?;
    let mut in_deps = false;
    for line in cargo_toml.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_deps = trimmed == "[dependencies]";
            continue;
        }
        if in_deps && !trimmed.is_empty() && !trimmed.starts_with('#') {
            let dep = trimmed.split(['=', '.', ' ']).next().unwrap_or_default();
            assert!(matches!(dep, "serde" | "thiserror"), "disallowed dep {dep}");
        }
    }
    let forbidden = [
        "std::fs",
        "std::process",
        "std::net",
        "std::env",
        "std::thread",
        "std::io",
        "std::os",
        "std::time",
        "std as ",
    ];
    let mut stack = vec![core_dir.join("src")];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                for line in std::fs::read_to_string(&path)?.lines() {
                    let code = line.split("//").next().unwrap_or_default();
                    for pat in forbidden {
                        assert!(!code.contains(pat), "{pat} in {}", path.display());
                    }
                }
            }
        }
    }
    Ok(())
}

#[test]
fn receipt_formal_proof_specificity_legacy_omission_and_core_purity()
-> Result<(), Box<dyn std::error::Error>> {
    use swarm_core::types::Rigour;

    let base = CommitSha::parse(&"a".repeat(40))?;
    let head = CommitSha::parse(&"b".repeat(40))?;
    let empty_reqs = BTreeMap::new();

    let legacy_snap = completed_snapshot_for_receipt(Rigour::Standard, &base, &head, None, None)?;
    let legacy_receipt =
        crate::final_checks::receipt::build(&legacy_snap, &base, true, &empty_reqs)
            .ok_or("expected legacy receipt")?;
    let legacy_json = serde_json::to_value(&legacy_receipt)?;
    assert!(legacy_json.get("minimum_rigour").is_none());
    assert!(legacy_json.get("actual_rigour").is_none());
    assert!(legacy_json.get("approval_ref").is_none());

    for (spec, summary, expected_status) in [
        (
            formal_tla_proof_json(),
            "formal: .swarm/formal/Unrelated.tla (.swarm/formal/Unrelated.cfg): passed",
            "failed",
        ),
        (
            formal_tla_proof_json(),
            "formal: .swarm/formal/RigourFloor.tla (.swarm/formal/RigourFloor.cfg): passed",
            "passed",
        ),
        (
            formal_script_proof_json(),
            "formal: .swarm/formal/RigourFloor.tla: passed",
            "failed",
        ),
        (
            formal_script_proof_json(),
            "formal: .swarm/formal/check: passed",
            "passed",
        ),
    ] {
        let snap = completed_snapshot_for_receipt(
            Rigour::Formal,
            &base,
            &head,
            Some(spec),
            Some(summary),
        )?;
        let rec = crate::final_checks::receipt::build(&snap, &base, true, &empty_reqs)
            .ok_or("expected formal receipt")?;
        let status = rec
            .checks
            .iter()
            .find(|c| c.name == "project.formal")
            .map(|c| c.status.as_str());
        assert_eq!(status, Some(expected_status), "summary={summary}");
    }

    assert_swarm_core_is_pure()?;
    Ok(())
}
