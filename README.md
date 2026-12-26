# swarm-runner

swarm-runner runs a team of AI coding agents on one of your git repositories and only hands
back work that passed its gates. You give it a goal and a rigour level. A coordinator agent
splits the goal into a ticket DAG, builders work in isolated worktrees, independent verifiers
audit plans, diffs or blind code exports, and every merge is checked before it lands on the
run's branch. Nothing touches your checkout until you `apply` the finished run or open a PR
from it.

This is **v2** (`2.0.0-alpha.1`), built around a single linear rigour dial and Batch Council
verification. It is alpha: the command line and Hub API may still change.

## How a run works

- **Isolated workspaces.** Each run gets its own `run-root` worktree and branch under
  `~/.swarm-runner/workspaces/`. Each builder gets its own ticket worktree, and every check
  (baseline, red-test, fast check, final checks) runs in a throwaway detached check worktree
  under `<run_dir>/checks` with its own per-worktree target directory so checks never dirty `run-root`
  or a builder tree. Your working copy is read only at launch, to fix the base commit.
- **2-stage grounded kickoff (`plan_gate` + `plan_review`).** At `standard` and `formal`,
  `@coordinator` first submits a `<= 16 KB` (`16,384` bytes compact JSON) base-verified
  `RunSpecBrief` via `submit_spec_brief` capturing `requirements`, `invariants`,
  `existing_patterns` (repo-relative paths verified on `base_sha`), and `non_goals`. Stage 2
  then proposes an enriched Diamond DAG where each ticket declares `covers_requirements`, 3–6
  `acceptance_scenarios`, `>= 2` `must_haves`, and optional `reference_files`, `wiring`, and
  `handoff_summary`. Before any verifier turn runs, mechanical `plan_gate` checks enforce full
  requirement coverage (no dropped or unknown IDs), `>= 3` `acceptance_scenarios` and `>= 2`
  `must_haves` per active ticket, `[planning].integration_paths` kept on a leaf ticket rather
  than split across parallel slices, zero overlap with `[planning].frozen_paths` or protected
  `[checks]` paths, and base-commit existence of `reference_files` (excluding paths owned by
  an upstream dependency). A read-only cross-family `plan_review` verifier then performs a
  6-point audit against the brief with at most one bounded revision pass and one bounded
  follow-up review pass; a 2nd blocking `revise` escalates to an owner-only `plan_review`
  decision card (`Approve & Proceed`, `Revise Plan` with optional `--note` forwarded to
  `@coordinator`, or reject / `Cancel Run`). `tweak` and `fast` skip Stage 1, brief validation,
  and `plan_review`.
- **Bounded handoffs and consumer-aware `diff_review`.** When a builder finishes
  (`submit_build`), its `summary` is persisted as `handoff_summary` (truncated to `<= 500`
  chars) and rendered alongside `wiring` (also `<= 500` chars) in direct downstream
  dependents' prompts. At `standard`, non-leaf tickets (tickets with non-cancelled downstream
  dependents) run a cross-family `diff_review` (`fast` and `formal` run it on every ticket;
  `tweak` skips it). On per-ticket `diff_review`, the prompt includes run-level invariants,
  `non_goals`, and — for non-leaf tickets — direct downstream consumers' `owned_paths`,
  `must_haves`, and `wiring` contracts (or run-level wiring contracts for leaf tickets), so
  public producer APIs whose callers live in downstream tickets are not rejected as dead code.
- **Zero-token `scenario_tests` and `wiring_check` gates.** Both checks spawn zero LLM turns.
  `scenario_tests` checks `submit_build` (and `submit_spec`) replies on disk, confirming every
  ticket `acceptance_scenario` maps to a real, non-hollow test symbol at word boundaries in a
  candidate file (including inline `#[cfg(test)]` modules). `wiring_check` scans `base..head`
  via read-only `git` across `.rs`, `.swift`, and `.ts`/`.tsx` for newly declared public
  symbols with zero external non-test references on `head`, attaching a `## Mechanical Wiring
  Audit` table for `diff_review` and `blind_judge` (excluding items in
  `RunSpecBrief.non_goals` and, on non-leaf tickets, symbols consumed by downstream dependent
  `owned_paths`).
- **Sequential speculative merge train.** A finished ticket is first merged into a detached
  `merge-tmp` worktree while the run's merge lock is held. The fast check (language jigs plus
  repo `[checks].fast`) runs on that candidate. Only a candidate that passes advances
  `run-root`, so `run-root` only ever holds checked merges. The full check (language jigs plus
  repo `[checks].full`) then runs on the final `run-root` head.
