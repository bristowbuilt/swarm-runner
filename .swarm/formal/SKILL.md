---
name: formal-verify-swarm-runner
description: "Formally verify swarm-runner's Milestone 1 + 2 completion verification gate state machine (full run_check on HEAD, PDD spec lock & L1/L3 verification, Step-4 blast-radius safety proofs on whole-run sign-off, persistent verification packs with clean teardown/git/zero leaked processes, falsified formal TLA+/TLC runs, stale-HEAD invalidation, and explicit gate overrides) with TLC and /statechart. Use whenever modifying completion gate evaluation, proof-tier requirements, sign-off/Step-4 rules, verification-pack gating, formal-check gating, or coordinator terminal [done] enforcement."
---

# Formal Verification: swarm-runner Completion Gates

**Sync commit:** `8774adb`
**Tool:** TLA+ with TLC (`tlc2.TLC`, verified on TLC 2.19 / Java 21) — chosen because the highest-cost bugs in `swarm-runner`'s verification gate are state-order interleavings: late commits landing on `HEAD` after earlier checks passed, later failing/unclean re-runs superseding earlier passing evidence, missing Step-4 safety proofs on whole-run sign-offs, unclean pack teardowns or process leaks slipping past `Stateful`/`Formal`, or unfalsified TLA+ models closing a `Formal` run.
**Model files (this directory):**
- `SwarmVerificationGates.tla` — TLA+ state machine grounded in `src/core/{types,check_mode,completion,verify_pack,formal}.rs` and `src/adapters/broker_gates.rs`
- `SwarmVerificationGates.cfg` — TLC configuration (`CHECK_DEADLOCK TRUE`) and all six safety invariants
- `SwarmVerificationGates.view.mjs` — operator-facing statechart projection (10 chart states, 18 transitions, 0 hidden steps)

Read every TLC result with the `/statechart` skill so invariant violations appear as shortest plain-English counterexample paths and passing runs render a readable Mermaid statechart.

## Properties Verified (Plain English)

| Invariant | Promise | User Harm if Broken |
| --- | --- | --- |
| `NoUnverifiedClose` | `@coordinator` cannot close a swarm with terminal `[done]` unless either an explicit override (`>= 10` chars) was recorded or every gate required for the run's `ProofTier` passed on current `HEAD`. | A swarm declares victory and hands broken, untested, or unreviewed code to the user without any visible override warning. |
| `Step4RequiredOnWholeRun` | Any non-overridden close on `Contract`, `Stateful`, or `Formal` requires a whole-run independent QA sign-off on current `HEAD` with at least one passing Step-4 blast-radius safety proof (`proof_step == 4`, `exit_code == 0`). | Whole-run sign-offs degrade into rubber stamps without executed blast-radius evidence on the delivered commit. |
| `PackRequiresCleanTeardownAndHead` | Any non-overridden close on `Stateful` or `Formal` (when verification packs exist) requires a passing `target="all"` pack run on current `HEAD` with `doctor_passed`, `teardown_clean`, `git_clean`, and `leaked_processes == 0`. | A swarm closes after partial pack runs, dirty worktrees, failed teardown, or leaked background services left running on the user's machine. |
| `FormalRequiresFalsificationAndHead` | Any non-overridden close on `Formal` requires a passing TLC model-check run on current `HEAD` (`errors == 0`, `distinct_states > 0`, Mermaid chart written) that also falsified a broken spec variant (`falsified == true`). | A vacuous or tautological TLA+ model that never fails on broken code satisfies the `Formal` tier and creates false confidence. |
| `HeadAdvanceInvalidatesStaleProofs` | Landing a new commit on `HEAD` invalidates prior commit-stamped `run_check` and whole-run sign-off approvals until both are re-verified on the new `HEAD`. | Last-minute unverified commits slip through on stale check or sign-off records from an earlier commit. |
| `NoDeadlock` (`CHECK_DEADLOCK TRUE`) | Every reachable state admits a legal transition (progress, override escape hatch, or terminal `Done` stuttering once closed). | A swarm wedges in a state where neither verification progress nor explicit override closure is possible. |

