//! Run-argument resolution helpers (`--goal`, `--spec-file` / `--goal-file`, `--models-json`)
//! shared by both Hub (`ops::execute`) and local in-process (`local::run_in_process`) launches.

use swarm_app::{AppError, HubMcpTarget, LaunchRunRequest};
use swarm_core::config::RunModelsConfig;

use crate::args::RunArgs;
use crate::ops::resolve_repo;

/// Resolves the run goal from either inline `--goal` or a UTF-8 `--spec-file` (`--goal-file`).
pub(crate) async fn resolve_goal(a: &RunArgs) -> Result<String, AppError> {
    match (&a.goal, &a.spec_file) {
        (Some(goal), None) => Ok(goal.clone()),
        (None, Some(path)) => {
            let content = tokio::fs::read_to_string(path).await.map_err(|err| {
                AppError::InvalidInput(format!(
                    "failed to read --spec-file '{}': {err}",
                    path.display()
                ))
            })?;
            if content.trim().is_empty() {
                return Err(AppError::InvalidInput(format!(
                    "--spec-file '{}' is empty or whitespace-only",
                    path.display()
                )));
            }
            Ok(content)
        }
        (Some(_), Some(_)) => Err(AppError::InvalidInput(
            "pass either --goal or --spec-file, not both".to_owned(),
        )),
        (None, None) => Err(AppError::InvalidInput(
            "pass either --goal or --spec-file".to_owned(),
        )),
    }
}

/// Builds a [`LaunchRunRequest`] from CLI [`RunArgs`], validating `--spec-file` and
/// `--models-json` before registering or resolving the target repository.
pub(crate) async fn launch_request(
    t: &HubMcpTarget,
    a: &RunArgs,
) -> Result<LaunchRunRequest, AppError> {
    let goal = resolve_goal(a).await?;
    let models = a
        .models_json
        .as_deref()
        .filter(|raw| !raw.trim().is_empty())
        .map(|raw| {
            serde_json::from_str::<RunModelsConfig>(raw)
                .map_err(|e| AppError::InvalidInput(format!("invalid --models-json: {e}")))
        })
        .transpose()?;
    let flags = [("benchmark", a.benchmark), ("visual", a.visual)];
    Ok(LaunchRunRequest {
        repo_id: resolve_repo(t, &a.repo).await?,
        title: a.title.clone().unwrap_or_default(),
        goal,
        rigour: a.rigour.into(),
        max_cost_usd: a.max_cost_usd,
        opt_in_flags: flags
            .into_iter()
            .filter(|(_, on)| *on)
            .map(|(flag, _)| flag.to_owned())
            .collect(),
        models,
    })
}
