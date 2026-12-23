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

## Resource and recovery settings

Provision `resources.json` in the Hub home under owner control. Use the Hub
repository ID as the key in `repos`. The entry's policy must equal the policy
in `secrets.json`. For example, a single provider slot with retry permission
could use the following inventory after replacing the paths and IDs.

```json
{
  "capacity": {"provider": 1, "xcode": 0, "simulator": 0},
  "repos": {
    "consumer": {
      "policy": {"policy_version": "v1", "max_concurrent": 1, "max_retries": 1, "actions": ["retry"]},
      "paths": ["."],
      "slots": {"provider": 1, "xcode": 0, "simulator": 0},
      "max_cost_usd": 10,
      "mount": "/absolute/workspace",
      "mount_identity": [123, 456],
      "large_build": false,
      "prerequisites": [],
      "recovery": {
        "models": ["anthropic/claude-sonnet"],
        "owned_paths": ["src/**"],
        "max_cost_usd": 10,
        "direct_principal": "dispatcher",
        "private_inbound": "a",
        "private_outbound": "b"
      }
    }
  }
}
```

List existing paths relative to the checkout or as absolute paths. Canonical
overlap blocks concurrent work even across repositories. Set `mount` to the
actual build volume. On Unix replace the sample `mount_identity` with the
device number and inode of that directory while the expected volume is mounted
(`stat -f '%d %i' /absolute/workspace` on macOS). Missing or mismatched identity
blocks admission. For a large build,
set `large_build` to true and supply `build_lock` pointing to an existing
writable lock file. At least 50,000,000,000 bytes must be available there
on the configured volume. An expired lease continues occupying capacity.
While paused, the runtime renews the same fence every 15 seconds. A Hub
restart reconciles the lease and rotates its fence. Terminal cleanup releases
the reservation after workers stop.

For each dependency put an object in the consumer's `prerequisites` and commit
the same object as JSON at its `pin` path in the consumer. Set `producer` to
the registered producer ID and `sha` to the commit at the tip of its default
base branch. Set `contract` to the producer's version file, `version` to its
trimmed contents and `fixtures` to a nonempty map of producer file paths to
Git blob IDs. The Hub compares both checkouts with committed evidence at
admission, dispatch and resume. Changing the approved entry requires a new
attempt. A held attempt cannot launch on replay.

Match the recovery principals to the dispatcher and two responders in
`secrets.json`. Either responder may send a verified private reply to the
other. Use `private_only` in recovery to restrict listed actions to private
approval. Read the paused snapshot to obtain the current decision, action and
revision. Automatic and requested retries share `max_retries`. Refusal consumes the
decision while leaving the scheduler paused. Silence leaves it pending.
For a lost reply reuse the complete original request, including its ID.

## Disposable integration verification

The execution-lifecycle worktree for run `70575e192cc1` contained the merged
engine and store resource guards. Git metadata was inaccessible, so the
tested commit SHA could not be confirmed. No rollout was performed.

```sh
cargo nextest run -p swarm-engine concurrent_standard_launch_binds_approval
cargo nextest run -p swarm-app bounded_private_decision_replay
cargo nextest run -p swarm-engine -p swarm-app --stress-count 3 concurrent_standard_launch_binds_approval bounded_private_decision_replay
python3 -B scripts/check_v2_limits.py
python3 -B evals/run_eval.py --verify-fixtures --json
sh packs/jigs/rust/check --mode fast .
sh packs/jigs/rust/check --mode full .
cargo nextest run --workspace --no-fail-fast --no-tests=pass --color never
```

Both focused tests passed individually and together in all three stress
iterations. Local and HTTP stdio sessions admitted new runs. Dispatcher
and both private approval directions produced one additional driver request
and one requested retry. Refusal and restart replay produced no extra work.
The dispatcher fixture rejected changed producer evidence, consumer pin
and retry policy before accepting the unchanged request. The workspace
run also passed the overlap, capacity, lock, disk, expiry and fencing tests.

Fast checks, Clippy, limits and fixture verification passed. The full gate
remained red. Workspace nextest passed 759 of 774 with zero skipped.
Fourteen failures reported macOS permission error 1 in checks, drivers or
sandbox tests. A disposable HOME resolved the migration test but the golden
sandbox test still failed. The fifteenth failure was the missing verification
probe in `restart_gc::verify_sandbox_override_persists_across_pause_and_reopen`.
Its cause remains unconfirmed.

After strengthening resource assertions, all 18 focused tests passed.
The additional HTTP MCP case exhausted provider capacity after a fresh
admission. The pending decision survived without spending a retry. Restoring
capacity allowed a single worker request, including after replay.

```sh
cargo nextest run -p swarm-app -p swarm-engine -p swarm-store --no-fail-fast 'execution::' 'manager::admission' 'resources::'
export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
export HOME="$(mktemp -d)"
cargo nextest run --workspace --no-fail-fast --no-tests=pass --color never
```

The disposable-home rerun passed 761 of 775 tests with zero skipped.
The migration test passed. Thirteen sandbox tests reported permission
error 1 and the same restart verification probe failed. All scoped
admission, resource and recovery tests passed in this run.
