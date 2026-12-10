export const title = "swarm-runner: Verification v2 Unified Ledger and Orthogonal Obligations";

export const colors = {
  init: "yellow",
  spec: "purple",
  commit1: "teal",
  commit2: "orange",
  verified: "blue",
  override: "tan",
  violation: "pink",
};

function needsPdd(v) {
  return v.preset === "standard" || v.preset === "formal";
}

function needsFormal(v) {
  return v.preset === "formal" || v.formal_files_changed === true;
}

function needsBenchmark(v) {
  return v.bench_triggered === true;
}

function signOffSatisfied(v) {
  if (v.signoff_head !== v.head || !v.signoff_passed) return false;
  if (v.tickets === 2) return v.signoff_scope === "whole_run";
  return v.signoff_scope === "builder" || v.signoff_scope === "whole_run";
}

function allObligationsSatisfied(v) {
  if (v.preset === "unset") return false;
  if (v.check_head !== v.head || !v.check_passed) return false;
  if (needsPdd(v)) {
    if (v.pdd_spec !== "locked") return false;
    if (v.spec_head !== v.head || !v.spec_passed) return false;
    if (v.blast_head !== v.head || !v.blast_step4) return false;
    if (v.pack_head !== v.head || !v.pack_clean) return false;
  }
  if (needsFormal(v)) {
    if (v.formal_head !== v.head || !v.formal_falsified) return false;
  }
  if (needsBenchmark(v)) {
    if (v.bench_head !== v.head || !v.bench_clean) return false;
  }
  return signOffSatisfied(v);
}

export function state(v) {
  if (
    v.ever_locked &&
    !(v.pdd_spec === "locked" || v.pdd_spec === "locked_with_draft")
  ) {
    return "Violation: locked PDD spec removed";
  }

  if (v.proof_runner_class === "builder_or_author") {
    return "Violation: builder/author recorded independent proof";
  }

  if (v.preset === "unset") {
    return "Awaiting preset and config";
  }

  if (v.closed) {
    if (v.override_recorded) {
      return "Closed (override recorded)";
    }
    if (allObligationsSatisfied(v) && v.proof_runner_class === "independent") {
      return "Closed (all obligations verified)";
    }
    // Distinct violation states so broken variants never collapse into mayBreak.
    if (v.proof_runner_class !== "independent") {
      return "Unverified close (role separation violated)";
    }
    if (needsPdd(v) && v.pdd_spec !== "locked") {
      return "Unverified close (unlocked zombie PDD draft)";
    }
    if (needsPdd(v) && (v.blast_head !== v.head || !v.blast_step4)) {
      return "Unverified close (missing Step-4 blast-radius proof)";
    }
    if (v.tickets === 2 && v.signoff_scope !== "whole_run") {
      return "Unverified close (multi-ticket missing whole-run sign-off)";
    }
    if (needsPdd(v) && (v.pack_head !== v.head || !v.pack_clean)) {
      return "Unverified close (pack unclean or stale)";
    }
    if (needsFormal(v) && (v.formal_head !== v.head || !v.formal_falsified)) {
      return "Unverified close (formal trigger unsatisfied)";
    }
    if (needsBenchmark(v) && (v.bench_head !== v.head || !v.bench_clean)) {
      return "Unverified close (benchmark trigger unsatisfied)";
    }
    return "Unverified close (stale or failed HEAD proof)";
  }

  if (needsPdd(v) && (v.pdd_spec === "none" || v.pdd_spec === "draft")) {
    return "Spec draft (PDD unlocked)";
  }

  if (v.head === 1) {
    if (v.check_head !== 1 || !v.check_passed) {
      return "Commit 1: full check pending";
    }
    return allObligationsSatisfied(v)
      ? "Commit 1: ready to close"
      : "Commit 1: obligations incomplete";
  }

  return allObligationsSatisfied(v)
    ? "Commit 2: ready to close"
    : "Commit 2: stale proofs on new HEAD";
}

export function group(v) {
  if (
    v.ever_locked &&
    !(v.pdd_spec === "locked" || v.pdd_spec === "locked_with_draft")
  ) {
    return "violation";
  }
  if (v.proof_runner_class === "builder_or_author") {
    return "violation";
  }
  if (v.preset === "unset") return "init";
  if (v.closed) {
    if (v.override_recorded) return "override";
    return allObligationsSatisfied(v) && v.proof_runner_class === "independent"
      ? "verified"
      : "violation";
  }
  if (needsPdd(v) && (v.pdd_spec === "none" || v.pdd_spec === "draft")) {
    return "spec";
  }
  return v.head === 1 ? "commit1" : "commit2";
}

export function step(action, from, to) {
  switch (action) {
    case "SelectRunConfig":
      return needsPdd(to)
        ? "select standard or formal preset"
        : "select fast preset";
    case "SubmitDraft":
      return "submit unlocked PDD draft";
    case "ReviseOrSupersedeDraft":
      return "revise or supersede unlocked PDD draft";
    case "WithdrawDraft":
      return "withdraw unlocked PDD draft";
    case "LockPdd":
      return "lock PDD spec";
    case "SubmitExtraDraft":
      return "failure, rejection, or unlocked draft invalidates proof";
    case "WithdrawExtraDraft":
      return "final required obligation passes on HEAD";
    case "RunFullCheckPass":
      if (from.head === 2 && allObligationsSatisfied(to)) {
        return "all required obligations re-verified on new HEAD";
      }
      if (from.head === 1 && allObligationsSatisfied(to)) {
        return "full check passes on HEAD [all other obligations pass]";
      }
      return "full check passes on HEAD";
    case "RunFullCheckFail":
      return "full check fails on HEAD";
    case "RunSpecTestsPass":
    case "RunVerifyPackClean":
    case "RunFormalFalsified":
    case "RunBenchmarkPass":
    case "RecordBuilderSignOff":
    case "RecordWholeRunSignOff":
    case "RecordBlastRadiusStep4":
      if (allObligationsSatisfied(to)) {
        return from.head === 1
          ? "final required obligation passes on HEAD"
          : "all required obligations re-verified on new HEAD";
      }
      return action === "RunSpecTestsPass"
        ? "spec tests pass on HEAD"
        : action === "RunVerifyPackClean"
          ? "verification pack passes cleanly on HEAD"
          : action === "RunFormalFalsified"
            ? "formal TLC check passes and falsifies broken variant"
            : action === "RunBenchmarkPass"
              ? "benchmark passes cleanly on HEAD"
              : action === "RecordBlastRadiusStep4"
                ? "Step-4 blast-radius proof passes on HEAD"
                : "independent sign-off passes on HEAD";
    case "RunSpecTestsFail":
    case "RunVerifyPackDirtyOrLeak":
    case "RunFormalUnfalsified":
    case "RunBenchmarkFail":
    case "RecordBlastRadiusFail":
    case "RejectSignOff":
      if (allObligationsSatisfied(from)) {
        return "failure, rejection, or unlocked draft invalidates proof";
      }
      return "proof fails or rejected on HEAD";
    case "AdvanceHead":
      return "new commit lands on HEAD (all proofs stale)";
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
