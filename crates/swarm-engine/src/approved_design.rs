//! Owner-provisioned approved designs: from `resources.json` to claims, runs and prompts.
//!
//! `approved_designs` maps an approval ref to the source, proposal and optional operation dependencies.
//! The entry is trusted only together with the approval record of the same key; no request can supply either.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use swarm_core::approved_design::{
    ApprovedDesign, ApprovedSource, AstraDesign, MAX_APPROVED_DESIGN_BYTES, OperationDependencies,
    read_dependencies, unique_map,
};
use swarm_core::controls::Actor;
use swarm_core::ids::{CommitSha, RepoId, TicketId};
use swarm_core::rigour_contract::{ApprovalRef, BoundRigourMetadata, FormalProofSpec};
use swarm_core::scheduler::RunSnapshot;
use swarm_core::ticket::upstream_tickets;
use swarm_core::types::{RoleId, VerifierLens};
use swarm_store::execution::Binding;

use crate::context::Shared;
use crate::error::EngineError;
use crate::execution::AdmissionPermit;
use crate::launch::LaunchRequest;
use crate::prompt_slicing::CoordinatorStage;
use crate::rigour_floor;
use crate::supervisor::TurnSpec;

/// Raw entries by approval ref. An entry is parsed only when it is needed, so a broken entry holds
/// its own approval and unbound claims in the same repository, but no other approved work.
#[derive(Debug, Default, Deserialize)]
#[serde(transparent)]
pub(crate) struct Designs(
    #[serde(deserialize_with = "unique_map")] BTreeMap<ApprovalRef, Box<RawValue>>,
);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    source: ApprovedSource,
    design: AstraDesign,
    #[serde(default, deserialize_with = "read_dependencies")]
    operation_dependencies: Option<OperationDependencies>,
}

fn conflict(reason: impl std::fmt::Display) -> EngineError {
    EngineError::Conflict(format!("approved design: {reason}"))
}

impl Designs {
    fn decode(
        &self,
        key: &ApprovalRef,
        revision: &str,
    ) -> Result<Option<ApprovedDesign>, EngineError> {
        let Some(raw) = self.0.get(key) else {
            return Ok(None);
        };
        let bytes = raw.get().len();
        if bytes > MAX_APPROVED_DESIGN_BYTES {
            return Err(conflict(format_args!(
                "'{}' is {bytes} bytes, over the {MAX_APPROVED_DESIGN_BYTES} byte limit; split the batch",
                key.as_str()
            )));
        }
        let entry: Entry = serde_json::from_str(raw.get())
            .map_err(|e| conflict(format_args!("'{}': {e}", key.as_str())))?;
        Ok(Some(ApprovedDesign::with_dependencies(
            key.clone(),
            revision.to_owned(),
            &entry.source,
            entry.design,
            entry.operation_dependencies,
        )?))
    }
}

/// The current trusted design for a claim's approval, or `None` when it has no entry.
fn approved(
    designs: Option<&Designs>,
    bound: &BoundRigourMetadata,
) -> Result<Option<ApprovedDesign>, EngineError> {
    let (Some(designs), Some(key), Some(revision)) =
        (designs, &bound.approval_ref, &bound.design_revision)
    else {
        return Ok(None);
    };
    let found = designs.decode(key, revision)?;
    if let Some(design) = &found
        && !bound
            .delivery_scope
            .as_deref()
            .is_some_and(|s| design.matches_delivery(s))
    {
        return Err(conflict("delivery scope differs from the approved design"));
    }
    if let Some(formal) = found.as_ref().and_then(|d| d.design.formal.as_ref())
        && !bound
            .formal_proof
            .as_ref()
            .is_some_and(|target| names_target(&formal.proof, target))
    {
        return Err(conflict(
            "its proof does not name the approved formal target",
        ));
    }
    Ok(found)
}

/// Require both exact files, or a same-stem brace pair. A prefix alone
/// could name an unrelated check or omit the approved configuration.
fn names_target(proof: &str, target: &FormalProofSpec) -> bool {
    let named = |path: &str| {
        proof.match_indices(path).any(|(index, _)| {
            let before = proof[..index].chars().next_back();
            let after = &proof[index + path.len()..];
            before.is_none_or(|c| c.is_whitespace() || "([{`'\"=:,".contains(c))
                && after
                    .strip_prefix('.')
                    .unwrap_or(after)
                    .chars()
                    .next()
                    .is_none_or(|c| c.is_whitespace() || ")]}`'\",:;".contains(c))
        })
    };
    match target {
        FormalProofSpec::TlaPair { tla_path, cfg_path } => {
            (named(tla_path) && named(cfg_path))
                || tla_path.strip_suffix(".tla").is_some_and(|stem| {
                    cfg_path.strip_suffix(".cfg") == Some(stem)
                        && named(&format!("{stem}.{{tla,cfg}}"))
                })
        }
        FormalProofSpec::BaseScript { script_path } => named(script_path),
    }
}

