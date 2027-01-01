//! Explicit operation ownership: one ticket holds each whole operation, and consumers follow it.
//!
//! Without the map, a design keeps its looser per-assignment checks.

use serde_json::{Value, json};
use swarm_core::approved_design::ApprovedDesign;
use swarm_core::controls::Actor;
use swarm_core::scheduler::{RunState, SchedulerEvent};
use swarm_core::ticket::{Ticket, TicketState};

use super::{Edit, bind, design, planned, planning, source};
use crate::support::{R, adv, tid};

const ROWS: &[&str] = &["src/a.rs", "tests/a.rs"];
const RULES: &[&str] = &["A-R1", "A-R2"];

/// Reads a serialized approval the way a trusted store would: deserialize, then validate.
fn load(text: &str) -> Result<ApprovedDesign, String> {
    let bound: ApprovedDesign = serde_json::from_str(text).map_err(|e| e.to_string())?;
    bound.validate().map_err(|e| e.to_string())?;
    Ok(bound)
}

fn mapped(design: Value, operations: Value) -> Result<ApprovedDesign, String> {
    let legacy = bind(source(), design)?;
    let mut record = serde_json::to_value(legacy).map_err(|e| e.to_string())?;
    record["operation_dependencies"] = operations;
    load(&record.to_string())
}

/// The shared design with both row steps under one owner, so `rows` spans two files.
fn grouped() -> Value {
    let mut grouped = design();
    grouped["steps"][0]["owner"] = json!("rows");
    grouped
}

/// `empty` consumes `rows`.
fn owned() -> Result<ApprovedDesign, String> {
    mapped(grouped(), json!({"rows": [], "empty": ["rows"]}))
}

fn work(
    design: &ApprovedDesign,
    id: &str,
    paths: &[&str],
    covers: &[&str],
    deps: &[&str],
) -> R<Ticket> {
    let mut ticket = planned(design, id, paths, covers)?;
    ticket.depends_on = deps.iter().map(|d| tid(d)).collect::<Result<_, _>>()?;
    Ok(ticket)
}

fn rows(design: &ApprovedDesign, id: &str, deps: &[&str]) -> R<Ticket> {
    work(design, id, ROWS, RULES, deps)
}

fn empty(design: &ApprovedDesign, id: &str, deps: &[&str]) -> R<Ticket> {
    work(design, id, &["src/b.rs"], &["B-R1"], deps)
}

/// Both operations whole, with the given edges.
fn pair(design: &ApprovedDesign, upstream: &[&str], consumer: &[&str]) -> R<Vec<Ticket>> {
    Ok(vec![
        rows(design, "rows", upstream)?,
        empty(design, "empty", consumer)?,
    ])
}

/// Two tickets that together meet every exact obligation of `rows`, yet neither holds it whole.
fn split(design: &ApprovedDesign) -> R<Vec<Ticket>> {
    Ok(vec![
        work(design, "code", &["src/a.rs"], RULES, &[])?,
        work(design, "proof", &["tests/a.rs"], &["A-R1"], &[])?,
        empty(design, "empty", &["code", "proof"])?,
    ])
}

#[test]
fn the_ownership_map_is_an_optional_sibling_of_the_design() -> R {
    let legacy = bind(source(), grouped())?;
    let old = serde_json::to_value(&legacy)?;
    assert!(old.get("operation_dependencies").is_none());
    assert_eq!(load(&old.to_string())?, legacy);
    legacy.check_plan(&split(&legacy)?)?;

    let bound = owned()?;
    let record = serde_json::to_value(&bound)?;
    assert_eq!(
        record["operation_dependencies"],
        json!({"rows": [], "empty": ["rows"]})
    );
    assert_eq!(load(&record.to_string())?, bound);
    assert_ne!(bound, legacy);
    assert_eq!(serde_json::to_value(&bound.design)?, grouped());
    assert_eq!(bound.brief(), legacy.brief());

    let mut inside = grouped();
    inside["operation_dependencies"] = record["operation_dependencies"].clone();
    assert!(bind(source(), inside).is_err(), "not a design field");
    Ok(())
}

