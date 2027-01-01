//! Approved design records, and the scheduler holding briefs and plans to them.

mod ownership;

use serde_json::{Value, json};
use swarm_core::approved_design::{ApprovedDesign, ApprovedSource, AstraDesign};
use swarm_core::controls::Actor;
use swarm_core::rigour_contract::ApprovalRef;
use swarm_core::scenario_trace::ScenarioTestRef;
use swarm_core::scheduler::{RunSnapshot, RunState, SchedulerEvent};
use swarm_core::spec_brief::RunSpecBrief;
use swarm_core::ticket::Ticket;
use swarm_core::types::Rigour;

use crate::support::{R, adv, launch, snapshot, ticket, tid, two_families};

const ISSUE_A: &str = "11111111-1111-4111-8111-111111111111";
const ISSUE_B: &str = "22222222-2222-4222-8222-222222222222";

type Edit<T> = fn(&mut T);

/// Two issues; `src/a.rs` belongs to A's requirements and `src/b.rs` to B's.
fn source() -> Value {
    json!({
        "batch": "batch-1", "repo": "repo-1", "base": "0".repeat(40),
        "spec_revision": "spec-3", "policy_revision": "v1", "minimum_mode": "standard",
        "allowed_paths": ["src/a.rs", "src/b.rs", "tests/a.rs", "src/spare.rs"],
        "issues": {
            ISSUE_A: {"key": "EX-1", "requirements": {
                "A-R1": "Keep the pending row until acknowledgement.",
                "A-R2": "Retry sends the row once."
            }},
            ISSUE_B: {"key": "EX-2", "requirements": {"B-R1": "Show the empty state."}}
        }
    })
}

fn design() -> Value {
    let proof = |id: &str| {
        json!({
            "invariant": format!("{id} holds after a failure."), "before": "Record base output.",
            "check": "cargo test", "expected": format!("{id} is observed."), "recovery": "Retry once."
        })
    };
    json!({
        "schema": "astra-design/v1", "source": source(), "mode": "formal",
        "rationale": "Replay must not lose rows.", "scope": ["src/a.rs", "src/b.rs", "tests/a.rs"],
        "reuse": ["src/a.rs holds the row."], "complexity": "One state owner.",
        "infrastructure": [], "non_goals": ["No storage changes."],
        "steps": [
            {"owner": "tests", "paths": ["tests/a.rs"], "requires": ["A-R1"], "change": "Capture the row."},
            {"owner": "rows", "paths": ["src/a.rs"], "requires": ["A-R1", "A-R2"], "change": "Hold the row."},
            {"owner": "empty", "paths": ["src/b.rs"], "requires": ["B-R1"], "change": "Render it."},
            {"owner": "integration reviewer", "paths": ["src/a.rs", "src/b.rs"],
             "requires": ["A-R1", "A-R2", "B-R1"], "change": "Review only. Compare both."}
        ],
        "proofs": {"A-R1": proof("A-R1"), "A-R2": proof("A-R2"), "B-R1": proof("B-R1")},
        "review": "Check for duplicate state.", "stop": ["Changed ownership."],
        "rollback": "Revert.",
        "formal": {"proof": "tla/Row.tla", "red_test": "Locked first.", "counterexample": "Drop it.",
                   "route": "Admission and recovery.", "binding": {"A-R1": "keeps_the_row"}}
    })
}

fn bind(source: Value, design: Value) -> Result<ApprovedDesign, String> {
    let source: ApprovedSource = serde_json::from_value(source).map_err(|e| e.to_string())?;
    let design: AstraDesign = serde_json::from_value(design).map_err(|e| e.to_string())?;
    let key = ApprovalRef::try_from("apr-1".to_owned()).map_err(|e| e.to_string())?;
    ApprovedDesign::new(key, "design-1".into(), &source, design).map_err(|e| e.to_string())
}

fn approved() -> R<ApprovedDesign> {
    Ok(bind(source(), design())?)
}

