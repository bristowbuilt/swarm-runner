# Craft playbooks

Craft playbooks inject targeted engineering discipline (`prove-it-works`, `build-the-lever`, `blast-radius`, `verification-lever`) into rendered worker prompts using 3-tier precedence across the 3 Verification v2 presets (`fast`, `standard`, `formal`) and 4 active verifier roles (`reviewer`, `qa`, `visual-critic`, `formal-verifier`), while excluding roles and modes where playbooks add noise.

## Sub-features

- `playbooks-3tier` resolves roles and playbooks in strict order: `<repo>/.swarm/{roles,principles}/` (Tier 1) > `SWARM_RUNNER_PACKS/{roles,principles}/` (Tier 2) > embedded binary assets (Tier 3).
- `playbooks-role-routing` delivers `prove-it-works` across active roles (with named-only `.view.mjs` exports and `verify` MCP tool guidance), `build-the-lever` to `builder`/`spec-author`, `verification-lever` to `qa`/`coordinator`/`visual-critic` on `standard`/`formal` (with `"features"`/`"steps"` `summary.json` guidance), and `blast-radius` to `reviewer`/`formal-verifier`; legacy presets (`none` -> `fast`, `contract`/`stateful` -> `standard`) and deleted role names (`seam-reviewer`/`spec-challenger` -> `reviewer`, `tester`/`challenger` -> `qa`) parse as backward-compatible aliases.
- `role-persona-ergonomics` injects formal role separation and Verification v2 contracts: `coordinator` spawns only the 4 active verifier roles (`@reviewer`, `@qa`, `@visual-critic`, `@formal-verifier`, never `@seam-reviewer`), requires single-ticket Step-4 blast-radius proofs via `@reviewer` (`workspace: "inherit"`) and `verify{action:"record_blast_radius"}`, triggers `@formal-verifier` (`workspace: "inherit"`) on `formal` runs or `.swarm/formal/**` diffs (never assigning `.swarm/formal/**` to `@builder`), `reviewer` owns whole-run seam & single-ticket Step-4 audits (`impact_scan`, `verify{action:"record_blast_radius"}`, `verify{action:"record_signoff"}`), `formal-verifier` enforces named-only `.view.mjs` + 500-state budget, and `spec-author` documents in-place revise/`supersedes`/`withdraw_spec`.
- `playbooks-exclusions` omits `## Craft playbooks` for `ProofTier::Fast` (and legacy alias `none`), `WorkflowMode::QuickFix`, `scout` (read-only), `mechanic`, and `helper`.

## How to get to it (user POV)

- Run `swarm-runner run` / `swarm-runner resume` (live workers receive composed `## Craft playbooks` automatically based on active `proof_tier` and `workflow_mode`).
- Run `swarm-runner render-prompt --target <repo> --role <role> --name <name> --brief <brief>` in a terminal.
- Configure `[project] proof_tier` (`fast`, `standard`, or `formal`) in `<repo>/.swarm/project.toml` or `.swarm.toml`.
- Override a role persona or playbook locally under `<repo>/.swarm/{roles,principles}/<name>.md` or via `SWARM_RUNNER_PACKS`.

## Driving it with ctl

Preconditions:

- Isolated stack is up and seeded (`ctl up` + `ctl seed`) and `ctl doctor --state-dir "$STATE_DIR"` exits `0`.
- `EVIDENCE_DIR` is outside `STATE_DIR`.

- **Run Feature 01 end-to-end.** Execute `.swarm/verify/swarm-runner-verification/ctl verify 01 --state-dir "$STATE_DIR" --evidence-dir "$EVIDENCE_DIR"`. Exit code is `0` and stdout JSON reports `01-craft-playbooks` with `"passed": true` and `17` checks.
- **Verify 3-tier precedence & embedded playbook contracts.** `ctl` runs `swarm-runner render-prompt --role builder` against disposable repos under `$STATE_DIR/f01-work` configured with `proof_tier = "standard"`: first with an empty `SWARM_RUNNER_PACKS` (proving Tier-3 embedded fallback contains `Prove It Works`, `Build the Lever`, named-only `.view.mjs` forbidding `export default`, and `verify{action:"run_spec_tests"}` / `verify{action:"record_blast_radius"}`), then with a Tier-2 sentinel file (proving Tier 2 beats Tier 3), then with a `.swarm/principles/prove-it-works.md` Tier-1 sentinel file (proving Tier 1 beats Tier 2 and Tier 3).
- **Verify 3-preset / 4-verifier-role routing, legacy aliases & Tier-3 persona contracts.** `ctl` runs `render-prompt` for `qa` on `fast` (zero playbooks), `qa` on `standard` (includes `Prove It Works`, `Verification Lever`, and `"steps"` `summary.json` guidance), `reviewer` on `standard` (includes `Prove It Works`, `Blast Radius`, `impact_scan`, `including single-ticket runs`, `verify{action:"record_blast_radius"`, and `verify{action:"record_signoff"`), `formal-verifier` on `formal` (includes `Blast Radius`, `workspace: "inherit"`, named-only `.view.mjs`, and `500`-state budget notes), `coordinator` on `formal` (includes `@reviewer`, `@qa`, `@visual-critic`, `@formal-verifier`, zero `seam-reviewer`, `Never assign \`.swarm/formal/**\` to \`@builder\``, `including single-ticket runs`, `verify{action:"status"}`, `verify{action:"record_blast_radius"`, `withdraw_spec`, and `Verification Lever`), and `spec-author` on `formal` (includes `supersedes`, `withdraw_spec`, and `Build the Lever`). It also verifies legacy presets (`none` -> `fast`, `contract`/`stateful` -> `standard`) and deleted role names (`seam-reviewer` -> `reviewer`, `tester` -> `qa`) resolve cleanly.
- **Verify `Fast`, `Scout`, `Mechanic`, `Helper`, and `QuickFix` exclusions.** `ctl` confirms `## Craft playbooks` is absent for `builder` on `proof_tier = "fast"`, `scout` on `formal` (with `You are read-only` present), `mechanic` on `standard`, and `helper` on `standard`, and executes the targeted `QuickFix` routing test (`core::packs::tests::principle_routing_excludes_quick_fix_fast_and_scout`) to verify `WorkflowMode::QuickFix` returns an empty playbook set.
- **Inspect proof artifact.** Read `$EVIDENCE_DIR/01-craft-playbooks/render-prompt-proof.json` and `$EVIDENCE_DIR/summary.json`; all 17 checks report `"ok": true`.

## Gotchas

- Tier-3 packs under `packs/**/*.md` are embedded at compile time via `include_str!` (`src/adapters/packs_loader.rs`); after editing role or principle files, rebuild `swarm-runner` (or unset a stale `SWARM_RUNNER_BIN`) before running `ctl up` so Tier-3 tests evaluate the updated prompts.
- `swarm-runner render-prompt` currently renders with `WorkflowMode::Standard` (it does not expose a `--mode` CLI flag), so `QuickFix` mode exclusion is verified via the crate's exact unit test alongside the live `render-prompt` CLI checks.
- Always pass an empty temporary directory in `SWARM_RUNNER_PACKS` when testing Tier-3 embedded fallback; otherwise `PacksLoader::default_from_env_or_cwd()` reads `<repo>/packs/` on disk as Tier 2.
- Never place temporary `.swarm/principles/` test fixtures inside the real repository worktree; `ctl` creates all scratch repos under `$STATE_DIR/f01-work`.
