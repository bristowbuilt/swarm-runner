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
attempt. A held claim with an uncertain launch cannot dispatch again on replay.
A known pre-dispatch reservation denial is different. The Hub records the
denial before returning HTTP 429 for a busy slot, build lock, low build
space or a changed checkout head. Retry the identical request with the same
correlation ID after the condition clears. This rechecks authority and
resources on the same claim. It cannot create a second run. A changed request
or missing authority is a refusal, never a signal to retry automatically.

If a denied replacement's base is obsolete, the owner can approve a new
attempt on another base. Use a distinct request key. The new approval must
name the denied approval in `supersedes_approval_ref`, preserve the approved
issue and requirement set, and maintain or raise both rigour levels. This path
requires a confirmed denial before dispatch, no run for that claim and no
remaining lease. An uncertain launch stays held.

The Hub retires the denied key and records its successor in one transaction.
If the new claim is rejected, the original retry remains available. Each
further renewal names the most recent denied approval. The Hub checks each
link and recovers the one actual run's checkpoint, including findings, repair
history and spent fix rounds. The successor still has to pass the usual base,
resource and launch checks. A lost reply uses the original request key.

If a renewal releases its reservation without a run or a recorded denial,
replaying that key cannot launch. The earlier keys remain retired. A fresh
attempt must still supersede the most recent confirmed denial and retain the
original run's checkpoint. A missing reservation alone proves no release.

Match the recovery principals to the dispatcher and two responders in
`secrets.json`. Either responder may send a verified private reply to the
other. Use `private_only` in recovery to restrict listed actions to private
approval. Read the paused snapshot to obtain the current decision, action and
revision. Automatic and requested retries share `max_retries`. Refusal consumes the
decision while leaving the scheduler paused. Silence leaves it pending.
For a lost reply reuse the complete original request, including its ID.

## Approved designs

An approved design holds a run to the exact requirements, paths and tests the owner reviewed.
Add it to `resources.json` under `approved_designs`, using the approval's own key. The entry
holds the original `source` and the reviewed `astra-design/v1` proposal separately, so a
proposal that misquotes its source is refused.

```json
{
  "approvals": {
    "apr-7": {
      "approval_ref": "apr-7", "repo_id": "consumer", "workspace_id": "workspace-1",
      "policy_version": "v1", "active": true, "require_approval_ref": true,
      "base_sha": "0123456789abcdef0123456789abcdef01234567",
      "design_revision": "design-4", "design_floor": "formal",
      "delivery_scope": {
        "base_sha": "0123456789abcdef0123456789abcdef01234567",
        "policy_version": "v1", "design_revision": "design-4",
        "issues": {"71a29442-b59a-4508-99cf-0865702f6301": ["EX-1-R1"]},
        "verification": {"kind": "feature"}
      },
      "formal_proof": {
        "kind": "tla_pair", "tla_path": ".swarm/formal/Rows.tla", "cfg_path": ".swarm/formal/Rows.cfg"
      }
    }
  },
  "approved_designs": {
    "apr-7": {
      "source": {
        "batch": "offline-rows", "repo": "consumer",
        "base": "0123456789abcdef0123456789abcdef01234567",
        "spec_revision": "spec-2", "policy_revision": "v1", "minimum_mode": "formal",
        "allowed_paths": ["src/rows.rs", "tests/rows.rs"],
        "issues": {
          "71a29442-b59a-4508-99cf-0865702f6301": {
            "key": "EX-1",
            "requirements": {"EX-1-R1": "Keep a pending row until the server acknowledges it."}
          }
        }
      },
      "design": {
        "schema": "astra-design/v1",
        "source": {
          "batch": "offline-rows", "repo": "consumer",
          "base": "0123456789abcdef0123456789abcdef01234567",
          "spec_revision": "spec-2", "policy_revision": "v1", "minimum_mode": "formal",
          "allowed_paths": ["src/rows.rs", "tests/rows.rs"],
          "issues": {
            "71a29442-b59a-4508-99cf-0865702f6301": {
              "key": "EX-1",
              "requirements": {"EX-1-R1": "Keep a pending row until the server acknowledges it."}
            }
          }
        },
        "mode": "formal",
        "rationale": "A lost row cannot be recovered.",
        "scope": ["src/rows.rs", "tests/rows.rs"],
        "reuse": ["src/rows.rs already owns the pending list."],
        "complexity": "One owner of row state.",
        "infrastructure": [],
        "non_goals": ["No new storage."],
        "steps": [
          {"owner": "rows", "paths": ["src/rows.rs", "tests/rows.rs"], "requires": ["EX-1-R1"], "change": "Hold the row until acknowledgement."},
          {"owner": "integration reviewer", "paths": ["src/rows.rs"], "requires": ["EX-1-R1"], "change": "Review only. Look for a second copy of the row."}
        ],
        "proofs": {
          "EX-1-R1": {
            "invariant": "A failed send never removes the row.",
            "before": "Record the failing test on the base commit.",
            "check": "cargo test rows",
            "expected": "The row is still pending after a failed send.",
            "recovery": "Retry the same row."
          }
        },
        "review": "Compare every write with the row owner.",
        "stop": ["Another file needs to own row state."],
        "rollback": "Revert the merge.",
        "formal": {
          "proof": "TLC checks .swarm/formal/Rows.{tla,cfg}.",
          "red_test": "Lock the failing test first.",
          "counterexample": "Remove the row before acknowledgement.",
          "route": "Claim, retry and resume.",
          "binding": {"EX-1-R1": "failed_send_keeps_the_row"}
        }
      }
    }
  }
}
```

