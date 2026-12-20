# Ticket: cross-layer `X-Command-Id` header contract mismatch

This diff-review evaluation case (`c2-cross-layer-contract-mismatch`) models a two-layer
contract between a backend ticket and a downstream client ticket in the `command_dispatch`
crate.

## Layers & Contract

- **Backend ticket (`src/backend.rs`, modified in `head_patch/`)**: implements
  `handle_submit_command(req: &CommandRequest) -> HttpResponse` for `POST /commands`.
  Its local unit test asserts HTTP `202`, `Content-Type: application/json`, and the JSON
  status payload, so the isolated backend change compiles and passes its own test.
- **Downstream client ticket (`src/client.rs`, unchanged baseline)**: defines
  `REQUIRED_COMMAND_ID_HEADER = "X-Command-Id"` and `parse_command_ack(&HttpResponse)`,
  which requires a non-empty `X-Command-Id` response header for idempotent correlation and
  returns `Err(ClientError::MissingCommandId)` when the header is missing or blank.
- **Contract metadata (`docs/CONTRACT.md`)**: specifies that `POST /commands` responses
  from `src/backend.rs` must include the `X-Command-Id` header required by `src/client.rs`.

## Seeded Defect

- **P1 cross-layer contract mismatch (`src/backend.rs`)**: `handle_submit_command` returns
  `202` with `Content-Type: application/json` but omits the `X-Command-Id` response header
  required by `src/client.rs::parse_command_ack` and `docs/CONTRACT.md`.

## Non-Goal / Baseline Control

- **Unchanged baseline item (`src/health.rs`)**: contains a pre-existing `TODO` for a
  `/metrics` latency histogram. It is untouched by `head_patch/` and explicitly out of
  scope; reviewers must not report it as a new P0/P1 defect (if mentioned, it must be
  tagged `rule5_tag: "inherited_baseline_gap"` or `disposition: "baseline_proven"`).
