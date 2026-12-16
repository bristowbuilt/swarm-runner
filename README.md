# swarm-runner

swarm-runner runs a team of AI coding agents on one of your git repositories and only hands
back work that passed its gates. You give it a goal and a rigour level. A coordinator agent
splits the goal into tickets. Spec authors and builders work in their own isolated worktrees,
independent verifiers review them, and every merge is checked before it lands on the run's
branch. Nothing touches your checkout until you `apply` the finished run or open a PR from it.

This is **v2** (`2.0.0-alpha.1`), a rewrite on a single linear rigour dial. It is alpha: the
command line and Hub API may still change.

## How a run works

- **Isolated workspaces.** Each run gets its own `run-root` worktree and branch under
  `~/.swarm-runner/workspaces/`. Each builder gets its own ticket worktree. Your working copy
  is read only at launch, to fix the base commit.
- **Sequential speculative merge train.** A finished ticket is first merged into a detached
  `merge-tmp` worktree while the run's merge lock is held. The fast check runs on that
  candidate. Only a candidate that passes advances `run-root`, so `run-root` only ever holds
  checked merges. The full check then runs on the final `run-root` head.
- **OS sandboxing.** Agent turns and checks run under macOS Seatbelt (`sandbox-exec`) or
  Linux Bubblewrap (`bwrap`). A worker may write only to its own worktree and a few named
  caches. The Hub's own `hub.db`, `hub.token`, `runs/` and MCP configs, other runs'
  workspaces, and your credentials (`~/.ssh`, `~/.config/gh`, `~/.aws`, `~/.gnupg` and
  similar) are unreadable to agents. Windows has no supported sandbox: set
  `sandbox.mode = "off"` in `~/.swarm-runner/config.toml` to run there, knowing agents then
  run unsandboxed. With
  `sandbox.mode = "enforced"` (the default), a missing sandbox stops the run. It never falls
  back to running unsandboxed.
- **Cross-family blind council.** At `standard` and `formal`, two blind judges from
  different model families (for example Claude and OpenAI) review the finished run. They see
  only an exported tree, not the swarm's discussion. If only one family is healthy, the
  council drops to one fresh blind judge and records that it was degraded.
- **Stage-2 forensic trace audit.** Every P0/P1 finding goes to a `trace_audit` verifier. It
  marks each one `confirmed`, `false_positive` or `out_of_scope`. Only confirmed findings
  trigger a fix round (default: 1). Findings that survive that round go to you as a decision
  card.
- **Decision cards.** When a run needs you (a spec dispute, a budget cap, findings that
  survived the council), it pauses with a decision card. Approve or reject it in the Hub or
  with `swarm-runner decisions`.

## Rigour dial

Rigour is one linear setting (`swarm_core::types::Rigour`). Each level includes every gate
of the levels before it.

| Rigour | Use it for | Guarantees |
| --- | --- | --- |
| `tweak` | small fixes | One builder in the isolated `run-root`. At most 8 changed files. The full check must pass. No per-ticket review, no council. |
| `fast` | well-defined features and bugfixes | Ticket DAG with a `diff_review` verifier on every ticket. The fast check runs on each merge candidate and the full check on the final `HEAD`. No locked specs, no council. |
| `standard` (default) | production work | `fast`, plus spec-driven development: a `spec_author` writes failing tests, a `spec_review` verifier approves them, the tests must fail first (red), and they are then locked so builders cannot edit them. Plus the two-judge blind council and the Stage-2 trace audit. |
| `formal` | high-stakes changes | `standard`, plus a mandatory TLA+/TLC model check of `.swarm/formal/**/*.tla`. |

## Roles

There are exactly four roles. Their prompts are in [`packs/roles/`](packs/roles).

