-------------------------- MODULE DeliveryReceipt --------------------------
EXTENDS FiniteSets, Sequences

CONSTANT Fault

(* Repository checks run from the root with
   python3 -B -m doctest .swarm/formal/DeliveryReceipt.tla

>>> def test_receipt_files():
...     from pathlib import Path
...     import subprocess
...     root = Path(".swarm/formal")
...     assert not (root / "check").exists()
...     assert {p.name for p in root.glob("DeliveryReceipt*")} == {
...         "DeliveryReceipt.tla", "DeliveryReceipt.cfg"}
...     assert all(p.is_file() and (p.name == "README.md" or
...                (p.suffix in {".cfg", ".tla"} and p.with_suffix(".cfg").is_file()
...                 and p.with_suffix(".tla").is_file())) for p in root.iterdir())
...     subprocess.run(["python3", "-B", "scripts/check_v2_limits.py"],
...                    check=True, stdout=subprocess.PIPE)
>>> test_receipt_files()

*)

\* Present every single-defect input even in the positive run.
\* Fault changes admission or invalidation only.
ReviewFaults == {"OmitMaintainability", "OmitReuse", "OmitRegression",
                 "DuplicateVerdict"}
EvidenceFaults == {"EmptyEvidence", "PartialEvidence", "ExtraEvidence",
                   "CrossIssueEvidence"}
Inputs == ReviewFaults \cup EvidenceFaults \cup
          {"Clean", "BaselineCheck", "DegradedCouncil", "ReducedCouncil",
           "UnresolvedBlocker", "PendingDecision"}

\* Each slot represents an approved NamedStatus. A duplicate occupies a slot.
Approvals(d) ==
    CASE d = "OmitMaintainability" -> <<"council", "reuse", "regression">>
      [] d = "OmitReuse" -> <<"council", "maintainability", "regression">>
      [] d = "OmitRegression" -> <<"council", "maintainability", "reuse">>
      [] d = "DuplicateVerdict" -> <<"council", "maintainability", "reuse", "reuse">>
      [] OTHER -> <<"council", "maintainability", "reuse", "regression">>

\* Each pair denotes an issue requirement witnessed by a merged ticket with
\* a SHA. Swapping owners preserves the global set of requirement IDs.
Required == [i \in {"A", "B"} |-> IF i = "A" THEN {"x", "y"} ELSE {"z"}]
Merged(d) ==
    CASE d = "EmptyEvidence" -> {}
      [] d = "PartialEvidence" -> {<<"A","x">>, <<"B","z">>}
      [] d = "ExtraEvidence" -> {<<"A","x">>, <<"A","y">>, <<"B","z">>, <<"B","w">>}
      [] d = "CrossIssueEvidence" -> {<<"A","x">>, <<"B","y">>, <<"A","z">>}
      [] OTHER -> {<<"A","x">>, <<"A","y">>, <<"B","z">>}

VARIABLES phase, head, tree, proof, review, witnesses, pending, receipt
vars == <<phase, head, tree, proof, review, witnesses, pending, receipt>>

Init ==
    /\ phase = "collect"
    /\ head = "h1"
    /\ tree = "t1"
    /\ proof = "absent"
    /\ review = "absent"
    /\ witnesses = {}
    /\ pending = FALSE
    /\ receipt = "absent"

\* Aggregate passing checks and a round of approvals bound to this commit.
Collect ==
    /\ phase = "collect"
    /\ \E d \in Inputs :
        /\ proof' = [sha |-> head, oid |-> tree, inherited |-> d = "BaselineCheck"]
        /\ review' = [sha |-> head, oid |-> tree, names |-> Approvals(d),
                      degraded |-> d = "DegradedCouncil", reduced |-> d = "ReducedCouncil",
                      blocked |-> d = "UnresolvedBlocker"]
        /\ witnesses' = Merged(d)
        /\ pending' = (d = "PendingDecision")
    /\ phase' = "build"
    /\ UNCHANGED <<head, tree, receipt>>

Build ==
    /\ phase = "build"
    /\ receipt' = [result |-> head, oid |-> tree, checks |-> proof,
                   verdicts |-> review, evidence |-> witnesses]
    /\ phase' = "inspect"
    /\ UNCHANGED <<head, tree, proof, review, witnesses, pending>>

Admit(r) ==
    /\ ~r.checks.inherited \/ Fault = "BaselineCheck"
    /\ ~r.verdicts.degraded \/ Fault = "DegradedCouncil"
    /\ ~r.verdicts.reduced \/ Fault = "ReducedCouncil"
    /\ ~r.verdicts.blocked \/ Fault = "UnresolvedBlocker"
    /\ ~pending \/ Fault = "PendingDecision"
    /\ r.verdicts.names = Approvals("Clean")
       \/ (Fault \in ReviewFaults /\ r.verdicts.names = Approvals(Fault))
    /\ r.evidence = Merged("Clean")
       \/ (Fault \in EvidenceFaults /\ r.evidence = Merged(Fault))

Inspect ==
    /\ phase = "inspect"
    /\ phase' = IF Admit(receipt) THEN "authorized" ELSE "rejected"
    /\ UNCHANGED <<head, tree, proof, review, witnesses, pending, receipt>>

\* After approval a new commit may retain code_tree_oid. Invalidate authority
\* and collect again before replacing the old receipt, unless testing reuse.
Advance ==
    /\ phase = "authorized"
    /\ head = "h1"
    /\ head' = "h2"
    /\ tree' \in {"t1", "t2"}
    /\ phase' = IF (tree' = tree /\ Fault = "StaleSameTree")
                   \/ (tree' # tree /\ Fault = "StaleHead")
                THEN "authorized" ELSE "collect"
    /\ UNCHANGED <<proof, review, witnesses, pending, receipt>>

Land ==
    /\ phase = "authorized"
    /\ phase' = "landed"
    /\ UNCHANGED <<head, tree, proof, review, witnesses, pending, receipt>>

Next == Collect \/ Build \/ Inspect \/ Advance \/ Land
        \/ (phase \in {"landed", "rejected"} /\ UNCHANGED vars)

Signed == phase \in {"authorized", "landed"}

DeliverySound ==
    Signed => /\ ~pending
              /\ ~receipt.checks.inherited
              /\ ~receipt.verdicts.degraded
              /\ ~receipt.verdicts.reduced
              /\ ~receipt.verdicts.blocked

assertDistinct(names) == Cardinality({names[k] : k \in DOMAIN names}) = Len(names)

IndependentVerdicts ==
    Signed =>
        LET names == receipt.verdicts.names
            roles == {names[k] : k \in DOMAIN names}
        IN /\ roles = {"council", "maintainability", "reuse", "regression"}
           /\ assertDistinct(names)

ExactCoverage ==
    Signed =>
        /\ {p[1] : p \in receipt.evidence} = DOMAIN Required
        /\ \A i \in DOMAIN Required :
            {p[2] : p \in {q \in receipt.evidence : q[1] = i}} = Required[i]

FreshSignoff ==
    Signed =>
        /\ receipt.result = head /\ receipt.oid = tree
        /\ receipt.checks.sha = head /\ receipt.checks.oid = tree
        /\ receipt.verdicts.sha = head /\ receipt.verdicts.oid = tree

\* Each temporary invariant probe should yield a landed counterexample.
NoInitialLanding == ~(phase = "landed" /\ head = "h1")
NoChangedTreeLanding == ~(phase = "landed" /\ head = "h2" /\ tree = "t2")
NoSameTreeLanding == ~(phase = "landed" /\ head = "h2" /\ tree = "t1")
=============================================================================
