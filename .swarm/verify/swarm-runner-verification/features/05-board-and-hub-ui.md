# Board and Hub UI

The live board endpoint (`GET /board`) exposes structured `safety_proofs`, `verification_packs`, and `formal_checks` (with Mermaid `chart_mmd`), and the self-contained Hub UI (`GET /`) renders them into an inline `<svg>` statechart, Step-4 proof table, and verification pack feature list with zero external network dependencies (`INV-A7`).

## Sub-features

- `board-verification-payload` surfaces live `safety_proofs[]`, `verification_packs[]` (both `"features"` and `"steps"` runs normalized into `features[]`), and `formal_checks[]` (including `distinct_states`, `chart_mmd`, `report_md`, and `falsification_detail`) from `GET /board`.
- `hub-single-file-inv-a7` serves `GET /` on `swarm-runner ui` as `200 text/html` containing `renderVerificationSection` / `renderMermaidStatechartSvg` with zero unexpanded `{{...}}` placeholders and serves both `GET <hubUrl>/` and `GET <mcpUrl>/` with zero `INV-A7` forbidden literals (`http://`, `https://`, `@import`, `cdn.`, external `<link rel="stylesheet"` or `<script src=`).
- `hub-panel-rendering` executes `ui/hub/js/06c_verification_panel.js` `renderVerificationSection(liveBoard)` and `04_blocker_banner.js` `isPendingPddSpec` against live `/board` JSON, producing inline `<svg class="vf-svg">` statecharts (including bounded >500-state summary charts with `vf-tone-ok` and zero `vf-tone-bad`), `Falsified` badge + counterexample trace box, `Passed`/`Failed` pills (`errors === 0 && distinct_states > 0 && falsified && non-empty chart_mmd`), Step-4 `vf-proof-table`, and `vf-pack-card` with `vf-feature-list` (for `"features"` and `"steps"` packs), all `INV-A7` clean.

## How to get to it (user POV)

- Fetch `GET http://127.0.0.1:<mcp-port>/board` for the live JSON snapshot and `GET http://127.0.0.1:<mcp-port>/` for the local run board page.
- Open `http://127.0.0.1:<hub-port>/` (`swarm-runner ui`) and view the Run Overview verification panel (`Verification & Formal Proofs`).

## Driving it with ctl

Preconditions:

- Live `mcp-serve` and `swarm-runner ui` are running and seeded (`ctl up` + `ctl seed`), and `ctl doctor --state-dir "$STATE_DIR"` exits `0`.

- **Run Feature 05 end-to-end.** Execute `.swarm/verify/swarm-runner-verification/ctl verify 05 --state-dir "$STATE_DIR" --evidence-dir "$EVIDENCE_DIR"`. Exit code is `0` and stdout JSON reports `05-board-and-hub-ui` with `"passed": true` and `14` checks.
- **Verify live `GET /board` fields.** If `05` is run standalone without `02`–`04`, `ctl` first executes real MCP `record_signoff`, `run_verification_pack`, and `run_formal_check` calls so `/board` holds live data, then fetches `GET <mcpUrl>/board` and verifies non-empty `safety_proofs`, `verification_packs`, and `formal_checks` (`distinct_states > 0`, non-empty `chart_mmd`, and non-empty `report_md`).
- **Verify live Hub `GET /` and Board `GET /`.** `ctl` fetches `GET <hubUrl>/` (`200 text/html`, assembled verification panel hooks, zero unexpanded template placeholders, zero `INV-A7` forbidden literals) and `GET <mcpUrl>/` (`200 text/html` and zero `INV-A7` forbidden literals).
- **Verify live UI rendering via Node.js.** `ctl` loads `ui/hub/js/01_state_utils.js`, `ui/hub/js/01c_ux_glossary.js`, `ui/hub/js/06c_verification_panel.js`, and `ui/hub/js/04_blocker_banner.js` in a Node.js `vm` context, passes live `/board` JSON into `renderVerificationSection(board)`, asserts `<svg class="vf-svg"`, `vf-node`, `vf-edge`, `>Passed<`, `Falsified`, `vf-trace-box`, `vf-proof-table`, `Step 4`, `completion-gate`, `exit 0`, `vf-pack-card`, `smoke-pack`, `vf-feature-list`, `auth-flow`, `4 checks`, and zero `INV-A7` external URLs, verifies `distinct_states: 0` or empty `chart_mmd` renders `>Failed<`, verifies `steps`-parsed pack features (`step-a`, `step-b`) plus >500-state bounded summary chart (`505 distinct`, `vf-tone-ok`, zero `vf-tone-bad`), and confirms `isPendingPddSpec` tracks draft/approved/locked PDD state transitions.
- **Inspect proof artifacts.** Read `$EVIDENCE_DIR/05-board-and-hub-ui/board-and-hub-ui-proof.json`, `live-board.json`, and `rendered-verification-panel.html`; all 14 checks report `"ok": true`.

## Gotchas

- `swarm-runner ui` embeds `HUB_HTML` at compile time (`OUT_DIR/hub.html`); after editing files under `ui/hub/`, rebuild `swarm-runner` (or run with `SWARM_RUNNER_UI_DIR`) before running `ctl up` so `GET /` serves the updated bundle.
- `renderVerificationSection` returns an empty string when `safety_proofs`, `verification_packs`, and `formal_checks` are all empty; run `verify all` or let `verify 05` populate live MCP artifacts before asserting panel markup.
- Do not add `http://` or `https://` links into verification panel HTML or test fixtures rendered into the Hub page, as `INV-A7` strictly forbids external URLs in single-file Hub output.
