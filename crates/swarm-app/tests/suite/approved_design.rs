//! Formal binding verification tests for `.swarm/formal/ApprovedRequirements.tla`:
//! - Q02-R1: `planning_preserves_approved_design_and_exact_requirements`
//! - Q02-R2: `handoffs_and_council_fixes_preserve_approved_assignments`

mod env;
mod handoffs;
mod replacement;

use std::path::Path;

use serde_json::{Value, json};
use swarm_core::{
    controls::Actor,
    ids::CommitSha,
    scheduler::{RunSnapshot, RunState},
    ticket::TicketState,
    types::{RoleId, VerifierLens},
};

use crate::common::{Res, git, mcp_call, wait_snapshot, write};
use env::{
    EMPTY, Edit, Env, Faults, GOAL_TAIL, ISSUE_A, ISSUE_B, KEPT, ONCE, UNRELATED, brief, edited,
    plan,
};

/// Owner-side entries that must hold their approval instead of launching anything.
const BAD_ENTRIES: [(&str, Edit); 10] = [
    ("requirement text differs from the source", |e| {
        e["design"]["source"]["issues"][ISSUE_A]["requirements"]["A-R1"] = json!("Keep the row.");
    }),
    ("requirements swapped between issues", |e| {
        let issues = &mut e["design"]["source"]["issues"];
        let a = issues[ISSUE_A]["requirements"].take();
        issues[ISSUE_A]["requirements"] = issues[ISSUE_B]["requirements"].take();
        issues[ISSUE_B]["requirements"] = a;
    }),
    ("a requirement no step builds", |e| {
        e["design"]["steps"][0]["requires"] = json!(["A-R1"]);
    }),
    ("a requirement the source never had", |e| {
        e["design"]["steps"][0]["requires"] = json!(["A-R1", "A-R2", "A-R9"]);
    }),
    ("a store outside the allowed paths", |e| {
        e["design"]["scope"][0] = json!("src/cache.txt");
        e["design"]["steps"][0]["paths"][0] = json!("src/cache.txt");
    }),
    ("a stale base", |e| {
        for source in ["/source/base", "/design/source/base"] {
            *e.pointer_mut(source).unwrap_or(&mut Value::Null) = json!("0".repeat(40));
        }
    }),
    ("another repository", |e| {
        for source in ["/source/repo", "/design/source/repo"] {
            *e.pointer_mut(source).unwrap_or(&mut Value::Null) = json!("repo-other");
        }
    }),
    ("a proof of some other model", |e| {
        e["design"]["formal"]["proof"] = json!("TLC checks .swarm/formal/Other.tla.");
    }),
    ("an unknown field", |e| {
        e["design"]["waiver"] = json!("skip review");
    }),
    ("an oversize entry", |e| {
        e["design"]["rationale"] = json!("x".repeat(70_000));
    }),
];

/// Caller-side requests that must not launch against a sound entry.
const BAD_REQUESTS: [(&str, Edit); 8] = [
    ("an issue outside the batch", |r| {
        r["issue_uuid"] = json!(UNRELATED);
    }),
    ("another brief revision", |r| {
        r["brief_revision"] = json!("rev-2");
    }),
    ("another design revision", |r| {
        r["design_revision"] = json!("rev-2");
    }),
    ("a dropped requirement", |r| {
        r["issue_requirements"][ISSUE_A] = json!(["A-R1"]);
    }),
    ("an invented requirement", |r| {
        r["issue_requirements"][ISSUE_B] = json!(["B-R1", "B-R2"]);
    }),
    ("swapped issues", |r| {
        r["issue_requirements"] = json!({ISSUE_A: ["B-R1"], ISSUE_B: ["A-R1", "A-R2"]});
    }),
    ("a caller-supplied design", |r| {
        r["approved_design"] = json!({"schema": "astra-design/v1"});
    }),
    ("approved work without its approval", |r| {
        for key in ["approval_ref", "design_revision", "issue_requirements"] {
            r.as_object_mut().and_then(|o| o.remove(key));
        }
    }),
];

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn design_and_independent_delivery_must_agree_before_claim() -> Res<()> {
    let e = Env::open().await?;
    // Removing the design entry cannot turn a scoped approval into permission
    // to launch the same issue without a reference, including as a secondary.
    let mut missing = e.with_design(&e.entry())?;
    missing
        .as_object_mut()
        .ok_or("inventory")?
        .remove("approved_designs");
    e.save_inventory(&missing)?;
    for primary in [ISSUE_A, UNRELATED] {
        let mut bare = e.request();
        let args = bare.as_object_mut().ok_or("request")?;
        args.remove("approval_ref");
        args.remove("design_revision");
        if primary == ISSUE_A {
            args.remove("issue_requirements");
        } else {
            args.insert("issue_uuid".into(), json!(primary));
            args.insert(
                "issue_requirements".into(),
                json!({UNRELATED: ["C-R1"], ISSUE_B: ["B-R1"]}),
            );
        }
        assert!(e.refused(bare).await?);
    }
    for field in [
        "delivery_scope",
        "approved_designs",
        "issue",
        "text_id",
        "proof",
    ] {
        let mut inventory = e.with_design(&e.entry())?;
        let approval = &mut inventory["approvals"]["apr-1"];
        match field {
            "delivery_scope" => {
                approval.as_object_mut().ok_or("approval")?.remove(field);
            }
            "approved_designs" => {
                inventory.as_object_mut().ok_or("resources")?.remove(field);
            }
            "issue" => {
                approval["delivery_scope"]["issues"]
                    .as_object_mut()
                    .ok_or("issues")?
                    .remove(ISSUE_B);
            }
            "text_id" => approval["delivery_scope"]["issues"][ISSUE_A] = json!(["A-R1", "R9"]),
            _ => {
                inventory["approved_designs"]["apr-1"]["design"]["formal"]["proof"] =
                    json!("TLC on .swarm/formal/Rows.txt");
            }
        }
        e.save_inventory(&inventory)?;
        assert!(e.refused(e.request()).await?, "bad {field}");
    }
    assert_eq!(e.driver.requests(), []);
    e.svc.shutdown().await;
    Ok(())
}

