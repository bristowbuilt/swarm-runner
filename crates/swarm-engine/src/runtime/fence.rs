use super::{EngineError, RunCtx};
use crate::actions::resources;
use std::sync::{Arc, Mutex, Weak};
use swarm_store::execution::Reservation;

struct Owner {
    ctx: Weak<RunCtx>,
    token: Reservation,
    cleanup_only: bool,
}

static OWNERS: Mutex<Vec<Owner>> = Mutex::new(Vec::new());

pub(crate) fn lease(ctx: &Arc<RunCtx>) -> Result<Reservation, EngineError> {
    cached(ctx, false).ok_or_else(|| EngineError::Conflict("missing execution fence".into()))
}

fn cached(ctx: &Arc<RunCtx>, cleanup: bool) -> Option<Reservation> {
    let current = Arc::downgrade(ctx);
    crate::context::lock(&OWNERS)
        .iter()
        .find(|o| o.ctx.ptr_eq(&current) && (cleanup || !o.cleanup_only))
        .map(|o| o.token.clone())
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
        match resources::renew(ctx, &record.binding, token.clone(), true).await {
            Ok(next) => next,
            Err(err) => {
                // A parked run may be cancelled before inventory recovers.
                // Preserve its startup fence without granting dispatch.
                remember(ctx, token, true);
                return Err(err);
            }
        }
    } else {
        token
    };
    remember(ctx, token, false);
    Ok(())
}

fn remember(ctx: &Arc<RunCtx>, token: Reservation, cleanup_only: bool) {
    let ctx = Arc::downgrade(ctx);
    let mut owners = crate::context::lock(&OWNERS);
    owners.retain(|o| o.ctx.strong_count() > 0 && !o.ctx.ptr_eq(&ctx));
    owners.push(Owner {
        ctx,
        token,
        cleanup_only,
    });
}

pub(crate) async fn release(ctx: &Arc<RunCtx>) -> Result<(), EngineError> {
    let hub = &ctx.shared.hub;
    // Startup may have failed before reading the owner. Only reconcile at
    // terminal teardown under hub.lock. Never replace a known stale fence.
    let token = match cached(ctx, true) {
        Some(token) => Some(token),
        None if ctx.snap().state.is_terminal() => hub.scoped_owner(ctx.run_id.clone()).await?,
        None => None,
    };
    if let Some(token) = token {
        hub.finish_resources(token).await?;
    }
    Ok(())
}

pub(crate) async fn resume(ctx: &Arc<RunCtx>) -> Result<(), EngineError> {
    let id = ctx.run_id.clone();
    if let Some(record) = ctx
        .shared
        .hub
        .execution_read(move |r| r.by_run(&id))
        .await?
    {
        if let Some(current) = cached(ctx, true) {
            if resources::validate(ctx, &record.binding).await.is_ok() {
                return Ok(());
            }
            // Never let a stale runtime take over another generation.
            let next = resources::renew(ctx, &record.binding, current.clone(), true).await?;
            let mut owners = crate::context::lock(&OWNERS);
            let owner = owners
                .iter_mut()
                .find(|o| o.ctx.ptr_eq(&Arc::downgrade(ctx)) && o.token == current)
                .ok_or_else(|| EngineError::Conflict("stale execution fence".into()))?;
            owner.token = next;
            owner.cleanup_only = false;
        } else {
            attach(ctx, true).await?;
        }
    }
    Ok(())
}

pub(super) async fn monitor(ctx: Arc<RunCtx>) {
    let mut reported = None;
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(15)).await;
        heartbeat(&ctx, &mut reported).await;
    }
}

pub(crate) async fn heartbeat(ctx: &Arc<RunCtx>, reported: &mut Option<u64>) {
    if let Ok(token) = lease(ctx)
        && ctx.snap().state == super::RunState::Paused
        && ctx
            .shared
            .hub
            .retain_paused_resources(token.clone())
            .await
            .is_err()
        && *reported != Some(token.fence)
    {
        *reported = Some(token.fence);
        // The run is already parked. A second halt card would mask
        // its pending decision. Resume must reconcile before dispatch.
        tracing::warn!(run = %ctx.run_id, "paused execution reservation lost");
    }
}
