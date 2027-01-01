------------------------- MODULE ApprovalRenewal -------------------------
EXTENDS Naturals

CONSTANT Fault
ASSUME Fault \in {"None", "HoldDenied", "WrongApproval", "SameBase",
                  "ScopeDrift", "WeakerMode", "RenewLeased", "RenewBusy",
                  "RenewUncertain", "RenewLive", "SkipFence", "ReviveFenced",
                  "SplitRetry", "ForgetDenied", "RebindRetry", "InheritDenied",
                  "DropRepair", "HoldAbandoned", "KeepAbandoned", "AbandonSent"}

\* Run 1 is the approved, terminal predecessor. Claim 2 is its replacement.
\* Claims 3 and 4 are newly approved attempts. Each number names one attempt
\* key and its own approval.
Keys == 2..4
Bases == 1..3
Standard == 2
Formal == 3
Work == {"finding", "repair"}

Requests == [base : Bases, scope : {"approved", "other"},
             mode : {Standard, Formal}, supersedes : 1..4]
NoClaim == [base |-> 0, scope |-> "none", mode |-> 0, supersedes |-> 0,
            replaces |-> 0, pred |-> 0]

\* open is the predecessor's checkpoint. sent counts launches handed over but
\* not confirmed, runs counts accepted launches and carried is their work.
\* asked (each key's first binding) and retried are audit history only.
VARIABLES head, open, claim, phase, lease, sent, runs, carried, asked, retried
vars == <<head, open, claim, phase, lease, sent, runs, carried, asked, retried>>

Init ==
    /\ head = 1
    /\ open \in (SUBSET Work) \ {{}}
    /\ \E m \in {Standard, Formal} :
        claim = [k \in Keys |->
                 IF k = 2 THEN [base |-> 1, scope |-> "approved", mode |-> m,
                                supersedes |-> 1, replaces |-> 0, pred |-> 1]
                 ELSE NoClaim]
    /\ phase = [k \in Keys |-> IF k = 2 THEN "Busy" ELSE "Absent"]
    /\ lease = [k \in Keys |-> FALSE]
    /\ sent = [k \in Keys |-> 0]
    /\ runs = [k \in Keys |-> 0]
    /\ carried = [k \in Keys |-> {}]
    /\ asked = claim
    /\ retried = [k \in Keys |-> FALSE]

MoveBase ==
    /\ head < 3
    /\ head' = head + 1
    /\ UNCHANGED <<open, claim, phase, lease, sent, runs, carried, asked, retried>>

Reserve(k) ==
    /\ phase[k] = "Busy" /\ ~lease[k]
    /\ lease' = [lease EXCEPT ![k] = TRUE]
    /\ UNCHANGED <<head, open, claim, phase, sent, runs, carried, asked, retried>>

\* Denial is published before cleanup, so a denied claim can still hold a lease.
Deny(k) ==
    /\ phase[k] = "Busy"
    /\ phase' = [phase EXCEPT ![k] = "Denied"]
    /\ UNCHANGED <<head, open, claim, lease, sent, runs, carried, asked, retried>>

Release(k) ==
    /\ phase[k] = "Denied" /\ lease[k]
    /\ lease' = [lease EXCEPT ![k] = FALSE]
    /\ UNCHANGED <<head, open, claim, phase, sent, runs, carried, asked, retried>>

\* A renewed, never denied claim reserves and releases without a handover.
\* The bound is one abandonment while a fresh key remains.
Abandon(k) ==
    /\ phase[k] = "Busy" \/ (Fault = "AbandonSent" /\ phase[k] = "Uncertain")
    /\ lease[k] /\ claim[k].replaces # 0 /\ ~retried[k]
    /\ \E fresh \in Keys : phase[fresh] = "Absent"
    /\ phase' = [phase EXCEPT ![k] = "Abandoned"]
    /\ lease' = [lease EXCEPT ![k] = FALSE]
    /\ UNCHANGED <<head, open, claim, sent, runs, carried, asked, retried>>

\* After handover the launch is uncertain until Land. It is never a denial.
\* SplitRetry lets a second caller act on the denial it read before the first.
Dispatch(k) ==
    /\ \/ phase[k] = "Busy"
       \/ /\ Fault = "SplitRetry" /\ retried[k]
          /\ phase[k] \in {"Uncertain", "Accepted"}
          /\ sent[k] + runs[k] < 2
    /\ lease[k]
    /\ claim[k].base = head
    /\ phase' = [phase EXCEPT ![k] = "Uncertain"]
    /\ sent' = [sent EXCEPT ![k] = @ + 1]
    /\ UNCHANGED <<head, open, claim, lease, runs, carried, asked, retried>>

\* Only the real run has a checkpoint. A denied claim has nothing to recover.
Checkpoint(c) ==
    IF c.pred # 1 THEN {}
    ELSE IF Fault = "DropRepair" /\ c.replaces # 0 THEN open \ {"repair"}
    ELSE open

Land(k) ==
    /\ sent[k] > 0
    /\ sent' = [sent EXCEPT ![k] = @ - 1]
    /\ runs' = [runs EXCEPT ![k] = @ + 1]
    /\ carried' = [carried EXCEPT ![k] = Checkpoint(claim[k])]
    /\ phase' = [phase EXCEPT ![k] = IF @ = "Fenced" THEN @ ELSE "Accepted"]
    /\ UNCHANGED <<head, open, claim, lease, asked, retried>>

\* Exact retry reopens the same claim. Replaying any other phase is a no-op.
Retry(k) ==
    /\ \/ phase[k] = "Denied" /\ ~lease[k]
       \/ Fault = "ReviveFenced" /\ phase[k] = "Fenced"
    /\ phase' = [phase EXCEPT ![k] = "Busy"]
    /\ retried' = [retried EXCEPT ![k] = TRUE]
    /\ claim' = IF Fault = "RebindRetry" THEN [claim EXCEPT ![k].base = head]
                ELSE claim
    /\ UNCHANGED <<head, open, lease, sent, runs, carried, asked>>

MayRenew(old, new, req) ==
    /\ Fault # "HoldDenied"
    /\ phase[new] = "Absent"
    /\ \/ phase[old] = "Denied" /\ (~lease[old] \/ Fault = "RenewLeased")
       \/ <<Fault, phase[old]>> \in {<<"RenewBusy", "Busy">>,
                <<"RenewUncertain", "Uncertain">>, <<"RenewLive", "Accepted">>}
       \* old stays the last denied claim when its renewal was abandoned.
       \/ /\ Fault # "HoldAbandoned"
          /\ \E k \in Keys : phase[k] = "Abandoned" /\ claim[k].replaces = old
    /\ req.supersedes = old \/ Fault = "WrongApproval"
    /\ req.base # claim[old].base \/ Fault = "SameBase"
    /\ req.scope = claim[old].scope \/ Fault = "ScopeDrift"
    /\ req.mode >= claim[old].mode \/ Fault = "WeakerMode"

\* One step fences the old key, and any abandoned renewal of it, and binds
\* the new one to the real predecessor.
Renew(old, new, req) ==
    /\ MayRenew(old, new, req)
    /\ LET bound == [base |-> req.base, scope |-> req.scope, mode |-> req.mode,
                     supersedes |-> req.supersedes, replaces |-> old,
                     pred |-> IF Fault = "InheritDenied" THEN old
                              ELSE claim[old].pred]
       IN /\ claim' = [claim EXCEPT ![new] = bound,
                         ![old] = IF Fault = "ForgetDenied" THEN NoClaim ELSE @]
          /\ asked' = [asked EXCEPT ![new] = bound]
    /\ phase' = [k \in Keys |->
                 CASE k = new -> "Busy"
                   [] k = old /\ Fault = "ForgetDenied" -> "Absent"
                   [] k = old /\ Fault # "SkipFence" -> "Fenced"
                   [] phase[k] = "Abandoned" /\ Fault # "KeepAbandoned" -> "Fenced"
                   [] OTHER -> phase[k]]
    /\ UNCHANGED <<head, open, lease, sent, runs, carried, retried>>

