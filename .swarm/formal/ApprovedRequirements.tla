---- MODULE ApprovedRequirements ----
CONSTANT Fault

\* Check separately as an invariant when auditing the shipped configuration.
assertPositiveConfig == Fault = "None"
ASSUME assertPositiveConfig
    \/ Fault \in {"RewriteApproval", "DropRequirement", "InventRequirement",
                  "SwapIssues", "TruncateResume", "SubstituteFixRev"}

\* One ticket per issue. Swapping the sets preserves their union.
Approved == [design_rev |-> "v1",
             requirements |-> [a |-> {"R1", "R2"}, b |-> {"R3"}]]
Truncate(d) == [d EXCEPT !.requirements.a = @ \ {"R2"}]
ChangeRev(d) == [d EXCEPT !.design_rev = "v2"]
Absent == [i \in {} |-> i]

VARIABLES candidate, phase, approval, admitted, brief, plan, handoff
vars == <<candidate, phase, approval, admitted, brief, plan, handoff>>

Init ==
    /\ candidate = Absent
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
    /\ UNCHANGED <<candidate, approval, brief, plan, handoff>>

Invent(d) == [d EXCEPT !.requirements.a = @ \cup {"R4"}]
Swap(d) == [d EXCEPT !.requirements = [a |-> @.b, b |-> @.a]]
Candidates(d) == {d, Truncate(d), Invent(d), Swap(d), ChangeRev(d)}

\* Proposals never change committed outputs. Retain rejected inputs for traces.
Propose(pending, choices) ==
    /\ candidate' \in choices
    /\ phase' = pending
    /\ UNCHANGED <<approval, admitted, brief, plan, handoff>>

Reject ==
    /\ phase' = "Rejected"
    /\ UNCHANGED <<candidate, approval, admitted, brief, plan, handoff>>

ReviewApproval ==
    IF candidate = admitted \/ Fault = "RewriteApproval"
    THEN /\ approval' = candidate
         /\ phase' = "PreparingBrief"
         /\ UNCHANGED <<candidate, admitted, brief, plan, handoff>>
    ELSE Reject

ReviewBrief ==
    IF candidate = admitted
    THEN /\ brief' = candidate
         /\ phase' = "Briefed"
         /\ UNCHANGED <<candidate, approval, admitted, plan, handoff>>
    ELSE Reject

\* Check missing and extra requirements independently. A union-only
\* comparison loses issue ownership even when every requirement survives.
PlanAllowed ==
    LET actual == candidate.requirements
        required == brief.requirements
    IN /\ candidate.design_rev = brief.design_rev
       /\ IF Fault = "SwapIssues"
          THEN (actual.a \cup actual.b) = (required.a \cup required.b)
          ELSE \A i \in DOMAIN required :
                   /\ Fault = "DropRequirement" \/ required[i] \subseteq actual[i]
                   /\ Fault = "InventRequirement" \/ actual[i] \subseteq required[i]

ReviewPlan ==
    IF PlanAllowed
    THEN /\ plan' = candidate
         /\ phase' = "Accepted"
         /\ UNCHANGED <<candidate, approval, admitted, brief, handoff>>
    ELSE Reject

ReviewHandoff(target) ==
    LET allowed ==
            /\ candidate.design_rev = admitted.design_rev
               \/ (target = "Fixed" /\ Fault = "SubstituteFixRev")
            /\ candidate.requirements = admitted.requirements
               \/ (target = "Resumed" /\ Fault = "TruncateResume"
                   /\ candidate = Truncate(admitted))
    IN IF allowed
       THEN /\ handoff' = candidate
            /\ phase' = target
            /\ UNCHANGED <<candidate, approval, admitted, brief, plan>>
       ELSE Reject

Next ==
    \/ Admit
    \/ (phase = "Admitted" /\ Propose("ApprovalPending", {approval, ChangeRev(approval)}))
    \/ (phase = "ApprovalPending" /\ ReviewApproval)
    \/ (phase = "PreparingBrief" /\ Propose("BriefPending", Candidates(admitted)))
    \/ (phase = "BriefPending" /\ ReviewBrief)
    \/ (phase = "Briefed" /\ Propose("PlanPending", Candidates(brief)))
    \/ (phase = "PlanPending" /\ ReviewPlan)
    \/ (phase = "Accepted" /\ Propose("BuilderPending", Candidates(plan)))
    \/ (phase = "BuilderPending" /\ ReviewHandoff("Building"))
    \/ (phase = "Building" /\ Propose("ResumePending", Candidates(handoff)))
    \/ (phase = "ResumePending" /\ ReviewHandoff("Resumed"))
    \/ (phase = "Resumed" /\ Propose("FixPending", Candidates(handoff)))
    \/ (phase = "FixPending" /\ ReviewHandoff("Fixed"))
    \/ (phase \in {"Rejected", "Fixed"} /\ UNCHANGED vars)

ApprovalImmutable ==
    /\ approval = Approved
    /\ (phase # "Approved" => admitted = Approved)

PlanComplete ==
    /\ (brief # Absent => brief = admitted)
    /\ (plan # Absent => plan = admitted)
    /\ (phase \in {"Briefed", "PlanPending"} => brief = admitted)
    /\ (phase \in {"Accepted", "BuilderPending", "Building", "ResumePending",
                   "Resumed", "FixPending", "Fixed"} => brief = admitted /\ plan = admitted)

HandoffFaithful ==
    phase \in {"Building", "ResumePending", "Resumed", "FixPending", "Fixed"}
        => handoff = admitted

\* Check separately as an invariant to obtain a successful execution trace.
NoCompletion == ~(phase = "Fixed" /\ approval = admitted /\ brief = admitted
                  /\ plan = admitted /\ handoff = admitted)
====