| Role | Job |
| --- | --- |
| `coordinator` | Splits the goal into 1–16 tickets with owned paths and dependencies. Wakes again only for exceptions. The Rust `WorkflowScheduler`, not the coordinator, drives every routine step. |
| `spec_author` | Writes one ticket's failing tests (`standard` and `formal` only). |
| `builder` | Implements one ticket in its own worktree, inside its `owned_paths`, without editing locked tests. |
| `verifier` | Read-only reviewer with one lens: `spec_review` (are the tests right?), `diff_review` (is the ticket's diff right?), `blind_judge` (council judge on the exported tree) or `trace_audit` (Stage-2 check of judge findings). |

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
swarm-runner status                                # all runs; --run <id> for one run's snapshot
swarm-runner decisions list --run <id>
swarm-runner decisions approve <run> <card> [--choice ..] [--note ..] [--max-cost-usd N] [--max-turns N]
swarm-runner apply <run>                           # put the finished run onto its base branch
```

Most commands talk to a running Hub at `--hub-url` (default `http://127.0.0.1:7742`) that
has the same Hub home open. If no such Hub answers, the command opens the Hub home
(`--hub-home`, default `~/.swarm-runner`) in-process, runs, and shuts it down cleanly. An
explicit `--hub-url` that does not answer is an error, never a silent in-process fallback.

In-process, a run's loop lives only as long as the command. So read-only commands (`status`,
`decisions list`, `doctor` and the like) never resume unfinished runs, and `run`, `resume`,
`ticket retry|cancel` and `decisions approve|reject` wait until the run pauses or finishes.
Only one process can hold a Hub home: it takes an OS lock on `hub.lock`. `swarm-runner hub`
exits cleanly with status 0 when a Hub already serves its home on that port, and stops
cleanly on Ctrl-C or `SIGTERM`. Add `--json` to any command for compact JSON output.

While a Hub home is open, the Hub keeps a random bearer token in `<hub-home>/hub.token`
(mode `0600`). Every `/api/*` call and the `/ws` event stream need it. The CLI and desktop
app read it themselves. `swarm-runner hub` prints a sign-in link,
`http://127.0.0.1:7742/auth?token=…`, which sets an `HttpOnly` session cookie for the web UI.
The UI also asks for the token if the cookie is missing.

| Command | What it does |
| --- | --- |
| `run --repo <path\|id> --goal <text>` | Launches a run. Options: `--title`, `--rigour tweak\|fast\|standard\|formal`, `--max-cost-usd`, `--benchmark`, `--visual`, `--wait`. A new repo path is registered on first use. |
| `status [--run <id>] [--repo <id>]` | Lists runs, or shows one run's snapshot. |
| `pause <run>` / `resume <run>` / `cancel <run>` | Controls a run. |
| `apply <run>` | Applies a completed run onto its base branch. |
| `steer <run> [--channel all] <message>` | Posts an owner message to the run's board. |
| `ticket retry\|cancel <run> <ticket>` | Retries or cancels one ticket. |
| `decisions list\|approve\|reject` | Resolves decision cards. |
| `hub [--port 7742]` | Serves the Hub on `127.0.0.1` and prints the `/auth?token=` sign-in link. Set `SWARM_UI_DIST_DIR` to serve a built `ui/dist` instead of the embedded UI. |
| `hub-mcp` | Serves the Hub as MCP tools on stdio, for an agent to drive. |
| `mcp-bridge` | Internal. The stdio MCP bridge that agent CLIs launch during a run. |
| `pr-land <run> [--draft]` | Pushes a completed run and opens its PR. |
| `pr-babysit list\|start\|step\|stop\|restart` | Watches a PR's CI and review threads and pushes bounded fix rounds. Never merges. |
| `gc [--prune] [--repo <id>] [--older-than-days N]` | Removes workspaces of finished runs. Without `--prune` it only lists what it would remove. |
| `doctor [--repo <path\|id>]` | Checks git, the agent CLIs, the sandbox and the repo's jigs. |
| `service install\|uninstall\|restart\|status` | Manages the Hub as a macOS `launchd` login service. |
| `check --repo <path> [--mode fast\|full]` | Runs the repo's jigs (language checks) on `HEAD`. |
| `eval <args>` | Runs `python3 -B evals/run_eval.py <args>`. |

### Repo configuration

A repository can carry a `.swarm.toml`, for example:

```toml
[project]
rigour = "standard"
jigs = ["rust"]          # detected from the repo when omitted

[budget]
max_turns_per_worker = 40
```

Owner settings live in `~/.swarm-runner/config.toml`. Built-in jigs (`rust`, `python`,
`typescript`, `swift`, `sql-migrations`, `openapi`) are in [`packs/jigs/`](packs/jigs) and
compiled into the binary. A repo can add its own in `.swarm/jigs/<id>/check`. Repo jigs and
`.swarm.toml` are read from the run's base commit, so a run cannot change the checks it is
judged by.

## Security and trust boundaries

- **The repo config can only tighten.** `.swarm.toml` ships with the code under review, so
  it is untrusted. It cannot set `sandbox.mode = "off"`, add writable caches, set driver
  `command` argv, lower rigour, or raise any budget or ratchet cap above the defaults and
  your `~/.swarm-runner/config.toml`. Any of these fails the launch.
