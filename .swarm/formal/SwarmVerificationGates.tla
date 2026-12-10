----------------------- MODULE SwarmVerificationGates -----------------------
(*
 * Formal TLA+ state machine for swarm-runner's Milestone 1 + 2 completion
 * verification gates in Standard workflow mode (Contract, Stateful, Formal).
 *
 * Grounded in (sync commit f312f43):
 *   - src/core/types.rs        (ProofTier, WorkflowMode::gates)
 *   - src/core/check_mode.rs   (evaluate_full_check_verdict, CheckGateVerdict)
 *   - src/core/pdd.rs          (authorize_unlocked_spec_mutation)
 *   - src/core/completion.rs   (evaluate_completion_gate, evaluate_check_gate,
 *                               evaluate_pdd_gate, evaluate_verification_pack_gate,
 *                               evaluate_formal_gate, evaluate_signoff_gate,
 *                               standing_whole_run_safety_proofs,
 *                               evaluate_step4_safety_proofs, has_passing_step4_proof,
 *                               latest_word, MIN_GATE_OVERRIDE_LEN)
 *   - src/core/verify_pack.rs  (VerificationPackRun::satisfies_gate, parse_verify_summary_json,
 *                               evaluate_pack_runs)
 *   - src/core/formal.rs       (FormalCheckRun::is_passing, evaluate_formal_runs,
 *                               parse_report_distinct_states, bounded_summary_mermaid_statechart)
 *   - src/adapters/broker.rs   (submit_pdd_spec_with_supersedes, withdraw_pdd_spec, lock_pdd_spec)
 *   - src/adapters/store.rs    (BoardStore::delete_pdd_spec)
 *   - src/adapters/broker_gates.rs
 *                              (record_check_outcome, record_pdd_verification_in,
 *                               record_signoff_with_proofs, record_verification_pack_run,
 *                               record_formal_check_run, evaluate_completion_gate,
 *                               post_message_with_gate)
 *
 * Bounds:
 *   - Two commit generations (head \in 1..2): commit 1 passes all required gates,
 *     then AdvanceHead lands commit 2 to exercise stale-HEAD invalidation across
 *     check_head, signoff_head, pack_head, and formal_head.
 *   - Standard workflow mode with discovered persistent verification packs and
 *     active code edits (no-op fast path excluded).
 *)

EXTENDS Integers

VARIABLES
    proof_tier,         \* "unset" | "contract" | "stateful" | "formal"
    head,               \* Current repo HEAD generation: 1..2
    check_head,         \* Latest commit with passing full run_check: 0..2
    pdd_ok,             \* PDD lifecycle: "none" | "draft" | "locked" | "verified" | "verified_with_draft"
    ever_locked,        \* Tracks that at least one PDD spec has been locked on this run
    signoff_head,       \* Latest commit with whole-run independent QA sign-off: 0..2
    signoff_has_step4,  \* Latest whole-run sign-off includes passing Step-4 proof
    pack_head,          \* Latest commit with a persistent verification pack run: 0..2
    pack_clean,         \* Latest pack run passed doctor+verify+clean teardown+git_clean+0 leaks
    formal_head,        \* Latest commit with a formal TLA+/TLC model-check run: 0..2
    formal_falsified,   \* Latest formal run passed TLC, falsified a broken variant, and wrote chart
    override_recorded,  \* Explicit >=10-char override_gate_reason persisted on terminal [done]
    closed              \* Coordinator terminal [done] accepted by post_message_with_gate

vars == <<
    proof_tier, head, check_head, pdd_ok, ever_locked,
    signoff_head, signoff_has_step4,
    pack_head, pack_clean,
    formal_head, formal_falsified,
    override_recorded, closed
>>

ActiveTiers   == {"contract", "stateful", "formal"}
StatefulTiers == {"stateful", "formal"}
TierValues    == {"unset", "contract", "stateful", "formal"}
PddStates     == {"none", "draft", "locked", "verified", "verified_with_draft"}

NeedsStep4  == proof_tier \in ActiveTiers
NeedsPack   == proof_tier \in StatefulTiers
NeedsFormal == proof_tier = "formal"

