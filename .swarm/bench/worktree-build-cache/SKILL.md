# Benchmark Lever: `worktree-build-cache`

## Purpose

Measures secondary-worktree incremental Rust rebuild latency for Ticket T3 (`opt-05-worker-build-cache`), proving that propagating `.swarm.toml` `[cache]` (`CARGO_TARGET_DIR`) into live `swarm-runner` subprocesses cuts secondary-worktree incremental Rust rebuild time by **>= 60%** relative to a cold/uncached secondary-worktree rebuild.

## Workload

Each trial operates against an isolated offline Rust repository (8 local vendor dependency crates + 1 leaf crate) and `run.db` under `--state-dir` (outside the repo root), served by a real release `swarm-runner mcp-serve` binary:

1. Pre-warm the root repo's `.shared-target` once (untimed setup, mirroring a repository already compiled on `main`).
2. Create a real linked secondary git worktree (`swarm{action:"add", name:"builder-1", workspace:"share"}`).
3. On each measured trial `1..=N` (alternating cached-first / cold-first order to eliminate thermal/OS cache bias):
   - Mutate 1 line (`TRIAL_NONCE`) in the secondary worktree's `src/lib.rs`, remove `<worktree>/target`, and run `run_verification_pack{pack:"worktree-rebuild", target:"all"}` via live `mcp-serve` (`cached_worktree_rebuild_ms`). Verify `CARGO_TARGET_DIR` was propagated from `.swarm.toml`.
   - Mutate 1 line (`TRIAL_NONCE`) in the secondary worktree's `src/lib.rs` and run `cargo build --lib --offline` into a fresh empty `CARGO_TARGET_DIR` (`cold_uncached_rebuild_ms`).
   - Compute `rebuild_reduction_pct = ((cold - cached) / cold) * 100` and enforce median `>= 60%`.

## Metrics

- `cached_worktree_rebuild_ms` (ms, lower is better) — secondary-worktree incremental `cargo build --lib --offline` latency via live `swarm-runner` with `[cache] cargo_target_dir` propagation.
- `cold_uncached_rebuild_ms` (ms, lower is better) — uncached secondary-worktree `cargo build --lib --offline` control latency (representing pre-T3 unpropagated subprocesses).
- `rebuild_reduction_pct` (%, higher is better) — wall-clock reduction vs cold/uncached control (acceptance gate: `>= 60%`).

## Usage

```sh
cargo build --release --bin swarm-runner
.swarm/bench/worktree-build-cache/bench run \
  --trials 5 \
  --state-dir /tmp/bench-worktree-cache-state \
  --evidence-dir /tmp/bench-worktree-cache-ev \
  --baseline .swarm/bench/worktree-build-cache/baseline.json
```

For alternating A/B comparison against a saved baseline release binary:

```sh
.swarm/bench/worktree-build-cache/bench run \
  --trials 5 \
  --state-dir /tmp/bench-worktree-cache-state \
  --evidence-dir /tmp/bench-worktree-cache-ev \
  --binary target/release/swarm-runner \
  --compare-binary /path/to/baseline-swarm-runner
```
