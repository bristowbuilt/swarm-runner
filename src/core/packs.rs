use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::core::checks::BoundaryConfig;
use crate::core::jev::ResolvedLaunchPlan;
use crate::core::types::{MemberName, ProofTier, RoleId, Seq, WorkflowMode};

/// Built-in craft playbook names loaded from `packs/principles/<name>.md`.
pub const BUILTIN_PRINCIPLE_NAMES: &[&str] = &[
    "prove-it-works",
    "build-the-lever",
    "blast-radius",
    "verification-lever",
    "explain-the-number",
];

/// Returns the targeted craft playbook names for `(role, workflow_mode, proof_tier)`.
pub const fn principle_names_for_role(
    role: RoleId,
    workflow_mode: WorkflowMode,
    proof_tier: ProofTier,
) -> &'static [&'static str] {
    if matches!(workflow_mode, WorkflowMode::QuickFix) || matches!(proof_tier, ProofTier::Fast) {
        return &[];
    }
    match role {
        RoleId::Scout | RoleId::Mechanic | RoleId::Helper => &[],
        RoleId::Coordinator | RoleId::VisualCritic => &["prove-it-works", "verification-lever"],
        RoleId::Qa => &["prove-it-works", "verification-lever", "explain-the-number"],
        RoleId::Builder | RoleId::SpecAuthor => &["prove-it-works", "build-the-lever"],
        RoleId::Reviewer | RoleId::FormalVerifier => &["prove-it-works", "blast-radius"],
    }
}

/// Lean prompt bundle assembled for a worker (~1-2 pages of pure craft + board physics, zero forms).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptInputs<'a> {
    pub member_name: &'a MemberName,
    pub role: RoleId,
    pub proof_tier: ProofTier,
    pub workflow_mode: WorkflowMode,
    pub role_persona: &'a str,
    pub profile_hints: &'a [String],
    pub principles: &'a [String],
    pub jig_hints: &'a [String],
    pub brief: &'a str,
}

/// The coordinator's first message: the mode, the roles it allows and the owner's request. The
/// standing rules for each mode are in the coordinator's role file, which a resumed run keeps.
pub fn compose_coordinator_kickoff_prompt(workflow_mode: WorkflowMode, goal: &str) -> String {
    let mode = workflow_mode.as_str();
    format!(
        "Mode: `{mode}`. The owner's request:\n{}\n\n\
         Name the run with `swarm{{action:\"title\"}}`, set up the team as your instructions describe for `{mode}` runs, then end your turn; workers report back on the board.\n\
         - Roles this mode allows (the broker refuses others): {}.",
        goal.trim(),
        workflow_mode.allowed_roles_list(),
    )
}

/// Most bytes of `.swarm/advisor.md` inlined into a first message; see [`truncate_advisor_notes`].
pub const ADVISOR_CONTEXT_MAX_BYTES: usize = 4096;

/// The heading of the section [`compose_authoritative_specs_section`] renders.
pub const AUTHORITATIVE_SPECS_HEADING: &str = "## Authoritative specs for this repository";

/// What the repository says about itself, inlined for the members who plan and specify the work:
/// the coordinator's kickoff and a spec author's first message. Builders keep the project-notes
/// path only, and a blind council member gets none of it.
#[derive(Debug, Clone, Copy, Default)]
pub struct RepoContext<'a> {
    /// The text of `.swarm/advisor.md`, when the file exists.
    pub advisor_notes: Option<&'a str>,
    /// `[boundaries]` of `.swarm.toml`; summarised only when it has layers or
    /// `forbidden_manifest_deps`.
    pub boundaries: Option<&'a BoundaryConfig>,
    /// The launch plan recorded in `run.db`, when there is one.
    pub launch_plan: Option<&'a ResolvedLaunchPlan>,
    /// One line on the Jev classifier as `run.db` records it (`disabled`, `fallback: <reason>`
    /// or the model that answered); `None` when nothing is recorded.
    pub jev_status: Option<&'a str>,
}

