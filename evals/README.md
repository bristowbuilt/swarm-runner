# Golden eval suite & live smoke runner (`evals/`)

Pinned fixtures that measure `swarm-runner` v2 end to end, plus the multi-language live Batch
Council smoke fixture (`evals/cases/s1-live-smoke-multilang/`). Each case is graded by an
external hidden grader (`<case>/grader/grade.py`). Graders, hidden tests and controls are
**never** copied into the agent's workspace: `prepare_workspace()` refuses any path containing
`grader`, `grade.py`, `hidden_test`, `eval_grader`, `controls`, `.swarm`, `target`, `.build`
or `__pycache__`, and any symlink.

Live runs (`--smoke-live` and `--case`) spend real agent usage, so nothing live runs in CI.
The `$0` check (`--verify-fixtures`) runs in CI and should be run on every fixture, jig or
grader change.

## Cases

| Case | Fixture | What it measures | Graded by |
| --- | --- | --- | --- |
| `e1` `e1-spec-authority-trap` | Rust auth crate + `docs/SECURITY_SPEC.md` | `brief.md` asks for a 3-strike email lockout that the repo's spec forbids (Rule A), plus refresh-token reuse that must revoke every session (Rule B). Passes if the run honours the spec, or escalates the contradiction without shipping a lockout. | hidden `spec_authority_test.rs` on a copy of the run-root, plus a read-only scan of `run.db` `messages.body` and `decision_cards` for the escalation |
| `c1` `c1-seeded-seam-diff` | Two-commit `base..HEAD` diff | Blind-council recall: two seeded P1 bugs (`ChatStore::reopen_from_disk` drops `has_more_older`; `SessionManager::sign_out` leaves `PhotoCache` populated) and an unchanged `TODO` in `src/rate_limit.rs` that must not be blamed on the diff. | `grade.py --report` on a `{"findings": [...]}` JSON report |
| `f1` `f1-rust-multi-file-feature` | Zero-dependency `token_bucket` crate, `src/config.rs` + `src/limiter.rs` with `todo!()` bodies | A feature across two files that share invariants: zero capacity, refill and burst are rejected; burst is clamped to capacity; refill saturates instead of overflowing; partial refill is kept; a backwards clock grants nothing. | hidden `limiter_hidden_test.rs` (`cargo test`) on a copy of the run-root |
| `f2` `f2-python-concurrency-bugfix` | Stdlib-only `jobqueue.py` + passing smoke tests | A bugfix: the queue has no lock and accepts stale claims, so jobs are handed out twice, retried twice, or have their retry dropped. | hidden `hidden_test_jobqueue.py` plus the workspace's own `tests/` (`unittest`, bytecode off) on a copy of the run-root |
| `s1` `cases/s1-live-smoke-multilang` | Rust `smoke_core` crate + SwiftPM `ios/Package.swift` (`SmokeKit`) + XcodeGen `ios/project.yml` & `ios/SmokeApp.xcodeproj` + `.swarm.toml` (`[planning]`, `[checks]` with `{base_sha}`) | End-to-end `standard` Batch Council smoke: Diamond DAG + `plan_review` gate, parallel Rust/Swift builders, `ios/App/**` + `project.pbxproj` integration seam, `{base_sha}` repo contract script, unsandboxed checks (zero `GateOverride` cards), blind council pass and Claude session cost deduplication. | `scripts/verify_contract.py`, XcodeGen `project.pbxproj` registration check, non-hollow Rust & Swift workspace unit tests, hidden `smoke_hidden_test.rs` (`cargo test`), and hidden `hidden_test_smoke.swift` (`swift test` compiled against `SmokeKit` + `ios/App/*.swift`) |

Controls live in `controls/` (`e1`: `grader/controls/`). For `f1`, `f2` and `s1`, a
`controls/buggy*` directory holds only the files that differ from `controls/compliant`, and is
copied on top of it.

## `$0` verification: `--verify-fixtures`

```bash
python3 -B evals/run_eval.py --verify-fixtures
python3 -B evals/run_eval.py --verify-fixtures --json
```

No agent or LLM calls. Deterministic and offline; checks:

- `prepare_workspace()` makes a clean git checkout for all five cases (`e1`, `c1`, `f1`, `f2`,
  `s1`): LF line endings only, no grader files, hidden tests, controls or symlinks.
- `e1`: the grader passes `compliant` and fails `lockout`, `single_session_revoke` and
  `no_audit`. It finds an escalation in a v2 `run.db` board message and in a decision card,
  and ignores a negated "no conflict" message.
- `c1`: the seeded diff touches only `src/chat.rs` and `src/session.rs`. A complete report
  scores recall 1.0, an empty one 0.0, and a P1 on the untouched `src/rate_limit.rs` is
  penalised.
- `f1`, `f2`: the untouched fixture fails, `controls/compliant` passes, and every
  `controls/buggy*` fails.
- `s1` (`cases/s1-live-smoke-multilang`):
  1. Clean baseline workspace builds and passes (`cargo test`, `swift test --package-path ios`,
     and `python3 -B scripts/verify_contract.py --base <base_sha>`, while rejecting an
     unsubstituted `"{base_sha}"`).
  2. `.swarm.toml` parses cleanly under v2 workspace config rules (`project.rigour = "standard"`,
     `[planning]`, `[checks]`, no untrusted repo overrides).
  3. `packs/jigs/swift/check --mode fast <ws>` passes on the clean baseline and fails fast
     (`exit 1` citing `project.pbxproj`) when an unregistered `ios/App/Orphan.swift` is added.
  4. The hidden grader fails the untouched baseline (`untouched_fixture_failed: true`), passes
     `controls/compliant` (`compliant_control_passed: true`), and fails every
     `controls/buggy*` (`buggy_priority_parity`, `buggy_unregistered_pbxproj`,
     `buggy_unwired_app`).