fn planned(design: &ApprovedDesign, id: &str, paths: &[&str], covers: &[&str]) -> R<Ticket> {
    let mut t = ticket(id, paths, &[])?;
    for id in covers {
        t.covers_requirements.push((*id).to_owned());
        let (scenario, must_have) = design
            .evidence_lines(id)
            .unwrap_or_else(|| (format!("{id}: x"), format!("{id}: x")));
        t.acceptance_scenarios.push(scenario);
        t.must_haves.push(must_have);
    }
    Ok(t)
}

fn plan(design: &ApprovedDesign) -> R<Vec<Ticket>> {
    Ok(vec![
        planned(
            design,
            "t-a",
            &["src/a.rs", "tests/a.rs"],
            &["A-R1", "A-R2"],
        )?,
        planned(design, "t-b", &["src/b.rs"], &["B-R1"])?,
    ])
}

/// A planning run bound to the approved design, with its brief already accepted.
fn planning(design: &ApprovedDesign) -> R<RunSnapshot> {
    let mut snap = snapshot(Rigour::Formal, &two_families(), &[])?;
    snap.approved_design = Some(Box::new(design.clone()));
    snap.spec_brief = Some(design.brief());
    Ok(snap)
}

#[test]
fn a_reviewed_design_round_trips_and_names_its_issues() -> R {
    let bound = approved()?;
    bound.validate()?;
    let json = serde_json::to_string(&bound)?;
    assert_eq!(serde_json::from_str::<ApprovedDesign>(&json)?, bound);
    assert_eq!(serde_json::to_value(&bound.design)?, design());
    let issues = bound.issue_requirements();
    assert_eq!(issues[ISSUE_A], ["A-R1", "A-R2"]);
    assert_eq!(issues[ISSUE_B], ["B-R1"]);
    Ok(())
}

#[test]
fn a_standard_design_keeps_an_explicit_null_formal_field() -> R {
    let mut standard = design();
    standard["mode"] = json!("standard");
    standard["formal"] = Value::Null;
    bind(source(), standard.clone())?;
    standard.as_object_mut().ok_or("object")?.remove("formal");
    let error = bind(source(), standard).err().ok_or("accepted")?;
    assert!(error.contains("missing field `formal`"), "{error}");
    Ok(())
}

#[test]
fn a_design_that_breaks_the_contract_is_refused() -> R {
    let cases: [(&str, Edit<Value>); 24] = [
        ("source differs", |d| {
            d["source"]["issues"][ISSUE_A]["requirements"]["A-R1"] = json!("Keep it.");
        }),
        ("source differs", |d| {
            d["source"]["base"] = json!("1".repeat(40));
        }),
        ("source differs", |d| {
            d["source"]["spec_revision"] = json!("spec-4");
        }),
        ("unsupported schema", |d| {
            d["schema"] = json!("astra-design/v2");
        }),
        ("standard or formal", |d| d["mode"] = json!("fast")),
        ("unexpected or missing formal", |d| {
            d["mode"] = json!("standard");
        }),
        ("unexpected or missing formal", |d| {
            d["formal"] = Value::Null;
        }),
        ("requirement-to-test", |d| {
            d["formal"]["binding"] = json!({});
        }),
        ("requirement-to-test", |d| {
            d["formal"]["binding"] = json!({"Z-R1": "x"});
        }),
        ("requirement-to-test", |d| {
            d["formal"]["binding"]["A-R1"] = json!(" ");
        }),
        ("exceeds the approved paths", |d| {
            d["scope"] = json!(["src/a.rs", "src/b.rs", "tests/a.rs", "src/store.rs"]);
        }),
        ("differ from the scope", |d| {
            d["scope"] = json!(["src/a.rs", "src/b.rs", "tests/a.rs", "src/spare.rs"]);
        }),
        ("step requirements differ", |d| {
            d["steps"][2]["requires"] = json!(["B-R9"]);
        }),
        ("not review only", |d| {
            d["steps"][2]["change"] = json!("review ONLY: look.");
        }),
        ("proof IDs differ", |d| {
            d["proofs"].as_object_mut().map(|p| p.remove("A-R2"));
        }),
        ("proof field", |d| {
            d["proofs"]["A-R1"]["recovery"] = json!("  ");
        }),
        ("unknown field `store`", |d| d["store"] = json!("sqlite")),
        ("unknown field `store`", |d| {
            d["steps"][0]["store"] = json!("sqlite");
        }),
        ("infrastructure field", |d| {
            d["infrastructure"] =
                json!([{"addition": "store", "consumer": "", "alternative": "a", "gap": "g"}]);
        }),
        ("empty reuse", |d| d["reuse"] = json!([])),
        ("empty non_goals", |d| d["non_goals"] = json!([])),
        ("empty stop", |d| d["stop"] = json!([" "])),
        ("empty rollback", |d| d["rollback"] = json!("")),
        ("empty steps", |d| d["steps"] = json!([])),
    ];
    for (want, edit) in cases {
        let mut bad = design();
        edit(&mut bad);
        let error = bind(source(), bad).err().ok_or(want)?;
        assert!(error.contains(want), "expected '{want}', got: {error}");
    }
    Ok(())
}