/// `notes` cut to at most [`ADVISOR_CONTEXT_MAX_BYTES`]: the longest run of whole lines that
/// fits, followed by a notice that names `.swarm/advisor.md` and says the notes were truncated.
/// Notes that already fit are returned unchanged, with no notice.
pub fn truncate_advisor_notes(notes: &str) -> String {
    if notes.len() <= ADVISOR_CONTEXT_MAX_BYTES {
        return notes.to_owned();
    }
    let mut kept = String::new();
    for line in notes.split_inclusive('\n') {
        if kept.len() + line.len() > ADVISOR_CONTEXT_MAX_BYTES {
            break;
        }
        kept.push_str(line);
    }
    let _ = write!(
        kept,
        "{}[truncated: `.swarm/advisor.md` is longer than {ADVISOR_CONTEXT_MAX_BYTES} bytes; read the file for the rest]",
        if kept.is_empty() || kept.ends_with('\n') {
            ""
        } else {
            "\n"
        }
    );
    kept
}

/// The curated repository context for a first message: the project notes (through
/// [`truncate_advisor_notes`]), a `[boundaries]` summary (each layer with its paths and whether it
/// is pure, `forbidden_edges` as `from -> to`, `forbidden_core_imports`, `forbidden_manifest_deps`)
/// and a launch-plan summary (`review_gate`, `proof_tier`, `workflow_mode` and the Jev status).
/// Empty when `ctx` holds nothing to say.
pub fn compose_repo_context(ctx: &RepoContext<'_>) -> String {
    let mut parts = Vec::new();
    if let Some(notes) = ctx.advisor_notes.filter(|n| !n.trim().is_empty()) {
        parts.push(format!(
            "### Project notes (`.swarm/advisor.md`)\n\n{}",
            truncate_advisor_notes(notes).trim_end()
        ));
    }
    if let Some(b) = ctx
        .boundaries
        .filter(|b| !b.layers.is_empty() || !b.forbidden_manifest_deps.is_empty())
    {
        parts.push(boundaries_summary(b));
    }
    if let Some(plan) = ctx.launch_plan {
        let gate = match plan.review_gate {
            crate::core::jev::ReviewGateMode::SingleCrossFamilyReviewer => {
                "single_cross_family_reviewer"
            }
            crate::core::jev::ReviewGateMode::TwoJudgeCouncil => "two_judge_council",
        };
        let mut s = format!(
            "### Launch plan\n\n- review_gate: {gate}\n- proof_tier: {}\n- workflow_mode: {}",
            plan.proof_tier.as_str(),
            plan.workflow_mode.as_str()
        );
        if let Some(jev) = ctx.jev_status {
            let _ = write!(s, "\n- jev: {jev}");
        }
        parts.push(s);
    }
    if parts.is_empty() {
        return String::new();
    }
    format!("## Repository context\n\n{}", parts.join("\n\n"))
}

/// The `[boundaries]` part of [`compose_repo_context`], one rule per line.
fn boundaries_summary(b: &BoundaryConfig) -> String {
    let mut s = "### `.swarm.toml` [boundaries]\n".to_owned();
    for layer in &b.layers {
        let pure = if layer.pure { " (pure)" } else { "" };
        let _ = write!(
            s,
            "\n- layer `{}`{pure}: {}",
            layer.name,
            layer.paths.join(", ")
        );
    }
    for [from, to] in &b.forbidden_edges {
        let _ = write!(s, "\n- forbidden edge: {from} -> {to}");
    }
    if !b.forbidden_core_imports.is_empty() {
        let _ = write!(
            s,
            "\n- forbidden imports in pure layers: {}",
            b.forbidden_core_imports.join(", ")
        );
    }
    for (layer, deps) in &b.forbidden_manifest_deps {
        let _ = write!(
            s,
            "\n- forbidden manifest deps of `{layer}`: {}",
            deps.join(", ")
        );
    }
    s
}

