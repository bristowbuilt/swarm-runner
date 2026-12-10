# Craft Playbook: Explain the Number

Apply before you run a benchmark and before you trust, report, or act on any measured speedup, regression, latency, or throughput number. Find what limits it and prove it measured the real work.

## Before you run
- **Write the claim and decision threshold first.** State the sentence you would ship, the effect size that changes the decision, and the noise floor. Stop when run-to-run spread exceeds the effect.
- **Name the dominant limiter from measurement.** Profile or inspect counters during a separate non-reported run (`top`/`pidstat`, runtime CPU profiler, I/O wait, syscall counts) and map the hotspot to source. Guessing from code is never a limiter.

## The seven benchmark-checklist questions
Vet every reported number with evidence from a run:
1. **Why not double?** Identify the dominant resource or code path bounding the run (and check the load generator so it is not what saturated).
2. **Was it tuned?** Run every side like production: release builds, production flags/env, realistic batching/transactions/pools, matching warm or cold caches, and identical versions/data. Untuned defaults compare configs, not code.
3. **Did it break limits?** Check the arithmetic: bytes/sec against disk and network bandwidth, ops/sec times work per op against cores, and time saved against the changed piece's share (Amdahl's law). A result past physical limits measured a cache, no-op, or bug.
4. **Did it error?** Require `errors == 0` and verify output correctness, not just presence. Fast rejections and slow retries both corrupt timings.
5. **Does it reproduce?** Run at least 5 alternating trials (`A, B, A, B, ...`) and report `median`, `min`, `max`, `p95`, and `CV%`. A gap smaller than run-to-run variation is no measurable difference.
6. **Does it matter?** Pair micro results with the end-to-end user path at realistic data size and concurrency, showing the micro share of the whole.
7. **Did it even happen?** Confirm the real work ran inside the timed region (requests reached the server, rows wrote, bytes read, results consumed—no lazy iterators, unawaited futures, or JIT-elided dead code).

## Running benchmarks in swarm-runner
- Execute repo-local `<repo>/.swarm/bench/<name>/bench` through `run_benchmark` (never ad-hoc one-offs) using isolated temp state outside the repo working tree.
- Require clean teardown, `0` leaked PIDs, clean `git status`, `>= 5` trials, `errors == 0`, and no baseline regression beyond threshold.
- Record structured `ExplainTheNumber` notes (`workload`, `dominant_limiter`, `measurement_hygiene`) alongside every recorded benchmark run. If you cannot name the limiter or rule out errors/no-ops, call the result inconclusive.
