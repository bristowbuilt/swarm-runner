### TypeScript
- The checks: the repository's format, lint, typecheck and test commands, for the changed code.
- No `any`, `eslint-disable` or `@ts-ignore` without a recorded reason.
- PDD layer 1: seeded `fast-check` property invariants.
- PDD layer 3: Playwright visual QA in real Chromium when UI is touched (`Stryker` only with `[project] mutation_testing = true`).
