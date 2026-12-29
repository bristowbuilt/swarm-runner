------------------------- MODULE ProjectAuthority -------------------------
EXTENDS Naturals, TLC
\* Small model of one target repository, either peer, a changed proposal,
\* an explicit pause, a project hold, a pending card and PR head changes.
\* Classifying genuinely new work is an input supplied by the project owner.
CONSTANT Fault
VARIABLES peer, hold, paused, kind, revision, signed, work, card, pr, head, green, merged, violation
vars == <<peer, hold, paused, kind, revision, signed, work, card, pr, head, green, merged, violation>>
Fresh == kind = "routine" \/ signed = revision
MayAct == (~hold \/ Fault = "IgnoreHold") /\ (peer = "assigned" \/ Fault = "OtherProject")
Allowed == ~hold /\ peer = "assigned"
Init ==
    /\ peer \in {"assigned", "other"}
    /\ hold \in BOOLEAN
    /\ paused \in BOOLEAN
    /\ kind \in {"routine","new_ui","new_architecture","both"}
    /\ revision = 1 /\ signed = 0
    /\ work = FALSE /\ card = "pending"
    /\ pr = FALSE /\ head = 1 /\ green = 0 /\ merged = FALSE
    /\ violation = "none"
Sign ==
    /\ signed' = revision
    /\ UNCHANGED <<peer,hold,paused,kind,revision,work,card,pr,head,green,merged,violation>>
Revise ==
    /\ revision = 1 /\ ~work /\ revision' = 2
    /\ UNCHANGED <<peer,hold,paused,kind,signed,work,card,pr,head,green,merged,violation>>
Implement ==
    /\ MayAct /\ ~work
    /\ (Fresh \/ Fault = "SelfSign" \/ (Fault = "Stale" /\ signed # 0))
    /\ work' = TRUE
    /\ violation' = IF ~Allowed THEN "scope" ELSE IF ~Fresh THEN "design" ELSE violation
    /\ UNCHANGED <<peer,hold,paused,kind,revision,signed,card,pr,head,green,merged>>
Decide ==
    /\ MayAct /\ (~paused \/ Fault = "IgnorePause") /\ card = "pending"
    /\ card' \in {"approved","rejected"}
    /\ violation' = IF ~Allowed THEN "scope" ELSE IF paused THEN "pause" ELSE violation
    /\ UNCHANGED <<peer,hold,paused,kind,revision,signed,work,pr,head,green,merged>>
Publish ==
    /\ MayAct /\ ~pr /\ pr' = TRUE
    /\ violation' = IF ~Allowed THEN "scope" ELSE violation
    /\ UNCHANGED <<peer,hold,paused,kind,revision,signed,work,card,head,green,merged>>
Check ==
    /\ pr /\ green' = head
    /\ merged' = (merged \/ Fault = "AutoMerge")
    /\ UNCHANGED <<peer,hold,paused,kind,revision,signed,work,card,pr,head,violation>>
Repair ==
    /\ MayAct /\ pr /\ head = 1 /\ head' = 2
    /\ green' = IF Fault = "StaleGreen" THEN green ELSE 0
    /\ violation' = IF ~Allowed THEN "scope" ELSE violation
    /\ UNCHANGED <<peer,hold,paused,kind,revision,signed,work,card,pr,merged>>
Next == Sign \/ Revise \/ Implement \/ Decide \/ Publish \/ Check \/ Repair
Spec == Init /\ [][Next]_vars
ProjectOnly == violation # "scope"
DesignFirst == violation # "design"
PauseWins == violation # "pause"
MergeReserved == ~merged
GreenIsCurrent == green = 0 \/ green = head
\* Negative reachability checks. Each of the following SHOULD fail when explicitly enabled.
NoRoutine == ~(work /\ kind = "routine" /\ signed = 0)
NoApprovedNew == ~(work /\ kind = "new_architecture" /\ signed = revision)
NoEarlyPR == ~(pr /\ ~work /\ green = 0)
NoPeerCard == card = "pending"
NoGreen == green = 0
=============================================================================
