//! Hub commands: the same calls over HTTP or in-process (`HubMcpTarget`).

use std::path::Path;
use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};
use swarm_app::{
    AppError, GcRequest, HubMcpTarget, LaunchRunRequest, PrLandRequest, ReassignModelRequest,
    RegisterRepoRequest, ResolveDecisionRequest, StartBabysitterRequest, SteerRequest,
};
use swarm_core::config::RunModelsConfig;
use swarm_core::controls::{Actor, ModelReassignmentInput, ModelTarget};
use swarm_core::ids::{DecisionCardId, MemberName, RepoId, RunId, TicketId};
use swarm_core::scheduler::RunState;

use crate::args::{
    BabysitCommand, Command, DecisionsCommand, ReassignArgs, RunArgs, TicketCommand,
};

/// How often `--wait` polls the run.
const WAIT_POLL: Duration = Duration::from_secs(2);

pub(crate) fn out(value: impl Serialize) -> Result<Option<Value>, AppError> {
    serde_json::to_value(value)
        .map(Some)
        .map_err(|e| AppError::Io(std::io::Error::other(e)))
}

fn run(raw: &str) -> Result<RunId, AppError> {
    Ok(RunId::parse(raw)?)
}

fn repo_opt(raw: Option<&String>) -> Result<Option<RepoId>, AppError> {
    Ok(raw.map(|r| RepoId::parse(r)).transpose()?)
}

/// A repo id, or a local checkout path (registered on first use).
pub(crate) async fn resolve_repo(t: &HubMcpTarget, raw: &str) -> Result<RepoId, AppError> {
    let path = Path::new(raw);
    if !path.exists() {
        return Ok(RepoId::parse(raw)?);
    }
    let path = tokio::fs::canonicalize(path)
        .await
        .map(swarm_sandbox::win::strip_verbatim_prefix)?;
    let req = RegisterRepoRequest {
        path: path.to_string_lossy().into_owned(),
        name: None,
    };
    Ok(t.register_repo(req, Actor::Owner).await?.id)
}

