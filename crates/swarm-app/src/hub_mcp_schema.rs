//! Flat JSON-RPC tool definitions for `hub-mcp`. Never exposes owner-only override or waiver
//! knobs (`cli_override_reason`, `override_family_rule`, `waive_gate`, etc.).

use serde_json::{Map, Value, json};

/// `(name, JSON type, required, description)` of one tool argument.
pub(crate) type Param = (&'static str, &'static str, bool, &'static str);

const RUN: Param = ("run_id", "string", true, "Run id");
const REPO_OPT: Param = ("repo_id", "string", false, "Only this repo");
const BASE: Param = ("baseline", "boolean", false, "Run baseline check");
const COMPACT: Param = (
    "compact",
    "boolean",
    false,
    "Return a concise status summary omitting bulky prose, board history, and per-turn bodies",
);
const SITTER: Param = ("id", "string", true, "Babysitter id (<repo-id>-pr-<n>)");

/// `(name, description, arguments)` of every tool.
pub(crate) const TOOLS: &[(&str, &str, &[Param])] = &[
    ("list_repos", "List registered repositories.", &[]),
    (
        "register_repo",
        "Register a local git checkout (owner-only; refused for agents).",
        &[
            ("path", "string", true, "Absolute path of the checkout"),
            ("name", "string", false, "Display name"),
        ],
    ),
    ("list_runs", "List runs, newest last.", &[REPO_OPT, COMPACT]),
    (
        "launch_run",
        "Launch a run on a registered repo.",
        &[
            ("repo_id", "string", true, "Repo id"),
            ("goal", "string", true, "What the run should achieve"),
            ("title", "string", false, "Short title (default: from goal)"),
            (
                "rigour",
                "string",
                false,
                "tweak | fast | standard | formal",
            ),
            (
                "max_cost_usd",
                "number",
                false,
                "Optional tighter cost cap in USD (must not exceed the owner's configured ceiling)",
            ),
            (
                "opt_in_flags",
                "string",
                false,
                "Comma-separated check flags",
            ),
            (
                "models",
                "string",
                false,
                "Optional JSON object of per-run model selections (default, roles, lenses; custom commands are owner-only)",
            ),
        ],
    ),
    (
        "run_snapshot",
        "A run's full state, members, board, models and usage.",
        &[RUN, COMPACT],
    ),
    (
        "inspect_steps",
        "A run's check runs and agent turns (with active models and adjustments); with step_id, that step's full output.",
        &[RUN, ("step_id", "string", false, "Step id, e.g. proof-3")],
    ),
    (
        "rerun_step",
        "Re-run a recorded step (proof-N or turn-N) when no owner-only decision card is open.",
        &[
            RUN,
            (
                "step_id",
                "string",
                true,
                "Step id from inspect_steps, e.g. proof-3 or turn-7",
            ),
        ],
    ),
    (
        "reassign_model",
        "Reassign a role, verifier lens, or named member's model for the rest of the run (respects cross-family rules; refused while an owner card is open).",
        &[
            RUN,
            (
                "role",
                "string",
                false,
                "Role target: coordinator | spec_author | builder | verifier (mutually exclusive with lens and member)",
            ),
            (
                "lens",
                "string",
                false,
                "Verifier lens target: plan_review | spec_review | diff_review | blind_judge | trace_audit (mutually exclusive with role and member)",
            ),
            (
                "member",
                "string",
                false,
                "Named member target, e.g. judge-1-1 (mutually exclusive with role and lens)",
            ),
            ("provider", "string", true, "Model provider, e.g. google"),
            ("model", "string", true, "Model name, e.g. gemini-flash"),
            (
                "driver",
                "string",
                false,
                "Optional driver: claude_cli | codex_cli | pi_rpc | acp",
            ),
            ("reason", "string", false, "Optional reason for the record"),
        ],
    ),
    (
        "pause_run",
        "Pause an unpaused run as an agent pause (refused while a card or owner pause is active).",
        &[RUN],
    ),
    (
        "resume_run",
        "Resume an agent-paused run (lifting an owner pause is owner-only).",
        &[RUN],
    ),
    ("cancel_run", "Cancel a run.", &[RUN]),
    (
        "steer_run",
        "Post an agent steering message to a run's board (refused while a card or owner pause is active).",
        &[
            RUN,
            (
                "channel",
                "string",
                false,
                "`all` (default) or a member name",
            ),
            ("message", "string", true, "The message"),
        ],
    ),
    (
        "retry_ticket",
        "Retry a failed ticket.",
        &[RUN, ("ticket_id", "string", true, "Ticket id")],
    ),
    (
        "cancel_ticket",
        "Cancel a ticket.",
        &[RUN, ("ticket_id", "string", true, "Ticket id")],
    ),
    (
        "list_decisions",
        "List owner decision cards.",
        &[("run_id", "string", false, "Only this run")],
    ),
    (
        "resolve_decision",
        "Approve a per-worker turn-cap budget card up to 3x the run's recorded initial turn cap (rejecting any card, higher turn caps, legacy cards without an initial cap, cost caps, and all other cards are owner-only).",
        &[
            RUN,
            ("card_id", "string", true, "Decision card id"),
            (
                "approved",
                "boolean",
                true,
                "Must be true to approve an eligible turn-cap card (rejecting any card is owner-only)",
            ),
            ("choice", "string", false, "Chosen option"),
            ("note", "string", false, "Note for the record"),
            (
                "new_max_turns_per_worker",
                "integer",
                false,
                "Turn-cap budget pauses: raised per-worker turn cap",
            ),
        ],
    ),
    (
        "apply_run",
        "Apply a completed run onto its base branch (owner-only; refused for agents).",
        &[RUN],
    ),
    (
        "land_pr",
        "Push a completed run and open or refresh its GitHub PR (owner-only; refused for agents).",
        &[RUN, ("draft", "boolean", false, "Open as draft")],
    ),
    ("list_pr_babysitters", "List PR babysitters.", &[REPO_OPT]),
    (
        "start_pr_babysitter",
        "Watch a PR until it is ready, repairing CI, reviews and conflicts (owner-only; refused for agents).",
        &[
            ("repo_id", "string", true, "Repo id"),
            ("pr_number", "integer", true, "PR number"),
            ("run_id", "string", false, "Run the PR came from"),
            (
                "max_fix_rounds",
                "integer",
                false,
                "Fix round budget (default 3)",
            ),
        ],
    ),
    (
        "step_pr_babysitter",
        "Poll a PR babysitter once (owner-only; refused for agents).",
        &[SITTER],
    ),
    (
        "stop_pr_babysitter",
        "Stop a PR babysitter (owner-only; refused for agents).",
        &[SITTER],
    ),
    (
        "gc_workspaces",
        "Remove workspaces of finished runs (owner-only; refused for agents).",
        &[
            REPO_OPT,
            (
                "older_than_days",
                "integer",
                false,
                "Only untouched for this long",
            ),
            ("dry_run", "boolean", false, "Only report (default true)"),
        ],
    ),
    (
        "doctor",
        "git, CLI, sandbox, PATH and baseline.",
        &[REPO_OPT, BASE],
    ),
];

/// Every tool with its flat JSON schema.
pub fn tool_list() -> Vec<Value> {
    TOOLS
        .iter()
        .map(|(name, description, params)| {
            let properties: Map<String, Value> = params
                .iter()
                .map(|(arg, ty, _, desc)| {
                    (
                        (*arg).to_owned(),
                        json!({ "type": ty, "description": desc }),
                    )
                })
                .collect();
            let required: Vec<&str> = params.iter().filter(|p| p.2).map(|p| p.0).collect();
            json!({
                "name": name,
                "description": description,
                "inputSchema": {
                    "type": "object",
                    "properties": properties,
                    "required": required,
                    "additionalProperties": false,
                },
            })
        })
        .collect()
}
