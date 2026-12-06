use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::core::types::{MemberName, ProofTier, RoleId, Seq, WorkflowMode};

/// Lean prompt bundle assembled for a worker (~1-2 pages of pure craft + board physics, zero forms).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptInputs<'a> {
    pub member_name: &'a MemberName,
    pub role: RoleId,
    pub proof_tier: ProofTier,
    pub workflow_mode: WorkflowMode,
    pub role_persona: &'a str,
    pub profile_hints: &'a [String],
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

    // Jig hints say how to run and pass the checks; a scout runs none.
    if !inputs.jig_hints.is_empty() && inputs.role != RoleId::Scout {
        sections.push(format!(
            "## Checks for this project\n\n{}",
            inputs.jig_hints.join("\n\n")
        ));
    }

    sections.push(board_rules(inputs.role));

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

fn board_rules(role: RoleId) -> String {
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
            proof_tier: ProofTier::None,
            workflow_mode: WorkflowMode::Standard,
            role_persona: "persona",
            profile_hints: &[],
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
