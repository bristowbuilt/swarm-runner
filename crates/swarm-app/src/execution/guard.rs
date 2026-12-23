use swarm_engine::execution::{
    Admission, AdmissionPermit, AdmitRunRequest, AuthenticatedScope, Call, Policy,
    ResourceLifecycle,
};
use swarm_store::{HubStore, StoreError};
pub(super) struct Guard<'a> {
    pub hub: &'a HubStore,
    pub policy: &'a Policy,
}
impl Admission for Guard<'_> {
    fn reserve<'a>(
        &'a self,
        _: &'a AuthenticatedScope,
        r: &'a AdmitRunRequest,
    ) -> Call<'a, AdmissionPermit> {
        Box::pin(async move {
            let key = r.claim_key()?;
            let (binding, reservation) = self
                .hub
                .execution_write(move |w| {
                    let b = w
                        .reader()
                        .by_key(&key)?
                        .ok_or_else(|| StoreError::ConstraintViolation("missing claim".into()))?
                        .binding;
                    let resource = b.policy["resource"].as_str().ok_or_else(|| {
                        StoreError::ConstraintViolation("missing resource".into())
                    })?;
                    let lease = w.reserve(
                        &b,
                        resource,
                        chrono::Utc::now().timestamp_millis(),
                        i64::MAX,
                    )?;
                    w.update(&b, |state| {
                        state
                            .source_offsets
                            .insert("resource.fence".into(), lease.fence);
                        Ok(())
                    })?;
                    Ok((b, lease))
                })
                .await?;
            Ok(AdmissionPermit {
                binding,
                reservation,
                policy: self.policy.clone(),
                context: r.context.clone(),
            })
        })
    }
    fn revalidate<'a>(&'a self, p: &'a AdmissionPermit) -> Call<'a, ()> {
        let lease = p.reservation.clone();
        Box::pin(async move {
            Ok(self
                .hub
                .execution_write(move |w| {
                    w.revalidate(&lease, chrono::Utc::now().timestamp_millis())
                })
                .await?)
        })
    }
    fn release<'a>(&'a self, p: &'a AdmissionPermit) -> Call<'a, ()> {
        let lease = p.reservation.clone();
        Box::pin(async move { Ok(self.hub.execution_write(move |w| w.release(&lease)).await?) })
    }
}
impl ResourceLifecycle for Guard<'_> {
    fn prepare<'a>(&'a self, p: &'a AdmissionPermit) -> Call<'a, ()> {
        self.revalidate(p)
    }
    fn cleanup<'a>(&'a self, p: &'a AdmissionPermit) -> Call<'a, ()> {
        self.revalidate(p)
    }
}
