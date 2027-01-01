//! The trusted `operation_dependencies` catalogue field: planning, handoffs and revalidation.

use serde_json::{Value, json};
use swarm_core::{
    scheduler::RunState,
    types::{RoleId, VerifierLens},
};

use super::env::{EMPTY, Edit, Env, Faults, ISSUE_A, ISSUE_B, KEPT, ONCE, edited, plan};
use crate::common::Res;

const FIELD: &str = "operation_dependencies";

fn graph() -> Value {
    json!({"rows": [], "screen": ["rows"]})
}

fn graphed(mut entry: Value) -> Value {
    entry[FIELD] = graph();
    entry
}

/// The screen consumes the row, so a plan whose `b` does not depend on `a` drops the producer.
fn unlinked() -> Value {
    edited(plan(), |p| p["tickets"][1]["depends_on"] = json!([]))
}

fn find<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    match value {
        Value::Object(map) => map
            .get(key)
            .or_else(|| map.values().find_map(|v| find(v, key))),
        Value::Array(all) => all.iter().find_map(|v| find(v, key)),
        _ => None,
    }
}

fn section(prompt: &str) -> &str {
    prompt.split_once("## Approved design").map_or("", |p| p.1)
}

fn record(prompt: &str) -> Res<Value> {
    let block = section(prompt)
        .split_once("```json\n")
        .ok_or("no record")?
        .1;
    Ok(serde_json::from_str(
        block.split_once("\n```").ok_or("open record")?.0,
    )?)
}

fn owed(list: &Value) -> Vec<[&str; 3]> {
    let all = list.as_array().into_iter().flatten();
    all.map(|o| ["id", "issue", "requirement"].map(|k| o[k].as_str().unwrap_or_default()))
        .collect()
}

fn handoffs(e: &Env, mode: &str) -> Res<()> {
    let rows = vec![["A-R1", ISSUE_A, KEPT], ["A-R2", ISSUE_A, ONCE]];
    let screen = vec![["B-R1", ISSUE_B, EMPTY]];
    for member in ["spec-a", "build-a", "spec-b", "build-b"] {
        let (assigned, upstream, owner, change) = if member.ends_with('a') {
            (&rows, Vec::new(), "rows", "Hold the row.")
        } else {
            (&screen, rows.clone(), "screen", "Render it.")
        };
        let prompts = e.prompts(member);
        assert!(!prompts.is_empty(), "{member}");
        for prompt in prompts {
            let view = record(&prompt)?;
            assert_eq!(&owed(&view["assigned"]), assigned, "{member}");
            assert_eq!(owed(&view["upstream"]), upstream, "{member}");
            for want in ["spec-1", "v1", mode, owner, change] {
                let quoted = format!("\"{want}\"");
                assert!(section(&prompt).contains(&quoted), "{member} lacks {want}");
            }
            // The producer is not handed its consumer's change.
            assert!(owner != "rows" || !section(&prompt).contains("Render it."));
        }
    }
    let mut blind = 0;
    for turn in e.driver.requests() {
        if turn.lens != Some(VerifierLens::BlindJudge) {
            continue;
        }
        blind += 1;
        assert!(section(&turn.prompt).contains(KEPT));
        for hidden in [ISSUE_A, ISSUE_B, FIELD] {
            assert!(!turn.prompt.contains(hidden), "blind judge sees {hidden}");
        }
        let names = ["A-R1", "A-R2", "B-R1", "EX-1", "EX-2", "\"rows\""];
        for hidden in names
            .into_iter()
            .chain(["\"screen\"", "integration reviewer"])
        {
            assert!(
                !section(&turn.prompt).contains(hidden),
                "blind judge sees {hidden}"
            );
        }
    }
    assert!(blind > 0);
    Ok(())
}