async fn only_the_exact_trusted_design_is_admitted() -> Res<()> {
    let e = Env::open().await?;
    for (name, edit) in BAD_ENTRIES {
        e.provision(&edited(e.entry(), edit))?;
        assert!(e.refused(e.request()).await?, "{name}");
    }
    for (name, from, to) in [
        (
            "a repeated approval",
            "\"apr-1\":{\"design\"",
            "\"apr-1\":{},\"apr-1\":{\"design\"",
        ),
        (
            "a repeated requirement",
            "\"A-R1\":\"",
            "\"A-R1\":\"x\",\"A-R1\":\"",
        ),
        (
            "a mistyped approval",
            "\"apr-1\":{\"design\"",
            "\"apr-l\":{\"design\"",
        ),
    ] {
        let all = e.with_design(&e.entry())?;
        let text = all.to_string();
        assert!(text.contains(from), "{name}");
        std::fs::write(e.home.join("resources.json"), text.replace(from, to))?;
        assert!(e.refused(e.request()).await?, "{name}");
    }
    e.provision(&e.entry())?;
    for (name, edit) in BAD_REQUESTS {
        assert!(e.refused(edited(e.request(), edit)).await?, "{name}");
    }
    let ordinary = json!({"repo_id": e.repo_id, "goal": "Deliver EX-1", "rigour": "formal"});
    let agent = mcp_call(&e.local(), "launch_run", ordinary.clone()).await;
    let reason = agent.err().ok_or("launched")?;
    assert!(reason.contains("through admit_run_v1"), "{reason}");
    assert_eq!(e.driver.requests(), []);
    let owner = serde_json::from_value(ordinary)?;
    let own = e.svc.launch_run(owner, Actor::Owner).await?;
    e.wait(&own.run_id, RunState::Completed).await?;

    // Work no active design covers keeps launching without one, and so does an approval in a
    // Hub that has no designs at all.
    let unrelated = edited(e.request(), |r| {
        r["issue_uuid"] = json!(UNRELATED);
        r["rigour"] = json!("standard");
        for key in ["approval_ref", "design_revision", "issue_requirements"] {
            r.as_object_mut().and_then(|o| o.remove(key));
        }
    });
    assert!(
        e.call("admit_run_v1", unrelated.clone()).await?.is_null(),
        "a workspace's active Formal minimum still applies"
    );
    assert_eq!(e.svc.engine().hub().list_runs(None).await?.len(), 1);
    let id = e
        .admit(edited(unrelated, |r| r["rigour"] = json!("formal")))
        .await?;
    assert_eq!(e.binding(&id).await?.approved_design()?, None);
    e.wait(&id, RunState::Completed).await?;
    e.save_inventory(&e.inventory()?)?;
    let id = e.admit(e.request()).await?;
    assert_eq!(e.binding(&id).await?.approved_design()?, None);
    let done = e.wait(&id, RunState::Completed).await?;
    assert!(done.approved_design.is_none());
    let sent = e.driver.requests();
    assert!(
        sent.iter()
            .all(|r| !r.prompt.contains("## Approved design"))
    );
    e.svc.shutdown().await;
    Ok(())
}

