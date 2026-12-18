//! `AgentMcpServer`: one local JSON-RPC 2.0 MCP endpoint per run (`127.0.0.1:0`, HTTP POST).
//!
//! Every request carries a member bearer token, verified against `MemberSessionRow` in the
//! run's `RunStore`. Tools are filtered by role and blindness in both `tools/list` and
//! `tools/call`: a blind judge sees only `submit_blind_findings`; no member, the coordinator
//! included, has a gate-waiving tool (owners decide through decision cards). Every tool, the
//! board included, works only while the member's own turn is running (tokens are stable per
//! member, so an idle token is worthless); submissions are handed to that turn's handler.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{Value, json};
use swarm_core::ids::{MemberName, RunId};
use swarm_core::types::{MemberRecord, RoleId, VerifierLens};
use swarm_drivers::DriverExecutor;
use swarm_store::{MemberSessionRow, RunStore};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use crate::error::EngineError;
use crate::mcp_http::{MCP_TOKEN_ENV, MCP_URL_ENV, read_request, write_response};
use crate::mcp_schema::{format_validation_error, tool_input_schema};
use crate::prompts::{
    AuditReply, BuildReply, DiffReviewReply, ExceptionReply, JudgeReply, PlanReply,
    PlanReviewReply, SUBMIT_AUDIT_VERDICTS, SUBMIT_BLIND_FINDINGS, SUBMIT_BUILD,
    SUBMIT_DIFF_SIGNOFF, SUBMIT_PLAN, SUBMIT_PLAN_REVIEW, SUBMIT_SPEC, SUBMIT_SPEC_VERDICT,
    SpecReply, SpecVerdictReply, parse_reply,
};
use crate::time::now_utc;

const POST_MESSAGE: &str = "post_message";
const READ_MESSAGES: &str = "read_messages";
/// Coordinator exception tools; a call is submitted as `{"action": <tool>, ...arguments}`.
const COORDINATOR_ACTIONS: [&str; 6] = [
    "retry_ticket",
    "respec_ticket",
    "cancel_ticket",
    "append_tickets",
    "request_gate_override",
    "escalate",
];

/// `(tool, description)` of every tool the endpoint knows.
const TOOL_DOCS: [(&str, &str); 16] = [
    (POST_MESSAGE, "Post {channel, body} to the run board."),
    (
        READ_MESSAGES,
        "Read board messages: {channel?, after_seq?}.",
    ),
    (
        SUBMIT_PLAN,
        "Submit the ticket DAG: {tickets: [{id, title, goal, owned_paths, depends_on, acceptance_scenarios}]}.",
    ),
    (
        SUBMIT_PLAN_REVIEW,
        "Audit the proposed ticket DAG: {verdict: \"approve\"|\"revise\", feedback?: \"...\"}.",
    ),
    (
        "retry_ticket",
        "Restart an in-progress ticket: {ticket_id}.",
    ),
    (
        "respec_ticket",
        "Supersede a defective/unsatisfiable spec and return the ticket to @spec-author: {ticket_id, reason}.",
    ),
    (
        "cancel_ticket",
        "Cancel a ticket and its dependents: {ticket_id}.",
    ),
    (
        "append_tickets",
        "Append follow-up tickets: {tickets: [...]}.",
    ),
    (
        "request_gate_override",
        "Ask the OWNER to decide on a gate: {gate_id, reason}.",
    ),
    ("escalate", "Hand an exception to the owner: {reason}."),
    (
        SUBMIT_SPEC,
        "Submit the spec: {test_paths: [...], non_goals: [...]}.",
    ),
    (SUBMIT_BUILD, "Finish the build: {summary}."),
    (
        SUBMIT_SPEC_VERDICT,
        "3-point verdict: {correctness, simplicity, scope_fit, reviewed_files: [...]}; each axis \"pass\" or {\"revise\": \"...\"}.",
    ),
    (
        SUBMIT_DIFF_SIGNOFF,
        "Sign off the pinned commit: {approved, summary, reviewed_files: [...]}.",
    ),
    (
        SUBMIT_BLIND_FINDINGS,
        "Blind findings: {findings: [{severity: P0|P1|P2, file_path, summary}], reviewed_files: [...]}.",
    ),
    (
        SUBMIT_AUDIT_VERDICTS,
        "Audit: {verdicts: [{finding_id, verdict: confirmed|false_positive|out_of_scope, note}]}.",
    ),
];

