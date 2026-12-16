import unittest

from jobqueue import CLAIMED, DEAD, DONE, PENDING, JobQueue


class SmokeTests(unittest.TestCase):
    def test_submit_claim_complete(self) -> None:
        q = JobQueue()
        self.assertTrue(q.submit("a", 1))
        self.assertEqual(q.state("a"), PENDING)
        c = q.claim("w1")
        self.assertEqual((c.key, c.payload, c.attempt), ("a", 1, 1))
        self.assertEqual(q.state("a"), CLAIMED)
        self.assertTrue(q.complete(c))
        self.assertEqual(q.state("a"), DONE)
        self.assertIsNone(q.claim("w1"))

    def test_duplicate_submit_is_ignored(self) -> None:
        q = JobQueue()
        self.assertTrue(q.submit("a", 1))
        self.assertFalse(q.submit("a", 2))
        self.assertEqual(q.pending_count(), 1)

    def test_failed_job_is_retried_then_dead(self) -> None:
        q = JobQueue(max_attempts=2)
        q.submit("a", 1)
        self.assertTrue(q.fail(q.claim("w1")))
        self.assertEqual(q.state("a"), PENDING)
        self.assertTrue(q.fail(q.claim("w2")))
        self.assertEqual(q.state("a"), DEAD)
        self.assertEqual(q.attempts("a"), 2)


if __name__ == "__main__":
    unittest.main()
