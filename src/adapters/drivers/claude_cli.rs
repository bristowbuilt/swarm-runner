use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::RwLock;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::adapters::config::default_hub_home;
use crate::adapters::drivers::{
    ActivityEvent, TurnAttachment, TurnOutcome, TurnRequest, looks_like_quota_error,
};
use crate::adapters::platform::{background_std_command, background_tokio_command};
use crate::adapters::provider::ProviderError;
use crate::adapters::secrets::{apply_vault_env_tokio, redact_with_vault_secrets};
use crate::adapters::worktree_cache;
use crate::core::advisor::{AttachmentPromptMeta, format_attachment_context};
use crate::core::providers::Billing;

/// Headless Claude Code CLI driver (`claude -p --output-format stream-json --mcp-config ...`).
/// Gives every worker full workspace tools + our scoped 4-tool board MCP server, and preserves
/// conversation state across board wakeups via `--resume <session_id>`.
#[derive(Debug, Default)]
pub struct ClaudeCliDriver {
    hub_home: RwLock<Option<PathBuf>>,
}

impl ClaudeCliDriver {
    pub fn with_hub_home(hub_home: PathBuf) -> Self {
        Self {
            hub_home: RwLock::new(Some(hub_home)),
        }
    }

    pub fn bind_hub_home(&self, hub_home: &Path) {
        if let Ok(mut guard) = self.hub_home.write() {
            if guard.is_none() {
                *guard = Some(hub_home.to_path_buf());
            }
        }
    }

    fn effective_hub_home(&self) -> PathBuf {
        self.hub_home
            .read()
            .ok()
            .and_then(|g| g.clone())
            .unwrap_or_else(default_hub_home)
    }

    pub async fn run_turn(&self, req: TurnRequest) -> Result<TurnOutcome, ProviderError> {
        let hub_home = self.effective_hub_home();
        let mcp_config_path =
            write_mcp_config(&req.run_dir, &req.member, &req.mcp_url, &req.mcp_token).map_err(
                |err| ProviderError::SpawnFailed {
                    member: req.member.to_string(),
                    reason: format!("failed to write MCP config: {err}"),
                },
            )?;

        let (program, prefix_args) = resolve_claude_binary(&req.acp_command);
        let billing = req.billing;
        let keep_api_key = tokio::task::spawn_blocking(move || {
            claude_keeps_api_key(billing, || claude_login(&program, &prefix_args))
        })
        .await
        .unwrap_or(Ok(false))
        .map_err(|reason| ProviderError::SpawnFailed {
            member: req.member.to_string(),
            reason,
        })?;
        let mut child = build_claude_command(&req, &mcp_config_path, &hub_home, keep_api_key)
            .spawn()
            .map_err(|err| ProviderError::SpawnFailed {
                member: req.member.to_string(),
                reason: format!("failed to spawn `claude`: {err}"),
            })?;

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ProviderError::Transport {
                member: req.member.to_string(),
                reason: "claude stdout pipe unavailable".to_owned(),
            })?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| ProviderError::Transport {
                member: req.member.to_string(),
                reason: "claude stderr pipe unavailable".to_owned(),
            })?;

        let stderr_task = tokio::spawn(read_all_lines(stderr));
        let (session_id, final_text, quota_exhausted) = consume_claude_stream(
            stdout,
            req.resume_session_id.clone(),
            req.activity_tx.as_ref(),
        )
        .await;

        let status = child.wait().await.map_err(|err| ProviderError::Transport {
            member: req.member.to_string(),
            reason: format!("error awaiting claude process: {err}"),
        })?;
        let stderr_text = stderr_task.await.unwrap_or_default();

        if looks_like_quota_error(&stderr_text) || quota_exhausted {
            return Err(ProviderError::QuotaExhausted {
                member: req.member.to_string(),
                model: req.model,
            });
        }

        if !status.success() {
            let detail = if stderr_text.is_empty() {
                final_text.as_str()
            } else {
                stderr_text.as_str()
            };
            let scrubbed = redact_with_vault_secrets(&hub_home, detail);
            return Err(ProviderError::Transport {
                member: req.member.to_string(),
                reason: format!("claude exited with {status}: {scrubbed}"),
            });
        }

        Ok(TurnOutcome {
            session_id,
            final_text,
            quota_exhausted: false,
        })
    }
}

fn resolve_claude_binary(acp_command: &[String]) -> (String, Vec<String>) {
    if let Some((first, rest)) = acp_command.split_first() {
        let trimmed = first.trim();
        if !trimmed.is_empty() {
            return (trimmed.to_owned(), rest.to_vec());
        }
    }
    ("claude".to_owned(), Vec::new())
}