/// Tools `record` may list and call.
pub(crate) fn allowed_tools(record: &MemberRecord) -> Vec<&'static str> {
    if record.blinded || record.lens == Some(VerifierLens::BlindJudge) {
        return vec![SUBMIT_BLIND_FINDINGS];
    }
    let mut tools = vec![POST_MESSAGE, READ_MESSAGES];
    match (record.role, record.lens) {
        (RoleId::Coordinator, _) => {
            tools.push(SUBMIT_PLAN);
            tools.extend(COORDINATOR_ACTIONS);
        }
        (RoleId::SpecAuthor, _) => tools.push(SUBMIT_SPEC),
        (RoleId::Builder, _) => tools.push(SUBMIT_BUILD),
        (RoleId::Verifier, Some(VerifierLens::PlanReview)) => tools.push(SUBMIT_PLAN_REVIEW),
        (RoleId::Verifier, Some(VerifierLens::SpecReview)) => tools.push(SUBMIT_SPEC_VERDICT),
        (RoleId::Verifier, Some(VerifierLens::DiffReview)) => tools.push(SUBMIT_DIFF_SIGNOFF),
        (RoleId::Verifier, Some(VerifierLens::TraceAudit)) => tools.push(SUBMIT_AUDIT_VERDICTS),
        (RoleId::Verifier, _) => {}
    }
    tools
}

/// Checks a submission against its typed contract so the agent gets the error immediately.
fn validate_submission(tool: &str, value: &Value) -> Result<(), EngineError> {
    let v = Some(value);
    match tool {
        SUBMIT_PLAN => parse_reply::<PlanReply>(v, "").map(drop),
        SUBMIT_PLAN_REVIEW => parse_reply::<PlanReviewReply>(v, "").map(drop),
        SUBMIT_SPEC => parse_reply::<SpecReply>(v, "").map(drop),
        SUBMIT_BUILD => parse_reply::<BuildReply>(v, "").map(drop),
        SUBMIT_SPEC_VERDICT => parse_reply::<SpecVerdictReply>(v, "").map(drop),
        SUBMIT_DIFF_SIGNOFF => parse_reply::<DiffReviewReply>(v, "").map(drop),
        SUBMIT_BLIND_FINDINGS => parse_reply::<JudgeReply>(v, "").map(drop),
        SUBMIT_AUDIT_VERDICTS => parse_reply::<AuditReply>(v, "").map(drop),
        _ => parse_reply::<ExceptionReply>(v, "").map(drop),
    }
}

struct McpState {
    run_id: RunId,
    store: RunStore,
    driver: Option<Arc<dyn DriverExecutor>>,
    active: Mutex<HashSet<MemberName>>,
    submissions: Mutex<HashMap<MemberName, Value>>,
}

impl std::fmt::Debug for McpState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpState")
            .field("run_id", &self.run_id)
            .finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The run's MCP endpoint plus its private per-member config files.
#[derive(Debug)]
pub(crate) struct AgentMcpServer {
    addr: SocketAddr,
    scratch_dir: PathBuf,
    bridge_command: Vec<String>,
    state: Arc<McpState>,
    task: JoinHandle<()>,
}

impl AgentMcpServer {
    /// Binds `127.0.0.1:0` and creates a fresh private config dir under `scratch_root` (stale
    /// dirs of the same run, left by a crash, are removed first).
    /// `bridge_command` (program + args) is what agent CLIs launch as their stdio MCP server.
    #[cfg(test)]
    pub(crate) async fn start(
        run_id: RunId,
        store: RunStore,
        scratch_root: &Path,
        bridge_command: Vec<String>,
    ) -> Result<Self, EngineError> {
        Self::start_with_driver(run_id, store, None, scratch_root, bridge_command).await
    }