- **Split OS sandboxing (`sandbox.mode` vs `sandbox.verify`).** Agent turns run under macOS
  Seatbelt (`sandbox-exec`) or Linux Bubblewrap (`bwrap`) with `sandbox.mode = "enforced"` by
  default. A worker may write only to its own worktree and named caches; `<hub-home>/hub.db`,
  `hub.token`, `runs/`, MCP configs, other runs' workspaces, and your credentials (`~/.ssh`,
  `~/.config/gh`, `~/.aws`, `~/.gnupg` and similar) are unreadable during **agent turns**
  (`sandbox.mode = "enforced"`). Repo verification checks (`jigs` and `[checks]`) default to
  `sandbox.verify = "off"`, running local build/test commands with user privileges so host
  toolchains (`cargo`, `swift`, `xcodebuild`, SDK caches and `.git` base diffs) run without
  gate-override pauses; set `sandbox.verify = "enforced"` or pass `--verify-sandbox enforced`
  to confine verification checks too. Windows has no supported OS sandbox: set
  `sandbox.mode = "off"` in `~/.swarm-runner/config.toml` to run unsandboxed there. With
  `sandbox.mode = "enforced"`, a missing sandbox stops the run rather than falling back
  silently.
- **Baseline check before any agent turn.** Every run first executes the repo's full check on
  the untouched base commit using the same check definition as `swarm-runner check` and
  `doctor --baseline`. If a tool is missing or cannot start (`gate_id = "baseline_fault"`),
  or the base commit is already red (`gate_id = "baseline_red"`), the run pauses before
  spending tokens so you can fix the machine and re-run (`Fix & Re-run Baseline`), proceed
  with recorded known failures (`Proceed with Known Failures`, `baseline_red` only), or
  cancel. Built-in jigs write structured failure reports (with exact test-count parsing) into a
  per-check directory outside the worktree (`SWARM_CHECK_REPORT_DIR`, unset before running project
  code); a final failure is marked `inherited_from_baseline` only when its built-in jig report
  matches the baseline report exactly, while custom `[checks]` commands, missing/malformed reports,
  and truncated or `unparsed` stages fail closed as new. A check that deliberately hunts for and
  rewrites the report file can mislabel its own failure as inherited; the owner still sees the
  failure listed, and the blind council still reviews the change.
- **Cross-family blind council with file coverage.** At `standard` and `formal`, up to three
  blind judges from distinct healthy model families (3 judges when `>= 3` families are healthy,
  2 when `2` are healthy, or 1 fresh blind judge recorded as degraded when only `1` family is
  healthy) review a `.git`-free export of the finished tree against the goal, ticket
  `acceptance_scenarios`, passing check summaries, and unclipped per-file diffs in batches
  (generated/vendored files are named in the manifest, not pasted). Whole-diff reviewers
  (`blind_judge`, `diff_review`, `spec_review`) report `reviewed_files`; coverage counts only
  files from delivered batches (unshown claims are recorded in `ignored_unshown_claims` and
  do not count), missing files receive bounded follow-up turns, and an incomplete review never
  passes (`trace_audit` checks only the cited blocking findings and retries omissions
  twice after the final batch, then halts if any finding remains unresolved). `blind_judge` also checks **state-trap / reversibility** (no
  non-terminal open, pending, or requested state lacking a reachable UI action to cancel,
  withdraw, or replace it) and audits the `wiring_check` table against `RunSpecBrief.non_goals`.
- **Blind judge tools and recovery.** Judges can search the exported tree with
  `search_export` and `list_export_files`. Shell commands stay disabled. If ACP denies
  a tool and the turn ends without a reply, the runner names the denied tool and reminds
  the judge how to inspect the export. Denied tools, empty replies and malformed JSON
  share one corrective retry per judge batch. An accepted MCP submission counts even
  when the judge returns no text. A second failure opens a decision card.
- **Stage-2 forensic trace audit.** Every P0/P1 finding goes to an independent `trace_audit`
  verifier, which marks it `confirmed`, `duplicate`, `false_positive` or `out_of_scope`
  (pre-existing on the baseline). Each duplicate requires a structured `duplicate_of` finding ID
  that resolves to a confirmed finding in this round, including candidates shown from earlier
  batches. Chains resolve to the canonical ID in the audit note, and a P0 never collapses into a
  lesser finding. Missing or cyclic links, unconfirmed targets and prose-only duplicate claims
  require correction. Historical `false_positive` verdicts remain unchanged. Confirmed findings
  trigger up to 3 council fix rounds per run (attempts that fail to land count). The owner can
  lower that in `~/.swarm-runner/config.toml` via `budget.max_council_fix_rounds`, never raise it.
  Each fixer sees what earlier rounds fixed, and must simplify or replace a file that failed
  again. Related findings are repaired together and each group on its own, so a repair that hits
  a protected path does not hold back the others; what is left goes to the next review. A repair
  that fails twice for the same reason stops early with a decision card, and one that only a
  machine fault stopped lands later as it is, without using up a round. After the third round a
  run with only P1 findings left completes, but cannot be delivered (below). A confirmed P0
  still goes to you as a decision card, as does anything left over under a lower limit.
- **Rejected repairs are kept.** The commit of every council repair that does not land stays in
  your repository as `refs/swarm/rejected/<run>/<round>/<commit>`, and its reason is on the
  decision card and in the run's `repair_attempts`. `git show <ref>` shows it;
  `git switch -c <branch> <ref>` continues from it. Nothing deletes these refs:
  `git update-ref -d <ref>` removes one.
