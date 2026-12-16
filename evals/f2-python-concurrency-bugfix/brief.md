# Ticket: fix lost and duplicated jobs in `jobqueue.py`

`JobQueue` in `jobqueue.py` is shared by several worker threads. In production we see two
symptoms under load:

- the same job key is worked on by two workers at once, or shows up twice in the queue;
- a retried job is sometimes marked done by the worker whose earlier attempt failed, so the
  retry's own result is dropped, and some jobs are never run at all.

Fix the queue so that, with any number of threads calling it at once:

1. `submit` accepts each key exactly once, whatever state the job is in.
2. `claim` hands each pending attempt to exactly one worker; no job is skipped.
3. `complete(claim)` and `fail(claim)` act only on the job's current attempt. A claim from an
   earlier attempt, or one already reported, returns `False` and changes nothing.
4. `fail` on the current attempt queues exactly one retry, or marks the job `dead` once
   `max_attempts` attempts have failed.

Keep the public API (`Claim`, `JobQueue`, the state constants and every method signature) and
the standard-library-only rule. The existing tests in `tests/` must keep passing; add tests
that reproduce both symptoms.
