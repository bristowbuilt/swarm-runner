# Step-4 safety proofs

Step-4 blast-radius safety proofs require an independent verifier to attach at least one executed Step-4 proof (`proof_step: 4`, `exit_code: 0`) to whole-run `pdd{action:"record_signoff"}` before the completion gate allows terminal `[done]` on Contract, Stateful, or Formal tiers.

## Sub-features

- `step4-schema-validation` rejects `safety_proofs` entries with `proof_step` outside `1..=4` or blank `surface`, `safety_fact`, `command`, or `observed` fields.
- `step4-fail-closed-gate` raises the `safety_proof_required` blocker and refuses coordinator `[done]` when whole-run sign-off has empty proofs, a Step-3 proof, or a Step-4 proof with non-zero `exit_code`.
- `step4-gate-clearance` clears `safety_proof_required`, marks `completion_gate.checks[id="safety_proofs"]` as `pass`, and persists the proof into `GET /board` `safety_proofs[]` when a valid Step-4 `exit_code: 0` proof is recorded.

## How to get to it (user POV)

- Call MCP tool `pdd` with `action: "record_signoff"`, `whole_run: true`, `approved: true`, `summary`, and `safety_proofs: [...]` as an independent verifier (`@qa`, `@reviewer`, `@seam-reviewer`, `@formal-verifier`, `@visual-critic`, `@tester`, or `@challenger`).
- Inspect `GET /board` fields `completion_gate.blockers`, `completion_gate.checks`, and `safety_proofs`.
- Attempt terminal `[done]` via MCP tool `post_message` as `@coordinator`.

## Driving it with ctl

Preconditions:

- Live `mcp-serve` is running and seeded (`ctl up` + `ctl seed`) with `proof_tier = "formal"`, `@qa-1` registered, and `ctl doctor --state-dir "$STATE_DIR"` exiting `0`.

- **Run Feature 02 end-to-end.** Execute `.swarm/verify/swarm-runner-verification/ctl verify 02 --state-dir "$STATE_DIR" --evidence-dir "$EVIDENCE_DIR"`. Exit code is `0` and stdout JSON reports `02-step4-safety-proofs` with `"passed": true` and `10` checks.
- **Test invalid proof rejection.** `ctl` sends six malformed `pdd{action:"record_signoff"}` calls as `@qa-1` (`proof_step: 0`, `proof_step: 5`, and blank `surface`/`safety_fact`/`command`/`observed`). Every call returns MCP `isError: true`.
- **Test fail-closed blocking.** `ctl` records whole-run sign-offs with `[]`, `[proof_step:4, exit_code:1]`, and `[proof_step:3, exit_code:0]`. After each sign-off, `GET /board` contains blocker `code: "safety_proof_required"`, and `@coordinator` `post_message{text:"[done] ..."}` fails with `safety_proof_required`.
- **Test valid Step-4 clearance.** `ctl` records whole-run sign-off with `proof_step: 4, exit_code: 0` and non-empty fields. `GET /board` drops `safety_proof_required`, marks `safety_proofs` check `pass`, and exposes the proof in `board.safety_proofs`.
- **Inspect proof artifact.** Read `$EVIDENCE_DIR/02-step4-safety-proofs/step4-signoff-proof.json`; all 10 checks report `"ok": true`.

## Gotchas

- Whole-run approval is bound to the repository root's `HEAD` commit; if `demo-repo` `HEAD` advances after sign-off, the sign-off no longer covers `HEAD`.
- Only independent verifier roles can call `pdd{action:"record_signoff"}`; `@coordinator`, `@builder-1`, and `@scout-1` are rejected by separation-of-duties rules.
- Passing `safety_proofs` clears `safety_proof_required`, but on `Formal` tier other gates (`verification_pack_required`, `formal_verification_required`) still hold `[done]` until Features `03` and `04` pass.
