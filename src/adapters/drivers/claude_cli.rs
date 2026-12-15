use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::RwLock;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::adapters::config::{default_hub_home, load_or_detect_project_config};
use crate::adapters::drivers::{
    ActivityEvent, TurnAttachment, TurnOutcome, TurnRequest, looks_like_quota_error,
};
use crate::adapters::platform::{
    background_std_command, canonicalize, configure_background_tokio_command, format_spawn_error,
    resolve_command_for_execution, write_file_atomic,
};
use crate::adapters::provider::ProviderError;
use crate::adapters::secrets::{apply_vault_env_tokio, redact_with_vault_secrets};
use crate::adapters::worktree_cache;
use crate::core::advisor::{AttachmentPromptMeta, format_attachment_context};
use crate::core::providers::Billing;
use crate::core::types::{MemberName, RoleId};

/// Headless Claude Code CLI driver (`claude -p --output-format stream-json --mcp-config ...`).
/// Gives every worker full workspace tools + our scoped board MCP server, delivers prompts over
/// stdin with bounded argv, and preserves conversation state across wakeups via `--resume`.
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
        if let Ok(mut guard) = self.hub_home.write()
            && guard.is_none()
        {
            *guard = Some(hub_home.to_path_buf());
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
        let member_name = req.member.to_string();
        let spawn_err = |reason: String| ProviderError::SpawnFailed {
            member: member_name.clone(),
            reason,
        };
        let transport_err = |reason: String| ProviderError::Transport {
            member: member_name.clone(),
            reason,
        };
        let mcp_config_path =
            write_mcp_config(&req.run_dir, &req.member, &req.mcp_url, &req.mcp_token)
                .map_err(|err| spawn_err(format!("failed to write MCP config: {err}")))?;

        let (program, prefix_args) = resolve_claude_binary(&req.acp_command);
        let billing = req.billing;
        let login_program = program.clone();
        let keep_api_key = tokio::task::spawn_blocking(move || {
            claude_keeps_api_key(billing, || claude_login(&login_program, &prefix_args))
        })
        .await
        .unwrap_or(Ok(false))
        .map_err(&spawn_err)?;

        let mut prepared = prepare_claude_command(&req, &mcp_config_path, &hub_home, keep_api_key)
            .map_err(|err| spawn_err(format!("failed to prepare claude command: {err}")))?;
        let mut child = prepared.command.spawn().map_err(|err| {
            spawn_err(format_spawn_error(
                &program,
                &prepared.resolved_program,
                &err,
            ))
        })?;

        let stdin = take_pipe(child.stdin.take(), &member_name, "stdin")?;
        let stdout = take_pipe(child.stdout.take(), &member_name, "stdout")?;
        let stderr = take_pipe(child.stderr.take(), &member_name, "stderr")?;

        let stdin_task = tokio::spawn(write_and_close_stdin(stdin, prepared.stdin_payload));
        let stderr_task = tokio::spawn(read_all_lines(stderr));
        let (session_id, final_text, quota_exhausted) = consume_claude_stream(
            stdout,
            req.resume_session_id.clone(),
            req.activity_tx.as_ref(),
        )
        .await;

        let status = child
            .wait()
            .await
            .map_err(|err| transport_err(format!("error awaiting claude process: {err}")))?;
        let stdin_res = stdin_task.await.unwrap_or(Ok(()));
        let stderr_text = stderr_task.await.unwrap_or_default();

        if looks_like_quota_error(&stderr_text) || quota_exhausted {
            return Err(ProviderError::QuotaExhausted {
                member: member_name,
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
            return Err(transport_err(format!(
                "claude exited with {status}: {scrubbed}"
            )));
        }
        if let Err(err) = stdin_res {
            return Err(transport_err(format!(
                "failed writing prompt to claude stdin: {err}"
            )));
        }
        Ok(TurnOutcome {
            session_id,
            final_text,
            quota_exhausted: false,
        })
    }
}

fn take_pipe<T>(pipe: Option<T>, member: &str, name: &str) -> Result<T, ProviderError> {
    pipe.ok_or_else(|| ProviderError::Transport {
        member: member.to_owned(),
        reason: format!("claude {name} pipe unavailable"),
    })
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
/// scoped file (`--append-system-prompt-file <path>`) and returning the user prompt in
/// `stdin_payload` so neither prompt is ever placed on argv.
///
/// `keep_api_key`: Claude Code said no subscription is signed in, so a saved key is what it runs
/// on. Otherwise (a subscription, or no clear answer) the key is left out, so nothing is billed
/// per use without that being certain.
///
/// A scout and a blind council member
/// ([`crate::core::council::is_blind_council_member`] of `req.member`) get `--tools
/// Read,Glob,Grep`: no shell, edits, subagents or worktrees, while MCP tools stay available. Any
/// other read-only turn, such as the Advisor's, keeps its shell and loses only the edit tools.
///
/// Slice A outline: only scouts get `--tools Read,Glob,Grep` until implemented.
pub fn prepare_claude_command(
    req: &TurnRequest,
    mcp_config_path: &Path,
    hub_home: &Path,
    keep_api_key: bool,
) -> std::io::Result<PreparedClaudeCommand> {
    let (program, acp_prefix_args) = resolve_claude_binary(&req.acp_command);
    let (resolved_program, shim_prefix_args) = resolve_command_for_execution(OsStr::new(&program));
    let mut cmd = Command::new(&resolved_program);
    configure_background_tokio_command(&mut cmd);
    cmd.args(shim_prefix_args)
        .args(acp_prefix_args)
        .current_dir(&req.cwd)
        .args([
            "-p",
            "--output-format",
            "stream-json",
            "--verbose",
            "--permission-mode",
            "bypassPermissions",
            "--strict-mcp-config",
            "--mcp-config",
        ])
        .arg(mcp_config_path);

    if !req.model.trim().is_empty() {
        cmd.arg("--model").arg(req.model.trim());
    }
    if let Some(effort) = req.reasoning_effort {
        cmd.arg("--effort").arg(effort.claude_flag_value());
    }
    if req.role == RoleId::Scout {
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

    // The CLI builds its system prompt per invocation and does not persist it across `--resume`,
    // so write the role prompt to a per-member file and pass `--append-system-prompt-file`.
    let system_prompt_file = if req.system_prompt.trim().is_empty() {
        None
    } else {
        let path = write_system_prompt_file(&req.run_dir, &req.member, &req.system_prompt)?;
        cmd.arg("--append-system-prompt-file").arg(&path);
        Some(path)
    };

    let stdin_payload = compose_claude_user_prompt(&req.user_message, &req.attachments);
    cmd.stdin(Stdio::piped())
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
    let project_config = load_or_detect_project_config(&req.cwd).ok();
    worktree_cache::apply_build_cache_env_tokio(
        &mut cmd,
        project_config.as_ref().map(|cfg| &cfg.cache),
        &req.cwd,
    );

    Ok(PreparedClaudeCommand {
        command: cmd,
        resolved_program,
        stdin_payload,
        system_prompt_file,
    })
}

fn write_system_prompt_file(
    run_dir: &Path,
    member: &MemberName,
    system_prompt: &str,
) -> std::io::Result<PathBuf> {
    let dir = run_dir.join("prompts");
    fs::create_dir_all(&dir)?;
    let abs_dir = canonicalize(&dir)?;
    let path = abs_dir.join(format!("{}.system.txt", member.as_str()));
    write_file_atomic(&path, system_prompt.as_bytes())?;
    Ok(path)
}

fn is_broken_pipe(err: &std::io::Error) -> bool {
    #[cfg(windows)]
    if matches!(err.raw_os_error(), Some(109 | 232)) {
        return true;
    }
    err.kind() == ErrorKind::BrokenPipe
}

fn ignore_broken_pipe(res: std::io::Result<()>) -> std::io::Result<bool> {
    match res {
        Ok(()) => Ok(true),
        Err(err) if is_broken_pipe(&err) => Ok(false),
        Err(err) => Err(err),
    }
}

pub(super) async fn write_and_close_stdin(
    mut stdin: tokio::process::ChildStdin,
    payload: String,
) -> std::io::Result<()> {
    if ignore_broken_pipe(stdin.write_all(payload.as_bytes()).await)?
        && ignore_broken_pipe(stdin.flush().await)?
    {
        ignore_broken_pipe(stdin.shutdown().await)?;
    }
    drop(stdin);
    Ok(())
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
            if let Some(tx) = activity_tx
                && let Some(ev) = extract_claude_activity(&event)
            {
                let _ = tx.send(ev);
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
    member: &MemberName,
    mcp_url: &str,
    mcp_token: &str,
) -> std::io::Result<PathBuf> {
    let dir = run_dir.join("mcp");
    fs::create_dir_all(&dir)?;
    let abs_dir = canonicalize(&dir)?;
    let exe = std::env::current_exe()?;
    let cfg = json!({
        "mcpServers": {
            "swarm": {
                "command": exe.to_string_lossy(),
                "args": ["mcp-stdio", "--url", mcp_url, "--token", mcp_token]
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
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "unit tests assert invariants directly"
)]
mod tests {
    use std::fs;
    use std::path::Path;
    use tempfile::TempDir;

    use super::{
        ClaudeLogin, PreparedClaudeCommand, claude_keeps_api_key, parse_claude_auth_status,
        prepare_claude_command,
    };
    use crate::adapters::drivers::TurnRequest;
    use crate::core::providers::Billing::{ApiKey, Subscription};
    use crate::core::types::{MemberName, RoleId};

    fn req_in(dir: &Path, role: RoleId, read_only: bool, resume: Option<&str>) -> TurnRequest {
        TurnRequest {
            member: MemberName::coordinator(),
            role,
            driver: "claude".to_owned(),
            model: "opus".to_owned(),
            acp_command: Vec::new(),
            billing: None,
            cwd: dir.to_path_buf(),
            run_dir: dir.join("run"),
            system_prompt: "ROLE-PROMPT".to_owned(),
            user_message: "next".to_owned(),
            attachments: Vec::new(),
            mcp_url: String::new(),
            mcp_token: String::new(),
            resume_session_id: resume.map(ToOwned::to_owned),
            fork_session: false,
            read_only,
            keep_warm: false,
            reasoning_effort: None,
            activity_tx: None,
        }
    }

    fn prep_as(
        dir: &Path,
        role: RoleId,
        read_only: bool,
        resume: Option<&str>,
    ) -> PreparedClaudeCommand {
        let req = req_in(dir, role, read_only, resume);
        prepare_claude_command(&req, &dir.join("mcp.json"), &dir.join("hub"), false).expect("prep")
    }

    fn args_of(prep: &PreparedClaudeCommand) -> Vec<String> {
        prep.command
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    fn flag_val(args: &[String], flag: &str) -> Option<String> {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .cloned()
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

    fn removes_api_key(dir: &Path, keep_api_key: bool) -> bool {
        prepare_claude_command(
            &req_in(dir, RoleId::Coordinator, false, None),
            &dir.join("mcp.json"),
            &dir.join("hub"),
            keep_api_key,
        )
        .expect("prep")
        .command
        .as_std()
        .get_envs()
        .any(|(key, value)| key == "ANTHROPIC_API_KEY" && value.is_none())
    }

    #[test]
    fn the_api_key_reaches_claude_code_only_without_a_subscription() {
        let tmp = TempDir::new().expect("tempdir");
        assert!(removes_api_key(tmp.path(), false));
        assert!(!removes_api_key(tmp.path(), true));
    }

    #[test]
    fn a_role_billing_choice_decides_whether_the_key_is_kept() {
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
        let tmp = TempDir::new().expect("tempdir");
        for resume in [None, Some("sess-1")] {
            let prep = prep_as(tmp.path(), RoleId::Coordinator, false, resume);
            let args = args_of(&prep);
            assert!(!args.iter().any(|a| a == "--append-system-prompt"));
            let file = flag_val(&args, "--append-system-prompt-file").expect("prompt file arg");
            assert_eq!(fs::read_to_string(file).expect("read"), "ROLE-PROMPT");
            assert_eq!(prep.stdin_payload, "next");
            if resume.is_some() {
                assert!(args.contains(&"--resume".to_owned()));
            }
        }
    }

    #[test]
    fn scout_gets_only_read_and_search_tools_while_read_only_advisor_keeps_shell() {
        let tmp = TempDir::new().expect("tempdir");
        let scout = args_of(&prep_as(tmp.path(), RoleId::Scout, true, None));
        assert_eq!(
            flag_val(&scout, "--tools").as_deref(),
            Some("Read,Glob,Grep")
        );
        assert_eq!(flag_val(&scout, "--disallowedTools"), None);
        assert!(scout.contains(&"--mcp-config".to_owned()));

        let advisor = args_of(&prep_as(tmp.path(), RoleId::Coordinator, true, None));
        assert_eq!(
            flag_val(&advisor, "--disallowedTools").as_deref(),
            Some("Write,Edit,MultiEdit,NotebookEdit")
        );
        assert_eq!(flag_val(&advisor, "--tools"), None);

        let builder = args_of(&prep_as(tmp.path(), RoleId::Builder, false, None));
        assert_eq!(flag_val(&builder, "--disallowedTools"), None);
        assert_eq!(flag_val(&builder, "--tools"), None);
    }
}
