# Two-owner delivery replay

Use a clean runner checkout and a clean not-Hermes checkout with its locked test dependencies installed. This test requires Node 24 or later, Python 3, Git and the normal Rust development toolchain. Use a separate Cargo target directory for this lane. Place the output outside both checkouts.

```sh
python3 -B evals/coordination/replay.py \
  --host ../not-Hermes \
  --output /path/to/evidence/paired.json
```

The command runs one opt-in test in `swarm-app`. It checks the frozen scenario hash, records both Git revisions, hashes the test binary and requires complete checkpoint sequences for both initiators. A changed source revision or dependency lock requires another replay. Preserve existing reports and use a new output name.

## What the replay checks

1. Coach owns the format and Engineer owns the two converters. Each owner gets an isolated repository and a loopback Hub running the application service. Each host checkpoint starts a fresh Node process.
2. Repeating the proposal and losing the first admission response must result in one producer run. A reviewer is unavailable. One explicitly approved replacement starts a fresh independent review. With reassignment disabled, a separate trial must hold after one notice. It must retain a request-specific stop after restart.
3. Pause suspends host dispatch. The real initiating profile rotates after 25 background messages and a corrected decision. A duplicate status input produces one private answer. The fresh prompt must preserve the goal, owners, correction, uncertainty and scoped pause. After resume, a second rotation must recover the actual producer run and the unlanded result. The consumer still waits.
4. A fixture operator applies the exact reviewed result in the temporary repository. The consumer obtains the committed prerequisite and a newly approved revision. Readback recovers a lost Linear response without a duplicate comment.
5. Independent tests reject incorrect quoting. Blind review finds a separate carriage-return regression. A confirmed P1 prevents delivery. One private approval allows one more repair round. Wrong routes, stale decisions, duplicate replies and a lost mutation response must yield one effective decision.
6. Both final commits must match their receipts and local branch heads. Three issues get six comments in total, one agreement and one result per issue. Only one final message goes to the initiating conversation. Restarting a stopped trial cannot issue another request.

The schema 2 report separates the two requested status replies from the one necessary decision and one completion. It includes counts of static prompt and fresh context characters, without retaining conversation text. A fresh process attempts a late background wake after stop. Any new turn fails the replay.

## Evidence boundaries

The reviewer and builder drivers, private verifier, Linear and Photon are deterministic fixtures. The Hub, SQLite, Git, proof checks, polling and reconciliation execute locally. The reported interval runs from the initial request to final readback and excludes the separate no-fallback branch. No real operator delay, live model cost or productivity is inferred. The two deliberate errors exercise different repair mechanisms.

Run the other regression checks separately. In particular, inspect `locked_tests`, `spec_exceptions`, `council_repairs`, `replacement_continuity`, `tests_quality`, `rigour_restart` and `delivery` in the workspace suite. Run the three formal proof pairs and the [supplemental reviewer check](../evals/coordination/README.md). Keep the application checks, device delivery and operator acceptance as separate evidence.

The fixture never installs a daemon, changes a live profile or publishes a branch. A real provider, a private conversation or a production repository is outside this replay.