- **Approved locked-test changes.** Approving a `locked_spec_tests` override accepts exactly the
  file contents (or removals) its card lists, for the rest of that run. Council repairs and final
  checks then accept that state and reject any other change.
- **Finished is not deliverable.** A completed run with a confirmed P0/P1 finding still open is
  blocked (`delivery.state` in `status` and `wait`, a notice in the Hub): `apply`, `pr-land` and
  automatic PRs all refuse it, also when you waived the review. Only an auditor overturning the finding, or a clean
  review of changed code by judges who were shown it, clears it.
- **Decision cards.** When a run needs you (a `plan_review` escalation, spec dispute, budget
  cap, gate override, or findings that survived the council), it pauses with a decision card.
  Approve or reject it in the Hub or with `swarm-runner decisions`.

## Rigour dial

Rigour is one setting (`swarm_core::types::Rigour`) scaling from a single-builder tweak up to
Batch Council and formal verification:

| Rigour | Use it for | Guarantees |
| --- | --- | --- |
| `tweak` | small fixes | One builder in the isolated `run-root`. At most 8 changed files. Full jigs and repo `[checks].full` must pass. No per-ticket review, no council. |
| `fast` | well-defined features and bugfixes | Ticket DAG with a `diff_review` verifier on every ticket. Fast checks run on each merge candidate and full checks on the final `HEAD`. No plan gate, no locked specs, no council. |
| `standard` (default) | production work (**Batch Council**) | 2-stage grounded kickoff (`<= 16 KB` `RunSpecBrief` + enriched Diamond DAG) + mechanical `plan_gate` + cross-family `plan_review` (owner escalation card on a 2nd blocking revise) -> Parallel Builders (`handoff_summary`, zero-token `scenario_tests` / `wiring_check` gates, consumer-aware cross-family `diff_review` on non-leaf tickets) -> Merge Train (`fast` jigs + `[checks].fast`) -> Repo Checks (`full` jigs + `[checks].full`) -> up to 3-family Blind Council (including state-trap/reversibility check) + Stage-2 `trace_audit` (with `duplicate_of` deduplication) with up to 3 fix rounds. |
| `formal` | high-stakes changes | `standard`, plus Locked-Spec PDD (`@spec-author` writes failing red tests, `spec_review` approves and hash-locks them), per-ticket `diff_review` on every ticket, and mandatory TLA+/TLC model checking of `.swarm/formal/**/*.tla`. |

## Roles

There are four roles. Their prompts live in [`packs/roles/`](packs/roles).

| Role | Job |
| --- | --- |
| `coordinator` | Runs 2-stage grounded kickoff at `standard`/`formal`: submits a base-verified `<= 16 KB` `RunSpecBrief` (`submit_spec_brief`), then splits the goal into 1–16 tickets with `owned_paths`, `depends_on`, `covers_requirements`, `acceptance_scenarios`, `must_haves`, and optional `reference_files`, `wiring`, and `handoff_summary`. Wakes again only for a bounded plan revision or an exception. The Rust `WorkflowScheduler`, not the coordinator, drives every routine step. |
| `spec_author` | Writes one ticket's failing red tests (`formal` only). |
| `builder` | Implements one ticket (or council fix round) in its own worktree, inside its `owned_paths`, without editing locked tests. |
| `verifier` | Read-only reviewer with one lens: `plan_review` (6-point audit of the proposed Diamond DAG against `RunSpecBrief`), `spec_review` (are the red tests right?), `diff_review` (consumer-aware review of one ticket's diff and `wiring_check` table), `blind_judge` (council judge on the exported tree, including state-trap/reversibility and wiring checks) or `trace_audit` (Stage-2 check of judge findings with `duplicate_of` deduplication). |

Agents run through the Claude Code CLI, the Codex CLI, Pi (RPC mode) or any ACP agent.
`swarm-runner doctor` shows which ones are installed and healthy.

## Install and build

You need:

- Rust 1.88+ (edition 2024)
- `git` 2.38+ (the merge train uses `git merge-tree --write-tree`)
- at least one agent CLI, signed in. Every agent turn uses your own subscription or API
  credit.
- Node 22+, to build the web UI in `ui/`. A release build embeds `ui/dist` and fails without
  it (set `SWARM_ALLOW_EMPTY_UI=1` to ship only the built-in status page).
- Python 3.12+, only for `scripts/check_v2_limits.py` and `evals/run_eval.py`

```sh
git clone https://github.com/bristowbuilt/swarm-runner.git
cd swarm-runner
npm --prefix ui ci && npm --prefix ui run build
cargo build --release -p swarm-cli        # builds ./target/release/swarm-runner
./target/release/swarm-runner doctor --repo /path/to/your/repo
```

## CLI and loopback Hub

The Hub is the long-running service that owns runs. It listens only on loopback, by default
`http://127.0.0.1:7742`.

```sh
swarm-runner hub                                   # serve the Hub on 127.0.0.1:7742 (--port to change)
swarm-runner run --repo . --goal "Add CSV export to the report page" --rigour standard --wait
swarm-runner check --repo . --mode full --verify-sandbox off
swarm-runner status                                # all runs; --run <id> for one run's snapshot
swarm-runner decisions list --run <id>
swarm-runner decisions approve <run> <card> [--choice ..] [--note ..] [--max-cost-usd N] [--max-turns N]
swarm-runner steps <run> [<step>]                  # every step record, or one (proof-N, turn-N) in full
swarm-runner apply <run>                           # put the finished run onto its base branch
```

Most commands talk to a running Hub at `--hub-url` (default `http://127.0.0.1:7742`) that
has the same Hub home open. If no such Hub answers, the command opens the Hub home
(`--hub-home`, default `~/.swarm-runner`) in-process, runs, and shuts it down cleanly. An
explicit `--hub-url` that does not answer is an error, never a silent in-process fallback.

In-process, a run's loop lives only as long as the command. So read-only commands (`status`,
`decisions list`, `doctor` and the like) never resume unfinished runs, and `run`, `resume`,
`ticket retry|cancel` and `decisions approve|reject` wait until the run pauses or finishes.
`run --allow-override-reason <reason>` and `run --verify-sandbox <enforced|off>` always run
in-process and are rejected over `--hub-url`. Only one process can hold a Hub home: it takes
an OS lock on `hub.lock`. `swarm-runner hub` exits cleanly with status 0 when a Hub already
serves its home on that port, and stops cleanly on Ctrl-C or `SIGTERM`. Add `--json` to any
command for compact JSON output.

