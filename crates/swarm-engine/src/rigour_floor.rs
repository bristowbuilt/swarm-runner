//! Resolve execution commitments from pinned repository and Hub-local inputs.
use crate::{
    EngineError,
    execution::{C, Policy},
};
use serde::Deserialize;
use std::{collections::BTreeMap, path::Path};
use swarm_core::{
    ids::{CommitSha, RepoId},
    rigour_contract::{
        ApprovalQuery, ApprovalRef, BoundRigourMetadata, FormalProofSpec, TrustedApprovalRecord,
        select_trusted_approval,
    },
    scheduler::RunSnapshot,
    types::Rigour,
};
use swarm_store::execution::Binding;

#[derive(Debug)]
pub struct OrdinaryFloorRequest<'a> {
    pub hub_home: &'a Path,
    pub repo_path: &'a Path,
    pub repo_id: &'a RepoId,
    pub base_sha: &'a CommitSha,
    pub requested: Rigour,
}

#[derive(Debug)]
pub struct ScopedFloorRequest<'a> {
    pub hub_home: &'a Path,
    pub repo_path: &'a Path,
    pub context: &'a C,
    pub policy: &'a Policy,
    pub requested: Rigour,
    pub approval_ref: Option<&'a ApprovalRef>,
    pub design_revision: Option<&'a str>,
}

fn conflict(reason: &str) -> EngineError {
    EngineError::Conflict(reason.into())
}

