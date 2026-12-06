//! Local web board: single-file UI, live `/ws` event stream, owner post/approve APIs and a
//! flag-only screenshot server. Merged into `build_mcp_router`.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::broadcast::error::RecvError;

use crate::adapters::broker::{BrokerError, BrokerEvent, SwarmBroker};
use crate::adapters::ui_override::{board_page_route, ui_dir_from_env};
use crate::core::error::CoreError;
use crate::core::mentions::{ScreenshotFlag, parse_post_signals};
use crate::core::pdd::SignOffMode;
use crate::core::types::{MemberName, Seq};

const INDEX_HTML: &str = include_str!("../../ui/index.html");

pub fn routes(broker: Arc<SwarmBroker>) -> Router {
    Router::new()
        .route("/", board_page_route(ui_dir_from_env(), INDEX_HTML))
        .route("/ws", get(ws_handler))
        .route("/api/plan", get(plan_handler))
        .route("/api/human/post", post(human_post))
        .route("/api/pdd/approve", post(pdd_approve))
        .route("/api/workers/kill", post(worker_kill))
        .route("/api/workers/model", post(worker_model))
        .route("/api/screenshot/{seq}/{idx}", get(screenshot))
        .with_state(broker)
}

type Broker = State<Arc<SwarmBroker>>;

fn event_json(ev: BrokerEvent) -> Value {
    match ev {
        BrokerEvent::PostCreated(p) => json!({ "type": "post_created", "post": p }),
        BrokerEvent::WorkerAdded(w) => json!({ "type": "worker_added", "worker": {
            "name": w.name, "role": w.role, "brief": w.brief, "model": w.model,
            "workspace_path": w.workspace_path, "brief_seq": w.brief_seq,
            "fork_from": w.fork_from } }),
        BrokerEvent::WorkerKilled { name } => json!({ "type": "worker_killed", "name": name }),
        BrokerEvent::ModelSwitched { name, model } => {
            json!({ "type": "model_switched", "name": name, "model": model })
        }
        BrokerEvent::WorkerActivity {
            member,
            kind,
            summary,
        } => {
            json!({ "type": "worker_activity", "member": member, "kind": kind, "summary": summary })
        }
        BrokerEvent::PlanUpdated(plan) => json!({ "type": "plan_updated", "plan": plan }),
        BrokerEvent::EscalationRequested(esc) => {
            json!({ "type": "escalation_requested", "escalation": esc })
        }
    }
}

async fn ws_handler(ws: WebSocketUpgrade, State(broker): Broker) -> Response {
    ws.on_upgrade(move |socket| ws_stream(socket, broker))
}

async fn ws_stream(mut socket: WebSocket, broker: Arc<SwarmBroker>) {
    const PING_INTERVAL: Duration = Duration::from_secs(20);
    const PONG_TIMEOUT: Duration = Duration::from_secs(60);

    let mut rx = broker.subscribe_events();
    let mut heartbeat = tokio::time::interval(PING_INTERVAL);
    heartbeat.tick().await;
    let mut last_alive = tokio::time::Instant::now();

    loop {
        tokio::select! {
            _ = heartbeat.tick() => {
                if last_alive.elapsed() > PONG_TIMEOUT {
                    break;
                }
                if socket.send(Message::Ping(axum::body::Bytes::from_static(b"hb"))).await.is_err() {
                    break;
                }
            }
            ev = rx.recv() => match ev {
                Ok(ev) => {
                    if socket.send(Message::Text(event_json(ev).to_string().into())).await.is_err() {
                        break;
                    }
                }
                Err(RecvError::Lagged(_)) => {
                    // Signal client to resync from /board.
                    let hint = json!({ "type": "resync" }).to_string();
                    if socket.send(Message::Text(hint.into())).await.is_err() {
                        break;
                    }
                }
                Err(RecvError::Closed) => break,
            },
            msg = socket.recv() => match msg {
                Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                Some(Ok(Message::Pong(_) | Message::Text(_) | Message::Binary(_))) => {
                    last_alive = tokio::time::Instant::now();
                }
                Some(Ok(Message::Ping(payload))) => {
                    last_alive = tokio::time::Instant::now();
                    if socket.send(Message::Pong(payload)).await.is_err() {
                        break;
                    }
                }
            },
        }
    }
}

async fn plan_handler(State(broker): Broker) -> Json<Value> {
    let plan = tokio::fs::read(broker.run_dir().join("plan.json")).await;
    Json(
        plan.ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or(Value::Null),
    )
}

#[derive(Deserialize)]
struct HumanPost {
    channel: Option<String>,
    text: String,
}

