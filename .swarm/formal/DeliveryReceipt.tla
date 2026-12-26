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

>>> from pathlib import Path
>>> from subprocess import run, PIPE, STDOUT
>>> from tempfile import TemporaryDirectory
>>> def check_receipt(fault="None", probe=None):
...     spec = Path(".swarm/formal/DeliveryReceipt.tla")
...     with TemporaryDirectory() as tmp:
...         cfg = Path(tmp) / "receipt.cfg"
...         config = spec.with_suffix(".cfg").read_text().replace('"None"', f'"{fault}"')
...         cfg.write_text(config + (f"\nINVARIANT {probe}\n" if probe else ""))
...         args = ["tlc", "-workers", "auto", "-metadir", tmp + "/meta"]
...         positive = fault == "None" and not probe
...         if positive:
...             args.extend(["-dump", tmp + "/states"])
...         result = run(args + ["-config", cfg, spec], stdout=PIPE, stderr=STDOUT,
...                      text=True, timeout=30)
...         if positive:
...             assert result.returncode == 0, result.stdout
...             return next(Path(tmp).glob("states*")).read_text().split("State ")
...         assert result.returncode != 0 and "State 2:" in result.stdout, result.stdout
...         return result.stdout
>>> def test_receipt_candidates():
...     states = check_receipt()
...     for defect in ('"failed"', '"skipped"', "approved |-> FALSE"):
...         assert any('phase = "rejected"' in s and defect in s for s in states), defect
...     assert any('phase = "landed"' in s and 'landed |-> TRUE' in s for s in states)
>>> test_receipt_candidates()
>>> def test_landing_probes():
...     for probe, head, tree in [("NoInitialLanding", "h1", "t1"),
...                               ("NoChangedTreeLanding", "h2", "t2"),
...                               ("NoSameTreeLanding", "h2", "t1")]:
...         trace = check_receipt(probe=probe)
...         assert f"Invariant {probe} is violated" in trace, trace
...         last = trace.rsplit("State ", 1)[1]
...         assert 'phase = "landed"' in last and 'landed |-> TRUE' in last, last
...         assert f'head = "{head}"' in last and f'tree = "{tree}"' in last, last
>>> test_landing_probes()
>>> def test_receipt_faults():
...     for invariant, faults in [
...         ("DeliverySound", "BaselineCheck DegradedCouncil ReducedCouncil "
...                           "UnresolvedBlocker PendingDecision AcceptFailedCheck"),
...         ("IndependentVerdicts", "OmitMaintainability OmitReuse OmitRegression DuplicateVerdict"),
...         ("ExactCoverage", "EmptyEvidence PartialEvidence ExtraEvidence CrossIssueEvidence"),
...         ("FreshSignoff", "StaleHead StaleSameTree")]:
...         for fault in faults.split():
...             trace = check_receipt(fault)
...             assert f"Invariant {invariant} is violated" in trace, trace
...             if fault == "AcceptFailedCheck":
...                 last = trace.rsplit("State ", 1)[1]
...                 assert 'phase = "authorized"' in last and '"failed"' in last, last
>>> test_receipt_faults()

*)

\* Present every single-defect input even in the positive run.
\* Fault changes admission or invalidation only.
ReviewFaults == {"OmitMaintainability", "OmitReuse", "OmitRegression",
                 "DuplicateVerdict"}
EvidenceFaults == {"EmptyEvidence", "PartialEvidence", "ExtraEvidence",
                   "CrossIssueEvidence"}
AdmissionFaults == ReviewFaults \cup EvidenceFaults \cup
                   {"BaselineCheck", "DegradedCouncil", "ReducedCouncil",
                    "UnresolvedBlocker", "PendingDecision"}
ASSUME Fault \in AdmissionFaults \cup
       {"None", "AcceptFailedCheck", "StaleHead", "StaleSameTree"}
Inputs == AdmissionFaults \cup {"Clean", "FailedCheck", "MissingCheck", "Unapproved"}

\* One formal run with a required project check. Missing proofs are skipped.
RequiredChecks == {"full_check", "spec_tests", "project.formal"}
Outcomes(d) ==
    [name \in RequiredChecks |->
        CASE name = "spec_tests" /\ d = "FailedCheck" -> "failed"
          [] name = "project.formal" /\ d = "MissingCheck" -> "skipped"
          [] OTHER -> "passed"]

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

\* Bind check outcomes and a review round to this commit.
Collect ==
    /\ phase = "collect"
    /\ \E d \in Inputs :
        /\ proof' = [sha |-> head, oid |-> tree, outcomes |-> Outcomes(d),
                     inherited |-> d = "BaselineCheck"]
        /\ review' = [sha |-> head, oid |-> tree, names |-> Approvals(d),
                      degraded |-> d = "DegradedCouncil", reduced |-> d = "ReducedCouncil",
                      blocked |-> d = "UnresolvedBlocker", approved |-> d # "Unapproved"]
        /\ witnesses' = Merged(d)
        /\ pending' = (d = "PendingDecision")
    /\ phase' = "build"
    /\ UNCHANGED <<head, tree, receipt>>

Build ==
    /\ phase = "build"
    /\ receipt' = [result |-> head, oid |-> tree, checks |-> proof,
                   verdicts |-> review, evidence |-> witnesses,
                   approved |-> review.approved, landed |-> FALSE]
    /\ phase' = "inspect"
    /\ UNCHANGED <<head, tree, proof, review, witnesses, pending>>

Admit(r) ==
    /\ r.approved
    /\ \A name \in RequiredChecks :
        \/ r.checks.outcomes[name] = "passed"
        \/ (Fault = "AcceptFailedCheck" /\ r.checks.outcomes[name] = "failed")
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
    /\ receipt' = [receipt EXCEPT !.landed = TRUE]
    /\ UNCHANGED <<head, tree, proof, review, witnesses, pending>>

Next == Collect \/ Build \/ Inspect \/ Advance \/ Land
        \/ (phase \in {"landed", "rejected"} /\ UNCHANGED vars)

Signed == phase \in {"authorized", "landed"}

DeliverySound ==
    Signed => /\ receipt.landed = (phase = "landed")
              /\ receipt.approved
              /\ receipt.checks.sha = head /\ receipt.checks.oid = tree
              /\ receipt.checks.outcomes = [name \in RequiredChecks |-> "passed"]
              /\ ~pending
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