/// [`compose_coordinator_kickoff_prompt`] followed by `repo_context` (the output of
/// [`compose_repo_context`]) when that is not empty.
pub fn compose_coordinator_kickoff_with_context(
    workflow_mode: WorkflowMode,
    goal: &str,
    repo_context: &str,
) -> String {
    let kickoff = compose_coordinator_kickoff_prompt(workflow_mode, goal);
    if repo_context.trim().is_empty() {
        kickoff
    } else {
        format!("{kickoff}\n\n{}", repo_context.trim_end())
    }
}

/// The standing-instructions section that lists `[project].authoritative_specs`, one path per
/// line under [`AUTHORITATIVE_SPECS_HEADING`]. `None` when the list is empty, or when the member
/// is neither a spec author, a reviewer nor a blind council member
/// ([`crate::core::council::is_blind_council_member`]).
pub fn compose_authoritative_specs_section(
    member_name: &MemberName,
    role: RoleId,
    authoritative_specs: &[String],
) -> Option<String> {
    let judges = matches!(role, RoleId::SpecAuthor | RoleId::Reviewer)
        || crate::core::council::is_blind_council_member(member_name.as_str());
    if !judges || authoritative_specs.is_empty() {
        return None;
    }
    let mut s = format!(
        "{AUTHORITATIVE_SPECS_HEADING}\n\nRead these before you write or judge a spec; they govern this project:\n"
    );
    for path in authoritative_specs {
        let _ = write!(s, "\n- `{path}`");
    }
    Some(s)
}

/// The wake-up message for `posts`. A blind council member
/// ([`crate::core::council::is_blind_council_member`]) is told to submit through `council_submit`
/// and end its turn, and is never told to use `post_message`, a tool it does not have; every
/// other member is told to answer with `post_message`.
pub fn compose_wakeup_delta(member_name: &MemberName, post_lines: &[String]) -> String {
    let mut lines = vec!["New swarm board posts addressing you:".to_owned()];
    lines.extend(post_lines.iter().cloned());
    lines.push(
        if crate::core::council::is_blind_council_member(member_name.as_str()) {
            "Act on these posts, submit your result via `council_submit`, and end your turn."
        } else {
            "Act on these posts, post your response via `post_message`, and end your turn to park."
        }
        .to_owned(),
    );
    lines.join("\n")
}

/// A new worker's first message: the owner's request exactly as stored, a pointer to the project
/// notes, the notes files other members have written so far, then the coordinator's assignment.
pub fn compose_worker_first_message(
    goal: Option<&str>,
    project_notes: Option<&Path>,
    notes: &[PathBuf],
    brief_seq: Seq,
    assignment: &str,
) -> String {
    let mut out = String::new();
    if let Some(goal) = goal.filter(|g| !g.trim().is_empty()) {
        out.push_str("## The owner's request (word for word; this is the source of truth)\n\n");
        out.push_str(goal);
        out.push_str("\n\n");
    }
    if let Some(path) = project_notes {
        let _ = writeln!(out, "Project notes: `{}`\n", path.display());
    }
    if !notes.is_empty() {
        out.push_str(
            "## Notes from other members\n\nRead the ones that bear on your assignment.\n",
        );
        for path in notes {
            let _ = writeln!(out, "{}", path.display());
        }
        out.push('\n');
    }
    let _ = write!(
        out,
        "## Your assignment\n\nYou were added at {brief_seq}.\n\n{assignment}"
    );
    out
}