/// Environment variables that make Claude Code bill an API key instead of a subscription.
const CLAUDE_API_KEY_VARS: [&str; 2] = ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"];

/// How Claude Code signs in when no API key is in its environment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClaudeLogin {
    /// A Claude subscription (`claude.ai` sign-in), with its plan when Claude Code reports one.
    Subscription(Option<String>),
    /// Claude Code answered: no subscription is signed in.
    NoSubscription,
}

/// Reads the JSON `claude auth status` prints; `None` if it is not that JSON.
pub fn parse_claude_auth_status(stdout: &str) -> Option<ClaudeLogin> {
    let status = serde_json::from_str::<Value>(stdout).ok()?;
    status.get("loggedIn")?;
    Some(
        if status["loggedIn"] == true && status["authMethod"] == "claude.ai" {
            ClaudeLogin::Subscription(status["subscriptionType"].as_str().map(str::to_owned))
        } else {
            ClaudeLogin::NoSubscription
        },
    )
}

/// Asks `program [prefix…] auth status` how Claude Code signs in, with any API key hidden from
/// it. `None` when it could not be asked or did not answer; that is not remembered. A clear
/// answer is kept for a minute, so a run of turns asks once.
pub fn claude_login(program: &str, prefix_args: &[String]) -> Option<ClaudeLogin> {
    type Cache = std::collections::HashMap<Vec<String>, (std::time::Instant, ClaudeLogin)>;
    static CACHE: std::sync::Mutex<Option<Cache>> = std::sync::Mutex::new(None);
    const FRESH: std::time::Duration = std::time::Duration::from_secs(60);
    let key: Vec<String> = std::iter::once(program.to_owned())
        .chain(prefix_args.iter().cloned())
        .collect();
    if let Ok(cache) = CACHE.lock()
        && let Some((at, login)) = cache.as_ref().and_then(|c| c.get(&key))
        && at.elapsed() < FRESH
    {
        return Some(login.clone());
    }
    let login = ask_claude_auth_status(program, prefix_args)?;
    if let Ok(mut cache) = CACHE.lock() {
        cache
            .get_or_insert_with(Cache::new)
            .insert(key, (std::time::Instant::now(), login.clone()));
    }
    Some(login)
}

