//! Ticket contracts for spec, build, and consumer-aware diff review turns.
//!
//! Enriches `compose_ticket_prompt` with run-level invariants, non-goals, and either
//! direct downstream consumer contracts (non-leaf tickets) or run-level wiring contracts
//! (leaf tickets), omitting empty sections and never injecting unrelated sibling diffs or goals.

use std::fmt::Write as _;

use swarm_core::scheduler::RunSnapshot;
use swarm_core::ticket::{Ticket, TicketState, compose_ticket_prompt};

/// Spec and builder turns need the run constraints without review-only consumer context.
pub(crate) fn compose_ticket_contract_prompt(snap: &RunSnapshot, ticket: &Ticket) -> String {
    let mut out = compose_ticket_prompt(ticket, &snap.tickets);
    append_invariants(&mut out, snap);
    append_non_goals(&mut out, snap);
    out
}

/// Builds the full ticket-scoped context for a `DiffReview` turn, reusing the single existing
/// verifier turn with zero extra LLM calls.
pub(crate) fn compose_diff_review_context(
    goal: &str,
    snap: &RunSnapshot,
    ticket: &Ticket,
) -> String {
    let mut out = compose_ticket_prompt(ticket, &snap.tickets);

    let run_goal = goal.trim();
    if !run_goal.is_empty() && run_goal != ticket.goal.trim() {
        let _ = writeln!(out, "\n## Run Goal (Context Only)\n{run_goal}");
    }

    append_invariants(&mut out, snap);

    let dependents: Vec<&Ticket> = snap
        .tickets
        .iter()
        .filter(|t| t.state != TicketState::Cancelled && t.depends_on.contains(&ticket.id))
        .collect();
    if dependents.is_empty() {
        append_run_wiring(&mut out, snap);
    } else {
        append_downstream_consumers(&mut out, &dependents);
    }

    append_non_goals(&mut out, snap);
    out
}

fn append_invariants(out: &mut String, snap: &RunSnapshot) {
    let Some(brief) = snap.spec_brief.as_ref() else {
        return;
    };
    let invariants: Vec<_> = brief
        .invariants
        .iter()
        .filter(|inv| !inv.rule.trim().is_empty())
        .collect();
    if invariants.is_empty() {
        return;
    }
    let _ = writeln!(out, "\n## Run-Level Invariants & Prohibitions");
    for inv in invariants {
        let id = inv.id.trim();
        let source = inv.source.trim();
        let rule = inv.rule.trim();
        match (!id.is_empty(), !source.is_empty()) {
            (true, true) => {
                let _ = writeln!(out, "- `{id}` ({source}): {rule}");
            }
            (true, false) => {
                let _ = writeln!(out, "- `{id}`: {rule}");
            }
            (false, true) => {
                let _ = writeln!(out, "- ({source}): {rule}");
            }
            (false, false) => {
                let _ = writeln!(out, "- {rule}");
            }
        }
    }
}

fn append_downstream_consumers(out: &mut String, dependents: &[&Ticket]) {
    let _ = writeln!(out, "\n## Downstream Consumers & Contract Expectations");
    let _ = writeln!(
        out,
        "Verify this ticket's public contract satisfies these direct downstream consumers. \
         Do not reject public/crate-visible producer APIs solely because their callers live \
         in a downstream ticket's `owned_paths`."
    );
    for dep in dependents {
        let _ = writeln!(out, "### `{}` — {}", dep.id, dep.title.trim());
        let owned = clean_lines(&dep.owned_paths);
        if !owned.is_empty() {
            let paths = owned
                .iter()
                .map(|p| format!("`{p}`"))
                .collect::<Vec<_>>()
                .join(", ");
            let _ = writeln!(out, "- owned_paths: {paths}");
        }
        let must_haves = clean_lines(&dep.must_haves);
        if !must_haves.is_empty() {
            let _ = writeln!(out, "- must_haves: {}", must_haves.join("; "));
        }
        let wiring = clean_lines(&dep.wiring);
        if !wiring.is_empty() {
            let _ = writeln!(out, "- wiring: {}", wiring.join("; "));
        }
    }
}

