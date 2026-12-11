# Craft Playbook: Jig Operator

Use this playbook when bootstrapping, ratcheting, or maintaining repo-local jigs under `.swarm/jigs/<name>/`. Jigs are fast, stateless feedback loops wired into `run_check`; compose built-in jigs via `$SWARM_BUILTIN_JIG_DIR/<jig>/check` instead of duplicating them.

## 5-Step Jig Acceptance Standard
Every jig must satisfy all five checks before it is enabled in `.swarm/config.toml`:
1. **Falsification / mutation test**: introduce a real defect (or synthetic mutation) and prove the jig fails with exit `1` before trusting it to guard the repo.
2. **Prescriptive error messages**: every failure must name the offending file, line, or symbol and state the concrete fix so an agent can resolve it without guessing.
3. **Stateless speed budget (`< 5s` fast / `< 60s` full)**: keep jigs stateless and fast (`< 5s` in `--mode fast`, `< 60s` in `--mode full`); move stateful, multi-process, or end-to-end verification into a persistent verification pack under `.swarm/verify/<area>/`.
4. **Concise `prompt-hints.md` (`<= 15` lines)**: document only the invariant rules and commands an agent needs in at most `15` lines of `prompt-hints.md`.
5. **Clean baseline pass**: verify the jig passes (exit `0`) on the unmodified clean baseline and exits `2` on missing tools or invalid arguments.

## 3 Operational Triggers
1. **Bootstrap (`2–4` jigs)**: when onboarding a repository, enable or compose `2–4` high-signal jigs matching its languages and boundaries (for example `rust`, `openapi`, `sql-migrations`).
2. **Post-incident ratchet**: after a production bug, broken contract, or review escape, add a focused jig check so that defect class cannot recur.
3. **Maintenance / pruning**: audit per-step `duration_ms` timings and failure noise; prune redundant or low-signal checks and relocate slow stateful checks to `.swarm/verify/`.