async fn human_post(State(broker): Broker, Json(body): Json<HumanPost>) -> Response {
    let trimmed = body.text.trim();
    if trimmed.is_empty() {
        return (StatusCode::BAD_REQUEST, "text must not be empty").into_response();
    }
    let sig = parse_post_signals(&body.text);
    let final_text =
        if sig.member_mentions.is_empty() && sig.channel_mentions.is_empty() && !sig.mentions_all {
            format!("@coordinator {trimmed}")
        } else {
            body.text
        };
    let owner = MemberName::parse_any("owner");
    let post = owner
        .map_err(BrokerError::from)
        .and_then(|o| broker.post_message(&o, body.channel.as_deref(), &final_text));
    match post {
        Ok(p) => Json(p).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct Approve {
    spec_id: String,
    approver: Option<String>,
}

async fn pdd_approve(State(broker): Broker, Json(body): Json<Approve>) -> Response {
    let approver = body.approver.unwrap_or_else(|| "owner".to_owned());
    match broker.approve_invariants(&body.spec_id, SignOffMode::Interactive, approver) {
        Ok(spec) => Json(spec).into_response(),
        Err(BrokerError::Core(CoreError::PddSpecNotFound { .. })) => {
            StatusCode::NOT_FOUND.into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct WorkerKillReq {
    name: String,
}

async fn worker_kill(State(broker): Broker, Json(body): Json<WorkerKillReq>) -> Response {
    match broker.kill_worker(&MemberName::coordinator(), &body.name) {
        Ok(()) => Json(json!({ "status": "killed", "name": body.name.trim() })).into_response(),
        Err(BrokerError::Core(CoreError::MemberNotFound { .. })) => (
            StatusCode::NOT_FOUND,
            format!("member '{}' not found", body.name),
        )
            .into_response(),
        Err(BrokerError::Core(
            e @ (CoreError::PermissionDenied { .. }
            | CoreError::MemberKilled { .. }
            | CoreError::InvalidMemberName { .. }
            | CoreError::InvalidConfig(_)),
        )) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct WorkerModelReq {
    name: String,
    model: String,
}

async fn worker_model(State(broker): Broker, Json(body): Json<WorkerModelReq>) -> Response {
    let target = match MemberName::parse_any(&body.name) {
        Ok(name) => name,
        Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };
    if body.model.trim().is_empty() {
        return (StatusCode::BAD_REQUEST, "model must not be empty").into_response();
    }
    match broker.switch_model(
        &MemberName::coordinator(),
        Some(target.as_str()),
        &body.model,
    ) {
        Ok(member) => Json(member).into_response(),
        Err(BrokerError::Core(CoreError::MemberNotFound { .. })) => (
            StatusCode::NOT_FOUND,
            format!("member '{target}' not found"),
        )
            .into_response(),
        Err(BrokerError::Core(e @ CoreError::MemberBusy { .. })) => {
            (StatusCode::CONFLICT, e.to_string()).into_response()
        }
        Err(BrokerError::Core(
            e @ (CoreError::MemberKilled { .. }
            | CoreError::PermissionDenied { .. }
            | CoreError::InvalidMemberName { .. }
            | CoreError::InvalidConfig(_)),
        )) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// Serves only the `idx`-th `Screenshot:` flag of post `seq`, and only if it is a safe image path.
async fn screenshot(State(broker): Broker, Path((seq, idx)): Path<(String, String)>) -> Response {
    let not_found = || StatusCode::NOT_FOUND.into_response();
    let (Ok(seq), Ok(idx)) = (seq.parse::<u64>(), idx.parse::<usize>()) else {
        return not_found();
    };
    // Read-only: viewing a screenshot must not move anyone's read position.
    let flag = broker
        .post_at(Seq(seq))
        .ok()
        .flatten()
        .and_then(|p| p.signals.screenshots.into_iter().nth(idx))
        .filter(ScreenshotFlag::is_servable_image);
    let Some(flag) = flag else {
        return not_found();
    };
    // Resolve symlinks first, so the image check applies to the file actually served.
    let Ok(real) = tokio::fs::canonicalize(&flag.path).await else {
        return not_found();
    };
    let real = ScreenshotFlag {
        path: real.to_string_lossy().into_owned(),
        caption: flag.caption,
    };
    if !real.is_servable_image() {
        return not_found();
    }
    let mime = match real
        .path
        .rsplit('.')
        .next()
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("png") => "image/png",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        _ => "image/jpeg",
    };
    match tokio::fs::read(&real.path).await {
        Ok(bytes) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, HeaderValue::from_static(mime)),
                (
                    header::X_CONTENT_TYPE_OPTIONS,
                    HeaderValue::from_static("nosniff"),
                ),
                (
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("private, max-age=3600"),
                ),
            ],
            bytes,
        )
            .into_response(),
        Err(_) => not_found(),
    }
}
