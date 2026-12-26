"""Exercise scoped review safety and require an actual witness per mutant."""

from pathlib import Path
import subprocess
import tempfile

HERE = Path(__file__).resolve().parent
CONFIG = (HERE / "ReviewerRecovery.cfg").read_text(encoding="utf-8")
FAULTS = {
    **{case: "Authorized" for case in (
        "NoOwner", "NoScope", "PrivateOnly", "Unpriced", "OverBudget",
        "NoSpare", "UnknownModel", "PendingCard", "Reduced", "WrongHead",
    )},
    "Replay": "Bounded", "DuplicateFamily": "Independent",
    "BorrowCoverage": "Independent", "WakeHeld": "Sticky", "Stale": "Current",
}


def check(fault: str, violation: str = "") -> None:
    with tempfile.TemporaryDirectory(prefix="reviewer-recovery-") as tmp:
        workspace = Path(tmp)
        cfg = workspace / "ReviewerRecovery.cfg"
        config = CONFIG.replace('"None"', f'"{fault}"')
        if violation == "NoSuccess":
            config += "\nINVARIANT NoSuccess\n"
        cfg.write_text(config, encoding="utf-8")
        spec = workspace / "ReviewerRecovery.tla"
        spec.write_bytes((HERE / spec.name).read_bytes())
        result = subprocess.run(
            ["tlc", "-workers", "1", "-metadir", "states", "-config", cfg.name, spec.name],
            capture_output=True, cwd=tmp, timeout=60, text=True, check=False,
        )
    log = result.stdout + result.stderr
    if violation:
        ok = result.returncode != 0 and f"Invariant {violation} is violated" in log and "State 2:" in log
    else:
        ok = result.returncode == 0 and "No error has been found" in log
    if not ok:
        raise RuntimeError(f"Unexpected TLC result for {fault}\n{log}")
    print(f"{fault} -> {violation or 'safe'}", flush=True)


if __name__ == "__main__":
    check("None")
    check("None", "NoSuccess")
    for mutation, invariant in FAULTS.items():
        check(mutation, invariant)
