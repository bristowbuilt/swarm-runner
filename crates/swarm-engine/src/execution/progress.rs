//! Projection, source watermark and event commit as one writer transaction.
use super::{C, Call, Cursor, Event, EventsReply, EventsRequest, Progress, StatusReply};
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
        projection: StatusReply,
    ) -> Call<'a, ()> {
        Box::pin(async move {
            check(binding, &projection.run_id, &projection.context)?;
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

    fn read<'a>(&'a self, binding: &'a Binding, page: &'a EventsRequest) -> Call<'a, EventsReply> {
        Box::pin(async move {
            check(binding, &page.run_id, &page.context)?;
            let binding = binding.clone();
            let after = page.cursor;
            let limit = page.limit;
            let rows = self
                .execution_read(move |reader| reader.replay(&binding, after.get(), limit.get()))
                .await?;
            let mut events = Vec::with_capacity(rows.len());
            let mut next_cursor = after;
            for row in rows {
                let event: Event = serde_json::from_value(row.event)?;
                if event.cursor.get() != row.seq {
                    return Err(EngineError::Conflict("inconsistent replay cursor".into()));
                }
                next_cursor = event.cursor;
                events.push(event);
            }
            Ok(EventsReply {
                run_id: page.run_id.clone(),
                events,
                next_cursor,
            })
        })
    }
}
