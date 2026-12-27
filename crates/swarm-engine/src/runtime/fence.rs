use super::{EngineError, RunCtx};
use crate::actions::resources;
use std::sync::{Arc, Mutex};
use swarm_store::execution::Reservation;

struct Owner {
    token: Reservation,
    cleanup_only: bool,
}

// Serialize lease acquisition, rotation and teardown for this runtime only.
// A guard can race startup on the very first snapshot after a restart.
// Synchronous readers see either the previous token or the complete new one.
#[derive(Default)]
pub(crate) struct Fence {
    change: tokio::sync::Mutex<()>,
    owner: Mutex<Option<Owner>>,
}

pub(crate) fn lease(ctx: &Arc<RunCtx>) -> Result<Reservation, EngineError> {
    cached(ctx, false).ok_or_else(|| EngineError::Conflict("missing execution fence".into()))
}

fn cached(ctx: &Arc<RunCtx>, cleanup: bool) -> Option<Reservation> {
    crate::context::lock(&ctx.fence.owner)
        .as_ref()
        .filter(|o| cleanup || !o.cleanup_only)
        .map(|o| o.token.clone())
}

pub(super) async fn attach(ctx: &Arc<RunCtx>, restart: bool) -> Result<(), EngineError> {
    let _change = ctx.fence.change.lock().await;
    if cached(ctx, true).is_some() {
        // An immediate decision read may already have done startup's rotation.
        return lease(ctx).map(|_| ());
    }
    acquire(ctx, restart).await
}

async fn acquire(ctx: &Arc<RunCtx>, restart: bool) -> Result<(), EngineError> {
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
    *crate::context::lock(&ctx.fence.owner) = Some(Owner {
        token,
        cleanup_only,
    });
}

pub(crate) async fn release(ctx: &Arc<RunCtx>) -> Result<(), EngineError> {
    let _change = ctx.fence.change.lock().await;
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
    let _change = ctx.fence.change.lock().await;
    let id = ctx.run_id.clone();
    if let Some(record) = ctx
        .shared
        .hub
        .execution_read(move |r| r.by_run(&id))
        .await?
    {
        if let Some(current) = cached(ctx, true) {
            let next = match resources::validate(ctx, &record.binding).await {
                Ok(extended) => extended,
                // Never let a stale runtime take over another generation.
                Err(_) => resources::renew(ctx, &record.binding, current, true).await?,
            };
            remember(ctx, next, false);
        } else {
            acquire(ctx, true).await?;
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
