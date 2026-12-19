"""Hidden acceptance tests for f2. Copied only into the grader's isolated copy."""

import sys
import threading
import unittest

from jobqueue import CLAIMED, DEAD, DONE, PENDING, JobQueue

WORKERS = 8
JOBS = 1500


def _run_workers(target, count: int = WORKERS) -> list:
    """Runs `target(worker_name)` on `count` threads with a tiny switch interval."""
    errors: list = []
    barrier = threading.Barrier(count)

    def body(name: str) -> None:
        try:
            barrier.wait()
            target(name)
        except BaseException as exc:  # noqa: BLE001 - surfaced to the test below
            errors.append(repr(exc))

    old = sys.getswitchinterval()
    sys.setswitchinterval(1e-6)
    try:
        threads = [threading.Thread(target=body, args=(f"w{i}",)) for i in range(count)]
        for t in threads:
            t.start()
        for t in threads:
            t.join(timeout=60)
    finally:
        sys.setswitchinterval(old)
    return errors


class HiddenJobQueueTests(unittest.TestCase):
    def test_submit_is_idempotent_in_every_state(self) -> None:
        q = JobQueue(max_attempts=2)
        self.assertTrue(q.submit("k", 1))
        c = q.claim("a")
        self.assertFalse(q.submit("k", 2))
        self.assertTrue(q.complete(c))
        self.assertFalse(q.submit("k", 3))
        self.assertEqual(q.pending_count(), 0)

    def test_stale_fail_after_reclaim_does_not_duplicate(self) -> None:
        q = JobQueue(max_attempts=3)
        q.submit("k", 1)
        first = q.claim("a")
        self.assertTrue(q.fail(first))
        second = q.claim("b")
        self.assertEqual(second.attempt, 2)
        self.assertFalse(q.fail(first), "a stale claim must not fail the live attempt")
        self.assertEqual(q.state("k"), CLAIMED)
        self.assertEqual(q.pending_count(), 0)
        self.assertIsNone(q.claim("c"))

    def test_repeated_fail_queues_one_retry(self) -> None:
        q = JobQueue(max_attempts=3)
        q.submit("k", 1)
        first = q.claim("a")
        self.assertTrue(q.fail(first))
        self.assertFalse(q.fail(first), "the same attempt cannot fail twice")
        self.assertEqual(q.pending_count(), 1)
        self.assertEqual(q.claim("b").key, "k")
        self.assertIsNone(q.claim("c"))

    def test_stale_complete_does_not_drop_retry(self) -> None:
        q = JobQueue(max_attempts=3)
        q.submit("k", 1)
        first = q.claim("a")
        q.fail(first)
        second = q.claim("b")
        self.assertFalse(q.complete(first), "a stale claim must not complete the retry")
        self.assertEqual(q.state("k"), CLAIMED)
        self.assertTrue(q.complete(second))
        self.assertEqual(q.state("k"), DONE)

    def test_done_or_dead_jobs_ignore_late_reports(self) -> None:
        q = JobQueue(max_attempts=1)
        q.submit("done", 1)
        q.submit("dead", 2)
        done = q.claim("a")
        dead = q.claim("b")
        self.assertTrue(q.complete(done))
        self.assertTrue(q.fail(dead))
        self.assertEqual(q.state("dead"), DEAD)
        self.assertFalse(q.fail(done))
        self.assertFalse(q.complete(dead))
        self.assertEqual((q.state("done"), q.state("dead")), (DONE, DEAD))
        self.assertEqual(q.pending_count(), 0)

    def test_concurrent_claims_hand_out_each_job_once(self) -> None:
        q = JobQueue()
        for i in range(JOBS):
            q.submit(f"j{i}", i)
        claimed: list = []
        lock = threading.Lock()

        def work(name: str) -> None:
            while (c := q.claim(name)) is not None:
                with lock:
                    claimed.append(c.key)
                q.complete(c)

        self.assertEqual(_run_workers(work), [])
        self.assertEqual(sorted(claimed), sorted(f"j{i}" for i in range(JOBS)))
        self.assertTrue(all(q.state(f"j{i}") == DONE for i in range(JOBS)))

    def test_concurrent_retries_finish_every_job_on_attempt_two(self) -> None:
        q = JobQueue(max_attempts=3)
        for i in range(JOBS):
            q.submit(f"j{i}", i)
        claims: list = []
        lock = threading.Lock()

        def work(name: str) -> None:
            while (c := q.claim(name)) is not None:
                with lock:
                    claims.append((c.key, c.attempt))
                (q.fail if c.attempt == 1 else q.complete)(c)

        self.assertEqual(_run_workers(work), [])
        self.assertEqual(len(claims), 2 * JOBS)
        self.assertEqual(len(set(claims)), 2 * JOBS)
        self.assertTrue(all(q.state(f"j{i}") == DONE and q.attempts(f"j{i}") == 2 for i in range(JOBS)))
        self.assertEqual(q.pending_count(), 0)
        self.assertNotIn(PENDING, {q.state(f"j{i}") for i in range(JOBS)})


if __name__ == "__main__":
    unittest.main()
