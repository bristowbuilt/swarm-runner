---- MODULE ApprovedRequirements ----
CONSTANT Fault

\* Check separately as an invariant when auditing the shipped configuration.
assertPositiveConfig == Fault = "None"
ASSUME assertPositiveConfig
    \/ Fault \in {"RewriteApproval", "DropRequirement", "InventRequirement",
                  "SwapIssues", "TruncateResume", "SubstituteFixRev",
                  "SplitBuildingOwner", "UnorderedHolder", "MissingUpstream",
                  "OneWholeProducer",
                  "ReplaceApprovedGraph", "TrustPlanGraph", "ReplaceResumeGraph"}

\* One ticket per issue. Swapping the sets preserves their union.
Approved == [design_rev |-> "v1",
             requirements |-> [a |-> {"R1", "R2"}, b |-> {"R3"}]]
Truncate(d) == [d EXCEPT !.requirements.a = @ \ {"R2"}]
ChangeRev(d) == [d EXCEPT !.design_rev = "v2"]
Absent == [i \in {} |-> i]

\* Optional overlay. One ticket must build p1 and p2. Every ticket touching
\* either path, even for a partial repair, must be upstream of work on p3
\* unless it is the same ticket.
Graph == [build |-> [paths |-> {"p1", "p2"}, after |-> {}],
          use |-> [paths |-> {"p3"}, after |-> {"build"}]]
\* No consumer edge. With Graph, the consumer rule already orders every shared
\* path, so only this map tests that requirement on its own.
Independent == [Graph EXCEPT !.use.after = {}]
LooseGraph == [build |-> [paths |-> {"p1"}, after |-> {}],
               use |-> [paths |-> {"p3"}, after |-> {}]]
Base(d) == [design_rev |-> d.design_rev, requirements |-> d.requirements]
WithGraph(d, g) == [design_rev |-> d.design_rev, requirements |-> d.requirements,
                    operation_dependencies |-> g]
GraphOf(d) == IF "operation_dependencies" \in DOMAIN d
              THEN d.operation_dependencies ELSE Absent
\* Strip or loosen the overlay without changing the design revision.
Regraph(d) == IF GraphOf(d) = Absent THEN {} ELSE {Base(d), WithGraph(d, LooseGraph)}

\* Every assignment of three paths to zero, one or both tickets, with every
\* acyclic dependency between the two. deps[t] names the tickets upstream of t.
\* Both tickets are outstanding. With two, direct and transitive order agree.
Tickets == {"a", "b"}
Layouts == [holds : [Tickets -> SUBSET {"p1", "p2", "p3"}],
            deps : {[a |-> {}, b |-> {}], [a |-> {}, b |-> {"a"}], [a |-> {"b"}, b |-> {}]}]
SameTicket == [holds |-> [a |-> {"p1", "p2", "p3"}, b |-> {}],
               deps |-> [a |-> {}, b |-> {}]]
Ordered == [holds |-> [a |-> {"p1", "p2"}, b |-> {"p3"}],
            deps |-> [a |-> {}, b |-> {"a"}]]
OrderedSecondHolder == [Ordered EXCEPT !.holds.b = {"p1", "p3"}]

\* overlay records what the owner approved and never changes. tickets holds the
\* proposed layout, which is committed once plan is set.
VARIABLES candidate, phase, approval, admitted, brief, plan, handoff, overlay, tickets
vars == <<candidate, phase, approval, admitted, brief, plan, handoff, overlay, tickets>>

Init ==
    /\ candidate = Absent
    /\ phase = "Approved"
    /\ overlay \in {Absent, Graph, Independent}
    /\ tickets = Absent
    /\ approval = IF overlay = Absent THEN Approved ELSE WithGraph(Approved, overlay)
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
Candidates(d) == {d, Truncate(d), Invent(d), Swap(d), ChangeRev(d)} \cup Regraph(d)

\* Proposals never change committed outputs. Retain rejected inputs for traces.
Propose(pending, choices) ==
    /\ candidate' \in choices
    /\ phase' = pending
    /\ UNCHANGED <<approval, admitted, brief, plan, handoff>>

\* Vary the layout only for the faithful design. Other candidates isolate one change.
ProposePlan ==
    /\ Propose("PlanPending", Candidates(brief))
    /\ tickets' \in IF GraphOf(brief) = Absent THEN {Absent}
                   ELSE IF candidate' = brief THEN Layouts ELSE {Ordered}

Reject ==
    /\ phase' = "Rejected"
    /\ UNCHANGED <<candidate, approval, admitted, brief, plan, handoff>>

ReviewApproval ==
    IF \/ candidate = admitted
       \/ Fault = "RewriteApproval" /\ GraphOf(candidate) = GraphOf(admitted)
       \/ Fault = "ReplaceApprovedGraph" /\ Base(candidate) = Base(admitted)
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