\* Mirror of core::completion::evaluate_completion_gate when blockers is empty.
GateSatisfied ==
    /\ proof_tier \in ActiveTiers
    /\ check_head = head
    /\ pdd_ok = "verified"
    /\ signoff_head = head
    /\ (NeedsStep4 => signoff_has_step4)
    /\ (NeedsPack => (pack_head = head /\ pack_clean))
    /\ (NeedsFormal => (formal_head = head /\ formal_falsified))

Init ==
    /\ proof_tier = "unset"
    /\ head = 1
    /\ check_head = 0
    /\ pdd_ok = "none"
    /\ ever_locked = FALSE
    /\ signoff_head = 0
    /\ signoff_has_step4 = FALSE
    /\ pack_head = 0
    /\ pack_clean = FALSE
    /\ formal_head = 0
    /\ formal_falsified = FALSE
    /\ override_recorded = FALSE
    /\ closed = FALSE

-----------------------------------------------------------------------------
(* Run Configuration & PDD Spec Lifecycle (types.rs, pdd.rs, broker.rs, broker_gates.rs) *)

\* Choose the run's ProofTier at launch (Contract, Stateful, or Formal).
SelectTier ==
    /\ ~closed
    /\ proof_tier = "unset"
    /\ \E t \in ActiveTiers :
        proof_tier' = t
    /\ UNCHANGED <<head, check_head, pdd_ok, ever_locked,
                   signoff_head, signoff_has_step4,
                   pack_head, pack_clean,
                   formal_head, formal_falsified,
                   override_recorded, closed>>

\* Spec author submits an initial unlocked PDD draft (submit_pdd_spec).
SubmitDraft ==
    /\ ~closed
    /\ proof_tier \in ActiveTiers
    /\ pdd_ok = "none"
    /\ pdd_ok' = "draft"
    /\ UNCHANGED <<proof_tier, head, check_head, ever_locked,
                   signoff_head, signoff_has_step4,
                   pack_head, pack_clean,
                   formal_head, formal_falsified,
                   override_recorded, closed>>

\* Spec author or coordinator revises an unlocked draft in place or supersedes it atomically.
ReviseOrSupersedeDraft ==
    /\ ~closed
    /\ proof_tier \in ActiveTiers
    /\ pdd_ok = "draft"
    /\ pdd_ok' = "draft"
    /\ UNCHANGED <<proof_tier, head, check_head, ever_locked,
                   signoff_head, signoff_has_step4,
                   pack_head, pack_clean,
                   formal_head, formal_falsified,
                   override_recorded, closed>>

\* Spec author or coordinator withdraws an unlocked draft (withdraw_pdd_spec).
WithdrawDraft ==
    /\ ~closed
    /\ proof_tier \in ActiveTiers
    /\ pdd_ok = "draft"
    /\ pdd_ok' = "none"
    /\ UNCHANGED <<proof_tier, head, check_head, ever_locked,
                   signoff_head, signoff_has_step4,
                   pack_head, pack_clean,
                   formal_head, formal_falsified,
                   override_recorded, closed>>

\* Independent reviewer approves and coordinator locks the PDD specification (pdd lock_spec).
LockPdd ==
    /\ ~closed
    /\ proof_tier \in ActiveTiers
    /\ pdd_ok = "draft"
    /\ pdd_ok' = "locked"
    /\ ever_locked' = TRUE
    /\ UNCHANGED <<proof_tier, head, check_head,
                   signoff_head, signoff_has_step4,
                   pack_head, pack_clean,
                   formal_head, formal_falsified,
                   override_recorded, closed>>

\* Independent verifier records passing Layer 1 and Layer 3 PDD proofs (record_pdd_verification_in).
VerifyPdd ==
    /\ ~closed
    /\ proof_tier \in ActiveTiers
    /\ pdd_ok = "locked"
    /\ pdd_ok' = "verified"
    /\ UNCHANGED <<proof_tier, head, check_head, ever_locked,
                   signoff_head, signoff_has_step4,
                   pack_head, pack_clean,
                   formal_head, formal_falsified,
                   override_recorded, closed>>

