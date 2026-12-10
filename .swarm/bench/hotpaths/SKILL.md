---
name: hotpaths
description: Release-mode multi-trial benchmark for swarm-runner hot paths (impact_scan, GET /board with worktree builders, and evaluate_completion_gate via MCP verify status) with A/B comparison, SHA-256 output parity, and HEAD/worktree freshness checks.
---

# Hot-Path Performance Benchmark (`hotpaths`)

Persistent benchmark lever verifying Milestone 4 hot-path performance in release mode without mutating the repository or leaving lingering processes.

## Workloads

All metrics measure wall-clock latency in **milliseconds** (`lower_is_better: true`), across `>= 5` measured trials after discarding warmup requests:

1. **`impact_scan_release`**: End-to-end subprocess execution of `swarm-runner impact --target <repo> --json src/core/verification/mod.rs src/adapters/broker_gates.rs /board evaluate_completion_gate`. Verifies deterministic canonical SHA-256 parity across all trials (and bit-for-bit equality against `--compare-binary` when running A/B).
2. **`board_snapshot_http`**: HTTP `GET /board` averaged across 10 sequential keep-alive requests per trial against an isolated clone in `--state-dir` running `mcp-serve` with 2 linked share-worktree builders (`builder-1`, `builder-2`) that each have a branch commit. Measures steady-state `HEAD`-constant snapshot latency (with an explicit post-commit + unstaged-edit freshness probe outside the timed loop).
3. **`evaluate_completion_gate_mcp`**: Authenticated JSON-RPC `POST /mcp` (`tools/call` `verify` `{ "action": "status" }`) averaged across 10 sequential calls per trial over the same isolated server and 2 worktree builders.

## How to Run

Via MCP (`run_benchmark`) or standalone:

```sh
cargo build --release --bin swarm-runner
.swarm/bench/hotpaths/bench run \
  --trials 7 \
  --state-dir /tmp/hotpaths-state \
  --evidence-dir /tmp/hotpaths-ev \
  --baseline .swarm/bench/hotpaths/baseline.json
```

Alternating A/B comparison against a baseline release binary:

```sh
.swarm/bench/hotpaths/bench run \
  --binary target/release/swarm-runner \
  --compare-binary /path/to/baseline/swarm-runner \
  --trials 7 \
  --state-dir /tmp/hotpaths-ab-state \
  --evidence-dir /tmp/hotpaths-ab-ev
```

## Explain the Number

### BEFORE Baseline (`bf2de93` release binary on refreshed clone, 7 trials + 1 discarded warmup)

| Metric | Median (ms) | Min..Max (ms) | p95 (ms) | CV (%) |
|---|---:|---:|---:|---:|
| `impact_scan_release` | `149.23` | `148.06..150.52` | `150.52` | `0.56` |
| `board_snapshot_http` | `66.92` | `66.45..68.37` | `68.37` | `1.06` |
| `evaluate_completion_gate_mcp` | `66.60` | `66.31..67.40` | `67.40` | `0.67` |

- **BEFORE Dominant Limiters:**
  - `impact_scan_release`: CPU-bound single-core `WalkBuilder` directory walk paired with per-file target reparsing, eager `classify_surface`, and allocating comment/string stripping + lowercasing on every line of every walked file (`~149 ms` total).
  - `board_snapshot_http` & `evaluate_completion_gate_mcp`: Subprocess-bound on ~13–14 sequential `git` spawns per request (`~20.5 ms` `--untracked-files=all` status on clone with linked worktrees + `~4.4 ms` worktree/ref probes + `~40–42 ms` redundant `is-inside-work-tree`, duplicate `rev-parse HEAD`, `diff --name-only`, `diff --cached`, `ls-files`, per-builder `rev-parse` + `merge-base`, `rev-list`) plus repeated SQLite `lock_store()` reads (`~67 ms` total).

### AFTER Comparison (HEAD release binary vs `bf2de93`, 7 alternating A/B trials + 1 discarded warmup)

| Metric | BEFORE `bf2de93` A/B (ms) | AFTER `HEAD` A/B (ms) | Speedup | Delta | CV (%) | Baseline Limit (`15%`) |
|---|---:|---:|---:|---:|---:|---|
| `impact_scan_release` | `149.70` | `10.34` (`10.02..11.90`, p95 `11.90`) | **14.47x** | `-93.09%` | `6.20` | Pass (baseline `149.23`, `-93.07%`) |
| `board_snapshot_http` | `66.80` | `26.27` (`26.13..28.18`, p95 `28.18`) | **2.54x** | `-60.67%` | `3.14` | Pass (baseline `66.92`, `-60.74%`) |
| `evaluate_completion_gate_mcp` | `67.07` | `26.12` (`25.91..27.21`, p95 `27.21`) | **2.57x** | `-61.05%` | `1.90` | Pass (baseline `66.60`, `-60.78%`) |

- **Output Parity & Freshness Proof:**
  - `impact_report_sha256`: `1c8b08a412f429d4ae0e63d7462ea2e21762f700e278846ca8791db4141f262d` — bit-for-bit identical between `bf2de93` and `HEAD` across all 7 A/B trials (`impact_report_matches_compare: true`).
  - `dirty_worktree_freshness_passed: true` — confirmed creating an untracked `.swarm/formal/freshness_probe.tla` file immediately surfaces `formal_verification_required` in `GET /board` `completion_gate.blockers`, and deleting it clears the blocker immediately.
  - `head_advance_freshness_passed: true` — confirmed committing a new file advancing `HEAD` immediately updates `head_sha` on both `GET /board` and `verify {"action":"status"}`.
  - Hygiene: `errors: 0`, `leaked_processes: 0`, `regressed: false`, non-zero CLI exit on regression, clean `git status`.
- **AFTER Dominant Limiter Shift (Direct Component Timing):**
  - `impact_scan_release` (`10.34 ms`): shifted from single-core per-line string parsing (`~149 ms`) to OS process launch (`swarm-runner --version` = `4.10 ms`) + bounded parallel worker setup & page-cache file scan (`~6.2 ms`).
  - `board_snapshot_http` (`26.27 ms`) & `evaluate_completion_gate_mcp` (`26.12 ms`): reduced to **2** `git` calls per request measured directly on the 2-worktree clone: `git --no-optional-locks status --porcelain=v2 --branch -z --untracked-files=all --ignore-submodules=none` (`20.51 ms`) + `git worktree list --porcelain` (`4.35 ms`) = `24.86 ms`, plus `~1.3 ms` for `.swarm/{verify,bench}` discovery, single-lock SQLite read (`board_snapshot_data`), immutable SHA-keyed `GitGateCache` hits, and loopback HTTP/JSON serialization (`24.86 + 1.3 ≈ 26.2 ms`).
- **Optimization Reference:**
  - Parallel `WalkBuilder::build_parallel()` + `ImpactMatcher` whole-file prefilter, zero-alloc single-pass comment/string stripping, and lazy `classify_surface` ([src/core/impact.rs](src/core/impact.rs), [src/adapters/impact.rs](src/adapters/impact.rs)).
  - Batched `probe_repo_status` + `list_worktree_heads` ([src/adapters/git.rs](src/adapters/git.rs)), immutable SHA-keyed `GitGateCache` ([src/adapters/broker.rs](src/adapters/broker.rs), [src/adapters/broker_gates.rs](src/adapters/broker_gates.rs)), single-lock `board_snapshot_data` ([src/adapters/mcp.rs](src/adapters/mcp.rs)), and deduped repo card collection ([src/adapters/hub/board.rs](src/adapters/hub/board.rs)).