type Catalog = BTreeMap<ApprovalRef, TrustedApprovalRecord>;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Resources {
    #[serde(default)]
    repos: BTreeMap<String, RepoPolicy>,
    #[serde(default, deserialize_with = "swarm_core::approved_design::unique_map")]
    pub(crate) approvals: Catalog,
    #[serde(default)]
    pub(crate) approved_designs: Option<crate::approved_design::Designs>,
    #[serde(rename = "capacity")]
    _capacity: Option<serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
struct RepoPolicy {
    policy: Policy,
}

// Only project policy fields. Never include credentials in errors or bindings.
#[derive(Deserialize)]
struct Settings {
    enabled: bool,
    repo_id: RepoId,
    policy: Policy,
}

pub(crate) fn resources(home: &Path) -> Result<Resources, EngineError> {
    resources_for(home, None)
}

fn resources_for(home: &Path, binding: Option<&Binding>) -> Result<Resources, EngineError> {
    match std::fs::read(home.join("resources.json")) {
        Ok(bytes) => {
            let inventory = serde_json::from_slice(&bytes)?;
            if let Some(binding) = binding
                && binding.policy["resource"] == "scope"
                && binding.policy.get("approved_design").is_some()
            {
                // The grant includes the owner, file scope, prerequisites and
                // recovery limits. Compare the same bytes used for approvals.
                crate::actions::resources::check_grant(&bytes, binding)?;
            }
            Ok(inventory)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Resources::default()),
        Err(e) => Err(e.into()),
    }
}

pub fn load_trusted_approvals(hub_home: &Path) -> Result<Catalog, EngineError> {
    Ok(resources(hub_home)?.approvals)
}

fn settings(home: &Path, repo: &RepoId) -> Result<Option<Policy>, EngineError> {
    let path = home.join("secrets.json");
    let meta = match path.symlink_metadata() {
        Ok(meta) if meta.is_file() => meta,
        Ok(_) => return Err(conflict("invalid Hub settings file")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let file = std::fs::File::open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let opened = file.metadata()?;
        if opened.ino() != meta.ino()
            || opened.dev() != meta.dev()
            || opened.mode() & 0o077 != 0
            || opened.uid() != home.metadata()?.uid()
        {
            return Err(conflict("untrusted Hub settings permissions"));
        }
    }
    #[cfg(not(unix))]
    let _ = meta;
    let settings: Settings = serde_json::from_reader(std::io::BufReader::new(file))
        .map_err(|_err| conflict("invalid Hub settings"))?;
    Ok((settings.enabled && &settings.repo_id == repo).then_some(settings.policy))
}

fn agree<T: Eq>(a: Option<T>, b: Option<T>) -> Result<Option<T>, EngineError> {
    if a.is_some() && b.is_some() && a != b {
        return Err(conflict("conflicting trusted approval or proof"));
    }
    Ok(a.or(b))
}

enum Approvals<'a> {
    Live(&'a Catalog),
    Parked(&'a BoundRigourMetadata),
}

async fn resolve(
    req: OrdinaryFloorRequest<'_>,
    scope: Option<&ScopedFloorRequest<'_>>,
    policy: Option<&Policy>,
    approvals: Approvals<'_>,
) -> Result<BoundRigourMetadata, EngineError> {
    let repo_floor = swarm_checks::load_repo_config_at_base(req.repo_path, req.base_sha)
        .await?
        .project
        .rigour
        .unwrap_or(Rigour::Tweak);
    let local = settings(req.hub_home, req.repo_id)?;
    let mut version = None;
    let mut minimum = None;
    let mut required = false;
    let mut default = None;
    let mut proof = None;
    for p in policy
        .into_iter()
        .chain(local.as_ref())
        .chain(scope.map(|s| s.policy))
    {
        version = agree(version, Some(p.policy_version.as_str()))?;
        minimum = minimum.max(p.minimum_rigour);
        required |= p.require_approval_ref;
        default = agree(default, p.default_approval_ref.as_ref())?;
        proof = agree(proof, p.formal_proof.as_ref())?;
    }
    let default = default.cloned().map(ApprovalRef::try_from).transpose()?;
    let approvals = match approvals {
        Approvals::Live(catalog) => catalog,
        Approvals::Parked(bound) => {
            // The unavailable design may have raised the pinned floor. Keep
            // that commitment for cleanup only; renewal requires live approval.
            if bound.minimum_rigour < Rigour::effective_floor(repo_floor, minimum, None)
                || bound.design_revision.is_none()
                || proof.is_some() && proof != bound.formal_proof.as_ref()
                || req.requested == Rigour::Formal && bound.formal_proof.is_none()
            {
                return Err(conflict("trusted rigour or approval changed"));
            }
            return Ok(bound.clone());
        }
    };
    let query = ApprovalQuery {
        repo_id: req.repo_id,
        workspace_id: scope.map(|s| s.context.workspace_id.as_str()),
        policy_version: version.unwrap_or_default(),
        base_sha: req.base_sha,
        design_revision: scope.and_then(|s| s.design_revision),
        approval_ref: scope.and_then(|s| s.approval_ref),
        default_approval_ref: default.as_ref(),
        require_approval_ref: required,
    };
    let (selected, design) =
        select_trusted_approval(approvals, &query).map_err(|e| conflict(&e.to_string()))?;
    if let Some(delivery) = selected.and_then(|r| r.delivery_scope.as_ref())
        && (&delivery.base_sha != req.base_sha || delivery.policy_version != query.policy_version)
    {
        return Err(conflict(
            "approval base or policy does not match delivery scope",
        ));
    }
    let minimum_rigour = Rigour::effective_floor(repo_floor, minimum, design);
    if scope.is_some() && design.is_some_and(|d| req.requested < d) {
        // Fail before claiming a new attempt, including inferred replacements.
        return Err(conflict(
            "requested rigour conflicts with the active design",
        ));
    }
    if req.requested < minimum_rigour {
        return Err(EngineError::Preflight(format!(
            "this repository requires rigour '{}' or higher (asked for '{}')",
            minimum_rigour.as_str(),
            req.requested.as_str()
        )));
    }
    let formal_proof = agree(proof, selected.and_then(|r| r.formal_proof.as_ref()))?.cloned();
    if req.requested == Rigour::Formal && selected.is_some() && formal_proof.is_none() {
        return Err(conflict("approval has no formal proof target"));
    }
    // The only implicit Formal target is the repository's pinned check script.
    // Never choose an arbitrary green model from the base tree.
    let formal_proof = formal_proof.or_else(|| {
        (req.requested == Rigour::Formal).then(|| FormalProofSpec::BaseScript {
            script_path: ".swarm/formal/check".into(),
        })
    });
    let bound = BoundRigourMetadata {
        minimum_rigour,
        actual_rigour: req.requested,
        approval_ref: selected.map(|r| r.approval_ref.clone()),
        design_revision: selected.map(|r| r.design_revision.clone()),
        delivery_scope: selected.and_then(|r| r.delivery_scope.clone()),
        supersedes_approval_ref: selected.and_then(|r| r.supersedes_approval_ref.clone()),
        formal_proof,
    };
    bound.validate()?;
    Ok(bound)
}

pub async fn resolve_ordinary_floor(
    req: OrdinaryFloorRequest<'_>,
) -> Result<BoundRigourMetadata, EngineError> {
    let data = resources(req.hub_home)?;
    let policy = data.repos.get(req.repo_id.as_str()).map(|r| &r.policy);
    resolve(req, None, policy, Approvals::Live(&data.approvals)).await
}

pub async fn resolve_scoped_floor(
    req: ScopedFloorRequest<'_>,
) -> Result<BoundRigourMetadata, EngineError> {
    scoped_current(req, None).await
}

/// Use one inventory snapshot for policy, design and approval. A cached
/// binding cannot authorize its own policy after a restart or at delivery.
async fn scoped_current(
    req: ScopedFloorRequest<'_>,
    binding: Option<&Binding>,
) -> Result<BoundRigourMetadata, EngineError> {
    let data = resources_for(req.hub_home, binding)?;
    let policy = data
        .repos
        .get(req.context.repo_id.as_str())
        .map(|r| &r.policy);
    if policy != Some(req.policy) {
        return Err(conflict("approved resource policy changed"));
    }
    if let Some(binding) = binding {
        crate::approved_design::check_catalog(
            &data.approvals,
            data.approved_designs.as_ref(),
            binding,
        )?;
    }
    scoped(req, Approvals::Live(&data.approvals)).await
}

async fn scoped(
    req: ScopedFloorRequest<'_>,
    approvals: Approvals<'_>,
) -> Result<BoundRigourMetadata, EngineError> {
    if req.context.policy_version != req.policy.policy_version {
        return Err(conflict("policy version mismatch"));
    }
    resolve(
        OrdinaryFloorRequest {
            hub_home: req.hub_home,
            repo_path: req.repo_path,
            repo_id: &req.context.repo_id,
            base_sha: &req.context.base_sha,
            requested: req.requested,
        },
        Some(&req),
        None,
        approvals,
    )
    .await
}

pub(crate) async fn revalidate_binding(
    home: &Path,
    repo: &Path,
    binding: &Binding,
    context: &C,
    policy: &Policy,
    inventory: Option<&Catalog>,
) -> Result<BoundRigourMetadata, EngineError> {
    let bound = binding.rigour_binding_or_legacy()?;
    let req = ScopedFloorRequest {
        hub_home: home,
        repo_path: repo,
        context,
        policy,
        requested: bound.actual_rigour,
        approval_ref: bound.approval_ref.as_ref(),
        design_revision: bound.design_revision.as_deref(),
    };
    let mut current = match inventory {
        Some(catalog) => scoped(req, Approvals::Live(catalog)).await?,
        None => scoped_current(req, Some(binding)).await?,
    };
    if binding.policy.get("rigour_binding").is_none() {
        current.minimum_rigour = current.minimum_rigour.max(Rigour::Standard);
    }
    if bound != current {
        return Err(conflict("trusted rigour or approval changed"));
    }
    Ok(bound)
}

pub(crate) async fn revalidate_parked(
    home: &Path,
    repo: &Path,
    binding: &Binding,
    context: &C,
    policy: &Policy,
) -> Result<BoundRigourMetadata, EngineError> {
    let bound = binding.rigour_binding_or_legacy()?;
    if bound.approval_ref.is_none() {
        return revalidate_binding(home, repo, binding, context, policy, Some(&Catalog::new()))
            .await;
    }
    scoped(
        ScopedFloorRequest {
            hub_home: home,
            repo_path: repo,
            context,
            policy,
            requested: bound.actual_rigour,
            approval_ref: bound.approval_ref.as_ref(),
            design_revision: bound.design_revision.as_deref(),
        },
        Approvals::Parked(&bound),
    )
    .await
}

pub(crate) fn check_snapshot(
    snapshot: &RunSnapshot,
    bound: &BoundRigourMetadata,
    legacy: bool,
) -> Result<(), EngineError> {
    let minimum = snapshot
        .minimum_rigour
        .or_else(|| legacy.then_some(Rigour::Standard));
    if snapshot.rigour != bound.actual_rigour
        || minimum != Some(bound.minimum_rigour)
        || snapshot.approval_ref != bound.approval_ref
        || snapshot.formal_proof != bound.formal_proof
        || snapshot.delivery_scope != bound.delivery_scope
    {
        return Err(conflict("snapshot rigour or approval mismatch"));
    }
    Ok(())
}