#[test]
fn an_original_source_that_breaks_the_contract_is_refused() -> R {
    let cases: [(&str, Edit<Value>); 13] = [
        ("full base SHA", |s| s["base"] = json!("0".repeat(41))),
        ("full base SHA", |s| s["base"] = json!("A".repeat(40))),
        ("mode downgrade", |s| s["minimum_mode"] = json!("formal")),
        ("canonical UUID", |s| {
            let issue = s["issues"][ISSUE_A].take();
            s["issues"] = json!({"EX-1": issue});
        }),
        ("missing issue map", |s| s["issues"] = json!({})),
        ("duplicate issue key", |s| {
            s["issues"][ISSUE_B]["key"] = json!("EX-1");
        }),
        ("has no requirements", |s| {
            s["issues"][ISSUE_B]["requirements"] = json!({});
        }),
        ("duplicate requirement", |s| {
            s["issues"][ISSUE_B]["requirements"]["A-R1"] = json!("Another rule.");
        }),
        ("blank or padded", |s| {
            s["issues"][ISSUE_B]["requirements"] = json!({" B-R1": "Show it."});
        }),
        ("requirement text", |s| {
            s["issues"][ISSUE_B]["requirements"]["B-R1"] = json!(" ");
        }),
        ("concrete repo-relative", |s| {
            s["allowed_paths"][3] = json!("src/**");
        }),
        ("concrete repo-relative", |s| {
            s["allowed_paths"][3] = json!("src/../x.rs");
        }),
        ("concrete repo-relative", |s| {
            s["allowed_paths"][3] = json!("/etc/x.rs");
        }),
    ];
    for (want, edit) in cases {
        let mut bad = source();
        edit(&mut bad);
        // Keep both copies equal so only the named rule can refuse it.
        let mut same = design();
        same["source"] = bad.clone();
        if want == "mode downgrade" {
            same["mode"] = json!("standard");
            same["formal"] = Value::Null;
        }
        let error = bind(bad, same).err().ok_or(want)?;
        assert!(error.contains(want), "expected '{want}', got: {error}");
    }
    Ok(())
}

#[test]
fn repeated_json_keys_are_refused_at_every_level() -> R {
    let text = serde_json::to_string(&design())?;
    serde_json::from_str::<AstraDesign>(&text)?;
    for (key, value) in [
        ("\"A-R1\":", "\"Weaker rule.\""),
        ("\"mode\":", "\"standard\""),
        ("\"proofs\":", "{}"),
        ("\"invariant\":", "\"x\""),
        (
            &format!("\"{ISSUE_B}\":"),
            "{\"key\":\"X\",\"requirements\":{}}",
        ),
        ("\"binding\":", "{}"),
    ] {
        let doubled = text.replacen(key, &format!("{key}{value},{key}"), 1);
        assert_ne!(doubled, text, "{key} not found");
        let error = serde_json::from_str::<AstraDesign>(&doubled)
            .err()
            .ok_or(key)?
            .to_string();
        assert!(error.contains("duplicate"), "{key}: {error}");
    }
    Ok(())
}