While a Hub home is open, the Hub keeps a random bearer token in `<hub-home>/hub.token`
(mode `0600`). Every `/api/*` call and the `/ws` event stream need it. The CLI and desktop
app read it themselves. `swarm-runner hub` prints a sign-in link,
`http://127.0.0.1:7742/auth?token=…`, which sets an `HttpOnly` session cookie for the web UI.
The UI also asks for the token if the cookie is missing.

| Command | What it does |
| --- | --- |
| `run --repo <path\|id> --goal <text>` | Launches a run. Options: `--title`, `--rigour tweak\|fast\|standard\|formal`, `--max-cost-usd`, `--models-json <JSON>` (`default`, `roles`, `lenses`), `--benchmark`, `--visual`, `--verify-sandbox enforced\|off`, `--allow-override-reason <reason>`, `--wait`. A new repo path is registered on first use. |
| `status [--run <id>] [--repo <id>]` | Lists runs, or shows one run's snapshot. |
| `wait <run>` | Waits for an existing run to settle (paused or finished) and prints `{ run_id, state, delivery, max_cost_usd }`. |
| `pause <run>` / `resume <run>` / `cancel <run>` | Controls a run. |
| `apply <run>` | Applies a completed run onto its base branch, unless confirmed P0/P1 findings are open. |
| `steer <run> [--channel all] <message>` | Posts an owner message to the run's board. |
| `ticket retry\|cancel <run> <ticket>` | Retries or cancels one ticket. |
| `decisions list\|approve\|reject` | Resolves decision cards. `plan_review` cards offer `Approve & Proceed`, `Revise Plan` (forwarding `--note` to `@coordinator`), or `Cancel Run` (via `reject`). Environment-fault cards also accept `--choice waive` (per-check gates `project_check:<id>`, `full_check_on_head`, `locked_spec_tests`), `--choice reassign --provider P --model M [--driver <d>] [--target-role R\|--target-lens L\|--target-member M] [--override-family-rule]`, or `--choice proceed_without_judge [--drop-judge J]`; halt cards open as `environment_fault` (`gate_id = "run_halted"`, `Approve & Resume`) with no re-runs. Incomplete-coverage `council_escalation` cards accept `Re-run Judge`, `Reassign & Re-run`, `Proceed Without Judge`, or `Waive Blind Council`; surviving-findings `council_escalation` cards accept `Grant One More Fix Round` (up to the owner cap of 10), `Re-run Judges`, or `Waive Blind Council`. Baseline cards (`baseline_red` / `baseline_fault`) accept re-running or cancel, and `baseline_red` also accepts `Proceed with Known Failures` (never `waive`/`reassign`/`proceed_without_judge`). Approving with `Cancel Run` is rejected (use `reject`). |
| `steps <run> [<step>]` | Lists a run's step records (check runs `proof-N`, agent turns `turn-N`) and active models/adjustments without bulky text, or shows one step in full (including `env_keys`, `inherited_from_baseline`, `error_message` and `review_coverage` with `ignored_unshown_claims`). A decision card names the step it is about. |
| `rerun <run> <step>` | Re-runs one recorded step (`proof-N` or `turn-N`, including baseline and per-kind final checks) using the same scheduler gate as environment-fault cards. Refused while any decision card is open, when conflicting work is in flight, or when state has moved on. |
| `reassign <run> (--role <role>\|--lens <lens>\|--member <name>) --provider <p> --model <m>` | Reassigns a role, verifier lens (`plan_review\|spec_review\|diff_review\|blind_judge\|trace_audit`), or named member's model for the rest of the run (`--role`, `--lens`, and `--member` are mutually exclusive; survives Hub restart). Options: `--driver <claude_cli\|codex_cli\|pi_rpc\|acp>`, `--override-family-rule` (owner-only override of cross-family rules), `--reason <text>`. |
| `hub [--port 7742]` | Serves the Hub on `127.0.0.1` and prints the `/auth?token=` sign-in link. Set `SWARM_UI_DIST_DIR` to serve a built `ui/dist` instead of the embedded UI. |
| `hub-mcp` | Serves the Hub as MCP tools on stdio, for an agent to drive. |
| `mcp-bridge` | Internal. The stdio MCP bridge that agent CLIs launch during a run. |
| `pr-land <run> [--draft]` | Pushes a completed run and opens its PR (run goal body bounded to 1,500 chars). When GitHub PRs are enabled for a repo, automatic landing (`auto_land_pr`) and automatic babysitting (`auto_babysit_pr`) are independent opt-in per-repo toggles (both default `false`). |
| `pr-babysit list\|start\|step\|stop\|restart` | Watches a PR's CI and review threads and pushes bounded fix rounds. Never merges. |
| `gc [--prune] [--repo <id>] [--older-than-days N]` | Removes workspaces of finished runs. Without `--prune` it only lists what it would remove. |
| `doctor [--repo <path\|id>] [--baseline]` | Checks git, the agent CLIs, the sandbox, the declared `PATH`, the repo's jigs, and (with `--baseline`) runs the repo's baseline full check on committed `HEAD` in a clean detached worktree under the declared environment. |
| `service install\|uninstall\|restart\|status` | Manages the Hub as a macOS `launchd` login service. |
| `check --repo <path> [--mode fast\|full] [--base <ref>] [--head <ref>] [--verify-sandbox enforced\|off]` | Runs the repo's jigs and configured `[checks]` using the exact Hub check definition (against `HEAD` or an explicit `--base`..`--head` range). |
| `eval <args>` | Runs `python3 -B evals/run_eval.py <args>`. |