#[test]
fn the_map_names_exactly_the_building_owners_without_cycles() -> R {
    mapped(
        design(),
        json!({"tests": [], "rows": ["tests"], "empty": ["tests", "rows"]}),
    )?;
    for bad in [
        json!({}),
        json!({"tests": [], "empty": ["tests"]}),
        json!({"tests": [], "rows": [], "empty": [], "integration reviewer": []}),
        json!({"tests": [], "rows": [], "empty": [], "store": []}),
        json!({"tests": [], " rows": [], "empty": []}),
        json!({"tests": [], "Rows": [], "empty": []}),
        json!({"tests": [], "rows": ["store"], "empty": []}),
        json!({"tests": [], "rows": [], "empty": ["integration reviewer"]}),
        json!({"tests": [], "rows": ["rows"], "empty": []}),
        json!({"tests": ["rows"], "rows": ["tests"], "empty": []}),
        json!({"tests": ["empty"], "rows": ["tests"], "empty": ["rows"]}),
        json!({"tests": [], "rows": ["tests", "tests"], "empty": []}),
        json!({"tests": [], "rows": "tests", "empty": []}),
    ] {
        assert!(mapped(design(), bad.clone()).is_err(), "accepted {bad}");
    }

    let text = serde_json::to_string(&owned()?)?;
    let doubled = text.replacen(
        "\"empty\":[\"rows\"]",
        "\"empty\":[],\"empty\":[\"rows\"]",
        1,
    );
    assert_ne!(doubled, text);
    assert!(load(&doubled).is_err(), "accepted a repeated owner");
    Ok(())
}

#[test]
fn only_steps_of_one_owner_may_build_the_same_path() -> R {
    let operations = json!({"rows": [], "empty": ["rows"]});
    let mut same_owner = grouped();
    same_owner["steps"][1]["paths"] = json!(ROWS);
    mapped(same_owner, operations.clone())?;

    let mut crossed = grouped();
    crossed["steps"][2]["paths"] = json!(["src/b.rs", "src/a.rs"]);
    bind(source(), crossed.clone())?;
    assert!(mapped(crossed, operations.clone()).is_err());

    // Reviewing a path is not building it, even for an owner that also builds.
    let mut reviewing = grouped();
    reviewing["steps"][3]["owner"] = json!("rows");
    let bound = mapped(reviewing, operations)?;
    bound.check_plan(&pair(&bound, &[], &["rows"])?)?;
    Ok(())
}

#[test]
fn a_plan_with_whole_operations_in_order_is_accepted() -> R {
    let d = owned()?;
    let all_paths = ["src/a.rs", "tests/a.rs", "src/b.rs"];
    let mut merged = pair(&d, &[], &[])?;
    merged[0].state = TicketState::Merged;
    let plans = [
        ("direct", pair(&d, &[], &["rows"])?),
        (
            "same ticket",
            vec![work(&d, "all", &all_paths, &["A-R1", "A-R2", "B-R1"], &[])?],
        ),
        (
            "transitive, through a repair sharing a path",
            vec![
                empty(&d, "empty", &["repair"])?,
                work(&d, "repair", &["src/a.rs"], &["A-R1"], &["rows"])?,
                rows(&d, "rows", &[])?,
            ],
        ),
        (
            "ordered repair of the whole operation",
            vec![
                rows(&d, "rows", &[])?,
                rows(&d, "again", &["rows"])?,
                empty(&d, "empty", &["again"])?,
            ],
        ),
        ("merged owner, edge stripped", merged),
    ];
    for (name, tickets) in plans {
        d.check_plan(&tickets).map_err(|e| format!("{name}: {e}"))?;
    }
    Ok(())
}

