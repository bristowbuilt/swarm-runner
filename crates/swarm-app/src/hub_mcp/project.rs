//! One assigned peer per project. Use the standard MCP operations and validation. Neither
//! a caller-supplied repo id nor a run, card, or watcher ID can select a different project.
use super::{Args, dispatch, out, tool_list};
use crate::{AppError, AppService, HubMcpTarget, ResolveDecisionRequest, project_policy::Project};
use axum::{
    Json,
    extract::Request,
    http::{HeaderMap, Method, header::AUTHORIZATION},
    response::{IntoResponse as _, Response},
};
use serde_json::{Value, json};
use std::sync::Arc;
use swarm_core::controls::{Actor, ModelReassignmentInput};
use swarm_core::ids::{DecisionCardId, MemberName, RepoId, RunId};

const PEER: Actor = Actor::ProjectAgent;

pub(super) fn selected(h: &HeaderMap) -> bool {
    h.get(AUTHORIZATION)
        .is_some_and(|v| v.as_bytes().starts_with(b"SwarmProject "))
}

pub(super) async fn message(
    target: &HubMcpTarget,
    h: &HeaderMap,
    list: bool,
    args: &Value,
) -> Result<Value, String> {
    let input = if list { Value::Null } else { args.clone() };
    let response = match target {
        HubMcpTarget::Local(s) => invoke(s, h, &input).await,
        HubMcpTarget::Http(c) => c.scoped(h, "project", Some(&input)).await,
    };
    response.map_err(|_error| "project access denied or Hub unavailable".into())
}

pub(crate) async fn serve(s: Arc<AppService>, req: Request) -> Response {
    if req.method() != Method::POST || req.uri().query().is_some() {
        return crate::auth::unauthorized();
    }
    let (parts, body) = req.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 512 * 1024).await else {
        return crate::auth::unauthorized();
    };
    let Ok(input) = serde_json::from_slice(&bytes) else {
        return crate::auth::unauthorized();
    };
    match invoke(&s, &parts.headers, &input).await {
        Ok(response) => crate::auth::no_store(Json(response).into_response()),
        Err(_) => crate::auth::unauthorized(),
    }
}

fn read(name: &str) -> bool {
    matches!(
        name,
        "list_repos"
            | "list_runs"
            | "list_decisions"
            | "run_snapshot"
            | "inspect_steps"
            | "list_pr_babysitters"
    )
}

fn tools() -> Vec<Value> {
    let mut tools = tool_list();
    tools.retain(|t| {
        !matches!(
            t["name"].as_str(),
            Some("register_repo" | "apply_run" | "gc_workspaces")
        )
    });
    let mut restart = None;
    for tool in &mut tools {
        let description = match tool["name"].as_str().unwrap_or_default() {
            "launch_run" | "steer_run" => {
                let schema = &mut tool["inputSchema"];
                schema["properties"]["work_kind"] = json!({
                    "type":"string","enum":["routine","new_ui","new_architecture","new_ui_and_architecture"],
                    "description":"Routine includes maintenance and work within an approved design. Declare genuinely new UI or architecture before implementation."
                });
                schema["properties"]["decision_id"] = json!({"type":"string","description":"For a new design, the owner's accepted proposal ID, bound to this exact scope."});
                if let Some(required) = schema["required"].as_array_mut() {
                    required.push(json!("work_kind"));
                }
                continue;
            }
            "list_repos" => "Show your assigned repository and its current project hold.",
            "list_decisions" => {
                "List your project's decision cards. Inspect current options before deciding."
            }
            "resolve_decision" => {
                let schema = &mut tool["inputSchema"];
                let props = &mut schema["properties"];
                props["approved"]["description"] = json!(
                    "True selects an offered option. False rejects the card and cancels the run."
                );
                props["choice"]["description"] = json!("Exact offered option for approval.");
                props["new_max_cost_usd"] = json!({"type":"number","description":"New finite ceiling for a cost budget card"});
                props["drop_judge"] = json!({"type":"string","description":"Judge member for an offered reduced-council choice"});
                props["provider"] =
                    json!({"type":"string","description":"Replacement model provider"});
                props["model"] = json!({"type":"string","description":"Replacement model"});
                props["member"] = json!({"type":"string","description":"Failed member for reassignment if ambiguous"});
                props["driver"] = json!({"type":"string","description":"Replacement driver"});
                if let Some(required) = schema["required"].as_array_mut() {
                    required.push(json!("note"));
                }
                "Decide your current run card. Record a reason, inspect evidence and choose an offered option. Card decisions never grant design sign-off or merge."
            }
            "land_pr" => {
                "Push the verified run branch, open or refresh its PR and watch CI. Retry only monitoring on watch_error. Never merges."
            }
            "start_pr_babysitter" => {
                "Watch a PR and repair failed checks, reviews or conflicts. Never merges."
            }
            "step_pr_babysitter" => {
                let mut r = tool.clone();
                r["name"] = json!("restart_pr_babysitter");
                r["description"] =
                    json!("Restart a failed or stopped watcher after diagnosing the problem.");
                restart = Some(r);
                "Poll the PR and run the next repair if necessary."
            }
            "stop_pr_babysitter" => "Stop the project's PR watcher.",
            "rerun_step" => "Re-run a recorded step after resolving any open card.",
            "reassign_model" => {
                "Reassign a model, respecting cross-family rules. Resolve any open card first."
            }
            _ => continue,
        };
        tool["description"] = json!(description);
    }
    tools.extend(restart);
    tools.push(json!({"name":"open_pr",
        "description":"Publish or refresh a feature branch PR at your chosen commit, even before CI or run completion. Watches CI without merging or certifying delivery.",
        "inputSchema":{"type":"object","additionalProperties":false,"required":["branch","head_sha","title","body"],
        "properties":{"branch":{"type":"string","description":"Existing local feature branch"},
        "head_sha":{"type":"string","description":"Exact full commit ID to publish"},
        "title":{"type":"string"},"body":{"type":"string"},"draft":{"type":"boolean"}}}}));
    tools
}

