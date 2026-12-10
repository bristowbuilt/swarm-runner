# Formal verifier and TLC

Formal verification combines `swarm-runner doctor --json` toolchain discovery, the independent `formal-verifier` role, and the `run_formal_check` MCP tool to run real TLA+/TLC model checks, generate Mermaid statecharts, and prove invariant falsifiability against a broken variant.

## Sub-features

- `formal-doctor-probes` reports `java`, `tla2tools`, and optional `statechart` availability in `swarm-runner doctor --json` (including native auto-resolution from `~/.swarm-runner/tools/` with env overrides unset, exiting `0` even when formal tools are absent).
- `formal-role-and-path-guards` allows `formal-verifier` in `Standard` mode, admits all 7 independent verifier roles (`qa`, `visual-critic`, `tester`, `reviewer`, `seam-reviewer`, `formal-verifier`, `challenger`) on `run_formal_check`, refuses `builder` and `scout`, blocks `../` path escapes, and documents the named-only `.view.mjs` ESM export rule (never `export default`) and 500-distinct-state budget on `tools/list`.
- `formal-sany-and-view-diagnostics` refuses broken variants that fail only SANY parsing (`GateSyntax.tla`) and surfaces actual trimmed CLI errors (`statechart failed (exit 2; tool ran, not missing binary): ... exports default`) for `export default` `.view.mjs` files instead of conflating failures with `MissingTool`.
- `formal-tlc-and-falsification` runs passing TLC (`statechart` or built-in TLC `-dump dot` fallback) concurrently with broken-variant falsification via temp-file capture (`errors: 0`, `distinct_states > 0`, Mermaid `chart_mmd`, verbatim `report_md`, bounded 4-arrow summary chart fallback when `statechart` >500-state budget omits `chart.mmd`, verified `Sync commit:`) for both `broken_spec_path` (`GateBroken.tla`, `GateOver500Broken.tla`) and inline `broken_spec_content`, lets `@formal-verifier` record `whole_run: true` sign-off with Step-4 proofs, and gates the latest run on `HEAD` for `formal_verification`.

## How to get to it (user POV)

- Run `swarm-runner doctor --json --target <repo>` to verify formal toolchain readiness.
- Add a `formal-verifier` worker (`@fv-1`) in a `Standard` run and call MCP tool `run_formal_check` as any independent verifier with `spec_path`/`cfg_path` (or omit both to auto-discover a sole `.tla`/`.cfg` pair under `.swarm/formal/`), optional `view_path`/`broken_cfg_path`/`sync_commit_sha`, and `broken_spec_path` or `broken_spec_content`.
- Call `pdd{action:"record_signoff", whole_run:true, ..., safety_proofs:[...]}` as `@fv-1` and inspect `GET /board` `formal_checks[]` and `completion_gate.checks[id="formal_verification"]`.

## Driving it with ctl

Preconditions:

- Live `mcp-serve` is running and seeded (`ctl up` + `ctl seed`) with `proof_tier = "formal"`, `.swarm/formal/Gate.{tla,cfg,view.mjs}` + `GateBroken.tla` + `GateSyntax.tla` + `SKILL.md` committed in `demo-repo`, and `ctl doctor --state-dir "$STATE_DIR"` exiting `0`.
- `JAVA` and `TLA2TOOLS` are resolvable (plus optional `STATECHART_BIN`, with built-in TLC `-dump dot` fallback when absent).

- **Run Feature 04 end-to-end.** Execute `.swarm/verify/swarm-runner-verification/ctl verify 04 --state-dir "$STATE_DIR" --evidence-dir "$EVIDENCE_DIR"`. Exit code is `0` and stdout JSON reports `04-formal-verifier-and-tlc` with `"passed": true`.
- **Check formal doctor output & `tools/list` contract.** `ctl` runs `swarm-runner doctor --json --target <demo-repo>` both with `resolveFormalEnv` and with `JAVA`/`TLA2TOOLS`/`STATECHART_BIN`/`SWARM_HUB_HOME` unset (verifying native auto-resolution) with exit `0` and `java`/`tla2tools` `"available": true`, and asserts `run_formal_check` `tools/list` metadata documents named-only `.view.mjs` exports (`export default` forbidden) and the 500-distinct-state budget fallback.
- **Check role and path guards.** `ctl` verifies `@fv-1` is registered with role `formal-verifier`, confirms `@builder-1` and `@scout-1` are rejected on `run_formal_check`, and confirms `spec_path: "../escape.tla"` is rejected.
- **Check SANY syntax & bad `.view.mjs` diagnostics plus >500-state budget fallback.** `ctl` calls `run_formal_check` with `broken_spec_path: ".swarm/formal/GateSyntax.tla"` as `@fv-1` (`isError: true`), and when `statechart` is installed, confirms `GateBadView.view.mjs` (`export default`) returns `statechart failed (exit 2; tool ran, not missing binary)` with `exports default` (never `missing required formal tool`), and confirms `GateOver500.tla` (505 distinct states) preserves verbatim `report_md` alongside a 4-arrow bounded summary `chart_mmd`.
- **Check real TLC pass and broken-variant falsification.** `ctl` runs `run_formal_check` with `Gate.tla`, `Gate.cfg`, `Gate.view.mjs`, and `GateBroken.tla`, asserting `errors: 0`, `distinct_states > 0`, `states_generated > 0`, `arrow_count > 0`, `falsified: true`, non-empty `falsification_detail`, `sync_commit_sha` matching `SKILL.md`, non-empty `chart_mmd`, non-empty `report_md`, and generated `chart.mmd`/`report.md` inside `<demo-run>/formal/`. It then repeats falsification using inline `broken_spec_content`.
- **Check `@fv-1` whole-run sign-off & completion gate clearance.** `ctl` confirms `GET /board` marks `formal_verification` as `pass`, records `@fv-1` `whole_run: true` sign-off with a Step-4 TLC proof, and when all prior gates pass (as in `verify all`), confirms `@coordinator` `post_message{text:"[done] ..."}` succeeds.
- **Inspect proof artifacts.** Read `$EVIDENCE_DIR/04-formal-verifier-and-tlc/formal-tlc-proof.json` and `$EVIDENCE_DIR/04-formal-verifier-and-tlc/chart.mmd`.

## Gotchas

- Both `doctor --json` and `mcp-serve` resolve tools from `JAVA` / `TLA2TOOLS` / `STATECHART_BIN` first, then `<hub_home>/tools/` (`$SWARM_HUB_HOME` when non-empty, otherwise `~/.swarm-runner`), then Homebrew and `PATH` (`tla2tools.jar`); isolating `SWARM_HUB_HOME` without env overrides skips `~/.swarm-runner/tools/`, which is why `ctl up` pre-populates formal tool paths via `resolveFormalEnv` while `verify 04` separately tests `doctor --json` with all four env vars unset.
- `SWARM_FORMAL_TIMEOUT_SECS` (default `300`, `0` disables) bounds each formal subprocess via temp-file capture and Unix process-group kill; the completion gate evaluates only the **latest** `FormalCheckRun` matching `HEAD` (an unfalsified run keeps `formal_verification_required` blocking).
- `Sync commit:` in `.swarm/formal/SKILL.md` must resolve to a valid git commit in the target repo; an unresolvable SHA fails `run_formal_check` before TLC runs.
- On hosts without a JDK or `tla2tools.jar`, `ctl` reports `tlc_toolchain_available: false` clearly rather than silently skipping or mocking TLC.