#[test]
fn a_plan_that_splits_or_reorders_an_operation_is_refused() -> R {
    // The same design without a map accepts each plan, so only the map can refuse it.
    let (d, legacy) = (owned()?, bind(source(), grouped())?);
    let mut chained = split(&d)?;
    chained[1].depends_on = vec![tid("code")?];
    let mut cancelled = split(&d)?;
    let mut owner = rows(&d, "rows", &[])?;
    owner.state = TicketState::Cancelled;
    cancelled.push(owner);
    let plans = [
        ("disjoint paths", split(&d)?),
        ("disjoint paths in sequence", chained),
        (
            "divided requirements",
            vec![
                work(&d, "first", ROWS, &["A-R1"], &[])?,
                work(&d, "second", &["src/a.rs"], &["A-R2"], &["first"])?,
                empty(&d, "empty", &["second"])?,
            ],
        ),
        ("cancelled owner", cancelled),
        ("dropped dependency", pair(&d, &[], &[])?),
        ("reversed dependency", pair(&d, &["empty"], &[])?),
        (
            "follows a fragment, not the owner",
            vec![
                work(&d, "part", &["src/a.rs"], &["A-R1"], &[])?,
                rows(&d, "rows", &["part"])?,
                empty(&d, "empty", &["part"])?,
            ],
        ),
        (
            "unordered duplicate owners",
            vec![
                rows(&d, "rows", &[])?,
                rows(&d, "twin", &[])?,
                empty(&d, "empty", &["rows", "twin"])?,
            ],
        ),
    ];
    for (name, tickets) in plans {
        legacy
            .check_plan(&tickets)
            .map_err(|e| format!("{name} without a map: {e}"))?;
        assert!(d.check_plan(&tickets).is_err(), "accepted {name}");
    }
    Ok(())
}

#[test]
fn whole_ownership_does_not_replace_the_exact_obligations() -> R {
    let d = owned()?;
    let good = pair(&d, &[], &["rows"])?;
    d.check_plan(&good)?;
    let edits: [(&str, Edit<Ticket>); 4] = [
        ("weaker scenario", |t| {
            t.acceptance_scenarios[0] = "A-R1: is mostly observed.".into();
        }),
        ("missing must-have", |t| t.must_haves.clear()),
        ("unapproved path", |t| {
            t.owned_paths.push("src/spare.rs".into());
        }),
        ("unapproved requirement", |t| {
            t.covers_requirements.push("Z-R1".into());
        }),
    ];
    for (name, edit) in edits {
        let mut bad = good.clone();
        edit(&mut bad[0]);
        assert!(d.check_plan(&bad).is_err(), "accepted {name}");
    }
    Ok(())
}

#[test]
fn the_scheduler_keeps_its_state_when_ownership_would_break() -> R {
    let d = owned()?;
    let mut snap = planning(&d)?;
    let before = snap.clone();
    let unordered = pair(&d, &[], &[])?;
    for tickets in [split(&d)?, unordered] {
        assert!(adv(&mut snap, SchedulerEvent::PlanSubmitted { tickets }).is_err());
        assert_eq!(snap, before);
    }
    let tickets = pair(&d, &[], &["rows"])?;
    adv(&mut snap, SchedulerEvent::PlanSubmitted { tickets })?;
    assert_eq!(snap.state, RunState::Running);

    // Appending strips edges to merged tickets; the consumer still follows its merged owner.
    for ticket in &mut snap.tickets {
        ticket.state = TicketState::Merged;
    }
    let tickets = vec![empty(&d, "empty-fix", &["rows", "empty"])?];
    adv(&mut snap, SchedulerEvent::TicketsAppended { tickets })?;
    let fix = snap.tickets.last().ok_or("no repair ticket")?;
    assert_eq!(fix.depends_on, []);
    d.check_snapshot(&snap)?;

    // `empty` is independent here, so cancelling `rows` would leave a live run without its owner.
    let apart = mapped(grouped(), json!({"rows": [], "empty": []}))?;
    let mut snap = planning(&apart)?;
    let tickets = pair(&apart, &[], &[])?;
    adv(&mut snap, SchedulerEvent::PlanSubmitted { tickets })?;
    let running = snap.clone();
    let cancel = SchedulerEvent::TicketCancelled {
        ticket_id: tid("rows")?,
        actor: Actor::Owner,
    };
    assert!(adv(&mut snap, cancel).is_err());
    assert_eq!(snap, running);
    Ok(())
}

/// Each step under its own owner; `second` and `consumer` are the edges of `rows` and `empty`.
fn fan_in(design: &ApprovedDesign, second: &[&str], consumer: &[&str]) -> R<Vec<Ticket>> {
    Ok(vec![
        work(design, "tests", &["tests/a.rs"], &["A-R1"], &[])?,
        work(design, "rows", &["src/a.rs"], RULES, second)?,
        empty(design, "empty", consumer)?,
    ])
}

