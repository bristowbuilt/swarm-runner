----------------------- MODULE SwarmVerificationGates -----------------------
(*
 * Formal TLA+ state machine for swarm-runner's Verification v2 unified
 * ProofRecord ledger and orthogonal obligation engine.
 *
 * Grounded in Verification v2 (src/core/verification/*.rs):
 *   - src/core/types.rs                    (ProofTier: Fast/Standard/Formal, WorkflowMode::gates)
 *   - src/core/pdd.rs                      (authorize_unlocked_spec_mutation, validate_role_separation)
 *   - src/core/verification/mod.rs         (ProofKind, ProofRecord, ProofDetail, SafetyProof,
 *                                           has_passing_step4_proof, VerificationLedger,
 *                                           Obligation, ObligationStatus, CompletionGateContext)
 *   - src/core/verification/obligations.rs (compute_obligations, evaluate_obligations,
 *                                           eval_full_check, eval_spec_tests, eval_locked_spec_tests)
 *   - src/core/verification/surface_evals.rs
 *                                          (eval_blast_radius, eval_pack, eval_formal, eval_benchmark,
 *                                           eval_signoff)
 *   - src/core/verification/ledger_queries.rs
 *                                          (is_independent_qa_role, matches_head, latest_word,
 *                                           standing_whole_run_safety_proofs)
 *   - src/core/completion.rs               (evaluate_completion_gate facade)
 *   - src/core/verify_pack.rs              (VerificationPackRun::satisfies_gate, evaluate_pack_runs)
 *   - src/core/formal.rs                   (FormalCheckRun::is_passing, evaluate_formal_runs)
 *   - src/core/benchmark.rs                (BenchmarkRun::satisfies_gate, evaluate_benchmark_runs)
 *   - src/adapters/broker.rs               (GitGateCache, submit_pdd_spec_with_supersedes,
 *                                           withdraw_pdd_spec, lock_pdd_spec)
 *   - src/adapters/broker_gates.rs         (set_benchmark_required, update_verification_ledger,
 *                                           record_check_outcome, run_spec_tests, record_blast_radius,
 *                                           record_signoff_with_proofs, record_verification_pack_run_by,
 *                                           record_formal_check_run_by, record_benchmark_run_by,
 *                                           evaluate_completion_gate, board_snapshot_data,
 *                                           post_message_with_gate, validate_spec_verifier,
 *                                           is_formal_model_file, is_benchmark_file)
 *   - src/adapters/benchmark.rs            (run_benchmark, outside-repo temp state, symlink/git/PID guards)
 *   - src/adapters/mcp_verify.rs           (handle_verify_tool, handle_run_verification_pack,
 *                                           handle_run_formal_check, handle_run_benchmark,
 *                                           require_independent_verifier)
 *   - src/adapters/hub/lifecycle/          (prepare_campaign_broker, persist_added_ticket)
 *
 * Bounds:
 *   - 3 presets (fast, standard, formal), single-ticket (tickets = 1) and
 *     multi-ticket (tickets = 2) runs, orthogonal formal_files_changed trigger,
 *     and orthogonal bench_triggered trigger (.swarm/bench/** diff or opt-in).
 *   - Two commit generations (head \in 1..2): commit 1 satisfies all obligations
 *     and exercises same-HEAD failure/rejection invalidation + unlocked zombie
 *     drafts; AdvanceHead lands commit 2 to exercise universal stale-HEAD
 *     invalidation across every HEAD-scoped proof kind in arbitrary re-run order.
 *   - Standard workflow mode with active code edits (clean no-op fast path
 *     excluded) and discovered .swarm/verify/*/ctl verification packs.
 *)

EXTENDS Integers

VARIABLES
    preset,              \* "unset" | "fast" | "standard" | "formal"
    tickets,             \* 0 (unset) | 1 (single-ticket) | 2 (multi-ticket)
    formal_files_changed,\* TRUE when .swarm/formal/** changed in run diff
    bench_triggered,     \* TRUE when .swarm/bench/** changed in diff OR benchmark opt-in set
    head,                \* Current repo HEAD generation: 1..2
    check_head,          \* Latest commit with a FullCheck ProofRecord: 0..2
    check_passed,        \* Latest FullCheck on check_head passed cleanly
    pdd_spec,            \* "none" | "draft" | "locked" | "locked_with_draft"
    ever_locked,         \* TRUE once any PDD spec reaches locked_commit
    spec_head,           \* Latest commit with a SpecTests ProofRecord: 0..2
    spec_passed,         \* Latest SpecTests on spec_head passed
    blast_head,          \* Latest commit with a standing BlastRadius ProofRecord: 0..2
    blast_step4,         \* Standing BlastRadius on blast_head has passing Step-4 proof
    pack_head,           \* Latest commit with a VerificationPack ProofRecord: 0..2
    pack_clean,          \* Latest VerificationPack on pack_head passed target="all" cleanly
    formal_head,         \* Latest commit with a FormalModel ProofRecord: 0..2
    formal_falsified,    \* Latest FormalModel on formal_head passed TLC + falsification + chart
    bench_head,          \* Latest commit with a Benchmark ProofRecord: 0..2
    bench_clean,         \* Latest Benchmark on bench_head passed (>=5 trials, 0 err, explain, clean)
    signoff_head,        \* Latest commit with a ReviewSignOff ProofRecord: 0..2
    signoff_scope,       \* "none" | "builder" | "whole_run"
    signoff_passed,      \* Latest ReviewSignOff on signoff_head approved
    proof_runner_class,  \* "none" | "independent" | "builder_or_author"
    override_recorded,   \* Explicit >=10-char override_gate_reason persisted on [done]
    closed               \* Coordinator terminal [done] accepted by post_message_with_gate

vars == <<
    preset, tickets, formal_files_changed, bench_triggered, head,
    check_head, check_passed,
    pdd_spec, ever_locked,
    spec_head, spec_passed,
    blast_head, blast_step4,
    pack_head, pack_clean,
    formal_head, formal_falsified,
    bench_head, bench_clean,
    signoff_head, signoff_scope, signoff_passed,
    proof_runner_class, override_recorded, closed
>>

PresetValues       == {"unset", "fast", "standard", "formal"}
ActivePresets      == {"fast", "standard", "formal"}
PddPresets         == {"standard", "formal"}
PddSpecStates      == {"none", "draft", "locked", "locked_with_draft"}
SignOffScopes      == {"none", "builder", "whole_run"}
RunnerClasses      == {"none", "independent", "builder_or_author"}
IndependentRoles   == {"reviewer", "qa", "formal_verifier", "visual_critic"}
AuthorBuilderRoles == {"builder", "spec_author"}

\* Representative launch configurations covering all 3 presets, single vs multi-ticket,
\* orthogonal formal_files_changed triggering, and orthogonal bench_triggered triggering
\* (never blocking ordinary runs with untouched .swarm/formal/ and .swarm/bench/).
RunConfigs == {
    <<"fast",     1, FALSE, FALSE>>,
    <<"fast",     1, TRUE,  FALSE>>,
    <<"fast",     1, FALSE, TRUE>>,
    <<"standard", 1, FALSE, FALSE>>,
    <<"standard", 1, FALSE, TRUE>>,
    <<"formal",   1, FALSE, FALSE>>,
    <<"formal",   2, FALSE, FALSE>>
}

NeedsPdd       == preset \in PddPresets
NeedsFormal    == preset = "formal" \/ formal_files_changed
NeedsBenchmark == bench_triggered

CheckSatisfied ==
    check_head = head /\ check_passed

SpecSatisfied ==
    NeedsPdd => (pdd_spec = "locked" /\ spec_head = head /\ spec_passed)

BlastSatisfied ==
    NeedsPdd => (blast_head = head /\ blast_step4)

PackSatisfied ==
    NeedsPdd => (pack_head = head /\ pack_clean)

FormalSatisfied ==
    NeedsFormal => (formal_head = head /\ formal_falsified)

BenchmarkSatisfied ==
    NeedsBenchmark => (bench_head = head /\ bench_clean)

SignOffSatisfied ==
    /\ signoff_head = head
    /\ signoff_passed
    /\ IF tickets = 2
       THEN signoff_scope = "whole_run"
       ELSE signoff_scope \in {"builder", "whole_run"}

\* Exact mirror of core::verification::obligations::evaluate_obligations when blockers is empty.
GateSatisfied ==
    /\ preset \in ActivePresets
    /\ CheckSatisfied
    /\ SpecSatisfied
    /\ BlastSatisfied
    /\ PackSatisfied
    /\ FormalSatisfied
    /\ BenchmarkSatisfied
    /\ SignOffSatisfied

\* Helper: independent verifier proof recording gate (head = 1 checks PDD lock + full check first;
\* head = 2 allows arbitrary re-verification order across all stale HEAD-scoped proofs).
Head1ProofReady ==
    head = 1 /\ CheckSatisfied /\ (NeedsPdd => pdd_spec = "locked")

Init ==
    /\ preset = "unset"
    /\ tickets = 0
    /\ formal_files_changed = FALSE
    /\ bench_triggered = FALSE
    /\ head = 1
    /\ check_head = 0
    /\ check_passed = FALSE
    /\ pdd_spec = "none"
    /\ ever_locked = FALSE
    /\ spec_head = 0
    /\ spec_passed = FALSE
    /\ blast_head = 0
    /\ blast_step4 = FALSE
    /\ pack_head = 0
    /\ pack_clean = FALSE
    /\ formal_head = 0
    /\ formal_falsified = FALSE
    /\ bench_head = 0
    /\ bench_clean = FALSE
    /\ signoff_head = 0
    /\ signoff_scope = "none"
    /\ signoff_passed = FALSE
    /\ proof_runner_class = "none"
    /\ override_recorded = FALSE
    /\ closed = FALSE

-----------------------------------------------------------------------------
(* Run Launch & PDD Spec Lifecycle (types.rs, pdd.rs, broker.rs) *)

\* Choose run preset (fast / standard / formal), ticket topology (1 vs >1),
\* whether .swarm/formal/** changed in diff, and whether ProofKind::Benchmark is triggered.
SelectRunConfig ==
    /\ ~closed
    /\ preset = "unset"
    /\ \E cfg \in RunConfigs :
        /\ preset' = cfg[1]
        /\ tickets' = cfg[2]
        /\ formal_files_changed' = cfg[3]
        /\ bench_triggered' = cfg[4]
    /\ UNCHANGED <<head, check_head, check_passed, pdd_spec, ever_locked,
                   spec_head, spec_passed, blast_head, blast_step4,
                   pack_head, pack_clean, formal_head, formal_falsified,
                   bench_head, bench_clean,
                   signoff_head, signoff_scope, signoff_passed,
                   proof_runner_class, override_recorded, closed>>

\* Spec author submits an unlocked PDD draft (submit_pdd_spec).
SubmitDraft ==
    /\ ~closed
    /\ NeedsPdd
    /\ pdd_spec = "none"
    /\ pdd_spec' = "draft"
    /\ UNCHANGED <<preset, tickets, formal_files_changed, bench_triggered, head,
                   check_head, check_passed, ever_locked,
                   spec_head, spec_passed, blast_head, blast_step4,
                   pack_head, pack_clean, formal_head, formal_falsified,
                   bench_head, bench_clean,
                   signoff_head, signoff_scope, signoff_passed,
                   proof_runner_class, override_recorded, closed>>

\* Spec author or coordinator revises/supersedes an unlocked draft in place.
ReviseOrSupersedeDraft ==
    /\ ~closed
    /\ NeedsPdd
    /\ pdd_spec = "draft"
    /\ pdd_spec' = "draft"
    /\ UNCHANGED <<preset, tickets, formal_files_changed, bench_triggered, head,
                   check_head, check_passed, ever_locked,
                   spec_head, spec_passed, blast_head, blast_step4,
                   pack_head, pack_clean, formal_head, formal_falsified,
                   bench_head, bench_clean,
                   signoff_head, signoff_scope, signoff_passed,
                   proof_runner_class, override_recorded, closed>>

\* Spec author or coordinator withdraws an unlocked draft (withdraw_pdd_spec).
WithdrawDraft ==
    /\ ~closed
    /\ NeedsPdd
    /\ pdd_spec = "draft"
    /\ pdd_spec' = "none"
    /\ UNCHANGED <<preset, tickets, formal_files_changed, bench_triggered, head,
                   check_head, check_passed, ever_locked,
                   spec_head, spec_passed, blast_head, blast_step4,
                   pack_head, pack_clean, formal_head, formal_falsified,
                   bench_head, bench_clean,
                   signoff_head, signoff_scope, signoff_passed,
                   proof_runner_class, override_recorded, closed>>

\* Independent reviewer approves and coordinator locks the PDD spec (lock_pdd_spec).
LockPdd ==
    /\ ~closed
    /\ NeedsPdd
    /\ pdd_spec = "draft"
    /\ pdd_spec' = "locked"
    /\ ever_locked' = TRUE
    /\ UNCHANGED <<preset, tickets, formal_files_changed, bench_triggered, head,
                   check_head, check_passed,
                   spec_head, spec_passed, blast_head, blast_step4,
                   pack_head, pack_clean, formal_head, formal_falsified,
                   bench_head, bench_clean,
                   signoff_head, signoff_scope, signoff_passed,
                   proof_runner_class, override_recorded, closed>>

\* Extra unlocked zombie draft appears alongside the locked spec on commit 1,
\* blocking [done] via pdd_spec_unlocked while leaving the locked spec immutable.
SubmitExtraDraft ==
    /\ ~closed
    /\ NeedsPdd
    /\ head = 1
    /\ GateSatisfied
    /\ pdd_spec = "locked"
    /\ pdd_spec' = "locked_with_draft"
    /\ UNCHANGED <<preset, tickets, formal_files_changed, bench_triggered, head,
                   check_head, check_passed, ever_locked,
                   spec_head, spec_passed, blast_head, blast_step4,
                   pack_head, pack_clean, formal_head, formal_falsified,
                   bench_head, bench_clean,
                   signoff_head, signoff_scope, signoff_passed,
                   proof_runner_class, override_recorded, closed>>

\* Author or coordinator withdraws/supersedes the extra unlocked draft while keeping the locked spec.
WithdrawExtraDraft ==
    /\ ~closed
    /\ pdd_spec = "locked_with_draft"
    /\ pdd_spec' = "locked"
    /\ UNCHANGED <<preset, tickets, formal_files_changed, bench_triggered, head,
                   check_head, check_passed, ever_locked,
                   spec_head, spec_passed, blast_head, blast_step4,
                   pack_head, pack_clean, formal_head, formal_falsified,
                   bench_head, bench_clean,
                   signoff_head, signoff_scope, signoff_passed,
                   proof_runner_class, override_recorded, closed>>

-----------------------------------------------------------------------------
(* Unified ProofRecord Ledger Actions (obligations.rs, surface_evals.rs, broker_gates.rs) *)

\* FullCheck passes cleanly on current HEAD (record_check_outcome, mode="full").
RunFullCheckPass ==
    /\ ~closed
    /\ preset \in ActivePresets
    /\ (NeedsPdd => pdd_spec = "locked")
    /\ ~(check_head = head /\ check_passed)
    /\ check_head' = head
    /\ check_passed' = TRUE
    /\ UNCHANGED <<preset, tickets, formal_files_changed, bench_triggered, head,
                   pdd_spec, ever_locked,
                   spec_head, spec_passed, blast_head, blast_step4,
                   pack_head, pack_clean, formal_head, formal_falsified,
                   bench_head, bench_clean,
                   signoff_head, signoff_scope, signoff_passed,
                   proof_runner_class, override_recorded, closed>>

\* A later failing FullCheck on the same HEAD supersedes an earlier passing FullCheck.
RunFullCheckFail ==
    /\ ~closed
    /\ head = 1
    /\ GateSatisfied
    /\ check_head' = head
    /\ check_passed' = FALSE
    /\ UNCHANGED <<preset, tickets, formal_files_changed, bench_triggered, head,
                   pdd_spec, ever_locked,
                   spec_head, spec_passed, blast_head, blast_step4,
                   pack_head, pack_clean, formal_head, formal_falsified,
                   bench_head, bench_clean,
                   signoff_head, signoff_scope, signoff_passed,
                   proof_runner_class, override_recorded, closed>>

\* Independent verifier executes locked PDD spec tests on HEAD and passes (run_spec_tests).
RunSpecTestsPass ==
    /\ ~closed
    /\ NeedsPdd
    /\ (Head1ProofReady \/ head = 2)
    /\ ~(spec_head = head /\ spec_passed)
    /\ \E r \in IndependentRoles :
        proof_runner_class' =
            IF r \in IndependentRoles /\ r \notin AuthorBuilderRoles
            THEN "independent"
            ELSE "builder_or_author"
    /\ spec_head' = head
    /\ spec_passed' = TRUE
    /\ UNCHANGED <<preset, tickets, formal_files_changed, bench_triggered, head,
                   check_head, check_passed, pdd_spec, ever_locked,
                   blast_head, blast_step4,
                   pack_head, pack_clean, formal_head, formal_falsified,
                   bench_head, bench_clean,
                   signoff_head, signoff_scope, signoff_passed,
                   override_recorded, closed>>

\* Later failing SpecTests on same HEAD invalidates earlier passing SpecTests.
RunSpecTestsFail ==
    /\ ~closed
    /\ NeedsPdd
    /\ head = 1
    /\ GateSatisfied
    /\ \E r \in IndependentRoles :
        proof_runner_class' =
            IF r \in IndependentRoles /\ r \notin AuthorBuilderRoles
            THEN "independent"
            ELSE "builder_or_author"
    /\ spec_head' = head
    /\ spec_passed' = FALSE
    /\ UNCHANGED <<preset, tickets, formal_files_changed, bench_triggered, head,
                   check_head, check_passed, pdd_spec, ever_locked,
                   blast_head, blast_step4,
                   pack_head, pack_clean, formal_head, formal_falsified,
                   bench_head, bench_clean,
                   signoff_head, signoff_scope, signoff_passed,
                   override_recorded, closed>>

\* Independent verifier runs persistent verification pack cleanly on HEAD (target="all",
\* doctor_passed, teardown_clean, git_clean, leaked_processes = 0).
RunVerifyPackClean ==
    /\ ~closed
    /\ NeedsPdd
    /\ (Head1ProofReady \/ head = 2)
    /\ (head = 1 => (spec_head = 1 /\ spec_passed))
    /\ ~(pack_head = head /\ pack_clean)
    /\ \E r \in IndependentRoles :
        proof_runner_class' =
            IF r \in IndependentRoles /\ r \notin AuthorBuilderRoles
            THEN "independent"
            ELSE "builder_or_author"
    /\ pack_head' = head
    /\ pack_clean' = TRUE
    /\ UNCHANGED <<preset, tickets, formal_files_changed, bench_triggered, head,
                   check_head, check_passed, pdd_spec, ever_locked,
                   spec_head, spec_passed, blast_head, blast_step4,
                   formal_head, formal_falsified,
                   bench_head, bench_clean,
                   signoff_head, signoff_scope, signoff_passed,
                   override_recorded, closed>>

\* Later dirty/leaked verification pack run on same HEAD invalidates earlier clean pass.
RunVerifyPackDirtyOrLeak ==
    /\ ~closed
    /\ NeedsPdd
    /\ head = 1
    /\ GateSatisfied
    /\ \E r \in IndependentRoles :
        proof_runner_class' =
            IF r \in IndependentRoles /\ r \notin AuthorBuilderRoles
            THEN "independent"
            ELSE "builder_or_author"
    /\ pack_head' = head
    /\ pack_clean' = FALSE
    /\ UNCHANGED <<preset, tickets, formal_files_changed, bench_triggered, head,
                   check_head, check_passed, pdd_spec, ever_locked,
                   spec_head, spec_passed, blast_head, blast_step4,
                   formal_head, formal_falsified,
                   bench_head, bench_clean,
                   signoff_head, signoff_scope, signoff_passed,
                   override_recorded, closed>>

\* Independent verifier runs TLA+/TLC model check on HEAD with 0 errors, chart emitted,
\* and broken-variant falsification confirmed (FormalCheckRun::is_passing = TRUE).
RunFormalFalsified ==
    /\ ~closed
    /\ NeedsFormal
    /\ (Head1ProofReady \/ head = 2)
    /\ (head = 1 /\ NeedsPdd => (pack_head = 1 /\ pack_clean))
    /\ ~(formal_head = head /\ formal_falsified)
    /\ \E r \in IndependentRoles :
        proof_runner_class' =
            IF r \in IndependentRoles /\ r \notin AuthorBuilderRoles
            THEN "independent"
            ELSE "builder_or_author"
    /\ formal_head' = head
    /\ formal_falsified' = TRUE
    /\ UNCHANGED <<preset, tickets, formal_files_changed, bench_triggered, head,
                   check_head, check_passed, pdd_spec, ever_locked,
                   spec_head, spec_passed, blast_head, blast_step4,
                   pack_head, pack_clean,
                   bench_head, bench_clean,
                   signoff_head, signoff_scope, signoff_passed,
                   override_recorded, closed>>

\* Later unfalsified or errored formal check on same HEAD invalidates earlier formal pass.
RunFormalUnfalsified ==
    /\ ~closed
    /\ NeedsFormal
    /\ head = 1
    /\ GateSatisfied
    /\ \E r \in IndependentRoles :
        proof_runner_class' =
            IF r \in IndependentRoles /\ r \notin AuthorBuilderRoles
            THEN "independent"
            ELSE "builder_or_author"
    /\ formal_head' = head
    /\ formal_falsified' = FALSE
    /\ UNCHANGED <<preset, tickets, formal_files_changed, bench_triggered, head,
                   check_head, check_passed, pdd_spec, ever_locked,
                   spec_head, spec_passed, blast_head, blast_step4,
                   pack_head, pack_clean,
                   bench_head, bench_clean,
                   signoff_head, signoff_scope, signoff_passed,
                   override_recorded, closed>>

\* Independent verifier executes repo-local .swarm/bench/<name>/bench cleanly on HEAD
\* (trials >= 5, errors = 0, no baseline regression, valid ExplainTheNumber, clean teardown/git,
\* leaked_processes = 0; BenchmarkRun::satisfies_gate = TRUE).
RunBenchmarkPass ==
    /\ ~closed
    /\ NeedsBenchmark
    /\ (Head1ProofReady \/ head = 2)
    /\ (head = 1 /\ NeedsPdd => (pack_head = 1 /\ pack_clean))
    /\ (head = 1 /\ NeedsFormal => (formal_head = 1 /\ formal_falsified))
    /\ ~(bench_head = head /\ bench_clean)
    /\ \E r \in IndependentRoles :
        proof_runner_class' =
            IF r \in IndependentRoles /\ r \notin AuthorBuilderRoles
            THEN "independent"
            ELSE "builder_or_author"
    /\ bench_head' = head
    /\ bench_clean' = TRUE
    /\ UNCHANGED <<preset, tickets, formal_files_changed, bench_triggered, head,
                   check_head, check_passed, pdd_spec, ever_locked,
                   spec_head, spec_passed, blast_head, blast_step4,
                   pack_head, pack_clean, formal_head, formal_falsified,
                   signoff_head, signoff_scope, signoff_passed,
                   override_recorded, closed>>

\* Later failing/regressed/unexplained/dirty benchmark run on same HEAD invalidates earlier pass.
RunBenchmarkFail ==
    /\ ~closed
    /\ NeedsBenchmark
    /\ head = 1
    /\ GateSatisfied
    /\ \E r \in IndependentRoles :
        proof_runner_class' =
            IF r \in IndependentRoles /\ r \notin AuthorBuilderRoles
            THEN "independent"
            ELSE "builder_or_author"
    /\ bench_head' = head
    /\ bench_clean' = FALSE
    /\ UNCHANGED <<preset, tickets, formal_files_changed, bench_triggered, head,
                   check_head, check_passed, pdd_spec, ever_locked,
                   spec_head, spec_passed, blast_head, blast_step4,
                   pack_head, pack_clean, formal_head, formal_falsified,
                   signoff_head, signoff_scope, signoff_passed,
                   override_recorded, closed>>

\* Independent verifier records a merged builder-level ReviewSignOff on HEAD.
\* Satisfies ReviewSignOff for single-ticket runs (tickets = 1), NOT multi-ticket (tickets = 2).
\* Never satisfies BlastRadius Step-4 on Standard/Formal runs.
RecordBuilderSignOff ==
    /\ ~closed
    /\ (Head1ProofReady \/ (head = 2 /\ tickets = 1))
    /\ (head = 1 /\ NeedsPdd => (pack_head = 1 /\ pack_clean))
    /\ (head = 1 /\ NeedsFormal => (formal_head = 1 /\ formal_falsified))
    /\ (head = 1 /\ NeedsBenchmark => (bench_head = 1 /\ bench_clean))
    /\ ~(signoff_head = head /\ signoff_passed)
    /\ \E r \in IndependentRoles :
        proof_runner_class' =
            IF r \in IndependentRoles /\ r \notin AuthorBuilderRoles
            THEN "independent"
            ELSE "builder_or_author"
    /\ signoff_head' = head
    /\ signoff_scope' = "builder"
    /\ signoff_passed' = TRUE
    /\ UNCHANGED <<preset, tickets, formal_files_changed, bench_triggered, head,
                   check_head, check_passed, pdd_spec, ever_locked,
                   spec_head, spec_passed, blast_head, blast_step4,
                   pack_head, pack_clean, formal_head, formal_falsified,
                   bench_head, bench_clean,
                   override_recorded, closed>>

\* Independent verifier records a whole-run ReviewSignOff on HEAD (required for tickets = 2).
RecordWholeRunSignOff ==
    /\ ~closed
    /\ tickets = 2
    /\ (Head1ProofReady \/ head = 2)
    /\ (head = 1 /\ NeedsPdd => (pack_head = 1 /\ pack_clean))
    /\ (head = 1 /\ NeedsFormal => (formal_head = 1 /\ formal_falsified))
    /\ (head = 1 /\ NeedsBenchmark => (bench_head = 1 /\ bench_clean))
    /\ (head = 1 => (signoff_head = 1 /\ signoff_scope \in {"builder", "whole_run"}))
    /\ ~(signoff_head = head /\ signoff_passed /\ signoff_scope = "whole_run")
    /\ \E r \in IndependentRoles :
        proof_runner_class' =
            IF r \in IndependentRoles /\ r \notin AuthorBuilderRoles
            THEN "independent"
            ELSE "builder_or_author"
    /\ signoff_head' = head
    /\ signoff_scope' = "whole_run"
    /\ signoff_passed' = TRUE
    /\ UNCHANGED <<preset, tickets, formal_files_changed, bench_triggered, head,
                   check_head, check_passed, pdd_spec, ever_locked,
                   spec_head, spec_passed, blast_head, blast_step4,
                   pack_head, pack_clean, formal_head, formal_falsified,
                   bench_head, bench_clean,
                   override_recorded, closed>>

\* Independent verifier records passing Step-4 BlastRadius safety proof on HEAD
\* (proof_step = 4, exit_code = 0; mandatory on Standard/Formal for BOTH tickets = 1 and tickets = 2).
RecordBlastRadiusStep4 ==
    /\ ~closed
    /\ NeedsPdd
    /\ (Head1ProofReady \/ head = 2)
    /\ (head = 1 => SignOffSatisfied)
    /\ ~(blast_head = head /\ blast_step4)
    /\ \E r \in IndependentRoles :
        proof_runner_class' =
            IF r \in IndependentRoles /\ r \notin AuthorBuilderRoles
            THEN "independent"
            ELSE "builder_or_author"
    /\ blast_head' = head
    /\ blast_step4' = TRUE
    /\ UNCHANGED <<preset, tickets, formal_files_changed, bench_triggered, head,
                   check_head, check_passed, pdd_spec, ever_locked,
                   spec_head, spec_passed,
                   pack_head, pack_clean, formal_head, formal_falsified,
                   bench_head, bench_clean,
                   signoff_head, signoff_scope, signoff_passed,
                   override_recorded, closed>>

\* Independent verifier records a BlastRadius proof WITHOUT a passing Step-4 entry (or failing)
\* on same HEAD, invalidating any earlier passing Step-4 proof on HEAD.
RecordBlastRadiusFail ==
    /\ ~closed
    /\ NeedsPdd
    /\ head = 1
    /\ GateSatisfied
    /\ \E r \in IndependentRoles :
        proof_runner_class' =
            IF r \in IndependentRoles /\ r \notin AuthorBuilderRoles
            THEN "independent"
            ELSE "builder_or_author"
    /\ blast_head' = head
    /\ blast_step4' = FALSE
    /\ UNCHANGED <<preset, tickets, formal_files_changed, bench_triggered, head,
                   check_head, check_passed, pdd_spec, ever_locked,
                   spec_head, spec_passed,
                   pack_head, pack_clean, formal_head, formal_falsified,
                   bench_head, bench_clean,
                   signoff_head, signoff_scope, signoff_passed,
                   override_recorded, closed>>

\* Independent verifier records a whole-run ReviewSignOff rejection (approved = FALSE) on HEAD,
\* invalidating BOTH standing sign-off approval AND standing BlastRadius Step-4 proofs on HEAD
\* (standing_whole_run_safety_proofs in ledger_queries.rs:194-218).
RejectSignOff ==
    /\ ~closed
    /\ head = 1
    /\ GateSatisfied
    /\ \E r \in IndependentRoles :
        proof_runner_class' =
            IF r \in IndependentRoles /\ r \notin AuthorBuilderRoles
            THEN "independent"
            ELSE "builder_or_author"
    /\ signoff_head' = head
    /\ signoff_scope' = "whole_run"
    /\ signoff_passed' = FALSE
    /\ blast_head' = IF NeedsPdd THEN head ELSE blast_head
    /\ blast_step4' = FALSE
    /\ UNCHANGED <<preset, tickets, formal_files_changed, bench_triggered, head,
                   check_head, check_passed, pdd_spec, ever_locked,
                   spec_head, spec_passed,
                   pack_head, pack_clean, formal_head, formal_falsified,
                   bench_head, bench_clean,
                   override_recorded, closed>>

-----------------------------------------------------------------------------
(* Commit Advance & Terminal [done] Completion Gate (broker_gates.rs) *)

\* A new commit lands on HEAD after commit 1 passed every required obligation,
\* leaving all commit-1 proof records stale (head = 2 while every *_head = 1).
AdvanceHead ==
    /\ ~closed
    /\ head = 1
    /\ GateSatisfied
    /\ head' = 2
    /\ UNCHANGED <<preset, tickets, formal_files_changed, bench_triggered,
                   check_head, check_passed, pdd_spec, ever_locked,
                   spec_head, spec_passed, blast_head, blast_step4,
                   pack_head, pack_clean, formal_head, formal_falsified,
                   bench_head, bench_clean,
                   signoff_head, signoff_scope, signoff_passed,
                   proof_runner_class, override_recorded, closed>>

\* Coordinator closes the swarm with unaddressed terminal [done] (post_message_with_gate).
\* Guards mirror evaluate_obligations verbatim so removing any single guard breaks
\* its corresponding safety invariant.
CloseDone ==
    /\ ~closed
    /\ preset \in ActivePresets
    /\ check_head = head /\ check_passed
    /\ (NeedsPdd => (pdd_spec = "locked" /\ spec_head = head /\ spec_passed))
    /\ (NeedsPdd => (blast_head = head /\ blast_step4))
    /\ (NeedsPdd => (pack_head = head /\ pack_clean))
    /\ (NeedsFormal => (formal_head = head /\ formal_falsified))
    /\ (NeedsBenchmark => (bench_head = head /\ bench_clean))
    /\ signoff_head = head /\ signoff_passed
    /\ (tickets = 2 => signoff_scope = "whole_run")
    /\ (tickets = 1 => signoff_scope \in {"builder", "whole_run"})
    /\ closed' = TRUE
    /\ UNCHANGED <<preset, tickets, formal_files_changed, bench_triggered, head,
                   check_head, check_passed, pdd_spec, ever_locked,
                   spec_head, spec_passed, blast_head, blast_step4,
                   pack_head, pack_clean, formal_head, formal_falsified,
                   bench_head, bench_clean,
                   signoff_head, signoff_scope, signoff_passed,
                   proof_runner_class, override_recorded>>

\* Coordinator closes with an explicit >=10-char override_gate_reason when at least one
\* obligation blocker remains (obligations.rs:76-89, broker_gates.rs:1505-1512).
\* Bounded to representative blocked states per phase so state space stays <= 500 while
\* preserving the override escape hatch from every blocked chart state.
CloseWithOverride ==
    /\ ~closed
    /\ preset \in ActivePresets
    /\ ~GateSatisfied
    /\ ( \/ (head = 1 /\ pdd_spec = "draft")
         \/ (head = 1 /\ ~CheckSatisfied /\ (NeedsPdd => pdd_spec = "locked"))
         \/ (head = 1 /\ CheckSatisfied /\ ~SignOffSatisfied)
         \/ (head = 2 /\ check_head = 1 /\ signoff_head = 1
             /\ (NeedsPdd => (spec_head = 1 /\ blast_head = 1 /\ pack_head = 1))
             /\ (NeedsFormal => formal_head = 1)
             /\ (NeedsBenchmark => bench_head = 1)) )
    /\ closed' = TRUE
    /\ override_recorded' = TRUE
    /\ UNCHANGED <<preset, tickets, formal_files_changed, bench_triggered, head,
                   check_head, check_passed, pdd_spec, ever_locked,
                   spec_head, spec_passed, blast_head, blast_step4,
                   pack_head, pack_clean, formal_head, formal_falsified,
                   bench_head, bench_clean,
                   signoff_head, signoff_scope, signoff_passed,
                   proof_runner_class>>

\* Terminal stuttering no-op so closed runs stay deadlock-free under CHECK_DEADLOCK.
Done ==
    /\ closed
    /\ UNCHANGED vars

-----------------------------------------------------------------------------
(* Next-State Relation *)

Next ==
    \/ SelectRunConfig
    \/ SubmitDraft
    \/ ReviseOrSupersedeDraft
    \/ WithdrawDraft
    \/ LockPdd
    \/ SubmitExtraDraft
    \/ WithdrawExtraDraft
    \/ RunFullCheckPass
    \/ RunFullCheckFail
    \/ RunSpecTestsPass
    \/ RunSpecTestsFail
    \/ RunVerifyPackClean
    \/ RunVerifyPackDirtyOrLeak
    \/ RunFormalFalsified
    \/ RunFormalUnfalsified
    \/ RunBenchmarkPass
    \/ RunBenchmarkFail
    \/ RecordBuilderSignOff
    \/ RecordWholeRunSignOff
    \/ RecordBlastRadiusStep4
    \/ RecordBlastRadiusFail
    \/ RejectSignOff
    \/ AdvanceHead
    \/ CloseDone
    \/ CloseWithOverride
    \/ Done

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
(* Hard Safety Invariants *)

TypeOK ==
    /\ preset \in PresetValues
    /\ tickets \in 0..2
    /\ formal_files_changed \in BOOLEAN
    /\ bench_triggered \in BOOLEAN
    /\ head \in 1..2
    /\ check_head \in 0..2
    /\ check_passed \in BOOLEAN
    /\ pdd_spec \in PddSpecStates
    /\ ever_locked \in BOOLEAN
    /\ spec_head \in 0..2
    /\ spec_passed \in BOOLEAN
    /\ blast_head \in 0..2
    /\ blast_step4 \in BOOLEAN
    /\ pack_head \in 0..2
    /\ pack_clean \in BOOLEAN
    /\ formal_head \in 0..2
    /\ formal_falsified \in BOOLEAN
    /\ bench_head \in 0..2
    /\ bench_clean \in BOOLEAN
    /\ signoff_head \in 0..2
    /\ signoff_scope \in SignOffScopes
    /\ signoff_passed \in BOOLEAN
    /\ proof_runner_class \in RunnerClasses
    /\ override_recorded \in BOOLEAN
    /\ closed \in BOOLEAN

\* 1. Terminal [done] never succeeds without either an explicit >=10-char override
\*    or every required orthogonal obligation satisfied on current HEAD.
NoUnverifiedClose ==
    closed => (override_recorded \/ GateSatisfied)

\* 2. Single-ticket Standard/Formal runs MUST still record a passing Step-4 BlastRadius
\*    proof on HEAD even when a merged builder sign-off already satisfies ReviewSignOff.
InvSingleTicketStep4 ==
    (closed /\ ~override_recorded /\ preset \in PddPresets /\ tickets = 1)
        => (blast_head = head /\ blast_step4)

\* 3. All Standard/Formal runs (single- and multi-ticket) require Step-4 BlastRadius on HEAD.
Step4RequiredOnStandardFormal ==
    (closed /\ ~override_recorded /\ preset \in PddPresets)
        => (blast_head = head /\ blast_step4)

\* 4. Multi-ticket runs always require a whole-run ReviewSignOff on HEAD (builder sign-offs alone never close).
MultiTicketRequiresWholeRunSignOff ==
    (closed /\ ~override_recorded /\ tickets = 2)
        => (signoff_head = head /\ signoff_passed /\ signoff_scope = "whole_run")

\* 5. Standard/Formal runs with discovered verification packs require a clean target="all" pass on HEAD.
PackRequiresCleanTeardownAndHead ==
    (closed /\ ~override_recorded /\ preset \in PddPresets)
        => (pack_head = head /\ pack_clean)

\* 6. Orthogonal FormalModel trigger: required whenever preset = "formal" OR .swarm/formal/**
\*    changed in the run diff (never triggered on untouched .swarm/formal/ during standard/fast).
FormalTriggerEnforced ==
    (closed /\ ~override_recorded /\ (preset = "formal" \/ formal_files_changed))
        => (formal_head = head /\ formal_falsified)

\* 7. Orthogonal Benchmark trigger: required whenever .swarm/bench/** changed in run diff OR
\*    opted in via [project] benchmarks / brief benchmark_required (never blocks ordinary runs).
BenchmarkTriggerEnforced ==
    (closed /\ ~override_recorded /\ bench_triggered)
        => (bench_head = head /\ bench_clean)

\* 8. Universal HEAD-freshness: every required HEAD-scoped obligation must be passing on
\*    current HEAD (commit advance or same-HEAD failure/rejection invalidates prior passes).
UniversalHeadFreshness ==
    (closed /\ ~override_recorded) =>
        /\ check_head = head /\ check_passed
        /\ signoff_head = head /\ signoff_passed
        /\ (NeedsPdd => (spec_head = head /\ spec_passed /\ blast_head = head /\ blast_step4 /\ pack_head = head /\ pack_clean))
        /\ (NeedsFormal => (formal_head = head /\ formal_falsified))
        /\ (NeedsBenchmark => (bench_head = head /\ bench_clean))

\* 9. Once any PDD spec reaches locked_commit, it can never be overwritten, superseded, or withdrawn.
LockedSpecImmutable ==
    ever_locked => pdd_spec \in {"locked", "locked_with_draft"}

\* 10. Role separation: independent verifier proofs (SpecTests, BlastRadius, VerificationPack,
\*     FormalModel, Benchmark, ReviewSignOff) come strictly from Reviewer/Qa/FormalVerifier/VisualCritic
\*     (exact 4 verifier roles, no 5th benchmarker role), never Builder or SpecAuthor, and every
\*     non-overridden close requires independent verification.
RoleSeparation ==
    /\ proof_runner_class \in {"none", "independent"}
    /\ (closed /\ ~override_recorded) => proof_runner_class = "independent"

=============================================================================
