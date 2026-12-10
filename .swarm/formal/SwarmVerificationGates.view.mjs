export const title = "swarm-runner: Milestone 1 + 2 Verification Completion Gates";

export const colors = {
  init: "yellow",
  spec: "purple",
  commit1: "teal",
  commit2: "orange",
  verified: "blue",
  override: "tan",
  violation: "pink",
};

function allGatesSatisfied(v) {
  if (v.proof_tier === "unset") return false;
  if (v.check_head !== v.head) return false;
  if (v.pdd_ok !== "verified") return false;
  if (v.signoff_head !== v.head || !v.signoff_has_step4) return false;
  if (
    (v.proof_tier === "stateful" || v.proof_tier === "formal") &&
    (v.pack_head !== v.head || !v.pack_clean)
  ) {
    return false;
  }
  if (
    v.proof_tier === "formal" &&
    (v.formal_head !== v.head || !v.formal_falsified)
  ) {
    return false;
  }
  return true;
}

export function state(v) {
  if (
    v.ever_locked &&
    !(
      v.pdd_ok === "locked" ||
      v.pdd_ok === "verified" ||
      v.pdd_ok === "verified_with_draft"
    )
  ) {
    return "Violation: locked PDD spec removed";
  }

  if (v.proof_tier === "unset") {
    return "Awaiting tier selection";
  }

  if (v.closed) {
    if (v.override_recorded) {
      return "Closed (override recorded)";
    }
    if (allGatesSatisfied(v)) {
      return "Closed (all gates verified)";
    }
    // Distinct violation states so broken variants never merge into mayBreak.
    if (v.check_head !== v.head || v.signoff_head !== v.head) {
      return "Unverified close (stale HEAD proof)";
    }
    if (!v.signoff_has_step4) {
      return "Unverified close (missing Step-4 proof)";
    }
    if (
      (v.proof_tier === "stateful" || v.proof_tier === "formal") &&
      (v.pack_head !== v.head || !v.pack_clean)
    ) {
      return "Unverified close (pack unclean or stale)";
    }
    if (
      v.proof_tier === "formal" &&
      (v.formal_head !== v.head || !v.formal_falsified)
    ) {
      return "Unverified close (formal unfalsified or stale)";
    }
    return "Unverified close (PDD unverified or draft unlocked)";
  }

  if (v.pdd_ok === "none" || v.pdd_ok === "draft") {
    return "Spec draft (PDD unlocked)";
  }
  if (v.pdd_ok === "locked") {
    return "Spec locked (PDD unverified)";
  }

  if (v.head === 1) {
    if (v.check_head < 1) {
      return "Commit 1: full check pending";
    }
    if (v.pdd_ok === "verified_with_draft") {
      return "Commit 1: proofs incomplete";
    }
    return allGatesSatisfied(v)
      ? "Commit 1: ready to close"
      : "Commit 1: proofs incomplete";
  }

  return allGatesSatisfied(v)
    ? "Commit 2: ready to close"
    : "Commit 2: stale proofs on new HEAD";
}

export function group(v) {
  if (
    v.ever_locked &&
    !(
      v.pdd_ok === "locked" ||
      v.pdd_ok === "verified" ||
      v.pdd_ok === "verified_with_draft"
    )
  ) {
    return "violation";
  }
  if (v.proof_tier === "unset") return "init";
  if (v.closed) {
    if (v.override_recorded) return "override";
    return allGatesSatisfied(v) ? "verified" : "violation";
  }
  if (
    v.pdd_ok === "none" ||
    v.pdd_ok === "draft" ||
    v.pdd_ok === "locked"
  ) {
    return "spec";
  }
  return v.head === 1 ? "commit1" : "commit2";
}

export function step(action, from, to) {
  switch (action) {
    case "SelectTier":
      return "select proof tier (contract / stateful / formal)";
    case "SubmitDraft":
      return "submit unlocked PDD draft";
    case "ReviseOrSupersedeDraft":
      return "revise or supersede unlocked PDD draft";
    case "WithdrawDraft":
      return "withdraw unlocked PDD draft";
    case "LockPdd":
      return "lock PDD spec";
    case "VerifyPdd":
      if (allGatesSatisfied(to)) {
        return "verify PDD L1/L3 [all commit-1 proofs already pass]";
      }
      if (to.check_head === 1) {
        return "verify PDD L1/L3 [full check already passed]";
      }
      return "verify PDD L1/L3";
    case "SubmitExtraDraft":
      return "incomplete or unclean re-run or unlocked draft blocks close";
    case "WithdrawOrSupersedeExtraDraft":
      return "final required proof passes on HEAD";
    case "RunFullCheck":
      if (from.head === 2 && allGatesSatisfied(to)) {
        return "all required proofs re-verified on new HEAD";
      }
      return "full check passes on HEAD";
    case "RecordWholeRunWithStep4":
      if (allGatesSatisfied(to)) {
        return from.head === 1
          ? "final required proof passes on HEAD"
          : "all required proofs re-verified on new HEAD";
      }
      return "whole-run sign-off passes with Step-4 proof";
    case "RunVerifyPackClean":
      if (allGatesSatisfied(to)) {
        return from.head === 1
          ? "final required proof passes on HEAD"
          : "all required proofs re-verified on new HEAD";
      }
      return "verification pack passes cleanly on HEAD";
    case "RunFormalFalsified":
      if (allGatesSatisfied(to)) {
        return from.head === 1
          ? "final required proof passes on HEAD"
          : "all required proofs re-verified on new HEAD";
      }
      return "formal TLC check passes and falsifies broken variant";
    case "RecordWholeRunNoStep4":
      if (allGatesSatisfied(from)) {
        return "incomplete or unclean re-run or unlocked draft blocks close";
      }
      return "whole-run sign-off recorded without Step-4 proof";
    case "RejectWholeRun":
      if (allGatesSatisfied(from)) {
        return "incomplete or unclean re-run or unlocked draft blocks close";
      }
      return "whole-run rejection resets standing proofs";
    case "RunVerifyPackDirtyOrLeak":
      if (allGatesSatisfied(from)) {
        return "incomplete or unclean re-run or unlocked draft blocks close";
      }
      return "verification pack runs dirty or leaks processes";
    case "RunFormalUnfalsified":
      if (allGatesSatisfied(from)) {
        return "incomplete or unclean re-run or unlocked draft blocks close";
      }
      return "formal TLC check runs without falsification";
    case "AdvanceHead":
      return "new commit lands on HEAD (proofs stale)";
    case "CloseDone":
      return "close swarm [done]";
    case "CloseWithOverride":
      return "close with override reason (>= 10 chars)";
    case "Done":
      return "swarm remains closed";
    default:
      return action;
  }
}