## Code Coverage Map

Every variable, action, and invariant in `SwarmVerificationGates.tla` corresponds to concrete code at sync commit `8774adb`:

| Repo File | Lines / Symbols | TLA+ Mapping |
| --- | --- | --- |
| `src/core/types.rs` | `L333-L338` (`WorkflowMode::gates`), `L394-L419` (`ProofTier`, `requires_pdd`) | `proof_tier`, `ActiveTiers`, `StatefulTiers`, `SelectTier` |
| `src/core/check_mode.rs` | `L60-L98` (`evaluate_full_check_verdict`, `CheckGateVerdict::FullPassedOnHead`) | `check_head`, `RunFullCheck`, `HeadAdvanceInvalidatesStaleProofs` |
| `src/core/completion.rs` | `L67-L113` (`SafetyProof`, `validate_safety_proofs`, `has_passing_step4_proof`) | `signoff_has_step4`, `RecordWholeRunNoStep4`, `RecordWholeRunWithStep4` |
| `src/core/completion.rs` | `L256` (`MIN_GATE_OVERRIDE_LEN`), `L261-L324` (`evaluate_completion_gate`) | `GateSatisfied`, `CloseDone`, `CloseWithOverride`, `NoUnverifiedClose` |
| `src/core/completion.rs` | `L326-L372` (`evaluate_check_gate`), `L446-L458` (`latest_word`) | `check_head = head`, `signoff_head = head`, latest-word superseding |
| `src/core/completion.rs` | `L504-L546` (`evaluate_verification_pack_gate`) | `NeedsPack => (pack_head = head /\ pack_clean)`, `PackRequiresCleanTeardownAndHead` |
| `src/core/completion.rs` | `L548-L577` (`evaluate_formal_gate`) | `NeedsFormal => (formal_head = head /\ formal_falsified)`, `FormalRequiresFalsificationAndHead` |
| `src/core/completion.rs` | `L582-L602` (`standing_whole_run_safety_proofs`) | Multi-verifier Step-4 preservation across approvals until `RejectWholeRun` |
| `src/core/completion.rs` | `L604-L731` (`evaluate_step4_safety_proofs`, `evaluate_signoff_gate`) | `NeedsStep4 => signoff_has_step4`, `RejectWholeRun`, `Step4RequiredOnWholeRun` |
| `src/core/completion.rs` | `L753-L847` (`evaluate_pdd_gate`) | `pdd_ok`, `LockPdd`, `VerifyPdd` |
| `src/core/verify_pack.rs` | `L32-L61` (`VerificationPackRun::satisfies_gate`), `L191-L226` (`evaluate_pack_runs`) | `pack_head`, `pack_clean`, `RunVerifyPackClean`, `RunVerifyPackDirtyOrLeak` |
| `src/core/formal.rs` | `L11-L50` (`FormalCheckRun::is_passing`), `L163-L186` (`evaluate_formal_runs`) | `formal_head`, `formal_falsified`, `RunFormalFalsified`, `RunFormalUnfalsified` |
| `src/adapters/broker_gates.rs` | `L130-L174` (`update_verification_ledger`, `record_check_outcome`) | Atomic ledger update, `RunFullCheck` |
| `src/adapters/broker_gates.rs` | `L224-L277` (`record_pdd_verification_in`) | `VerifyPdd` |
| `src/adapters/broker_gates.rs` | `L336-L417` (`record_signoff_with_proofs`) | `RecordWholeRunNoStep4`, `RecordWholeRunWithStep4`, `RejectWholeRun` |
| `src/adapters/broker_gates.rs` | `L420-L438` (`record_verification_pack_run`, `record_formal_check_run`) | `RunVerifyPack*`, `RunFormal*` |
| `src/adapters/broker_gates.rs` | `L598-L662` (`SwarmBroker::evaluate_completion_gate`), `L689-L733` (`post_message_with_gate`) | `CloseDone`, `CloseWithOverride`, `override_recorded`, `closed` |
| `src/adapters/verify_pack.rs` | `L129-L200` (`run_verification_pack`) | Stale `summary.json` clear, temp-file I/O + backoff, unconditional `down`, `leaked_processes`, `git_clean` backing `pack_clean` |
| `src/adapters/formal.rs` | `L151-L234` (`run_formal_check`) | Concurrent TLC + broken-variant falsification + `SKILL.md` sync-commit validation backing `formal_falsified` |
| `src/adapters/mcp_verify.rs` | `L15-L46` (`handle_run_verification_pack`), `L70-L97` (`handle_run_formal_check`) | Independent-verifier MCP entry points recording pack and formal runs into the ledger |

