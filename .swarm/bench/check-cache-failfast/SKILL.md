# Benchmark Lever: `check-cache-failfast`

## Purpose

Measures end-to-end MCP verification latency and redundant execution counts for Ticket 02 (`opt/02-check-cache-failfast`):

1. **Tree-SHA Jig Cache Reuse**: identical git trees reuse verified passing jig executions across `swarm{action:"own"}`, `record_signoff`, and post-FF-merge root `run_check{mode:"full"}`, while native static checks, ownership fences, and locked-spec verification ALWAYS execute live (`<50ms`).
2. **Fail-Fast Static / Locked-Spec Short-Circuit**: `run_check` short-circuits slow build/test jigs (`0` jig executions, `<100ms`) whenever fast native static checks or locked-spec checks fail.
3. **Commit-Keyed `run_spec_tests` Cache**: repeated `verify{action:"run_spec_tests"}` calls on clean commits (cross-verifier and post-FF-merge root) reuse passing results while recording per-actor proofs and honoring `force=true` and dirty-tree bypasses.

## Workload

Each trial operates against an isolated git repository and `run.db` under `--state-dir` (outside the repo root), served by a real release `swarm-runner mcp-serve` binary with a deterministic `2.5s` build-test jig and `1.0s` locked PDD spec test:

1. **Cache Reuse Phase (`cache_reuse_total_ms`)**:
   - Advance `builder-1` to a fresh clean commit, warm the tree with initial `builder-1` `run_check{mode:"full"}` and `qa-1` `verify{action:"run_spec_tests"}`.
   - Call `swarm{action:"own"}` to expand `builder-1`'s `owned_paths`, then time `reviewer-1` `run_check{mode:"full", member:"builder-1"}` (`post_own_check_ms`).
   - Sign off `builder-1` (`record_signoff`, FF-merging to `main`), then time `coordinator` root `run_check{mode:"full"}` (`post_ff_merge_root_check_ms`).
   - Time repeated `verify{action:"run_spec_tests"}` from `reviewer-1` (on `builder-1`) and `qa-1` (on FF-merged `coordinator` root) (`repeated_spec_tests_ms`).
2. **Fail-Fast Phase (`static_failfast_ms`, `locked_spec_failfast_ms`)**:
   - Introduce a bare `#[allow(dead_code)]` static finding in `builder-1`, time `run_check{mode:"full"}`, assert `code_failure`.
   - Introduce a locked-spec tamper on `tests/locked_spec.rs`, time `run_check{mode:"full"}`, assert `code_failure`.
3. **Freshness & Invalidation Proof**:
   - Verify 1-byte tracked file change invalidates jig cache (`+1` jig run).
   - Verify `force=true` bypasses both `run_check` jig cache (`+1` jig run) and `verify{action:"run_spec_tests"}` cache (`+1` spec run).
   - Verify an ownership fence violation on an already-warm cached tree returns `code_failure` with `0` jig executions (never a false pass).

## Metrics

- `cache_reuse_total_ms` (ms, lower is better) — combined post-`swarm.own` + post-FF-merge root `run_check` + 2x repeated `run_spec_tests` latency.
- `post_own_check_ms` (ms, lower is better) — single post-`swarm.own` cache-hit `run_check` latency (target `< 150ms`).
- `post_ff_merge_root_check_ms` (ms, lower is better) — single post-FF-merge root cache-hit `run_check` latency (target `< 150ms`).
- `repeated_spec_tests_ms` (ms, lower is better) — cross-verifier + post-FF-merge root repeated `run_spec_tests` latency.
- `static_failfast_ms` (ms, lower is better) — static-finding fail-fast `run_check` latency (target `< 100ms`, `>= 95%` reduction).
- `locked_spec_failfast_ms` (ms, lower is better) — locked-spec failure fail-fast `run_check` latency (target `< 100ms`, `>= 95%` reduction).
- `reuse_phase_jig_runs` (count, lower is better) — total jig executions across initial + post-`own` + signoff + post-FF-merge root (ideal: `1`).
- `failfast_jig_runs` (count, lower is better) — jig executions during static + locked-spec failures (ideal: `0`).
- `repeated_spec_test_runs` (count, lower is better) — spec-test executions during 2x repeated clean-commit `run_spec_tests` (ideal: `0`).

## Usage

```sh
cargo build --release --bin swarm-runner
.swarm/bench/check-cache-failfast/bench run \
  --trials 5 \
  --state-dir /tmp/bench-check-cache-state \
  --evidence-dir /tmp/bench-check-cache-ev \
  --baseline .swarm/bench/check-cache-failfast/baseline.json
```

For alternating A/B comparison against a saved baseline binary:

```sh
.swarm/bench/check-cache-failfast/bench run \
  --trials 5 \
  --state-dir /tmp/bench-check-cache-state \
  --evidence-dir /tmp/bench-check-cache-ev \
  --binary target/release/swarm-runner \
  --compare-binary /Users/georgebristowii/.swarm-runner/opt-tickets/swarm-runner-main-after-01
```
