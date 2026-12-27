# Reviewer replacement

Run `python3 -B evals/coordination/check_recovery.py` from the repository root with TLC on PATH. Each model runs in its own temporary directory. A missing checker, timeout, parse error or the wrong invariant failure fails the check.

The finite model covers a single quota failure on one full council, a persisted reservation, one crash, one approval boundary and two candidate revisions. It checks that only authorized replacements consume the allowance, that retry does not replenish it, that a parked run stays parked, and that the replacement starts fresh on the current revision. The positive path has to reach acceptance after restart and an edit. Each of 15 injected faults must produce the expected trace.

The authorization inputs correspond to the owner and scoped policy checks in `swarm-engine/src/controls`, eligibility in the council scheduler and the execution ledger's retry allowance. Rust tests check actual policy fields, identities and persistence. The paired replay exercises a real Hub with and without permission. This model does not prove provider availability, cost, eventual progress, or behavior of an unregistered external verifier.

This supplemental check lives outside the three fixed repository proof pairs. It does not authorize a formal run in their place.

## Isolated coordination replay

Use clean, committed checkouts for swarm-runner and not-Hermes. Prepare the host's locked
dependencies using Node 24 or newer. Run from the runner repository with Cargo, Git, Python 3
and Node on PATH. Point `CARGO_TARGET_DIR` at a suitable local build cache. Create a private
evidence directory outside both checkouts and choose a new output filename.

```sh
python3 -B evals/coordination/replay.py \
  --host "$NOT_HERMES_CHECKOUT" \
  --output "$EVIDENCE_DIR/paired.json"
```

The command runs an opt-in Rust test with temporary repositories and loopback Hub services.
It exercises the TypeScript coordination code with Coach and Engineer as separate initiators.
Each route has a stopped branch and a completed branch. It checks the fixture digest, committed
source identities, two noisy fresh sessions, duplicate inputs, lost admission response,
reviewer recovery and refusal, exact consumer pin, Linear readback, a single private decision
and the landed results. The report includes the test binary digest and per-route observations.
It is written only after both routes pass and the source revisions are rechecked.

Workers, provider usage, the verifier, Linear and private messaging are synthetic. A local
landing changes only a disposable repository. Verify the exact deployment separately in
an authorized window. Keep any existing pauses and preserve unrelated work.
