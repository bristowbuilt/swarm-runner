---
name: formal-verify-swarm-runner
description: "Formally verify swarm-runner's Verification v2 unified ProofRecord ledger and orthogonal completion obligation state machine (3 presets: fast/standard/formal, mandatory Step-4 BlastRadius on HEAD for both single-ticket and multi-ticket Standard/Formal runs, universal HEAD-freshness and same-HEAD failure/rejection invalidation, orthogonal FormalModel trigger on preset=formal OR formal_files_changed, PDD locked-spec immutability, independent verifier role separation, persistent verification packs, and explicit gate overrides) with TLC and /statechart. Use whenever modifying Verification v2 obligations, proof records, presets, Step-4 blast-radius gating, HEAD-freshness rules, PDD locking, role separation, or coordinator terminal [done] enforcement."
---

# Formal Verification: swarm-runner Verification v2 Completion Gates

**Sync commit:** `02011a9` (syncs `Refactor Verification v2`)
**Tool:** TLA+ with TLC (`tlc2.TLC`, verified on TLC 2.19 / Java 21 via `~/.swarm-runner/tools/jdk` and `~/.swarm-runner/tools/tla2tools.jar`) — chosen because the highest-cost bugs in `swarm-runner`'s Verification v2 engine are state-order interleavings and orthogonal gate regressions: skipping Step-4 blast-radius proofs on single-ticket `Standard`/`Formal` runs once builder sign-off passes, late commits landing on `HEAD` leaving stale `ProofRecord` entries from an earlier commit, later failing or rejected records on the same `HEAD` failing to supersede earlier passes, `.swarm/formal/**` edits slipping past `standard`/`fast` runs without a falsified TLC check (or untouched `.swarm/formal/` falsely blocking `standard`), unlocked zombie PDD drafts left unwithdrawn or locked specs modified, or `Builder`/`SpecAuthor` actors self-verifying independent proofs.
**Model files (this directory):**
- `SwarmVerificationGates.tla` — TLA+ state machine grounded in `src/core/verification/{mod,obligations,surface_evals,ledger_queries}.rs`, `src/core/{types,pdd,completion,verify_pack,formal}.rs`, and `src/adapters/{broker,store,broker_gates,verify_pack,formal,mcp_verify}.rs`
- `SwarmVerificationGates.cfg` — TLC configuration (`CHECK_DEADLOCK TRUE`) and all ten safety invariants (`TypeOK` + 9 Verification v2 gate, immutability, and role-separation invariants)
- `SwarmVerificationGates.view.mjs` — operator-facing statechart projection (`9` chart states, `16` transitions / `17` `-->` lines including `[*] --> s0`, `0` hidden steps, strict named-only ESM exports — never `export default`)

Read every TLC result with the `/statechart` skill so invariant violations appear as shortest plain-English counterexample paths and passing runs render a readable Mermaid statechart.

## Properties Verified (Plain English)

