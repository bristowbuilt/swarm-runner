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
    let mut reply = context();
    reply["run_id"] = json!("run-1");
    reply["state"] = json!("admitting");
    reply["cursor"] = json!(0);
    reply["leases"] = json!([{"resource":"build","fence":2,"expires_at":42000}]);
    reply["pending"] = json!([]);
    reply["receipt"] = Value::Null;
    reply
}

#[test]
fn five_flat_tools_and_invalid_inputs() -> serde_json::Result<()> {
    let mut admit = context();
    admit["request_id"] = json!(REQUEST_ID);
    admit["goal"] = json!("build");
    let mut reply = snapshot();
    example::<AdmitRunRequest>("admit_run_v1", &admit, &reply)?;
    let mut read = context();
    read["run_id"] = json!("run-1");
    reply["state"] = json!("held");
    reply["pending"] = json!([{"decision_id":"d-1","action":"retry","revision":2}]);
    example::<ExecutionSnapshotRequest>("execution_snapshot_v1", &read, &reply)?;
    let mut page = read.clone();
    page["after_cursor"] = json!(0);
    page["limit"] = json!(100);
    example::<ExecutionEventsRequest>(
        "execution_events_v1",
        &page,
        &json!({"run_id":"run-1","events":[event()],"next_cursor":1,"gap":false}),
    )?;
    let mut recover = read;
    recover["request_id"] = json!(REQUEST_ID);
    recover["decision_id"] = json!("d-1");
    recover["revision"] = json!(2);
    recover["action"] = json!("retry");
    reply["state"] = json!("running");
    reply["pending"] = json!([]);
    example::<RecoverRunRequest>("recover_run_v1", &recover, &reply)?;
    let mut relay = recover;
    relay["approved"] = json!(true);
    relay["decision_ref"] = json!("ref-1");
    reply["state"] = json!("completed");
    reply["receipt"] = json!({"base_sha":"a".repeat(40),"result_sha":"b".repeat(64),
        "checks":["tests"],"verdicts":["pass"],"links":["https://example.com/1"],
        "landed":false,"approved":true});
    example::<RelayDecisionRequest>("relay_decision_v1", &relay, &reply)?;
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
