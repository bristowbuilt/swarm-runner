use std::fmt::Write as _;

use crate::core::blueprint::{
    BlueprintChallengeRound, BlueprintSpec, ChallengeSeverity, ChallengeVerdict,
    render_blueprint_markdown, render_blueprint_toml,
};

/// Concise Blueprint Workshop rule woven into Advisor boot prompts.
pub const BLUEPRINT_WORKSHOP_ADVISOR_RULE: &str = "\
10. **Blueprint Architecture Workshop (`propose_blueprint`, `update_blueprint`, `get_blueprint`, `challenge_blueprint`).** \
For brand-new greenfield repositories or multi-wave architectural features, draft a structured Blueprint before writing code: \
define the problem, contracts, invariants, `.swarm.toml` layer boundaries/jigs, and wave-ordered tickets with disjoint `owned_paths`. \
Call `challenge_blueprint` to trigger an independent adversarial reviewer (zero shared chat history), revise the Blueprint in place with `update_blueprint` until Blocker findings are resolved, and only then let the user lock and materialize the Batch waves.";

/// Formats the adversarial, history-free prompt sent to the independent Architecture Challenger.
pub fn format_architecture_challenger_prompt(
    repo_name: &str,
    spec: &BlueprintSpec,
    prior_rounds: &[BlueprintChallengeRound],
    repo_context: Option<&str>,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "You are an independent adversarial Architecture Challenger reviewing a Blueprint for repository `{repo_name}`.\n\
         You have zero shared history with the Advisor who drafted this Blueprint. Be rigorous, concrete, and skeptical.\n"
    );

    if let Some(ctx) = repo_context.map(str::trim).filter(|s| !s.is_empty()) {
        let _ = writeln!(out, "## Repository Context\n{ctx}\n");
    }

    let _ = writeln!(
        out,
        "## Blueprint Specification (`{}`)\n{}",
        spec.slug,
        render_blueprint_markdown(spec)
    );
    let _ = writeln!(
        out,
        "## Proposed `.swarm.toml`\n```toml\n{}```\n",
        render_blueprint_toml(spec)
    );

    if !prior_rounds.is_empty() {
        out.push_str("## Prior Challenge Rounds\n");
        for round in prior_rounds {
            let _ = writeln!(
                out,
                "### Round {} (model: {}, verdict: {})\n{}\n",
                round.round,
                round.model,
                verdict_label(round.verdict),
                round.summary.trim()
            );
            for finding in &round.findings {
                let _ = writeln!(
                    out,
                    "- [{}] ({}) **{}**: {} — Recommendation: {}",
                    severity_label(finding.severity),
                    finding.category.trim(),
                    finding.title.trim(),
                    finding.detail.trim(),
                    finding.recommendation.trim()
                );
            }
            out.push('\n');
        }
    }

    out.push_str(
        "## Adversarial Review Checklist\n\
         1. **Layer purity & boundary leaks**: Do `layers`, `allowed_edges`, `forbidden_edges`, and `forbidden_core_imports` prevent I/O or adapter coupling in pure core modules?\n\
         2. **Wave & ownership races**: Can every wave run in parallel without merge conflicts or missing `depends_on` ordering?\n\
         3. **Testable contracts & invariants**: Are all invariants concrete enough to lock as deterministic PDD property/integration tests?\n\
         4. **Failure modes & rollback safety**: Are persistence atomicity, concurrency, partial failures, and rollback paths addressed?\n\
         5. **Blast radius & scope discipline**: Are tickets right-sized and free of unnecessary machinery or hidden coupling?\n\n\
         ## Required Action\n\
         - You may inspect existing callers via `impact_scan` (read-only) if this is an existing repository.\n\
         - When your review is complete, you MUST call `submit_blueprint_challenge` with:\n\
           - `verdict`: `\"pass\"` (ready to lock), `\"revise\"` (needs targeted fixes), or `\"reject\"` (fundamental architectural flaw)\n\
           - `summary`: crisp overall assessment\n\
           - `findings`: array of `{ severity: \"blocker\"|\"major\"|\"minor\", category, title, detail, recommendation }`.\n\
         - Mark a finding `\"blocker\"` only when locking without fixing it would cause broken architecture, unsafe concurrency/data loss, or unbuildable waves.\n",
    );
    out
}

/// Formats the focused Advisor revision prompt to address Challenger findings in place.
pub fn format_address_blueprint_findings_prompt(
    blueprint_id: &str,
    spec: &BlueprintSpec,
    latest_round: &BlueprintChallengeRound,
    extra_note: Option<&str>,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Revise Blueprint `{blueprint_id}` (\"{}\", slug `{}`) in place to address Round {} Challenger findings (verdict: {}).\n",
        spec.title.trim(),
        spec.slug,
        latest_round.round,
        verdict_label(latest_round.verdict)
    );
    let _ = writeln!(
        out,
        "## Challenger Summary\n{}\n",
        latest_round.summary.trim()
    );
    out.push_str("## Findings to Address\n");
    if latest_round.findings.is_empty() {
        out.push_str("- (No individual findings listed; tighten clarity per summary.)\n");
    } else {
        for finding in &latest_round.findings {
            let _ = writeln!(
                out,
                "- [{}] ({}) **{}**: {}\n  - Recommendation: {}",
                severity_label(finding.severity),
                finding.category.trim(),
                finding.title.trim(),
                finding.detail.trim(),
                finding.recommendation.trim()
            );
        }
    }
    if let Some(note) = extra_note.map(str::trim).filter(|s| !s.is_empty()) {
        let _ = writeln!(out, "\n## Owner Guidance\n{note}");
    }
    let _ = writeln!(
        out,
        "\n## Instructions\n\
         - Call `update_blueprint` targeting `blueprint_id: \"{blueprint_id}\"` (do NOT create a duplicate Blueprint).\n\
         - Resolve every `blocker` and `major` finding explicitly in the spec, rules, invariants, and ticket DAG.\n\
         - After updating, summarize what changed in plain English and advise whether to re-run `challenge_blueprint` or lock."
    );
    out
}

const fn severity_label(severity: ChallengeSeverity) -> &'static str {
    match severity {
        ChallengeSeverity::Blocker => "blocker",
        ChallengeSeverity::Major => "major",
        ChallengeSeverity::Minor => "minor",
    }
}

const fn verdict_label(verdict: ChallengeVerdict) -> &'static str {
    match verdict {
        ChallengeVerdict::Pass => "pass",
        ChallengeVerdict::Revise => "revise",
        ChallengeVerdict::Reject => "reject",
    }
}
