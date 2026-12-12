# Benchmarks, Advisor discovery & hot-path performance

First-class benchmark proofs (`ProofKind::Benchmark`, `run_benchmark`), Hub Advisor cross-run repository lever discovery, and Milestone 4 hot-path speedups integrate performance verification cleanly into Verification v2 while keeping the 4-verifier role model (`reviewer`, `qa`, `visual-critic`, `formal-verifier`), strict `HEAD`/worktree freshness, and non-blocking behavior for ordinary runs.

## Sub-features

- `benchmark-mcp-and-containment` exposes `run_benchmark` for the 4 active verifier roles (refusing `builder` and `scout`), executes `<repo>/.swarm/bench/<name>/bench run --trials N --state-dir ... --evidence-dir ... [--baseline ...]`, enforces symlink containment inside `<repo>/.swarm/bench/` and canonical `run_dir` baseline paths (even across macOS `/tmp` -> `/private/tmp` symlinks), runs isolated state outside the repo, detects process leaks, and verifies clean `git status`.
- `benchmark-stats-and-orthogonal-gate` enforces finite `-0.0`-normalized `BenchNumber`, `trials >= 5`, `errors == 0`, monotonic `min <= median <= p95 <= max`, `cv_pct >= 0`, non-negative baseline `max_regression_pct` rejection when negative, structured `ExplainTheNumber` (`workload`, `dominant_limiter`, `measurement_hygiene`), orthogonal `benchmark_required` gating (triggered only on `.swarm/bench/**` diffs, `[project] benchmarks = true`, or run/brief `benchmark_required`, never blocking ordinary runs), and `Stale` transition when `HEAD` advances.
- `advisor-cross-run-lever-discovery` automatically discovers symlink-contained `.swarm/verify/*/SKILL.md` (`ctl` + `features/*.md`), `.swarm/formal/SKILL.md` (`Sync commit:` + up to 12 invariants), and `.swarm/bench/*/SKILL.md` (`bench`) with a 64 KiB cap into Advisor boot context, and propagates `benchmark_required` from `propose_swarm_brief`/`update_swarm_brief` and `brief_proposals` through `launch_brief` and mid-run `add_ticket_to_running_batch` (with rollback).
- `hotpaths-lever-and-perf` maintains `.swarm/bench/hotpaths/{bench,SKILL.md,baseline.json}`, parallelizes `run_impact_scan` via `ImpactMatcher` + `WalkBuilder::build_parallel()` with bit-for-bit identical `ImpactReport` output, and replaces ~14 redundant sequential `git` spawns in `GET /board` / `evaluate_completion_gate` with batched `probe_repo_status`, `list_worktree_heads`, immutable SHA-keyed `GitGateCache`, and single-lock `board_snapshot_data` with immediate `HEAD`/worktree/rename freshness.

## How to get to it (user POV)

- Call MCP tool `run_benchmark` (`{bench, trials >= 5, baseline_path?, max_regression_pct?}`) as `@qa` (or any independent verifier), then inspect `GET /board` `benchmarks[]`, `verification.benchmarks[]`, `proofs[]` (`kind: "benchmark"`), and `verify{action:"status"}`.
- Run `.swarm/bench/hotpaths/bench run --trials 7 --state-dir <outside-dir> --evidence-dir <ev-dir> --baseline .swarm/bench/hotpaths/baseline.json` (plus optional `--compare-binary`) in release mode.
- Inspect `swarm-runner impact --target <repo> --json ...` and open SwarmHub Advisor chat on a repo with `.swarm/{verify,formal,bench}` levers (or pass `benchmark_required: true` to `propose_swarm_brief` / `update_swarm_brief`).

## Driving it with ctl

Preconditions:

- `ctl up` + `ctl seed` and `ctl doctor --state-dir "$STATE_DIR"` exit `0`; `.swarm/bench/hotpaths/` exists in the repo.

- **Run Feature 06 end-to-end.** Execute `.swarm/verify/swarm-runner-verification/ctl verify 06 --state-dir "$STATE_DIR" --evidence-dir "$EVIDENCE_DIR"`. Exit code is `0` and stdout JSON reports `06-benchmarks-advisor-and-perf` with `"passed": true` and `8` checks.
- **Verify `run_benchmark` schema, orthogonality & guards.** In an isolated ephemeral git repo under `$STATE_DIR/f06-work` (started/stopped cleanly in `finally` so `demo-repo` stays unaffected for `04`), `ctl` verifies `run_benchmark` in `tools/list`, confirms a pre-committed `.swarm/bench/micro/bench` causes no `benchmark_required` blocker on an ordinary run, commits a `.swarm/bench/micro/SKILL.md` edit to trigger `benchmark_required` (`pending`), verifies `builder` refusal (`isError: true`), and verifies an escaping symlinked `.swarm/bench/bad-exec/bench` fails closed (`isError: true`).
- **Verify failure modes, canonical `run_dir` baselines, clean pass & `HEAD` staleness.** `ctl` executes `run_benchmark` with `trials: 3` (`< 5`), missing `explain`, and a regressed baseline inside `run_dir` (`baseline_path` under `/tmp` / symlinked parent, verifying canonical containment + regression fail), then runs a clean 5-trial `qa` pass (`passed: true`, `errors: 0`, `leaked_processes: 0`, `git_clean: true`, `teardown_clean: true`, projected on `/board`, unblocking gate) and advances `HEAD` to verify `Benchmark` turns `stale`.
- **Verify `.swarm/bench/hotpaths/`, parallel `impact` determinism & live Hub/GateCache checks.** `ctl` checks executable `.swarm/bench/hotpaths/bench` (`node --check`) + `baseline.json` / `SKILL.md`, runs `swarm-runner impact --json` three times verifying deterministic identical JSON output, and verifies live Hub UI `/api/repos` + `/api/repos/<id>/state`, repeated `GET /board` `GitGateCache` consistency, and `swarm-runner status --json` with zero nested `cargo` spawns.
- **Inspect proof artifact.** Read `$EVIDENCE_DIR/06-benchmarks-advisor-and-perf/benchmarks-advisor-perf-proof.json`; all 8 checks report `"ok": true`.

## Gotchas

- `run_benchmark` requires `<repo>/.swarm/bench/<name>/bench` to leave `git status` clean and `0` lingering processes; remove any temporary escaping symlinks before testing clean pass paths, and always pass an outside-repo `--state-dir`.
- Running `verify 06` inside an isolated ephemeral `$STATE_DIR/f06-work` repo rather than `demo-repo` prevents `.swarm/bench/` diffs or `benchmark_required` state from interfering with `verify 04`'s clean gate unlock test in `verify all`.
- `.swarm/bench/hotpaths/bench` refuses debug binaries (`*/target/debug/*`); run it with `target/release/swarm-runner` (`cargo build --release --bin swarm-runner`), while `ctl verify 06` tests the MCP runner mechanics against synthetic temp fixtures plus `hotpaths` static/syntax validation so `verify all` works cleanly right after `cargo build`.
