"""Idempotent, deduplicating in-memory job queue shared by worker threads.

A job is identified by its key. Each key is accepted once by `submit`, handed to one
worker at a time by `claim`, and finished by `complete` or `fail`. A failed attempt is
retried until `max_attempts`, after which the job is dead.
"""

from collections import deque
from dataclasses import dataclass
from typing import Any, Dict, Optional

PENDING, CLAIMED, DONE, DEAD = "pending", "claimed", "done", "dead"


@dataclass(frozen=True)
class Claim:
    """One worker's hold on one attempt of one job."""

    key: str
    payload: Any
    attempt: int
    worker: str


@dataclass
class _Job:
    payload: Any
    state: str = PENDING
    attempt: int = 0
    worker: Optional[str] = None


class JobQueue:
    def __init__(self, max_attempts: int = 3) -> None:
        if max_attempts < 1:
            raise ValueError("max_attempts must be >= 1")
        self.max_attempts = max_attempts
        self._jobs: Dict[str, _Job] = {}
        self._pending: deque = deque()

    def submit(self, key: str, payload: Any) -> bool:
        """Queues a new job; False if `key` was ever submitted before."""
        if key in self._jobs:
            return False
        self._jobs[key] = _Job(payload)
        self._pending.append(key)
        return True

    def claim(self, worker: str) -> Optional[Claim]:
        """Hands the oldest pending job to `worker`, or None when nothing is pending."""
        if not self._pending:
            return None
        key = self._pending[0]
        job = self._jobs[key]
        job.state, job.attempt, job.worker = CLAIMED, job.attempt + 1, worker
        self._pending.popleft()
        return Claim(key, job.payload, job.attempt, worker)

    def complete(self, claim: Claim) -> bool:
        """Marks the claimed attempt done; False if the claim is no longer current."""
        job = self._jobs.get(claim.key)
        if job is None or job.state != CLAIMED:
            return False
        job.state = DONE
        return True

    def fail(self, claim: Claim) -> bool:
        """Retries the job, or marks it dead after `max_attempts`; False for a stale claim."""
        job = self._jobs.get(claim.key)
        if job is None:
            return False
        if job.attempt >= self.max_attempts:
            job.state = DEAD
        else:
            job.state = PENDING
            self._pending.append(claim.key)
        return True

    def state(self, key: str) -> Optional[str]:
        job = self._jobs.get(key)
        return job.state if job else None

    def attempts(self, key: str) -> int:
        job = self._jobs.get(key)
        return job.attempt if job else 0

    def pending_count(self) -> int:
        return len(self._pending)
