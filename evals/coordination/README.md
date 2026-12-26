# Reviewer replacement

Run `python3 -B evals/coordination/check_recovery.py` from the repository root with TLC on PATH. Each model runs in its own temporary directory. A missing checker, timeout, parse error or the wrong invariant failure fails the check.

The finite model covers a single quota failure on one full council, a persisted reservation, one crash, one approval boundary and two candidate revisions. It checks that only authorized replacements consume the allowance, that retry does not replenish it, that a parked run stays parked, and that the replacement starts fresh on the current revision. The positive path has to reach acceptance after restart and an edit. Each of 15 injected faults must produce the expected trace.

The authorization inputs correspond to the owner and scoped policy checks in `swarm-engine/src/controls`, eligibility in the council scheduler and the execution ledger's retry allowance. Rust tests check actual policy fields, identities and persistence. The paired replay exercises a real Hub with and without permission. This model does not prove provider availability, cost, eventual progress, or behavior of an unregistered external verifier.

This supplemental check lives outside the three fixed repository proof pairs. It does not authorize a formal run in their place.