\* An extra unlocked zombie draft is submitted alongside the locked+verified spec,
\* blocking terminal [done] via pdd_spec_unlocked while leaving the locked spec intact.
SubmitExtraDraft ==
    /\ ~closed
    /\ head = 1
    /\ GateSatisfied
    /\ pdd_ok' = "verified_with_draft"
    /\ UNCHANGED <<proof_tier, head, check_head, ever_locked,
                   signoff_head, signoff_has_step4,
                   pack_head, pack_clean,
                   formal_head, formal_falsified,
                   override_recorded, closed>>

\* Author or coordinator withdraws or supersedes the extra unlocked draft while preserving the locked spec.
WithdrawOrSupersedeExtraDraft ==
    /\ ~closed
    /\ pdd_ok = "verified_with_draft"
    /\ pdd_ok' = "verified"
    /\ UNCHANGED <<proof_tier, head, check_head, ever_locked,
                   signoff_head, signoff_has_step4,
                   pack_head, pack_clean,
                   formal_head, formal_falsified,
                   override_recorded, closed>>

-----------------------------------------------------------------------------
(* Commit-Stamped Verification Evidence (broker_gates.rs, verify_pack.rs, formal.rs) *)

\* Full run_check (mode="full") passes cleanly on current HEAD (record_check_outcome).
RunFullCheck ==
    /\ ~closed
    /\ proof_tier \in ActiveTiers
    /\ pdd_ok \in {"locked", "verified"}
    /\ check_head < head
    /\ check_head' = head
    /\ UNCHANGED <<proof_tier, head, pdd_ok, ever_locked,
                   signoff_head, signoff_has_step4,
                   pack_head, pack_clean,
                   formal_head, formal_falsified,
                   override_recorded, closed>>

\* Independent verifier records whole-run approval on HEAD WITHOUT a passing Step-4 safety proof
\* when no approval currently stands on HEAD; standing Step-4 proofs from an earlier verifier on
\* HEAD remain intact across subsequent approvals until RejectWholeRun clears them.
RecordWholeRunNoStep4 ==
    /\ ~closed
    /\ proof_tier \in ActiveTiers
    /\ pdd_ok \in {"locked", "verified"}
    /\ (head = 1 => check_head = 1)
    /\ signoff_head < head
    /\ signoff_head' = head
    /\ signoff_has_step4' = FALSE
    /\ UNCHANGED <<proof_tier, head, check_head, pdd_ok, ever_locked,
                   pack_head, pack_clean,
                   formal_head, formal_falsified,
                   override_recorded, closed>>

\* Independent verifier records whole-run approval on HEAD WITH a passing Step-4 safety proof
\* (proof_step = 4, exit_code = 0; record_signoff_with_proofs + has_passing_step4_proof).
RecordWholeRunWithStep4 ==
    /\ ~closed
    /\ proof_tier \in ActiveTiers
    /\ pdd_ok \in {"locked", "verified"}
    /\ (head = 1 => check_head = 1)
    /\ ~(signoff_head = head /\ signoff_has_step4)
    /\ signoff_head' = head
    /\ signoff_has_step4' = TRUE
    /\ UNCHANGED <<proof_tier, head, check_head, pdd_ok, ever_locked,
                   pack_head, pack_clean,
                   formal_head, formal_falsified,
                   override_recorded, closed>>

\* Independent verifier records a whole-run rejection (approved = FALSE) on HEAD, resetting
\* prior standing approvals and Step-4 proofs (standing_whole_run_safety_proofs).
RejectWholeRun ==
    /\ ~closed
    /\ proof_tier \in ActiveTiers
    /\ pdd_ok \in {"locked", "verified"}
    /\ signoff_head = head
    /\ signoff_head' = 0
    /\ signoff_has_step4' = FALSE
    /\ UNCHANGED <<proof_tier, head, check_head, pdd_ok, ever_locked,
                   pack_head, pack_clean,
                   formal_head, formal_falsified,
                   override_recorded, closed>>

