# Verification pack runner

The verification pack runner (`run_verification_pack`) discovers `.swarm/verify/<pack>/ctl` packs, runs the full `up -> [seed] -> doctor -> verify -> down` lifecycle in an isolated temporary `--state-dir`, preserves evidence under `<run_dir>/evidence/<pack>`, records a unified `ProofRecord` (`kind: "verification_pack"`) in the verification ledger, and enforces git cleanliness and zero leaked processes.

## Sub-features

- `pack-security-and-roles` rejects traversal or shell metacharacters in `pack` and `target`, admits only the 4 active independent verifier roles (`qa`, `visual-critic`, `reviewer`, `formal-verifier`), and blocks non-verifier roles (`builder`, `scout`).
- `pack-unconditional-down` runs `ctl down` even when `ctl doctor` or `ctl verify` exits non-zero, deleting stale `<run_dir>/evidence/<pack>/summary.json` before execution so failed runs return empty `features[]`.
- `pack-hygiene-gates` marks the run failed when `git status` is dirty (`git_clean: false`) or `ctl down` reports leaked processes (`leaked_processes > 0`), and avoids blocking on daemon-inherited stdout/stderr FDs via temp-file capture and `1ms..=20ms` backoff polling.
- `pack-clean-pass` executes `up -> seed -> doctor -> verify all -> down`, keeps `--state-dir` outside the repository, retains `<run_dir>/evidence/<pack>/summary.json`, parses `"features"` (preferred) or falls back to `"steps"` (accepting `id`/`name`/`slug` and `passed`/`ok`/`status`), records a HEAD-pinned `ProofRecord` (`kind: "verification_pack"`) in `proofs[]` and `obligations[]` (advancing `HEAD` marks the obligation `stale`), and satisfies the `Standard`/`Formal` `verification_packs` gate (clearing `verification_pack_required`).

## How to get to it (user POV)

- Call MCP tool `run_verification_pack` with `{pack: "<name>", target: "all"}` as one of the 4 independent verifier roles (`@qa`, `@visual-critic`, `@reviewer`, or `@formal-verifier`). When a single pack exists under `.swarm/verify/`, `pack` (or `pack_name`) may be omitted and `target` defaults to `"all"`.
- Inspect the returned `VerificationPackRun` JSON, call `verify{action:"status"}`, and inspect `GET /board` `proofs[]` (`kind: "verification_pack"`), `obligations[]` / `completion_gate.obligations[id="verification_packs"]`, projected `verification_packs[]`, and `completion_gate.checks[id="verification_packs"]`.
- Existing `.swarm/verify/*/SKILL.md` packs (`has_ctl` + `features/*.md`) are also auto-discovered read-only by Hub Advisor boot context alongside sibling `.swarm/bench/*/bench` performance levers (`run_benchmark`, Feature `06`).

## Driving it with ctl

Preconditions:

- Live `mcp-serve` is running and seeded (`ctl up` + `ctl seed`) against `demo-repo` containing `.swarm/verify/smoke-pack/ctl`, and `ctl doctor --state-dir "$STATE_DIR"` exits `0`.

- **Run Feature 03 end-to-end.** Execute `.swarm/verify/swarm-runner-verification/ctl verify 03 --state-dir "$STATE_DIR" --evidence-dir "$EVIDENCE_DIR"`. Exit code is `0` and stdout JSON reports `03-verification-pack-runner` with `"passed": true` and `16` checks.
- **Verify `tools/list` schema, input guards, and role guards.** `ctl` confirms `run_verification_pack` `tools/list` documentation mentions `"steps"`, `Standard/Formal`, and the 4 verifier roles (`qa, visual-critic, reviewer, or formal-verifier`), then sends traversal/shell-injection `pack` and `target` payloads (`../evil`, `a;id`, `all;rm -rf /`, `../x`) as `@qa-1`, plus calls as `@builder-1` and `@scout-1`; all 6 return `isError: true`.
- **Verify unconditional `down`, dirty git, process leak detection, stale-summary clearing, and daemon FDs.** Using external control files in `$STATE_DIR` (keeping `demo-repo` git-clean), `ctl` drives `smoke-pack` through verify failure (confirming `down` marker is written), temporary untracked file (`git_clean: false`), simulated leak (`leaked_processes: 1`, `teardown_clean: false`), post-pass `doctor` failure (clearing stale `summary.json`, `features: []`, `down` still runs), and `daemon_fd` (background child inheriting `up` FDs completes without hanging).
- **Verify clean pass, unified ledger persistence & `"steps"` `summary.json` fallback.** `ctl` runs `run_verification_pack{pack:"smoke-pack", target:"all"}` as `@qa-1` under canonical `"features"` mode (asserting `passed: true`, `doctor_passed: true`, `teardown_clean: true`, `git_clean: true`, `leaked_processes: 0`, `head_sha` matching `HEAD`, exact lifecycle order `up\nseed\ndoctor\nverify all\ndown\n`, isolated `--state-dir` outside `demo-repo`, surviving `summary.json`, `verification_packs` check + `obligations` row + unified `ProofRecord` `kind: "verification_pack"` on `GET /board` and `verify{action:"status"}`), and repeats under `"steps"` mode (`name`/`slug` + `ok`/`status:"ok"` -> sorted `features[]` with `features=2/2`).
- **Inspect proof artifact.** Read `$EVIDENCE_DIR/03-verification-pack-runner/pack-runner-proof.json`; all 16 checks report `"ok": true`.

## Gotchas

- `run_verification_pack` detects `seed` support by invoking `ctl help` and checking for the token `seed` (falling back to scanning `ctl` source lines for `seed)`/`"seed"`/`'seed'` if `ctl help` returns empty/fails); omitting `seed` skips seeding unless `seed: true` is passed explicitly.
- `run_verification_pack` redirects each step's `stdout`/`stderr` to per-step temp files and polls `try_wait()` with `1ms..=20ms` backoff so daemon-inherited FDs never stall completion; still redirect daemon logs inside `ctl up` to keep step logs concise.
- Never write pack mode flags or temp files inside the repository root during a clean run, because `check_git_clean` fails the run on any unexpected untracked file.
- Registering a repository with `swarm-runner ui --repo <path>` creates `.swarm/advisor.md` if missing; commit `.swarm/advisor.md` before running `run_verification_pack` or `git_clean` will report `false`.
