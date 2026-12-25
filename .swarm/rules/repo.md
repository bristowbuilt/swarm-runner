# swarm-runner v2 Repository Rules

- **800-LOC hard cap**: every `.rs`, `.ts`, and `.tsx` file under `crates/` and `ui/src/` MUST stay `<= 800` lines (`python3 -B scripts/check_v2_limits.py`). Treat ~500 lines as an informal design guideline: extract focused helper modules when responsibilities diverge, and let cohesive implementations, state machines, fixtures, and colocated tests grow naturally within 800 lines.
- **Pure `swarm-core`**: `crates/swarm-core/Cargo.toml` may only depend on `serde` and `thiserror`. Files under `crates/swarm-core/src/` must NEVER reference `std::{fs, process, net, env, thread, io, os, time}` or alias `std`.
- **Workspace lints**: `#![forbid(unsafe_code)]`, `clippy::pedantic`, and `unwrap_used` / `expect_used` / `panic` are denied (`cargo clippy --workspace --all-targets -- -D warnings`). Propagate `Result` or use `let-else` / `ok_or_else`.
- **Test naming**: never create ticket- or PR-named test files (`audit_t*`, `pdd_t*`, `pdd_gh*`, `pr\d+`). Name tests by subsystem under `crates/<crate>/tests/suite/` or inline `#[cfg(test)]`.
- **Jigs**: scripts under `packs/jigs/` must remain POSIX `/bin/sh` compatible (`set -u`, no bashisms) and keep `python3 -B evals/run_eval.py --verify-fixtures --json` passing.
- **Config files**: never edit `.swarm.toml` or `.swarm/rules/*` inside a run.