#[test]
fn a_design_too_large_to_brief_whole_is_refused() -> R {
    let (mut big_source, mut big) = (source(), design());
    let text = "x".repeat(20_000);
    big_source["issues"][ISSUE_A]["requirements"]["A-R1"] = json!(text);
    big["source"] = big_source.clone();
    let error = bind(big_source, big).err().ok_or("accepted")?;
    assert!(error.contains("exceeding limit"), "{error}");
    Ok(())
}

#[test]
fn only_the_exact_approved_obligations_form_a_brief() -> R {
    let design = approved()?;
    // Order, padding and cited repository patterns are the coordinator's to vary.
    let mut proposed = serde_json::to_value(design.brief())?;
    proposed["requirements"]
        .as_array_mut()
        .ok_or("list")?
        .reverse();
    proposed["invariants"][0]["rule"] = json!("  A-R1 holds after a failure.\n");
    proposed["existing_patterns"] = json!([{"existing_path": "./src/a.rs", "pattern": "Row"}]);
    let accepted = design.accept_brief(serde_json::from_value(proposed)?)?;
    assert_eq!(accepted.requirements, design.brief().requirements);
    assert_eq!(accepted.invariants, design.brief().invariants);
    assert_eq!(accepted.existing_patterns[0].existing_path, "src/a.rs");

    let cases: [(&str, Edit<RunSpecBrief>); 9] = [
        ("requirement 'A-R2' is missing", |b| {
            b.requirements.retain(|r| r.id != "A-R2");
        }),
        ("requirement 'A-R1' text changed", |b| {
            b.requirements[0].summary = "Keep the row.".into();
        }),
        ("requirement 'A-R1' belongs to 'EX-1', not 'EX-2'", |b| {
            b.requirements[0].source = "EX-2".into();
        }),
        ("requirement 'A-R9' is not approved", |b| {
            b.requirements[0].id = "A-R9".into();
        }),
        ("requirement ' A-R1' is not approved", |b| {
            b.requirements[0].id = " A-R1".into();
        }),
        ("requirement 'A-R1' is repeated", |b| {
            let again = b.requirements[0].clone();
            b.requirements.push(again);
        }),
        ("invariant 'B-R1' is missing", |b| {
            b.invariants.pop();
        }),
        ("invariant 'A-R1' text changed", |b| {
            b.invariants[0].rule = "Holds.".into();
        }),
        ("non-goal 'Add a store.' is not approved", |b| {
            b.non_goals.push("Add a store.".into());
        }),
    ];
    for (want, edit) in cases {
        let mut brief = design.brief();
        edit(&mut brief);
        let error = design
            .accept_brief(brief.clone())
            .err()
            .ok_or(want)?
            .to_string();
        assert!(error.contains(want), "expected '{want}', got: {error}");
        let mut snap = planning(&design)?;
        snap.spec_brief = None;
        assert!(adv(&mut snap, SchedulerEvent::SpecBriefSubmitted { brief }).is_err());
        assert_eq!(snap.spec_brief, None, "{want}");
    }
    Ok(())
}