async fn invoke(s: &Arc<AppService>, h: &HeaderMap, input: &Value) -> Result<Value, AppError> {
    let p = s.project(h)?;
    if input.is_null() {
        return Ok(json!({"tools":tools()}));
    }
    let name = input["name"].as_str().unwrap_or_default();
    let result = call(s, &p, name, input).await;
    let failed = result.is_err();
    if !read(name) {
        tracing::info!(project = %p.repo_id, principal = %p.principal, operation = name, failed, "project operation");
    }
    let text = result.map_or_else(|e| e.to_string(), |v| v.to_string());
    Ok(json!({"isError":failed,"content":[{"type":"text","text":text}]}))
}

fn invalid(reason: &str) -> AppError {
    AppError::InvalidInput(reason.to_owned())
}

fn validated_arguments(
    name: &str,
    input: &Value,
) -> Result<serde_json::Map<String, Value>, AppError> {
    let spec = tools()
        .into_iter()
        .find(|t| t["name"] == name)
        .ok_or_else(|| invalid("unknown project operation"))?;
    let schema = &spec["inputSchema"];
    let fields = match input.get("arguments") {
        None => serde_json::Map::new(),
        Some(Value::Object(map)) => map.clone(),
        _ => return Err(invalid("expected an argument object")),
    };
    if fields
        .keys()
        .any(|key| schema["properties"].get(key).is_none())
    {
        return Err(invalid("unexpected project argument"));
    }
    if let Some(required) = schema["required"].as_array() {
        for key in required.iter().filter_map(Value::as_str) {
            if fields.get(key).is_none_or(Value::is_null) {
                return Err(invalid(&format!("argument '{key}' is required")));
            }
        }
    }
    Ok(fields)
}

async fn call(
    s: &Arc<AppService>,
    p: &Project,
    name: &str,
    input: &Value,
) -> Result<Value, AppError> {
    let mut fields = validated_arguments(name, input)?;
    if p.held && !read(name) {
        return Err(AppError::Conflict(
            "project on hold. Monitoring and local advice remain available".into(),
        ));
    }
    let a = Args(&fields);
    let foreign = || AppError::Conflict("outside assigned project".into());
    if a.opt_id("repo_id", RepoId::parse)?
        .is_some_and(|r| r != p.repo_id)
    {
        return Err(foreign());
    }
    if let Some(run) = a.opt_id("run_id", RunId::parse)?
        && s.engine()
            .get_run(&run)
            .await
            .map_err(|_error| foreign())?
            .repo_id
            != p.repo_id
    {
        return Err(foreign());
    }
    if let Some(id) = a.opt_str("id")?
        && s.babysitter_record(&id)
            .await
            .map_err(|_error| foreign())?
            .repo_id
            != p.repo_id
    {
        return Err(foreign());
    }
    match name {
        "list_repos" => {
            return Ok(
                json!({"repos":[s.repo(&p.repo_id).await?],"principal":p.principal,"held":p.held}),
            );
        }
        "list_decisions" if !fields.contains_key("run_id") || fields["run_id"].is_null() => {
            let runs = s.list_runs(Some(&p.repo_id)).await?;
            let mut entries = s.list_decisions(None).await?;
            entries
                .decisions
                .retain(|e| runs.runs.iter().any(|r| r.id == e.card.run_id));
            return out(entries);
        }
        "list_runs" | "list_pr_babysitters" | "doctor" => {
            fields.insert("repo_id".into(), json!(p.repo_id));
        }
        "land_pr" | "open_pr" => return publish(s, p, name, &a).await,
        "resolve_decision" => return resolve(s, p, &a).await,
        "restart_pr_babysitter" => {
            return out(s.restart_pr_babysitter(&a.str("id")?, PEER).await?);
        }
        "launch_run" | "steer_run" => {
            let kind = a.str("work_kind")?;
            let decision = a.opt_str("decision_id")?;
            fields.remove("work_kind");
            fields.remove("decision_id");
            let scope = json!({"operation":name,"arguments":fields});
            p.design(
                &s.engine().options().hub_home,
                &kind,
                decision.as_deref(),
                &scope,
            )?;
            if name == "launch_run" {
                let goal = Args(&fields).str("goal")?;
                if goal.trim().is_empty() {
                    return Err(invalid("a run needs a goal"));
                }
                let basis = decision.as_deref().unwrap_or("routine existing scope");
                fields.insert("goal".into(), json!(format!(
                    "{goal}\n\nProject scope ({basis}). Implement only the described work. Fixes and approved patterns can proceed. If a genuinely new UI or architecture decision arises outside this scope, report it before implementing that part. Do not merge PRs."
                )));
            }
        }
        _ => {}
    }
    dispatch(
        &HubMcpTarget::Local(Arc::clone(s)),
        name,
        &Args(&fields),
        PEER,
    )
    .await
}

