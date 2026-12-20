//! The `swarm-runner` command line grammar.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use swarm_core::ports::DriverKind;
use swarm_core::types::{Rigour, RoleId, SandboxMode, VerifierLens};

#[derive(Debug, Parser)]
#[command(
    name = "swarm-runner",
    version,
    about = "Run agent swarms on your repos"
)]
pub struct Cli {
    #[command(flatten)]
    pub global: Global,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Clone, Args)]
pub struct Global {
    /// Hub home (default `~/.swarm-runner`). When set without `--hub-url`, commands open it
    /// in-process instead of looking for a running Hub.
    #[arg(long, global = true, value_name = "PATH")]
    pub hub_home: Option<PathBuf>,
    /// URL of a running loopback Hub (default `http://127.0.0.1:7742`).
    #[arg(long, global = true, value_name = "URL")]
    pub hub_url: Option<String>,
    /// Print compact JSON.
    #[arg(long, global = true)]
    pub json: bool,
}

macro_rules! value_enum_map {
    ($(#[$meta:meta])* pub enum $name:ident => $target:ty { $($var:ident),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
        pub enum $name { $($var),+ }
        impl From<$name> for $target {
            fn from(v: $name) -> Self {
                match v { $($name::$var => Self::$var),+ }
            }
        }
    };
}

value_enum_map! { pub enum RigourArg => Rigour { Tweak, Fast, Standard, Formal } }

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CheckMode {
    Fast,
    Full,
}

value_enum_map! { pub enum SandboxModeArg => SandboxMode { Enforced, Off } }
value_enum_map! { pub enum RoleArg => RoleId { Coordinator, SpecAuthor, Builder, Verifier } }
value_enum_map! { pub enum LensArg => VerifierLens { PlanReview, SpecReview, DiffReview, BlindJudge, TraceAudit } }
value_enum_map! { pub enum DriverArg => DriverKind { ClaudeCli, CodexCli, PiRpc, Acp } }

#[derive(Debug, Clone, Args)]
pub struct ReassignArgs {
    pub run: String,
    /// Reassign a whole role (mutually exclusive with `--lens` and `--member`).
    #[arg(long, value_enum, conflicts_with_all = ["lens", "member"])]
    pub role: Option<RoleArg>,
    /// Reassign a verifier lens (mutually exclusive with `--role` and `--member`).
    #[arg(long, value_enum, conflicts_with_all = ["role", "member"])]
    pub lens: Option<LensArg>,
    /// Reassign one named member, e.g. `judge-1-1` (mutually exclusive with `--role` and `--lens`).
    #[arg(long, conflicts_with_all = ["role", "lens"])]
    pub member: Option<String>,
    #[arg(long)]
    pub provider: String,
    #[arg(long)]
    pub model: String,
    #[arg(long, value_enum)]
    pub driver: Option<DriverArg>,
    /// Owner-only override of cross-family separation rules (recorded in council facts).
    #[arg(long)]
    pub override_family_rule: bool,
    #[arg(long)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Args)]
pub struct RunArgs {
    /// Repo path (registered on first use) or repo id.
    #[arg(long)]
    pub repo: String,
    /// Inline goal description (mutually exclusive with `--spec-file`).
    #[arg(
        long,
        conflicts_with = "spec_file",
        required_unless_present = "spec_file"
    )]
    pub goal: Option<String>,
    /// Path to a UTF-8 file containing the run's goal/spec (mutually exclusive with `--goal`).
    #[arg(
        long,
        visible_alias = "goal-file",
        value_name = "PATH",
        conflicts_with = "goal",
        required_unless_present = "goal"
    )]
    pub spec_file: Option<PathBuf>,
    #[arg(long)]
    pub title: Option<String>,
    #[arg(long, value_enum, default_value = "standard")]
    pub rigour: RigourArg,
    #[arg(long)]
    pub max_cost_usd: Option<f64>,
    /// Per-run model overrides as a JSON object (`default`, `roles`, `lenses`).
    #[arg(long, value_name = "JSON")]
    pub models_json: Option<String>,
    /// Opt in to the benchmark project check.
    #[arg(long)]
    pub benchmark: bool,
    /// Opt in to the visual QA project check.
    #[arg(long)]
    pub visual: bool,
    /// Override the verification-check sandbox (`enforced` or `off`; local CLI only).
    #[arg(long, value_enum)]
    pub verify_sandbox: Option<SandboxModeArg>,
    /// Waive owner-decision-only gates for this run (audited; local CLI only).
    #[arg(long, value_name = "REASON")]
    pub allow_override_reason: Option<String>,
    /// Wait until the run pauses or finishes.
    #[arg(long)]
    pub wait: bool,
}