/// Binds the trusted design into a claim, after its rigour. `existing` is the stored claim when
/// this is a repeated request, which must keep attaching to what was first admitted.
pub(crate) fn bind(
    home: &Path,
    candidate: &mut Binding,
    existing: Option<&Binding>,
) -> Result<(), EngineError> {
    let result = bind_current(home, candidate, existing);
    if let Err(err) = &result {
        // The scoped caller only learns that access was denied. The owner needs the reason.
        tracing::warn!(run = %candidate.run_id, %err, "scoped claim refused");
    }
    result
}

fn bind_current(
    home: &Path,
    candidate: &mut Binding,
    existing: Option<&Binding>,
) -> Result<(), EngineError> {
    if existing.is_some_and(|b| b.policy.get("approved_design").is_none()) {
        return Ok(());
    }
    let designs = rigour_floor::resources(home)?.approved_designs;
    match approved(designs.as_ref(), &candidate.rigour_binding_or_legacy()?)? {
        Some(design) => Ok(candidate.set_approved_design(&design)?),
        None if existing.is_some() => Err(conflict("the claim's design is no longer provisioned")),
        None => guard_unbound(home, candidate),
    }
}

/// Refuses an unbound scoped launch for approved work. Once designs are provisioned, a selected
/// approval needs its entry, so a mistyped key cannot quietly drop the design. A claim without
/// an approval cannot take work protected by an active design or its delivery scope.
fn guard_unbound(home: &Path, binding: &Binding) -> Result<(), EngineError> {
    let data = rigour_floor::resources(home)?;
    check_catalog(&data.approvals, data.approved_designs.as_ref(), binding)
}

/// A previously unbound claim cannot launch or resume a newly approved
/// issue through its old claim. Other unrelated approvals stay isolated.
pub(crate) fn check_catalog<K>(
    approvals: &BTreeMap<K, swarm_core::rigour_contract::TrustedApprovalRecord>,
    designs: Option<&Designs>,
    binding: &Binding,
) -> Result<(), EngineError> {
    revalidate(designs, binding)?;
    if binding.approved_design()?.is_some() {
        return Ok(());
    }
    let bound = binding.rigour_binding_or_legacy()?;
    if bound.delivery_scope.is_some() {
        return Err(conflict("delivery approval requires its original design"));
    }
    if designs.is_some() && bound.approval_ref.is_some() {
        return Err(conflict("the selected approval has no design entry"));
    }
    if designs.is_none()
        && !approvals
            .values()
            .any(|r| r.active && r.delivery_scope.is_some())
    {
        return Ok(());
    }
    let context = crate::actions::resources::context(binding)?;
    let requested = |id: &String| {
        id == context.issue_uuid.as_str() || binding.policy["issue_requirements"].get(id).is_some()
    };
    for record in approvals.values() {
        if !record.active || record.repo_id != context.repo_id {
            continue;
        }
        // The grant is an independent record of protected membership. A
        // missing or replaced design must never release its original issues.
        let design = designs
            .map(|catalog| catalog.decode(&record.approval_ref, &record.design_revision))
            .transpose()?
            .flatten();
        if record
            .delivery_scope
            .as_ref()
            .is_some_and(|s| s.issues.keys().any(requested))
            || design.is_some_and(|d| d.source().issues.keys().any(requested))
        {
            return Err(conflict(
                "this issue needs its approval_ref and design_revision",
            ));
        }
    }
    Ok(())
}

/// An ordinary launch names no issue and binds no design, so it cannot stand in for approved
/// work. Owners keep their own launches unless the repository default itself is design-bound.
fn guard_ordinary(
    home: &Path,
    repo: &RepoId,
    actor: Actor,
    bound: &BoundRigourMetadata,
) -> Result<(), EngineError> {
    let data = rigour_floor::resources(home)?;
    let selected = |key: &ApprovalRef| {
        data.approved_designs
            .as_ref()
            .is_some_and(|d| d.0.contains_key(key))
    };
    let active = |r: &swarm_core::rigour_contract::TrustedApprovalRecord| {
        r.active && &r.repo_id == repo && (r.delivery_scope.is_some() || selected(&r.approval_ref))
    };
    if bound.delivery_scope.is_some()
        || bound.approval_ref.as_ref().is_some_and(selected)
        || !actor.is_owner() && data.approvals.values().any(active)
    {
        return Err(conflict(
            "this repository has protected work. Launch its issues through admit_run_v1",
        ));
    }
    Ok(())
}