### Repo configuration (`.swarm.toml`)

Owner defaults live in `~/.swarm-runner/config.toml`, and a repository can commit a
`.swarm.toml` read from the run's immutable base commit (`<base_sha>:.swarm.toml`):

```toml
[project]
name = "my-app"
rigour = "standard"
# jigs = ["rust", "swift"]   # auto-detected from repo markers (including ios/) when omitted

[planning]
integration_paths = ["ios/App/**", "ios/*.xcodeproj/**"]
frozen_paths = ["docs/adr/**"]
notes = "Split Rust and Swift feature slices across parallel builders; reserve ios/App/** and Xcode project regeneration for the final integration seam ticket."

[checks]
fast = [["python3", "-B", "scripts/verify_contract.py", "--base", "{base_sha}"]]
full = [["python3", "-B", "scripts/verify_contract.py", "--base", "{base_sha}"]]

[sandbox]
mode = "enforced"            # agent turns (default: "enforced")
# verify = "enforced"        # verification checks (default: "off"; overridable via --verify-sandbox)

[budget]
max_cost_usd = 15.0
max_turns_per_worker = 40
max_concurrent_agent_turns = 8
max_concurrent_build_jobs = 4

[ratchet]
exclude_dirs = ["target", ".git"]
max_file_lines = 800         # built-in default

[models.roles.builder]
driver = "claude_cli"
provider = "anthropic"
model = "claude-sonnet-4-5"
```