/// Each replaces the sound graph; each alone must hold the approval.
const BAD_GRAPHS: [&str; 10] = [
    "{}",
    r#"{"screen":["rows"]}"#,
    r#"{"rows":[],"screen":["rows"],"cache":[]}"#,
    r#"{"rows":[],"screen":["rows"],"integration reviewer":["screen"]}"#,
    r#"{"rows":[],"screen":["cache"]}"#,
    r#"{"rows":[],"screen":["integration reviewer"]}"#,
    r#"{"rows":[],"screen":["rows","rows"]}"#,
    r#"{"rows":[],"screen":["screen"]}"#,
    r#"{"rows":["screen"],"screen":["rows"]}"#,
    r#"{"rows":[],"screen":"rows"}"#,
];

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_trusted_dependency_map_is_checked_bound_and_handed_off() -> Res<()> {
    let e = Env::open().await?;
    for bad in BAD_GRAPHS {
        let mut entry = e.entry();
        entry[FIELD] = serde_json::from_str(bad)?;
        e.provision(&entry)?;
        assert!(e.refused(e.request()).await?, "{bad}");
    }
    // The field belongs beside `source` and `design`, never within them.
    for places in [&["/design"][..], &["/source", "/design/source"]] {
        let mut entry = graphed(e.entry());
        for at in places {
            entry.pointer_mut(at).ok_or("entry")?[FIELD] = graph();
        }
        e.provision(&entry)?;
        assert!(e.refused(e.request()).await?, "{places:?}");
    }
    let twice = e.with_design(&graphed(e.entry()))?.to_string();
    let from = "\"screen\":[\"rows\"]";
    assert!(twice.contains(from));
    let twice = twice.replace(from, &format!("\"screen\":[],{from}"));
    std::fs::write(e.home.join("resources.json"), twice)?;
    assert!(e.refused(e.request()).await?, "a repeated key");
    e.provision(&graphed(e.entry()))?;
    let supplied = edited(e.request(), |r| r[FIELD] = graph());
    assert!(e.refused(supplied).await?, "a caller-supplied graph");

    // A Standard design under a Formal run: handoffs must report the design's own mode.
    let standard = edited(graphed(e.entry()), |entry| {
        for at in [
            "/source/minimum_mode",
            "/design/source/minimum_mode",
            "/design/mode",
        ] {
            if let Some(mode) = entry.pointer_mut(at) {
                *mode = json!("standard");
            }
        }
        entry["design"]["formal"] = Value::Null;
    });
    e.provision(&standard)?;
    e.play(Faults {
        plans: [unlinked()].into(),
        ..Faults::default()
    });
    let id = e.admit(e.request()).await?;
    let done = e.wait(&id, RunState::Completed).await?;
    assert_eq!(done.tickets[1].depends_on, [done.tickets[0].id.clone()]);
    assert_eq!(find(&e.binding(&id).await?.policy, FIELD), Some(&graph()));
    let mut planning = e.prompts("coordinator");
    planning.retain(|p| !p.contains("tool `submit_spec_brief`"));
    assert_ne!(planning, [] as [String; 0]);
    for prompt in planning {
        assert_eq!(find(&record(&prompt)?, FIELD), Some(&graph()));
    }
    handoffs(&e, "standard")?;
    e.svc.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_plan_without_its_producer_never_reaches_a_builder() -> Res<()> {
    let reversed = edited(unlinked(), |p| p["tickets"][0]["depends_on"] = json!(["b"]));
    for bad in [unlinked(), reversed] {
        let e = Env::open().await?;
        e.provision(&graphed(e.entry()))?;
        e.play(Faults {
            plans: [bad.clone(), bad].into(),
            ..Faults::default()
        });
        let id = e.admit(e.request()).await?;
        assert_eq!(e.wait(&id, RunState::Paused).await?.tickets, []);
        let turns = e.driver.requests();
        assert!(
            turns
                .iter()
                .all(|r| !matches!(r.role, RoleId::Builder | RoleId::SpecAuthor))
        );
        e.svc.shutdown().await;
    }
    // Without the field, v1 is unchanged: the same independent plan is accepted.
    let e = Env::open().await?;
    e.play(Faults {
        plans: [unlinked()].into(),
        ..Faults::default()
    });
    let id = e.admit(e.request()).await?;
    let done = e.wait(&id, RunState::Completed).await?;
    assert_eq!(done.tickets[1].depends_on, []);
    assert_eq!(find(&e.binding(&id).await?.policy, FIELD), None);
    assert!(
        e.driver
            .requests()
            .iter()
            .all(|r| !r.prompt.contains(FIELD))
    );
    e.svc.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_changed_dependency_map_holds_the_same_approval() -> Res<()> {
    let mut e = Env::open().await?;
    e.provision(&graphed(e.entry()))?;
    e.play(Faults {
        quota: true,
        ..Faults::default()
    });
    let id = e.admit(e.request()).await?;
    e.wait(&id, RunState::Paused).await?;
    e.restart().await?;
    let mut query = e.context(ISSUE_A);
    query["run_id"] = json!(id);
    let view = e.call("execution_snapshot_v1", query.clone()).await?;
    let card = view["decisions"].get(0).ok_or("no decision")?;
    let mut ctx = query;
    for key in ["decision_id", "revision", "action"] {
        ctx[key] = card[key].clone();
    }
    ctx["request_id"] = json!("12345678-1234-4321-8123-123456789abc");

    // Each map but the removed one is valid by itself, so only the binding can refuse it.
    let unordered: Edit = |entry| entry[FIELD] = json!({"rows": [], "screen": []});
    let swapped: Edit = |entry| entry[FIELD] = json!({"rows": ["screen"], "screen": []});
    let turns = e.driver.requests().len();
    for entry in [
        e.entry(),
        edited(graphed(e.entry()), unordered),
        edited(graphed(e.entry()), swapped),
    ] {
        e.provision(&entry)?;
        assert!(e.call("recover_run_v1", ctx.clone()).await?.is_null());
    }
    assert_eq!(e.driver.requests().len(), turns);
    e.provision(&graphed(e.entry()))?;
    assert_eq!(e.call("recover_run_v1", ctx).await?["run_id"], json!(id));
    let done = e.wait(&id, RunState::Completed).await?;
    handoffs(&e, "formal")?;

    e.provision(&edited(graphed(e.entry()), unordered))?;
    assert!(e.svc.engine().reviewed_result(&id).await.is_err());
    e.provision(&graphed(e.entry()))?;
    assert_eq!(
        e.svc.engine().reviewed_result(&id).await?,
        done.run_root_head
    );
    e.svc.shutdown().await;
    Ok(())
}
