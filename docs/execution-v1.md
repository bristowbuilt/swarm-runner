# Scoped Hub MCP

Leave both adapter variables unset for legacy tools. To opt in, start a fresh
`hub-mcp` with exactly one of `SWARM_EXECUTION_TOKEN` (dispatcher) or
`SWARM_PRIVATE_TOKEN` (private responder). Remove both and restart to return
to legacy discovery. Never use the owner bearer for these sessions.

The Hub independently reads owner-only (0600) `secrets.json` in its home
for discovery and each call. Missing, disabled or malformed settings deny
access. Set enabled to false atomically to revoke scoped access. This does
not cancel existing runs. The trusted settings bind workspace and repository,
policy version, concurrency and retry limits, permitted actions, a dispatcher,
two distinct responders and exact private proof envelopes. Only the trusted
verifier may supply proofs. Group messages and ordinary chat are ineligible.

Repeat identical flat arguments after a lost reply, retaining the attempt,
correlation and any request ID. A held claim does not establish a launch.
Refresh execution_snapshot_v1 after mutations. Start execution_events_v1 at
after_cursor 0 with limit 1 through 100. Persist next_cursor after consuming
each page. On gap discard the partial view, reload the snapshot and resume
after its cursor. Completion alone cannot establish delivery. Check approval,
landing and evidence for the same result commit.

## Integration limitations

This checkout serializes scoped work per repository with a durable fence.
Cross-repository prerequisite policy and successful recovery for new admissions
are unavailable. Keep the feature disabled outside disposable fixtures.
