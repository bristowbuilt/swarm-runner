# Formal checks

At `Rigour::Formal`, `ProjectCheckRegistry::with_builtins` selects the built-in
`formal` check. A base-commit `.swarm/formal/check` would override native TLC.
Keep this directory to this README and the three positive pairs below.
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
  All five success phases stutter.
* **ApprovedRequirements (Q02)** follows one approved v1 design through
  Approved, Admitted, Briefed, Accepted, Building, Resumed and Fixed.
  One ticket per issue carries a → {R1, R2} and b → {R3}. Equality includes
  revision and issue ownership, so swapping sets fails even with the same
  union. Only faults introduce v2 or R4. Each handoff consumes the previous
  output and Fixed stutters.
* **DeliveryReceipt (Q05)** collects aggregate checks, one review round and
  merged ticket/SHA witnesses. Each collection considers 14 inputs (clean
  or one of 13 defects). Three or four verdict slots must provide four
  distinct approvals (council, maintainability, reuse, regression). Required
  coverage is A → {x, y}, B → {z}. Inherited checks, degraded or reduced
  council, blockers and pending decisions prevent signoff. Authorization
  can land or advance once from h1/t1 to h2 with t1 or t2. Both advances
  require fresh checks and review before landing. Rejected and landed stutter.

## Reproduce the checks

Run this block from the repository root with `tlc` on PATH and a system
temporary directory outside the checkout. The first loop mirrors native
discovery. The dump and four negated invariants probe success with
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
for name in ApprovedRequirements DeliveryReceipt RigourFloor; do
  tlc -workers auto -metadir "$tmp/$name" -config "$name.cfg" "$name.tla"
done
tlc -workers auto -metadir "$tmp/dump" -dump "$tmp/states" -config RigourFloor.cfg RigourFloor.tla
for phase in Launched Replayed Retried Recovered Replaced; do
  grep -m1 "phase = \"$phase\"" "$tmp"/states*
