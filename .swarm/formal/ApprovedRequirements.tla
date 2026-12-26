Ticket workspace check before merging sibling specs. Run from the repository
root with python3 -B -m doctest .swarm/formal/ApprovedRequirements.tla

>>> from pathlib import Path
>>> import subprocess
>>> def test_ticket_artifacts():
...     names = {p.name for p in Path(".swarm/formal").iterdir()}
...     assert names == {"ApprovedRequirements.tla", "ApprovedRequirements.cfg"}, names
...     subprocess.check_output(["python3", "-B", "scripts/check_v2_limits.py"])
>>> test_ticket_artifacts()

------------------------ MODULE ApprovedRequirements ------------------------
CONSTANT Fault
ASSUME Fault \in {"None", "RewriteApproval", "DropRequirement",
                  "InventRequirement", "SwapIssues", "TruncateResume",
                  "SubstituteFixRev"}

\* One ticket per issue. Swapping the sets preserves their union.
Approved == [design_rev |-> "v1",
             requirements |-> [a |-> {"R1", "R2"}, b |-> {"R3"}]]
Truncate(d) == [d EXCEPT !.requirements.a = @ \ {"R2"}]
ChangeRev(d) == [d EXCEPT !.design_rev = "v2"]
Absent == [i \in {} |-> i]

VARIABLES phase, approval, admitted, brief, plan, handoff
vars == <<phase, approval, admitted, brief, plan, handoff>>

Init ==
    /\ phase = "Approved"
    /\ approval = Approved
    /\ admitted = Absent
    /\ brief = Absent
    /\ plan = Absent
    /\ handoff = Absent

Admit ==
    /\ phase = "Approved"
    /\ admitted' = approval
    /\ phase' = "Admitted"
    /\ UNCHANGED <<approval, brief, plan, handoff>>

PrepareBrief ==
    /\ phase = "Admitted"
    /\ approval' = IF Fault = "RewriteApproval" THEN ChangeRev(approval) ELSE approval
    /\ brief' = admitted
    /\ phase' = "Briefed"
    /\ UNCHANGED <<admitted, plan, handoff>>

SubmitPlan ==
    /\ phase = "Briefed"
    /\ plan' = CASE Fault = "DropRequirement" -> Truncate(brief)
                  [] Fault = "InventRequirement" ->
                       [brief EXCEPT !.requirements.a = @ \cup {"R4"}]
                  [] Fault = "SwapIssues" ->
                       [brief EXCEPT !.requirements = [a |-> @.b, b |-> @.a]]
                  [] OTHER -> brief
    /\ phase' = "Accepted"
    /\ UNCHANGED <<approval, admitted, brief, handoff>>

\* Each consumer receives the previous stage's output.
Deliver(from, to, payload) ==
    /\ phase = from
    /\ phase' = to
    /\ handoff' = payload
    /\ UNCHANGED <<approval, admitted, brief, plan>>

Next ==
    \/ Admit
    \/ PrepareBrief
    \/ SubmitPlan
    \/ Deliver("Accepted", "Building", plan)
    \/ Deliver("Building", "Resumed",
               IF Fault = "TruncateResume" THEN Truncate(handoff) ELSE handoff)
    \/ Deliver("Resumed", "Fixed",
               IF Fault = "SubstituteFixRev" THEN ChangeRev(handoff) ELSE handoff)
    \/ (phase = "Fixed" /\ UNCHANGED vars)

ApprovalImmutable ==
    /\ approval = Approved
    /\ (phase # "Approved" => admitted = Approved)

PlanComplete ==
    /\ (phase \in {"Briefed", "Accepted", "Building", "Resumed", "Fixed"}
        => brief = admitted)
    /\ (phase \in {"Accepted", "Building", "Resumed", "Fixed"}
        => plan = admitted)

HandoffFaithful ==
    phase \in {"Building", "Resumed", "Fixed"} => handoff = admitted

\* Check separately as an invariant to obtain a successful execution trace.
NoCompletion == ~(phase = "Fixed" /\ approval = admitted /\ brief = admitted
                  /\ plan = admitted /\ handoff = admitted)
=============================================================================