| Invariant | Promise | User Harm if Broken |
| --- | --- | --- |
| `NoUnverifiedClose` | `@coordinator` cannot close a swarm with terminal `[done]` unless either an explicit override (`>= 10` chars) was recorded or every orthogonal obligation required for the run's preset, ticket topology, and diff passed on current `HEAD` with zero unlocked zombie PDD drafts. | A swarm declares victory and hands broken, untested, unreviewed, or draft-encumbered code to the user without any visible override warning. |
| `InvSingleTicketStep4` | Any non-overridden close on a **single-ticket** (`tickets = 1`) `Standard` or `Formal` run requires a passing Step-4 `BlastRadius` proof (`proof_step == 4`, `exit_code == 0`) on current `HEAD`, even when a merged builder sign-off already satisfies `ReviewSignOff`. | Single-ticket `Standard`/`Formal` runs silently skip blast-radius verification whenever a builder sign-off passes. |
| `Step4RequiredOnStandardFormal` | Any non-overridden close on `Standard` or `Formal` (both single-ticket and multi-ticket) requires a standing passing Step-4 `BlastRadius` proof on current `HEAD` with no subsequent failing `BlastRadius` or whole-run rejection on `HEAD`. | Blast-radius safety proofs degrade into rubber stamps without executed Step-4 evidence on the delivered commit. |
| `MultiTicketRequiresWholeRunSignOff` | Any non-overridden close on a multi-ticket (`tickets > 1`) run requires an approved whole-run `ReviewSignOff` on current `HEAD` (per-builder merged sign-offs alone never close the run). | Cross-ticket integration bugs slip through when individual ticket builders are signed off without whole-run review on merged `HEAD`. |
| `PackRequiresCleanTeardownAndHead` | Any non-overridden close on `Standard` or `Formal` (when `.swarm/verify/*/ctl` packs exist) requires a passing `target="all"` `VerificationPack` run on current `HEAD` with `doctor_passed`, `teardown_clean`, `git_clean`, and `leaked_processes == 0`. | A swarm closes after partial pack runs, dirty worktrees, failed teardown, or leaked background services left running on the user's machine. |
| `FormalTriggerEnforced` | Orthogonal `FormalModel` trigger: any non-overridden close requires a passing, falsified TLC run on current `HEAD` whenever `preset == "formal"` OR `formal_files_changed == TRUE` (`.swarm/formal/**` modified in run diff), while untouched `.swarm/formal/` during `standard`/`fast` does NOT trigger the obligation. | Formal model edits on `standard`/`fast` skip TLC verification, or `formal` runs close on unfalsified/vacuous models. |
| `UniversalHeadFreshness` | Every required `HEAD`-scoped `ProofRecord` (`FullCheck`, `SpecTests`, `BlastRadius`, `VerificationPack`, `FormalModel`, `ReviewSignOff`) must be passing on current `HEAD`; advancing `HEAD` invalidates all prior-commit proofs, and any later failure or rejection on the same `HEAD` invalidates prior passing proofs on that `HEAD`. | Late unverified commits or regressions after an earlier green pass slip through on stale or superseded ledger entries. |
| `LockedSpecImmutable` | Once any PDD specification reaches `locked_commit`, it can never be overwritten, superseded, or withdrawn (`ever_locked => pdd_spec \in {"locked", "locked_with_draft"}`), while unlocked drafts may still be revised, superseded, or withdrawn. | Post-lock tampering or accidental deletion alters agreed acceptance specs after implementation has started. |
| `RoleSeparation` | Independent verification proofs (`SpecTests`, `BlastRadius`, `VerificationPack`, `FormalModel`, `ReviewSignOff`) are strictly recorded by independent verifier roles (`reviewer`, `qa`, `formal_verifier`, `visual_critic`), never `builder` or `spec_author`, and every non-overridden close requires independent verification. | Builders or spec authors rubber-stamp their own work, breaking separation of duties. |
| `NoDeadlock` (`CHECK_DEADLOCK TRUE`) | Every reachable state admits a legal transition (progress, draft cleanup, override escape hatch, or terminal `Done` stuttering once closed). | A swarm wedges in a state where neither verification progress nor explicit override closure is possible. |

## Code Coverage Map

Every variable, action, and invariant in `SwarmVerificationGates.tla` corresponds to concrete Verification v2 code at sync commit `02011a9`:

| Repo File | Lines / Symbols | TLA+ Mapping |
| --- | --- | --- |
| `src/core/types.rs` | `L331-L337` (`WorkflowMode::gates`), `L389-L435` (`ProofTier`: `Fast`, `Standard`, `Formal`, `requires_pdd`) | `preset`, `ActivePresets`, `PddPresets`, `NeedsPdd`, `SelectRunConfig` |
| `src/core/pdd.rs` | `L152-L187` (`authorize_unlocked_spec_mutation`), `L246-L279` (`validate_role_separation`) | `SubmitDraft`, `ReviseOrSupersedeDraft`, `WithdrawDraft`, `LockedSpecImmutable`, `RoleSeparation` |
| `src/core/verification/mod.rs` | `L28` (`MIN_GATE_OVERRIDE_LEN`), `L35-L44` (`ProofKind`), `L48-L94` (`SafetyProof`, `has_passing_step4_proof`), `L99-L156` (`ProofDetail`, `ProofRecord`), `L274-L282` (`VerificationLedger`), `L430-L455` (`CompletionGateContext`) | Unified proof ledger variables, `tickets`, `formal_files_changed`, `GateSatisfied` |
| `src/core/verification/obligations.rs` | `L17-L117` (`compute_obligations`, `evaluate_obligations`, `compute_obligations_inner`), `L119-L207` (`eval_full_check`), `L209-L373` (`eval_spec_tests`, `eval_locked_spec_tests`) | `RunFullCheckPass`, `RunFullCheckFail`, `RunSpecTestsPass`, `RunSpecTestsFail`, `SubmitExtraDraft`, `WithdrawExtraDraft`, `CloseDone`, `CloseWithOverride`, `NoUnverifiedClose` |
| `src/core/verification/surface_evals.rs` | `L14-L104` (`eval_blast_radius`, `classify_blast_radius_miss`), `L106-L177` (`eval_pack`), `L259-L330` (`eval_formal`), `L332-L460` (`eval_signoff`) | `RecordBlastRadiusStep4`, `RecordBlastRadiusFail`, `RunVerifyPack*`, `RunFormal*`, `RecordBuilderSignOff`, `RecordWholeRunSignOff`, `InvSingleTicketStep4`, `Step4RequiredOnStandardFormal`, `MultiTicketRequiresWholeRunSignOff`, `FormalTriggerEnforced` |
| `src/core/verification/ledger_queries.rs` | `L132-L145` (`is_independent_qa_role`, `is_builder_member`, `matches_head`), `L149-L162` (`latest_word`), `L184-L208` (`standing_whole_run_safety_proofs`) | `IndependentRoles`, `AuthorBuilderRoles`, `RejectSignOff`, `UniversalHeadFreshness`, `RoleSeparation` |
| `src/core/completion.rs` | `L16-L18` (`evaluate_completion_gate` facade) | `GateSatisfied`, `CloseDone` |
| `src/core/verify_pack.rs` | `L52-L61` (`VerificationPackRun::satisfies_gate`), `L94-L172` (`parse_verify_summary_json`), `L204-L239` (`evaluate_pack_runs`) | `pack_head`, `pack_clean`, `PackRequiresCleanTeardownAndHead` |
| `src/core/formal.rs` | `L41-L52` (`FormalCheckRun::is_passing`), `L165-L188` (`evaluate_formal_runs`), `L279-L455` (`parse_report_distinct_states`, `bounded_summary_mermaid_statechart`) | `formal_head`, `formal_falsified`, `FormalTriggerEnforced` |
| `src/adapters/broker.rs` | `L1097-L1175` (`submit_pdd_spec_with_supersedes`), `L1176-L1278` (`withdraw_pdd_spec`), `L1279-L1337` (`lock_pdd_spec`) | Unlocked draft revise/supersede/withdraw vs `ever_locked` immutability |
| `src/adapters/store.rs` | `L130-L141` (`atomically`), `L597-L602` (`delete_pdd_spec`) | Transactional atomic supersede/withdraw persistence |
| `src/adapters/broker_gates.rs` | `L189-L243` (`update_verification_ledger`, `record_check_outcome`), `L322-L423` (`run_spec_tests`), `L516-L585` (`record_blast_radius`), `L698-L808` (`record_signoff_with_proofs`), `L825-L898` (`record_verification_pack_run_by`, `record_formal_check_run_by`), `L1058-L1218` (`evaluate_completion_gate`, `post_message_with_gate`), `L1290-L1329` (`validate_spec_verifier`, `is_formal_model_file`) | Atomic ledger updates, `AdvanceHead`, `CloseDone`, `CloseWithOverride`, `RoleSeparation`, orthogonal `.swarm/formal/**` detection |
| `src/adapters/verify_pack.rs` | `L130-L201` (`run_verification_pack`) | Stale `summary.json` clear, unconditional `down`, `leaked_processes`, `git_clean` backing `pack_clean` |
| `src/adapters/formal.rs` | `L106-L138` (`resolve_formal_toolchain`), `L157-L323` (`run_formal_check`, `run_passing`) | Auto-resolved `~/.swarm-runner/tools/` JDK/TLC/statechart, concurrent falsification, named-only `.view.mjs`, `SKILL.md` sync-commit validation |
| `src/adapters/mcp_verify.rs` | `L15-L81` (`handle_verify_tool`), `L137-L219` (`handle_run_verification_pack`, `handle_run_formal_check`), `L289-L302` (`require_independent_verifier`) | Independent-verifier MCP entry points & named-only `.view.mjs` schema contract |

## How to Run

### 1. Check whether your change touches covered files

```sh
git diff 02011a9..HEAD -- \
  src/core/types.rs \
  src/core/pdd.rs \
  src/core/completion.rs \
  src/core/verification/ \
  src/core/verify_pack.rs \
  src/core/formal.rs \
  src/adapters/broker.rs \
  src/adapters/store.rs \
  src/adapters/broker_gates.rs \
  src/adapters/verify_pack.rs \
  src/adapters/formal.rs \
  src/adapters/mcp_verify.rs
```

If this diff is non-empty, inspect whether any modeled guard, obligation trigger, state transition, or invariant changed, update `SwarmVerificationGates.tla` if the gate semantics intentionally changed, and rerun verification.

### 2. Run `/statechart` + TLC using auto-resolved `~/.swarm-runner/tools/` (keeps scratch artifacts out of the repo)