done
trace() {
  name=$1
  invariant=$2
  fault=$3
  cfg="$tmp/$fault.cfg"
  sed "s/\"None\"/\"$fault\"/" "$name.cfg" > "$cfg"
  if [ "$fault" = None ]; then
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
trace ApprovedRequirements NoCompletion None
for probe in NoInitialLanding NoChangedTreeLanding NoSameTreeLanding; do
  trace DeliveryReceipt "$probe" None
done
while read -r name invariant faults; do
  for fault in $faults; do trace "$name" "$invariant" "$fault"; done
done <<'FAULTS'
RigourFloor FloorRespected AdmitStandard
RigourFloor BindingStable ReplayChanged
RigourFloor NoDowngrade RetryLower RecoverWeaker ReplaceStandard
ApprovedRequirements ApprovalImmutable RewriteApproval
ApprovedRequirements PlanComplete DropRequirement InventRequirement SwapIssues
ApprovedRequirements HandoffFaithful TruncateResume SubstituteFixRev
DeliveryReceipt DeliverySound BaselineCheck DegradedCouncil ReducedCouncil UnresolvedBlocker PendingDecision
DeliveryReceipt IndependentVerdicts OmitMaintainability OmitReuse OmitRegression DuplicateVerdict
DeliveryReceipt ExactCoverage EmptyEvidence PartialEvidence ExtraEvidence CrossIssueEvidence
DeliveryReceipt FreshSignoff StaleHead StaleSameTree
FAULTS
TLC
```

## Provisional `formal.binding` map

The proposed Rust test names are **future targets, not yet implemented**.
Existing companion tests exercise related behavior and do not establish
the full model guarantees. Q03 belongs to TRI-336, Q02 to TRI-335 and Q05
to TRI-339.

| ID | Model obligation | Future Rust target | Existing companion tests |
| --- | --- | --- | --- |
| Q03-R1 | FloorRespected | `admission_respects_repo_and_design_rigour_floor` | `concurrent_standard_launch_binds_approval` |
| Q03-R2 | NoDowngrade, BindingStable | `replay_retry_recovery_and_replacement_preserve_rigour_and_binding` | `lost_reply_and_failed_preconditions`, `denied_capacity_can_retry_same_binding`, `interrupted_claim_and_accepted_restart`, `replacement_requires_matching_terminal_checkpoint`, `inferred_batch_retries_without_rebinding` |
| Q02-R1 | ApprovalImmutable, PlanComplete | `plan_preserves_approved_design_rev_and_per_issue_requirements` | `concurrent_standard_launch_binds_approval`, `inferred_batch_retries_without_rebinding` |
| Q02-R2 | HandoffFaithful | `build_resume_and_fix_preserve_approved_requirements` | `diamond_dag_diff_review_context_and_handoff_survives_reopen`, `formal_leaf_diff_review_emits_run_level_wiring_contracts`, `multibyte_utf8_handoff_summary_truncates_cleanly_and_propagates` |
| Q05-R1 | DeliverySound, FreshSignoff | `delivery_requires_fresh_exact_head_signoff_even_on_same_tree` | `exact_head_delivery`, `passed_with_confirmed_followup_blocks_delivery` |
| Q05-R2 | IndependentVerdicts | `delivery_requires_distinct_council_maintainability_reuse_and_regression_verdicts` | `exact_head_delivery`, `passed_with_confirmed_followup_blocks_delivery` |
| Q05-R3 | ExactCoverage | `delivery_requires_exact_per_issue_merged_requirement_evidence` | `batch_delivery_requires_all_merged_requirements` |

## Verification evidence

Local run on 2026-12-25 with TLC2 Version 2.19 of 08 August 2024
(rev: 5a47802), auto workers, default deadlock checking. All three
discovered pairs exited successfully with zero invariant violations,
zero deadlocks and empty queues. Elapsed values reproduce TLC's
whole-second `Finished in` output.

| Discovered pair | Generated | Distinct | Elapsed | Reachable success |
| --- | ---: | ---: | ---: | --- |
| ApprovedRequirements.tla + ApprovedRequirements.cfg | 8 | 7 | 00s | Fixed with approval, brief, plan and handoff equal to admission |
| DeliveryReceipt.tla + DeliveryReceipt.cfg | 174 | 132 | 00s | landed at h1/t1, h2/t2 and h2/t1 |
| RigourFloor.tla + RigourFloor.cfg | 1002 | 652 | 00s | Launched, Replayed, Retried, Recovered and Replaced in the state dump |

All four success probes above failed as intended. All **26 fault runs**
exited nonzero with the invariant named in the `FAULTS` table and a trace
including State 2. In particular, RecoverWeaker first violated NoDowngrade.
RewriteApproval failed at Briefed, the three plan faults at Accepted and
the handoff faults at Resumed and Fixed respectively. All 15 receipt faults
failed at authorized, before landing.

### Repeatable documentation checks

Run `python3 -B -m doctest .swarm/formal/README.md` from the root to exercise
the commands above and verify the companion names and directory contents.

```pycon
>>> from pathlib import Path
>>> import re, subprocess
>>> root = Path(".swarm/formal")
>>> doc = (root / "README.md").read_text()
>>> models = {"ApprovedRequirements", "DeliveryReceipt", "RigourFloor"}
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
...     for row in rows:
...         assert re.fullmatch(r"`\w+`", row[3].strip())
...         assert set(re.findall(r"`(\w+)`", row[4])) and set(re.findall(r"`(\w+)`", row[4])) <= companions
>>> test_provisional_bindings()
>>> def test_tlc_evidence():
...     script = doc.split("```sh\n", 1)[1].split("```", 1)[0]
...     output = subprocess.check_output(["sh"], input=script, text=True)
...     assert output.count("No error has been found") == 4
...     for count in (7, 132, 652):
...         assert f", {count} distinct states found, 0 states left on queue" in output
...     assert output.count("State 2:") == 30
>>> test_tlc_evidence()

```