\* Persistent verification pack runs on HEAD with dirty git tree, failed doctor/verify,
\* unclean teardown, partial target, or leaked processes (satisfies_gate = FALSE).
RunVerifyPackDirtyOrLeak ==
    /\ ~closed
    /\ proof_tier \in StatefulTiers
    /\ pdd_ok \in {"locked", "verified"}
    /\ (head = 1 => check_head = 1)
    /\ ~(pack_head = head /\ ~pack_clean)
    /\ pack_head' = head
    /\ pack_clean' = FALSE
    /\ UNCHANGED <<proof_tier, head, check_head, pdd_ok, ever_locked,
                   signoff_head, signoff_has_step4,
                   formal_head, formal_falsified,
                   override_recorded, closed>>

\* Persistent verification pack passes target="all" on HEAD with doctor_passed, teardown_clean,
\* git_clean, and leaked_processes = 0 (VerificationPackRun::satisfies_gate = TRUE).
RunVerifyPackClean ==
    /\ ~closed
    /\ proof_tier \in StatefulTiers
    /\ pdd_ok \in {"locked", "verified"}
    /\ (head = 1 => check_head = 1)
    /\ ~(pack_head = head /\ pack_clean)
    /\ pack_head' = head
    /\ pack_clean' = TRUE
    /\ UNCHANGED <<proof_tier, head, check_head, pdd_ok, ever_locked,
                   signoff_head, signoff_has_step4,
                   formal_head, formal_falsified,
                   override_recorded, closed>>

\* Formal TLC check runs on HEAD without broken-variant falsification (or with errors/no chart),
\* leaving FormalCheckRun::is_passing = FALSE.
RunFormalUnfalsified ==
    /\ ~closed
    /\ proof_tier = "formal"
    /\ pdd_ok \in {"locked", "verified"}
    /\ (head = 1 => check_head = 1)
    /\ ~(formal_head = head /\ ~formal_falsified)
    /\ formal_head' = head
    /\ formal_falsified' = FALSE
    /\ UNCHANGED <<proof_tier, head, check_head, pdd_ok, ever_locked,
                   signoff_head, signoff_has_step4,
                   pack_head, pack_clean,
                   override_recorded, closed>>

\* Formal TLC check passes on HEAD with 0 errors, distinct_states > 0, Mermaid chart emitted,
\* and broken-variant falsification confirmed (FormalCheckRun::is_passing = TRUE).
RunFormalFalsified ==
    /\ ~closed
    /\ proof_tier = "formal"
    /\ pdd_ok \in {"locked", "verified"}
    /\ (head = 1 => check_head = 1)
    /\ ~(formal_head = head /\ formal_falsified)
    /\ formal_head' = head
    /\ formal_falsified' = TRUE
    /\ UNCHANGED <<proof_tier, head, check_head, pdd_ok, ever_locked,
                   signoff_head, signoff_has_step4,
                   pack_head, pack_clean,
                   override_recorded, closed>>

-----------------------------------------------------------------------------
(* Late Commit on HEAD & Terminal [done] Completion Gate (broker_gates.rs) *)

\* A new commit lands on HEAD after commit 1 passed every required gate, making all
\* commit-1 check, sign-off, verification pack, and formal check records stale.
AdvanceHead ==
    /\ ~closed
    /\ head = 1
    /\ GateSatisfied
    /\ head' = 2
    /\ UNCHANGED <<proof_tier, check_head, pdd_ok, ever_locked,
                   signoff_head, signoff_has_step4,
                   pack_head, pack_clean,
                   formal_head, formal_falsified,
                   override_recorded, closed>>

\* Coordinator closes the swarm with unaddressed terminal [done] (post_message_with_gate).
\* Guards mirror evaluate_completion_gate verbatim so removing any single guard breaks
\* the corresponding safety invariant.
CloseDone ==
    /\ ~closed
    /\ proof_tier \in ActiveTiers
    /\ check_head = head
    /\ pdd_ok = "verified"
    /\ signoff_head = head
    /\ (proof_tier \in {"contract", "stateful", "formal"} => signoff_has_step4)
    /\ (proof_tier \in {"stateful", "formal"} => (pack_head = head /\ pack_clean))
    /\ (proof_tier = "formal" => (formal_head = head /\ formal_falsified))
    /\ closed' = TRUE
    /\ UNCHANGED <<proof_tier, head, check_head, pdd_ok, ever_locked,
                   signoff_head, signoff_has_step4,
                   pack_head, pack_clean,
                   formal_head, formal_falsified,
                   override_recorded>>

