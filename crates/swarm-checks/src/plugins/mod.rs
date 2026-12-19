//! Built-in `ProjectCheck` plugins. Every script they run is read from the immutable base
//! commit and materialized into a private scratch dir; worktree copies are never executed.

mod benchmark;
mod formal;
mod verify_pack;
mod visual;

pub use benchmark::BenchmarkCheck;
pub use formal::{FormalCheck, FormalToolchain};
pub use verify_pack::VerifyPackCheck;
pub use visual::VisualQaCheck;

use swarm_core::gates::ProofKind;
use swarm_core::ports::{CheckOutcome, CheckStatus};
use swarm_git::tree::read_file_at_commit;

use crate::error::CheckError;
use crate::exec::{Script, run_scripts};
use crate::project_check::CheckContext;

/// Runs each `rels` script (read from `ctx.base_sha`) as `<script> <worktree>`. A script absent
/// on the base commit yields `MissingTool`: checks must be committed before the run starts.
pub(crate) async fn run_base_scripts(
    ctx: &CheckContext,
    id: &str,
    rels: &[String],
) -> Result<CheckOutcome, CheckError> {
    let kind = ProofKind::ProjectCheck(id.to_owned());
    let mut bodies = Vec::new();
    for rel in rels {
        match read_file_at_commit(&ctx.repo_path, ctx.base_sha.as_str(), rel).await? {
            Some(body) => bodies.push((rel.as_str(), body)),
            None => return Ok(missing_on_base(ctx, id, rel)),
        }
    }
    if bodies.is_empty() {
        return Ok(missing_on_base(ctx, id, &format!(".swarm/{id}")));
    }
    let scripts: Vec<Script<'_>> = bodies
        .iter()
        .map(|(label, body)| Script {
            label,
            body,
            trusted_report: false,
        })
        .collect();
    let args = [
        swarm_sandbox::win::strip_verbatim_prefix(ctx.worktree_path.clone())
            .to_string_lossy()
            .into_owned(),
    ];
    let env = ctx.env_for(&std::collections::BTreeMap::new());
    let mut outcome = run_scripts(ctx, kind, &scripts, &args, &env).await?;
    outcome.summary = format!("{id}: {}", outcome.summary);
    Ok(outcome)
}

pub(crate) fn missing_on_base(ctx: &CheckContext, id: &str, what: &str) -> CheckOutcome {
    ctx.outcome(
        ProofKind::ProjectCheck(id.to_owned()),
        CheckStatus::MissingTool,
        format!(
            "{id}: no {what} on base commit {}; commit check scripts before starting the run",
            ctx.base_sha
        ),
        None,
        0,
    )
}
