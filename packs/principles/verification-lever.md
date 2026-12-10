# Craft Playbook: Verification Lever

Stateful features need a persistent, rerunnable verification pack under `<repo>/.swarm/verify/<area>/` written for a cold agent who has never seen the app.

## Pack layout (`<repo>/.swarm/verify/<area>/`)
- `SKILL.md`: grounded instructions with no placeholders—Surface, Launch (from an empty state dir, including migrations/seed, until usable—not just port open), Doctor, Drive (stable selectors/commands), Evidence standards, Cleanup, and Helpers.
- `ctl`: executable script (`chmod +x`) supporting `up`, `seed`, `doctor`, `verify`, and `down`, accepting `--state-dir <dir>` and `--evidence-dir <dir>`.
- `features/README.md`: clean index of every mapped user-facing feature (no missing, extra, or dead entries).
- `features/<feature>.md`: one file per feature with four H2s—`Sub-features`, `How to get to it (user POV)`, `Driving it with <harness>`, and `Gotchas`.

## Running and proving
- On `standard` and `formal` runs, execute discovered packs through `run_verification_pack` (e.g., `run_verification_pack{target:"all"}`) rather than ad-hoc one-offs whenever `<repo>/.swarm/verify/*/ctl` exists, and confirm open obligations with `verify{action:"status"}`.
- Write `summary.json` using canonical `"features"` or `"steps"` entries (`id`/`name`/`slug` and `passed`/`ok` or `status`) so `run_verification_pack` parses and records every checked item.
- Run `doctor` before the first drive and again after any failure or surprise. Ready means usable (migrations and seeds complete, right build, port owned by this run).
- Exercise real user paths and check side effects (files, DB rows, HTTP/CLI output)—never internal setters or weakened journeys. If a precondition is missing, report failure and document it in `Gotchas`.

## Isolation, evidence, and cleanup
- Keep mutable runtime state inside `--state-dir` and proof artifacts inside `--evidence-dir`, both **outside the repo working tree** and separate from each other so `down` never deletes evidence.
- `down` must kill only PIDs/process groups started by `up` (never `pkill` by name), leave zero lingering processes, and leave `git status` clean. Always run `down` on failed attempts too.

## Keeping packs honest
- When app behavior legitimately changes, update `SKILL.md`, `ctl`, and `features/*.md` to match.
- When the app actually broke, report a product regression—never edit docs or tests to paper over broken behavior.
- After remediation commits, audit `features/*.md` against source (using parallel read-only `@scout` drift readers when multiple features exist) and rerun `run_verification_pack`.