\* Coordinator closes with an explicit >=10-char override_gate_reason when at least one
\* gate blocker remains (completion.rs:303-315, broker_gates.rs:723-728).
CloseWithOverride ==
    /\ ~closed
    /\ proof_tier \in ActiveTiers
    /\ ~GateSatisfied
    /\ closed' = TRUE
    /\ override_recorded' = TRUE
    /\ UNCHANGED <<proof_tier, head, check_head, pdd_ok, ever_locked,
                   signoff_head, signoff_has_step4,
                   pack_head, pack_clean,
                   formal_head, formal_falsified>>

\* Terminal stuttering no-op so closed runs stay deadlock-free under CHECK_DEADLOCK.
Done ==
    /\ closed
    /\ UNCHANGED vars

-----------------------------------------------------------------------------
(* Next-State Relation *)

Next ==
    \/ SelectTier
    \/ SubmitDraft
    \/ ReviseOrSupersedeDraft
    \/ WithdrawDraft
    \/ LockPdd
    \/ VerifyPdd
    \/ SubmitExtraDraft
    \/ WithdrawOrSupersedeExtraDraft
    \/ RunFullCheck
    \/ RecordWholeRunNoStep4
    \/ RecordWholeRunWithStep4
    \/ RejectWholeRun
    \/ RunVerifyPackDirtyOrLeak
    \/ RunVerifyPackClean
    \/ RunFormalUnfalsified
    \/ RunFormalFalsified
    \/ AdvanceHead
    \/ CloseDone
    \/ CloseWithOverride
    \/ Done

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
(* Hard Safety Invariants *)

TypeOK ==
    /\ proof_tier \in TierValues
    /\ head \in 1..2
    /\ check_head \in 0..2
    /\ pdd_ok \in PddStates
    /\ ever_locked \in BOOLEAN
    /\ signoff_head \in 0..2
    /\ signoff_has_step4 \in BOOLEAN
    /\ pack_head \in 0..2
    /\ pack_clean \in BOOLEAN
    /\ formal_head \in 0..2
    /\ formal_falsified \in BOOLEAN
    /\ override_recorded \in BOOLEAN
    /\ closed \in BOOLEAN

\* 1. A swarm never closes via terminal [done] unless an override was recorded or every
\*    gate required for its ProofTier passed on current HEAD.
NoUnverifiedClose ==
    closed => (override_recorded \/ GateSatisfied)

\* 2. Non-overridden close on Contract/Stateful/Formal requires a whole-run sign-off on
\*    current HEAD carrying at least one passing Step-4 blast-radius safety proof.
Step4RequiredOnWholeRun ==
    (closed /\ ~override_recorded /\ proof_tier \in {"contract", "stateful", "formal"})
        => (signoff_head = head /\ signoff_has_step4)

\* 3. Non-overridden close on Stateful/Formal requires a clean target="all" verification
\*    pack pass (doctor, clean teardown, git clean, 0 leaked processes) on current HEAD.
PackRequiresCleanTeardownAndHead ==
    (closed /\ ~override_recorded /\ proof_tier \in {"stateful", "formal"})
        => (pack_head = head /\ pack_clean)

\* 4. Non-overridden close on Formal requires a passing, falsified TLC model check on HEAD.
FormalRequiresFalsificationAndHead ==
    (closed /\ ~override_recorded /\ proof_tier = "formal")
        => (formal_head = head /\ formal_falsified)

\* 5. Advancing HEAD invalidates stale full-check and sign-off proofs: non-overridden
\*    close always requires both check_head and signoff_head to match current HEAD.
HeadAdvanceInvalidatesStaleProofs ==
    (closed /\ ~override_recorded)
        => (check_head = head /\ signoff_head = head)

\* 6. Once any PDD spec has been locked, it can never be overwritten, superseded, or withdrawn.
LockedSpecImmutable ==
    ever_locked => pdd_ok \in {"locked", "verified", "verified_with_draft"}

=============================================================================
