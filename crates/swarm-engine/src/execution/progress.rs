//! Projection, source watermark and event commit as one writer transaction.
use super::{
    C, Call, Cursor, Event, ExecutionEventsReply, ExecutionEventsRequest, ExecutionSnapshotReply,
    Progress,
};
use crate::EngineError;
use swarm_store::{HubStore, StoreError, execution::Binding};

fn check(binding: &Binding, run: &swarm_core::ids::RunId, context: &C) -> Result<(), EngineError> {
    if &binding.run_id != run || binding.identity != serde_json::to_value(context)? {
        return Err(EngineError::Conflict("execution context mismatch".into()));
    }
    Ok(())
}

impl Progress for HubStore {
    fn write<'a>(
        &'a self,
        binding: &'a Binding,
        source: &'a str,
        offset: u64,
        event: Event,
        projection: ExecutionSnapshotReply,
    ) -> Call<'a, ()> {
        Box::pin(async move {
            let context: C = serde_json::from_value(binding.identity.clone())?;
            if binding.run_id != projection.run_id {
                return Err(EngineError::Conflict("projection run mismatch".into()));
            }
            if event.run_id != projection.run_id
                || event.correlation_id != context.correlation_id
                || event.state != projection.state
            {
                return Err(EngineError::Conflict("inconsistent execution event".into()));
            }
            let binding = binding.clone();
            let source = source.to_owned();
            let mut projection = projection;
            let mut event = event;
            self.execution_write(move |writer| {
                let state = writer.reader().checked(&binding)?;
                if state
                    .source_offsets
                    .get(&source)
                    .is_some_and(|n| offset <= *n)
                {
                    return Ok(());
                }
                let next = writer.reader().head(&binding)? + 1;
                let cursor = Cursor::try_from(next)
                    .map_err(|msg| StoreError::ConstraintViolation(msg.into()))?;
                event.cursor = cursor;
                projection.cursor = cursor;
                let encode =
                    |err: serde_json::Error| StoreError::ConstraintViolation(err.to_string());
                writer.append(&binding, &serde_json::to_value(event).map_err(encode)?)?;
                writer.update(&binding, |state| {
                    state.source_offsets.insert(source, offset);
                    state.projection = serde_json::to_value(projection).map_err(encode)?;
                    Ok(())
                })
            })
            .await?;
            Ok(())
        })
    }

    fn read<'a>(
        &'a self,
        binding: &'a Binding,
        page: &'a ExecutionEventsRequest,
    ) -> Call<'a, ExecutionEventsReply> {
        Box::pin(async move {
            check(binding, &page.run_id, &page.context)?;
            let binding = binding.clone();
            let after = page.after_cursor;
            let limit = page.limit;
            let rows = self
                .execution_read(move |reader| reader.replay(&binding, after.get(), limit.get()))
                .await?;
            let mut events = Vec::with_capacity(rows.len());
            let mut next_cursor = after;
            let mut gap = false;
            for row in rows {
                let event: Event = serde_json::from_value(row.event)?;
                if event.cursor.get() != row.seq
                    || event.run_id != page.run_id
                    || event.correlation_id != page.context.correlation_id
                {
                    return Err(EngineError::Conflict("inconsistent replay cursor".into()));
                }
                gap |= row.seq != next_cursor.get() + 1;
                next_cursor = event.cursor;
                events.push(event);
            }
            Ok(ExecutionEventsReply {
                events,
                next_cursor,
                gap,
            })
        })
    }
}
