# Benchmark Lever: `hub-check-jobs`

## Purpose

Measures end-to-end Hub-proxied (`POST /runs/{repo_id}/{run_id}/mcp`) check checkpoint/resume, concurrent caller deduplication, `record_signoff` in-flight joining, and shared build-lock contention against a real `swarm-runner ui` Hub release binary.

This lever reproduces the #1 trace bottleneck observed across 6 of 7 post-GH#56B Hub swarms: when `forward_to_run_router` rebuilds `build_mcp_router(broker)` with a fresh `CheckJobRegistry::default()` on every HTTP request, `job_id` polling fails with `unknown check job_id` and concurrent `run_check` / `record_signoff` calls spawn overlapping duplicate builds that contend on shared build locks (`.cargo-lock` / Xcode DerivedData).

## Workload

Each trial operates against an isolated git repository and Hub home under `--state-dir` (outside the repo root), with two linked `share`-worktree builders (`builder-1`, `builder-2`), `reviewer-1`, and `qa-1`, and a deterministic `1.8s` atomic-lock-contending jig (with `wait_secs = 1`, matching the ~1.8x–2.5x ratio of real `cargo test` / `xcodebuild` runs against the 90–120s wait window):

1. **Phase 1 (`hub_builder1_verify_ms`)**: `builder-1` advances to a fresh clean commit; `builder-1` (`run_check`), `reviewer-1` (`run_check{member:"builder-1"}` at +150ms), and `qa-1` (`verify{action:"record_signoff", approved:true, member:"builder-1"}` at +300ms, merging `builder-1` into `main`) verify the commit concurrently through Hub `/runs/{repo_id}/{run_id}/mcp`.
2. **Phase 2 (`hub_builder2_verify_ms`)**: `builder-2` advances to a fresh clean commit on disjoint files and runs the same concurrent builder + reviewer + QA sign-off workflow (merging `builder-2` into `main`).
3. **Phase 3 (`hub_coordinator_gate_ms`)**: `coordinator` runs the mandatory post-merge `run_check{mode:"full"}` on `main` required by the completion gate.

## Metrics

- `hub_workflow_total_ms` (ms, lower is better) — total Phase 1 + Phase 2 + Phase 3 wall-clock duration.
- `hub_builder1_verify_ms` (ms, lower is better) — Phase 1 concurrent verification + sign-off duration.
- `hub_builder2_verify_ms` (ms, lower is better) — Phase 2 concurrent verification + sign-off duration.
- `hub_coordinator_gate_ms` (ms, lower is better) — Phase 3 coordinator post-merge full check duration.
- `jig_executions_per_trial` (count, lower is better) — total jig runs spawned per trial (theoretical minimum: `3`).
- `unknown_job_id_errors` (count, lower is better) — `unknown check job_id` MCP errors per trial (ideal: `0`).

## Usage

```sh
cargo build --release --bin swarm-runner
.swarm/bench/hub-check-jobs/bench run \
  --trials 5 \
  --state-dir /tmp/bench-hub-check-state \
  --evidence-dir /tmp/bench-hub-check-ev \
  --baseline .swarm/bench/hub-check-jobs/baseline.json
```

For alternating A/B comparison against a saved baseline binary:

```sh
.swarm/bench/hub-check-jobs/bench run \
  --trials 5 \
  --state-dir /tmp/bench-hub-check-state \
  --evidence-dir /tmp/bench-hub-check-ev \
  --binary target/release/swarm-runner \
  --compare-binary /path/to/swarm-runner-before
```
