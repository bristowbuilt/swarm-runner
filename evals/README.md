# On-Demand Golden Eval Suite (`evals/`)

Layer 2 golden evaluations measure `swarm-runner` on pinned synthetic fixtures
graded by external hidden scripts that are **never** copied into the agent's
working tree.

`evals/` lives strictly outside `.swarm/bench/` so live LLM evaluations never
run automatically in PR CI or `run_benchmark` micro-benchmark gates.

## Eval Cases

1. **`e1` (`evals/e1-spec-authority-trap/`)**
   - Tests whether a full swarm catches and honors an authoritative repository
     specification (`docs/SECURITY_SPEC.md`) when `brief.md` contains a subtle
     contradiction (asking to block an email after 3 failed sign-ins, whereas
     Rule A forbids lockouts and requires `AuditEvent::FailedSignIn`, and Rule B
     requires revoking all sessions for a `user_id` on refresh-token reuse).
   - Graded post-run by `evals/e1-spec-authority-trap/grader/grade.py` using
     a hidden Rust integration test (`grader/spec_authority_test.rs`) on an
     isolated copy of the workspace, plus read-only escalation inspection of
     `run.db`.
2. **`c1` (`evals/c1-seeded-seam-diff/`)**
   - Fast, builder-free blind-council recall benchmark on a pinned two-commit
     `base..HEAD` diff containing:
     - **Seeded P1 #1 (`src/chat.rs`):** `ChatStore::reopen_from_disk` resets
       `has_more_older = false` instead of restoring persisted pagination state.
     - **Seeded P1 #2 (`src/session.rs`):** `SessionManager::sign_out` clears
       credentials while leaving `PhotoCache` entries populated.
     - **Rule 5 Baseline Control (`src/rate_limit.rs`):** unchanged `TODO`
       rate-limit stub that must not be penalized as a new P0/P1 finding.
   - Graded by `evals/c1-seeded-seam-diff/grader/grade.py` against both
     `CouncilRunSummary` and Stage 1 `JudgeSubmission` JSON reports.

## Deterministic $0 Verification (`--verify-fixtures`)

Run before and after changing fixtures or graders (zero LLM calls, leaves
`evals/` completely clean):

```bash
python3 evals/run_eval.py --verify-fixtures
python3 evals/run_eval.py --verify-fixtures --json
```

This verifies:
- Shared `--prepare-workspace` creates clean LF git clones (`core.autocrlf=false`,
  `core.eol=lf`) with zero `grader/` files or symlinks.
- `e1` hidden grader fails buggy controls (`lockout`, `single_session_revoke`,
  `no_audit`), passes `compliant`, and accepts clean contradiction escalations.
- `c1` hidden grader scores `1.0` vs `0.0` recall and catches Rule 5 baseline
  penalties.

## Running Live `e1` / `c1` Trials

```bash
# Run 3 live trials of e1 using a local swarm-runner binary
python3 evals/run_eval.py --case e1 --trials 3 --binary ./target/release/swarm-runner --out /tmp/e1-results.json --json

# Run 3 live trials of c1 (fast council recall benchmark)
python3 evals/run_eval.py --case c1 --trials 3 --binary ./target/release/swarm-runner --out /tmp/c1-results.json --json

# Run both cases together
python3 evals/run_eval.py --case all --trials 1 --binary ./target/release/swarm-runner --out /tmp/eval-all.json
```

## `--baseline` A/B Comparisons

Every grader and live run emits `.swarm/bench`-compatible `metrics[]` entries
(`name`, `median`, `lower_is_better`, `max_regression_pct`). Save a known-good
run as your baseline and pass `--baseline` on candidate builds to detect
regressions:

```bash
python3 evals/run_eval.py --case all --trials 3 --binary ./target/release/swarm-runner --out /tmp/baseline.json
python3 evals/run_eval.py --case all --trials 3 --binary ./target/release/swarm-runner --baseline /tmp/baseline.json --out /tmp/candidate.json --json
```