async fn resolve(s: &AppService, p: &Project, a: &Args<'_>) -> Result<Value, AppError> {
    let reason = a.str("note")?;
    if reason.trim().is_empty() {
        return Err(invalid("provide a reason for this card"));
    }
    let approved = a
        .opt_bool("approved")?
        .ok_or_else(|| invalid("missing approved"))?;
    let reassign = if ["member", "model", "provider", "driver"]
        .iter()
        .any(|k| a.0.contains_key(*k))
    {
        Some(ModelReassignmentInput {
            target: a
                .opt_id("member", MemberName::parse)?
                .map(swarm_core::controls::ModelTarget::Member),
            provider: a.str("provider")?,
            model: a.str("model")?,
            driver: a.opt_enum("driver")?,
            override_family_rule: false,
            reason: Some(reason.clone()),
        })
    } else {
        None
    };
    let req = ResolveDecisionRequest {
        approved,
        choice: a.opt_str("choice")?,
        note: Some(format!("[{}] {}", p.principal, reason.trim())),
        new_max_cost_usd: a.opt_f64("new_max_cost_usd")?,
        new_max_turns_per_worker: a.opt_u32("new_max_turns_per_worker")?,
        reassign,
        drop_judge: a.opt_id("drop_judge", MemberName::parse)?,
    };
    out(s
        .resolve_decision(
            &a.id("run_id", RunId::parse)?,
            &a.id("card_id", DecisionCardId::parse)?,
            req,
            PEER,
        )
        .await?)
}

async fn publish(s: &AppService, p: &Project, name: &str, a: &Args<'_>) -> Result<Value, AppError> {
    let draft = a.opt_bool("draft")?.unwrap_or(false);
    let (pr, run_id) = if name == "land_pr" {
        let run = a.id("run_id", RunId::parse)?;
        (
            s.land_pr(&run, crate::PrLandRequest { draft }, PEER)
                .await?,
            Some(run),
        )
    } else {
        let repo = s.repo(&p.repo_id).await?;
        let req = swarm_github::CreatePrRequest {
            head_branch: a.str("branch")?,
            base_branch: repo.default_base_branch.clone(),
            title: a.str("title")?,
            body: a.str("body")?,
            draft,
        };
        let head = a.id("head_sha", swarm_core::ids::CommitSha::parse)?;
        (s.landing.open_feature_pr(&repo, &req, &head).await?, None)
    };
    // Publication succeeded. Never hide the URL or create a new PR on a watcher error.
    let mut result = out(&pr)?;
    let watch = crate::StartBabysitterRequest {
        repo_id: p.repo_id.clone(),
        run_id,
        pr_number: pr.number,
        max_fix_rounds: crate::DEFAULT_MAX_FIX_ROUNDS,
    };
    let mut record = s.start_pr_babysitter(watch, PEER).await;
    if let Ok(old) = &record
        && matches!(
            old.state,
            swarm_store::PrBabysitterState::Ready | swarm_store::PrBabysitterState::Failed
        )
        && old.head_sha.as_str() != pr.head_sha
    {
        record = s.restart_pr_babysitter(&old.id, PEER).await;
    }
    match record {
        Ok(rec) => result["babysitter"] = out(rec)?,
        Err(err) => result["watch_error"] = json!(err.to_string()),
    }
    Ok(result)
}