/// A worker's standing instructions: its role file, the project's profile and jig hints, and the
/// board rules for its role.
pub fn compose_worker_prompt(inputs: &PromptInputs<'_>) -> String {
    let mut sections = Vec::new();

    sections.push(format!(
        "# `@{}`: role `{}`, mode `{}`, proof tier `{:?}`\n\n{}",
        inputs.member_name,
        inputs.role.as_str(),
        inputs.workflow_mode.as_str(),
        inputs.proof_tier,
        inputs.role_persona.trim()
    ));

    if !inputs.profile_hints.is_empty() {
        sections.push(format!(
            "## Project conventions\n\n{}",
            inputs.profile_hints.join("\n\n")
        ));
    }

    let is_blind_reviewer =
        crate::core::council::is_council_judge_identity(inputs.member_name.as_str())
            || crate::core::council::is_spec_challenger_name(inputs.member_name.as_str());
    let skip_check_sections = inputs.role == RoleId::Scout || is_blind_reviewer;

    if !inputs.principles.is_empty() && !skip_check_sections {
        sections.push(format!(
            "## Craft playbooks\n\n{}",
            inputs.principles.join("\n\n")
        ));
    }

    // Jig hints say how to run and pass the checks; scouts and blind reviewers run none.
    if !inputs.jig_hints.is_empty() && !skip_check_sections {
        sections.push(format!(
            "## Checks for this project\n\n{}",
            inputs.jig_hints.join("\n\n")
        ));
    }

    sections.push(board_rules(inputs.role, is_blind_reviewer));

    if !inputs.brief.trim().is_empty() {
        sections.push(format!("## Your assignment\n\n{}", inputs.brief.trim()));
    }

    sections.join("\n\n---\n\n")
}

/// Who a board rule is for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Audience {
    Everyone,
    /// Everyone who may run checks: not a scout.
    Checkers,
    /// Workers, not the coordinator.
    Workers,
    Scouts,
}

/// The board rules, in order. A role gets the ones meant for it, so a scout is never told to run
/// checks and only the coordinator may escalate.
const BOARD_RULES: &[(Audience, &str)] = &[
    (
        Audience::Scouts,
        "You are read-only: do not edit files, commit, or change the repository in any other way.",
    ),
    (
        Audience::Everyone,
        "Put `@name` at the start of a line to wake that member, and tag only whoever acts next. Write any other handle in backticks (`` `@builder` ``) so it wakes no one, including in an assignment you write. Start a status-only post with `[fyi]`; it wakes no one either.",
    ),
    (
        Audience::Everyone,
        "Refer to earlier posts by number (`#4`, `#12`) instead of copying another member's report.",
    ),
    (
        Audience::Everyone,
        "Mark a finished piece of work with `[done]` right after the `@mention`: `@reviewer [done] #14 ready for review`.",
    ),
    (
        Audience::Checkers,
        "Put each visual QA screenshot on its own line: `Screenshot: <absolute_path> | <caption of at most 10 words>`.",
    ),
    (
        Audience::Checkers,
        "Use `run_check{mode:\"fast\"}` while you edit, and `run_check{mode:\"full\"}` before you hand work on or post a final `[done]`. Run checks in the foreground, preferably with `run_check`, so the result arrives within your turn.",
    ),
    (
        Audience::Workers,
        "Take every blocker to `@coordinator`. Do not call `escalate` (only the coordinator may) and do not mention `@human` or `@owner`.",
    ),
    (
        Audience::Everyone,
        "Finish your work within one turn. Once a turn ends you sleep, at no cost, until a post wakes you; a command left running in the background will not wake you. So do not end a turn to wait for a background command or right after an `[fyi]` post, and do not sit in `swarm_wait` at the end of one. End your turn only when someone else has the next move: after a `[done]` post, an `@mention` that hands the work on, or a request to the owner.",
    ),
];

