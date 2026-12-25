### Python
- Document each `# type: ignore` and `# noqa`. Preserve declared types and runtime validation.

#### Checks only
- Use configured Ruff, mypy or Pyright, and pytest checks.
- Where configured, use seeded Hypothesis tests or Z3 for relevant invariants and out-of-sample checks for empirical models. Use `mutmut` only when `mutation_testing = true`.