Next ==
    \/ MoveBase
    \/ \E k \in Keys : Reserve(k) \/ Deny(k) \/ Release(k) \/ Abandon(k)
                       \/ Dispatch(k) \/ Land(k) \/ Retry(k)
    \/ \E old \in Keys, new \in Keys \ {2}, req \in Requests : Renew(old, new, req)
    \/ (\E k \in Keys : phase[k] = "Accepted") /\ UNCHANGED vars

\* The binding half of the contract, audited against the original requests.
Matches(old, next) ==
    /\ next.supersedes = old
    /\ next.base # asked[old].base
    /\ next.scope = asked[old].scope
    /\ next.mode >= asked[old].mode

\* Neither a confirmed, cleaned-up denial nor an abandoned renewal of it
\* blocks any valid explicit renewal.
NoStranding ==
    \A old \in Keys, new \in Keys \ {2}, req \in Requests :
        (/\ \/ phase[old] = "Denied"
            \/ \E k \in Keys : phase[k] = "Abandoned" /\ asked[k].replaces = old
         /\ ~lease[old]
         /\ sent[old] = 0 /\ runs[old] = 0
         /\ phase[new] = "Absent"
         /\ Matches(old, req)) => ENABLED Renew(old, new, req)

RenewalSound ==
    \A k \in Keys : asked[k].replaces # 0 => Matches(asked[k].replaces, asked[k])

\* Once replaced, a key stays fenced and owns no launch, run or lease.
FencedInert ==
    \A k \in Keys : asked[k].replaces # 0 =>
        LET old == asked[k].replaces
        IN phase[old] = "Fenced" /\ ~lease[old] /\ sent[old] = 0 /\ runs[old] = 0

\* At most one key is unfenced, so an abandoned key retires on recovery.
OneLiveKey ==
    \A j, k \in Keys :
        j # k => {phase[j], phase[k]} \cap {"Absent", "Fenced"} # {}

OneLaunch == runs[2] + runs[3] + runs[4] <= 1

HistoryKept ==
    \A k \in Keys : /\ claim[k] = asked[k]
                    /\ (phase[k] = "Absent") = (asked[k] = NoClaim)

WorkRecovered ==
    \A k \in Keys : runs[k] > 0 => carried[k] = open /\ claim[k].pred = 1

\* Reachability probes. Each is expected to fail when Fault is None.
NoExactRetry ==
    ~(phase[2] = "Accepted" /\ retried[2] /\ runs[2] = 1
      /\ claim[3] = NoClaim /\ claim[4] = NoClaim)
NoRenewal ==
    ~(phase[3] = "Accepted" /\ claim[3].replaces = 2 /\ claim[2].base < head
      /\ retried[2] /\ carried[3] = Work)
NoSecondRenewal ==
    ~(phase[4] = "Accepted" /\ claim[4].replaces = 3 /\ claim[3].replaces = 2
      /\ carried[4] = Work)
NoAbandonRecovery ==
    ~(phase[4] = "Accepted" /\ phase[3] = "Fenced" /\ claim[3].replaces = 2
      /\ claim[4] = claim[3] /\ carried[4] = Work)
=========================================================================