## How to Run

### 1. Check whether your change touches covered files

```sh
git diff 8774adb..HEAD -- \
  src/core/types.rs \
  src/core/check_mode.rs \
  src/core/completion.rs \
  src/core/verify_pack.rs \
  src/core/formal.rs \
  src/adapters/broker_gates.rs \
  src/adapters/verify_pack.rs \
  src/adapters/formal.rs \
  src/adapters/mcp_verify.rs
```

If this diff is non-empty, inspect whether any modeled guard, state transition, or invariant changed, update `SwarmVerificationGates.tla` if the gate semantics intentionally changed, and rerun verification.

### 2. Run TLC directly (keeps TLC scratch state out of the repo)

Set `JAVA` (default `java`, Java 11+) and `TLA2TOOLS` (default `tla2tools.jar`):

```sh
JAVA="${JAVA:-java}"
TLA2TOOLS="${TLA2TOOLS:-tla2tools.jar}"
"$JAVA" -XX:+UseParallelGC -cp "$TLA2TOOLS" tlc2.TLC \
  -workers 1 -fp 0 \
  -metadir "${TMPDIR:-/tmp}/tlc-swarm-gates" \
  -config .swarm/formal/SwarmVerificationGates.cfg \
  .swarm/formal/SwarmVerificationGates.tla
```

Expected passing output: `Model checking completed. No error has been found.` (`383` distinct states, `1196` states generated, depth `15`, finishes in `< 1s`).

### 3. Render the operator chart and shortest bug paths with `/statechart`

Use the `/statechart` skill on `.swarm/formal/SwarmVerificationGates.tla` with `.swarm/formal/SwarmVerificationGates.cfg` and `.swarm/formal/SwarmVerificationGates.view.mjs`, directing its output to a fresh scratch directory outside the git checkout.

- Expected passing chart: `10` chart states and `18` transitions (`19` `-->` lines including `[*] --> s0`), `0` errors, all `7` rules holding (`TypeOK`, `NoUnverifiedClose`, `Step4RequiredOnWholeRun`, `PackRequiresCleanTeardownAndHead`, `FormalRequiresFalsificationAndHead`, `HeadAdvanceInvalidatesStaleProofs`, `NoDeadlock`).
- **Hidden steps in `SwarmVerificationGates.view.mjs`:** None (`0` steps hidden by returning `null` from `step()`). Only steps that remain inside the same chart state label (such as intermediate proofs recorded before the final missing gate passes) are omitted from the diagram by `/statechart` while remaining fully checked by TLC and individually labeled in counterexample traces.

### 4. Run via `swarm-runner`'s `run_formal_check` MCP tool

An independent verifier (`formal-verifier`, `qa`, `reviewer`, `seam-reviewer`, `tester`, `visual-critic`, or `challenger`) invokes `run_formal_check`. Because `.swarm/formal/` holds a single `.tla`/`.cfg` pair and this `SKILL.md` declares `Sync commit`, `spec_path`, `cfg_path`, and `sync_commit_sha` can be auto-discovered or passed explicitly alongside a broken-variant falsification payload:

```json
{
  "spec_path": ".swarm/formal/SwarmVerificationGates.tla",
  "cfg_path": ".swarm/formal/SwarmVerificationGates.cfg",
  "view_path": ".swarm/formal/SwarmVerificationGates.view.mjs",
  "broken_spec_content": "<copy of SwarmVerificationGates.tla with the signoff_has_step4 or formal_falsified guard removed from CloseDone>"
}
```

## Interpreting Failures (Real Bug vs. Modeling Error)

1. Read the shortest counterexample in `/statechart`'s `report.md` step by step.
2. Replay each step directly against the real Rust code (`evaluate_completion_gate` in `src/core/completion.rs` or `SwarmBroker::post_message_with_gate` in `src/adapters/broker_gates.rs`) via `cargo test`.
   - **If the real code reproduces the violation:** it is a **real bug**. Do NOT weaken the invariant or add an artificial guard to `SwarmVerificationGates.tla`. Fix the Rust gate logic and add a regression test.
   - **If the real code prevents the step** (e.g., an existing guard in `completion.rs` or `broker_gates.rs` was omitted from `SwarmVerificationGates.tla`): it is a **modeling error**. Tighten the TLA+ action to match the real code and update the Code Coverage Map line citations.
3. Whenever you edit an invariant or guard, confirm the model is still **able to fail** by running TLC / `/statechart` on a scratch copy outside the repo with that guard removed from `CloseDone` (for example, omitting `signoff_has_step4` to violate `Step4RequiredOnWholeRun`, omitting `pack_clean` to violate `PackRequiresCleanTeardownAndHead`, or omitting `formal_falsified` to violate `FormalRequiresFalsificationAndHead`) and confirming exit `1` with the expected shortest counterexample.

## Scope Boundaries & Assumptions (What Is NOT Modeled)

- **Bounded commit generations (`head \in 1..2`):** `AdvanceHead` fires once after commit 1 passes every required gate, creating the worst-case stale-proof state where every boolean flag (`signoff_has_step4`, `pack_clean`, `formal_falsified`) is already `TRUE` from commit 1 and only `*_head = head` checks block closure on commit 2. Arbitrary multi-commit histories (`head > 2`) are not enumerated.
- **Standard mode with active edits and discovered packs:** Models `WorkflowMode::Standard` across `Contract`, `Stateful`, and `Formal` with `changed_files_count > 0` (or `has_builders == true`) and at least one discovered `.swarm/verify/<pack>/ctl` pack. The clean no-op fast path (`!has_builders && changed_files_count == 0`), `ProofTier::None`, `WorkflowMode::QuickFix`, and `WorkflowMode::DesignIteration` are outside this model.
- **Aggregated per-gate records:** Multiple discovered verification packs (`evaluate_pack_runs` requiring every pack to pass) and per-builder/multi-ticket merge-queue sign-offs (`BuilderTip`, `unreviewed_commits`) are abstracted to the whole-run gate outcome on `HEAD`.
- **Atomic ledger persistence:** Each broker update (`update_verification_ledger`) is modeled as a single indivisible TLA+ step, assuming SQLite store locking serializes concurrent check/sign-off/pack/formal writes as implemented in `src/adapters/broker_gates.rs:130-142`.
- **Out of scope for TLA+:** Headless Chromium `run_visual_qa` checks, Layer 3 mutation kill-rate thresholds (`min_mutation_kill_rate`), `ctl` subprocess timeouts/symlink containment/PID scanning (`src/adapters/verify_pack.rs`), TLC/JVM invocation & path validation (`src/adapters/formal.rs`), and MCP role authorization (`src/adapters/mcp_verify.rs`).

## Maintenance Triggers

Re-run this skill and review `SwarmVerificationGates.tla` whenever any file in the Code Coverage Map changes. After confirming the model accurately reflects the updated Rust code, that TLC and `/statechart` pass with `0` errors (`<= 500` distinct states, `<= 20` arrows), and that broken scratch variants still fail on their target invariants, advance `Sync commit:` at the top of this file to the newly verified commit SHA. If covered code drifted without being rechecked, run `/maintain-formal-verification-skill` to bring the model and coverage map back into sync.