fn append_run_wiring(out: &mut String, snap: &RunSnapshot) {
    let wired: Vec<(&Ticket, Vec<String>)> = snap
        .tickets
        .iter()
        .filter(|t| t.state != TicketState::Cancelled)
        .filter_map(|t| {
            let entries = clean_lines(&t.wiring);
            (!entries.is_empty()).then_some((t, entries))
        })
        .collect();
    if wired.is_empty() {
        return;
    }
    let _ = writeln!(out, "\n## Run-Level Wiring Contracts");
    for (t, entries) in wired {
        let _ = writeln!(out, "### `{}` — {}", t.id, t.title.trim());
        for entry in entries {
            let _ = writeln!(out, "- {entry}");
        }
    }
}

fn append_non_goals(out: &mut String, snap: &RunSnapshot) {
    let Some(brief) = snap.spec_brief.as_ref() else {
        return;
    };
    let non_goals = clean_lines(&brief.non_goals);
    if non_goals.is_empty() {
        return;
    }
    let _ = writeln!(out, "\n## Non-Goals (Out of Scope — Do Not Demand)");
    for item in non_goals {
        let _ = writeln!(out, "- {item}");
    }
}

fn clean_lines(items: &[String]) -> Vec<String> {
    items
        .iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use swarm_core::ids::{CommitSha, RepoId, RunId, TicketId, TreeOid};
    use swarm_core::scheduler::RunSnapshot;
    use swarm_core::spec_brief::{RunSpecBrief, SpecInvariant, SpecRequirement};
    use swarm_core::ticket::{Ticket, TicketState};
    use swarm_core::types::{BudgetConfig, ModelFamily, Rigour};

    use super::{
        compose_diff_review_context, compose_ticket_contract_prompt, compose_ticket_prompt,
    };

    type R<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn sha(ch: char) -> R<CommitSha> {
        Ok(CommitSha::parse(&ch.to_string().repeat(40))?)
    }

    fn base_snap() -> R<RunSnapshot> {
        Ok(RunSnapshot::new(
            RepoId::parse("repo")?,
            RunId::parse("run-1")?,
            Rigour::Standard,
            sha('0')?,
            TreeOid::parse(&"0".repeat(40))?,
            vec![ModelFamily::Claude, ModelFamily::Gemini],
            vec![],
            BudgetConfig::default(),
        )?)
    }

    struct TicketSpec<'a> {
        id: &'a str,
        title: &'a str,
        goal: &'a str,
        state: TicketState,
        owned_paths: &'a [&'a str],
        depends_on: &'a [&'a str],
        must_haves: &'a [&'a str],
        wiring: &'a [&'a str],
    }

    fn ticket(spec: &TicketSpec<'_>) -> R<Ticket> {
        Ok(Ticket {
            id: TicketId::parse(spec.id)?,
            title: spec.title.to_owned(),
            goal: spec.goal.to_owned(),
            state: spec.state,
            owned_paths: spec.owned_paths.iter().map(|s| (*s).to_owned()).collect(),
            depends_on: spec
                .depends_on
                .iter()
                .map(|s| TicketId::parse(s))
                .collect::<Result<Vec<_>, _>>()?,
            acceptance_scenarios: vec!["happy".to_owned(), "err".to_owned(), "edge".to_owned()],
            covers_requirements: vec!["R1".to_owned()],
            must_haves: spec.must_haves.iter().map(|s| (*s).to_owned()).collect(),
            reference_files: vec![],
            wiring: spec.wiring.iter().map(|s| (*s).to_owned()).collect(),
            handoff_summary: None,
            base_sha: None,
            head_sha: None,
            merged_sha: None,
            revision_count: 0,
        })
    }

    #[test]
    fn spec_and_build_contract_adds_only_populated_run_constraints() -> R {
        let mut snap = base_snap()?;
        let target = ticket(&TicketSpec {
            id: "target",
            title: "Target",
            goal: "Build API",
            state: TicketState::WaitingDeps,
            owned_paths: &["api.rs"],
            depends_on: &[],
            must_haves: &[],
            wiring: &["local wiring"],
        })?;
        let mut sibling = target.clone();
        sibling.id = TicketId::parse("sibling")?;
        sibling.goal = "private goal".into();
        sibling.wiring = vec!["private wiring".into()];
        snap.tickets = vec![target.clone(), sibling];
        let base = compose_ticket_prompt(&target, &snap.tickets);
        assert_eq!(compose_ticket_contract_prompt(&snap, &target), base);
        for invariant in [false, true] {
            for exclusion in [false, true] {
                snap.spec_brief = Some(RunSpecBrief {
                    invariants: vec![SpecInvariant {
                        id: "I1".into(),
                        rule: if invariant { "Keep headers" } else { " " }.into(),
                        source: "goal".into(),
                    }],
                    non_goals: vec![if exclusion { "No migration" } else { " " }.into()],
                    ..RunSpecBrief::default()
                });
                let prompt = compose_ticket_contract_prompt(&snap, &target);
                assert!(prompt.starts_with(&base));
                assert_eq!(prompt.contains("## Run-Level Invariants"), invariant);
                assert_eq!(prompt.contains("- `I1` (goal): Keep headers"), invariant);
                assert_eq!(prompt.contains("## Non-Goals"), exclusion);
                assert_eq!(prompt.contains("- No migration"), exclusion);
                assert!(!prompt.contains("private") && !prompt.contains("### `"));
                assert!(!prompt.contains("## Run-Level Wiring"));
                if !invariant && !exclusion {
                    assert_eq!(prompt, base);
                }
            }
        }
        snap.tickets[1].depends_on.push(target.id.clone());
        let prompt = compose_ticket_contract_prompt(&snap, &target);
        assert!(!prompt.contains("Downstream Consumers") && !prompt.contains("sibling"));
        Ok(())
    }

    #[test]
    fn non_leaf_context_lists_only_non_cancelled_direct_dependents_and_omits_empty_sections() -> R {
        let mut snap = base_snap()?;
        snap.spec_brief = Some(RunSpecBrief {
            requirements: vec![SpecRequirement {
                id: "R1".to_owned(),
                summary: "Ship".to_owned(),
                source: "goal".to_owned(),
            }],
            invariants: vec![SpecInvariant {
                id: "INV-1".to_owned(),
                rule: "Return X-Command-Id header".to_owned(),
                source: "CONTRACT.md".to_owned(),
            }],
            existing_patterns: vec![],
            non_goals: vec!["Do not touch health.rs".to_owned()],
        });
        let foundation = ticket(&TicketSpec {
            id: "foundation",
            title: "Foundation API",
            goal: "Add backend endpoint",
            state: TicketState::DiffReview,
            owned_paths: &["src/backend.rs"],
            depends_on: &[],
            must_haves: &["emit X-Command-Id"],
            wiring: &["POST /x -> X-Command-Id"],
        })?;
        let slice_a = ticket(&TicketSpec {
            id: "slice-a",
            title: "Client A",
            goal: "SECRET_SLICE_A_GOAL",
            state: TicketState::WaitingDeps,
            owned_paths: &["src/client_a.rs"],
            depends_on: &["foundation"],
            must_haves: &["parses X-Command-Id"],
            wiring: &["client_a -> POST /x"],
        })?;
        let cancelled = ticket(&TicketSpec {
            id: "slice-old",
            title: "Cancelled Consumer",
            goal: "SECRET_CANCELLED_GOAL",
            state: TicketState::Cancelled,
            owned_paths: &["src/old.rs"],
            depends_on: &["foundation"],
            must_haves: &["must-not-appear"],
            wiring: &["old -> POST /x"],
        })?;
        let integration = ticket(&TicketSpec {
            id: "integration",
            title: "Integration Seam",
            goal: "SECRET_INTEGRATION_GOAL",
            state: TicketState::WaitingDeps,
            owned_paths: &["src/app.rs"],
            depends_on: &["slice-a"],
            must_haves: &["INTEGRATION_ONLY_MUST"],
            wiring: &["app -> slice-a"],
        })?;
        snap.tickets = vec![foundation.clone(), slice_a, cancelled, integration];

        let ctx = compose_diff_review_context("Ship idempotent command API", &snap, &foundation);
        assert!(ctx.contains("INV-1") && ctx.contains("CONTRACT.md"));
        assert!(ctx.contains("Return X-Command-Id header"));
        assert!(ctx.contains("## Downstream Consumers & Contract Expectations"));
        assert!(ctx.contains("### `slice-a` — Client A"));
        assert!(ctx.contains("`src/client_a.rs`"));
        assert!(ctx.contains("parses X-Command-Id"));
        assert!(ctx.contains("client_a -> POST /x"));
        assert!(ctx.contains("## Non-Goals (Out of Scope — Do Not Demand)"));
        assert!(ctx.contains("Do not touch health.rs"));
        assert!(!ctx.contains("## Run-Level Wiring Contracts"));
        assert!(!ctx.contains("SECRET_SLICE_A_GOAL"));
        assert!(!ctx.contains("SECRET_CANCELLED_GOAL"));
        assert!(!ctx.contains("slice-old"));
        assert!(!ctx.contains("SECRET_INTEGRATION_GOAL"));
        assert!(!ctx.contains("INTEGRATION_ONLY_MUST"));
        Ok(())
    }

    #[test]
    fn leaf_context_emits_run_wiring_only_when_entries_exist_and_omits_empty_sections() -> R {
        let mut snap = base_snap()?;
        let t1 = ticket(&TicketSpec {
            id: "t1",
            title: "Producer",
            goal: "Build producer",
            state: TicketState::Merged,
            owned_paths: &["src/a.rs"],
            depends_on: &[],
            must_haves: &["m1"],
            wiring: &["a -> b"],
        })?;
        let leaf = ticket(&TicketSpec {
            id: "leaf",
            title: "Leaf",
            goal: "Build leaf",
            state: TicketState::DiffReview,
            owned_paths: &["src/b.rs"],
            depends_on: &["t1"],
            must_haves: &["m2"],
            wiring: &[],
        })?;
        let cancelled = ticket(&TicketSpec {
            id: "gone",
            title: "Gone",
            goal: "Cancelled",
            state: TicketState::Cancelled,
            owned_paths: &["src/c.rs"],
            depends_on: &[],
            must_haves: &[],
            wiring: &["gone -> never"],
        })?;
        snap.tickets = vec![t1, leaf.clone(), cancelled];

        let with_wiring = compose_diff_review_context("", &snap, &leaf);
        assert!(with_wiring.contains("## Run-Level Wiring Contracts"));
        assert!(with_wiring.contains("### `t1` — Producer"));
        assert!(with_wiring.contains("- a -> b"));
        assert!(!with_wiring.contains("gone -> never"));
        assert!(!with_wiring.contains("## Downstream Consumers & Contract Expectations"));
        assert!(!with_wiring.contains("## Run-Level Invariants & Prohibitions"));
        assert!(!with_wiring.contains("## Non-Goals (Out of Scope — Do Not Demand)"));

        let mut empty_snap = base_snap()?;
        empty_snap.spec_brief = Some(RunSpecBrief {
            requirements: vec![SpecRequirement {
                id: "R1".to_owned(),
                summary: "Only req".to_owned(),
                source: "goal".to_owned(),
            }],
            invariants: vec![],
            existing_patterns: vec![],
            non_goals: vec![],
        });
        let bare = ticket(&TicketSpec {
            id: "bare",
            title: "Bare",
            goal: "Same goal",
            state: TicketState::DiffReview,
            owned_paths: &["src/x.rs"],
            depends_on: &[],
            must_haves: &["m"],
            wiring: &[],
        })?;
        empty_snap.tickets = vec![bare.clone()];
        let clean = compose_diff_review_context("Same goal", &empty_snap, &bare);
        assert!(!clean.contains("## Run Goal"));
        assert!(!clean.contains("## Run-Level Invariants & Prohibitions"));
        assert!(!clean.contains("## Downstream Consumers & Contract Expectations"));
        assert!(!clean.contains("## Run-Level Wiring Contracts"));
        assert!(!clean.contains("## Non-Goals (Out of Scope — Do Not Demand)"));
        Ok(())
    }
}
