# Formal checks

At `Rigour::Formal`, `ProjectCheckRegistry::with_builtins` selects the built-in
`formal` check. A base-commit `.swarm/formal/check` would override native TLC.
Keep this directory to this README and the four positive pairs below.
`FormalCheck::run_tlc` uses `find_specs` to sort sibling pairs by path and
prefers `tlc`, falling back to Java with `tla2tools.jar`. Results are cached
per commit because the code tree excludes these models.

## Assumptions and finite bounds

These are finite safety checks. Each model uses one fixed `Fault` per run,
checks resulting state independently of transition guards and explicitly
stutters at terminal states. Reachability demonstrates possible success
without assuming fairness or guaranteeing eventual progress.

* **RigourFloor (Q03)** models one Execution v1 claim. Repository and design
  floors independently range over Tweak (0), Fast (1), Standard (2) and
  Formal (3). Ordinary and scoped modes give 32 initial bindings. Admission
  reserves at least the larger floor before capacity is known. One retry,
  lost-ack replay, scoped recovery or terminal replacement can follow.
  The prior reservation cannot decrease. Replay considers the original and
  four single-field changes. Only replacement may change claim ID (1 to 2).
  For a paused ordinary run with a missing minimum, the model distinguishes
  a marked legacy row from a damaged modern row. Only the marked row can
  restore its commitment. Both cases preserve the pause. The Rust tests
  also cover policy tightening during recovery.
* **ApprovalRenewal (Q03)** starts with one terminal run and a replacement
  that may still launch. Two further approvals can follow on changed bases.
  Each must name the approval of its immediate predecessor, keep the same
  requirements and preserve or raise the mode. A denial must precede the
  handover and all leases must be released. The store retires the old key
  and binds the new key to the original run in one transaction. One renewal
  that was never denied can also reserve and release without a handover.
  A fresh key then names the last denied approval and retires the abandoned
  key. Four witnesses cover exact retry, renewal, a second renewal and this
  recovery. The model assumes the store can tell an abandoned claim from an
  uncertain launch. It excludes a claim denied before it was abandoned and
  a second abandonment. It abstracts the scope to two values and the
  outstanding work to a finding and a repair. Separate Rust tests exercise store rollback, racing requests
  and actual restart with two issues. The model assumes atomic writes and
  cannot establish eventual capacity or model a corrupt store.
* **ApprovedRequirements (Q02)** admits two issues with R1 and R2 on one
  and R3 on the other. The original 51 states cover a design without an
  operation map. Two maps each exercise 192 layouts of three paths across
  two outstanding tickets. Both require one ticket to hold the two producer
  paths and order any shared work. The independent map accepts 46 layouts.
  With a dependency, each consumer must include or follow every contributor
  to its producer, even one repairing only part of it. This accepts 20 layouts.
  All accepted layouts can reach completion. The model checks that the revision,
  requirements and operation map survive planning, handoff, resume and fixes.
  It does not model later appends, merged or cancelled tickets, or longer chains.
  Rust tests cover those cases and the requirement text sent after an append.
* **DeliveryReceipt (Q05)** builds a receipt from one of 17 inputs (clean
  or one of 16 defects). Full checks, spec tests and the formal project
  check must all pass. Failed or skipped checks and unapproved reviews
  prevent signoff. Three or four verdict slots must provide four
  distinct approvals (council, maintainability, reuse, regression). Required
  coverage is A → {x, y}, B → {z}. Inherited checks, degraded or reduced
  council, blockers and pending decisions prevent signoff. Authorization
  can land or advance once from h1/t1 to h2 with t1 or t2. Both advances
  require fresh checks and review before landing. Rejected and landed stutter.

## Reproduce the checks

Run this block from the repository root with `tlc` on PATH and a system
temporary directory outside the checkout. The first loop mirrors native
discovery. The dump and eleven negated invariants probe success with
`Fault = "None"`. The final table lists the observed violated invariant
followed by every fault that triggered it. Each run changes only the
temporary copy. A failed invocation must show the named violation and
a multi-state counterexample. Insert `cat "$tmp/log"` before the first grep in
`trace` to see all states.