pub(crate) async fn launch_request(
    t: &HubMcpTarget,
    a: &RunArgs,
) -> Result<LaunchRunRequest, AppError> {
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
        goal: a.goal.clone(),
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

/// Polls until the run pauses or finishes.
pub(crate) async fn wait_for(t: &HubMcpTarget, run_id: &RunId) -> Result<RunState, AppError> {
    loop {
        let state = t.run_snapshot(run_id).await?.snapshot.state;
        if state.is_terminal() || state == RunState::Paused {
            return Ok(state);
        }
        tokio::time::sleep(WAIT_POLL).await;
    }
}

/// Waits for `launched` to settle and attaches its final `state` field to the JSON response.
pub(crate) async fn wait_launched(
    t: &HubMcpTarget,
    launched: &swarm_app::LaunchRunResponse,
) -> Result<Option<Value>, AppError> {
    let state = wait_for(t, &launched.run_id).await?;
    let mut val =
        serde_json::to_value(launched).map_err(|e| AppError::Io(std::io::Error::other(e)))?;
    if let Some(obj) = val.as_object_mut() {
        obj.insert("state".to_owned(), json!(state));
    }
    Ok(Some(val))
}

/// Waits for `id` to pause or finish and emits `{ run_id, state, max_cost_usd }`.
async fn wait_cmd(t: &HubMcpTarget, id: &str) -> Result<Option<Value>, AppError> {
    let run_id = run(id)?;
    let state = wait_for(t, &run_id).await?;
    let max_cost_usd = t.run_snapshot(&run_id).await?.run.max_cost_usd;
    out(json!({
        "run_id": run_id,
        "state": state,
        "max_cost_usd": max_cost_usd,
    }))
}

/// `{ ok, run_id, state }` once an in-process run settles; plain `result` over HTTP.
async fn settle(
    t: &HubMcpTarget,
    run_id: &RunId,
    result: impl Serialize,
    in_process: bool,
) -> Result<Option<Value>, AppError> {
    if !in_process {
        return out(result);
    }
    let state = wait_for(t, run_id).await?;
    out(json!({ "ok": true, "run_id": run_id, "state": state }))
}

/// Runs one Hub command. A launch, resume, ticket action or decision on an in-process Hub
/// waits for the run to pause or finish: its run loop lives (and dies) with this process.
pub(crate) async fn execute(
    t: &HubMcpTarget,
    command: &Command,
    in_process: bool,
) -> Result<Option<Value>, AppError> {
    match command {
        Command::Run(a) => {
            let launched = t
                .launch_run(launch_request(t, a).await?, Actor::Owner)
                .await?;
            if !(a.wait || in_process) {
                return out(launched);
            }
            wait_launched(t, &launched).await
        }
        Command::Status { run: Some(id), .. } => out(t.run_snapshot(&run(id)?).await?),
        Command::Status { run: None, repo } => {
            out(t.list_runs(repo_opt(repo.as_ref())?.as_ref()).await?)
        }
        Command::Wait { run: id } => wait_cmd(t, id).await,
        Command::Steps { run: id, step } => {
            out(t.inspect_steps(&run(id)?, step.as_deref()).await?)
        }
        Command::Rerun { run: id, step } => {
            let run_id = run(id)?;
            let done = t.rerun_step(&run_id, step, Actor::Owner).await?;
            settle(t, &run_id, done, in_process).await
        }
        Command::Reassign(a) => reassign(t, a).await,
        Command::Pause { run: id } => out(t.pause_run(&run(id)?, Actor::Owner).await?),
        Command::Resume { run: id } => {
            let run_id = run(id)?;
            let done = t.resume_run(&run_id, Actor::Owner).await?;
            settle(t, &run_id, done, in_process).await
        }
        Command::Cancel { run: id } => out(t.cancel_run(&run(id)?, Actor::Owner).await?),
        Command::Apply { run: id } => out(t.apply_run(&run(id)?, Actor::Owner).await?),
        Command::Steer {
            run: id,
            channel,
            message,
        } => {
            let req = SteerRequest {
                channel: channel.clone(),
                message: message.clone(),
            };
            out(t.steer_run(&run(id)?, req, Actor::Owner).await?)
        }
        Command::Ticket(TicketCommand::Retry { run: id, ticket }) => {
            let run_id = run(id)?;
            let done = t
                .retry_ticket(&run_id, &TicketId::parse(ticket)?, Actor::Owner)
                .await?;
            settle(t, &run_id, done, in_process).await
        }
        Command::Ticket(TicketCommand::Cancel { run: id, ticket }) => {
            let run_id = run(id)?;
            let done = t
                .cancel_ticket(&run_id, &TicketId::parse(ticket)?, Actor::Owner)
                .await?;
            settle(t, &run_id, done, in_process).await
        }
        Command::Decisions(cmd) => decisions(t, cmd, in_process).await,
        Command::Gc {
            prune,
            repo,
            older_than_days,
        } => {
            let req = GcRequest {
                repo_id: repo_opt(repo.as_ref())?,
                older_than_days: *older_than_days,
                dry_run: !prune,
            };
            out(t.gc(req, Actor::Owner).await?)
        }
        Command::Doctor { repo, baseline } => {
            let repo_id = match repo {
                Some(raw) => Some(resolve_repo(t, raw).await?),
                None => None,
            };
            out(t.doctor(repo_id.as_ref(), *baseline).await?)
        }
        Command::PrLand { run: id, draft } => {
            let req = PrLandRequest { draft: *draft };
            out(t.land_pr(&run(id)?, req, Actor::Owner).await?)
        }
        Command::PrBabysit(cmd) => babysit(t, cmd).await,
        Command::Hub { .. }
        | Command::HubMcp
        | Command::McpBridge
        | Command::Service(_)
        | Command::Check { .. }
        | Command::Eval { .. } => Err(AppError::InvalidInput(
            "this command does not go through a Hub".to_owned(),
        )),
    }
}

async fn decisions(
    t: &HubMcpTarget,
    cmd: &DecisionsCommand,
    in_process: bool,
) -> Result<Option<Value>, AppError> {
    match cmd {
        DecisionsCommand::List { run: id } => {
            let run_id = id.as_deref().map(run).transpose()?;
            out(t.list_decisions(run_id.as_ref()).await?)
        }
        DecisionsCommand::Approve {
            run: id,
            card,
            choice,
            note,
            max_cost_usd,
            max_turns,
            provider,
            model,
            driver,
            target_role,
            target_lens,
            target_member,
            override_family_rule,
            drop_judge,
        } => {
            let req = approve_request(
                choice.as_deref(),
                note.as_deref(),
                *max_cost_usd,
                *max_turns,
                provider.as_deref(),
                model.as_deref(),
                driver.map(Into::into),
                target_role.map(Into::into),
                target_lens.map(Into::into),
                target_member.as_deref(),
                *override_family_rule,
                drop_judge.as_deref(),
            )?;
            let (run_id, card) = (run(id)?, DecisionCardId::parse(card)?);
            let done = t
                .resolve_decision(&run_id, &card, req, Actor::Owner)
                .await?;
            settle(t, &run_id, done, in_process).await
        }
        DecisionsCommand::Reject {
            run: id,
            card,
            note,
        } => {
            let req = ResolveDecisionRequest {
                approved: false,
                note: note.clone(),
                ..ResolveDecisionRequest::default()
            };
            let (run_id, card) = (run(id)?, DecisionCardId::parse(card)?);
            let done = t
                .resolve_decision(&run_id, &card, req, Actor::Owner)
                .await?;
            settle(t, &run_id, done, in_process).await
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "maps CLI DecisionsCommand::Approve flags directly to ResolveDecisionRequest"
)]
fn approve_request(
    choice: Option<&str>,
    note: Option<&str>,
    new_max_cost_usd: Option<f64>,
    new_max_turns_per_worker: Option<u32>,
    provider: Option<&str>,
    model: Option<&str>,
    driver: Option<swarm_core::ports::DriverKind>,
    target_role: Option<swarm_core::types::RoleId>,
    target_lens: Option<swarm_core::types::VerifierLens>,
    target_member: Option<&str>,
    override_family_rule: bool,
    drop_judge: Option<&str>,
) -> Result<ResolveDecisionRequest, AppError> {
    let reassign = match (provider, model) {
        (Some(provider), Some(model)) => {
            let target = match (target_role, target_lens, target_member) {
                (Some(role), None, None) => Some(ModelTarget::Role(role)),
                (None, Some(lens), None) => Some(ModelTarget::Lens(lens)),
                (None, None, Some(member)) => Some(ModelTarget::Member(MemberName::parse(member)?)),
                _ => None,
            };
            Some(ModelReassignmentInput {
                target,
                driver,
                provider: provider.to_owned(),
                model: model.to_owned(),
                override_family_rule,
                reason: note.map(str::to_owned),
            })
        }
        (None, None) => None,
        _ => {
            return Err(AppError::InvalidInput(
                "pass both --provider and --model to reassign from a card".to_owned(),
            ));
        }
    };
    let drop_judge = drop_judge.map(MemberName::parse).transpose()?;
    Ok(ResolveDecisionRequest {
        approved: true,
        choice: choice.map(str::to_owned),
        note: note.map(str::to_owned),
        new_max_cost_usd,
        new_max_turns_per_worker,
        reassign,
        drop_judge,
    })
}

async fn reassign(t: &HubMcpTarget, a: &ReassignArgs) -> Result<Option<Value>, AppError> {
    let target = match (a.role, a.lens, a.member.as_deref()) {
        (Some(role), None, None) => ModelTarget::Role(role.into()),
        (None, Some(lens), None) => ModelTarget::Lens(lens.into()),
        (None, None, Some(member)) => ModelTarget::Member(MemberName::parse(member)?),
        _ => {
            return Err(AppError::InvalidInput(
                "pass exactly one of --role, --lens, or --member".to_owned(),
            ));
        }
    };
    let req = ReassignModelRequest {
        target,
        driver: a.driver.map(Into::into),
        provider: a.provider.clone(),
        model: a.model.clone(),
        override_family_rule: a.override_family_rule,
        reason: a.reason.clone(),
        actor: None,
    };
    out(t.reassign_model(&run(&a.run)?, req, Actor::Owner).await?)
}

async fn babysit(t: &HubMcpTarget, cmd: &BabysitCommand) -> Result<Option<Value>, AppError> {
    match cmd {
        BabysitCommand::List { repo } => out(t
            .list_pr_babysitters(repo_opt(repo.as_ref())?.as_ref())
            .await?),
        BabysitCommand::Start {
            repo,
            pr,
            run: id,
            max_fix_rounds,
        } => {
            let req = StartBabysitterRequest {
                repo_id: RepoId::parse(repo)?,
                pr_number: *pr,
                run_id: id.as_deref().map(run).transpose()?,
                max_fix_rounds: *max_fix_rounds,
            };
            out(t.start_pr_babysitter(req, Actor::Owner).await?)
        }
        BabysitCommand::Step { id } => out(t.step_pr_babysitter(id, Actor::Owner).await?),
        BabysitCommand::Stop { id } => out(t.stop_pr_babysitter(id, Actor::Owner).await?),
        BabysitCommand::Restart { id } => out(t.restart_pr_babysitter(id, Actor::Owner).await?),
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use crate::args::{Cli, Command, DecisionsCommand};

    use super::approve_request;

    type Res<T> = Result<T, Box<dyn std::error::Error>>;

    #[test]
    fn plan_review_approve_flags_build_clean_request() -> Res<()> {
        for (choice, note) in [
            ("Approve & Proceed", None),
            ("Revise Plan", Some("split UI and CLI")),
        ] {
            let mut argv = vec![
                "swarm-runner",
                "decisions",
                "approve",
                "r1",
                "dc-1",
                "--choice",
                choice,
            ];
            if let Some(n) = note {
                argv.extend(["--note", n]);
            }
            let cli = Cli::try_parse_from(argv)?;
            let Command::Decisions(DecisionsCommand::Approve {
                choice: parsed_choice,
                note: parsed_note,
                max_cost_usd,
                max_turns,
                provider,
                model,
                driver,
                target_role,
                target_lens,
                target_member,
                override_family_rule,
                drop_judge,
                ..
            }) = cli.command
            else {
                return Err("expected DecisionsCommand::Approve".into());
            };
            let req = approve_request(
                parsed_choice.as_deref(),
                parsed_note.as_deref(),
                max_cost_usd,
                max_turns,
                provider.as_deref(),
                model.as_deref(),
                driver.map(Into::into),
                target_role.map(Into::into),
                target_lens.map(Into::into),
                target_member.as_deref(),
                override_family_rule,
                drop_judge.as_deref(),
            )?;
            assert!(req.approved);
            assert_eq!(req.choice.as_deref(), Some(choice));
            assert_eq!(req.note.as_deref(), note);
            assert!(req.new_max_cost_usd.is_none());
            assert!(req.new_max_turns_per_worker.is_none());
            assert!(req.reassign.is_none());
            assert!(req.drop_judge.is_none());
        }
        Ok(())
    }
}
