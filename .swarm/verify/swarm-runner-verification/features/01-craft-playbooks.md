# Craft playbooks

Craft playbooks inject targeted engineering discipline (`prove-it-works`, `build-the-lever`, `blast-radius`, `verification-lever`) into rendered worker prompts using 3-tier precedence while excluding roles and modes where playbooks add noise.

## Sub-features

- `playbooks-3tier` resolves playbooks in strict order: `<repo>/.swarm/principles/` (Tier 1) > `SWARM_RUNNER_PACKS/principles/` (Tier 2) > embedded binary assets (Tier 3).
- `playbooks-role-routing` delivers `prove-it-works` across active roles, `build-the-lever` to `builder`/`tester`/`spec-author`, `verification-lever` to `qa`/`coordinator`/`visual-critic` on `stateful`/`formal` (not `contract`), and `blast-radius` to `reviewer`/`seam-reviewer`/`formal-verifier`/`challenger`/`spec-challenger`.
- `playbooks-exclusions` omits `## Craft playbooks` for `ProofTier::None`, `WorkflowMode::QuickFix`, `scout` (read-only), `mechanic`, and `helper`.

## How to get to it (user POV)

- Run `swarm-runner run` / `swarm-runner resume` (live workers receive composed `## Craft playbooks` automatically based on active `proof_tier` and `workflow_mode`).
- Run `swarm-runner render-prompt --target <repo> --role <role> --name <name> --brief <brief>` in a terminal.
- Configure `[project] proof_tier` in `<repo>/.swarm/project.toml` or `.swarm.toml`.
- Override a playbook locally under `<repo>/.swarm/principles/<name>.md` or via `SWARM_RUNNER_PACKS`.

## Driving it with ctl

Preconditions:

- Isolated stack is up and seeded (`ctl up` + `ctl seed`) and `ctl doctor --state-dir "$STATE_DIR"` exits `0`.
- `EVIDENCE_DIR` is outside `STATE_DIR`.

- **Run Feature 01 end-to-end.** Execute `.swarm/verify/swarm-runner-verification/ctl verify 01 --state-dir "$STATE_DIR" --evidence-dir "$EVIDENCE_DIR"`. Exit code is `0` and stdout JSON reports `01-craft-playbooks` with `"passed": true` and `11` checks.
- **Verify 3-tier precedence.** `ctl` runs `swarm-runner render-prompt --role builder` against disposable repos under `$STATE_DIR/f01-work`: first with an empty `SWARM_RUNNER_PACKS` (proving Tier-3 embedded fallback contains `Prove It Works` and `Build the Lever`), then with a Tier-2 sentinel file (proving Tier 2 beats Tier 3), then with a `.swarm/principles/prove-it-works.md` Tier-1 sentinel file (proving Tier 1 beats Tier 2 and Tier 3).
- **Verify role and proof-tier filtering.** `ctl` runs `render-prompt` for `qa` on `contract` (no `Verification Lever`), `qa` on `stateful` (includes `Verification Lever`), and `formal-verifier` on `formal` (includes `Blast Radius`).
- **Verify `None`, `Scout`, `Mechanic`, `Helper`, and `QuickFix` exclusions.** `ctl` confirms `## Craft playbooks` is absent for `builder` on `proof_tier = "none"`, `scout` on `formal` (with `You are read-only` present), `mechanic` on `stateful`, and `helper` on `stateful`, and executes the targeted `QuickFix` routing test (`core::packs::tests::principle_routing_excludes_quick_fix_none_and_scout`) to verify `WorkflowMode::QuickFix` returns an empty playbook set.
- **Inspect proof artifact.** Read `$EVIDENCE_DIR/01-craft-playbooks/render-prompt-proof.json` and `$EVIDENCE_DIR/summary.json`; all 11 checks report `"ok": true`.

## Gotchas

- `swarm-runner render-prompt` currently renders with `WorkflowMode::Standard` (it does not expose a `--mode` CLI flag), so `QuickFix` mode exclusion is verified via the crate's exact unit test alongside the live `render-prompt` CLI checks.
- Always pass an empty temporary directory in `SWARM_RUNNER_PACKS` when testing Tier-3 embedded fallback; otherwise `PacksLoader::default_from_env_or_cwd()` reads `<repo>/packs/` on disk as Tier 2.
- Never place temporary `.swarm/principles/` test fixtures inside the real repository worktree; `ctl` creates all scratch repos under `$STATE_DIR/f01-work`.
