//! Trusted Hub-local resources.json contains global capacities and per-repo
//! demands. No path, capacity or proof is accepted from a tool request.
mod evidence;
use crate::{
    EngineError, EngineManager,
    context::RunCtx,
    execution::{AdmissionPermit, C, Call, Policy, ResourceLifecycle},
};
use fs4::fs_std::FileExt as _;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::File,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
};
use swarm_core::rigour_contract::{ApprovalRef, TrustedApprovalRecord};
use swarm_store::{
    HubStore, StoreError,
    execution::{Binding, Reservation},
};

fn held(reason: &str) -> EngineError {
    EngineError::Conflict(format!("held: {reason}"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Inventory {
    #[serde(default, deserialize_with = "swarm_core::approved_design::unique_map")]
    approvals: BTreeMap<String, TrustedApprovalRecord>,
    #[serde(default)]
    approved_designs: Option<crate::approved_design::Designs>,
    capacity: Slots,
    repos: BTreeMap<String, Bundle>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Slots {
    xcode: u32,
    simulator: u32,
    provider: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Bundle {
    policy: Policy,
    paths: Vec<PathBuf>,
    slots: Slots,
    max_cost_usd: f64,
    mount: PathBuf,
    mount_identity: (u64, u64),
    large_build: bool,
    build_lock: Option<PathBuf>,
    prerequisites: Vec<evidence::Proof>,
    recovery: Option<serde_json::Value>,
}

impl Bundle {
    fn check(&self, capacity: &Slots, others: Vec<String>) -> Result<(), StoreError> {
        let deny = || StoreError::ResourceBusy;
        let mut remaining = [capacity.xcode, capacity.simulator, capacity.provider];
        let mut concurrent = 1;
        for raw in others {
            let other: Self = serde_json::from_str(&raw).map_err(|_err| {
                StoreError::ConstraintViolation("invalid occupied resource".into())
            })?;
            if self.paths.iter().any(|a| {
                other
                    .paths
                    .iter()
                    .any(|b| a.starts_with(b) || b.starts_with(a))
            }) || self.build_lock.is_some() && self.build_lock == other.build_lock
            {
                return Err(deny());
            }
            for (free, used) in remaining.iter_mut().zip(other.slots.values()) {
                *free = free.saturating_sub(used);
            }
            if self.policy == other.policy {
                concurrent += 1;
            }
        }
        if concurrent > self.policy.max_concurrent.get()
            || remaining
                .into_iter()
                .zip(self.slots.values())
                .any(|(free, want)| want > free)
        {
            return Err(deny());
        }
        Ok(())
    }
    fn preflight(
        &mut self,
        root: &Path,
        free: impl FnOnce(&Path) -> std::io::Result<u64>,
    ) -> Result<(), EngineError> {
        if self.paths.is_empty()
            || self.slots.provider == 0
            || self.max_cost_usd <= 0.
            || !self.mount.is_absolute()
            || !self.mount.is_dir()
        {
            return Err(held("unknown resources"));
        }
        self.mount = self.mount.canonicalize()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            let meta = self.mount.metadata()?;
            if self.mount_identity != (meta.dev(), meta.ino()) {
                return Err(held("mount identity"));
            }
        }
        for path in &mut self.paths {
            *path = root.join(&path).canonicalize()?;
        }
        if let Some(lock) = &mut self.build_lock {
            *lock = root.join(&lock).canonicalize()?;
        }
        if self.large_build && (self.build_lock.is_none() || free(&self.mount)? < 50_000_000_000) {
            return Err(EngineError::ResourceWait("build disk or lock"));
        }
        Ok(())
    }
}
impl Slots {
    fn values(&self) -> [u32; 3] {
        [self.xcode, self.simulator, self.provider]
    }
}

type BuildLock = Option<Arc<File>>;
fn build_lock(path: Option<&Path>, binding: &Binding) -> Result<BuildLock, EngineError> {
    static LOCKS: Mutex<Vec<(PathBuf, String, Weak<File>)>> = Mutex::new(Vec::new());
    let Some(path) = path else { return Ok(None) };
    let mut locks = crate::context::lock(&LOCKS);
    locks.retain(|(_, _, file)| file.strong_count() > 0);
    if let Some(file) = locks.iter().find_map(|(p, id, file)| {
        (p == path && id == binding.run_id.as_str())
            .then(|| file.upgrade())
            .flatten()
    }) {
        return Ok(Some(file));
    }
    let file = Arc::new(File::options().read(true).write(true).open(path)?);
    if !file.try_lock_exclusive()? {
        return Err(EngineError::ResourceWait("build lock"));
    }
    locks.push((
        path.into(),
        binding.run_id.to_string(),
        Arc::downgrade(&file),
    ));
    Ok(Some(file))
}

pub(crate) fn context(binding: &Binding) -> Result<C, EngineError> {
    let value = binding.identity.get("context").unwrap_or(&binding.identity);
    Ok(serde_json::from_value(value.clone())?)
}

pub(crate) fn check_grant(bytes: &[u8], binding: &Binding) -> Result<(), EngineError> {
    let repo = context(binding)?.repo_id;
    let raw: serde_json::Value = serde_json::from_slice(bytes)?;
    if raw["repos"][repo.as_str()] != binding.policy["prerequisites"] {
        return Err(held("approved resources changed"));
    }
    Ok(())
}

async fn guard(
    hub: &HubStore,
    home: &Path,
    binding: &Binding,
    old: Option<Reservation>,
    reconcile: bool,
) -> Result<(Reservation, BuildLock), EngineError> {
    let c = context(binding)?;
    let repos = hub.list_repos().await?;
    let root = PathBuf::from(
        &repos
            .iter()
            .find(|r| r.id == c.repo_id)
            .ok_or_else(|| held("repository"))?
            .path,
    );
    let bytes = std::fs::read(home.join("resources.json"))?;
    let mut inventory: Inventory = serde_json::from_slice(&bytes)?;
    if binding.policy["resource"] == "scope" {
        check_grant(&bytes, binding)?;
        if swarm_git::tree::rev_parse_head(&root).await? != c.base_sha {
            return Err(EngineError::ResourceWait("approved checkout head changed"));
        }
    }
    let mut bundle = inventory
        .repos
        .remove(c.repo_id.as_str())
        .ok_or_else(|| held("inventory"))?;
    if bundle.policy.policy_version != c.policy_version
        || serde_json::to_value(&bundle.policy)?
            != *binding.policy.get("policy").unwrap_or(&binding.policy)
    {
        return Err(held("policy"));
    }
    crate::approved_design::check_catalog(
        &inventory.approvals,
        inventory.approved_designs.as_ref(),
        binding,
    )?;
    let bound = if binding.policy["resource"] == "scope"
        || binding.policy.get("rigour_binding").is_some()
        || !inventory.approvals.is_empty()
    {
        let catalog = inventory
            .approvals
            .into_iter()
            .map(|(key, record)| Ok((ApprovalRef::try_from(key)?, record)))
            .collect::<Result<BTreeMap<_, _>, EngineError>>()?;
        crate::rigour_floor::revalidate_binding(
            home,
            &root,
            binding,
            &c,
            &bundle.policy,
            Some(&catalog),
        )
        .await?
    } else {
        binding.rigour_binding_or_legacy()?
    };
    if let Some(run) = hub.get_run(&binding.run_id).await? {
        let cost = run.total_cost_usd.unwrap_or_default();
        if run.rigour != bound.actual_rigour
            || run.repo_id != c.repo_id
            || run.base_sha != c.base_sha
            || run.unreported_cost_turns > 0
            || !cost.is_finite()
            || cost >= bundle.max_cost_usd
            || run.max_cost_usd.is_some_and(|cap| cost >= cap)
            || run.max_turns_per_worker == 0
            || matches!(
                run.state,
                swarm_core::scheduler::RunState::Completed
                    | swarm_core::scheduler::RunState::Cancelled
            )
            || run.finished_at_utc.is_some()
        {
            return Err(held("run budget or binding"));
        }
    }
    let bundle = tokio::task::spawn_blocking(move || {
        bundle.preflight(&root, |p| fs4::available_space(p))?;
        for proof in &bundle.prerequisites {
            proof.verify(&repos, &root, &c.base_sha)?;
        }
        Ok::<_, EngineError>(bundle)
    })
    .await
    .map_err(|_err| held("probe failed"))??;
    let lock = build_lock(bundle.build_lock.as_deref(), binding)?;
    let lease = hub
        .guard_resources(
            binding.clone(),
            old,
            reconcile,
            serde_json::to_string(&bundle)?,
            move |others| bundle.check(&inventory.capacity, others),
        )
        .await?;
    Ok((lease, lock))
}

impl EngineManager {
    /// Admission calls after claiming a binding with C as identity (or identity.context).
    pub async fn reserve_resources(&self, binding: &Binding) -> Result<Reservation, EngineError> {
        Ok(guard(
            &self.shared.hub,
            &self.shared.opts.hub_home,
            binding,
            None,
            false,
        )
        .await?
        .0)
    }
}

impl ResourceLifecycle for EngineManager {
    fn prepare<'a>(&'a self, p: &'a AdmissionPermit) -> Call<'a, ()> {
        Box::pin(async move {
            if context(&p.binding)? != p.context
                || serde_json::to_value(&p.policy)?
                    != *p.binding.policy.get("policy").unwrap_or(&p.binding.policy)
            {
                return Err(held("binding"));
            }
            guard(
                &self.shared.hub,
                &self.shared.opts.hub_home,
                &p.binding,
                Some(p.reservation.clone()),
                false,
            )
            .await?;
            Ok(())
        })
    }
    fn cleanup<'a>(&'a self, p: &'a AdmissionPermit) -> Call<'a, ()> {
        Box::pin(async move {
            let runs = self.runs.lock().await;
            if runs
                .get(&p.binding.run_id)
                .is_some_and(|r| !r.task.is_finished())
            {
                return Err(held("runtime still present"));
            }
            if p.reservation.run_id != p.binding.run_id {
                return Err(held("binding"));
            }
            let hub = &self.shared.hub;
            if hub.admission_run(&p.binding).await?.is_none() {
                if hub.scoped_owner(p.binding.run_id.clone()).await?.is_some() {
                    hub.abandon_resources(p.reservation.clone()).await?;
                }
            } else {
                hub.finish_resources(p.reservation.clone()).await?;
            }
            Ok(())
        })
    }
}

pub(crate) async fn renew(
    ctx: &RunCtx,
    b: &Binding,
    lease: Reservation,
    restart: bool,
) -> Result<Reservation, EngineError> {
    crate::rigour_floor::check_snapshot(
        &ctx.snap(),
        &b.rigour_binding_or_legacy()?,
        b.policy.get("rigour_binding").is_none(),
    )?;
    crate::approved_design::check_snapshot(&ctx.snap(), Some(b))?;
    Ok(guard(
        &ctx.shared.hub,
        &ctx.shared.opts.hub_home,
        b,
        Some(lease),
        restart,
    )
    .await?
    .0)
}

pub(crate) async fn validate(ctx: &Arc<RunCtx>, b: &Binding) -> Result<Reservation, EngineError> {
    renew(ctx, b, crate::runtime::fence::lease(ctx)?, false).await
}

pub(super) async fn dispatch(
    ctx: &Arc<RunCtx>,
    work: impl Future<Output = Result<(), EngineError>>,
) -> Result<(), EngineError> {
    let hub = &ctx.shared.hub;
    let id = ctx.run_id.clone();
    let Some(record) = hub.execution_read(move |r| r.by_run(&id)).await? else {
        return work.await;
    };
    let binding = record.binding;
    let c = context(&binding)?;
    if c.repo_id != ctx.repo_id || c.base_sha != ctx.base_sha {
        return Err(held("runtime identity"));
    }
    let bound = binding.rigour_binding_or_legacy()?;
    let legacy = binding.policy.get("rigour_binding").is_none();
    let lease = crate::runtime::fence::lease(ctx)?;
    let mut active_lock = None;
    tokio::pin!(work);
    loop {
        let snap = ctx.snap();
        crate::rigour_floor::check_snapshot(&snap, &bound, legacy)?;
        crate::approved_design::check_snapshot(&snap, Some(&binding))?;
        let cost = snap.usage.cost_usd.unwrap_or_default();
        if snap.peak_member_turns >= snap.budget.max_turns_per_worker
            || !cost.is_finite()
            || snap.budget.max_cost_usd.is_some_and(|cap| cost >= cap)
        {
            return Err(held("budget"));
        }
        let (_token, build) = guard(
            hub,
            &ctx.shared.opts.hub_home,
            &binding,
            Some(lease.clone()),
            false,
        )
        .await?;
        active_lock.get_or_insert(build);
        tokio::select! {
            result=&mut work=>return result,
            ()=tokio::time::sleep(std::time::Duration::from_secs(15))=>{}
        }
    }
}

#[cfg(test)]
mod tests;