TicketsAllowed(g) ==
    LET held(t) == tickets.holds[t]
        owners(op) == {t \in Tickets : g[op].paths \subseteq held(t)}
        participants(op) == {t \in Tickets : g[op].paths \cap held(t) # {}}
        after(t, u) == u \in tickets.deps[t]
    IN g = Absent \/
       /\ \A op \in DOMAIN g :
              IF Fault = "SplitBuildingOwner"
              THEN g[op].paths \subseteq UNION {held(t) : t \in Tickets}
              ELSE owners(op) # {}
       /\ Fault = "UnorderedHolder" \/ \A t, u \in Tickets :
              t = u \/ held(t) \cap held(u) = {} \/ after(t, u) \/ after(u, t)
       /\ Fault = "MissingUpstream" \/ \A op \in DOMAIN g :
              \A t \in participants(op), up \in g[op].after :
                  IF Fault = "OneWholeProducer"
                  THEN \E o \in owners(up) : t = o \/ after(t, o)
                  ELSE \A p \in participants(up) : t = p \/ after(t, p)

\* Check missing and extra requirements independently. A union-only
\* comparison loses issue ownership even when every requirement survives.
PlanAllowed ==
    LET actual == candidate.requirements
        required == brief.requirements
    IN /\ candidate.design_rev = brief.design_rev
       /\ Fault = "TrustPlanGraph" \/ GraphOf(candidate) = GraphOf(brief)
       /\ TicketsAllowed(GraphOf(IF Fault = "TrustPlanGraph" THEN candidate ELSE brief))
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
            /\ GraphOf(candidate) = GraphOf(admitted)
               \/ (target = "Resumed" /\ Fault = "ReplaceResumeGraph")
    IN IF allowed
       THEN /\ handoff' = candidate
            /\ phase' = target
            /\ UNCHANGED <<candidate, approval, admitted, brief, plan>>
       ELSE Reject

Step ==
    \/ Admit
    \/ (phase = "Admitted" /\ Propose("ApprovalPending", {approval, ChangeRev(approval)} \cup Regraph(approval)))
    \/ (phase = "ApprovalPending" /\ ReviewApproval)
    \/ (phase = "PreparingBrief" /\ Propose("BriefPending", Candidates(admitted)))
    \/ (phase = "BriefPending" /\ ReviewBrief)
    \/ (phase = "PlanPending" /\ ReviewPlan)
    \/ (phase = "Accepted" /\ Propose("BuilderPending", Candidates(plan)))
    \/ (phase = "BuilderPending" /\ ReviewHandoff("Building"))
    \/ (phase = "Building" /\ Propose("ResumePending", Candidates(handoff)))
    \/ (phase = "ResumePending" /\ ReviewHandoff("Resumed"))
    \/ (phase = "Resumed" /\ Propose("FixPending", Candidates(handoff)))
    \/ (phase = "FixPending" /\ ReviewHandoff("Fixed"))
    \/ (phase \in {"Rejected", "Fixed"} /\ UNCHANGED vars)

Next ==
    /\ UNCHANGED overlay
    /\ \/ (phase = "Briefed" /\ ProposePlan)
       \/ (Step /\ UNCHANGED tickets)

ApprovalImmutable ==
    /\ Base(approval) = Approved
    /\ (phase # "Approved" => Base(admitted) = Approved)

PlanComplete ==
    /\ (brief # Absent => brief = admitted)
    /\ (plan # Absent => plan = admitted)
    /\ (phase \in {"Briefed", "PlanPending"} => brief = admitted)
    /\ (phase \in {"Accepted", "BuilderPending", "Building", "ResumePending",
                   "Resumed", "FixPending", "Fixed"} => brief = admitted /\ plan = admitted)

HandoffFaithful ==
    phase \in {"Building", "ResumePending", "Resumed", "FixPending", "Fixed"}
        => handoff = admitted

\* The same revision never carries a different, stripped or added overlay.
OverlayImmutable ==
    LET outputs == <<approval, admitted, brief, plan, handoff>>
    IN \A i \in DOMAIN outputs : outputs[i] # Absent => GraphOf(outputs[i]) = overlay

\* These read the committed layout by path and use the approved literals, so
\* they share no definition with TicketsAllowed.
Planned == overlay # Absent /\ plan # Absent
Holders(p) == {t \in Tickets : p \in tickets.holds[t]}
BuildingOwnerWhole ==
    Planned => Holders("p1") \cap Holders("p2") # {} /\ Holders("p3") # {}
HoldersOrdered ==
    Planned => \A p \in {"p1", "p2", "p3"} : \A t, u \in Holders(p) :
        t # u => t \in tickets.deps[u] \/ u \in tickets.deps[t]
UpstreamPresent ==
    Planned /\ overlay = Graph => \A t \in Holders("p3") :
        (Holders("p1") \cup Holders("p2")) \subseteq (tickets.deps[t] \cup {t})

\* Check separately as an invariant to obtain a successful execution trace.
NoCompletion == ~(phase = "Fixed" /\ approval = admitted /\ brief = admitted
                  /\ plan = admitted /\ handoff = admitted)
NoGraphCompletion == NoCompletion \/ overlay # Graph
NoSameTicketCompletion == NoGraphCompletion \/ tickets # SameTicket
NoOrderedCompletion == NoGraphCompletion \/ tickets # Ordered
NoSecondHolderCompletion == NoGraphCompletion \/ tickets # OrderedSecondHolder
====