```sh
sh <<'TLC'
set -eu
cd .swarm/formal
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
for name in ApprovalRenewal ApprovedRequirements DeliveryReceipt RigourFloor; do
  tlc -workers auto -metadir "$tmp/$name" -config "$name.cfg" "$name.tla"
done
tlc -workers auto -metadir "$tmp/dump" -dump "$tmp/states" -config RigourFloor.cfg RigourFloor.tla
for phase in Launched Replayed Retried Recovered Replaced Restored Held; do
  grep -m1 "phase = \"$phase\"" "$tmp"/states*
done
trace() {
  name=$1
  invariant=$2
  fault=$3
  cfg="$tmp/$fault.cfg"
  if [ "$name" = ApprovalRenewal ]; then
    # Target one invariant when several could detect the fault.
    sed -e '/^INVARIANT /d' -e "s/None/$fault/" "$name.cfg" > "$cfg"
  else
    sed "s/\"None\"/\"$fault\"/" "$name.cfg" > "$cfg"
  fi
  if [ "$fault" = None ] || [ "$name" = ApprovalRenewal ]; then
    printf '\nINVARIANT %s\n' "$invariant" >> "$cfg"
  fi
  if tlc -workers auto -metadir "$tmp/$name-$invariant-$fault" -config "$cfg" "$name.tla" > "$tmp/log" 2>&1; then
    echo "Unexpected pass: $name $fault $invariant" >&2
    exit 1
  fi
  echo "$name $fault"
  grep -F "Invariant $invariant is violated" "$tmp/log"
  grep '^State 2:' "$tmp/log"
  grep 'phase = ' "$tmp/log" | tail -1
}
for probe in NoExactRetry NoRenewal NoSecondRenewal NoAbandonRecovery; do
  trace ApprovalRenewal "$probe" None
done
for probe in NoCompletion NoSameTicketCompletion NoOrderedCompletion NoSecondHolderCompletion; do
  trace ApprovedRequirements "$probe" None
done
for probe in NoInitialLanding NoChangedTreeLanding NoSameTreeLanding; do
  trace DeliveryReceipt "$probe" None
done
while read -r name invariant faults; do
  for fault in $faults; do trace "$name" "$invariant" "$fault"; done
done <<'FAULTS'
ApprovalRenewal NoStranding HoldDenied HoldAbandoned
ApprovalRenewal RenewalSound WrongApproval SameBase ScopeDrift WeakerMode
ApprovalRenewal FencedInert RenewLeased RenewBusy RenewUncertain RenewLive SkipFence ReviveFenced
ApprovalRenewal OneLiveKey KeepAbandoned
ApprovalRenewal OneLaunch SplitRetry SkipFence RenewUncertain RenewLive ReviveFenced AbandonSent
ApprovalRenewal HistoryKept ForgetDenied RebindRetry
ApprovalRenewal WorkRecovered InheritDenied DropRepair
RigourFloor FloorRespected AdmitStandard OmitDesign
RigourFloor SafeRestart AssumeLegacy WakePaused
RigourFloor BindingStable ReplayChanged
RigourFloor NoDowngrade RetryLower RecoverWeaker ReplaceStandard
ApprovedRequirements ApprovalImmutable RewriteApproval
ApprovedRequirements OverlayImmutable ReplaceApprovedGraph TrustPlanGraph ReplaceResumeGraph
ApprovedRequirements BuildingOwnerWhole SplitBuildingOwner
ApprovedRequirements HoldersOrdered UnorderedHolder
ApprovedRequirements UpstreamPresent MissingUpstream OneWholeProducer
ApprovedRequirements PlanComplete DropRequirement InventRequirement SwapIssues
ApprovedRequirements HandoffFaithful TruncateResume SubstituteFixRev
DeliveryReceipt DeliverySound BaselineCheck DegradedCouncil ReducedCouncil UnresolvedBlocker PendingDecision AcceptFailedCheck
DeliveryReceipt IndependentVerdicts OmitMaintainability OmitReuse OmitRegression DuplicateVerdict
DeliveryReceipt ExactCoverage EmptyEvidence PartialEvidence ExtraEvidence CrossIssueEvidence
DeliveryReceipt FreshSignoff StaleHead StaleSameTree
FAULTS
TLC
```

## Verified `formal.binding` map

The Q03 and Q02 Rust behavior tests are implemented in
`crates/swarm-app/tests/suite/rigour_floor.rs` and `approved_design.rs` beside it.
The Q05 tests in `crates/swarm-engine/src/final_checks/receipt/tests_quality.rs`
exercise independent votes, complete issue coverage, and fresh sign-off after
a same-tree or changed-tree commit. The model checks its finite states.
The Rust tests exercise the listed implementation paths.
Q03 belongs to TRI-336, Q02 to TRI-335 and Q05 to TRI-339.

| ID | Group | Rust target | Companion test |
| --- | --- | --- | --- |
| Q03-R1 | admission/replay | `admission_enforces_floor_and_preserves_replay_binding` | `inferred_batch_retries_without_rebinding` |
| Q03-R2 | retry/recovery/replacement | `retry_recovery_and_replacement_never_lower_rigour` | `replacement_requires_matching_terminal_checkpoint` |
| Q02-R1 | approval/planning | `planning_preserves_approved_design_and_exact_requirements` | — |
| Q02-R2 | handoff/fixes | `handoffs_and_council_fixes_preserve_approved_assignments` | `diamond_dag_diff_review_context_and_handoff_survives_reopen` |
| Q05-R1 | independent approvals | `delivery_requires_each_independent_verdict` | — |
| Q05-R2 | issue coverage | `delivery_requires_exact_issue_requirement_evidence` | `batch_delivery_requires_all_merged_requirements` |
| Q05-R3 | invalidation | `head_change_invalidates_all_delivery_approvals` | `exact_head_delivery` |

## Verification evidence