```sh
rm -rf /tmp/formal-out-v2 && env -u JAVA -u TLA2TOOLS -u STATECHART_BIN bash -c '
  JAVA="$HOME/.swarm-runner/tools/jdk/current/Contents/Home/bin/java"
  TLA2TOOLS="$HOME/.swarm-runner/tools/tla2tools.jar"
  STATECHART_BIN="$HOME/.swarm-runner/tools/statechart/scripts/statechart"
  JAVA="$JAVA" TLA2TOOLS="$TLA2TOOLS" "$STATECHART_BIN" \
    .swarm/formal/SwarmVerificationGates.tla \
    --config .swarm/formal/SwarmVerificationGates.cfg \
    --view .swarm/formal/SwarmVerificationGates.view.mjs \
    --out /tmp/formal-out-v2
'
```

Expected passing output:
- TLC: `Model checking completed. No error has been found.` (`433` distinct states, `3152` states generated, depth `19`, `1045` steps, `0` errors, finishes in `< 2s`).
- `/statechart`: `9` chart states and `16` transitions (`17` `-->` lines including `[*] --> s0`), `0` errors, all `11` rules holding (`TypeOK`, `NoUnverifiedClose`, `InvSingleTicketStep4`, `Step4RequiredOnStandardFormal`, `MultiTicketRequiresWholeRunSignOff`, `PackRequiresCleanTeardownAndHead`, `FormalTriggerEnforced`, `UniversalHeadFreshness`, `LockedSpecImmutable`, `RoleSeparation`, `NoDeadlock`).
- **Hidden steps in `SwarmVerificationGates.view.mjs`:** None (`0` steps hidden by returning `null` from `step()`). Only steps that stay inside one chart state label (`836` internal steps, such as unlocked draft submit/revise/withdraw transitions before `LockPdd` or intermediate proofs recorded before the final missing obligation passes) are omitted from the diagram by `/statechart` while remaining exhaustively checked by TLC and individually labeled in counterexample traces.

### 3. Run TLC directly (optional standalone check)

```sh
env -u JAVA -u TLA2TOOLS "$HOME/.swarm-runner/tools/jdk/current/Contents/Home/bin/java" \
  -XX:+UseParallelGC -cp "$HOME/.swarm-runner/tools/tla2tools.jar" tlc2.TLC \
  -workers 1 -fp 0 \
  -metadir "${TMPDIR:-/tmp}/tlc-swarm-gates" \
  -config .swarm/formal/SwarmVerificationGates.cfg \
  .swarm/formal/SwarmVerificationGates.tla
```

### 4. Run via `swarm-runner`'s `run_formal_check` MCP tool

An independent verifier (`formal-verifier`, `qa`, `reviewer`, or `visual-critic`) invokes `run_formal_check`. Because `.swarm/formal/` holds a single `.tla`/`.cfg` pair and this `SKILL.md` declares `Sync commit`, `spec_path`, `cfg_path`, and `sync_commit_sha` can be auto-discovered or passed explicitly alongside a broken-variant falsification payload:

```json
{
  "spec_path": ".swarm/formal/SwarmVerificationGates.tla",
  "cfg_path": ".swarm/formal/SwarmVerificationGates.cfg",
  "view_path": ".swarm/formal/SwarmVerificationGates.view.mjs",
  "broken_spec_content": "<copy of SwarmVerificationGates.tla with the single-ticket Step-4 or HEAD-freshness guard weakened in CloseDone>"
}
```

## Verified Falsification Checks (Broken Variants)

Every key guard in `SwarmVerificationGates.tla` was proven non-vacuous against broken scratch copies in `/tmp/formal-falsify-*` (cleaned up after verification):

| Variant | Mutation | Exit | Violated Invariants | Shortest Counterexample |
| --- | --- | --- | --- | --- |
| **A (Single-ticket Step-4 skipped)** | Restrict `BlastRadius` guard in `CloseDone` to `(NeedsPdd /\ tickets > 1)` instead of `NeedsPdd` | `1` | `InvSingleTicketStep4`, `Step4RequiredOnStandardFormal`, `UniversalHeadFreshness`, `NoUnverifiedClose` | 8 steps: `standard`/`tickets=1` closes after builder sign-off with `blast_head = 0` (`Unverified close (missing Step-4 blast-radius proof)`) |
| **B (Stale `HEAD` proof accepted)** | Weaken `check_head = head` in `CloseDone` to `check_head > 0` | `1` | `UniversalHeadFreshness`, `NoUnverifiedClose` | 6 steps: `fast` passes commit 1, `AdvanceHead` moves to commit 2, re-signs without re-running `FullCheck`, closes on stale `check_head = 1` (`Unverified close (stale or failed HEAD proof)`) |
| **C (Orthogonal formal trigger dropped)** | Replace `NeedsFormal` in `CloseDone` with `preset = "formal"` (ignoring `formal_files_changed`) | `1` | `FormalTriggerEnforced`, `UniversalHeadFreshness`, `NoUnverifiedClose` | 6 steps: `fast` with `formal_files_changed = TRUE` invalidates formal check and closes without fresh falsified TLC (`Unverified close (formal trigger unsatisfied)`) |
| **D (Role separation bypassed)** | Allow `r \in IndependentRoles \cup AuthorBuilderRoles` in `RecordBlastRadiusStep4` | `1` | `RoleSeparation` | 8 steps: builder/spec-author records `BlastRadius` (`Violation: builder/author recorded independent proof`) |