/// The design a new run is bound to for life, or the reason this launch may not be unbound.
pub(crate) fn for_launch(
    shared: &Shared,
    req: &LaunchRequest,
    bound: &BoundRigourMetadata,
    permit: Option<&AdmissionPermit>,
) -> Result<Option<Box<ApprovedDesign>>, EngineError> {
    let home = &shared.opts.hub_home;
    let Some(permit) = permit else {
        guard_ordinary(home, &req.repo.id, req.actor, bound)?;
        return Ok(None);
    };
    guard_unbound(home, &permit.binding)?;
    Ok(permit.binding.approved_design()?.map(Box::new))
}

/// Holds a claim whose trusted entry was added, edited or removed since admission.
pub(crate) fn revalidate(designs: Option<&Designs>, binding: &Binding) -> Result<(), EngineError> {
    if approved(designs, &binding.rigour_binding_or_legacy()?)? != binding.approved_design()? {
        return Err(conflict("held: the trusted entry changed"));
    }
    Ok(())
}

/// Checks a persisted run still carries its claim's design, brief and assignments.
pub(crate) fn check_snapshot(
    snapshot: &RunSnapshot,
    binding: Option<&Binding>,
) -> Result<(), EngineError> {
    let bound = binding.map(Binding::approved_design).transpose()?.flatten();
    if snapshot.approved_design.as_deref() != bound.as_ref()
        || snapshot.delivery_scope.is_some() != bound.is_some()
    {
        return Err(conflict("the run and its claim disagree"));
    }
    if let Some(design) = &bound {
        design.check_snapshot(snapshot)?;
    }
    Ok(())
}

/// Files `from..to` changes outside the run's approved scope; empty for an unbound run.
pub(crate) async fn files_outside(
    snapshot: &RunSnapshot,
    repo: &Path,
    from: &CommitSha,
    to: &CommitSha,
) -> Result<Vec<String>, EngineError> {
    let Some(design) = &snapshot.approved_design else {
        return Ok(Vec::new());
    };
    let changed = swarm_git::tree::changed_files_between(repo, from.as_str(), to.as_str()).await?;
    Ok(design
        .check_changed_paths(&changed)
        .err()
        .unwrap_or_default())
}

const HEADING: &str = "\n\n## Approved design\n\
    The owner approved this record. It overrides the run goal, ticket text, handoffs, feedback \
    and any shorter summary of it. Keep every listed requirement and invariant exactly. A file, \
    store, service, dependency or behavior it does not list is not approved: report the need \
    instead of adding it.\n";

/// The approved obligations for one turn. Read from the run's own record on every turn, so a
/// resumed session or shortened brief never depends on what an earlier prompt said.
pub(crate) fn prompt_section(
    snapshot: &RunSnapshot,
    spec: &TurnSpec,
) -> Result<String, EngineError> {
    let Some(design) = &snapshot.approved_design else {
        return Ok(String::new());
    };
    let (record, note) = match (spec.role, &spec.ticket_id) {
        _ if spec.blinded => (blind_view(design), String::new()),
        (RoleId::Builder | RoleId::SpecAuthor, Some(id)) => {
            (ticket_view(design, snapshot, id)?, TICKET_NOTE.to_owned())
        }
        (RoleId::Verifier, _)
            if spec.lens == Some(VerifierLens::PlanReview)
                && design.operation_dependencies.is_some() =>
        {
            (json!(design), OPERATION_REVIEW.to_owned())
        }
        _ => (json!(design), stage_note(design, spec.coordinator_stage)?),
    };
    Ok(format!(
        "{HEADING}```json\n{}\n```\n{note}",
        serde_json::to_string_pretty(&record)?
    ))
}

const OPERATION_REVIEW: &str = "Check for competing writers even across different files. \
    Trace each operation from its owner to every consumer. Block split ownership and missing \
    dependencies on outstanding producer work, including repairs. For new infrastructure, \
    require a concrete consumer, the existing alternative and its limitation. \
    Block unjustified duplication.\n";

const TICKET_NOTE: &str = "`assigned` is this ticket's part. `upstream` includes obligations \
    from dependency tickets. With an operation map it also includes merged producers and \
    the rest of each operation this ticket repairs. Respect that contract and report any \
    discrepancy in the merged code instead of working around it.\n";

