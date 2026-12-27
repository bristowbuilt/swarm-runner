//! `swarm-app` integration tests: HTTP contract, `hub-mcp`, launchd service and desktop logic.

mod approved_design;
#[cfg(unix)]
mod baseline_checks;
mod budget_authority_drills;
mod client_token_reload;
mod common;
mod controls_authority_drills;
mod delivery;
mod env_and_landing;
mod execution;
#[cfg(unix)]
mod factory_replay;
#[cfg(unix)]
mod failure_routing;
mod http_api;
mod http_auth;
mod hub_mcp;
mod model_override_restart;
mod model_overrides;
mod review_and_fault_drills;
mod rigour_floor;
mod service_desktop;
mod step_records;

#[test]
fn rigour_floor_wire_and_mcp_launch_contract() -> common::Res<()> {
    use serde_json::json;
    use swarm_core::{
        rigour_contract::{BoundRigourMetadata, FormalProofSpec},
        types::Rigour,
    };
    use swarm_engine::execution::{AdmitRunRequest, Receipt};

    // Ordinary hub-mcp launch_run exposes rigour but never owner overrides or scoped approval args.
    let tools = swarm_app::tool_list();
    let launch = tools
        .iter()
        .find(|t| t["name"] == "launch_run")
        .ok_or("missing launch_run tool")?;
    let props = launch["inputSchema"]["properties"]
        .as_object()
        .ok_or("missing properties")?;
    assert_eq!(props["rigour"]["type"], "string");
    for forbidden in [
        "cli_override_reason",
        "waive_gate",
        "approval_ref",
        "design_revision",
        "workspace_id",
    ] {
        assert!(!props.contains_key(forbidden), "unexpected {forbidden}");
    }

    // Execution v1 wire compatibility: legacy Standard round-trips identically, unknown fields fail.
    let base = "a".repeat(40);
    let legacy = json!({
        "workspace_id": "vorta-coach",
        "repo_id": "repo-1",
        "issue_uuid": "71a29442-b59a-4508-99cf-0865702f6301",
        "brief_revision": "rev-1",
        "base_sha": base,
        "attempt": 1,
        "correlation_id": "corr-1",
        "policy_version": "v1",
        "title": "Legacy",
        "goal": "Ship"
    });
    let parsed: AdmitRunRequest = serde_json::from_value(legacy.clone())?;
    assert_eq!(
        (parsed.rigour, parsed.approval_ref, parsed.design_revision),
        (None, None, None)
    );
    let mut bad = legacy;
    bad["unknown_field"] = json!(true);
    assert!(serde_json::from_value::<AdmitRunRequest>(bad).is_err());

    let receipt: Receipt = serde_json::from_value(json!({
        "minimum_rigour": "formal",
        "actual_rigour": "formal",
        "approval_ref": "apr-1",
        "base_sha": "a".repeat(40),
        "result_sha": "b".repeat(40),
        "checks": [{"name": "project.formal", "status": "passed"}],
        "verdicts": [{"name": "blind_council", "status": "approved"}],
        "links": [],
        "landed": false,
        "approved": true
    }))?;
    assert_eq!(
        (receipt.minimum_rigour, receipt.actual_rigour),
        (Some(Rigour::Formal), Some(Rigour::Formal))
    );
    assert_eq!(
        receipt
            .approval_ref
            .as_ref()
            .map(swarm_engine::execution::Identifier::as_str),
        Some("apr-1")
    );

    // Successor contract rejects Formal->Standard and incompatible Formal->Formal proof/approval.
    let pred: BoundRigourMetadata = serde_json::from_value(json!({
        "minimum_rigour": "formal",
        "actual_rigour": "formal",
        "approval_ref": "apr-1",
        "design_revision": "rev-1",
        "formal_proof": FormalProofSpec::TlaPair {
            tla_path: ".swarm/formal/RigourFloor.tla".into(),
            cfg_path: ".swarm/formal/RigourFloor.cfg".into(),
        }
    }))?;
    let mut downgrade = pred.clone();
    downgrade.actual_rigour = Rigour::Standard;
    downgrade.formal_proof = None;
    assert!(
        downgrade
            .check_successor(&pred, Rigour::Formal, Rigour::Formal)
            .is_err()
    );
    let mut mismatched_proof = pred.clone();
    mismatched_proof.formal_proof = Some(FormalProofSpec::TlaPair {
        tla_path: ".swarm/formal/Other.tla".into(),
        cfg_path: ".swarm/formal/Other.cfg".into(),
    });
    assert!(
        mismatched_proof
            .check_successor(&pred, Rigour::Formal, Rigour::Formal)
            .is_err()
    );
    pred.check_successor(&pred, Rigour::Formal, Rigour::Formal)?;
    Ok(())
}
