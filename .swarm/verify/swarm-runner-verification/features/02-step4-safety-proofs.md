# Step-4 safety proofs

Step-4 blast-radius safety proofs require an independent verifier to attach at least one executed Step-4 proof (`proof_step: 4`, `exit_code: 0`) to whole-run `pdd{action:"record_signoff"}` before the completion gate allows terminal `[done]` in `Standard` mode on Contract, Stateful, or Formal tiers (`WorkflowMode::QuickFix` is exempt).

## Sub-features

- `step4-schema-validation` rejects `safety_proofs` entries with `proof_step` outside `1..=4` or blank `surface`, `safety_fact`, `command`, or `observed` fields.
- `step4-fail-closed-gate` raises `safety_proof_required` and refuses coordinator `[done]` when standing whole-run approvals on `HEAD` contain no passing Step-4 proof (empty, Step-3, or non-zero `exit_code`), including after a `whole_run` rejection resets prior proofs, while emitting role/draft remediation hints (`@seam-reviewer` + `impact_scan`, `@formal-verifier` + `.swarm/formal/**` + `.view.mjs`, and `submit_spec`/`supersedes`/`withdraw_spec`).
- `step4-gate-clearance` clears `safety_proof_required`, marks `completion_gate.checks[id="safety_proofs"]` as `pass`, persists proofs into `GET /board` `safety_proofs[]`, and preserves standing Step-4 proofs via `standing_whole_run_safety_proofs` when another independent verifier subsequently approves `HEAD`.
- `pdd-draft-lifecycle-and-immutability` exposes `supersedes` and `withdraw_spec` in `pdd` `tools/list`, lets spec authors/coordinators revise unlocked drafts in place (clearing prior `sign_off`), supersede unlocked drafts atomically, or withdraw unlocked drafts while rejecting builders/reviewers and preserving strict immutability on locked specs.

## How to get to it (user POV)

- Call MCP tool `pdd` with `action: "record_signoff"`, `whole_run: true`, `approved: true`, `summary`, and `safety_proofs: [...]` as an independent verifier (`@qa`, `@reviewer`, `@seam-reviewer`, `@formal-verifier`, `@visual-critic`, `@tester`, or `@challenger`).
- Call MCP tool `pdd` with `submit_spec` (in-place revision on unlocked IDs or `supersedes: [...]`) or `withdraw_spec` as the spec author, another `spec-author`, or `@coordinator`.
- Inspect `GET /board` fields `completion_gate.blockers`, `completion_gate.checks`, `pdd_specs`, and `safety_proofs`.
- Attempt terminal `[done]` via MCP tool `post_message` as `@coordinator`.

## Driving it with ctl

Preconditions:

- Live `mcp-serve` is running and seeded (`ctl up` + `ctl seed`) with `proof_tier = "formal"`, `@spec-auth`, `@rev-1`, `@builder-1`, `@qa-1`, and `@fv-1` registered, and `ctl doctor --state-dir "$STATE_DIR"` exiting `0`.

- **Run Feature 02 end-to-end.** Execute `.swarm/verify/swarm-runner-verification/ctl verify 02 --state-dir "$STATE_DIR" --evidence-dir "$EVIDENCE_DIR"`. Exit code is `0` and stdout JSON reports `02-step4-safety-proofs` with `"passed": true` and `17` checks.
- **Verify `pdd` schema & invalid proof rejection.** `ctl` checks `tools/list` for `withdraw_spec` and `supersedes`, then sends six malformed `pdd{action:"record_signoff"}` calls as `@qa-1` (`proof_step: 0`, `proof_step: 5`, and blank `surface`/`safety_fact`/`command`/`observed`). Every call returns MCP `isError: true`.
- **Test fail-closed blocking & remediation hints.** After resetting prior standing proofs on `HEAD`, `ctl` records whole-run sign-offs with `[]`, `[proof_step:4, exit_code:1]`, and `[proof_step:3, exit_code:0]`. After each sign-off, `GET /board` contains blocker `code: "safety_proof_required"` (citing `@seam-reviewer` and `impact_scan`, plus `@formal-verifier`/`.swarm/formal/**`/`export default` on `formal_verification_required` if unverified), and `@coordinator` `post_message{text:"[done] ..."}` fails with `safety_proof_required`.
- **Test valid Step-4 clearance & multi-verifier preservation.** `ctl` records whole-run sign-off with `proof_step: 4, exit_code: 0` (clearing `safety_proof_required`), proves `@fv-1` `whole_run: true, approved: true, safety_proofs: []` preserves standing Step-4 proofs on `HEAD`, proves `approved: false` resets them, and restores the valid Step-4 proof.
- **Test unlocked PDD revision, `supersedes`, `withdraw_spec`, and locked immutability.** `ctl` submits unlocked `draft-1`, asserts `pdd_spec_unlocked` blocker hints (`submit_spec`, `supersedes`, `withdraw_spec`), approves and revises `draft-1` in place (`sign_off` resets to `null`), supersedes `draft-1` with `draft-2`, confirms `@builder-1` and `@rev-1` cannot withdraw `draft-2`, withdraws `draft-2` cleanly as `@spec-auth`, and confirms revising/superseding/withdrawing locked `s1` fails closed for both `@spec-auth` and `@coordinator`.
- **Inspect proof artifact.** Read `$EVIDENCE_DIR/02-step4-safety-proofs/step4-signoff-proof.json`; all 17 checks report `"ok": true`.

## Gotchas

- Whole-run approval is bound to the repository root's `HEAD` commit; if `demo-repo` `HEAD` advances after sign-off, the sign-off no longer covers `HEAD`.
- Only independent verifier roles can call `pdd{action:"record_signoff"}`; `@coordinator`, `@builder-1`, and `@scout-1` are rejected by separation-of-duties rules.
- Passing `safety_proofs` clears `safety_proof_required`, but on `Formal` tier other gates (`verification_pack_required`, `formal_verification_required`) still hold `[done]` until Features `03` and `04` pass.
