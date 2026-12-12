# Benchmark Lever: `docs-and-preflight`

## Purpose

Measures end-to-end T1 (`opt-09-launch-preflight-docs-skip`) performance and correctness gates using the real compiled release `swarm-runner` binary:

1. **Docs-Only Jig Skip (`docs_only_full_check_ms`, `code_diff_full_check_ms`, `docs_skip_reduction_pct`, `docs_only_code_jig_runs`)**:
   Clean docs-only diffs (`*.md`, `docs/*.md`) skip all heavy code jigs (`0` code jigs executed, `>= 90%` wall-clock reduction) while native static/ownership/locked-spec gates still run and `force=true` or code diffs still run all code jigs.
2. **Launch-Time Preflight Fail-Fast (`dirty_root_preflight_ms`, `unwritable_cache_preflight_ms`)**:
   Dirty root checkouts and unwritable configured `[cache] cargo_target_dir` paths fail fast at launch in `< 2000ms` before spawning any agent turns.
3. **Host Cache Permission Classification (`code513_classify_ms`)**:
   `NSCocoaErrorDomain Code=513` (even when followed by >70 trailing lines) exits with code `2` and JSON `"environment_failure"` (never `"code_failure"`).

## Usage

```sh
cargo build --release --bin swarm-runner
.swarm/bench/docs-and-preflight/bench run \
  --trials 5 \
  --state-dir /tmp/bench-docs-preflight-state \
  --evidence-dir /tmp/bench-docs-preflight-ev \
  --baseline .swarm/bench/docs-and-preflight/baseline.json
```