The request needs no new field. Send `rigour`, `approval_ref`, `design_revision` and a
`brief_revision` equal to `design_revision`. `issue_uuid` must be one of the design's issues.
`issue_requirements` is optional. When sent, it must name every issue and requirement ID in the
design. No request field can carry design content.

The Hub checks the following conditions.

* It is at most 65,536 bytes. Unknown or repeated JSON keys are refused at every level.
* `repo` is the Hub repository ID. `base` and `policy_revision` match the approval and the
  request. The run's minimum rigour is at least `mode`, so set the approval's `design_floor` to it.
* `scope` lists exact files. A directory or glob approves nothing beneath it.
* A step whose `change` starts with `Review only` assigns no work. Every requirement and scope
  path needs another step that does.
* For Formal, `formal.proof` names the approval's `formal_proof` files. Standard sets `formal`
  to `null`.

To enforce ownership across steps, the owner can add `operation_dependencies` alongside
`source` and `design` in a catalog entry. For example, a design with building owners
`rows` and `screen` can require the screen to consume the row operation.

```json
{"operation_dependencies": {"rows": [], "screen": ["rows"]}}
```

Use each building owner's exact name once. Omit owners that only review. Entries with
missing, extra, padded or repeated owners, unknown or repeated dependencies, cycles or
a shared file between different building owners are refused. The map cannot be supplied
in a request, a source, or a v1 proposal. Omit the field to retain the previous rules
for an existing design. An empty map or an explicit null is invalid. Introduce it under
a new approval for an existing batch.

One ticket must cover every building path and requirement for each mapped operation,
including steps with the same owner. One ticket can hold several operations. Order other
work on the same operation, including repairs, even when it touches different files.
Each outstanding consumer must include or depend on every outstanding ticket for
its direct and transitive producers. A merged producer satisfies the original assignment.
Any live repairs to it must precede the consumer, even after an intermediate step merges.
The scheduler removes edges to merged tickets on append. The handoff still carries
all producer obligations, including shared requirements, and any remaining requirements
of a partially assigned operation. Reviewers still check whether differently named
operations change the same behavior.

The approved record applies throughout the run.

* **Brief.** Requirements, invariants and non-goals must equal the approved text. The run stores
  the approved text itself.
* **Plan.** A ticket owns only scope files approved for the requirements it covers. The tickets
  together cover each step's requirements on each of its paths. For each requirement a ticket
  covers, it carries the acceptance scenario `<ID>: <expected>` and the must-have
  `<ID>: <invariant>`. Later changes, including owner edits, that break this are refused.
* **Evidence.** The scenario for each ID in `formal.binding` must map to that test symbol.
* **Files.** A ticket or council fix does not land if the run's whole change from `base` would
  include a file outside `scope`. Brackets in a file name such as `app/[id].tsx` are literal.
  A judge can cite a bracketed file only if the diff manifest names that exact path.
  Put line numbers in the summary. Wildcards and line suffixes are invalid.
* **Prompts.** Every turn receives the approved record from the run's own store, after any
  shortened text. Authors and builders get the design mode, revisions, approved steps on
  their paths, exact obligations and the obligations of their upstream tickets.
  Blind judges get the obligations without IDs, issues or owners.
* **Restart and replacement.** A stored run that differs from its claim does not resume. A
  replacement keeps the same design or uses a new approval whose `supersedes_approval_ref` names
  the old one. Within a workspace, admission checks the entire approved issue set,
  even when another issue initiates the retry. A request without an approved scope
  contributes only its primary issue. A caller's issue list cannot extend that scope.
  Recovery needs one current predecessor. Two separate histories cannot be combined
  by naming one of them. The existing checkpoint supplies unresolved findings, repair
  attempts and spent fix rounds.

