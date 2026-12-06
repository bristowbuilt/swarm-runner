### Python
- The checks: `ruff`, strict typechecking (`mypy --strict` or `pyright`) and `pytest`.
- No `# type: ignore` or `# noqa` without a recorded reason.
- PDD: seeded `Hypothesis` or `Z3` invariants, and out-of-sample backtests for empirical models (`mutmut` only with `[project] mutation_testing = true`).
