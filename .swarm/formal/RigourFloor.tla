--------------------------- MODULE RigourFloor ---------------------------
EXTENDS Naturals

CONSTANT Fault
ASSUME Fault \in {"None", "AdmitStandard", "ReplayChanged", "RetryLower",
                  "RecoverWeaker", "ReplaceStandard", "OmitDesign",
                  "AssumeLegacy", "WakePaused"}

Tweak == 0
Fast == 1
Standard == 2
Formal == 3
Levels == {Tweak, Fast, Standard, Formal}

\* One Execution v1 claim, with a new attempt key only for replacement.
\* Policy is represented by its design floor. Scope abstracts the resource.
VARIABLES repo, original, binding, phase, level, prior, marker, paused
vars == <<repo, original, binding, phase, level, prior, marker, paused>>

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
    /\ marker = FALSE
    /\ paused = FALSE

\* Reserve a level before capacity is known. Denial retains that commitment.
Admit ==
    /\ phase = "Pending"
    /\ level' \in Levels
    /\ \/ level' >= binding.minimum
       \/ /\ Fault = "AdmitStandard"
          /\ binding.minimum = Formal
          /\ level' = Standard
       \/ /\ Fault = "OmitDesign"
          /\ binding.mode = "scoped"
          /\ repo <= Standard /\ binding.policy = Formal
          /\ level' = Standard
    /\ phase' \in {"Running", "Denied"}
    /\ UNCHANGED <<repo, original, binding, prior, marker, paused>>

\* Each follow-up consumes its single opportunity and records the old level.
Finish(result, candidate, chosen) ==
    /\ phase' = result
    /\ binding' = candidate
    /\ prior' = level
    /\ level' = chosen
    /\ UNCHANGED <<repo, original, marker, paused>>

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
    /\ UNCHANGED <<repo, original, binding, level, prior, marker, paused>>

\* An old ordinary database and a damaged new one both lack a minimum.
\* Only the migration can attest that the row predates commitments.
ParkOrdinary ==
    /\ phase = "Running" /\ binding.mode = "ordinary"
    /\ phase' = "MissingPin"
    /\ marker' \in BOOLEAN
    /\ paused' = TRUE
    /\ UNCHANGED <<repo, original, binding, level, prior>>

Reopen ==
    /\ phase = "MissingPin"
    /\ phase' = IF marker \/ Fault = "AssumeLegacy" THEN "Restored" ELSE "Held"
    /\ paused' = (Fault # "WakePaused")
    /\ prior' = level
    /\ UNCHANGED <<repo, original, binding, level, marker>>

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
    \/ ParkOrdinary
    \/ Reopen
    \/ (phase \in {"Restored", "Held"} /\ UNCHANGED vars)
    \/ Replay
    \/ Recover
    \/ Replace
    \/ (Success /\ UNCHANGED vars)

\* Audit actual reservations and launches against the original inputs.
FloorRespected ==
    phase # "Pending" => (level >= repo /\ level >= original.policy)

NoDowngrade == level >= prior

SafeRestart ==
    /\ (phase = "Restored" => marker /\ paused)
    /\ (phase = "Held" => ~marker /\ paused)

BindingStable ==
    IF phase = "Replaced"
    THEN binding = [original EXCEPT !.claim_id = 2]
    ELSE binding = original

(*
Run from the repository root with python3 -B -m doctest .swarm/formal/RigourFloor.tla

>>> from pathlib import Path
>>> from subprocess import run, PIPE, STDOUT
>>> from tempfile import TemporaryDirectory
>>> spec = Path(".swarm/formal/RigourFloor.tla")
>>> config = spec.with_suffix(".cfg")
>>> def check_model(fault=None):
...     with TemporaryDirectory() as tmp:
...         cfg = config
...         args = ["tlc", "-workers", "auto", "-metadir", tmp + "/meta"]
...         if fault:
...             cfg = Path(tmp) / "fault.cfg"
...             cfg.write_text(config.read_text().replace('"None"', f'"{fault}"'))
...         else:
...             args.extend(["-dump", tmp + "/states"])
...         result = run(args + ["-config", cfg, spec], stdout=PIPE, stderr=STDOUT,
...                      text=True, timeout=30)
...         states = next(Path(tmp).glob("states*")).read_text() if not fault else ""
...         return result, states.split("State ")
>>> def test_positive():
...     result, states = check_model()
...     assert result.returncode == 0, result.stdout
...     assert "No error has been found" in result.stdout
...     return states
>>> states = test_positive()
>>> def test_launch_paths():
...     for phase in ("Launched", "Replayed", "Retried", "Recovered", "Replaced"):
...         for mode in ("ordinary", "scoped"):
...             if phase == "Recovered" and mode == "ordinary":
...                 continue
...             assert any(f'phase = "{phase}"' in s and f'mode |-> "{mode}"' in s
...                        for s in states), (phase, mode)
>>> test_launch_paths()
>>> assert any('phase = "Restored"' in s and 'marker = TRUE' in s for s in states)
>>> assert any('phase = "Held"' in s and 'marker = FALSE' in s for s in states)
>>> def test_fault_traces():
...     for fault, invariant in [("AdmitStandard", "FloorRespected"),
...                              ("OmitDesign", "FloorRespected"),
...                              ("AssumeLegacy", "SafeRestart"),
...                              ("WakePaused", "SafeRestart"),
...                              ("ReplayChanged", "BindingStable"),
...                              ("RetryLower", "NoDowngrade"),
...                              ("RecoverWeaker", "NoDowngrade"),
...                              ("ReplaceStandard", "NoDowngrade")]:
...         result, _ = check_model(fault)
...         assert result.returncode != 0, fault
...         assert f"Invariant {invariant} is violated" in result.stdout, result.stdout
...         assert "State 2:" in result.stdout, fault
>>> test_fault_traces()
>>> def test_artifacts_and_limits():
...     assert {p for p in spec.parent.glob("RigourFloor*")} == {spec, config}
...     assert not (spec.parent / "check").exists()
...     assert not any(p.is_dir() for p in spec.parent.iterdir())
...     assert all(p.with_suffix(".tla").is_file() for p in spec.parent.glob("*.cfg"))
...     result = run(["python3", "-B", "scripts/check_v2_limits.py"], stdout=PIPE)
...     assert result.returncode == 0, result.stdout
>>> test_artifacts_and_limits()

*)
=========================================================================
