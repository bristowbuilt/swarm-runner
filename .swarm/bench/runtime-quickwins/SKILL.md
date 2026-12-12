# Benchmark Lever: `runtime-quickwins`

## Purpose

Measures Ticket T2 (`opt-10-runtime-quickwins`) improvements end to end against a real release `swarm-runner` binary:
1. **Compact MCP Payloads**: `>= 75%` byte reduction on combined `verify{action:"status"}` + `run_check` JSON-RPC envelopes over a 50-proof ledger, plus omitting redundant `structuredContent` on large `include_history: true` responses.
2. **Async `target/` Teardown**: `< 2s` blocking post-`[done]` to `status=completed` Hub teardown latency on a 20,000-file mock `target/` worktree (`>= 90%` reduction vs synchronous `git worktree remove`) with `0` leaked `.git/swarm-trash` directories after background drain.

## Workload

1. **MCP Payload Compaction (`swarm-runner mcp-serve`)**: Seeds a 50-proof `verification_ledger` (45 historical commits + 5 HEAD proofs) in an isolated git repo and `run.db` under `--state-dir` (outside repo root), calls live `verify{action:"status"}` and `run_check{mode:"full", run_jigs:false}`, verifies `include_history: true` omits `structuredContent`, and compares live JSON-RPC byte count against the uncompacted legacy baseline.
2. **Post-`[done]` Async `target/` Teardown (`swarm-runner ui`)**: Launches a real isolated Hub with a local mock ACP provider, runs a Fast-tier swarm with a `workspace:"share"` builder populated with 20,000-file git-ignored `target/` + 20,000-file `node_modules/` directories, times `[done]` -> `status=completed`, confirms `.git/swarm-trash` drains to `0` leftover directories, and compares against synchronous `git worktree remove` on an identical worktree in alternating order.

## Metrics

- `mcp_combined_envelope_bytes` (bytes, lower is better) — live `verify{action:"status"}` + `run_check` JSON-RPC bytes on a 50-proof ledger.
- `mcp_payload_reduction_pct` (%, higher is better) — byte reduction vs legacy uncompacted envelope (gate: `>= 75%`).
- `post_done_teardown_ms` (ms, lower is better) — live Hub post-`[done]` blocking teardown latency to `completed` (gate: `< 2000ms`).
- `sync_worktree_remove_ms` (ms, lower is better) — matched synchronous `git worktree remove` control on 20,000 mock `target/` files.
- `teardown_reduction_pct` (%, higher is better) — blocking latency reduction vs synchronous control (gate: `>= 90%`).

## Usage

```sh
cargo build --release --bin swarm-runner
.swarm/bench/runtime-quickwins/bench run \
  --trials 5 \
  --state-dir /tmp/bench-runtime-quickwins-state \
  --evidence-dir /tmp/bench-runtime-quickwins-ev \
  --baseline .swarm/bench/runtime-quickwins/baseline.json
```