fn ask_claude_auth_status(program: &str, prefix_args: &[String]) -> Option<ClaudeLogin> {
    use std::io::Read;
    let mut command = background_std_command(program);
    command
        .args(prefix_args)
        .args(["auth", "status"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for key in CLAUDE_API_KEY_VARS {
        command.env_remove(key);
    }
    let mut child = command.spawn().ok()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let mut stdout = String::new();
    child.stdout.take()?.read_to_string(&mut stdout).ok()?;
    parse_claude_auth_status(&stdout)
}

/// Whether a saved API key reaches Claude Code, from the role's billing and, when that needs it,
/// how Claude Code signs in. API key: always. Subscription: never, and it is an error when
/// Claude Code says no subscription is signed in (no quiet switch to per-use billing). Unset:
/// only when Claude Code says no subscription is signed in.
fn claude_keeps_api_key(
    billing: Option<Billing>,
    login: impl FnOnce() -> Option<ClaudeLogin>,
) -> Result<bool, String> {
    if billing == Some(Billing::ApiKey) {
        return Ok(true);
    }
    let no_subscription = login() == Some(ClaudeLogin::NoSubscription);
    if billing == Some(Billing::Subscription) && no_subscription {
        return Err(
            "this role is set to run on your Claude subscription, but Claude Code is \
                    not signed in to one. Run `claude auth login`, or set the role's billing \
                    to API key."
                .to_owned(),
        );
    }
    Ok(billing.is_none() && no_subscription)
}

/// Prepared Claude CLI invocation with bounded argv, resolved executable path, and stdin payload.
#[derive(Debug)]
pub struct PreparedClaudeCommand {
    /// Configured `tokio::process::Command` with piped stdin and bounded argv (`< 2 KB`).
    pub command: Command,
    /// Exact executable path resolved for spawning (used in spawn-failure diagnostics).
    pub resolved_program: PathBuf,
    /// Prompt payload to write to the child's stdin before flushing and closing stdin.
    pub stdin_payload: String,
    /// Optional scoped file containing `req.system_prompt` passed via `--append-system-prompt-file`.
    pub system_prompt_file: Option<PathBuf>,
}

/// Prepares a bounded-argv Claude CLI command, writing any non-empty `req.system_prompt` to a
/// scoped file (`--append-system-prompt-file <path>`) or folding it into stdin and returning the
/// user prompt in `stdin_payload` so neither prompt is ever placed on argv.
pub fn prepare_claude_command(
    req: &TurnRequest,
    mcp_config_path: &Path,
    hub_home: &Path,
    keep_api_key: bool,
) -> std::io::Result<PreparedClaudeCommand> {
    let _ = (req, mcp_config_path, hub_home, keep_api_key);
    todo!("build bounded-argv Claude command with system-prompt file and stdin payload")
}

/// `keep_api_key`: Claude Code said no subscription is signed in, so a saved key is what it
/// runs on. Otherwise (a subscription, or no clear answer) the key is left out, so nothing is
/// billed per use without that being certain.
fn build_claude_command(
    req: &TurnRequest,
    mcp_config_path: &Path,
    hub_home: &Path,
    keep_api_key: bool,
) -> Command {
    let (program, prefix_args) = resolve_claude_binary(&req.acp_command);
    let mut cmd = background_tokio_command(program);
    cmd.args(prefix_args)
        .current_dir(&req.cwd)
        .arg("-p")
        .arg("--output-format")
        .arg("stream-json")
        .arg("--verbose")
        .arg("--permission-mode")
        .arg("bypassPermissions")
        .arg("--strict-mcp-config")
        .arg("--mcp-config")
        .arg(mcp_config_path);

    if !req.model.trim().is_empty() {
        cmd.arg("--model").arg(req.model.trim());
    }
    if let Some(effort) = req.reasoning_effort {
        cmd.arg("--effort").arg(effort.claude_flag_value());
    }

    if req.role == crate::core::types::RoleId::Scout {
        // A scout gets only the built-in tools that read and search (`--tools` lists built-ins
        // and leaves MCP tools alone), so no shell, edits, subagents or worktrees.
        cmd.arg("--tools").arg("Read,Glob,Grep");
    } else if req.read_only {
        // The Advisor keeps its shell for `git log`-style reads.
        cmd.arg("--disallowedTools")
            .arg("Write,Edit,MultiEdit,NotebookEdit");
    }

    if let Some(session_id) = &req.resume_session_id {
        cmd.arg("--resume").arg(session_id);
        if req.fork_session {
            cmd.arg("--fork-session");
        }
    }
    // The CLI builds its system prompt per invocation and does not store it in the session, so
    // the role prompt goes on every turn, resumed or not.
    if !req.system_prompt.trim().is_empty() {
        cmd.arg("--append-system-prompt").arg(&req.system_prompt);
    }

    let user_prompt = compose_claude_user_prompt(&req.user_message, &req.attachments);
    cmd.arg(user_prompt)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    apply_vault_env_tokio(&mut cmd, hub_home);
    // With an API key in its environment Claude Code bills that key, even when it is signed
    // in to a subscription. A saved key is often there for other tools (pi, omp), so the key is
    // used only when Claude Code has no subscription.
    if !keep_api_key {
        for key in CLAUDE_API_KEY_VARS {
            cmd.env_remove(key);
        }
    }
    worktree_cache::apply_build_cache_env_tokio(&mut cmd, None, &req.cwd);
    cmd
}

async fn read_all_lines(pipe: tokio::process::ChildStderr) -> String {
    let mut reader = BufReader::new(pipe).lines();
    let mut collected = String::new();
    while let Ok(Some(line)) = reader.next_line().await {
        if !collected.is_empty() {
            collected.push('\n');
        }
        collected.push_str(&line);
    }
    collected
}

async fn consume_claude_stream(
    stdout: tokio::process::ChildStdout,
    initial_session: Option<String>,
    activity_tx: Option<&mpsc::UnboundedSender<ActivityEvent>>,
) -> (Option<String>, String, bool) {
    let mut session_id = initial_session;
    let mut final_text = String::new();
    let mut quota_exhausted = false;

    let mut lines = BufReader::new(stdout).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(event) = serde_json::from_str::<Value>(trimmed) {
            if let Some(sid) = event.get("session_id").and_then(Value::as_str) {
                session_id = Some(sid.to_owned());
            }
            if let Some(tx) = activity_tx {
                if let Some(ev) = extract_claude_activity(&event) {
                    let _ = tx.send(ev);
                }
            }
            if event.get("type").and_then(Value::as_str) == Some("result") {
                if let Some(res_text) = event.get("result").and_then(Value::as_str) {
                    res_text.clone_into(&mut final_text);
                }
                if event.get("is_error").and_then(Value::as_bool) == Some(true)
                    && looks_like_quota_error(&final_text)
                {
                    quota_exhausted = true;
                }
            }
        }
    }
    (session_id, final_text, quota_exhausted)
}

fn extract_claude_activity(event: &Value) -> Option<ActivityEvent> {
    if event.get("type").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    let blocks = event
        .pointer("/message/content")
        .and_then(Value::as_array)?;
    for block in blocks {
        if block.get("type").and_then(Value::as_str) == Some("tool_use") {
            let name = block.get("name").and_then(Value::as_str).unwrap_or("tool");
            return Some(ActivityEvent {
                kind: "tool".to_owned(),
                summary: name.to_owned(),
            });
        }
    }
    for block in blocks {
        if block.get("type").and_then(Value::as_str) == Some("text") {
            let text = block.get("text").and_then(Value::as_str)?.trim();
            if !text.is_empty() {
                let preview: String = text.chars().take(80).collect();
                return Some(ActivityEvent {
                    kind: "output".to_owned(),
                    summary: preview,
                });
            }
        }
    }
    None
}

/// Writes a per-worker MCP server configuration invoking `swarm-runner mcp-stdio` with the
/// worker's scoped bearer token.
pub fn write_mcp_config(
    run_dir: &Path,
    member: &crate::core::types::MemberName,
    mcp_url: &str,
    mcp_token: &str,
) -> std::io::Result<PathBuf> {
    let dir = run_dir.join("mcp");
    fs::create_dir_all(&dir)?;
    let abs_dir = crate::adapters::platform::canonicalize(&dir)?;
    let exe = std::env::current_exe()?;
    let cfg = json!({
        "mcpServers": {
            "swarm": {
                "command": exe.to_string_lossy(),
                "args": [
                    "mcp-stdio",
                    "--url",
                    mcp_url,
                    "--token",
                    mcp_token,
                ]
            }
        }
    });
    let path = abs_dir.join(format!("{}.json", member.as_str()));
    fs::write(
        &path,
        serde_json::to_string_pretty(&cfg).unwrap_or_default(),
    )?;
    Ok(path)
}

/// Composes the user prompt passed to Claude CLI, appending persisted attachment disk metadata
/// when attachments are present.
pub fn compose_claude_user_prompt(user_message: &str, attachments: &[TurnAttachment]) -> String {
    if attachments.is_empty() {
        return user_message.to_owned();
    }
    let metas: Vec<AttachmentPromptMeta> = attachments
        .iter()
        .map(|att| AttachmentPromptMeta {
            filename: att.filename.clone(),
            mime_type: att.mime_type.clone(),
            size_bytes: att.size_bytes,
            abs_path: att.path.to_string_lossy().into_owned(),
        })
        .collect();
    let att_context = format_attachment_context(&metas);
    if user_message.trim().is_empty() {
        att_context
    } else {
        format!("{user_message}\n\n{att_context}")
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests assert invariants directly")]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{ClaudeLogin, build_claude_command, parse_claude_auth_status};
    use crate::adapters::drivers::TurnRequest;
    use crate::core::types::{MemberName, RoleId};

    fn args_for(resume: Option<&str>) -> Vec<String> {
        args_as(RoleId::Coordinator, false, resume)
    }

    fn base_request() -> TurnRequest {
        TurnRequest {
            member: MemberName::coordinator(),
            role: RoleId::Coordinator,
            driver: "claude".to_owned(),
            model: "opus".to_owned(),
            acp_command: Vec::new(),
            billing: None,
            cwd: PathBuf::from("/tmp"),
            run_dir: PathBuf::from("/tmp"),
            system_prompt: "ROLE-PROMPT".to_owned(),
            user_message: "next".to_owned(),
            attachments: Vec::new(),
            mcp_url: String::new(),
            mcp_token: String::new(),
            resume_session_id: None,
            fork_session: false,
            read_only: false,
            keep_warm: false,
            reasoning_effort: None,
            activity_tx: None,
        }
    }

    fn args_as(role: RoleId, read_only: bool, resume: Option<&str>) -> Vec<String> {
        let req = TurnRequest {
            role,
            read_only,
            resume_session_id: resume.map(ToOwned::to_owned),
            ..base_request()
        };
        build_claude_command(
            &req,
            Path::new("/tmp/mcp.json"),
            Path::new("/tmp/hub"),
            false,
        )
        .as_std()
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect()
    }

    #[test]
    fn auth_status_tells_a_subscription_from_an_api_key() {
        assert_eq!(
            parse_claude_auth_status(
                r#"{"loggedIn":true,"authMethod":"claude.ai","subscriptionType":"max"}"#
            ),
            Some(ClaudeLogin::Subscription(Some("max".to_owned())))
        );
        for other in [
            r#"{"loggedIn":true,"authMethod":"api_key","apiKeySource":"ANTHROPIC_API_KEY"}"#,
            r#"{"loggedIn":false}"#,
        ] {
            assert_eq!(
                parse_claude_auth_status(other),
                Some(ClaudeLogin::NoSubscription)
            );
        }
        assert_eq!(parse_claude_auth_status("not json"), None);
    }

    fn removes_api_key(keep_api_key: bool) -> bool {
        build_claude_command(
            &base_request(),
            Path::new("/tmp/mcp.json"),
            Path::new("/tmp/hub"),
            keep_api_key,
        )
        .as_std()
        .get_envs()
        .any(|(key, value)| key == "ANTHROPIC_API_KEY" && value.is_none())
    }

    #[test]
    fn the_api_key_reaches_claude_code_only_without_a_subscription() {
        assert!(removes_api_key(false));
        assert!(!removes_api_key(true));
    }

    #[test]
    fn a_role_billing_choice_decides_whether_the_key_is_kept() {
        use super::claude_keeps_api_key;
        use crate::core::providers::Billing::{ApiKey, Subscription};
        let sub = || Some(ClaudeLogin::Subscription(None));
        let none = || Some(ClaudeLogin::NoSubscription);
        let unknown = || None;
        // API key: kept, without asking Claude Code.
        assert_eq!(
            claude_keeps_api_key(Some(ApiKey), || unreachable!("not asked")),
            Ok(true)
        );
        // Subscription: never kept; not signed in is a plain error, not a quiet key.
        assert_eq!(claude_keeps_api_key(Some(Subscription), sub), Ok(false));
        assert_eq!(claude_keeps_api_key(Some(Subscription), unknown), Ok(false));
        let err = claude_keeps_api_key(Some(Subscription), none).unwrap_err();
        assert!(
            err.contains("claude auth login") && err.contains("API key"),
            "{err}"
        );
        // Unset: PR #5's automatic rule.
        assert_eq!(claude_keeps_api_key(None, sub), Ok(false));
        assert_eq!(claude_keeps_api_key(None, unknown), Ok(false));
        assert_eq!(claude_keeps_api_key(None, none), Ok(true));
    }

    /// A stand-in `claude` answering `auth status`, run through `sh` so no file is executed.
    #[cfg(unix)]
    #[test]
    fn claude_is_asked_through_its_launcher_and_failures_are_not_answers() {
        let sub = r#"printf '{"loggedIn":true,"authMethod":"claude.ai","subscriptionType":"max"}'"#;
        let ask = |script: &str| {
            super::claude_login("sh", &["-c".to_owned(), script.to_owned(), "sh".to_owned()])
        };
        assert_eq!(
            ask(sub),
            Some(ClaudeLogin::Subscription(Some("max".to_owned())))
        );
        assert_eq!(
            ask("printf '{\"loggedIn\":false}'"),
            Some(ClaudeLogin::NoSubscription)
        );
        assert_eq!(ask("exit 3"), None);
        assert_eq!(ask("printf 'not json'"), None);
    }

    #[test]
    fn role_prompt_is_sent_on_new_and_resumed_turns() {
        for resume in [None, Some("sess-1")] {
            let args = args_for(resume);
            let at = args.iter().position(|a| a == "--append-system-prompt");
            assert!(at.is_some(), "missing role prompt for {resume:?}: {args:?}");
            let value = at.and_then(|i| args.get(i + 1)).map(String::as_str);
            assert_eq!(value, Some("ROLE-PROMPT"));
        }
        assert!(args_for(Some("sess-1")).contains(&"--resume".to_owned()));
    }

    #[test]
    fn scout_gets_only_read_and_search_tools_while_read_only_advisor_keeps_shell() {
        let value_of = |args: &[String], flag: &str| {
            let at = args.iter().position(|a| a == flag);
            at.and_then(|i| args.get(i + 1)).cloned()
        };
        let scout = args_as(RoleId::Scout, true, None);
        assert_eq!(
            value_of(&scout, "--tools").as_deref(),
            Some("Read,Glob,Grep")
        );
        assert_eq!(value_of(&scout, "--disallowedTools"), None);
        assert!(scout.contains(&"--mcp-config".to_owned()));

        let advisor = args_as(RoleId::Coordinator, true, None);
        assert_eq!(
            value_of(&advisor, "--disallowedTools").as_deref(),
            Some("Write,Edit,MultiEdit,NotebookEdit")
        );
        assert_eq!(value_of(&advisor, "--tools"), None);

        let builder = args_as(RoleId::Builder, false, None);
        assert_eq!(value_of(&builder, "--disallowedTools"), None);
        assert_eq!(value_of(&builder, "--tools"), None);
    }
}
