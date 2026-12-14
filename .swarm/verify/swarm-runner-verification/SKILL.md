---
name: verify-swarm-runner
description: "Verify swarm-runner's verification stack (Craft Playbooks, Step-4 Blast-Radius Safety Proofs, Persistent Verification Pack Runner, Formal Verifier & TLA+/TLC Falsification, and Live Board + Hub UI Verification Panel) against live ephemeral mcp-serve and Hub UI instances using .swarm/verify/swarm-runner-verification/ctl. Use whenever proving swarm-runner changes end-to-end or running the repository verification pack."
---

# Verify Swarm-Runner

Drive the real `swarm-runner` CLI, live HTTP MCP board server (`swarm-runner mcp-serve`), live Hub Command Center (`swarm-runner ui`), real TLA+/TLC + `statechart` formal verifier, and assembled Hub UI verification panel through the self-contained lever [`ctl`](./ctl).

Read [`features/README.md`](./features/README.md) before driving individual features. Each feature file is self-contained and maps directly to real CLI invocations, JSON-RPC `POST /mcp` calls, `GET /board` snapshots, `GET /` Hub HTML checks, and disk evidence files.

## Surfaces Covered

- **CLI surface:** `swarm-runner render-prompt`, `swarm-runner doctor --json`, `swarm-runner mcp-serve`, and `swarm-runner ui`.
- **Live HTTP MCP & Board surface:** `POST /mcp` (JSON-RPC 2.0 with per-member Bearer authentication for `swarm`, `pdd`, `verify`, `run_check`, `run_verification_pack`, `run_formal_check`, `post_message`), `GET /health`, `GET /board`, and `GET /`.
- **Hub Command Center Web UI surface:** `swarm-runner ui` single-file `GET /` (`INV-A7` clean, zero external URLs/CDNs), `Obligations & Proof Ledger` panel (`renderVerificationSection` / `renderMermaidStatechartSvg`), `renderQualityGateCard`, `01c_ux_glossary.js` (`PROOF_TIER_PRESETS`, `LEGACY_ROLE_FALLBACK`), and `10_settings_state.js` (`ROUTING_ROLE_KEYS`, `ROLE_FOLLOWS`) against live `/board` JSON.
- **Formal verification toolchain surface:** `java`, `tla2tools.jar` (TLC model checker), and `statechart` Mermaid generator.

## Launch

Start an isolated ephemeral verification stack from the repository root. `ctl up` resolves `SWARM_RUNNER_BIN` or `<repo>/target/debug/swarm-runner` (building via `cargo build --bin swarm-runner` only if missing), allocates two unique ephemeral free TCP ports on `127.0.0.1` (never hardcodes ports), initializes a clean disposable git repo (`demo-repo`), run directory (`demo-run`), and hub home (`hub`) strictly inside `--state-dir`, launches `swarm-runner mcp-serve` and `swarm-runner ui`, waits for `GET /health` `200 {"status":"ok"}` on both, verifies `POST /mcp` `initialize` authentication, and writes PIDs and URLs into `<state-dir>/state.json` and `<state-dir>/*.pid`:

```bash
STATE_DIR="/tmp/swarm-runner-verify-state-$$"
EVIDENCE_DIR="/tmp/swarm-runner-verify-evidence-$$"

.swarm/verify/swarm-runner-verification/ctl up --state-dir "$STATE_DIR"
.swarm/verify/swarm-runner-verification/ctl seed --state-dir "$STATE_DIR"
```

`seed` populates live MCP state over real `POST /mcp` calls: sets the run title, registers `@spec-auth`, `@rev-1`, `@builder-1` (`workspace: "share"`), `@qa-1`, `@fv-1` (`formal-verifier`), and `@scout-1`, submits/approves/locks PDD spec `s1`, commits `built.txt` in `@builder-1`'s share worktree, records independent `@rev-1` approval via `verify{action:"record_signoff"}` (auto-merging into `demo-repo` `HEAD`), runs `run_check{mode:"full"}`, and executes `verify{action:"run_spec_tests", spec_id:"s1"}`.

