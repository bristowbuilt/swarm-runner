"""Execute the opt-in, local two-Hub proof and retain revision-bound evidence."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
from datetime import datetime, timezone

ROOT = Path(__file__).resolve().parents[2]
FIXTURE = "test/fixtures/factory-scenario.json"
FROZEN = "6dcdc8c8b9c1ff0e3f208b7f4db328e5671f4279b2e9dd8becf5dfbfcee95a13"
OWNERS = ("engineer", "coach")
PAUSE = "prepare start blocked blocked-again stop after-stop".split()
DELIVER = ("prepare start pause after-pause resume pin writeback reconcile decision "
           "vote relay retry-vote deliver stop after-stop").split()


def require(value, message):
    if not value:
        raise ValueError(message)


def digest(file):
    with file.open("rb") as source:
        h = hashlib.sha256()
        for part in iter(lambda: source.read(1024 * 1024), b""):
            h.update(part)
        return h.hexdigest()


def read(cwd, *args):
    return subprocess.check_output(args, cwd=cwd, text=True).strip()


def revision(path):
    require(read(path, "git", "rev-parse", "--show-toplevel") == str(path), "Expected checkout root")
    require(not read(path, "git", "status", "--porcelain=v1", "--untracked-files=normal"),
            f"Commit or isolate pending edits before verification in {path.name}")
    return read(path, "git", "rev-parse", "HEAD")


def receipts(trial, fixture):
    claims = trial["admissions"]
    require(len(claims) == 3 and claims[0] == claims[1], "Admission was not reconciled")
    require([c["owner"] for c in claims] == ["coach", "coach", "engineer"], "Dependency order")
    require(len({c["id"] for c in claims}) == fixture["expected"]["admissions"], "Run count")
    for owner, c in zip(("coach", "engineer"), (claims[0], claims[2])):
        r = trial["receipts"][owner]
        q = r["quality"]
        expected = {i["uuid"] for i in fixture["issues"] if i["owner"] == owner}
        issues = r["issue_evidence"]
        require(c["id"] == q["run_id"] and r["approved"] and r["landed"] and
                r["base_sha"] != r["result_sha"] == q["tested_head"], "Unverified result")
        require(len(issues) == len(expected) and
                {e["issue_uuid"] for e in issues} == expected == set(q["expected"]), "Issue drift")
        for e in issues:
            require(e["covered"] and e["checks"] == r["checks"] and e["merged_shas"] and
                    e["ticket_ids"] and e["requirement_ids"] and
                    e["requirement_ids"] == q["expected"][e["issue_uuid"]], "Missing issue proof")
        require({v["name"] for v in r["verdicts"]} ==
                {"blind_council", "maintainability", "reuse", "regression"} and
                all(v["status"] == "approved" for v in r["verdicts"]), "Missing review")
        require(len({json.dumps(j["family"], sort_keys=True) for j in q["reviewers"]}) ==
                len(q["reviewers"]) >= 2, "No independent review")
        require({v["name"] for v in r["checks"]} == set(q["proofs"]) and
                all(v["status"] == "passed" for v in r["checks"]), "Missing check")
        require("full_check" in q["proofs"] and r["minimum_rigour"] == r["actual_rigour"] == "standard",
                "Unexpected verification policy")
        if owner == "engineer":
            require(len(q["independent_tests"]) == 2 and q["verification"] == "independent_red",
                    "Missing protected tests")


def parse(log, fixture):
    require("test result: ok. 1 passed; 0 failed" in log, "Replay did not pass")
    trials = {}
    trace = []
    for line in log.splitlines():
        label, _, payload = line.partition(" ")
        if label == "CHECKPOINT":
            trace.append(json.loads(payload))
        if label not in ("STOP_EVIDENCE", "REPLAY_EVIDENCE"):
            continue
        result = json.loads(payload)
        held = label == "STOP_EVIDENCE"
        owner = result["initiator"]
        require(result["fixture"] == FROZEN and owner in OWNERS, "Unknown replay")
        require(result["post_stop_effects"] == 0 and trace and
                all(t["initiator"] == owner for t in trace), "Wrong owner or effects after stop")
        require([p["phase"] for p in trace] == (PAUSE if held else DELIVER), "Missing fault checkpoint")
        require(trace[-1]["requests"] == trace[-2]["requests"] == trace[-3]["requests"],
                "Transport continued after stop")
        kind = "no_fallback" if held else "verified"
        bucket = trials.setdefault(owner, {})
        require(kind not in bucket, "Repeated result")
        if held:
            require(result["held_after_restart"] and result["notices"] == 1 and
                    result["unauthorized_replacements"] == 0 and result["cleanup"], "Unsafe fallback")
            require(trace[-1]["hold"] == trace[-2]["hold"] == "Request stopped", "Missing persistent stop")
        else:
            require(result["scripted_workers"] and result["live_spend_usd"] is None and
                    result["messages"] == {"completion": 1, "decision": 1} and
                    result["write_count"] == 6 and result["unresolved"] == 0 and
                    result["reviewer_outages"] == result["authorized_replacements"] == 1 and
                    result["decisions"] == fixture["expected"]["ownerDecisions"], "Unexpected effects")
            require(trace[1]["requests"] == trace[2]["requests"] == trace[3]["requests"] and
                    all(t["hold"] == "Request paused" for t in trace[2:4]), "Pause was not durable")
            rotations = result["rotation"]
            require([r["state"] for r in rotations] == ["paused", "reconciled"] and
                    rotations[0]["producer"] is None and
                    rotations[1]["producer"] == result["admissions"][0]["id"] and
                    result["status_replies"] == 2 and result["stale_wake_suppressed"],
                    "Missing restart or private context proof")
            profile = "vorta-engineer" if owner == "engineer" else "vorta-ai"
            require(all(r["owner"] == profile and r["noise"] == 25 and r["fresh"] and
                        r["corrected"] and r["duplicateSuppressed"] and
                        r["system"] > 0 and r["prefix"] > 0 for r in rotations),
                    "Fresh session lost an owner or a correction")
            receipts(result, fixture)
            result["cleanup"] = True  # emitted by Rust only after temp.close() succeeds
        result["checkpoints"] = trace
        bucket[kind] = result
        trace = []
    require(not trace and set(trials) == set(OWNERS) and
            all(set(v) == {"verified", "no_fallback"} for v in trials.values()), "Unpaired result")
    return trials


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--host", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    host = args.host.resolve()
    out = args.output.resolve()
    require(not out.exists() and out.parent.is_dir(), "Choose a new output file in an existing directory")
    require(not any(root in out.parents for root in (host, ROOT)), "Keep evidence outside both checkouts")
    require(digest(host / FIXTURE) == FROZEN, "Frozen scenario changed")
    fixture = json.loads((host / FIXTURE).read_text())
    config = {"node": read(host, "node", "--version"), "rust": read(ROOT, "rustc", "--version"),
              "fixture": FROZEN, "workers": "scripted", "network": "loopback Hub, synthetic Linear and Photon",
              "routes": list(OWNERS), "rotations": ["paused", "reconciled"], "host_lock": digest(host / "package-lock.json"),
              "runner_lock": digest(ROOT / "Cargo.lock")}
    require(int(config["node"].lstrip("v").split(".")[0]) >= 24, "Use Node 24 or newer")
    before = {"runner": revision(ROOT), "host": revision(host)}
    cmd = ["cargo", "test", "--locked", "-p", "swarm-app", "--test", "suite",
           "factory_replay_both_directions", "--", "--ignored", "--nocapture"]
    print("Testing " + json.dumps(before), flush=True)
    result = subprocess.run(cmd, cwd=ROOT, env={**os.environ, "NOT_HERMES_FIXTURE_CHECKOUT": str(host)},
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=1800)
    if result.returncode:
        print("Replay failed. No report written. Last build/test diagnostics:", file=sys.stderr)
        for line in result.stdout.splitlines()[-50:]:
            if line.startswith(("error", "thread '", "test ", "Error:", "Caused by:")):
                print(line.split("{", 1)[0][:220], file=sys.stderr)
        raise SystemExit(result.returncode)
    executable = re.search(r"Running tests/suite/main.rs \((.+)\)", result.stdout)
    require(executable, "No test binary identity")
    binary = (ROOT / executable[1]).resolve()
    report = {
        "schema": 2, "completed_utc": datetime.now(timezone.utc).isoformat(),
        "sources": before, "config": config,
        "config_sha256": hashlib.sha256(json.dumps(config, sort_keys=True).encode()).hexdigest(),
        "test_binary_sha256": digest(binary), "trials": parse(result.stdout, fixture),
        "limitations": [
            "The Hub application runs locally. Workers, external verifier, Linear and private transport are synthetic.",
            "Elapsed time covers first request through final readback, excluding setup and the separate stopped branch.",
            "Scripted turns cannot measure provider productivity or live cost. No human waiting interval was injected.",
            "The two requested status probes are counted separately from unsolicited notices and decision requests.",
            "Local disposable landing does not authorize any real repository, release or live profile."
        ],
    }
    require(before == {"runner": revision(ROOT), "host": revision(host)}, "Sources moved during replay")
    with out.open("x", encoding="utf-8") as dest:
        json.dump(report, dest, indent=2, sort_keys=True)
        dest.write("\n")
    print("Verified both initiators. Report SHA-256 " + digest(out))


if __name__ == "__main__":
    main()