#[test]
fn a_plan_must_keep_every_approved_assignment() -> R {
    let design = approved()?;
    design.check_plan(&plan(&design)?)?;
    // One ticket may take several steps, or one step may be shared, while no pair is lost.
    design.check_plan(&[planned(
        &design,
        "all",
        &["src/a.rs", "src/b.rs", "tests/a.rs"],
        &["A-R1", "A-R2", "B-R1"],
    )?])?;

    let a: &[&str] = &["src/a.rs", "tests/a.rs"];
    let cases: [(&str, Vec<Ticket>); 9] = [
        (
            "no ticket covers 'A-R2' while owning 'src/a.rs'",
            vec![
                planned(&design, "a", a, &["A-R1"])?,
                planned(&design, "b", &["src/b.rs"], &["B-R1"])?,
            ],
        ),
        (
            "no ticket covers 'B-R1' while owning 'src/b.rs'",
            vec![planned(&design, "a", a, &["A-R1", "A-R2"])?],
        ),
        (
            "no ticket covers 'A-R1' while owning 'tests/a.rs'",
            vec![
                planned(&design, "a", &["src/a.rs"], &["A-R1", "A-R2"])?,
                planned(&design, "b", &["src/b.rs"], &["B-R1"])?,
            ],
        ),
        (
            "'src/b.rs', which is approved for other requirements",
            vec![planned(&design, "a", &["src/b.rs"], &["A-R1", "A-R2"])?],
        ),
        (
            "ticket 'b' covers 'B-R1' but owns none of its approved paths",
            vec![planned(&design, "b", a, &["B-R1"])?],
        ),
        (
            "owns unapproved path 'src/store.rs'",
            vec![planned(
                &design,
                "a",
                &["src/a.rs", "src/store.rs"],
                &["A-R1"],
            )?],
        ),
        // Allowed by the source, yet outside the reviewed scope; and a glob is not a path.
        (
            "owns unapproved path 'src/spare.rs'",
            vec![planned(&design, "a", &["src/spare.rs"], &["A-R1"])?],
        ),
        (
            "owns unapproved path 'src/**'",
            vec![planned(&design, "a", &["src/**"], &["A-R1"])?],
        ),
        (
            "covers unapproved requirement 'Z-R1'",
            vec![planned(&design, "a", a, &["Z-R1"])?],
        ),
    ];
    for (want, tickets) in cases {
        let error = design.check_plan(&tickets).err().ok_or(want)?.to_string();
        assert!(error.contains(want), "expected '{want}', got: {error}");
    }
    let mut weakened = plan(&design)?;
    weakened[0].acceptance_scenarios[0] = "A-R1: is mostly observed.".into();
    weakened[1].must_haves.clear();
    weakened.push(ticket("idle", &["src/b.rs"], &[])?);
    let error = design
        .check_plan(&weakened)
        .err()
        .ok_or("accepted")?
        .to_string();
    for want in [
        "ticket 't-a' acceptance_scenarios lacks the exact line \"A-R1: A-R1 is observed.\"",
        "ticket 't-b' must_haves lacks the exact line \"B-R1: B-R1 holds after a failure.\"",
        "ticket 'idle' covers no approved requirement",
    ] {
        assert!(error.contains(want), "expected '{want}', got: {error}");
    }
    Ok(())
}