#[derive(Debug, Clone, Subcommand)]
pub enum Command {
    /// Launch a run.
    Run(RunArgs),
    /// Show runs, or one run's snapshot.
    Status {
        /// Run id to inspect (positional shorthand for `--run <RUN>`).
        #[arg(value_name = "RUN_ID", conflicts_with = "run")]
        run_id: Option<String>,
        #[arg(long, conflicts_with = "run_id")]
        run: Option<String>,
        #[arg(long)]
        repo: Option<String>,
    },
    /// Wait until a run pauses or finishes.
    Wait {
        run: String,
    },
    /// List a run's steps (check runs, agent turns), or show one step's full record.
    Steps {
        run: String,
        /// Step id from the listing, e.g. `proof-3` or `turn-7`.
        step: Option<String>,
    },
    /// Re-run a recorded step (`proof-N` or `turn-N`) of an active or owner-paused run.
    Rerun {
        run: String,
        /// Step id from `steps`, e.g. `proof-3` or `turn-7`.
        step: String,
    },
    /// Reassign a role, verifier lens, or named member's model for the rest of the run.
    Reassign(ReassignArgs),
    Pause {
        run: String,
    },
    Resume {
        run: String,
    },
    Cancel {
        run: String,
    },
    /// Apply a completed run onto its base branch.
    Apply {
        run: String,
    },
    /// Post an owner message to a run's board.
    Steer {
        run: String,
        #[arg(long, default_value = "all")]
        channel: String,
        message: String,
    },
    #[command(subcommand)]
    Ticket(TicketCommand),
    #[command(subcommand)]
    Decisions(DecisionsCommand),
    /// Remove workspaces of finished runs (dry run unless `--prune`).
    Gc {
        #[arg(long)]
        prune: bool,
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        older_than_days: Option<u32>,
    },
    /// git, agent CLI, sandbox, declared PATH and optional repo baseline health.
    Doctor {
        /// Repo path or id whose jigs (and optional baseline) to check.
        #[arg(long)]
        repo: Option<String>,
        /// Run the repo's baseline full check on HEAD through the same definition as launch.
        #[arg(long)]
        baseline: bool,
    },
    /// Serve the Hub on 127.0.0.1.
    Hub {
        #[arg(long, default_value_t = swarm_app::desktop_support::DEFAULT_HUB_PORT)]
        port: u16,
    },
    /// Serve the Hub as MCP tools on stdio.
    HubMcp,
    /// stdio MCP bridge agent CLIs launch (internal).
    McpBridge,
    /// Push a completed run and open its PR.
    PrLand {
        run: String,
        #[arg(long)]
        draft: bool,
    },
    #[command(subcommand)]
    PrBabysit(BabysitCommand),
    #[command(subcommand)]
    Service(ServiceCommand),
    /// Run the repo's jigs and configured `[checks]` through the same check definition as the Hub.
    Check {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long, value_enum, default_value = "fast")]
        mode: CheckMode,
        /// Base commit/ref to compare against (default: head).
        #[arg(long)]
        base: Option<String>,
        /// Commit/ref to check (default: HEAD).
        #[arg(long)]
        head: Option<String>,
        /// Override the verification-check sandbox (`enforced` or `off`).
        #[arg(long, value_enum)]
        verify_sandbox: Option<SandboxModeArg>,
    },
    /// Run `evals/run_eval.py` with these arguments.
    Eval {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum TicketCommand {
    Retry { run: String, ticket: String },
    Cancel { run: String, ticket: String },
}

#[derive(Debug, Clone, Subcommand)]
pub enum DecisionsCommand {
    List {
        #[arg(long)]
        run: Option<String>,
    },
    Approve {
        run: String,
        card: String,
        /// Resolution choice (e.g. `Approve & Proceed` or `Revise Plan` for `plan_review` cards).
        #[arg(long)]
        choice: Option<String>,
        /// Optional resolution note (forwarded to `@coordinator` on `Revise Plan`).
        #[arg(long)]
        note: Option<String>,
        /// Budget pauses: the raised cost cap.
        #[arg(long)]
        max_cost_usd: Option<f64>,
        /// Budget pauses: the raised per-member turn cap.
        #[arg(long)]
        max_turns: Option<u32>,
        /// Environment-fault turn cards: new model provider (reassign & re-run).
        #[arg(long)]
        provider: Option<String>,
        /// Environment-fault turn cards: new model name (reassign & re-run).
        #[arg(long)]
        model: Option<String>,
        /// Environment-fault turn cards: optional driver for the new model.
        #[arg(long, value_enum)]
        driver: Option<DriverArg>,
        /// Environment-fault turn cards: optional explicit role target.
        #[arg(long, value_enum, conflicts_with_all = ["target_lens", "target_member"])]
        target_role: Option<RoleArg>,
        /// Environment-fault turn cards: optional explicit verifier lens target.
        #[arg(long, value_enum, conflicts_with_all = ["target_role", "target_member"])]
        target_lens: Option<LensArg>,
        /// Environment-fault turn cards: optional explicit member target.
        #[arg(long, conflicts_with_all = ["target_role", "target_lens"])]
        target_member: Option<String>,
        /// Owner-only override of cross-family rules when reassigning from a card.
        #[arg(long)]
        override_family_rule: bool,
        /// Environment-fault blind-judge cards: explicit judge to drop.
        #[arg(long)]
        drop_judge: Option<String>,
    },
    Reject {
        run: String,
        card: String,
        #[arg(long)]
        note: Option<String>,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum BabysitCommand {
    List {
        #[arg(long)]
        repo: Option<String>,
    },
    Start {
        #[arg(long)]
        repo: String,
        #[arg(long)]
        pr: u64,
        #[arg(long)]
        run: Option<String>,
        #[arg(long, default_value_t = swarm_app::DEFAULT_MAX_FIX_ROUNDS)]
        max_fix_rounds: u32,
    },
    Step {
        id: String,
    },
    Stop {
        id: String,
    },
    Restart {
        id: String,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum ServiceCommand {
    Install {
        #[arg(long, default_value_t = swarm_app::desktop_support::DEFAULT_HUB_PORT)]
        port: u16,
    },
    Uninstall,
    /// Restart; with `--port`, reinstall for that port.
    Restart {
        #[arg(long)]
        port: Option<u16>,
    },
    Status {
        #[arg(long, default_value_t = swarm_app::desktop_support::DEFAULT_HUB_PORT)]
        port: u16,
    },
}
