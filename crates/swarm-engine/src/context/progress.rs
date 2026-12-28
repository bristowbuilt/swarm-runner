use super::{DomainEvent, RunCtx, now_utc};

impl RunCtx {
    /// Commit the source first. A failed projection is retried from run.db on read.
    pub(crate) async fn emit(&self, event: DomainEvent) {
        match self.store.append_event(&event, &now_utc()).await {
            Ok(_) => self.refresh_progress().await,
            Err(err) => tracing::warn!(run=%self.run_id,%err,"cannot persist domain event"),
        }
        let _no_subscribers = self.shared.events.send(event);
    }

    pub(crate) async fn refresh_progress(&self) {
        if let Err(err) = crate::manager_read::progress::publish(
            &self.shared.opts.hub_home,
            &self.shared.hub,
            &self.store,
            &self.run_id,
        )
        .await
        {
            tracing::warn!(run=%self.run_id,%err,"execution projection pending reconciliation");
        }
    }
}