fn board_rules(role: RoleId, is_council_judge: bool) -> String {
    if is_council_judge {
        return String::from(
            "## Working on the board\n\n\
             - You are read-only: do not edit files, commit, or change the repository in any other way.\n\
             - Finish your review in one turn and submit your structured result via `council_submit`; do not call `post_message`.",
        );
    }
    let wants = |audience: Audience| match audience {
        Audience::Everyone => true,
        Audience::Checkers => role != RoleId::Scout,
        Audience::Workers => role != RoleId::Coordinator,
        Audience::Scouts => role == RoleId::Scout,
    };
    let mut out = String::from("## Working on the board\n");
    for (_, rule) in BOARD_RULES.iter().filter(|(audience, _)| wants(*audience)) {
        out.push_str("\n- ");
        out.push_str(rule);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prompt_for(role: RoleId) -> String {
        let name = MemberName::parse_any("worker-1").unwrap_or_else(|_| MemberName::coordinator());
        let jig = vec!["Run `run_check` before `[done]`.".to_owned()];
        compose_worker_prompt(&PromptInputs {
            member_name: &name,
            role,
            proof_tier: ProofTier::Fast,
            workflow_mode: WorkflowMode::Standard,
            role_persona: "persona",
            profile_hints: &[],
            principles: &[],
            jig_hints: &jig,
            brief: "",
        })
    }

    #[test]
    fn a_scout_is_told_it_is_read_only_and_never_told_to_run_checks() {
        let scout = prompt_for(RoleId::Scout);
        assert!(scout.contains("You are read-only"), "{scout}");
        assert!(!scout.contains("run_check"), "{scout}");
        assert!(!scout.contains("checks"), "{scout}");
        let builder = prompt_for(RoleId::Builder);
        assert!(builder.contains("run_check{mode:\"full\"}"), "{builder}");
        assert!(!builder.contains("You are read-only"), "{builder}");
    }

    #[test]
    fn principle_routing_excludes_quick_fix_fast_and_scout() {
        let empty: &[&str] = &[];
        assert_eq!(
            principle_names_for_role(RoleId::Builder, WorkflowMode::QuickFix, ProofTier::Standard),
            empty
        );
        assert_eq!(
            principle_names_for_role(RoleId::Qa, WorkflowMode::QuickFix, ProofTier::Formal),
            empty
        );
        assert_eq!(
            principle_names_for_role(RoleId::Builder, WorkflowMode::Standard, ProofTier::Fast),
            empty
        );
        assert_eq!(
            principle_names_for_role(RoleId::Scout, WorkflowMode::Standard, ProofTier::Formal),
            empty
        );
        assert_eq!(
            principle_names_for_role(
                RoleId::Mechanic,
                WorkflowMode::Standard,
                ProofTier::Standard
            ),
            empty
        );
        assert_eq!(
            principle_names_for_role(RoleId::Helper, WorkflowMode::Standard, ProofTier::Standard),
            empty
        );
    }

    #[test]
    fn principle_routing_assigns_targeted_sets_per_role() {
        assert_eq!(
            principle_names_for_role(RoleId::Builder, WorkflowMode::Standard, ProofTier::Standard),
            &["prove-it-works", "build-the-lever"]
        );
        assert_eq!(
            principle_names_for_role(
                RoleId::Reviewer,
                WorkflowMode::Standard,
                ProofTier::Standard
            ),
            &["prove-it-works", "blast-radius"]
        );
        assert_eq!(
            principle_names_for_role(
                RoleId::FormalVerifier,
                WorkflowMode::Standard,
                ProofTier::Formal
            ),
            &["prove-it-works", "blast-radius"]
        );
        assert_eq!(
            principle_names_for_role(RoleId::Qa, WorkflowMode::Standard, ProofTier::Standard),
            &["prove-it-works", "verification-lever", "explain-the-number"]
        );
        assert_eq!(
            principle_names_for_role(
                RoleId::VisualCritic,
                WorkflowMode::Standard,
                ProofTier::Standard
            ),
            &["prove-it-works", "verification-lever"]
        );
        assert_eq!(
            principle_names_for_role(
                RoleId::Coordinator,
                WorkflowMode::Standard,
                ProofTier::Formal
            ),
            &["prove-it-works", "verification-lever"]
        );
    }

    #[test]
    fn craft_playbooks_render_after_profile_hints_and_never_for_scout() {
        let name = MemberName::parse_any("worker-1").unwrap_or_else(|_| MemberName::coordinator());
        let profile = vec!["profile hint".to_owned()];
        let principles = vec!["playbook A".to_owned(), "playbook B".to_owned()];
        let jig = vec!["jig hint".to_owned()];

        let builder = compose_worker_prompt(&PromptInputs {
            member_name: &name,
            role: RoleId::Builder,
            proof_tier: ProofTier::Standard,
            workflow_mode: WorkflowMode::Standard,
            role_persona: "persona",
            profile_hints: &profile,
            principles: &principles,
            jig_hints: &jig,
            brief: "task",
        });
        let prof_idx = builder.find("## Project conventions").unwrap_or(usize::MAX);
        let play_idx = builder.find("## Craft playbooks").unwrap_or(usize::MAX);
        let jig_idx = builder
            .find("## Checks for this project")
            .unwrap_or(usize::MAX);
        assert!(prof_idx < play_idx && play_idx < jig_idx, "{builder}");
        assert!(builder.contains("playbook A\n\nplaybook B"), "{builder}");

        let scout = compose_worker_prompt(&PromptInputs {
            member_name: &name,
            role: RoleId::Scout,
            proof_tier: ProofTier::Standard,
            workflow_mode: WorkflowMode::Standard,
            role_persona: "persona",
            profile_hints: &profile,
            principles: &principles,
            jig_hints: &jig,
            brief: "task",
        });
        assert!(!scout.contains("## Craft playbooks"), "{scout}");
    }

    #[test]
    fn council_judge_prompt_omits_playbooks_jigs_and_checker_board_rules() {
        let judge =
            MemberName::parse_any("council-judge-1").unwrap_or_else(|_| MemberName::coordinator());
        let reviewer =
            MemberName::parse_any("reviewer").unwrap_or_else(|_| MemberName::coordinator());
        let principles = vec!["playbook A".to_owned()];
        let jigs = vec!["jig hint".to_owned()];

        let judge_prompt = compose_worker_prompt(&PromptInputs {
            member_name: &judge,
            role: RoleId::Reviewer,
            proof_tier: ProofTier::Standard,
            workflow_mode: WorkflowMode::Standard,
            role_persona: "judge persona",
            profile_hints: &[],
            principles: &principles,
            jig_hints: &jigs,
            brief: "",
        });
        assert!(
            !judge_prompt.contains("## Craft playbooks"),
            "{judge_prompt}"
        );
        assert!(
            !judge_prompt.contains("## Checks for this project"),
            "{judge_prompt}"
        );
        assert!(!judge_prompt.contains("run_check"), "{judge_prompt}");

        let rev_prompt = compose_worker_prompt(&PromptInputs {
            member_name: &reviewer,
            role: RoleId::Reviewer,
            proof_tier: ProofTier::Standard,
            workflow_mode: WorkflowMode::Standard,
            role_persona: "reviewer persona",
            profile_hints: &[],
            principles: &principles,
            jig_hints: &jigs,
            brief: "",
        });
        assert!(rev_prompt.contains("## Craft playbooks"), "{rev_prompt}");
        assert!(
            rev_prompt.contains("## Checks for this project"),
            "{rev_prompt}"
        );
        assert!(
            rev_prompt.contains("run_check{mode:\"full\"}"),
            "{rev_prompt}"
        );
    }

    #[test]
    fn the_coordinators_role_file_lists_the_roles_the_code_allows_in_each_short_mode() {
        // A resumed coordinator gets its role file but not the first message that lists them.
        let role_file = include_str!("../../packs/roles/coordinator.md");
        for mode in [WorkflowMode::QuickFix, WorkflowMode::DesignIteration] {
            let listed = format!(
                "`{}` (roles: {}; no spec)",
                mode.as_str(),
                mode.allowed_roles_list()
            );
            assert!(role_file.contains(&listed), "{listed}");
        }
    }
}
