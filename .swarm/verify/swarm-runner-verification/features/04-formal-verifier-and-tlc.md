# Formal verifier and TLC

Formal verification combines `swarm-runner doctor --json` toolchain discovery, the independent `formal-verifier` role, and the `run_formal_check` MCP tool to run real TLA+/TLC model checks, generate Mermaid statecharts, and prove invariant falsifiability against a broken variant.

## Sub-features

- `formal-doctor-probes` reports `java`, `tla2tools`, and `statechart` availability in `swarm-runner doctor --json`.
- `formal-role-and-path-guards` allows `formal-verifier` in `Standard` mode, refuses `builder` and `scout` callers on `run_formal_check`, and blocks `../` path escapes.
- `formal-sany-rejection` refuses a broken variant that only fails SANY parsing (`GateSyntax.tla`) instead of violating an invariant.
- `formal-tlc-and-falsification` runs real TLC + `statechart` on `Gate.tla` (`errors: 0`, `distinct_states > 0`, Mermaid `chart_mmd`, verified `Sync commit:`), proves falsification via both `broken_spec_path` (`GateBroken.tla`) and inline `broken_spec_content`, and satisfies the `formal_verification` completion gate.

## How to get to it (user POV)

- Run `swarm-runner doctor --json --target <repo>` to verify formal toolchain readiness.
- Add a `formal-verifier` worker (`@fv-1`) in a `Standard` run and call MCP tool `run_formal_check` with `spec_path`, `cfg_path`, optional `view_path`, and `broken_spec_path` or `broken_spec_content`.
- Inspect `GET /board` `formal_checks[]` and `completion_gate.checks[id="formal_verification"]`.

## Driving it with ctl

Preconditions:

- Live `mcp-serve` is running and seeded (`ctl up` + `ctl seed`) with `proof_tier = "formal"`, `.swarm/formal/Gate.{tla,cfg,view.mjs}` + `GateBroken.tla` + `GateSyntax.tla` + `SKILL.md` committed in `demo-repo`, and `ctl doctor --state-dir "$STATE_DIR"` exiting `0`.
- `JAVA`, `TLA2TOOLS`, and `STATECHART_BIN` are resolvable (via environment or default host paths).

- **Run Feature 04 end-to-end.** Execute `.swarm/verify/swarm-runner-verification/ctl verify 04 --state-dir "$STATE_DIR" --evidence-dir "$EVIDENCE_DIR"`. Exit code is `0` and stdout JSON reports `04-formal-verifier-and-tlc` with `"passed": true`.
- **Check formal doctor output.** `ctl` runs `swarm-runner doctor --json --target <demo-repo>` and asserts exit `0` with `java`, `tla2tools`, and `statechart` all `"available": true`.
- **Check role and path guards.** `ctl` verifies `@fv-1` is registered with role `formal-verifier`, confirms `@builder-1` and `@scout-1` are rejected on `run_formal_check`, and confirms `spec_path: "../escape.tla"` is rejected.
- **Check SANY syntax rejection.** `ctl` calls `run_formal_check` with `broken_spec_path: ".swarm/formal/GateSyntax.tla"` as `@fv-1` and asserts `isError: true`.
- **Check real TLC pass and broken-variant falsification.** `ctl` runs `run_formal_check` with `Gate.tla`, `Gate.cfg`, `Gate.view.mjs`, and `GateBroken.tla`, asserting `errors: 0`, `distinct_states > 0`, `arrow_count > 0`, `falsified: true`, non-empty `falsification_detail`, `sync_commit_sha` matching `SKILL.md`, non-empty `chart_mmd`, and generated `chart.mmd`/`report.md` inside `<demo-run>/formal/`. It then repeats falsification using inline `broken_spec_content`.
- **Check completion gate clearance.** `ctl` confirms `GET /board` marks `formal_verification` as `pass` and, when all prior gates are satisfied (as in `verify all`), confirms `@coordinator` `post_message{text:"[done] ..."}` succeeds.
- **Inspect proof artifacts.** Read `$EVIDENCE_DIR/04-formal-verifier-and-tlc/formal-tlc-proof.json` and `$EVIDENCE_DIR/04-formal-verifier-and-tlc/chart.mmd`.

## Gotchas

- `mcp-serve` resolves `JAVA`, `TLA2TOOLS`, and `STATECHART_BIN` from its own process environment (or `$SWARM_HUB_HOME/tools/`); `ctl up` passes those variables when launching `mcp-serve`.
- `Sync commit:` in `.swarm/formal/SKILL.md` must resolve to a valid git commit in the target repo; an unresolvable SHA fails `run_formal_check` before TLC runs.
- On hosts without a JDK or `tla2tools.jar`, `ctl` reports `tlc_toolchain_available: false` clearly rather than silently skipping or mocking TLC.
