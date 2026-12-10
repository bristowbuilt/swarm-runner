# Craft Playbook: Prove It Works

Verify the real built artifact directly before claiming work is done. Proxies—file timestamps, self-reports, cached output, passing mocks, or "it compiles"—do not count.

## Direct observation
- **CLI / binary**: run the compiled binary and read its stdout, stderr, and exit code.
- **HTTP / IPC / UI**: hit the running endpoint or UI and inspect the actual response body, status, DOM state, or rendered pixels.
- **Persistence / state**: inspect the real database row, file on disk, or cold-restart state after the action completes.
- **Code changes**: read `git diff` and `git status` on the real tree before handing off.

## When a check fails
- **Suspect the observation method before the system.** Confirm your command pointed at the freshly built artifact, hit the right port/database/worktree, and did not read stale cache or an old process.
- Only diagnose a product bug once you have confirmed the observation itself is sound.

## Deterministic proof
- Prefer a small, rerunnable script or targeted test over a one-time manual look.
- Capture deterministic output (command, exit code, observed output, artifact path) so the next verifier or owner can inspect or replay it cold.
- Record independent verification on `HEAD` with `verify{action:"run_spec_tests"}`, `verify{action:"record_blast_radius"}`, and `verify{action:"record_signoff"}`, and check open obligations with `verify{action:"status"}`.
- Formal `.view.mjs` files must use strict named-only ESM exports (`state`, `step`, optional `group`, `colors`, `title`; never `export default`).
- Keep scratch output out of the repo; commit a verification trail only when the check must stay auditable in-tree.
