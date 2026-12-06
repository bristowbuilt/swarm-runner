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
use crate::adapters::provider::ProviderError;
use crate::adapters::secrets::{apply_vault_env_tokio, redact_with_vault_secrets};
use crate::adapters::worktree_cache;
use crate::core::advisor::{AttachmentPromptMeta, format_attachment_context};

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

        let mut child = build_claude_command(&req, &mcp_config_path, &hub_home)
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

fn build_claude_command(req: &TurnRequest, mcp_config_path: &Path, hub_home: &Path) -> Command {
    let (program, prefix_args) = resolve_claude_binary(&req.acp_command);
    let mut cmd = Command::new(program);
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
    let abs_dir = fs::canonicalize(&dir)?;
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
mod tests {
    use std::path::{Path, PathBuf};

    use super::build_claude_command;
    use crate::adapters::drivers::TurnRequest;
    use crate::core::types::{MemberName, RoleId};

    fn args_for(resume: Option<&str>) -> Vec<String> {
        args_as(RoleId::Coordinator, false, resume)
    }

    fn args_as(role: RoleId, read_only: bool, resume: Option<&str>) -> Vec<String> {
        let req = TurnRequest {
            member: MemberName::coordinator(),
            role,
            driver: "claude".to_owned(),
            model: "opus".to_owned(),
            acp_command: Vec::new(),
            cwd: PathBuf::from("/tmp"),
            run_dir: PathBuf::from("/tmp"),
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
        };
        build_claude_command(&req, Path::new("/tmp/mcp.json"), Path::new("/tmp/hub"))
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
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