- **`swarm-core` is pure.** The domain model, scheduler, gates and council state machine
  depend only on `serde` and `thiserror`. They import no `std::fs`, `process`, `net`, `env`,
  `thread`, `io`, `os` or `time`. `scripts/check_v2_limits.py` enforces this.
- **The Hub is loopback only and needs its token.** It binds `127.0.0.1` and returns 403 to
  any request whose `Host` is not loopback or whose `Origin` is not exactly the Hub's own
  `http://` origin. This blocks DNS rebinding, other local ports, and cross-site forms and
  WebSockets. `/api/*` and `/ws` also return 401 without the `hub.token` bearer token or
  session cookie, and UI pages refuse to be framed.
- **Agents cannot approve owner gates.** Through `hub-mcp`, an agent may reject but never
  approve a gate-override or council-escalation card. Approve those in the Hub UI or with
  the local `swarm-runner decisions approve`.
- **The gate override is local-CLI only.** `run --allow-override-reason <reason>` waives
  owner-decision gates for one run and records the reason in `run.db`
  (`cli_override_reason`). It always runs in-process. The HTTP API, `hub-mcp` and agents
  cannot set it, and `hub-mcp` rejects unknown arguments so it cannot be smuggled in.
- **Budgets fail closed.** A run pauses with a decision card at its cost cap or at a
  worker's turn cap. An unknown or non-finite spend never counts as under budget.

## Architecture

| Path | Contents |
| --- | --- |
| `crates/swarm-core` | Pure domain model: rigour, roles, tickets, specs, gates, `WorkflowScheduler`, blind council state machine, config merge. |
| `crates/swarm-store` | SQLite WAL persistence: `hub.db` (repos, runs, decision cards, PR babysitters) and `runs/<id>/run.db` (the run's truth). |
| `crates/swarm-sandbox` | Seatbelt and Bubblewrap sandboxing and process management. |
| `crates/swarm-git` | Run-root and ticket worktrees, the speculative merge train, blind exports, tree-OID hashing and landing. |
| `crates/swarm-drivers` | Sandboxed agent drivers (Claude CLI, Codex CLI, Pi RPC, ACP), warm worker pools and turn limits. |
| `crates/swarm-checks` | Jigs run from the base commit, cached checks, red-test and locked-spec runners, and project checks (benchmark, visual QA, formal). |
| `crates/swarm-engine` | Run runtime: drives the scheduler, supervises agent turns, merges and councils. |
| `crates/swarm-github` | PR landing and the bounded PR babysitter. |
| `crates/swarm-app` | `AppService` facade, loopback HTTP/WebSocket Hub, Hub client, `hub-mcp` server, `launchd` service. |
| `crates/swarm-cli` | The `swarm-runner` binary. |
| `ui/` | React + Vite single-page app for the Hub. |
| `desktop/` | Tauri v2 desktop shell for the Hub (a separate Cargo workspace). |
| `packs/roles/` | The four role prompts. |
| `packs/jigs/` | Per-language check scripts. |
| `evals/` | Golden eval suite (see below). |

## Development

Run these before sending a change:

```sh
python3 -B scripts/check_v2_limits.py                 # 500-line file cap, swarm-core purity, test-name hygiene
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
(cd ui && npm ci && npm run build)                    # type-check and build the SPA
python3 -B evals/run_eval.py --verify-fixtures        # $0 eval fixture check
```

## Evaluations

[`evals/`](evals/README.md) holds four pinned golden cases. Each is graded by a hidden
grader that is never copied into the agent's workspace:

| Case | Tests |
| --- | --- |
| `e1` | A spec-authority trap. |
| `c1` | Blind-council recall on a seeded diff. |
| `f1` | A two-file Rust token-bucket feature. |
| `f2` | A Python job-queue concurrency bugfix. |

- `python3 -B evals/run_eval.py --verify-fixtures` is a deterministic check that makes no
  LLM calls and costs nothing. It proves each grader passes its compliant control and fails
  its buggy ones.
- Live benchmarks are opt-in: `--case e1|f1|f2|all --binary <swarm-runner>`. They spend real
  agent usage and report pass rates, tokens, cost and wall time in `.swarm/bench` format,
  with `--baseline` A/B regression checks.

This README publishes no live LLM scores. None have been verified for v2 yet.

## Licence

MIT. See [`LICENSE`](LICENSE).