fn stage_note(
    design: &ApprovedDesign,
    stage: Option<CoordinatorStage>,
) -> Result<String, EngineError> {
    match stage {
        None => Ok(String::new()),
        Some(CoordinatorStage::Grounding) => Ok(format!(
            "Submit exactly these requirements, invariants and non-goals, adding only \
             `existing_patterns` you verified on the base commit:\n```json\n{}\n```\n",
            serde_json::to_string_pretty(&design.brief())?
        )),
        Some(CoordinatorStage::Planning | CoordinatorStage::Exception) => {
            let lines: Vec<Value> = design
                .design
                .proofs
                .keys()
                .filter_map(|id| {
                    let (scenario, must_have) = design.evidence_lines(id)?;
                    Some(
                        json!({"covers_requirements": id, "acceptance_scenarios": scenario,
                                "must_haves": must_have}),
                    )
                })
                .collect();
            let ownership = if design.operation_dependencies.is_some() {
                "One ticket must hold every building path and requirement of each owner. \
                 Order every other ticket touching that operation, including repairs. \
                 Each consumer must include or follow all outstanding producer work, \
                 including repairs and transitive dependencies."
            } else {
                "For each building step, one ticket or several together cover every pair of \
                 its `requires` and `paths`."
            };
            Ok(format!(
                "Every plan or appended ticket is checked against it:\n\
                 - `owned_paths` lists exact `scope` paths, never a glob or directory.\n\
                 - {ownership}\n\
                 - A ticket owns no path approved only for requirements it does not cover.\n\
                 - A ticket carries these exact lines for each requirement it covers, besides its \
                 own:\n```json\n{}\n```\n\
                 - Cancelling a ticket that alone covers a requirement is refused; retry or \
                 respec it.\n",
                serde_json::to_string_pretty(&lines)?
            ))
        }
    }
}

fn obligations(design: &ApprovedDesign, ids: &BTreeSet<&str>) -> Vec<Value> {
    let formal = design.design.formal.as_ref();
    let issues = design.source().issues.iter();
    issues
        .flat_map(|(uuid, issue)| {
            let owned = issue
                .requirements
                .iter()
                .filter(|(id, _)| ids.contains(id.as_str()));
            owned.map(move |(id, text)| {
                json!({
                    "id": id, "issue": uuid, "issue_key": issue.key, "requirement": text,
                    "proof": design.design.proofs.get(id),
                    "test": formal.and_then(|f| f.binding.get(id)),
                })
            })
        })
        .collect()
}

fn ticket_view(
    design: &ApprovedDesign,
    snapshot: &RunSnapshot,
    id: &TicketId,
) -> Result<Value, EngineError> {
    let find = |id: &TicketId| snapshot.tickets.iter().find(|t| &t.id == id);
    let ticket = find(id).ok_or_else(|| EngineError::NotFound(format!("ticket '{id}'")))?;
    let mut upstream = design.upstream_requirements(ticket);
    for dep in upstream_tickets(&snapshot.tickets, id) {
        upstream.extend(dep.covers_requirements.iter().map(String::as_str));
    }
    let assigned = ticket
        .covers_requirements
        .iter()
        .map(String::as_str)
        .collect();
    let plan = &design.design;
    Ok(json!({
        "approval_ref": design.approval_ref, "design_revision": design.design_revision,
        "batch": plan.source.batch, "base": plan.source.base, "mode": plan.mode,
        "spec_revision": plan.source.spec_revision, "policy_revision": plan.source.policy_revision,
        "steps": design.ticket_steps(ticket),
        "ticket_paths": ticket.owned_paths, "scope": plan.scope,
        "assigned": obligations(design, &assigned), "upstream": obligations(design, &upstream),
        "reuse": plan.reuse, "infrastructure": plan.infrastructure,
        "non_goals": plan.non_goals, "stop": plan.stop,
    }))
}

/// What a blind judge may see: the obligations and scope, never who was assigned them.
fn blind_view(design: &ApprovedDesign) -> Value {
    let plan = &design.design;
    let source = design.source();
    let rules: Vec<Value> = source
        .issues
        .values()
        .flat_map(|issue| &issue.requirements)
        .map(|(id, text)| json!({"requirement": text, "proof": plan.proofs.get(id)}))
        .collect();
    json!({
        "obligations": rules, "scope": plan.scope, "reuse": plan.reuse,
        "infrastructure": plan.infrastructure, "non_goals": plan.non_goals,
        "review": plan.review, "stop": plan.stop,
    })
}

#[cfg(test)]
#[path = "approved_design_tests.rs"]
mod tests;