## Interpreting Failures (Real Bug vs. Modeling Error)

1. Read the shortest counterexample in `/statechart`'s `report.md` step by step.
2. Replay each step directly against the real Rust code (`evaluate_obligations` in `src/core/verification/obligations.rs` + `surface_evals.rs`, or `SwarmBroker::post_message_with_gate` in `src/adapters/broker_gates.rs`) via `cargo test`.
   - **If the real code reproduces the violation:** it is a **real bug**. Do NOT weaken the invariant or add an artificial guard to `SwarmVerificationGates.tla`. Fix the Rust gate logic and add a regression test.
   - **If the real code prevents the step** (e.g., an existing guard in `obligations.rs`, `surface_evals.rs`, or `broker_gates.rs` was omitted from `SwarmVerificationGates.tla`): it is a **modeling error**. Tighten the TLA+ action to match the real code and update the Code Coverage Map line citations.
3. Whenever you edit an invariant or guard, confirm the model is still **able to fail** by running TLC / `/statechart` on a scratch copy outside the repo with that guard weakened and confirming exit `1` with the expected shortest counterexample.

## Scope Boundaries & Assumptions (What Is NOT Modeled)

- **Bounded commit generations (`head \in 1..2`):** `AdvanceHead` fires once after commit 1 passes every required obligation, creating the worst-case stale-proof state where every passing boolean flag is already `TRUE` from commit 1 and only `*_head = head` checks block closure on commit 2 (where all required obligations may be re-verified in arbitrary order). Arbitrary multi-commit histories (`head > 2`) are not enumerated.
- **Standard workflow mode with active edits and discovered packs:** Models `WorkflowMode::Standard` across all 3 Verification v2 presets (`fast`, `standard`, `formal`), single-ticket (`tickets = 1`) and multi-ticket (`tickets = 2`), and orthogonal `formal_files_changed \in BOOLEAN` with active code edits (`changed_files_count > 0 || has_builders`) and discovered `.swarm/verify/*/ctl` packs. The clean no-op fast path (`!has_builders && changed_files_count == 0 && !formal_files_changed`), `WorkflowMode::QuickFix`, and `WorkflowMode::DesignIteration` are outside this model.
- **Representative `CloseWithOverride` states:** Override closure (`>= 10`-char justification) is enabled from representative blocked states in every non-ready chart phase (`Spec draft`, `Commit 1: full check pending`, `Commit 1: obligations incomplete`, `Commit 2: stale proofs on new HEAD`) to keep total distinct states `<= 500` for full statechart rendering while preserving every override transition.
- **Atomic ledger persistence:** Each broker update (`update_verification_ledger`) is modeled as a single indivisible TLA+ step, assuming SQLite store locking serializes concurrent `ProofRecord` writes as implemented in `src/adapters/broker_gates.rs:189-201`.
- **Out of scope for TLA+:** Headless Chromium `VisualQa` checks, optional `MutationCheck` kill-rate thresholds (`min_mutation_kill_rate`), `ctl` subprocess timeouts/symlink containment/PID scanning (`src/adapters/verify_pack.rs`), TLC/JVM invocation & path validation (`src/adapters/formal.rs`), and legacy pre-v2 JSON ledger migration (`src/core/verification/legacy.rs`).

## Maintenance Triggers

Re-run this skill and review `SwarmVerificationGates.tla` whenever any file in the Code Coverage Map changes. After confirming the model accurately reflects the updated Rust code, that TLC and `/statechart` pass with `0` errors (`<= 500` distinct states, `<= 20` arrows), and that broken scratch variants still fail on their target invariants, advance `Sync commit:` at the top of this file to the newly verified commit SHA. If covered code drifted without being rechecked, run `/maintain-formal-verification-skill` to bring the model and coverage map back into sync.
