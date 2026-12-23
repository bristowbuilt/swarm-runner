use super::{EngineError, RunCtx};
use swarm_store::{StoreError, execution::Reservation};

pub(super) async fn check(ctx: &RunCtx, release: bool) -> Result<(), EngineError> {
    let id = ctx.run_id.clone();
    let hub = &ctx.shared.hub;
    let Some(record) = hub.execution_read(move |r| r.by_run(&id)).await? else {
        return Ok(());
    };
    // Other Admission implementations own their own reservation lifecycle.
    if record.binding.policy["prerequisites"]["lifecycle"] != "hub-mcp-v1" {
        return Ok(());
    }
    let missing = || StoreError::ConstraintViolation("missing execution fence".into());
    let lease = Reservation {
        resource: record.binding.policy["resource"]
            .as_str()
            .ok_or_else(missing)?
            .into(),
        run_id: record.binding.run_id,
        fence: *record
            .state
            .source_offsets
            .get("resource.fence")
            .ok_or_else(missing)?,
        expires_at: i64::MAX,
    };
    hub.execution_write(move |w| {
        if release {
            w.release(&lease)
        } else {
            w.revalidate(&lease, chrono::Utc::now().timestamp_millis())
        }
    })
    .await?;
    Ok(())
}

// A paused run keeps its durable reservation. Check ownership even while no
// scheduler messages arrive, including immediately after a Hub restart.
pub(super) async fn monitor(ctx: std::sync::Arc<RunCtx>) {
    let id = ctx.run_id.clone();
    if matches!(
        ctx.shared.hub.execution_read(move |r| r.by_run(&id)).await,
        Ok(None)
    ) {
        return;
    }
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(15));
    loop {
        tick.tick().await;
        if check(&ctx, false).await.is_err() {
            drop(ctx.tx.send(super::Msg::Failed {
                message: "execution reservation lost".into(),
            }));
            return;
        }
    }
}
