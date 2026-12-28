use crate::{AppError, AppService, HubMcpTarget};
use axum::{
    Extension, Json,
    extract::{Path, State},
    http::HeaderMap,
};
use serde_json::{Value, json};
use std::sync::Arc;
use swarm_engine::execution::{
    AdmitRunRequest, AuthenticatedScope, Decisions, ExecutionEventsRequest, ExecutionSnapshotReply,
    ExecutionSnapshotRequest, ExecutionState, Policy, RecoverRunRequest, RelayDecisionRequest,
    Tool,
};
use swarm_engine::rigour_floor::{ScopedFloorRequest, resolve_scoped_floor};
mod guard;

type Grant = (AuthenticatedScope, Policy);
fn denied() -> AppError {
    AppError::Unauthorized("execution denied".into())
}

// Successful discovery is answered by the authorization middleware.
pub(crate) async fn discover() -> AppError {
    denied()
}
pub(crate) async fn invoke(
    State(service): State<Arc<AppService>>,
    Path(name): Path<String>,
    Extension(grant): Extension<Grant>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, AppError> {
    service
        .execute(&name, &body, grant)
        .await
        .map(Json)
        .map_err(|error| {
            if name == AdmitRunRequest::NAME
                && matches!(
                    error,
                    AppError::Engine(swarm_engine::EngineError::AdmissionDeferred)
                )
            {
                return error;
            }
            // Use categories rather than raw payloads, private proofs or workspace paths.
            let reason = match &error {
                AppError::Engine(swarm_engine::EngineError::Conflict(_)) => {
                    "scope, policy or claim conflict"
                }
                AppError::Engine(swarm_engine::EngineError::Preflight(_)) => "launch preflight",
                AppError::Engine(swarm_engine::EngineError::ResourceWait(reason)) => reason,
                AppError::Store(_) | AppError::Engine(swarm_engine::EngineError::Store(_)) => {
                    "execution store"
                }
                _ => error.class().1,
            };
            tracing::warn!(operation = %name, reason, "scoped execution refused");
            denied()
        })
}

fn decode<T: Tool>(body: &[u8]) -> Result<T, AppError> {
    serde_json::from_slice(body).map_err(|_err| denied())
}
impl AppService {
    // Only publish a recovery capability when the trusted claim and live
    // scheduler agree on each permitted action. Never resolve it on read.
    async fn scoped_snapshot(
        &self,
        request: &ExecutionSnapshotRequest,
        policy: &Policy,
    ) -> Result<ExecutionSnapshotReply, AppError> {
        let engine = self.engine();
        let mut view = match engine.execution_snapshot_v1(request).await {
            Err(swarm_engine::EngineError::Conflict(_)) => {
                return Ok(engine
                    .legacy_execution_evidence(request, policy, None)
                    .await?
                    .0);
            }
            result => result?,
        };
        if view.state != ExecutionState::Paused {
            return Ok(view);
        }
        let id = request.run_id.clone();
        let record = engine
            .hub()
            .execution_read(move |r| r.by_run(&id))
            .await?
            .ok_or_else(denied)?;
        let candidates = std::mem::take(&mut view.decisions);
        if !candidates.is_empty()
            && record.binding.policy["resource"] == "scope"
            && (record.binding.policy["policy"] != json!(policy)
                || engine
                    .restore_paused_scope(&record.binding, || {
                        crate::auth::read_hub_token(&engine.options().hub_home)
                            .is_ok_and(|token| token.as_deref() == Some(self.hub_token()))
                    })
                    .await
                    .is_err())
        {
            return Ok(view);
        }
        let mut issued = Vec::new();
        for p in candidates {
            if policy.actions.contains(&p.action)
                && engine.issue(&record.binding, p.clone()).await.is_ok()
            {
                issued.push(p);
            }
        }
        if !issued.is_empty() {
            view = engine.execution_snapshot_v1(request).await?;
            view.decisions.retain(|p| issued.contains(p));
        }
        Ok(view)
    }

    async fn check_policy(
        &self,
        id: &swarm_core::ids::RunId,
        policy: &Policy,
    ) -> Result<(), AppError> {
        let id = id.clone();
        let binding = self
            .engine()
            .hub()
            .execution_read(move |r| r.by_run(&id))
            .await?
            .ok_or_else(denied)?
            .binding;
        if binding.policy["policy"] != json!(policy) {
            return Err(denied());
        }
        Ok(())
    }

    async fn execute(
        &self,
        name: &str,
        body: &[u8],
        (scope, policy): Grant,
    ) -> Result<Value, AppError> {
        let e = self.engine();
        let (context, reply) = match name {
            AdmitRunRequest::NAME => {
                let r = decode::<AdmitRunRequest>(body)?;

                let inventory: Value = serde_json::from_slice(
                    &std::fs::read(e.options().hub_home.join("resources.json"))
                        .map_err(|_err| denied())?,
                )
                .map_err(|_err| denied())?;
                let bundle = &inventory["repos"][scope.repo_id.as_str()];
                if bundle["policy"] != json!(policy) {
                    return Err(denied());
                }
                let repo = self.repo(&scope.repo_id).await?;
                let approval_ref = r.approval_ref.clone().map(TryInto::try_into).transpose()?;
                // Check before dispatch. Admission revalidates and binds the selected
                // metadata separately from the unchanged prerequisite bundle.
                resolve_scoped_floor(ScopedFloorRequest {
                    hub_home: &e.options().hub_home,
                    repo_path: std::path::Path::new(&repo.path),
                    context: &r.context,
                    policy: &policy,
                    requested: r.rigour.unwrap_or_default(),
                    approval_ref: approval_ref.as_ref(),
                    design_revision: r
                        .design_revision
                        .as_ref()
                        .map(swarm_engine::execution::Identifier::as_str),
                })
                .await?;
                let engine = Arc::clone(e);
                let context = r.context.clone();
                let bundle = bundle.clone();
                // Transport cancellation drops only the join handle.
                let reply = tokio::spawn(async move {
                    let guard = guard::Guard {
                        engine: &engine,
                        policy: &policy,
                    };
                    engine
                        .admit_run_v1(
                            &scope,
                            &r,
                            &policy,
                            "scope",
                            &bundle,
                            (&guard, engine.as_ref()),
                        )
                        .await
                })
                .await
                .map_err(|_err| denied())??;
                (context, reply)
            }
            ExecutionSnapshotRequest::NAME => {
                return Ok(json!(self.scoped_snapshot(&decode(body)?, &policy).await?));
            }
            ExecutionEventsRequest::NAME => {
                let page = decode::<ExecutionEventsRequest>(body)?;
                let reply = match e.execution_events_v1(&page).await {
                    Err(swarm_engine::EngineError::Conflict(_)) => {
                        let request = ExecutionSnapshotRequest {
                            context: page.context.clone(),
                            run_id: page.run_id.clone(),
                        };
                        e.legacy_execution_evidence(&request, &policy, Some(&page))
                            .await?
                            .1
                            .ok_or_else(denied)?
                    }
                    result => result?,
                };
                return Ok(json!(reply));
            }
            RecoverRunRequest::NAME => {
                let r = decode::<RecoverRunRequest>(body)?;
                self.check_policy(&r.run_id, &policy).await?;
                let reply = e.recover_run_v1(&scope, &r).await?;
                (r.context, reply)
            }
            RelayDecisionRequest::NAME => {
                let r = decode::<RelayDecisionRequest>(body)?;
                self.check_policy(&r.run_id, &policy).await?;
                let reply = e.relay_decision_v1(&scope, &r).await?;
                (r.context, reply)
            }
            _ => return Err(denied()),
        };
        if reply.state != ExecutionState::Held {
            e.refresh_execution(&context, &reply.run_id).await?;
        }
        Ok(json!(reply))
    }
}

async fn call<T: Tool>(
    target: &HubMcpTarget,
    h: &HeaderMap,
    args: &Value,
) -> Result<Value, AppError> {
    let body = serde_json::to_vec(args).map_err(|_err| denied())?;
    decode::<T>(&body)?;
    match target {
        HubMcpTarget::Local(s) => {
            s.execute(T::NAME, &body, s.authorize_execution(h, T::NAME, &body)?)
                .await
        }
        HubMcpTarget::Http(c) => Ok(json!(c.scoped::<T::Reply>(h, T::NAME, Some(args)).await?)),
    }
}

async fn dispatch(t: &HubMcpTarget, h: &HeaderMap, p: &Value) -> Result<Value, AppError> {
    let a = &p["arguments"];
    match p["name"].as_str() {
        Some(AdmitRunRequest::NAME) => call::<AdmitRunRequest>(t, h, a).await,
        Some(ExecutionSnapshotRequest::NAME) => call::<ExecutionSnapshotRequest>(t, h, a).await,
        Some(ExecutionEventsRequest::NAME) => call::<ExecutionEventsRequest>(t, h, a).await,
        Some(RecoverRunRequest::NAME) => call::<RecoverRunRequest>(t, h, a).await,
        Some(RelayDecisionRequest::NAME) => call::<RelayDecisionRequest>(t, h, a).await,
        _ => Err(denied()),
    }
}

fn schema(name: &str) -> Value {
    let mut fields = json!({"workspace_id":{},"repo_id":{},"issue_uuid":{},"brief_revision":{},"base_sha":{},"attempt":{"type":"integer","minimum":1},"correlation_id":{},"policy_version":{}});
    if name == AdmitRunRequest::NAME {
        fields["title"] = json!({});
        fields["goal"] = json!({});
    } else {
        fields["run_id"] = json!({});
    }
    if name == ExecutionEventsRequest::NAME {
        fields["after_cursor"] = json!({"type":"integer","minimum":0});
        fields["limit"] = json!({"type":"integer","minimum":1,"maximum":100});
    }
    if matches!(name, RecoverRunRequest::NAME | RelayDecisionRequest::NAME) {
        for k in ["decision_id", "revision", "action", "request_id"] {
            fields[k] = json!({});
        }
        if name == RelayDecisionRequest::NAME {
            fields["approved"] = json!({"type":"boolean"});
            fields["decision_ref"] = json!({});
        }
    }
    let mut required = vec![];
    if let Some(map) = fields.as_object_mut() {
        for (k, v) in map {
            required.push(k.clone());
            if v["type"].is_null() {
                v["type"] = json!("string");
            }
        }
    }
    if name == AdmitRunRequest::NAME {
        fields["rigour"] = json!({"type":"string","enum":["tweak","fast","standard","formal"]});
        fields["approval_ref"] = json!({"type":"string"});
        fields["design_revision"] = json!({"type":"string"});
        fields["predecessor_run_id"] = json!({"type":"string"});
        fields["issue_requirements"] = json!({"type":"object","propertyNames":{"format":"uuid"},"additionalProperties":{"type":"array","items":{"type":"string"}}});
    }
    json!({"name":name,"inputSchema":{"type":"object","properties":fields,"required":required,"additionalProperties":false}})
}

pub(super) async fn message(
    t: &HubMcpTarget,
    h: &HeaderMap,
    list: bool,
    p: &Value,
) -> Result<Value, String> {
    if list {
        let names: Vec<String> = match t {
            HubMcpTarget::Local(s) => s
                .execution_tools(h)
                .map(|names| names.iter().map(ToString::to_string).collect()),
            HubMcpTarget::Http(c) => c.scoped(h, "tools", None).await,
        }
        .map_err(|_err| "execution denied".to_owned())?;
        return Ok(json!({"tools":names.iter().map(|n|schema(n)).collect::<Vec<_>>()}));
    }
    let result = dispatch(t, h, p).await;
    let failed = result.is_err();
    let text = result.map_or_else(|_| "execution denied".to_owned(), |v| v.to_string());
    Ok(json!({"isError":failed,"content":[{"type":"text","text":text}]}))
}