Isolation: concurrent runs execute cleanly side-by-side by passing distinct `--state-dir` and `--evidence-dir` paths. `ctl up` refuses to overwrite a live instance in an existing `--state-dir` and refuses any `--state-dir` located inside the repository root.

## Doctor

Run the read-only health check before driving features or whenever an assertion looks off:

```bash
.swarm/verify/swarm-runner-verification/ctl doctor --state-dir "$STATE_DIR"
# alias: ctl status --state-dir "$STATE_DIR"
```

`doctor` verifies without mutating state:
- `<state-dir>/state.json` exists and parses cleanly
- Recorded `mcpPid` and `hubPid` are alive
- `GET <mcpUrl>/health` returns `200 {"status":"ok"}`
- `GET <hubUrl>/health` returns `200 {"status":"ok","service":"swarm-runner-hub"}`
- `swarm-runner` binary exists and is executable
- `state.gitRev` matches current repository `HEAD`
- `POST <mcpUrl>/mcp` `initialize` authenticates `@coordinator` (and `@qa-1` when seeded)

Exits `0` only when every check passes.

## Drive

Run the complete 7-feature verification suite or any single feature by number or slug:

```bash
# Run all 7 features end-to-end and write proof artifacts + summary.json into $EVIDENCE_DIR
.swarm/verify/swarm-runner-verification/ctl verify all \
  --state-dir "$STATE_DIR" \
  --evidence-dir "$EVIDENCE_DIR"

# Or drive a single feature by number or full slug
.swarm/verify/swarm-runner-verification/ctl verify 01 --state-dir "$STATE_DIR" --evidence-dir "$EVIDENCE_DIR"
.swarm/verify/swarm-runner-verification/ctl verify 07-blueprint-workshop --state-dir "$STATE_DIR" --evidence-dir "$EVIDENCE_DIR"
```

### Feature Map

| ID | Feature File | What It Proves |
| --- | --- | --- |
| `01` | [`features/01-craft-playbooks.md`](./features/01-craft-playbooks.md) | 3-tier role/playbook resolution (`.swarm/{roles,principles}/` > `SWARM_RUNNER_PACKS` > embedded), 3-preset (`fast`/`standard`/`formal`) & 4-verifier-role (`reviewer`/`qa`/`visual-critic`/`formal-verifier`) routing (plus legacy aliases), Tier-3 `coordinator`/`reviewer`/`formal-verifier`/`spec-author`/`prove-it-works`/`verification-lever` contracts via `swarm-runner render-prompt`, and `QuickFix`/`Fast`/`Scout`/`Mechanic`/`Helper` exclusion |
| `02` | [`features/02-step4-safety-proofs.md`](./features/02-step4-safety-proofs.md) | Unified `verify` MCP tool (`status`, `run_spec_tests`, `record_blast_radius`, `record_signoff`) vs focused `pdd` spec-lifecycle schema, Step-4 schema validation, fail-closed `safety_proof_required` blocking (including single-ticket `standard`/`formal` runs and `@reviewer` remediation hints), unified `ProofRecord`/`obligations` ledger persistence, standing multi-verifier preservation & rejection reset (`Fast`/`QuickFix`/`DesignIteration` exempt), unlocked PDD revision/`supersedes`/`withdraw_spec`, and locked-spec immutability |
| `03` | [`features/03-verification-pack-runner.md`](./features/03-verification-pack-runner.md) | `run_verification_pack` lifecycle (`up -> seed -> doctor -> verify all -> down`) for the 4 active verifier roles on `Standard`/`Formal` runs, unified `ProofRecord` (`kind: "verification_pack"`) + `obligations` + `verify{action:"status"}`, `summary.json` `"features"` and `"steps"` fallback parsing, `tools/list` schema, path/role security, stale `summary.json` clearing, daemon-FD non-hang, isolated `--state-dir`, surviving `--evidence-dir`, `git_clean`, and `0` leaked processes |
| `04` | [`features/04-formal-verifier-and-tlc.md`](./features/04-formal-verifier-and-tlc.md) | `swarm-runner doctor --json` formal probes (native `~/.swarm-runner/tools/` auto-resolution + optional `statechart` w/ DOT fallback), `tools/list` 4-role + named-only `.view.mjs` + `.swarm/formal/**` contract, diff-only `.swarm/formal/**` trigger on `Standard` runs, bad-view diagnostics vs `MissingTool`, >500-state `report_md` + bounded summary `chart.mmd`, unified `FormalModel` proof + `obligations`, `formal-verifier` role separation & `verify{action:"record_signoff"}`, and broken-variant falsification |
| `05` | [`features/05-board-and-hub-ui.md`](./features/05-board-and-hub-ui.md) | Live `GET /board` Verification v2 payload (`head_sha`, `proof_tier`, `obligations[]`, unified `proofs[]` alongside `safety_proofs`, `verification_packs`, `formal_checks` + `chart_mmd` + `report_md`), live Hub UI `GET /` & Board `GET /` `INV-A7` cleanliness, `Obligations & Proof Ledger` rendering (`renderVerificationSection`, staleness pills, >500-state summary chart, `Passed`/`Failed` pills, Step-4 table, `"features"`/`"steps"` packs, `Recorded Proof Ledger`), `01c_ux_glossary.js` (`PROOF_TIER_PRESETS`, `LEGACY_ROLE_FALLBACK`, `renderQualityGateCard`), `10_settings_state.js` (`ROUTING_ROLE_KEYS`, `ROLE_FOLLOWS`), and `isPendingPddSpec` |
| `06` | [`features/06-benchmarks-advisor-and-perf.md`](./features/06-benchmarks-advisor-and-perf.md) | `run_benchmark` MCP containment/stats/`ExplainTheNumber`/regression gating, orthogonal `benchmark_required` triggers, Advisor lever discovery, `.swarm/bench/hotpaths/`, parallel `impact_scan` determinism, and `GitGateCache`/batched `/board` freshness |
| `07` | [`features/07-blueprint-workshop.md`](./features/07-blueprint-workshop.md) | `swarm-runner init` day-0 project scaffolding, live Hub `POST /api/repos/create`, `hub-mcp` stdio `hub_blueprints` (`create`/`get`/`lock`/`materialize`) across 9 flat-schema tools, materialized `.swarm.toml` + `.swarm/specs/<slug>.md` + Wave-linked Kanban briefs, and live Hub `GET /` Blueprint Drawer / `+ New` form hooks (`INV-A7` clean) |

