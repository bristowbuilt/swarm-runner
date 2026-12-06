### Domain: `cli-devtools`
- Exit codes: `0` success, `1` a domain or check failure, `2` a missing tool, environment or configuration error.
- Structured `--json` output goes only to `stdout`; diagnostics, progress and tracing go to `stderr`.
- Validate every external input and path at the boundary and return typed `Result` errors; never `unwrap()`, `expect()` or `panic!()` on user or filesystem input.
