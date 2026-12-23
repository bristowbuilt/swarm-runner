use swarm_engine::{
    EngineManager,
    execution::{
        Admission, AdmissionPermit, AdmitRunRequest, AuthenticatedScope, Call, Policy,
        ResourceLifecycle,
    },
};
use swarm_store::StoreError;
pub(super) struct Guard<'a> {
    pub engine: &'a EngineManager,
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
            let binding = self
                .engine
                .hub()
                .execution_read(move |reader| reader.by_key(&key))
                .await?
                .ok_or_else(|| StoreError::ConstraintViolation("missing claim".into()))?
                .binding;
            let reservation = self.engine.reserve_resources(&binding).await?;
            Ok(AdmissionPermit {
                binding,
                reservation,
                policy: self.policy.clone(),
                context: r.context.clone(),
            })
        })
    }
    fn revalidate<'a>(&'a self, p: &'a AdmissionPermit) -> Call<'a, ()> {
        self.engine.prepare(p)
    }
    fn release<'a>(&'a self, p: &'a AdmissionPermit) -> Call<'a, ()> {
        self.engine.cleanup(p)
    }
}