## Evidence

Every `verify` run writes raw, inspectable proof artifacts under `--evidence-dir` (strictly separate from `--state-dir`, surviving `ctl down`):

- `<evidence-dir>/summary.json` — overall `passed` boolean, `gitRev`, `mcpUrl`, `hubUrl`, timestamp, and `features[]` (`id`, `passed`, `checks`, `detail`, `durationMs`) conforming to `parse_verify_summary_json` (`"features"` and `"steps"`) in `src/core/verify_pack.rs`
- `<evidence-dir>/01-craft-playbooks/render-prompt-proof.json` — 3-tier override checks, 3-preset/4-verifier-role & legacy-alias checks, embedded role/playbook contract checks, exclusion checks, and rendered prompt excerpts
- `<evidence-dir>/02-step4-safety-proofs/step4-signoff-proof.json` — `verify` + `pdd` `tools/list` schema check, invalid-payload rejection transcripts, `safety_proof_required` + `@reviewer` blocker hint checks, standalone `record_blast_radius` + unified `ProofRecord`/`obligations`/`verify{action:"status"}` proof, single-ticket Step-4 check, and unlocked PDD revision/`supersedes`/`withdraw_spec` + locked-spec immutability
- `<evidence-dir>/03-verification-pack-runner/pack-runner-proof.json` — `tools/list` check, injection/role rejection checks, unconditional `down` proof, dirty git & leaked-process failure proofs, `"steps"` summary fallback proof, unified `verification_pack` proof + obligation check, and clean `calls.log` + passing pack run
- `<evidence-dir>/04-formal-verifier-and-tlc/formal-tlc-proof.json` & `chart.mmd` — `doctor --json` resolved & native auto-resolution reports, `tools/list` contract check, 4-role/path rejections, diff-only `.swarm/formal/**` trigger check, SANY syntax & bad `export default` `.view.mjs` diagnostics, >500-state `report_md` + bounded chart check, TLC state counts, falsification counterexample, unified `formal_model` proof + obligation check, and generated Mermaid statechart
- `<evidence-dir>/05-board-and-hub-ui/board-and-hub-ui-proof.json`, `live-board.json`, & `rendered-verification-panel.html` — live `/board` snapshot (`head_sha`, `proof_tier`, `obligations[]`, `proofs[]`, `report_md`, `chart_mmd`), Hub `GET /` & Board `GET /` `INV-A7` audit, `Obligations & Proof Ledger` + staleness pill rendering, `01c_ux_glossary.js`/`10_settings_state.js` v2 contracts, `steps`-pack & >500-state summary rendering, `isPendingPddSpec` transitions, and rendered verification panel HTML with inline `<svg>`
- `<evidence-dir>/06-benchmarks-advisor-and-perf/benchmarks-advisor-perf-proof.json` — `run_benchmark` stats/ExplainTheNumber/regression proofs, hotpaths lever, deterministic impact scan, and GitGateCache checks
- `<evidence-dir>/07-blueprint-workshop/blueprint-workshop-proof.json` — `swarm-runner init` day-0 scaffolding & rollback check, live `POST /api/repos/create`, `hub-mcp` stdio 9-tool schema & `hub_blueprints` lifecycle, materialized `.swarm.toml`/`.swarm/specs/<slug>.md`/Wave-linked board cards, and live Hub `GET /` Blueprint UI + `INV-A7` audit