#[test]
fn the_scheduler_refuses_every_event_that_leaves_the_design() -> R {
    let design = approved()?;
    let mut snap = planning(&design)?;
    let before = snap.clone();
    let submitted = |tickets| SchedulerEvent::PlanSubmitted { tickets };
    assert!(adv(&mut snap, submitted(vec![plan(&design)?.remove(0)])).is_err());
    assert_eq!(snap, before, "a refused plan must leave no trace");

    let mut without_brief = before.clone();
    without_brief.spec_brief = None;
    assert!(adv(&mut without_brief, submitted(plan(&design)?)).is_err());

    adv(&mut snap, submitted(plan(&design)?))?;
    assert_eq!(snap.state, RunState::Running);
    let running = snap.clone();
    let refused = [
        SchedulerEvent::TicketsAppended {
            tickets: vec![ticket("store", &["src/store.rs"], &[])?],
        },
        SchedulerEvent::TicketCancelled {
            ticket_id: tid("t-b")?,
            actor: Actor::Owner,
        },
        SchedulerEvent::TicketFenceExpanded {
            ticket_id: tid("t-a")?,
            add_paths: vec!["src/spare.rs".into()],
            reason: "needs a store".into(),
            frozen_paths: Vec::new(),
            protected_check_paths: Vec::new(),
        },
    ];
    for event in refused {
        let label = format!("{event:?}");
        let error = adv(&mut snap, event)
            .err()
            .ok_or(label.clone())?
            .to_string();
        assert!(error.contains("approved design"), "{label}: {error}");
        assert_eq!(snap, running, "{label}");
    }
    // Retrying a ticket and appending approved work are still ordinary recovery.
    adv(
        &mut snap,
        SchedulerEvent::TicketRetried {
            ticket_id: tid("t-a")?,
            actor: Actor::Owner,
        },
    )?;
    let mut again = planned(&design, "t-b2", &["src/b.rs"], &["B-R1"])?;
    again.depends_on = vec![tid("t-b")?];
    adv(
        &mut snap,
        SchedulerEvent::TicketsAppended {
            tickets: vec![again],
        },
    )?;
    design.check_snapshot(&snap)?;
    Ok(())
}

#[test]
fn an_unbound_run_plans_as_before() -> R {
    let mut snap = snapshot(Rigour::Standard, &two_families(), &[])?;
    launch(&mut snap, vec![ticket("t-1", &["src/**"], &[])?])?;
    assert_eq!(snap.approved_design, None);
    assert!(!serde_json::to_string(&snap)?.contains("approved_design"));
    Ok(())
}

#[test]
fn evidence_must_name_the_approved_test_symbol() -> R {
    let design = approved()?;
    let tickets = plan(&design)?;
    let traced = |scenario: &str, test: &str| {
        [ScenarioTestRef {
            scenario: scenario.to_owned(),
            test: test.to_owned(),
        }]
    };
    let line = "A-R1: A-R1 is observed.";
    for test in [
        "keeps_the_row",
        "suite::rows::keeps_the_row",
        "RowTests/keeps_the_row",
    ] {
        assert_eq!(
            design.check_evidence(&tickets[0], &traced(line, test)),
            Ok(())
        );
    }
    for (scenario, test) in [
        (line, "loses_the_row"),
        (line, "never_keeps_the_row"),
        ("A-R1: something else", "keeps_the_row"),
    ] {
        assert!(
            design
                .check_evidence(&tickets[0], &traced(scenario, test))
                .is_err()
        );
    }
    // B's ticket covers no requirement with a bound symbol.
    assert_eq!(design.check_evidence(&tickets[1], &[]), Ok(()));
    Ok(())
}

#[test]
fn changed_files_match_whole_approved_paths() -> R {
    let design = approved()?;
    let files = |paths: &[&str]| paths.iter().map(|p| (*p).to_owned()).collect::<Vec<_>>();
    assert_eq!(
        design.check_changed_paths(&files(&["src/a.rs", "tests/a.rs"])),
        Ok(())
    );
    for path in ["src/store.rs", "src/spare.rs", "src/a.rs/x", "SRC/a.rs"] {
        let errors = design
            .check_changed_paths(&files(&["src/a.rs", path]))
            .err();
        assert_eq!(errors.map(|e| e.len()), Some(1), "{path}");
    }
    Ok(())
}

#[test]
fn bracketed_design_paths_never_expand_to_siblings() -> R {
    let literal = "app/[id].tsx";
    let edit = |v: Value| serde_json::from_str(&v.to_string().replace("src/a.rs", literal));
    let d = bind(edit(source())?, edit(design())?)?;
    assert_eq!(d.check_changed_paths(&[literal.into()]), Ok(()));
    for other in ["app/d.tsx", "app/i.tsx", "app/[slug].tsx"] {
        assert!(d.check_changed_paths(&[other.into()]).is_err());
        assert!(!swarm_core::paths::matches_owned_path(other, literal));
    }
    Ok(())
}
