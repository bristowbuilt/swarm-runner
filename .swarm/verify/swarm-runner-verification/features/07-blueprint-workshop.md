# Blueprint Workshop & Day-0 Project Init

The Blueprint Architecture Workshop guides greenfield and feature projects from day-0 repository initialization (`swarm-runner init` and Hub `+ New` / `POST /api/repos/create`) through structured Blueprint specs, independent adversarial architecture challenges, locking, atomic materialization (`.swarm.toml`, `.swarm/specs/<slug>.md`, and Wave-linked Batch briefs), and 1-click DAG-prewired Wave staging in the Hub UI and `hub-mcp` stdio server, while keeping the assembled Hub UI 100% self-contained (`INV-A7`).

## Sub-features

- `cli-project-init` runs `swarm-runner init <path> --name <slug> --json` to create a brand-new git repository with `.gitignore`, `README.md`, `.swarm/advisor.md`, and an initial commit, while rejecting non-empty or existing git directories with clean rollback.
- `hub-create-repo` calls `POST /api/repos/create` on live `swarm-runner ui` to initialize and register a greenfield project (`201 Created`) and rejects non-empty directories (`400 Bad Request`).
- `hub-mcp-blueprints` drives `swarm-runner hub-mcp` over stdio JSON-RPC (`initialize`, `tools/list` with 9 strictly flat-schema tools including `hub_repos(create)` and `hub_blueprints`, plus end-to-end `create` -> `get` -> `lock` -> `materialize` against the live Hub).
- `materialized-bootstrap-and-board` confirms materialized `.swarm.toml`, `.swarm/specs/<slug>.md`, clean bootstrap commit, and Wave-linked `BriefProposal` cards with resolved `depends_on_brief_ids` on `GET /api/board`.
- `hub-ui-blueprint-workshop-inv-a7` fetches live `GET /` on `swarm-runner ui` and verifies `+ New`, `#new-project-form`, `#blueprint-drawer`, `renderBlueprintChatCard`, `renderKanbanBlueprintCard`, `openBlueprintDrawer`, `stageBlueprintWave`, zero unexpanded placeholders, and zero `INV-A7` forbidden literals (`http://`, `https://`, `@import`, `cdn.`).

## How to get to it (user POV)

- Run `swarm-runner init <path> [--name <name>] [--register] [--json]` in a terminal to create a day-0 greenfield repository.
- Open the Hub (`swarm-runner ui`), click **+ New** in the sidebar to create and register a new project, use the **Blueprint** starter chip or inline chat cards to open the 4-tab **Blueprint Drawer** (Spec, Rules `.swarm.toml`, Challenge Report, Batch Plan), lock and materialize a Blueprint, and click **Stage Wave N in Batch** to pre-wire the Kanban Batch DAG.
- Connect an external MCP orchestrator via `swarm-runner hub-mcp` and invoke `hub_repos(action: "create")` and `hub_blueprints(action: "create" | "get" | "update" | "challenge" | "address_findings" | "lock" | "materialize" | "dismiss")`.

## Driving it with ctl

Preconditions:

- Live `mcp-serve` and `swarm-runner ui` are running and seeded (`ctl up` + `ctl seed`), and `ctl doctor --state-dir "$STATE_DIR"` exits `0`.

- **Run Feature 07 end-to-end.** Execute `.swarm/verify/swarm-runner-verification/ctl verify 07 --state-dir "$STATE_DIR" --evidence-dir "$EVIDENCE_DIR"`. Exit code is `0` and stdout JSON reports `07-blueprint-workshop` with `"passed": true`.
- **Verify `swarm-runner init` CLI.** `ctl` invokes `<binary> init <tmp>/cli-greenfield --name cli-greenfield --json`, confirming exit code `0`, valid initial commit, `.gitignore`, `README.md`, and `.swarm/advisor.md`, then confirms re-running against the non-empty directory fails cleanly.
- **Verify `POST /api/repos/create`.** `ctl` posts a fresh temp directory under `$STATE_DIR` to `<hubUrl>/api/repos/create` (`201 Created`) and verifies a duplicate non-empty path returns `400`.
- **Verify `hub-mcp` `hub_blueprints` lifecycle.** `ctl` drives `<binary> hub-mcp --hub-url <hubUrl>` over stdio JSON-RPC, asserting `tools/list` returns 9 flat-schema tools (zero `$ref`/`oneOf`/`anyOf`/`allOf`), and runs `hub_blueprints` `create`, `get`, `lock` (`force: true`), and `materialize` (`apply_to_disk: true`, `commit_bootstrap: true`), then checks `.swarm.toml`, `.swarm/specs/<slug>.md`, clean git status, and Wave-linked cards on `GET <hubUrl>/api/board`.
- **Verify live Hub UI `GET /` & `INV-A7`.** `ctl` fetches `GET <hubUrl>/` (`200 text/html`), asserting Blueprint Drawer & `+ New` form DOM hooks, Blueprint JS functions, zero unexpanded template placeholders, and zero `INV-A7` external URLs/CDN literals.
- **Inspect proof artifacts.** Read `$EVIDENCE_DIR/07-blueprint-workshop/blueprint-workshop-proof.json`; all checks report `"ok": true`.

## Gotchas

- `swarm-runner ui` embeds `HUB_HTML` at compile time (`OUT_DIR/hub.html`); rebuild `swarm-runner` after editing `ui/hub/**` before running `ctl up`.
- Always create temporary test projects strictly inside `$STATE_DIR` (never inside the repository worktree) and remove any registered temp repo from the live Hub in cleanup so `git status` remains clean.
- When `pr_per_swarm` is enabled or a repo has uncommitted changes, `materialize` intentionally writes zero files to disk and embeds `.swarm.toml` and `.swarm/specs/<slug>.md` in Wave 1's brief; Feature 07 tests clean local bootstrap on a freshly created repo where `pr_per_swarm` defaults to `false`.
