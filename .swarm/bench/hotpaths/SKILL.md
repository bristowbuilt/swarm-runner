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

### BEFORE Baseline (`bf2de93` release binary, 7 trials + 1 discarded warmup)

| Metric | Median (ms) | Min..Max (ms) | p95 (ms) | CV (%) |
|---|---:|---:|---:|---:|
| `impact_scan_release` | `146.91` | `146.78..151.93` | `151.93` | `1.29` |
| `board_snapshot_http` | `66.65` | `65.94..67.65` | `67.65` | `0.95` |
| `evaluate_completion_gate_mcp` | `66.07` | `65.63..67.47` | `67.47` | `0.98` |

- **BEFORE Dominant Limiters:**
  - `impact_scan_release`: CPU-bound single-core `WalkBuilder` directory walk paired with per-file target reparsing, eager `classify_surface`, and allocating comment/string stripping + lowercasing on every line of every walked file (`~147 ms` total).
  - `board_snapshot_http` & `evaluate_completion_gate_mcp`: Subprocess-bound on ~13–14 sequential `git` spawns per request (`~3.9–6.3 ms` per `git` spawn on macOS: `is-inside-work-tree`, redundant `rev-parse HEAD`, `diff --name-only`, `diff --cached`, `ls-files`, per-builder `rev-parse HEAD` + `merge-base --is-ancestor`, `rev-list`) plus repeated SQLite `lock_store()` reads (`~66 ms` total).

### AFTER Comparison (HEAD release binary vs `bf2de93`, 7 alternating A/B trials + 1 discarded warmup)

| Metric | BEFORE `bf2de93` A/B (ms) | AFTER `HEAD` A/B (ms) | Speedup | Delta | CV (%) | Baseline Limit (`15%`) |
|---|---:|---:|---:|---:|---:|---|
| `impact_scan_release` | `148.39` | `11.04` (`9.95..11.73`, p95 `11.73`) | **13.45x** | `-92.56%` | `6.59` | Pass (baseline `146.91`, `-92.49%`) |
| `board_snapshot_http` | `66.51` | `25.80` (`25.58..26.02`, p95 `26.02`) | **2.58x** | `-61.21%` | `0.65` | Pass (baseline `66.65`, `-61.28%`) |
| `evaluate_completion_gate_mcp` | `66.70` | `25.76` (`25.55..25.79`, p95 `25.79`) | **2.59x** | `-61.38%` | `0.37` | Pass (baseline `66.07`, `-61.02%`) |

- **Output Parity & Freshness Proof:**
  - `impact_report_sha256`: `0dd7453dd3b8ef3989fa2fdb24e7278547aff03fa83cc3532cb3f7cea7044cb9` — bit-for-bit identical between `bf2de93` and `HEAD` across all 7 A/B trials (`impact_report_matches_compare: true`).
  - `head_advance_freshness_passed: true` — confirmed working-tree unstaged edit + post-commit `HEAD` advance immediately update both `GET /board` and `verify {"action":"status"}` with zero stale cache.
  - Hygiene: `errors: 0`, `leaked_processes: 0`, `regressed: false`, clean `git status`.
- **AFTER Dominant Limiter Shift:**
  - `impact_scan_release`: shifted from single-core per-line string parsing (`~148 ms`) to OS binary launch/dyld overhead (`swarm-runner --version` = `4.10 ms` baseline) plus bounded worker startup and page-cache file scanning (`~6.9 ms` scan work).
  - `board_snapshot_http` & `evaluate_completion_gate_mcp`: shifted from ~13–14 sequential `git` spawns (`~66.5 ms`) to one fresh `git status --porcelain=v2 --branch -z`, one `git worktree list --porcelain` (only when separate builder worktrees exist), local `.swarm/{verify,bench}` discovery, batched single-lock SQLite reads, and SHA-keyed immutable git cache hits (`GitGateCache`) with loopback HTTP/JSON serialization.
- **Optimization Reference:**
  - Parallel `WalkBuilder::build_parallel()` + `ImpactMatcher` whole-file prefilter, zero-alloc single-pass comment/string stripping, and lazy `classify_surface` ([src/core/impact.rs](src/core/impact.rs), [src/adapters/impact.rs](src/adapters/impact.rs)).
  - Batched `probe_repo_status` + `list_worktree_heads` ([src/adapters/git.rs](src/adapters/git.rs)), immutable SHA-keyed `GitGateCache` ([src/adapters/broker.rs](src/adapters/broker.rs), [src/adapters/broker_gates.rs](src/adapters/broker_gates.rs)), single-lock `board_snapshot_data` ([src/adapters/mcp.rs](src/adapters/mcp.rs)), and deduped repo card collection ([src/adapters/hub/board.rs](src/adapters/hub/board.rs)).
