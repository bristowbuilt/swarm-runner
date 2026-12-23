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

#[test]
fn five_flat_tools_and_invalid_inputs() -> serde_json::Result<()> {
    let id = "12345678-1234-4321-8123-123456789abc";
    let c = json!({"repo_id":"alpha","base_sha":"a".repeat(40),"attempt":1});
    let mut start = c.clone();
    start["request_id"] = json!(id);
    start["goal"] = json!("build");
    request::<StartRequest>(&start)?;
    let mut status = c.clone();
    status["run_id"] = json!("run-1");
    request::<StatusRequest>(&status)?;
    let mut page = status.clone();
    page["cursor"] = json!(0);
    page["limit"] = json!(100);
    request::<EventsRequest>(&page)?;
    let mut cancel = status.clone();
    cancel["request_id"] = json!(id);
    request::<CancelRequest>(&cancel)?;
    let mut decide = cancel.clone();
    decide["decision_id"] = json!("d-1");
    decide["code_tree_oid"] = json!("b".repeat(64));
    decide["action"] = json!("approve");
    request::<DecideRequest>(&decide)?;
    for (field, value) in [
        ("attempt", json!(0)),
        ("attempt", json!(1.5)),
        ("attempt", json!("1")),
        ("repo_id", json!("../x")),
        ("run_id", json!("bad id")),
        ("request_id", json!("123")),
        ("decision_id", json!("")),
        ("base_sha", json!("abc123")),
        ("code_tree_oid", json!("z".repeat(40))),
        ("action", json!("override")),
    ] {
        let mut invalid = decide.clone();
        invalid[field] = value;
        assert!(
            serde_json::from_value::<DecideRequest>(invalid).is_err(),
            "{field}"
        );
    }
    for (field, value) in [
        ("limit", json!(0)),
        ("limit", json!(101)),
        ("cursor", json!(-1)),
        ("cursor", json!(u64::MAX)),
    ] {
        let mut invalid = page.clone();
        invalid[field] = value;
        assert!(serde_json::from_value::<EventsRequest>(invalid).is_err());
    }
    let mut reply = status;
    reply["state"] = json!("running");
    reply["pending"] = json!([]);
    reply["cursor"] = json!(0);
    reply["receipt"] = Value::Null;
    roundtrip::<StartReply>(&reply)?;
    reply["pending"] = json!([{"decision_id":"d-1","code_tree_oid":"b".repeat(64),"attempt":1,"actions":["approve","reject","retry","cancel"]}]);
    roundtrip::<StatusReply>(&reply)?;
    roundtrip::<EventsReply>(
        &json!({"run_id":"run-1","events":[{"cursor":1,"kind":"started","message":"ok"}],"next_cursor":1}),
    )?;
    reply["pending"] = json!([]);
    reply["receipt"] = json!({"request_id":id,"run_id":"run-1","action":"approve","cursor":2});
    roundtrip::<DecideReply>(&reply)?;
    reply["receipt"]["action"] = json!("cancel");
    reply["state"] = json!("cancelled");
    roundtrip::<CancelReply>(&reply)
}

#[tokio::test]
async fn progress_deduplicates_after_reopen() -> Result<(), Box<dyn std::error::Error>> {
    use swarm_store::{
        HubStore,
        execution::{Binding, ExecutionState},
    };
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("hub.db");
    let hub = HubStore::open(&path).await?;
    let context = C {
        repo_id: RepoId::parse("alpha")?,
        base_sha: CommitSha::parse(&"a".repeat(40))?,
        attempt: NonZeroU32::MIN,
    };
    let run_id = RunId::parse("run")?;
    let binding = Binding {
        run_id: run_id.clone(),
        claim_key: "key".into(),
        identity: serde_json::to_value(&context)?,
        policy: json!({}),
    };
    let b = binding.clone();
    hub.execution_write(move |writer| writer.claim(&b, &ExecutionState::default()))
        .await?;
    let page = EventsRequest {
        context: context.clone(),
        run_id: run_id.clone(),
        cursor: Cursor(0),
        limit: Limit(10),
    };
    let projection = StatusReply {
        context,
        run_id,
        state: RunState::Running,
        cursor: Cursor(0),
        pending: vec![],
        receipt: None,
    };
    let event = Event {
        cursor: Cursor(0),
        kind: "start".into(),
        message: "ok".into(),
    };
    hub.write(&binding, "runtime", 3, event.clone(), projection.clone())
        .await?;
    drop(hub);
    let hub = HubStore::open(&path).await?;
    hub.write(&binding, "runtime", 3, event, projection).await?;
    let reply = hub.read(&binding, &page).await?;
    assert_eq!(reply.events.len(), 1);
    assert_eq!(reply.next_cursor, Cursor(1));
    assert_eq!(reply.events[0].message, "ok");
    Ok(())
}
