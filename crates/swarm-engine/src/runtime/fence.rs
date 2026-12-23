use super::{EngineError, RunCtx};
use crate::actions::resources;
use std::sync::{Arc, Mutex, Weak};
use swarm_store::execution::Reservation;

static OWNERS: Mutex<Vec<(Weak<RunCtx>, Reservation)>> = Mutex::new(Vec::new());

pub(crate) fn lease(ctx: &Arc<RunCtx>) -> Result<Reservation, EngineError> {
    let current = Arc::downgrade(ctx);
    crate::context::lock(&OWNERS)
        .iter()
        .find_map(|(owner, token)| owner.ptr_eq(&current).then(|| token.clone()))
        .ok_or_else(|| EngineError::Conflict("missing execution fence".into()))
}

pub(super) async fn attach(ctx: &Arc<RunCtx>, restart: bool) -> Result<(), EngineError> {
    let id = ctx.run_id.clone();
    let hub = &ctx.shared.hub;
    let Some(record) = hub.execution_read(move |r| r.by_run(&id)).await? else {
        return Ok(());
    };
    let token = hub
        .scoped_owner(ctx.run_id.clone())
        .await?
        .ok_or_else(|| EngineError::Conflict("missing scoped lease".into()))?;
    let token = if restart {
        resources::renew(ctx, &record.binding, token, true).await?
    } else {
        token
    };
    let mut owners = crate::context::lock(&OWNERS);
    owners.retain(|(o, _)| o.strong_count() > 0);
    owners.push((Arc::downgrade(ctx), token));
    Ok(())
}

pub(super) async fn release(ctx: &Arc<RunCtx>) -> Result<(), EngineError> {
    if let Ok(token) = lease(ctx) {
        ctx.shared.hub.finish_resources(token).await?;
    }
    Ok(())
}

pub(super) async fn resume(ctx: &Arc<RunCtx>) -> Result<(), EngineError> {
    let id = ctx.run_id.clone();
    if let Some(record) = ctx
        .shared
        .hub
        .execution_read(move |r| r.by_run(&id))
        .await?
    {
        resources::validate(ctx, &record.binding).await?;
    }
    Ok(())
}

pub(super) async fn monitor(ctx: Arc<RunCtx>) {
    let Ok(token) = lease(&ctx) else { return };
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(15)).await;
        if ctx.snap().state == super::RunState::Paused
            && ctx
                .shared
                .hub
                .retain_paused_resources(token.clone())
                .await
                .is_err()
        {
            drop(ctx.tx.send(super::Msg::Failed {
                message: "paused execution reservation lost".into(),
            }));
            return;
        }
    }
}