async fn planning_repairs_differences_or_stops() -> Res<()> {
    let e = Env::open().await?;
    let dropped = edited(brief(), |b| {
        b["requirements"].as_array_mut().and_then(Vec::pop);
        b["invariants"].as_array_mut().and_then(Vec::pop);
    });
    let reworded = edited(brief(), |b| {
        b["requirements"][0]["summary"] = json!("Keep the row for a while.");
        b["requirements"][2]["source"] = json!("EX-1");
        b["requirements"]
            .as_array_mut()
            .into_iter()
            .for_each(|all| {
                all.push(json!({"id": "A-R9", "summary": "Add a cache.", "source": "EX-1"}));
            });
    });
    let swapped = edited(plan(), |p| {
        let a = p["tickets"][0]["owned_paths"].take();
        p["tickets"][0]["owned_paths"] = p["tickets"][1]["owned_paths"].take();
        p["tickets"][1]["owned_paths"] = a;
    });
    e.play(Faults {
        briefs: [dropped, reworded].into(),
        plans: [swapped].into(),
        ..Faults::default()
    });
    let id = e.admit(e.request()).await?;
    // The reply was lost: the same request attaches to the same claim, an altered one does not.
    assert_eq!(e.admit(e.request()).await?, id);
    let fewer = edited(e.request(), |r| {
        r["issue_requirements"] = json!({ISSUE_A: ["A-R1"]});
    });
    assert!(e.call("admit_run_v1", fewer).await?.is_null());

    let done = e.wait(&id, RunState::Completed).await?;
    let design = e.binding(&id).await?.approved_design()?.ok_or("unbound")?;
    assert_eq!(done.approved_design.as_deref(), Some(&design));
    assert_eq!(done.spec_brief, Some(design.brief()));
    assert_eq!(serde_json::to_value(design.source())?, e.source());
    let owned: Vec<_> = done
        .tickets
        .iter()
        .map(|t| (t.covers_requirements.join(" "), t.owned_paths.join(" ")))
        .collect();
    let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
    assert_eq!(
        owned,
        [
            pair("A-R1 A-R2", "src/a.txt tests/a.sh"),
            pair("B-R1", "src/b.txt tests/b.sh")
        ]
    );
    let coordinator = e.prompts("coordinator");
    for reason in [
        "requirement 'B-R1' is missing",
        "invariant 'B-R1' is missing",
        "requirement 'A-R1' text changed from EX-1's approved text",
        "requirement 'B-R1' belongs to 'EX-2', not 'EX-1'",
        "requirement 'A-R9' is not approved",
        "ticket 'a' owns 'src/b.txt', which is approved for other requirements",
        "no ticket covers 'A-R1' while owning 'src/a.txt'",
    ] {
        assert!(coordinator.iter().any(|p| p.contains(reason)), "{reason}");
    }
    e.svc.shutdown().await;

    // A coordinator that keeps asking for an unapproved store never reaches a builder.
    let e = Env::open().await?;
    let store = edited(plan(), |p| {
        p["tickets"][0]["owned_paths"] = json!(["src/a.txt", "tests/a.sh", "src/cache.txt"]);
    });
    e.play(Faults {
        plans: [store.clone(), store].into(),
        ..Faults::default()
    });
    let id = e.admit(e.request()).await?;
    let held = e.wait(&id, RunState::Paused).await?;
    assert_eq!(held.tickets, []);
    let turns = e.driver.requests();
    assert!(
        turns
            .iter()
            .all(|r| r.role != RoleId::Builder && r.role != RoleId::SpecAuthor)
    );
    let reason = "ticket 'a' owns unapproved path 'src/cache.txt'";
    assert!(
        held.decisions.iter().any(|d| d.body.contains(reason)),
        "{:?}",
        held.decisions
    );
    e.svc.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn planning_preserves_approved_design_and_exact_requirements() -> Res<()> {
    only_the_exact_trusted_design_is_admitted().await?;
    planning_repairs_differences_or_stops().await?;
    Ok(())
}

fn each_role_saw_its_approved_part(e: &Env) -> Res<()> {
    let fixes = e.prompts("fix-council-1");
    assert_eq!(fixes.len(), 2);
    assert!(fixes[1].contains("'src/cache.txt' is outside approved design 'rev-1'"));

    // Checks the approved section itself; other sections may already quote some of this text.
    let has = |prompt: &str, want: &[&str], miss: &[&str]| {
        let section = prompt.split_once("## Approved design").map_or("", |p| p.1);
        for text in want {
            assert!(section.contains(text), "lacks {text}: {prompt}");
        }
        for text in miss {
            assert!(!section.contains(text), "shows {text}: {prompt}");
        }
    };
    // The fixer's goal is shortened; the approved record beneath it is not.
    for fix in &fixes {
        has(
            fix,
            &[
                KEPT,
                ONCE,
                EMPTY,
                "No new storage.",
                "Ownership of the row changes.",
            ],
            &[],
        );
        assert!(!fix.contains(GOAL_TAIL));
    }
    // Author, builder and recovered builder get their own part; the consumer also its upstream.
    for member in ["spec-a", "build-a"] {
        let prompts = e.prompts(member);
        assert_ne!(prompts, [""; 0], "{member}");
        for prompt in prompts {
            has(
                &prompt,
                &[KEPT, ONCE, "EX-1", "test_keeps_row"],
                &[EMPTY, "EX-2"],
            );
        }
    }
    let (authors, builders) = (e.prompts("spec-b"), e.prompts("build-b"));
    assert_eq!((authors.len(), builders.len()), (2, 2));
    for prompt in authors.iter().chain(&builders) {
        let upstream = prompt.split_once("\"upstream\": [").ok_or("upstream")?.1;
        assert!(upstream.contains(KEPT) && upstream.contains(ONCE) && !upstream.contains(EMPTY));
        has(prompt, &[EMPTY, "EX-2", "test_shows_empty"], &[]);
    }
    let wrong =
        "approved requirement 'B-R1' must map its \"B-R1: …\" scenario to test 'test_shows_empty'";
    assert!(authors[1].contains(wrong));
    // Independent reviewers see the whole record; blind judges only what must hold.
    let mut lenses = Vec::new();
    for turn in e.driver.requests() {
        if turn.role != RoleId::Verifier {
            continue;
        }
        let blind = turn.lens == Some(VerifierLens::BlindJudge);
        let hidden: &[&str] = &["A-R1", "EX-1", ISSUE_A, "integration reviewer", "rev-1"];
        has(
            &turn.prompt,
            &[KEPT, ONCE, EMPTY],
            if blind { hidden } else { &[] },
        );
        lenses.push(turn.lens);
    }
    for lens in [
        VerifierLens::PlanReview,
        VerifierLens::SpecReview,
        VerifierLens::BlindJudge,
        VerifierLens::TraceAudit,
    ] {
        assert!(lenses.contains(&Some(lens)), "{lens:?}");
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn handoffs_and_council_fixes_preserve_approved_assignments() -> Res<()> {
    let mut e = Env::open().await?;
    e.play(Faults {
        wrong_test: true,
        quota: true,
        council: true,
        ..Faults::default()
    });
    let id = e.admit(e.request()).await?;
    let paused = e.wait(&id, RunState::Paused).await?;
    let merged = |s: &RunSnapshot, state| s.tickets.iter().filter(|t| t.state == state).count();
    assert_eq!(merged(&paused, TicketState::Merged), 1);

    // Restart, then recover. A changed or withdrawn approval holds the run where it stands.
    e.restart().await?;
    let mut ctx = e.context(ISSUE_A);
    ctx["run_id"] = json!(id);
    let view = e.call("execution_snapshot_v1", ctx.clone()).await?;
    let card = view["decisions"].get(0).ok_or("no decision")?;
    for key in ["decision_id", "revision", "action"] {
        ctx[key] = card[key].clone();
    }
    ctx["request_id"] = json!("12345678-1234-4321-8123-123456789abc");
    let before = e.driver.requests().len();
    e.provision(&edited(e.entry(), |entry| {
        entry["design"]["stop"] = json!(["Never."]);
    }))?;
    assert!(e.call("recover_run_v1", ctx.clone()).await?.is_null());
    e.save_inventory(&e.inventory()?)?;
    assert!(e.call("recover_run_v1", ctx.clone()).await?.is_null());
    assert_eq!(e.driver.requests().len(), before);
    e.provision(&e.entry())?;
    let recovered = e.call("recover_run_v1", ctx).await?;
    assert_eq!(recovered["run_id"], json!(id));

    let moved = |s: &RunSnapshot| merged(s, TicketState::Merged) == 2;
    wait_snapshot(&e.svc, &id, moved).await?;
    let done = e.wait(&id, RunState::Completed).await?;
    assert_eq!(done.completed_council_fix_rounds, 2);
    let design = e.binding(&id).await?.approved_design()?.ok_or("unbound")?;
    assert_eq!(done.approved_design.as_deref(), Some(&design));

    // Delivery rechecks the owner inventory after the final judge vote.
    assert_eq!(done.delivery_blocker(), None);
    assert_eq!(
        e.svc.engine().reviewed_result(&id).await?,
        done.run_root_head
    );
    e.provision(&edited(e.entry(), |entry| {
        entry["design"]["stop"] = json!(["Never."]);
    }))?;
    assert!(e.svc.engine().reviewed_result(&id).await.is_err());
    let mut query = e.context(ISSUE_A);
    query["run_id"] = json!(id);
    let changed_design = e.call("execution_snapshot_v1", query.clone()).await?;
    let mut changed_owner = e.with_design(&e.entry())?;
    let repo = e.source()["repo"].as_str().ok_or("repo")?.to_owned();
    changed_owner["repos"][&repo]["recovery"]["owned_paths"] = json!(["src/a.txt"]);
    e.save_inventory(&changed_owner)?;
    let refused = e.svc.engine().reviewed_result(&id).await.is_err();
    let changed_ownership = e.call("execution_snapshot_v1", query.clone()).await?;
    assert!(refused, "delivery after a reduction in approved ownership");
    for view in [changed_design, changed_ownership] {
        assert_ne!(view["receipt"]["approved"], true, "stale ready claim");
    }
    e.provision(&e.entry())?;
    assert_eq!(
        e.call("execution_snapshot_v1", query).await?["receipt"]["approved"],
        true
    );
    assert_eq!(
        e.svc.engine().reviewed_result(&id).await?,
        done.run_root_head
    );

    // Only approved files landed, although the first fix added a store.
    let head = done.run_root_head.ok_or("head")?.to_string();
    let changed = git(&e.repo, &["diff", "--name-only", &e.base, &head])?;
    assert_eq!(changed, "src/a.txt\nsrc/b.txt\ntests/a.sh\ntests/b.sh");
    each_role_saw_its_approved_part(&e)?;
    e.svc.shutdown().await;
    Ok(())
}

/// A paused run whose stored state no longer matches its approval is not reopened.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restarted_run_must_still_match_its_approved_design() -> Res<()> {
    let mut e = Env::open().await?;
    e.play(Faults {
        quota: true,
        ..Faults::default()
    });
    let id = e.admit(e.request()).await?;
    let saved = e.wait(&id, RunState::Paused).await?;
    let turns = e.driver.requests().len();
    let mut ctx = e.context(ISSUE_A);
    ctx["run_id"] = json!(id);

    let head = saved.run_root_head.as_ref().ok_or("head")?.to_string();
    // Move the run's own worktree too, so only the approved scope can refuse the extra file.
    let trees = git(&e.repo, &["worktree", "list", "--porcelain"])?;
    let mut trees = trees.lines().filter_map(|l| l.strip_prefix("worktree "));
    let run_root = trees.find(|p| p.ends_with("/run-root")).ok_or("run root")?;
    let run_root = Path::new(run_root);
    write(run_root, "src/cache.txt", "store\n")?;
    git(run_root, &["add", "-A"])?;
    git(run_root, &["commit", "-q", "-m", "stray"])?;
    let stray = CommitSha::parse(&git(run_root, &["rev-parse", "HEAD"])?)?;
    let mut extra_file = saved.clone();
    extra_file.run_root_head = Some(stray);
    let mut extra_path = saved.clone();
    extra_path.tickets[1]
        .owned_paths
        .push("src/cache.txt".into());
    let mut lost_requirement = saved.clone();
    lost_requirement.tickets[0].covers_requirements.pop();
    let mut reworded = saved.clone();
    let brief = reworded.spec_brief.as_mut().ok_or("brief")?;
    brief.requirements[0].summary = "Keep the row for a while.".into();

    for (name, state) in [
        ("an unapproved file", extra_file),
        ("an unapproved assignment", extra_path),
        ("a lost requirement", lost_requirement),
        ("a reworded brief", reworded),
    ] {
        e.reopen_with(&id, &state).await?;
        let view = e.call("execution_snapshot_v1", ctx.clone()).await?;
        assert_eq!(view["state"], "paused", "{name}");
        assert_eq!(view["decisions"], json!([]), "{name}");
        git(run_root, &["reset", "-q", "--hard", &head])?;
    }
    assert_eq!(e.driver.requests().len(), turns);
    e.reopen_with(&id, &saved).await?;
    let view = e.call("execution_snapshot_v1", ctx).await?;
    assert_eq!(view["decisions"].as_array().map(Vec::len), Some(1));
    e.svc.shutdown().await;
    Ok(())
}
