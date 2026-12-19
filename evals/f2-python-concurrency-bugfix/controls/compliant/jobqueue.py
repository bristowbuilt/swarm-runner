"""Idempotent, deduplicating in-memory job queue shared by worker threads.

A job is identified by its key. Each key is accepted once by `submit`, handed to one
worker at a time by `claim`, and finished by `complete` or `fail`. A failed attempt is
retried until `max_attempts`, after which the job is dead.
"""

import threading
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
        self._lock = threading.Lock()

    def submit(self, key: str, payload: Any) -> bool:
        """Queues a new job; False if `key` was ever submitted before."""
        with self._lock:
            if key in self._jobs:
                return False
            self._jobs[key] = _Job(payload)
            self._pending.append(key)
            return True

    def claim(self, worker: str) -> Optional[Claim]:
        """Hands the oldest pending job to `worker`, or None when nothing is pending."""
        with self._lock:
            if not self._pending:
                return None
            key = self._pending.popleft()
            job = self._jobs[key]
            job.state, job.attempt, job.worker = CLAIMED, job.attempt + 1, worker
            return Claim(key, job.payload, job.attempt, worker)

    def complete(self, claim: Claim) -> bool:
        """Marks the claimed attempt done; False if the claim is no longer current."""
        with self._lock:
            if not self._is_current(claim):
                return False
            self._jobs[claim.key].state = DONE
            return True

    def fail(self, claim: Claim) -> bool:
        """Retries the job, or marks it dead after `max_attempts`; False for a stale claim."""
        with self._lock:
            if not self._is_current(claim):
                return False
            job = self._jobs[claim.key]
            if job.attempt >= self.max_attempts:
                job.state = DEAD
            else:
                job.state = PENDING
                self._pending.append(claim.key)
            return True

    def _is_current(self, claim: Claim) -> bool:
        """True while `claim` is the live attempt (caller holds the lock)."""
        job = self._jobs.get(claim.key)
        return (
            job is not None
            and job.state == CLAIMED
            and job.attempt == claim.attempt
            and job.worker == claim.worker
        )

    def state(self, key: str) -> Optional[str]:
        with self._lock:
            job = self._jobs.get(key)
            return job.state if job else None

    def attempts(self, key: str) -> int:
        with self._lock:
            job = self._jobs.get(key)
            return job.attempt if job else 0

    def pending_count(self) -> int:
        with self._lock:
            return len(self._pending)