| Section | Keys & behavior |
| --- | --- |
| `[project]` | `name`, `rigour` (`tweak` \| `fast` \| `standard` \| `formal`), `jigs` (overrides marker auto-detection). |
| `[planning]` | `integration_paths` (glob list injected into `@coordinator` kickoff and `plan_review`, enforced by `plan_gate` so entries stay on a leaf ticket rather than split across parallel slices), `frozen_paths` (non-blank repo-relative paths enforced by `plan_gate` — no ticket's `owned_paths` may overlap them; also injected into `@coordinator` kickoff and `plan_review`), and `notes` (injected alongside them into `@coordinator` kickoff and `plan_review`). |
| `[checks]` | `fast` and `full` argv arrays (`Vec<Vec<String>>`), spawned directly without a shell after language jigs. Exact `"{base_sha}"` tokens are replaced with the run's base commit SHA. |
| `[sandbox]` | `mode` for agent turns (default `"enforced"`) and `verify` for mechanical checks (default `"off"`). `extra_writable_caches` is owner-only (`~/.swarm-runner/config.toml`). |
| `[budget]` | `max_cost_usd`, `max_turns_per_worker`, `max_concurrent_agent_turns`, `max_concurrent_build_jobs`, plus owner-only `max_council_fix_rounds` (`<= 3`, the default at `standard` and `formal`) and owner-only turn limits in minutes: `turn_timeout_minutes` (default 45, starts after the concurrency limiter grants a slot), `judge_turn_timeout_minutes` (default 15) and `turn_inactivity_minutes` (default 15, `0` turns it off). Agent output, Hub MCP calls, and in-flight tool calls all count as activity. A turn the machine or provider broke does not count against `max_turns_per_worker`. |
| `[env]` | Owner-only (`~/.swarm-runner/config.toml`). Every sandboxed process starts with `env_clear()` plus a narrow base allowlist and explicit `PATH`; `[env].path` prepends extra directories and `[env].passthrough` forwards named host variables into checks and agent turns. Check step records store variable names (`env_keys`), never values. |
| `[review]` | Owner-only (`~/.swarm-runner/config.toml`). `generated_patterns` (glob list, unioned with built-in lockfile/snapshot/codegen patterns and base-commit `.gitattributes` `linguist-generated`) marking generated or vendored files that appear in the review manifest without line-by-line diff pasting or `reviewed_files` enforcement. Config files that govern the run (`.swarm.toml`, `.gitattributes`, `.swarm/**`) are always hand-written. |
| `[ratchet]` | `exclude_dirs` (unioned across layers) and `max_file_lines` (default `800`). The engine rejects repo values of zero or above the owner’s global cap, which defaults to 800. |
| `[models]` | `default`, `roles.<coordinator\|spec_author\|builder\|verifier>`, and `lenses.<plan_review\|spec_review\|diff_review\|blind_judge\|trace_audit>` (`driver`, `provider`, `model`; custom `command` argv, including `models.lenses.*.command`, is owner-only). `auto_failover = true` (owner-only, default off) lets a member move to another configured model when its model hits quota or cannot start; off, the run pauses on a card. |

#### Recommended multi-family standard routing profile

See [`models.example.toml`](models.example.toml) for a ready-to-copy `~/.swarm-runner/config.toml`
profile that keeps reviewing lenses independent of authoring:

- `acp` / `antigravity`: `gemini-4-neon-medium` for `default` (`coordinator`, `spec_author`, `builder`) and `gemini-4-neon-medium` for the Gemini `blind_judge` council slot.
- `pi_rpc` / `deepseek`: `deepseek/deepseek-flash` for `verifier` (`plan_review`, `spec_review`, `diff_review`) and the DeepSeek `blind_judge` council slot.
- `claude_cli` / `anthropic`: `opus` for `trace_audit` and the Claude `blind_judge` council slot.

`codex_cli` (`openai` / `gpt-6.2-sol`) can serve every role and lens. On macOS and Linux each
Codex turn runs in a throwaway `CODEX_HOME` that shares only your login and session store. Your
`~/.codex/config.toml`, plugins, hooks and ChatGPT connectors are ignored; pass `-c` overrides
through an owner-only `command` if you need them. Blind Codex turns run with no shell. If `codex`
is not on your login `PATH`, add its folder to `[env].path`.

Equivalent per-run `--models-json` override (matches `RunModelsConfig`: `default`, `roles`, `lenses`):

```sh
swarm-runner run --repo . --goal "..." --rigour standard \
  --models-json '{"default":{"driver":"acp","provider":"antigravity","model":"gemini-4-neon-medium"},"roles":{"verifier":{"driver":"pi_rpc","provider":"deepseek","model":"deepseek/deepseek-flash"}},"lenses":{"blind_judge":{"driver":"acp","provider":"antigravity","model":"gemini-4-neon-medium"},"trace_audit":{"driver":"claude_cli","provider":"anthropic","model":"opus"}}}'
```

Built-in jigs (`rust`, `typescript`, `go`, `python`, `swift`, `openapi`, `sql-migrations`) live in
[`packs/jigs/`](packs/jigs) and are compiled into the binary. A repo can add or override jigs
in `.swarm/jigs/<id>/check`. Repo jigs (`.swarm/jigs/`), `.swarm/rules/*.md` and `.swarm.toml`
are always read from `<base_sha>`, script files directly referenced in `[checks]` argv at
`<base_sha>` are fenced against builder edits, and project source, test and manifest files
executed in the worktree are audited by the Blind Council.

## Security and trust boundaries

- **The repo config can only tighten.** `.swarm.toml` ships with the code under review, so
  it is untrusted. It cannot set `sandbox.mode = "off"`, weaken an owner's
  `sandbox.verify = "enforced"` to `"off"`, add `sandbox.extra_writable_caches`, set `[env]`
  (`env.path` or `env.passthrough`), set `review.generated_patterns`, set
  `budget.max_council_fix_rounds` or a turn time limit,
  set `models.*.command` argv (including `models.lenses.*.command`) or `models.auto_failover`, lower `project.rigour`, or
  raise any budget or ratchet cap above defaults + `~/.swarm-runner/config.toml`. Unknown
  fields are rejected (`deny_unknown_fields`).
- **`swarm-core` is pure.** The domain model, scheduler, gates and council state machine
  depend only on `serde` and `thiserror`. They import no `std::fs`, `process`, `net`, `env`,
  `thread`, `io`, `os` or `time`. `scripts/check_v2_limits.py` enforces this.
- **The Hub is loopback only and needs its token.** It binds `127.0.0.1` and returns 403 to
  any request whose `Host` is not loopback or whose `Origin` is not exactly the Hub's own
  `http://` origin. This blocks DNS rebinding, other local ports, and cross-site forms and
  WebSockets. `/api/*` and `/ws` also return 401 without the `hub.token` bearer token or
  session cookie, and UI pages refuse to be framed.
- **Agents cannot resolve owner cards, reject any card, bypass owner pauses, or mutate state outside a live run.** Through `hub-mcp` and HTTP
  requests carrying `X-Swarm-Actor: agent` (matched case-insensitively; only `owner` and `agent`
  are accepted — unknown values, including internal actors such as `coordinator`, return 400;
  missing defaults to `owner` for the UI and CLI; self-declared body actors are ignored), every
  mutating control event carries its actor and is authorised atomically inside the scheduler, and
  every operation outside a live run is guarded by one app-layer rule (`AppService`). An open
  decision card is the owner's to answer: an agent can **never reject any card** (cancelling the
  run), can never approve a `gate_override`, `plan_review`, `council_escalation`, `environment_fault` (including
  `run_halted`, `baseline_fault`, and `baseline_red`), cost-cap `budget_pause` (`gate_id: "budget_cost_cap"` or legacy
  untagged), or a turn-cap card that has reached the agent turn ceiling or has no recorded
  initial turn cap, and can never raise `max_cost_usd`, launch a run with a `max_cost_usd` above
  (or removing) the owner's configured ceiling, waive a check, override a cross-family model rule,
  proceed without a blind judge, proceed past a red baseline, lift an explicit owner pause
  (`resume_run`), discard council findings or an active council round via `rerun_step`, or call
  `pause_run`, `steer_run`, `rerun_step`, `reassign_model`, `retry_ticket`, `cancel_ticket`, or
  `cancel_run` while any decision card or owner pause is active. An agent may pause only an
  unpaused run (recorded as `agent_requested`, which either the agent or owner may lift, never
  overwriting a card or recording an `owner_requested` pause), and agent `steer_run` messages are
  stamped `@agent:` rather than `@owner:`. The single exception for cards is **approving** (never
  rejecting) a per-worker turn-cap `budget_pause` (`gate_id: "budget_turn_cap"`, when the run has
  a recorded initial cap, `max_cost_usd` has not also tripped, and no explicit owner pause is
  active) up to a hard ceiling of `3x` the run's initial `max_turns_per_worker` (repeated raises
  cannot ratchet the base; at the ceiling the card becomes owner-only). If a budget card carries
  both causes, the cost-cap rule wins (owner-only) and approving must lift both tripped caps.
  Approving any card that offers more than one approve choice requires naming the choice
  explicitly, and entering a terminal run state (`completed` or `cancelled`) supersedes any
  remaining pending cards. Work from the Hub's own in-run roles already in flight when a pause
  begins (including `@coordinator`'s exception `retry_ticket` / `cancel_ticket` replies, tagged
  internally by the engine) is kept and its follow-up actions are held until resume.

  | Hub operation (`hub-mcp` / HTTP) | Agent (`hub-mcp` / `X-Swarm-Actor: agent`) | Owner (UI / local CLI) | Enforced in |
  | --- | --- | --- | --- |
  | Read-only (`list_repos`, `list_runs`, `run_snapshot`, `inspect_steps`, `list_decisions`, `list_pr_babysitters`, `/health`, `/ws`) and `doctor` | Allowed | Allowed | Read-only / diagnostic |
  | `launch_run` (`POST /api/runs`) | Allowed (inherits owner `max_cost_usd`; may only tighten) | Allowed | `EngineManager::launch_run_as_actor` |
  | In-run controls (`pause_run`, `resume_run`, `cancel_run`, `steer_run`, `rerun_step`, `reassign_model`, `retry_ticket`, `cancel_ticket`) | Allowed only while no card or owner pause is active (`resume_run` only lifts `agent_requested`; `rerun_step` cannot discard council findings/rounds; `reassign_model` cannot override cross-family rules) | Allowed | `WorkflowScheduler::advance` |
  | `resolve_decision` (`POST /api/runs/{id}/decisions/{card_id}/resolve`) | **Approve only** on `budget_turn_cap` below `3x` recorded initial cap (no cost trip, no owner pause); **never reject**; all other cards refused | Allowed (multi-choice cards require explicit `choice`) | `WorkflowScheduler::advance` |
  | Outside-live-run mutations (`register_repo`, `PATCH`/`DELETE /api/repos/{id}`, `apply_run`, `land_pr`, `start`/`step`/`stop`/`restart_pr_babysitter`, `gc_workspaces`) | **Refused (owner-only)** | Allowed | `AppService` (`require_owner_outside_live_run`) |

  **Trust boundary note:** the Hub uses one bearer token (`hub.token`), so an unsandboxed process
  running as your OS user (which can read `hub.token` or run the CLI directly) is the owner as
  far as the Hub can tell; the agent authority rule binds agents that reach the Hub through
  `hub-mcp`, which is how in-run and handler agents are connected. Answer owner cards in the Hub
  UI or with the local `swarm-runner decisions approve|reject`.
