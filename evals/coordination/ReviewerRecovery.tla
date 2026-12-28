------------------------- MODULE ReviewerRecovery -------------------------
EXTENDS Naturals
CONSTANT Fault
VARIABLES gate, held, phase, attempts, restarted, member, revision, coverage, signoff

vars == <<gate, held, phase, attempts, restarted, member, revision, coverage, signoff>>

(* One slot in a full independent council. Each blocked input stands for
   one missing condition of the owner and execution policy conjunction.
   Attempts is durable. Coverage is per member on one exact revision. *)
Denials == {"NoOwner", "NoScope", "PrivateOnly", "Unpriced", "OverBudget",
            "NoSpare", "UnknownModel", "PendingCard", "Reduced", "WrongHead"}
Init ==
    /\ gate \in Denials \cup {"Allowed"}
    /\ phase = "quota" /\ attempts = 0 /\ restarted = FALSE /\ held = FALSE
    /\ member = "original" /\ revision = 1
    /\ coverage = "partial" /\ signoff = 0

Reserve ==
    /\ phase = "quota" /\ attempts = 0
    /\ (gate = "Allowed" \/ Fault = gate)
    /\ phase' = "reserved" /\ attempts' = attempts + 1
    /\ UNCHANGED <<held, gate, restarted, member, revision, coverage, signoff>>

Pause ==
    /\ phase \in {"quota","reserved","rotated"}
    /\ phase' = "held" /\ held' = TRUE
    /\ UNCHANGED <<gate, attempts, restarted, member, revision, coverage, signoff>>

Crash ==
    /\ phase \in {"reserved","rotated","held"} /\ ~restarted
    /\ restarted' = TRUE
    /\ phase' = IF Fault = "WakeHeld" /\ phase = "held" THEN "rotated" ELSE phase
    /\ UNCHANGED <<held, attempts, gate, member, revision, coverage, signoff>>

Replay ==
    /\ phase = "reserved" /\ restarted /\ attempts = 1
    /\ attempts' = IF Fault = "Replay" THEN attempts + 1 ELSE attempts
    /\ UNCHANGED <<held, gate, phase, restarted, member, revision, coverage, signoff>>

Rotate ==
    /\ phase = "reserved" /\ phase' = "rotated"
    /\ member' = IF Fault = "DuplicateFamily" THEN "seated" ELSE "spare"
    /\ coverage' = IF Fault = "BorrowCoverage" THEN coverage ELSE "empty"
    /\ UNCHANGED <<held, gate, attempts, restarted, revision, signoff>>

Review ==
    /\ phase = "rotated" /\ coverage = "empty"
    /\ phase' = "reviewed" /\ coverage' = "full" /\ signoff' = revision
    /\ UNCHANGED <<held, gate, attempts, restarted, member, revision>>

Edit ==
    /\ phase = "reviewed" /\ revision = 1
    /\ revision' = 2
    /\ phase' = IF Fault = "Stale" THEN "reviewed" ELSE "rotated"
    /\ coverage' = IF Fault = "Stale" THEN coverage ELSE "empty"
    /\ UNCHANGED <<held, gate, attempts, restarted, member, signoff>>

Accept ==
    /\ phase = "reviewed" /\ phase' = "accepted"
    /\ UNCHANGED <<held, gate, restarted, member, attempts, revision, coverage, signoff>>

Next == Reserve \/ Pause \/ Crash \/ Replay \/ Rotate \/ Review \/ Edit \/ Accept
        \/ (phase \in {"held","accepted"} /\ UNCHANGED vars)

Sticky == held => phase = "held"
Authorized == attempts > 0 => gate = "Allowed"
Bounded == attempts <= 1
Independent == phase \in {"rotated","reviewed","accepted"} =>
               (attempts = 1 /\ member = "spare" /\ coverage /= "partial")
Current == phase = "accepted" => signoff = revision /\ coverage = "full"
NoSuccess == phase /= "accepted" \/ revision /= 2 \/ ~restarted
=============================================================================
