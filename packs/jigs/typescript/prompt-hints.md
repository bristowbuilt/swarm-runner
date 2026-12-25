### TypeScript
- Document each `any`, `eslint-disable` and `@ts-ignore`. Verify runtime data matches declared types.

#### Checks only
- Use repository scripts for formatting, lint, type checks, tests and builds where configured.
- Where configured, use seeded `fast-check` for relevant invariants and Playwright in Chromium for changed UI. Use Stryker only when `mutation_testing = true`.
