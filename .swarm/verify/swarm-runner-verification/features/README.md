# Swarm-Runner verification map

This directory is the maintained source for verifying the user-facing verification and governance features of `swarm-runner`. Read this index before driving the stack, then follow the matching feature file as the recipe.

## Baseline preconditions

- Allocate disposable directories outside the repository root: `STATE_DIR` for ephemeral repos/servers/logs and `EVIDENCE_DIR` for surviving proof artifacts.
- Launch an isolated stack with `.swarm/verify/swarm-runner-verification/ctl up --state-dir "$STATE_DIR"`.
- Seed live MCP swarm state with `.swarm/verify/swarm-runner-verification/ctl seed --state-dir "$STATE_DIR"`.
- Run `.swarm/verify/swarm-runner-verification/ctl doctor --state-dir "$STATE_DIR"` and require exit code `0` with matching `gitRev`, live PIDs, and `200` health responses on both `mcp-serve` and `ui`.
- For Feature `04` (real TLC model checking), ensure `JAVA` and `TLA2TOOLS` (plus optional `STATECHART_BIN`, with built-in TLC `-dump dot` fallback when absent) are resolvable (via environment or default `~/.swarm-runner/tools/` paths).
- Never point two concurrent runs at the same `--state-dir` and never place `--state-dir` inside the repository worktree.

## Driving conventions

- Start every recipe from the launched and seeded baseline state unless its preconditions note otherwise.
- Treat every command in a feature file as literal; keep flags and arguments unchanged.
- Drive features through `.swarm/verify/swarm-runner-verification/ctl verify <target> --state-dir "$STATE_DIR" --evidence-dir "$EVIDENCE_DIR"`.
- Always finish with `.swarm/verify/swarm-runner-verification/ctl down --state-dir "$STATE_DIR"` (even after failures) and verify `lingeringProcesses: 0`.
- Keep `--evidence-dir` outside `--state-dir` so proof artifacts survive `down`.

## Proof and skip reporting

- Capture both the triggering action (CLI invocation or `POST /mcp` JSON-RPC call) and the observable result (`GET /board` JSON, rendered HTML/SVG, files on disk, exit code).
- Write per-feature proof artifacts under `<evidence-dir>/<feature-slug>/` and aggregate pass/fail counts in `<evidence-dir>/summary.json`.
- Record the exact feature ID, check count, and failure reason for every unmet precondition; never weaken a check to force a pass.
- Do not report a skipped check or host-missing formal tool as verified.

## Feature entry contract

Each feature file begins with an H1 title and one paragraph describing the user-visible behavior, followed by exactly four H2 sections in this order:

1. `Sub-features` lists short IDs with one line for each verified behavior.
2. `How to get to it (user POV)` lists every user entry point.
3. `Driving it with ctl` starts with `Preconditions:` and pairs each user action with an exact command and observable end state.
4. `Gotchas` lists operational traps that can invalidate a verification run.

## Features

- [01 Craft playbooks](./01-craft-playbooks.md) covers 3-tier role/playbook resolution, Verification v2 3-preset (`fast`/`standard`/`formal`) & 4-verifier-role (`reviewer`/`qa`/`visual-critic`/`formal-verifier`; zero `benchmarker`) prompt composition (including legacy preset/role aliases and embedded `coordinator`, `qa`, `reviewer`, `formal-verifier`, `spec-author`, `prove-it-works`, `verification-lever`, and `explain-the-number` contracts) via `swarm-runner render-prompt`, and `QuickFix`/`Fast`/`Scout`/`Mechanic`/`Helper` exclusion.
- [02 Step-4 safety proofs](./02-step4-safety-proofs.md) covers the unified `verify` MCP tool (`status`, `run_spec_tests`, `record_blast_radius`, `record_signoff`) vs `pdd` spec-lifecycle schema, Step-4 validation, fail-closed `safety_proof_required` blocking (including single-ticket `standard`/`formal` runs and `@reviewer` remediation hints alongside orthogonal `verification_pack_required`, `formal_verification_required`, and `benchmark_required` blockers), unified `ProofRecord`/`obligations` ledger persistence, standing multi-verifier preservation & rejection reset (`Fast`/`QuickFix`/`DesignIteration` exempt), unlocked PDD revision/`supersedes`/`withdraw_spec`, and locked-spec immutability.
- [03 Verification pack runner](./03-verification-pack-runner.md) covers `run_verification_pack` lifecycle execution for the 4 active verifier roles on `Standard`/`Formal` runs, unified `ProofRecord` (`kind: "verification_pack"`) + `obligations` + `verify{action:"status"}` recording, `summary.json` `"features"` and `"steps"` fallback parsing, security guards, stale `summary.json` clearing, daemon-FD non-hang, isolated `--state-dir`, surviving `--evidence-dir`, `git_clean`, unconditional `down`, and `0` leaked processes.
- [04 Formal verifier and TLC](./04-formal-verifier-and-tlc.md) covers `doctor --json` formal tool probes (including native `~/.swarm-runner/tools/` auto-resolution and optional `statechart`), 4-verifier-role separation, diff-only `.swarm/formal/**` trigger on `Standard` runs, bad `.view.mjs` diagnostics vs `MissingTool`, >500-state `report_md` + bounded chart fallback, concurrent TLC checking + broken-variant falsification, unified `FormalModel` proof & `obligations` recording, and `@formal-verifier` `verify{action:"record_signoff"}`.
- [05 Board and Hub UI](./05-board-and-hub-ui.md) covers live `GET /board` Verification v2 fields (`head_sha`, `proof_tier`, `obligations[]`, unified `proofs[]` alongside projected `safety_proofs`, `verification_packs`, `formal_checks` + `report_md`, and `benchmarks` + `verification.benchmarks`), live Hub UI `GET /` and Board `GET /` `INV-A7` compliance, `Obligations & Proof Ledger` rendering (`renderVerificationSection` with inline `<svg>`, `>500`-state summary, staleness pills, Step-4 table, pack feature list, `Performance Benchmarks` cards with `Explain the Number` & baseline deltas, and `Recorded Proof Ledger`), `01c_ux_glossary.js` (`PROOF_TIER_PRESETS`, `LEGACY_ROLE_FALLBACK`, `renderQualityGateCard`), `10_settings_state.js` (`ROUTING_ROLE_KEYS`, `ROLE_FOLLOWS`), and `04_blocker_banner.js` pending-PDD helpers.
- [06 Benchmarks, Advisor discovery & hot-path performance](./06-benchmarks-advisor-and-perf.md) covers `run_benchmark` MCP containment/stats/`ExplainTheNumber`/regression gating, orthogonal `benchmark_required` obligation triggers & `HEAD` staleness without blocking ordinary runs, Advisor read-only `.swarm/{verify,formal,bench}` lever discovery + `benchmark_required` launch/mid-run batch propagation, `.swarm/bench/hotpaths/`, parallel `impact_scan` determinism, and `GitGateCache`/batched `/board` freshness.
- [07 Blueprint Workshop & day-0 project init](./07-blueprint-workshop.md) covers `swarm-runner init` day-0 project scaffolding & rollback safety, live Hub `POST /api/repos/create`, `hub-mcp` stdio JSON-RPC (`9` flat-schema tools including `hub_repos(create)` and `hub_blueprints` `create`/`get`/`lock`/`materialize`), materialized `.swarm.toml` + `.swarm/specs/<slug>.md` + Wave-linked Kanban briefs, and live Hub `GET /` Blueprint Drawer / `+ New` form hooks with `INV-A7` zero-external-URL compliance.
