use super::{
    Cursor, DomainEvent, EngineError, Event, ExecutionRecord, ExecutionSnapshotReply,
    ExecutionState, GAP, SOURCE, StoreError, conflict, to_value,
};
use swarm_store::{StoredEvent, execution::ExecutionWriter};

pub(super) fn safe(event: &Event) -> bool {
    if event.actor.as_str() == "execution" {
        return matches!(
            event.kind.as_str(),
            "decision_pending"
                | "recovery_claimed"
                | "recovery_applied"
                | "decision_refused"
                | "transient_retry"
                | "reviewer_rotation_reserved"
        );
    }
    event.actor.as_str() == "engine"
        && matches!(
            event.kind.as_str(),
            "progress"
                | "decision_opened"
                | "decision_resolved"
                | "verification"
                | "recovery"
                | "gap"
                | "started"
        )
}

pub(super) struct Batch {
    view: ExecutionSnapshotReply,
    events: Vec<(&'static str, ExecutionState)>,
    high: u64,
    gap: bool,
}

impl Batch {
    pub(super) fn new(
        record: &ExecutionRecord,
        mut view: ExecutionSnapshotReply,
        rows: Vec<StoredEvent>,
        mut offset: u64,
        high: u64,
    ) -> Result<Self, EngineError> {
        let old: Option<ExecutionSnapshotReply> =
            serde_json::from_value(record.state.projection.clone())?;
        if let Some(prev) = &old {
            if prev.run_id != view.run_id {
                return Err(conflict());
            }
            view.cursor = prev.cursor;
        }
        let mut state = old.as_ref().map_or(view.state, |s| s.state);
        let mut events = Vec::new();
        let mut gap = false;
        for row in rows {
            let seq = u64::try_from(row.seq).map_err(|_err| conflict())?;
            gap |= seq != offset + 1;
            offset = seq;
            let (id, kind) = match row.event {
                DomainEvent::RunStateChanged {
                    run_id,
                    state: next,
                } => {
                    state = serde_json::from_value(to_value(next)?)?;
                    (run_id, "progress")
                }
                DomainEvent::DecisionOpened { run_id, .. } => (run_id, "decision_opened"),
                DomainEvent::DecisionResolved { run_id, .. } => (run_id, "decision_resolved"),
                DomainEvent::StepRerunRequested { run_id, .. }
                | DomainEvent::ModelReassigned { run_id, .. } => (run_id, "recovery"),
                DomainEvent::RunCompleted { run_id, .. }
                | DomainEvent::CouncilReduced { run_id, .. } => (run_id, "verification"),
                DomainEvent::RunError { run_id, .. }
                | DomainEvent::MemberUpdated { run_id, .. }
                | DomainEvent::TicketStateChanged { run_id, .. }
                | DomainEvent::UsageRecorded { run_id, .. } => (run_id, "progress"),
            };
            if id != view.run_id {
                return Err(conflict());
            }
            events.push((kind, state));
        }
        gap |= offset != high;
        if gap {
            events.push(("gap", view.state));
        }
        // Completion can establish delivery even if the proof set did not change.
        let delivered = view.receipt.as_ref().is_some_and(|r| {
            view.verified_delivery(&r.base_sha, &r.result_sha)
                && !old
                    .as_ref()
                    .is_some_and(|prev| prev.verified_delivery(&r.base_sha, &r.result_sha))
        });
        if delivered || old.as_ref().and_then(|s| s.receipt.as_ref()) != view.receipt.as_ref() {
            events.push(("verification", view.state));
        } else if state != view.state || (events.is_empty() && old.as_ref() != Some(&view)) {
            events.push(("progress", view.state));
        }
        Ok(Self {
            view,
            events,
            high,
            gap,
        })
    }

    pub(super) fn commit(
        mut self,
        w: &ExecutionWriter<'_>,
        record: &ExecutionRecord,
    ) -> Result<Option<ExecutionSnapshotReply>, StoreError> {
        let b = &record.binding;
        if w.reader().checked(b)? != record.state {
            return Ok(None);
        }
        let invalid = || StoreError::ConstraintViolation("invalid execution journal".into());
        let mut n = w.reader().head(b)?;
        if n > self.view.cursor.get() {
            return Err(invalid());
        }
        // A lost suffix must never cause reuse of an issued cursor. Replace
        // missing positions with barriers, which always force a resnapshot.
        let lost = self.view.cursor.get() - n;
        self.gap |= lost > 0;
        if lost == 0 && self.events.is_empty() {
            return Ok(Some(self.view));
        }
        let barriers = (0..lost).map(|_| ("gap", self.view.state));
        for (kind, state) in barriers.chain(self.events) {
            n += 1;
            self.view.cursor = Cursor::try_from(n).map_err(|_err| invalid())?;
            let event = Event {
                cursor: self.view.cursor,
                event_id: format!("execution.{}.{}", b.run_id, n)
                    .try_into()
                    .map_err(|_err| invalid())?,
                run_id: b.run_id.clone(),
                correlation_id: serde_json::from_value(b.identity["correlation_id"].clone())
                    .map_err(|_err| invalid())?,
                kind: kind.to_owned().try_into().map_err(|_err| invalid())?,
                state,
                actor: "engine".to_owned().try_into().map_err(|_err| invalid())?,
            };
            if w.append(b, &to_value(event).map_err(|_err| invalid())?)? != n {
                return Err(invalid());
            }
        }
        w.update(b, |stored| {
            stored.source_offsets.insert(SOURCE.into(), self.high);
            if self.gap {
                stored.source_offsets.insert(GAP.into(), n);
            }
            stored.pending.retain(|_, guard| {
                serde_json::from_value(guard["pending"].clone())
                    .is_ok_and(|p| self.view.decisions.iter().any(|d| d.identity() == p))
            });
            stored.projection = to_value(&self.view).map_err(|_err| invalid())?;
            Ok(())
        })?;
        Ok(Some(self.view))
    }
}