- **Local-CLI overrides never cross HTTP.** `run --allow-override-reason <reason>` (audited in
  `run.db` as `cli_override_reason`) and `run --verify-sandbox <enforced|off>` always run
  in-process. The HTTP API, `hub-mcp` and agents cannot set them.
- **Budgets fail closed and report coverage honestly.** `max_cost_usd` has no default; when
  unset, launch output (`cost_ceiling_note`) and `run_snapshot` / `status` (`budget_notice`)
  state plainly that no dollar ceiling is in force. Both `max_cost_usd` and
  `max_turns_per_worker` follow one rule: crossing either cap at any time — paused or not, and
  before any held work is released — opens (or refreshes/upgrades) a `budget_pause` card before
  any further turn is dispatched, and a non-finite measured spend under a cost cap never counts
  as under budget. Because some subscription/ACP/Codex drivers report tokens without dollar cost
  (`cost_usd: null`), `run_snapshot` (`unreported_cost_turns` and `budget_notice`) and cost-cap
  cards state how many turns reported no cost so you know the dollar figure is a floor, not total
  spend; agent turn-cap autonomy is bounded independently by the `3x` initial-turn-cap ceiling
  (and legacy runs with no recorded initial cap fail closed to owner-only).

## Architecture

| Path | Contents |
| --- | --- |
| `crates/swarm-core` | Pure domain model: rigour, roles, tickets, specs, gates, `WorkflowScheduler`, blind council state machine, config merge. |
| `crates/swarm-store` | SQLite WAL persistence: `hub.db` (repos, runs, decision cards, PR babysitters) and `runs/<id>/run.db` (the run's truth). Pre-release run databases are not upgraded across schema versions; delete an older run's directory if `RunStore::open` reports a schema mismatch. |
| `crates/swarm-sandbox` | Seatbelt and Bubblewrap sandboxing and process management. |
| `crates/swarm-git` | Run-root and ticket worktrees, the speculative merge train, blind exports, tree-OID hashing and landing. |
| `crates/swarm-drivers` | Sandboxed agent drivers (Claude CLI, Codex CLI, Pi RPC, ACP), warm worker pools, session cost deduplication and turn limits. |
| `crates/swarm-checks` | Jigs run from the base commit, configured `[checks]` argv runner with `{base_sha}` substitution, cached checks, red-test and locked-spec runners, and project checks. |
| `crates/swarm-engine` | Run runtime: drives the scheduler, cross-family `plan_review` gate, agent turns, merges and councils. |
| `crates/swarm-github` | PR landing and the bounded PR babysitter. |
| `crates/swarm-app` | `AppService` facade, loopback HTTP/WebSocket Hub, Hub client, `hub-mcp` server, `launchd` service. |
| `crates/swarm-cli` | The `swarm-runner` binary. |
| `ui/` | React + Vite single-page app for the Hub. |
| `desktop/` | Tauri v2 desktop shell for the Hub (a separate Cargo workspace). |
| `packs/roles/` | The four role prompts. |
| `packs/jigs/` | Per-language check scripts. |
| `evals/` | Golden eval suite and multi-language live smoke runner (see below). |

## Development

This repository sets `max_file_lines = 500` in `.swarm.toml`. The local check script independently enforces a 500-line cap on Rust and TypeScript files under `crates/` and `ui/src/`.

Run these before sending a change:

```sh
python3 -B scripts/check_v2_limits.py                 # repo-local 500-line cap, swarm-core purity, test-name hygiene
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
(cd desktop && cargo fmt --all -- --check && cargo clippy --all-targets -- -D warnings && cargo test)
(cd ui && npm ci && npm run build)                    # type-check and build the SPA
python3 -B evals/run_eval.py --verify-fixtures --json # $0 eval & live-smoke fixture check
```

## Evaluations

[`evals/`](evals/README.md) holds four pinned golden benchmark cases plus the multi-language
live Batch Council smoke fixture. Each case is graded by an external hidden grader that is
never copied into the agent's workspace:

| Case | Tests |
| --- | --- |
| `e1` | A spec-authority trap. |
| `c1` | Blind-council recall on a seeded diff. |
| `f1` | A two-file Rust token-bucket feature. |
| `f2` | A Python job-queue concurrency bugfix. |
| `s1` | Multi-language (Rust + SwiftPM + XcodeGen + `.swarm.toml` `[planning]`/`[checks]`) live Batch Council smoke fixture (`evals/cases/s1-live-smoke-multilang/`). |

- `python3 -B evals/run_eval.py --verify-fixtures --json` is a deterministic `$0` check that
  makes no LLM calls and verifies every fixture, control, XcodeGen `project.pbxproj` jig check
  and SQLite telemetry reader.
- `python3 -B evals/run_eval.py --smoke-live --json` runs an end-to-end live `standard` Batch
  Council smoke test on `s1-live-smoke-multilang` and verifies `plan_review`, zero decision
  cards, blind council pass, Claude session cost deduplication, untouched `main`, and hidden
  Rust + Swift grading.
- Live benchmark trials remain opt-in via `--case e1|f1|f2|s1|all --binary <swarm-runner>`.

## Licence

MIT. See [`LICENSE`](LICENSE).

See [Scoped Hub MCP](docs/execution-v1.md) for experimental session isolation and replay.