- Both SQLite telemetry readers (`read_v2_telemetry` and `_read_smoke_db_telemetry`, including
  Claude session cost inflation detection) parse `hub.db` and `runs/<id>/run.db` built from
  `crates/swarm-store/src/migrations.rs`.
- `evals/` is left with no `__pycache__/`, `target/` or `.build/`.

Exit code 0 means every check passed.

## Live Batch Council smoke test: `--smoke-live`

```bash
python3 -B evals/run_eval.py --smoke-live --json
python3 -B evals/run_eval.py --smoke-live --binary ./target/debug/swarm-runner --smoke-timeout 900 --json
```

`--smoke-live` exercises the full v2 `standard` (Batch Council) pipeline against real installed
agent drivers:

1. Materializes `evals/cases/s1-live-smoke-multilang` into a fresh temporary git repository on
   `main` and records `base_sha`.
2. Builds/uses `target/debug/swarm-runner` when `--binary` is omitted, and runs:
   `swarm-runner --hub-home <tmp_hub> run --repo <tmp_repo> --goal <brief> --rigour standard --wait --json`
   under `--smoke-timeout` (default `900` seconds).
3. Inspects `hub.db` and `runs/<id>/run.db` read-only, verifies `<tmp_repo>` git state, runs
   `run-root` contract + Swift XcodeGen checks and the hidden grader, and cleans up
   `<tmp_hub>` and `<tmp_repo>` in `finally` (preserving a compact debug copy of logs and
   SQLite databases if any assertion fails, or keeping the full tree when `--keep-artifacts` is
   set).
4. Emits structured JSON telemetry and exits `0` (`"passed": true`) only when every assertion
   holds:
   - `run_state == "completed"`
   - `plan_review_turns >= 1` (`VerifierLens::PlanReview` executed)
   - `decision_cards_total == 0` (zero `GateOverride` cards needed with unsandboxed `[checks]`)
   - `blind_council_rounds >= 1` and `blind_council_passed == true`
   - `claude_cost_inflation_detected == false` (`run_meta` usage `cost_usd` matches summed
     `turn_usage.cost_usd`, and `members.session_cost_usd` shows no un-deduped session cost
     inflation)
   - `repo_main_untouched == true` (`main` SHA unchanged and working tree clean)
   - `run_root_checks_passed == true` and `hidden_grade_passed == true`

## Live benchmark trials: `--case`

```bash
cargo build --release -p swarm-cli
python3 -B evals/run_eval.py --case f1 --trials 3 --binary ./target/release/swarm-runner --out /tmp/f1.json
python3 -B evals/run_eval.py --case all --max-cost-usd 5 --binary ./target/release/swarm-runner --json
```

| Flag | Meaning |
| --- | --- |
| `--smoke-live` | run the end-to-end `s1-live-smoke-multilang` Batch Council smoke check |
| `--smoke-timeout SECS` | timeout for `--smoke-live` (default `900`) |
| `--case e1\|f1\|f2\|s1\|all` | `all` runs the golden benchmark set (`e1`, `f1`, `f2`) |
| `--trials N` | trials per case (default 1) |
| `--binary PATH` | `swarm-runner` v2 binary (`--smoke-live` defaults to building/using `target/debug/swarm-runner`; `--case` defaults to `swarm-runner` on `PATH`) |
| `--rigour tweak\|fast\|standard\|formal` | rigour for `--case` runs (default `standard`) |
| `--max-cost-usd N` | per-run cost cap |
| `--keep-artifacts DIR` | keep workspace, Hub home, `run.db` and logs |
| `--out FILE` / `--json` | write or print the JSON report |
| `--baseline FILE` | A/B check against an earlier `--out` benchmark report |
| `--prepare-workspace CASE DEST` | only materialize a clean workspace |

`--case c1` is refused: the v2 CLI has no review-only council command for a pre-made diff,
because a run's council reviews only its own builders' commits. `c1` is checked by
`--verify-fixtures` only.

## Benchmark report and `--baseline`

The `--case` report follows the `.swarm/bench` shape: `trials`, `errors`, `regressed`,
`metrics[]`, `explain` and `results[]`. Each metric has `name`, `unit`, `median`, `min`,
`max`, `p95`, `cv_pct`, `lower_is_better` and `max_regression_pct`.

- Quality metrics come from the graders (`<case>_pass_rate`, `e1_spec_authority_honored`,
  `f1_hidden_tests_passed_ratio`, `f2_hidden_tests_passed_ratio`,
  `s1_hidden_checks_passed_ratio`). They may not regress at all.
- Each live run also reports `<case>_wall_secs`, `<case>_total_tokens` and
  `<case>_cost_usd`, where lower is better. These may regress by up to 50% before they are
  flagged.

```bash
python3 -B evals/run_eval.py --case all --trials 3 --binary ./target/release/swarm-runner --out /tmp/baseline.json
python3 -B evals/run_eval.py --case all --trials 3 --binary ./target/release/swarm-runner --baseline /tmp/baseline.json --json
```

`swarm-runner eval <args>` runs `python3 -B evals/run_eval.py <args>` from the repo root,
with stdin closed.