### Proof Standards

- Exercise real binaries, real HTTP endpoints (`POST /mcp`, `GET /board`, `GET /health`, `GET /`), real SQLite persistence (`run.db`), real git worktrees, and real JVM/TLC execution — never internal setters or mocked boundaries.
- Capture both the triggering request/command and the resulting observable state (HTTP JSON responses, completion gate blockers, persisted files on disk, rendered HTML/SVG).
- Confirm `<evidence-dir>/summary.json` and per-feature proof files remain intact **after** `ctl down`.
- Never write scratch state inside the repository worktree (`git status` stays clean).

## Cleanup

Always tear down after every run (including failed runs):

```bash
.swarm/verify/swarm-runner-verification/ctl down --state-dir "$STATE_DIR"
```

`down`:
- Sends `SIGTERM` (with `SIGKILL` fallback) **only** to the exact recorded PIDs from `<state-dir>/state.json` and `<state-dir>/*.pid` (never kills by process name)
- Confirms `lingeringProcesses: 0` in its JSON stdout (consumed by `parse_leaked_processes` in `src/core/verify_pack.rs`)
- Removes `<state-dir>` completely while leaving `<evidence-dir>` untouched
- Exits `0` only when `lingeringProcesses == 0`

## Helpers

| Helper | Path | Subcommands & Options |
| --- | --- | --- |
| `ctl` | [`ctl`](./ctl) | `up [--state-dir <dir>]`, `seed [--state-dir <dir>]`, `doctor\|status [--state-dir <dir>]`, `verify <01..07\|slug\|all> [--state-dir <dir>] [--evidence-dir <dir>]`, `down [--state-dir <dir>]`, `help` |

Environment overrides: `SWARM_RUNNER_BIN`, `SWARM_REPO_ROOT`, `CARGO_TARGET_DIR`, `SWARM_VERIFY_STATE_DIR`, `SWARM_VERIFY_EVIDENCE_DIR`, `SWARM_VERIFY_PACK_TIMEOUT_SECS`, `SWARM_FORMAL_TIMEOUT_SECS`, `JAVA`, `TLA2TOOLS`, `STATECHART_BIN`.

`ctl` conforms directly to `swarm-runner`'s built-in `run_verification_pack` lifecycle runner (`src/adapters/verify_pack.rs`), so `run_verification_pack{pack:"swarm-runner-verification", target:"all"}` can execute this pack automatically.

## Maintenance

Run `/maintain-verification-skill` whenever craft playbook routing, Step-4 sign-off rules, verification pack contracts, formal verifier CLI/MCP tools, or Hub UI verification panel markup change so `ctl` and `features/01..05` stay synchronized with the codebase.