#[test]
fn a_consumer_follows_every_producer_while_producers_stay_parallel() -> R {
    let operations = json!({"tests": [], "rows": [], "empty": ["tests", "rows"]});
    let (d, legacy) = (mapped(design(), operations)?, bind(source(), design())?);
    for edges in [&["tests"][..], &["rows"], &[]] {
        let tickets = fan_in(&d, &[], edges)?;
        legacy.check_plan(&tickets)?;
        assert!(d.check_plan(&tickets).is_err(), "accepted only {edges:?}");
    }
    // Ordering independent producers is allowed, and then one edge reaches both.
    d.check_plan(&fan_in(&d, &["tests"], &["rows"])?)?;

    let tickets = fan_in(&d, &[], &["tests", "rows"])?;
    d.check_plan(&tickets)?;
    let mut snap = planning(&d)?;
    adv(&mut snap, SchedulerEvent::PlanSubmitted { tickets })?;
    let states: Vec<_> = snap.tickets.iter().map(|t| t.state).collect();
    let started = TicketState::SpecAuthoring;
    assert_eq!(states, [started, started, TicketState::WaitingDeps]);
    Ok(())
}

#[test]
fn an_appended_consumer_keeps_its_exact_upstream_requirements() -> R {
    // `rows` is no producer of `empty`, so its A-R2 must not appear.
    let operations = json!({"tests": [], "rows": [], "empty": ["tests"]});
    let d = mapped(design(), operations)?;
    let mut snap = planning(&d)?;
    let tickets = fan_in(&d, &[], &["tests"])?;
    adv(&mut snap, SchedulerEvent::PlanSubmitted { tickets })?;
    for ticket in &mut snap.tickets {
        ticket.state = TicketState::Merged;
    }
    let tickets = vec![empty(&d, "empty-fix", &["tests", "empty"])?];
    adv(&mut snap, SchedulerEvent::TicketsAppended { tickets })?;

    let fix = snap.tickets.last().ok_or("no repair ticket")?;
    assert_eq!(fix.depends_on, []);
    let upstream: Vec<&str> = d.upstream_requirements(fix).into_iter().collect();
    assert_eq!(upstream, ["A-R1"]);
    assert_eq!(
        d.upstream_requirements(&snap.tickets[0]),
        std::collections::BTreeSet::new()
    );
    Ok(())
}

#[test]
fn live_repairs_of_one_operation_are_ordered_even_on_disjoint_files() -> R {
    let (d, legacy) = (owned()?, bind(source(), grouped())?);
    let repairs = |proof_deps: &[&str]| -> R<Vec<Ticket>> {
        Ok(vec![
            work(&d, "code-fix", &["src/a.rs"], RULES, &["rows"])?,
            work(&d, "proof-fix", &["tests/a.rs"], &["A-R1"], proof_deps)?,
        ])
    };
    let merged = |design: &ApprovedDesign| -> R<_> {
        let mut snap = planning(design)?;
        let tickets = pair(design, &[], &["rows"])?;
        adv(&mut snap, SchedulerEvent::PlanSubmitted { tickets })?;
        for ticket in &mut snap.tickets {
            ticket.state = TicketState::Merged;
        }
        Ok(snap)
    };
    // Both follow the merged holder, but nothing orders them against each other.
    let tickets = repairs(&["rows"])?;
    let unordered = SchedulerEvent::TicketsAppended { tickets };
    adv(&mut merged(&legacy)?, unordered.clone())?;
    let mut snap = merged(&d)?;
    let before = snap.clone();
    assert!(adv(&mut snap, unordered).is_err());
    assert_eq!(snap, before);

    let tickets = repairs(&["rows", "code-fix"])?;
    adv(&mut snap, SchedulerEvent::TicketsAppended { tickets })?;
    let last = snap.tickets.last().ok_or("no repair ticket")?;
    assert_eq!(last.depends_on, [tid("code-fix")?]);
    Ok(())
}

#[test]
fn an_explicit_null_map_is_not_an_absent_one() -> R {
    owned()?; // The same record loads with its map, so only the null can be at fault.
    assert!(mapped(grouped(), Value::Null).is_err(), "accepted null");
    Ok(())
}
