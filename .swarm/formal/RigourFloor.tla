--------------------------- MODULE RigourFloor ---------------------------
EXTENDS Naturals

CONSTANT Fault
ASSUME Fault \in {"None", "AdmitStandard", "ReplayChanged", "RetryLower",
                  "RecoverWeaker", "ReplaceStandard"}

Tweak == 0
Fast == 1
Standard == 2
Formal == 3
Levels == {Tweak, Fast, Standard, Formal}

\* One Execution v1 claim, with a new attempt key only for replacement.
\* Policy is represented by its design floor. Scope abstracts the resource.
VARIABLES repo, original, binding, phase, level, prior
vars == <<repo, original, binding, phase, level, prior>>

Init ==
    /\ repo \in Levels
    /\ \E p \in Levels, m \in {"ordinary", "scoped"} :
        original = [claim_id |-> 1, mode |-> m, policy |-> p,
                    scope |-> IF m = "scoped" THEN "restricted" ELSE "repo",
                    minimum |-> IF repo > p THEN repo ELSE p]
    /\ binding = original
    /\ phase = "Pending"
    /\ level = Tweak
    /\ prior = Tweak

\* Reserve a level before capacity is known. Denial retains that commitment.
Admit ==
    /\ phase = "Pending"
    /\ level' \in Levels
    /\ \/ level' >= binding.minimum
       \/ /\ Fault = "AdmitStandard"
          /\ binding.minimum = Formal
          /\ level' = Standard
    /\ phase' \in {"Running", "Denied"}
    /\ UNCHANGED <<repo, original, binding, prior>>

\* Each follow-up consumes its single opportunity and records the old level.
Finish(result, candidate, chosen) ==
    /\ phase' = result
    /\ binding' = candidate
    /\ prior' = level
    /\ level' = chosen
    /\ UNCHANGED <<repo, original>>

\* Isolate loss of a stronger reservation while still meeting both floors.
DropAllowed(control) ==
    /\ Fault = control
    /\ level = Formal
    /\ binding.minimum <= Standard

Retry ==
    /\ phase = "Denied"
    /\ \E chosen \in Levels :
        /\ chosen >= level \/ (DropAllowed("RetryLower") /\ chosen = Standard)
        /\ Finish("Retried", binding, chosen)

Checkpoint ==
    /\ phase = "Running"
    /\ \/ phase' \in {"LostAck", "Terminal", "Launched"}
       \/ (binding.mode = "scoped" /\ phase' = "Interrupted")
    /\ UNCHANGED <<repo, original, binding, level, prior>>

\* A lost acknowledgement returns the accepted launch under the same key.
Replay ==
    /\ phase = "LostAck"
    /\ \E request \in {binding,
                       [binding EXCEPT !.scope = "other"],
                       [binding EXCEPT !.policy = (@ + 1) % 4],
                       [binding EXCEPT !.minimum = (@ + 1) % 4],
                       [binding EXCEPT !.mode = IF @ = "scoped"
                                                THEN "ordinary" ELSE "scoped"]} :
        /\ request = binding \/ Fault = "ReplayChanged"
        /\ Finish("Replayed", request, level)

Recover ==
    /\ phase = "Interrupted"
    /\ \/ Finish("Recovered", binding, level)
       \/ /\ DropAllowed("RecoverWeaker")
          /\ Finish("Recovered", [binding EXCEPT !.scope = "repo"], Standard)

Replace ==
    /\ phase = "Terminal"
    /\ \E chosen \in Levels :
        /\ chosen >= level \/ (DropAllowed("ReplaceStandard") /\ chosen = Standard)
        /\ Finish("Replaced", [binding EXCEPT !.claim_id = 2], chosen)

Success == phase \in {"Launched", "Replayed", "Retried", "Recovered", "Replaced"}

Next ==
    \/ Admit
    \/ Retry
    \/ Checkpoint
    \/ Replay
    \/ Recover
    \/ Replace
    \/ (Success /\ UNCHANGED vars)

\* Audit actual reservations and launches against the original inputs.
FloorRespected ==
    phase # "Pending" => (level >= repo /\ level >= original.policy)

NoDowngrade == level >= prior

BindingStable ==
    IF phase = "Replaced"
    THEN binding = [original EXCEPT !.claim_id = 2]
    ELSE binding = original
=========================================================================