    /// Like [`Self::start`], also reporting every authenticated MCP call as activity to `driver`.
    pub(crate) async fn start_with_driver(
        run_id: RunId,
        store: RunStore,
        driver: Option<Arc<dyn DriverExecutor>>,
        scratch_root: &Path,
        bridge_command: Vec<String>,
    ) -> Result<Self, EngineError> {
        if bridge_command.first().is_none_or(|p| p.trim().is_empty()) {
            return Err(EngineError::InvalidInput(
                "empty MCP bridge command".to_owned(),
            ));
        }
        tokio::fs::create_dir_all(scratch_root).await?;
        purge_stale_dirs(scratch_root, &run_id).await?;
        let scratch_dir =
            swarm_sandbox::platform::create_private_dir(scratch_root, run_id.as_str())?;
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let addr = listener.local_addr()?;
        let state = Arc::new(McpState {
            run_id,
            store,
            driver,
            active: Mutex::new(HashSet::new()),
            submissions: Mutex::new(HashMap::new()),
        });
        let accept_state = Arc::clone(&state);
        let task = tokio::spawn(async move {
            while let Ok((stream, _peer)) = listener.accept().await {
                tokio::spawn(serve(stream, Arc::clone(&accept_state)));
            }
        });
        Ok(Self {
            addr,
            scratch_dir,
            bridge_command,
            state,
            task,
        })
    }

    pub(crate) fn url(&self) -> String {
        format!("http://{}/mcp", self.addr)
    }

    /// Config path of `member` (whether or not written yet).
    pub(crate) fn config_path(&self, member: &MemberName) -> PathBuf {
        self.scratch_dir.join(format!("{member}.json"))
    }

    /// Writes `member`'s `0600` `{"mcpServers": {"swarm": {...}}}` file (the
    /// `swarm_drivers::mcp::McpServer` schema) and returns its path.
    pub(crate) async fn write_member_config(
        &self,
        row: &MemberSessionRow,
    ) -> Result<PathBuf, EngineError> {
        let path = self.config_path(&row.record.name);
        let doc = json!({"mcpServers": {"swarm": {
            "command": self.bridge_command.first(),
            "args": self.bridge_command.get(1..).unwrap_or_default(),
            "env": {MCP_URL_ENV: self.url(), MCP_TOKEN_ENV: row.auth_token},
        }}});
        let bytes = serde_json::to_vec_pretty(&doc)?;
        let target = path.clone();
        tokio::task::spawn_blocking(move || write_private(&target, &bytes))
            .await
            .map_err(|e| EngineError::InvalidInput(format!("config writer panicked: {e}")))??;
        Ok(path)
    }

    /// Opens `member`'s submission window (clearing any stale submission).
    pub(crate) fn begin_turn(&self, member: &MemberName) {
        lock(&self.state.submissions).remove(member);
        lock(&self.state.active).insert(member.clone());
    }

    /// Closes the window and returns what the member submitted, if anything.
    pub(crate) fn end_turn(&self, member: &MemberName) -> Option<Value> {
        lock(&self.state.active).remove(member);
        lock(&self.state.submissions).remove(member)
    }

    /// Stops serving and removes every config file.
    pub(crate) async fn shutdown(&self) {
        self.task.abort();
        if let Err(err) = tokio::fs::remove_dir_all(&self.scratch_dir).await {
            tracing::debug!(%err, "MCP scratch dir already gone");
        }
    }
}

impl Drop for AgentMcpServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Removes `<scratch_root>/<run-id>-*` (private dirs get a unique suffix).
async fn purge_stale_dirs(scratch_root: &Path, run_id: &RunId) -> Result<(), EngineError> {
    let prefix = format!("{run_id}-");
    let mut entries = tokio::fs::read_dir(scratch_root).await?;
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == run_id.as_str() || name.starts_with(&prefix) {
            tokio::fs::remove_dir_all(entry.path()).await?;
        }
    }
    Ok(())
}

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut file = opts.open(path)?;
    file.write_all(bytes)?;
    #[cfg(unix)]
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    Ok(())
}

async fn serve(mut stream: TcpStream, state: Arc<McpState>) {
    let (status, body) = match read_request(&mut stream).await {
        Ok(req) if req.method != "POST" || req.path != "/mcp" => (404, String::new()),
        Ok(req) => respond(&state, req.bearer.as_deref(), &req.body).await,
        Err(err) => (400, err.to_string()),
    };
    if let Err(err) = write_response(&mut stream, status, &body).await {
        tracing::debug!(%err, "MCP client went away");
    }
}

