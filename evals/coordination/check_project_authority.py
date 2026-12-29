"""Check the bounded peer policy, its failure modes and useful reachable states."""
from pathlib import Path
from shutil import copyfile, which
from subprocess import run
from tempfile import TemporaryDirectory

ROOT = Path(__file__).resolve().parent
SPEC = "ProjectAuthority"
TLC = which("tlc") or str(Path.home() / ".local" / "bin" / "tlc")


def replay(fault="None", expected=None):
    with TemporaryDirectory(prefix="runner-peer-") as tmp:
        work = Path(tmp)
        copyfile(ROOT / (SPEC + ".tla"), work / (SPEC + ".tla"))
        config = (ROOT / (SPEC + ".cfg")).read_text().replace('"None"', '"' + fault + '"')
        if expected and fault == "None":
            config += "INVARIANT " + expected + "\n"
        (work / "case.cfg").write_text(config)
        result = run([TLC, "-workers", "2", "-metadir", "meta", "-config", "case.cfg",
                      SPEC + ".tla"], cwd=work, text=True, capture_output=True, timeout=90)
        msg = result.stdout + result.stderr
        if expected:
            if (not result.returncode or "Invariant " + expected + " is violated" not in msg
                    or "State 2:" not in msg):
                raise RuntimeError(msg[-1500:])
            print("Detected", fault if fault != "None" else "reachable case", expected, flush=True)
        else:
            if result.returncode or "No error has been found" not in msg:
                raise RuntimeError(msg[-1500:])
            print(next(s for s in msg.splitlines() if "distinct states found" in s), flush=True)


if __name__ == "__main__":
    replay()
    for error, invariant in [
        ("IgnoreHold", "ProjectOnly"), ("OtherProject", "ProjectOnly"),
        ("IgnorePause", "PauseWins"), ("SelfSign", "DesignFirst"),
        ("Stale", "DesignFirst"), ("AutoMerge", "MergeReserved"),
        ("StaleGreen", "GreenIsCurrent"),
    ]:
        replay(error, invariant)
    for check in ["NoRoutine", "NoApprovedNew", "NoEarlyPR", "NoPeerCard", "NoGreen"]:
        replay(expected=check)
