# Craft Playbook: Build the Lever

When a task is non-trivial—edits across files, migrations, analyses, or repeated checks—build a rerunnable script or lever instead of working by hand. The bar is triviality, not repetition; skip the lever only for a couple of obvious edits.

## Prove once, then rerun
1. **Do the first unit by hand** so you understand the real shape, edge cases, and failure modes.
2. **Build the smallest script that does or proves the job** (a codemod, check script, generator, or harness)—never a framework.
3. **Prove the lever by rerunning it cleanly** on that first unit and checking the real output before scaling out.

## Hygiene and repeatability
- **Idempotent**: running the lever twice in a row must produce the same clean result without corrupting state or duplicating edits.
- **Self-cleaning**: tear down temporary files, scratch databases, and child processes on both success and failure so nothing leaks into `git status` or the host.
- **Deterministic beats fan-out**: prefer one deterministic script over parallel ad-hoc workers. When fanning out is truly needed (for example, parallel read-only drift readers), write one shared recipe, verification contract, and fence note that delegates read and do not edit.
- **Keep what outlives the turn**: if a verification or maintenance script will be needed again by future runs, commit it in its designated location (such as `.swarm/verify/<area>/ctl`); otherwise remove scratch scripts before hand-off.