async fn respond(state: &McpState, bearer: Option<&str>, body: &[u8]) -> (u16, String) {
    let member = match bearer {
        Some(token) => state.store.get_member_by_token(token).await.ok().flatten(),
        None => None,
    };
    let Some(member) = member else {
        return (401, String::new());
    };
    // Any authenticated MCP request from an active member counts as turn activity so the
    // driver's inactivity watchdog resets.
    if lock(&state.active).contains(&member.record.name)
        && let Some(driver) = &state.driver
    {
        driver.touch_activity(&state.run_id, &member.record.name);
    }
    let Ok(msg) = serde_json::from_slice::<Value>(body) else {
        return (
            200,
            rpc_error(&Value::Null, -32700, "parse error").to_string(),
        );
    };
    let Some(id) = msg.get("id").cloned() else {
        return (202, String::new());
    };
    let method = msg
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let reply = match method {
        "initialize" => Ok(json!({
            "protocolVersion": params.get("protocolVersion").cloned().unwrap_or(json!("2025-03-26")),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "swarm-runner", "version": env!("CARGO_PKG_VERSION")},
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(list_tools(&member.record)),
        "tools/call" => call_tool(state, &member.record, &params).await,
        _ => Err((-32601, format!("method not found: {method}"))),
    };
    let doc = match reply {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err((code, message)) => rpc_error(&id, code, &message),
    };
    (200, doc.to_string())
}

fn rpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn list_tools(record: &MemberRecord) -> Value {
    let allowed = allowed_tools(record);
    let tools: Vec<Value> = TOOL_DOCS
        .iter()
        .filter(|(name, _)| allowed.contains(name))
        .map(|(name, doc)| {
            json!({
                "name": name,
                "description": doc,
                "inputSchema": tool_input_schema(name),
            })
        })
        .collect();
    json!({ "tools": tools })
}

fn tool_doc(name: &str) -> &'static str {
    TOOL_DOCS
        .iter()
        .find(|(n, _)| *n == name)
        .map_or("", |(_, doc)| *doc)
}

fn text_result(text: impl Into<String>) -> Value {
    json!({"content": [{"type": "text", "text": text.into()}]})
}

async fn call_tool(
    state: &McpState,
    record: &MemberRecord,
    params: &Value,
) -> Result<Value, (i64, String)> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !allowed_tools(record).contains(&name) {
        return Err((
            -32601,
            format!("tool '{name}' is not available to @{}", record.name),
        ));
    }
    if !lock(&state.active).contains(&record.name) {
        return Err((-32600, format!("@{} has no running turn", record.name)));
    }
    let mut args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let arg = |key: &str| args.get(key).and_then(Value::as_str).map(str::to_owned);
    let invalid = |e: EngineError| (-32602, e.to_string());
    match name {
        POST_MESSAGE => {
            let (channel, body) = (
                arg("channel").unwrap_or_else(|| "all".to_owned()),
                arg("body"),
            );
            let body = body.ok_or((-32602, "missing 'body'".to_owned()))?;
            let seq = state
                .store
                .post_message(&channel, record.name.as_str(), &body, &now_utc())
                .await
                .map_err(|e| invalid(e.into()))?;
            Ok(text_result(format!("posted #{seq} to {channel}")))
        }
        READ_MESSAGES => {
            let after = args.get("after_seq").and_then(Value::as_i64);
            let msgs = state
                .store
                .list_messages(arg("channel").as_deref(), after)
                .await
                .map_err(|e| invalid(e.into()))?;
            let text = serde_json::to_string(&msgs).map_err(|e| invalid(e.into()))?;
            Ok(text_result(text))
        }
        _ => {
            if COORDINATOR_ACTIONS.contains(&name)
                && let Some(obj) = args.as_object_mut()
            {
                obj.insert("action".to_owned(), json!(name));
            }
            validate_submission(name, &args).map_err(|e| {
                (
                    -32602,
                    format_validation_error(name, tool_doc(name), &args, &e),
                )
            })?;
            lock(&state.submissions).insert(record.name.clone(), args);
            Ok(text_result(format!(
                "{name} accepted for run {}",
                state.run_id
            )))
        }
    }
}
