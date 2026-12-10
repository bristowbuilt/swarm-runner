# Craft Playbook: Blast Radius

Listing direct callers from `grep` is not blast-radius review—any tool does that in a second. Find what a change can break elsewhere, beyond the diff, and prove the load-bearing safety fact by running real code.

## Look where `grep` stops
- **Serialized contracts**: JSON/wire payloads, schema versions, enum tags, optional/default fields, and consumers three hops downstream.
- **Persistence & migrations**: DB columns, on-disk file formats, cold-restart recovery, and backward compatibility with existing state.
- **Lifecycle & concurrency**: teardown/unmount order, background tasks, lock/merge ordering, retries, and races between layers.
- **Cross-language & dependency edges**: another language reading the same bytes, feature flags, and the actual pinned source of libraries you call.

## The proof ladder
A convincing writeup reads the same whether it is true or false. Identify the one or two load-bearing safety facts the change depends on, climb as far down this ladder as is cheap, and state where you stopped:

1. **Assertion**: you said so. Worthless on its own.
2. **Citation**: a real `file:line` in this repo or the pinned dependency.
3. **Trace**: a step-by-step walk showing the bad case cannot reach.
4. **Execution (`proof_step: 4`)**: a test or command that runs the real code and fails loud if your safety fact is wrong.
5. **Live repro**: reproduced against the running app.

## Reporting and sign-off
- Every `standard` and `formal` run (including single-ticket runs) requires at least one executed **Step-4** blast-radius proof (`proof_step: 4`, `exit_code: 0`) on merged `HEAD`. Record structured proofs via `verify{action:"record_blast_radius", proofs:[{..., proof_step:4, exit_code:0}]}` (and/or attach `safety_proofs` on `verify{action:"record_signoff", whole_run:true, ...}`). Check open obligations with `verify{action:"status"}`. If you cannot prove a fact, mark it unproven—never bluff.
- Separate **confirmed risks** (`file:line`, trigger, likelihood, cost, repro) from **cleared checks** (what you verified and why it holds).