The positive runs must complete without invariant violations or deadlocks,
and with empty queues. State counts below include both mapped and unmapped
approvals. The tests under `approved_design/ownership.rs` in swarm-core and
`approved_design/handoffs.rs` in swarm-app check the Rust plan, admission and
worker handoffs for these operation constraints.

| Discovered pair | Generated | Distinct | Reachable success |
| --- | ---: | ---: | --- |
| ApprovalRenewal.tla + ApprovalRenewal.cfg | 44142 | 22464 | Exact retry, two approval changes and an abandoned renewal recover the original work |
| ApprovedRequirements.tla + ApprovedRequirements.cfg | 4885 | 3261 | Fixed with approval, brief, plan and handoff equal to admission |
| DeliveryReceipt.tla + DeliveryReceipt.cfg | 210 | 159 | landed at h1/t1, h2/t2 and h2/t1 |
| RigourFloor.tla + RigourFloor.cfg | 1182 | 772 | Launched, Replayed, Retried, Recovered, Replaced, Restored and Held in the state dump |

All eleven success probes above failed as intended. All **60 fault runs**
exited nonzero with the invariant named in the `FAULTS` table and a trace
from TLC. RecoverWeaker first violated NoDowngrade.
RewriteApproval failed at PreparingBrief, the requirement assignment faults at Accepted and
the handoff faults at Resumed and Fixed respectively. All 16 receipt faults
failed at authorized, before landing. All 71 counterexamples included
`State 2:`. There were zero unexpected passes and zero deadlocks.

### Repeatable documentation checks

Run `python3 -B -m doctest .swarm/formal/README.md` from the root to exercise
the commands above, verify companion names and directory contents, and run
the repository limits and fixture checks.

~~~pycon
>>> from pathlib import Path
>>> import re, subprocess
>>> root = Path(".swarm/formal")
>>> doc = (root / "README.md").read_text()
>>> models = {"ApprovalRenewal", "ApprovedRequirements", "DeliveryReceipt", "RigourFloor"}
>>> def test_formal_layout():
...     expected = {name + ext for name in models for ext in (".cfg", ".tla")}
...     assert {p.name for p in root.iterdir()} == expected | {"README.md"}
...     assert all(p.is_file() and not p.is_symlink() for p in root.iterdir())
>>> test_formal_layout()
>>> def test_model_configs():
...     for name in models:
...         config = (root / (name + ".cfg")).read_text()
...         assert 'CONSTANT Fault = "None"' in config
...         assert "INIT Init" in config and "NEXT Next" in config
...         assert name + ".tla + " + name + ".cfg" in doc
>>> test_model_configs()
>>> def test_provisional_bindings():
...     rows = [line.split("|") for line in doc.splitlines() if line.startswith("| Q")]
...     assert [r[1].strip() for r in rows] == "Q03-R1 Q03-R2 Q02-R1 Q02-R2 Q05-R1 Q05-R2 Q05-R3".split()
...     engine = Path("crates/swarm-engine")
...     sources = [engine / p for p in ("src/manager/admission/tests.rs",
...                "src/manager_read/progress/tests.rs", "tests/suite/layer_contract_review.rs")]
...     companions = set(re.findall(r"async fn (\w+)", "".join(p.read_text() for p in sources)))
...     expected = ["inferred_batch_retries_without_rebinding",
...                 "replacement_requires_matching_terminal_checkpoint", None,
...                 "diamond_dag_diff_review_context_and_handoff_survives_reopen", None,
...                 "batch_delivery_requires_all_merged_requirements", "exact_head_delivery"]
...     suite = Path("crates/swarm-app/tests/suite")
...     bindings = [suite / "rigour_floor.rs"] * 2 + [suite / "approved_design.rs"] * 2
...     bindings.extend([engine / "src/final_checks/receipt/tests_quality.rs"] * 3)
...     for row, companion, path in zip(rows, expected, bindings):
...         target = row[3].strip().strip("`")
...         assert re.search(r"#\[(?:tokio::)?test[^\]]*\]\s*(?:async )?fn " + re.escape(target) + r"\(", path.read_text()), target
...         assert re.fullmatch(r"`\w+`", row[3].strip())
...         assert row[4].strip() == (f"`{companion}`" if companion else "—")
...         assert companion is None or companion in companions
>>> test_provisional_bindings()
>>> def test_tlc_evidence():
...     script = doc.split("```sh\n", 1)[1].split("```", 1)[0]
...     output = subprocess.check_output(["sh"], input=script, text=True)
...     assert output.count("No error has been found") == 5
...     for generated, count in ((44142, 22464), (4885, 3261), (210, 159), (1182, 772)):
...         assert f"{generated} states generated, {count} distinct states found, 0 states left on queue" in output
...     assert output.count("State 2:") == 71
>>> test_tlc_evidence()
>>> def test_repository_checks():
...     import json
...     subprocess.check_output(["python3", "-B", "scripts/check_v2_limits.py"])
...     report = subprocess.check_output(["python3", "-B", "evals/run_eval.py",
...                                       "--verify-fixtures", "--json"])
...     assert json.loads(report)["passed"] is True
>>> test_repository_checks()

~~~