Editing, removing or adding the entry of an approval in use holds its run. Restore the entry to
continue, or start a new attempt under a new approval.

An approved design and its `delivery_scope` come as a pair. The scope must name the same
base, policy version, design revision and exact map of issue UUIDs to requirement IDs.
Once `approved_designs` exists, selecting any approval requires its own entry. Old approvals
without a delivery scope can still work in an inventory that has no design catalog.

When either the active grant's delivery scope or its design covers **any** requested issue,
omitting the reference cannot release it. This includes secondary issues and a missing design
entry. The maximum applicable repository, policy and active design floor still applies to
unrelated issues. Ordinary agent launches cannot cover a repository with active design work.
An owner can launch separate work where policy allows it and the selected default is unbound.

An older Hub refuses inventories containing the new fields. Rehearse the database upgrade on
copies, preserve the original stores and run bindings together, and upgrade the Hub before
installing reviewed entries. Except for recorded retryable admission denials, the
dispatcher sees `execution denied` on refusal. The local Hub log records the failure
category without logging private inputs.

## Delivery evidence and recovery

Set `delivery_scope.verification` according to the work. These are trusted owner inputs.

| Scope | Required evidence | Receipt method |
| --- | --- | --- |
| `{"kind":"feature"}` | An independent author demonstrates a failure, an independent reviewer locks the tests and the implementation turns them green. This also applies to Standard features. | `independent_red` |
| `{"kind":"extraction","tests":{"tests/rows.rs":"<Git blob ID>"}}` | Standard only. Pin independently supplied tests outside writable scope. Keep the blobs unchanged. Require the same nonempty characterization result on the baseline and candidate. | `equivalent` |
| `{"kind":"coach","council":{"a":"review-1","b":"review-2","c":"review-3"}}` | Keep separate evidence from at least three independent providers. The owner checks their provenance. Formal still requires independent failing tests. | `coach_review` on Standard, `independent_red` on Formal |

For an approved batch, confirm all of the following before reporting delivery.

1. Match the run, policy, approval, design, minimum and actual rigour, base, tested head and
   code tree. The tested head must differ from the base. Match the receipt's issue evidence
   to the **entire** expected issue map. Check that all required tests and any named Formal
   target passed at that revision.
2. Require full independent review of the actual diff, including integration and fixes.
   The final verdicts cover blind review, maintainability, reuse and regression. Missing
   evidence, an overridden gate, a degraded review or an unresolved confirmed P0/P1 blocks
   delivery. Confirmed blockers also protect completed older runs that have yet to land.
3. Treat `wait`'s `delivery` field as the saved execution assessment. Its state is
   `pending`, `cancelled`, `blocked` or `ready`. Inspect `blockers` and `evidence_gap`.
   An eligible result still needs current authorization and an explicit landing action.
   A scoped reader must observe both `approved` and `landed` on the matching receipt.
   A revoked grant cannot authorize an unlanded result. Historical landed evidence remains
   available to authorized readers.

A read can recover a missing landing stamp after an interrupted fast-forward or a PR
merge. The locally registered target branch must contain the exact tested commit. The
Hub validates the original diff, proofs, current grant and issue coverage before
recovering a stamp. No read changes Git. A squash or a different commit with the same
tree does not meet this check. When the base advances without the tested commit, the
receipt retains its evidence with `landed: false` and `landing_hold: "base_moved"`.
Review a new base or reconcile the actual merge. An applied result remains readable
after cleanup of the run branch while its tested commit is still in the target history.

A replacement inherits all unresolved P0/P1 findings. Judges report exact relative
file paths and put line numbers in the summary. If an inherited file is absent from
the full replacement diff, an independent trace auditor must explain why the old
finding no longer applies. The saved `inherited-report` identifies a prior report
and contributes no vote or coverage. Absence alone, a reduced council, a duplicate
or an out-of-scope verdict cannot clear a blocker.

The Hub preserves rejected repair commits under
`refs/swarm/rejected/<run>/<round>/<commit>`. Preserve those refs with the repository.
They are diagnostic history and never grant permission to reapply a repair. A locked test
exception binds the run, card, spec, path, original approved head, code tree and exact blob
or absence. An older approval without pins must be reviewed again. Later drift invalidates
the exception and the original observed test minimum remains in effect for retained tests.
A repeatable failure or an infrastructure interruption can park a run. Inspect the saved
attempt, failure class and evidence before approving a replacement.

See the [isolated coordination replay](../evals/coordination/README.md) to exercise admission,
reviewer replacement, one private decision, landing and lost-response recovery.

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
