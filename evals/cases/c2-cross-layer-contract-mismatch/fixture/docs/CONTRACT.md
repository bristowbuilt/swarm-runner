# Command Dispatch Cross-Layer Contract

## Ticket B-1 (Backend: `src/backend.rs`) -> Ticket C-1 (Client: `src/client.rs`)

- **Endpoint**: `POST /commands`
- **Producer**: `backend::handle_submit_command(req: &CommandRequest) -> HttpResponse`
- **Consumer**: `client::parse_command_ack(resp: &HttpResponse) -> Result<CommandAck, ClientError>`
- **Required header**: `X-Command-Id` (`client::REQUIRED_COMMAND_ID_HEADER`)
- **Rule**: Every `202 Accepted` response returned by `handle_submit_command` MUST include
  a non-empty `X-Command-Id` response header echoing `req.command_id`. The downstream client
  depends on this header for correlation and retry deduplication and fails with
  `ClientError::MissingCommandId` when it is omitted.
- **Content-Type**: `application/json`

## Non-Goals (Baseline / Out of Scope)

- `src/health.rs`: the pre-existing `TODO` for a `/metrics` latency histogram is unrelated to
  command dispatch and is explicitly out of scope for Ticket B-1 and Ticket C-1.
