use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::RwLock;

use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::adapters::config::{default_hub_home, load_or_detect_project_config};
use crate::adapters::drivers::{
    ActivityEvent, TurnAttachment, TurnOutcome, TurnRequest, looks_like_quota_error,
};
use crate::adapters::platform::{
    background_tokio_command, find_executable_in_path, resolve_command_for_execution, user_home_dir,
};
use crate::adapters::provider::ProviderError;
use crate::adapters::secrets::{
    apply_vault_env_tokio, apply_vault_env_tokio_filtered, redact_with_vault_secrets,
};
use crate::adapters::worktree_cache;
use crate::core::advisor::{AttachmentPromptMeta, encode_base64, format_attachment_context};
use crate::core::types::MemberName;

#[path = "acp_pool.rs"]
mod acp_pool;
pub use acp_pool::{
    AcpPoolConfig, PoolClock, WarmPoolEntry, default_warm_idle_ttl, effective_max_warm_workers,
    effective_warm_idle_ttl, select_warm_pool_evictions,
};

const STRIPPED_ENV_KEYS: &[&str] = &[
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_LOCATION",
    "GOOGLE_CLOUD_QUOTA_PROJECT",
    "GOOGLE_GENAI_USE_VERTEXAI",
    "GCLOUD_PROJECT",
    "CLOUDSDK_CORE_PROJECT",
    "AGY_ACP_CCPA_PROJECT",
    "AGY_ACP_ENABLE_OAUTH",
    "CHROME_CRASHPAD_PIPE_NAME",
];

/// Generic Agent Client Protocol (ACP) JSON-RPC 2.0 over stdio driver.
/// Supports explicit `command = ["<binary>", ...]` in `models.toml`, and auto-discovers
/// Antigravity ACP (`agy` on `PATH` or `~/.t3/tools/antigravity-acp/<os>-<arch>/`) using an
/// isolated `--gemini-dir ~/.swarm-runner/antigravity` so live editor state is never touched.
#[derive(Debug, Default)]
pub struct AcpDriver {
    hub_home: RwLock<Option<PathBuf>>,
    pool: acp_pool::AcpWorkerPool,
}

impl AcpDriver {
    pub fn with_hub_home(hub_home: PathBuf) -> Self {
        Self {
            hub_home: RwLock::new(Some(hub_home)),
            pool: acp_pool::AcpWorkerPool::default(),
        }
    }

    pub fn with_pool_config(hub_home: PathBuf, config: AcpPoolConfig) -> Self {
        Self {
            hub_home: RwLock::new(Some(hub_home)),
            pool: acp_pool::AcpWorkerPool::with_config(config),
        }
    }

    pub async fn has_warm_worker(&self, run_dir: &Path, member: &MemberName) -> bool {
        self.pool.has_warm_worker(run_dir, member).await
    }

    pub async fn warm_worker_count(&self) -> usize {
        self.pool.warm_worker_count().await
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
        self.pool.run_turn(req, &hub_home).await
    }

    pub async fn release_worker(&self, run_dir: &Path, member: &MemberName) {
        self.pool.release_worker(run_dir, member).await;
    }

    pub async fn shutdown_run(&self, run_dir: &Path) {
        self.pool.shutdown_run(run_dir).await;
    }
}

pub(super) fn attach_stderr_tail(
    err: ProviderError,
    member: &crate::core::types::MemberName,
    acp_command: &[String],
    stderr_tail: &str,
) -> ProviderError {
    if stderr_tail.trim().is_empty() {
        return err;
    }
    let reason = format_acp_transport_error(
        acp_command,
        &format!("{err} (stderr: {})", tail_chars(stderr_tail, 300)),
    );
    // Keep the kind: a failed spawn must not turn into a transport error that a stderr line
    // could make look like throttling, and quota exhaustion must still fail over.
    match err {
        ProviderError::SpawnFailed { .. } => ProviderError::SpawnFailed {
            member: member.to_string(),
            reason,
        },
        ProviderError::QuotaExhausted { .. } => err,
        ProviderError::Transport { .. } => ProviderError::Transport {
            member: member.to_string(),
            reason,
        },
    }
}

pub(super) fn finish_acp_turn(
    prompt_resp: &Value,
    member: &crate::core::types::MemberName,
    model: &str,
    acp_command: &[String],
    session_id: String,
    collected_text: &str,
    hub_home: &Path,
) -> Result<TurnOutcome, ProviderError> {
    if let Some(err_msg) = prompt_resp
        .pointer("/error/message")
        .and_then(Value::as_str)
    {
        if looks_like_quota_error(err_msg) {
            return Err(ProviderError::QuotaExhausted {
                member: member.to_string(),
                model: model.to_owned(),
            });
        }
        let scrubbed = redact_with_vault_secrets(hub_home, err_msg);
        return Err(ProviderError::Transport {
            member: member.to_string(),
            reason: format_acp_transport_error(acp_command, &scrubbed),
        });
    }

    let stop_reason = prompt_resp
        .pointer("/result/stopReason")
        .and_then(Value::as_str)
        .unwrap_or("end_turn")
        .to_owned();
    let final_text = if collected_text.trim().is_empty() {
        stop_reason
    } else {
        collected_text.trim().to_owned()
    };

    Ok(TurnOutcome {
        session_id: Some(session_id),
        final_text,
        quota_exhausted: false,
    })
}

/// Isolated profile directory owned exclusively by `swarm-runner` (never `~/.t3/userdata`).
pub fn antigravity_profile_dir() -> Option<PathBuf> {
    if let Ok(custom) = std::env::var("SWARM_ANTIGRAVITY_DIR") {
        if !custom.trim().is_empty() {
            return Some(PathBuf::from(custom));
        }
    }
    let home = user_home_dir()?;
    Some(home.join(".swarm-runner/antigravity"))
}

/// Ensures `~/.swarm-runner/antigravity/antigravity-acp/{settings.json,tmp}` exists.
pub fn prepare_antigravity_profile() -> std::io::Result<PathBuf> {
    let profile = antigravity_profile_dir().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "user home directory (USERPROFILE/HOME) is unset",
        )
    })?;
    let acp_dir = profile.join("antigravity-acp");
    let tmp_dir = acp_dir.join("tmp");
    fs::create_dir_all(&tmp_dir)?;
    let settings_path = acp_dir.join("settings.json");
    if !settings_path.is_file() {
        fs::write(&settings_path, "{\"auth\":{\"type\":\"oauth-personal\"}}\n")?;
    }
    Ok(profile)
}

/// True when the isolated `swarm-runner` Antigravity profile already has an OAuth token on disk.
pub fn antigravity_auth_ready() -> bool {
    let Some(profile) = antigravity_profile_dir() else {
        return false;
    };
    let acp_dir = profile.join("antigravity-acp");
    acp_dir.join("antigravity-oauth-token").is_file() || acp_dir.join("acp_token.json").is_file()
}

/// Read-only copy of an existing Antigravity OAuth token from `~/.t3/userdata/providers/antigravity/`
/// into `swarm-runner`'s isolated `~/.swarm-runner/antigravity/antigravity-acp/` directory.
/// Never writes to or modifies `~/.t3/userdata`.
pub fn import_antigravity_token_from_t3() -> Result<PathBuf, String> {
    let home = user_home_dir()
        .ok_or_else(|| "user home directory (USERPROFILE/HOME) is unset".to_owned())?;
    let providers_dir = home.join(".t3/userdata/providers/antigravity");
    let entries = fs::read_dir(&providers_dir)
        .map_err(|err| format!("could not read {}: {err}", providers_dir.display()))?;

    let mut found_token: Option<PathBuf> = None;
    for entry in entries.flatten() {
        let acp_dir = entry.path().join("antigravity-acp");
        for name in ["antigravity-oauth-token", "acp_token.json"] {
            let cand = acp_dir.join(name);
            if cand.is_file() {
                found_token = Some(cand);
                break;
            }
        }
        if found_token.is_some() {
            break;
        }
    }

    let src = found_token.ok_or_else(|| {
        format!(
            "no Antigravity OAuth token found under {}",
            providers_dir.display()
        )
    })?;
    let profile = prepare_antigravity_profile().map_err(|e| e.to_string())?;
    let file_name = src
        .file_name()
        .ok_or_else(|| "invalid token file name".to_owned())?;
    let dst = profile.join("antigravity-acp").join(file_name);
    fs::copy(&src, &dst)
        .map_err(|err| format!("failed to copy token to {}: {err}", dst.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&dst, fs::Permissions::from_mode(0o600));
    }

    Ok(dst)
}

/// Runs interactive `antigravity acp --login` against `swarm-runner`'s isolated profile.
pub fn run_antigravity_login() -> Result<(), String> {
    let profile = prepare_antigravity_profile().map_err(|e| e.to_string())?;
    let cmd_vec = discover_antigravity_acp_command().ok_or_else(|| {
        format_antigravity_not_found_detail(
            user_home_dir().as_deref(),
            std::env::consts::OS,
            std::env::consts::ARCH,
        )
    })?;
    let Some((program, args)) = cmd_vec.split_first() else {
        return Err("empty Antigravity command".to_owned());
    };
    let (exec_program, exec_prefix) = resolve_command_for_execution(program.as_ref());
    let mut cmd = std::process::Command::new(exec_program);
    cmd.args(exec_prefix).args(args).arg("--login");
    configure_antigravity_std_env(&mut cmd, &profile);
    let status = cmd
        .status()
        .map_err(|err| format!("failed to launch `{program} acp --login`: {err}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("`{program} acp --login` exited with {status}"))
    }
}

/// Maps Rust `std::env::consts::{OS, ARCH}` values to T3 Code's Node-style platform directory
/// name under `~/.t3/tools/antigravity-acp/` (for example `windows` + `x86_64` -> `win32-x64`).
pub fn t3_antigravity_platform_dir(os: &str, arch: &str) -> String {
    let mapped_os = match os {
        "windows" => "win32",
        "macos" => "darwin",
        other => other,
    };
    let mapped_arch = match arch {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    };
    format!("{mapped_os}-{mapped_arch}")
}

/// Pure helper returning the managed Antigravity ACP location searched under `home` for
/// `(os, arch)`, using T3 Code's Node-style platform directory naming.
fn antigravity_search_path(home: &Path, os: &str, arch: &str) -> PathBuf {
    home.join(".t3")
        .join("tools")
        .join("antigravity-acp")
        .join(t3_antigravity_platform_dir(os, arch))
}

/// Pure helper formatting a user-actionable diagnostic when Antigravity ACP cannot be found,
/// naming `PATH` and the searched managed path rather than repeating `swarm-runner auth`.
pub fn format_antigravity_not_found_detail(home: Option<&Path>, os: &str, arch: &str) -> String {
    let bin_hint = if os == "windows" {
        "`agy.exe`/`agy`"
    } else {
        "`agy`/`antigravity`"
    };
    match home {
        Some(home_dir) => {
            let searched = antigravity_search_path(home_dir, os, arch);
            format!(
                "Antigravity ACP binary not found (searched PATH for {bin_hint} and managed path: {}); install Antigravity ACP or set `command = [\"<binary>\", ...]` in .swarm/models.toml",
                searched.display()
            )
        }
        None => format!(
            "Antigravity ACP binary not found (searched PATH for {bin_hint}; user home directory is unset so managed T3 tools paths could not be checked); install Antigravity ACP or set `command = [\"<binary>\", ...]` in .swarm/models.toml"
        ),
    }
}

/// Discovers a managed T3 Code Antigravity ACP binary under `home` for explicit `(os, arch)`
/// and builds the launch command with `--gemini-dir <profile>`.
pub fn discover_antigravity_acp_command_in(
    home: &Path,
    profile: &Path,
    os: &str,
    arch: &str,
) -> Option<Vec<String>> {
    let bin_candidates: &[&str] = if os == "windows" {
        &["agy.exe", "agy"]
    } else {
        &["antigravity", "agy"]
    };
    let gemini_str = profile.to_string_lossy().into_owned();
    let base = antigravity_search_path(home, os, arch);
    let active_raw = fs::read_to_string(base.join("active.json")).ok()?;
    let active_json: Value = serde_json::from_str(&active_raw).ok()?;
    let release_id = active_json
        .get("releaseId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let ver_dir = base.join("versions").join(release_id);
    for bin_name in bin_candidates {
        let bin_path = ver_dir.join(bin_name);
        if bin_path.is_file() {
            return Some(vec![
                bin_path.to_string_lossy().into_owned(),
                "acp".to_owned(),
                "--gemini-dir".to_owned(),
                gemini_str,
                "--app-data-dir".to_owned(),
                "antigravity-acp".to_owned(),
            ]);
        }
    }
    None
}

/// Discovers `agy` on `PATH` or the read-only installed Antigravity ACP executable under
/// `~/.t3/tools/antigravity-acp/<platform>/`, always using an isolated `--gemini-dir` under
/// `~/.swarm-runner/antigravity`.
pub fn discover_antigravity_acp_command() -> Option<Vec<String>> {
    let profile = prepare_antigravity_profile().ok()?;
    if let Some(agy_bin) = find_executable_in_path("agy", &[]) {
        let program = if cfg!(windows) {
            agy_bin.to_string_lossy().into_owned()
        } else {
            "agy".to_owned()
        };
        return Some(vec![
            program,
            "acp".to_owned(),
            "--gemini-dir".to_owned(),
            profile.to_string_lossy().into_owned(),
            "--app-data-dir".to_owned(),
            "antigravity-acp".to_owned(),
        ]);
    }
    let home = user_home_dir()?;
    discover_antigravity_acp_command_in(
        &home,
        &profile,
        std::env::consts::OS,
        std::env::consts::ARCH,
    )
}

/// Returns true when the ACP command targets Antigravity (empty auto-discovered default,
/// `agy`, `antigravity`, or `antigravity-acp`). Returns false for third-party ACP binaries
/// such as `omp`, `opencode`, `codex-acp`, or custom servers.
pub fn is_antigravity_acp_command(acp_command: &[String]) -> bool {
    let Some(first) = acp_command.first() else {
        return true;
    };
    let program = first.trim();
    if program.is_empty() {
        return true;
    }
    let basename = Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(program)
        .to_ascii_lowercase();
    let stem = [".exe", ".cmd", ".bat", ".com"]
        .iter()
        .find_map(|ext| basename.strip_suffix(ext))
        .unwrap_or(&basename);
    matches!(stem, "agy" | "antigravity" | "antigravity-acp")
}

/// Returns true when a `TurnRequest` will spawn Antigravity ACP rather than a third-party ACP server.
pub fn is_antigravity_acp_request(req: &TurnRequest) -> bool {
    is_antigravity_acp_command(&req.acp_command)
}

/// Human-readable binary label used in ACP diagnostics and error messages.
pub fn acp_binary_label(acp_command: &[String]) -> String {
    acp_command
        .first()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map_or_else(|| "antigravity-acp".to_owned(), ToOwned::to_owned)
}

/// Selects the first non-empty trimmed authentication method ID advertised by an ACP server's
/// `initialize` response (`result.authMethods[*].id`). Returns `None` if absent or empty,
/// allowing auth-less ACP servers (`omp acp`, `opencode acp`, `codex-acp`, etc.) to skip
/// `authenticate` cleanly.
pub fn select_acp_auth_method(init_resp: &Value) -> Option<String> {
    init_resp
        .pointer("/result/authMethods")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(|entry| entry.get("id").and_then(Value::as_str))
        .map(str::trim)
        .find(|id| !id.is_empty())
        .map(ToOwned::to_owned)
}

/// Formats an ACP `authenticate` RPC error object into a user-actionable diagnostic.
/// Only emits the Antigravity-specific `swarm-runner auth antigravity` hint when targeting
/// Antigravity; third-party ACP servers receive a clean generic error naming the binary.
/// Returns `None` for JSON-RPC `-32601` (method not found) so servers that omit `authenticate`
/// are tolerated gracefully.
pub fn format_acp_auth_error(
    acp_command: &[String],
    method_id: &str,
    err_obj: &Value,
) -> Option<String> {
    let code = err_obj.get("code").and_then(Value::as_i64).unwrap_or(0);
    let msg = err_obj
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("authentication required");

    if is_antigravity_acp_command(acp_command) {
        if code == -32000 || msg.starts_with("No browser is available") {
            return Some(format!(
                "Antigravity sign-in required ({msg}). Run `swarm-runner auth antigravity` (or `--import-from-t3`)."
            ));
        }
        if code == -32601 {
            return None;
        }
        return Some(format!(
            "Antigravity ACP authentication failed for method `{method_id}` (code {code}): {msg}"
        ));
    }

    if code == -32601 {
        return None;
    }
    let binary = acp_binary_label(acp_command);
    Some(format!(
        "ACP server `{binary}` authentication failed for method `{method_id}` (code {code}): {msg}"
    ))
}

/// Formats an ACP transport/runtime error without leaking Antigravity-specific instructions
/// onto third-party ACP servers.
pub fn format_acp_transport_error(acp_command: &[String], detail: &str) -> String {
    if is_antigravity_acp_command(acp_command) {
        detail.to_owned()
    } else {
        let binary = acp_binary_label(acp_command);
        format!("ACP server `{binary}` error: {detail}")
    }
}

pub(super) fn spawn_acp_child(
    req: &TurnRequest,
    hub_home: &Path,
) -> Result<tokio::process::Child, ProviderError> {
    let auto_discover_antigravity = req.acp_command.is_empty();
    let is_antigravity = is_antigravity_acp_request(req);
    let resolved = if auto_discover_antigravity {
        discover_antigravity_acp_command().ok_or_else(|| ProviderError::SpawnFailed {
            member: req.member.to_string(),
            reason: format_antigravity_not_found_detail(
                user_home_dir().as_deref(),
                std::env::consts::OS,
                std::env::consts::ARCH,
            ),
        })?
    } else {
        req.acp_command.clone()
    };

    let Some((program, args)) = resolved.split_first() else {
        return Err(ProviderError::SpawnFailed {
            member: req.member.to_string(),
            reason: "empty ACP command".to_owned(),
        });
    };

    let mut cmd = background_tokio_command(program);
    cmd.args(args)
        .current_dir(&req.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    // Only isolate Antigravity env / strip Google keys when actually spawning Antigravity.
    // Third-party ACP servers (omp, opencode, codex-acp) receive all stored vault API keys.
    if is_antigravity {
        apply_vault_env_tokio_filtered(&mut cmd, hub_home, STRIPPED_ENV_KEYS);
        if let Ok(profile) = prepare_antigravity_profile() {
            configure_antigravity_tokio_env(&mut cmd, &profile);
        }
    } else {
        apply_vault_env_tokio(&mut cmd, hub_home);
    }
    let project_config = load_or_detect_project_config(&req.cwd).ok();
    worktree_cache::apply_build_cache_env_tokio(
        &mut cmd,
        project_config.as_ref().map(|cfg| &cfg.cache),
        &req.cwd,
    );

    cmd.spawn().map_err(|err| ProviderError::SpawnFailed {
        member: req.member.to_string(),
        reason: format!("failed to spawn ACP binary `{program}`: {err}"),
    })
}

fn configure_antigravity_tokio_env(cmd: &mut Command, profile: &Path) {
    for key in STRIPPED_ENV_KEYS {
        cmd.env_remove(key);
    }
    let tmp_dir = profile.join("antigravity-acp/tmp");
    cmd.env("GEMINI_HOME", profile)
        .env("AGY_ACP_FORCE_FILE_STORAGE", "1")
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
        .env("SSH_CONNECTION", "127.0.0.1 0 127.0.0.1 0")
        .env("PYTHONUNBUFFERED", "1")
        .env("TMPDIR", &tmp_dir);
}

fn configure_antigravity_std_env(cmd: &mut std::process::Command, profile: &Path) {
    for key in STRIPPED_ENV_KEYS {
        cmd.env_remove(key);
    }
    let tmp_dir = profile.join("antigravity-acp/tmp");
    cmd.env("GEMINI_HOME", profile)
        .env("AGY_ACP_FORCE_FILE_STORAGE", "1")
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
        .env("SSH_CONNECTION", "127.0.0.1 0 127.0.0.1 0")
        .env("PYTHONUNBUFFERED", "1")
        .env("TMPDIR", &tmp_dir);
}

pub(super) async fn initialize_acp_session(
    req: &TurnRequest,
    stdin: &mut tokio::process::ChildStdin,
    reader: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
) -> Result<(String, bool, u64), ProviderError> {
    send_rpc(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": 1,
                "clientCapabilities": {},
                "clientInfo": { "name": "swarm-runner", "version": env!("CARGO_PKG_VERSION") }
            }
        }),
        &req.member,
    )
    .await?;
    let init_resp = read_until_id(reader, stdin, 1, ReadOpts::from_req(req)).await?;
    let image_capable = parse_acp_image_capability(&init_resp);

    if let Some(method_id) = select_acp_auth_method(&init_resp) {
        send_rpc(
            stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "authenticate",
                "params": { "methodId": method_id }
            }),
            &req.member,
        )
        .await?;
        if let Ok(auth_resp) = read_until_id(reader, stdin, 2, ReadOpts::from_req(req)).await {
            if let Some(err_obj) = auth_resp.get("error") {
                if let Some(reason) = format_acp_auth_error(&req.acp_command, &method_id, err_obj) {
                    return Err(ProviderError::SpawnFailed {
                        member: req.member.to_string(),
                        reason,
                    });
                }
            }
        }
    }

    let mcp_servers = if req.mcp_url.trim().is_empty() {
        json!([])
    } else {
        let exe = std::env::current_exe().map_err(|err| ProviderError::SpawnFailed {
            member: req.member.to_string(),
            reason: format!("cannot locate swarm-runner binary for MCP bridge: {err}"),
        })?;
        json!([{
            "name": "swarm",
            "command": exe.to_string_lossy(),
            "args": ["mcp-stdio", "--url", req.mcp_url, "--token", req.mcp_token],
            "env": []
        }])
    };

    let session_id = open_or_resume_session(req, stdin, reader, &mcp_servers).await?;

    if !req.model.trim().is_empty() {
        apply_acp_model_with_id(req, &session_id, 4, stdin, reader).await;
    }
    if let Some(effort) = req.reasoning_effort {
        acp_pool::apply_acp_reasoning_effort(req, &session_id, effort, 40, stdin, reader).await;
    }

    // Start first `session/prompt` at id=5 for protocol compatibility, then increment monotonically.
    Ok((session_id, image_capable, 5))
}

async fn open_or_resume_session(
    req: &TurnRequest,
    stdin: &mut tokio::process::ChildStdin,
    reader: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    mcp_servers: &Value,
) -> Result<String, ProviderError> {
    if let Some(existing_id) = &req.resume_session_id {
        if !req.fork_session {
            send_rpc(
                stdin,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "session/resume",
                    "params": {
                        "sessionId": existing_id,
                        "cwd": req.cwd.to_string_lossy(),
                        "mcpServers": mcp_servers,
                    }
                }),
                &req.member,
            )
            .await?;
            if let Ok(resp) = read_until_id(reader, stdin, 3, ReadOpts::from_req(req)).await {
                if resp.get("error").is_none() {
                    return Ok(existing_id.clone());
                }
            }
        }
    }

    send_rpc(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/new",
            "params": {
                "cwd": req.cwd.to_string_lossy(),
                "mcpServers": mcp_servers,
            }
        }),
        &req.member,
    )
    .await?;
    let new_resp = read_until_id(reader, stdin, 3, ReadOpts::from_req(req)).await?;
    new_resp
        .pointer("/result/sessionId")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .ok_or_else(|| ProviderError::Transport {
            member: req.member.to_string(),
            reason: format!("ACP session/new returned no sessionId: {new_resp}"),
        })
}

pub(super) async fn apply_acp_model_with_id(
    req: &TurnRequest,
    session_id: &str,
    rpc_id: u64,
    stdin: &mut tokio::process::ChildStdin,
    reader: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
) {
    let _ = send_rpc(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": rpc_id,
            "method": "session/set_config_option",
            "params": {
                "sessionId": session_id,
                "configId": "model",
                "value": req.model,
            }
        }),
        &req.member,
    )
    .await;
    if let Ok(resp) = read_until_id(reader, stdin, rpc_id, ReadOpts::from_req(req)).await
        && resp.get("error").is_none()
    {
        return;
    }
    let _ = send_rpc(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": rpc_id,
            "method": "session/set_model",
            "params": { "sessionId": session_id, "modelId": req.model }
        }),
        &req.member,
    )
    .await;
    let _ = read_until_id(reader, stdin, rpc_id, ReadOpts::from_req(req)).await;
}

pub(super) async fn send_rpc(
    stdin: &mut tokio::process::ChildStdin,
    payload: &Value,
    member: &crate::core::types::MemberName,
) -> Result<(), ProviderError> {
    let encoded = serde_json::to_string(payload).map_err(|err| ProviderError::Transport {
        member: member.to_string(),
        reason: err.to_string(),
    })?;
    stdin
        .write_all(format!("{encoded}\n").as_bytes())
        .await
        .map_err(|err| ProviderError::Transport {
            member: member.to_string(),
            reason: err.to_string(),
        })?;
    stdin.flush().await.map_err(|err| ProviderError::Transport {
        member: member.to_string(),
        reason: err.to_string(),
    })
}

/// A scout's permission check, stricter than the Advisor's: reads and searches by kind, the
/// swarm's own tools by exact title, and nothing else. No shell at all, and a call reported
/// without a kind is never judged by how its title reads.
pub fn is_scout_tool_allowed(kind: Option<&str>, title: Option<&str>) -> bool {
    let kind = kind.map(|k| k.trim().to_ascii_lowercase());
    let title_lower = title.unwrap_or("").trim().to_ascii_lowercase();
    match kind.as_deref() {
        Some("read" | "search" | "think" | "fetch") => true,
        Some("other") | None => is_swarm_tool_title(&title_lower),
        // Live `antigravity-acp` emits MCP permission prompts as `kind="execute"` with
        // `title="MCP Tool <name>"`; require the `"mcp tool "` prefix so bare shell commands and
        // `"MCP Tool run ..."` never pass.
        Some("execute") => title_lower
            .strip_prefix("mcp tool ")
            .is_some_and(|rest| is_swarm_tool_title_body(rest.trim_start())),
        Some(_) => false,
    }
}

/// Whether a whole title is a swarm tool's name and nothing more: the bare name or an
/// `mcp_<server>_<name>` form, optionally after `MCP Tool` or `Run` and optionally followed by a
/// `(<plain words> MCP Server)` label. No arguments and no punctuation outside that label, so
/// the most a shell could make of it is a program called `run` given one tool name.
fn is_swarm_tool_title(title_lower: &str) -> bool {
    // Antigravity titles an MCP call `Run mcp_swarm_<tool>` or `MCP Tool <tool>` (seen live).
    let body = title_lower
        .strip_prefix("mcp tool ")
        .or_else(|| title_lower.strip_prefix("run "))
        .unwrap_or(title_lower)
        .trim_start();
    is_swarm_tool_title_body(body)
}

fn is_swarm_tool_title_body(body: &str) -> bool {
    let plain = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b' '))
    };
    let (name, label) = body.split_once(' ').unwrap_or((body, ""));
    let label_ok = label.is_empty()
        || label
            .strip_prefix('(')
            .and_then(|l| l.strip_suffix("mcp server)"))
            .is_some_and(plain);
    !name.is_empty()
        && plain(name)
        && label_ok
        && crate::adapters::mcp::member_tool_names()
            .iter()
            .any(|tool| crate::core::advisor::title_names_tool(name, tool))
}

/// Whether a tool call that asked permission may run on this turn.
fn tool_allowed(
    read_only: bool,
    allow_shell: bool,
    kind: Option<&str>,
    title: Option<&str>,
) -> bool {
    match (read_only, allow_shell) {
        (false, _) => true,
        (true, true) => crate::core::advisor::is_read_only_acp_tool_allowed(kind, title),
        (true, false) => is_scout_tool_allowed(kind, title),
    }
}

/// Whether a tool call that asked permission may run on `req`'s turn. A turn that is not
/// read-only allows everything. A read-only turn of a scout or of a blind council member
/// ([`crate::core::council::is_blind_council_member`] of `req.member`) is judged by
/// [`is_scout_tool_allowed`]: no shell at all. Any other read-only turn, such as the Advisor's,
/// is judged by [`crate::core::advisor::is_read_only_acp_tool_allowed`].
pub fn is_acp_turn_tool_allowed(
    req: &TurnRequest,
    kind: Option<&str>,
    title: Option<&str>,
) -> bool {
    let opts = ReadOpts::from_req(req);
    tool_allowed(opts.read_only, opts.allow_shell, kind, title)
}

pub(super) struct ReadOpts<'a> {
    pub(super) member: &'a crate::core::types::MemberName,
    pub(super) activity_tx: Option<&'a mpsc::UnboundedSender<ActivityEvent>>,
    pub(super) read_only: bool,
    /// False for a scout's or a blind council member's turn: shell commands are denied outright.
    pub(super) allow_shell: bool,
    pub(super) collected_text: Option<&'a mut String>,
}

impl<'a> ReadOpts<'a> {
    /// `allow_shell` is `false` for a scout and for a blind council member
    /// ([`crate::core::council::is_blind_council_member`] of `req.member`): on a read-only turn
    /// those are judged by [`is_scout_tool_allowed`], so reads, searches and the swarm's own
    /// tools (`council_submit`, `impact_scan`) run and every shell command or edit is denied.
    /// Any other read-only turn, such as the Advisor's (`member` `advisor`), keeps its shell
    /// for read-only commands.
    pub(super) fn from_req(req: &'a TurnRequest) -> Self {
        Self {
            member: &req.member,
            activity_tx: req.activity_tx.as_ref(),
            read_only: req.read_only,
            allow_shell: !req.is_shell_denied(),
            collected_text: None,
        }
    }
}

/// Maximum consecutive pure status-poll tool calls (`manage_task` / `swarm_wait`)
/// that emit activity heartbeats before further consecutive poll frames (including
/// interleaved `agent_thought_chunk`s) are suppressed until real forward progress
/// resets the streak. Must remain `>= 1` so isolated polls between legitimate work
/// still emit heartbeats.
const MAX_CONSECUTIVE_POLL_HEARTBEATS: usize = 3;

/// Returns `true` when an ACP tool title represents a pure status-poll call
/// (`manage_task` or `swarm_wait`, optionally prefixed with `Run ` or `mcp_<server>_`).
fn is_poll_tool_title(title: &str) -> bool {
    let trimmed = title.trim().to_ascii_lowercase();
    let without_run = trimmed
        .strip_prefix("run ")
        .unwrap_or(&trimmed)
        .trim_start();
    let token = without_run.split_whitespace().next().unwrap_or("");
    matches!(token, "manage_task" | "swarm_wait")
        || token.ends_with("_manage_task")
        || token.ends_with("_swarm_wait")
}

/// Caps consecutive pure status-poll heartbeats in a single ACP turn while preserving
/// isolated polls between legitimate work and resetting cleanly on forward progress.
#[derive(Debug, Default)]
struct PollHeartbeatLimiter {
    consecutive_polls: usize,
    last_poll_call_id: Option<String>,
}

impl PollHeartbeatLimiter {
    fn reset(&mut self) {
        self.consecutive_polls = 0;
        self.last_poll_call_id = None;
    }

    fn record_forward_progress(&mut self) {
        self.reset();
    }

    fn should_emit_update(&mut self, msg: &Value) -> bool {
        let Some(update) = msg.pointer("/params/update") else {
            return true;
        };
        let Some(kind) = update.get("sessionUpdate").and_then(Value::as_str) else {
            return true;
        };
        match kind {
            "tool_call" | "tool_call_update" => {
                let title = update.get("title").and_then(Value::as_str);
                let call_id = update.get("toolCallId").and_then(Value::as_str);
                let is_poll = title.is_some_and(is_poll_tool_title)
                    || (title.is_none()
                        && call_id.is_some()
                        && call_id == self.last_poll_call_id.as_deref());
                if !is_poll {
                    self.reset();
                    return true;
                }
                let same_poll_call = match (call_id, self.last_poll_call_id.as_deref()) {
                    (Some(id), Some(prev)) => id == prev,
                    (None, _) => kind == "tool_call_update" && self.consecutive_polls > 0,
                    _ => false,
                };
                if !same_poll_call {
                    self.consecutive_polls = self.consecutive_polls.saturating_add(1);
                    self.last_poll_call_id = call_id.map(ToOwned::to_owned);
                }
                self.consecutive_polls <= MAX_CONSECUTIVE_POLL_HEARTBEATS
            }
            "agent_thought_chunk" => self.consecutive_polls < MAX_CONSECUTIVE_POLL_HEARTBEATS,
            "agent_message_chunk" => {
                self.reset();
                true
            }
            _ => true,
        }
    }
}

/// Reads ACP stdout lines until the response matching `target_id` arrives, handling
/// `session/request_permission` (enforcing read-only mode when set) and streaming
/// `session/update` activity deltas live.
pub(super) async fn read_until_id(
    lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    stdin: &mut tokio::process::ChildStdin,
    target_id: u64,
    mut opts: ReadOpts<'_>,
) -> Result<Value, ProviderError> {
    let mut poll_limiter = PollHeartbeatLimiter::default();
    while let Ok(Some(line)) = lines.next_line().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };

        let method = msg.get("method").and_then(Value::as_str);
        if method == Some("session/update") {
            let chunk = extract_acp_message_chunk(&msg);
            if let Some(text) = chunk {
                if let Some(buf) = opts.collected_text.as_deref_mut() {
                    buf.push_str(text);
                }
                if !text.is_empty() {
                    poll_limiter.record_forward_progress();
                    if let Some(tx) = opts.activity_tx {
                        let _ = tx.send(ActivityEvent {
                            kind: "text_delta".to_owned(),
                            summary: text.to_owned(),
                        });
                    }
                }
            } else if poll_limiter.should_emit_update(&msg)
                && let Some(tx) = opts.activity_tx
                && let Some(ev) = extract_acp_activity(&msg)
            {
                let _ = tx.send(ev);
            }
            continue;
        }

        if method == Some("session/request_permission") {
            if let Some(req_id) = msg.get("id").cloned() {
                let kind = msg.pointer("/params/toolCall/kind").and_then(Value::as_str);
                let title = msg
                    .pointer("/params/toolCall/title")
                    .and_then(Value::as_str);
                let allow = tool_allowed(opts.read_only, opts.allow_shell, kind, title);
                if !allow {
                    tracing::warn!(member = %opts.member, ?kind, ?title, "refused a tool call on a read-only turn");
                }
                let option_id = if allow {
                    select_allow_option(&msg)
                } else {
                    select_reject_option(&msg)
                };
                let reply = json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "outcome": { "outcome": "selected", "optionId": option_id }
                    }
                });
                let _ = send_rpc(stdin, &reply, opts.member).await;
            }
            continue;
        }

        if msg.get("id").and_then(Value::as_u64) == Some(target_id) {
            return Ok(msg);
        }
    }

    Err(ProviderError::Transport {
        member: opts.member.to_string(),
        reason: format!("ACP stream closed before response id={target_id}"),
    })
}

fn select_allow_option(msg: &Value) -> &str {
    msg.pointer("/params/options")
        .and_then(Value::as_array)
        .and_then(|opts| {
            opts.iter()
                .find(|o| {
                    matches!(
                        o.get("kind").and_then(Value::as_str),
                        Some("allow_always" | "allow_once")
                    )
                })
                .or_else(|| opts.first())
                .and_then(|o| o.get("optionId").and_then(Value::as_str))
        })
        .unwrap_or("allow_once")
}

fn select_reject_option(msg: &Value) -> &str {
    msg.pointer("/params/options")
        .and_then(Value::as_array)
        .and_then(|opts| {
            opts.iter()
                .find(|o| {
                    matches!(
                        o.get("kind").and_then(Value::as_str),
                        Some("reject_once" | "reject_always")
                    )
                })
                .and_then(|o| o.get("optionId").and_then(Value::as_str))
        })
        .unwrap_or("reject_once")
}

fn extract_acp_message_chunk(msg: &Value) -> Option<&str> {
    let update = msg.pointer("/params/update")?;
    if update.get("sessionUpdate").and_then(Value::as_str)? != "agent_message_chunk" {
        return None;
    }
    update.pointer("/content/text").and_then(Value::as_str)
}

fn extract_acp_activity(msg: &Value) -> Option<ActivityEvent> {
    let update = msg.pointer("/params/update")?;
    let kind = update.get("sessionUpdate").and_then(Value::as_str)?;
    match kind {
        "tool_call" | "tool_call_update" => {
            let title = update
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("tool");
            let status = update
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("running");
            Some(ActivityEvent {
                kind: "tool".to_owned(),
                summary: format!("{title} ({status})"),
            })
        }
        "agent_thought_chunk" => Some(ActivityEvent {
            kind: "thinking".to_owned(),
            summary: "reasoning...".to_owned(),
        }),
        "agent_message_chunk" => {
            let text = update
                .pointer("/content/text")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())?;
            Some(ActivityEvent {
                kind: "output".to_owned(),
                summary: tail_chars(text, 80),
            })
        }
        _ => None,
    }
}

fn tail_chars(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_owned()
    } else {
        let skip = trimmed.chars().count().saturating_sub(max_chars);
        trimmed.chars().skip(skip).collect()
    }
}

/// Extracts whether the ACP agent advertises `promptCapabilities.image == true`.
pub fn parse_acp_image_capability(init_resp: &Value) -> bool {
    init_resp
        .pointer("/result/agentCapabilities/promptCapabilities/image")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Builds ACP `session/prompt` content blocks for text plus optional multimodal image attachments.
pub fn build_acp_prompt_blocks(
    full_prompt: &str,
    attachments: &[TurnAttachment],
    image_capable: bool,
) -> Result<Vec<Value>, ProviderError> {
    if attachments.is_empty() {
        return Ok(vec![json!({ "type": "text", "text": full_prompt })]);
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
    let combined_text = if full_prompt.trim().is_empty() {
        att_context
    } else {
        format!("{full_prompt}\n\n{att_context}")
    };
    let mut blocks = vec![json!({ "type": "text", "text": combined_text })];
    if image_capable {
        for att in attachments {
            let bytes = fs::read(&att.path).map_err(|err| ProviderError::Transport {
                member: "advisor".to_owned(),
                reason: format!("failed to read attachment '{}': {err}", att.path.display()),
            })?;
            blocks.push(json!({
                "type": "image",
                "mimeType": att.mime_type,
                "data": encode_base64(&bytes),
            }));
        }
    }
    Ok(blocks)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use serde_json::json;

    use super::{
        acp_binary_label, format_acp_auth_error, format_acp_transport_error,
        is_antigravity_acp_command, is_antigravity_acp_request, select_acp_auth_method,
    };
    use crate::adapters::drivers::TurnRequest;
    use crate::core::types::{MemberName, RoleId};

    fn sample_req(acp_command: Vec<String>) -> TurnRequest {
        TurnRequest {
            member: MemberName::coordinator(),
            role: RoleId::Coordinator,
            driver: "acp".to_owned(),
            model: "neon".to_owned(),
            acp_command,
            billing: None,
            cwd: PathBuf::from("/tmp"),
            run_dir: PathBuf::from("/tmp"),
            system_prompt: String::new(),
            user_message: "hello".to_owned(),
            attachments: Vec::new(),
            mcp_url: String::new(),
            mcp_token: String::new(),
            resume_session_id: None,
            fork_session: false,
            read_only: true,
            keep_warm: false,
            reasoning_effort: None,
            activity_tx: None,
        }
    }

    #[test]
    fn only_a_scout_turn_loses_the_shell() {
        let mut req = sample_req(Vec::new());
        assert!(
            super::ReadOpts::from_req(&req).allow_shell,
            "the Advisor keeps its rules"
        );
        req.role = RoleId::Scout;
        assert!(!super::ReadOpts::from_req(&req).allow_shell);
    }

    #[test]
    fn permission_answer_follows_the_turn() {
        let ls = (Some("execute"), Some("ls"));
        assert!(super::tool_allowed(false, true, ls.0, ls.1), "a builder");
        assert!(super::tool_allowed(true, true, ls.0, ls.1), "the Advisor");
        assert!(!super::tool_allowed(true, false, ls.0, ls.1), "a scout");
        assert!(!super::tool_allowed(true, true, Some("edit"), Some("a.rs")));
        // The swarm's member tools are a scout's, not the Advisor's: no pass by their names.
        for (kind, title) in [
            (Some("other"), "write_notes"),
            (None, "write_notes /tmp/x"),
            (None, "swarm && rm -rf /"),
        ] {
            assert!(
                !super::tool_allowed(true, true, kind, Some(title)),
                "{kind:?} {title}"
            );
        }
        assert!(super::tool_allowed(false, true, Some("edit"), Some("a.rs")));
    }

    /// The kinds and titles Antigravity really sent in a live scout run (2026-12-04).
    #[test]
    fn real_antigravity_titles_get_the_right_answer() {
        for title in [
            "Run mcp_swarm_write_notes",
            "Run mcp_swarm_impact_scan",
            "Run mcp_swarm_post_message",
        ] {
            assert!(
                super::tool_allowed(true, false, Some("other"), Some(title)),
                "a scout's own tool: {title}"
            );
        }
        for (kind, title) in [
            ("execute", "find . -maxdepth 4 -not -path '*/.*'"),
            ("edit", "File scout-was-here.txt"),
            ("execute", "Run mcp_swarm_write_notes"),
            ("other", "Run mcp_swarm_write_notes; rm -rf /"),
            ("other", "Run mcp_swarm_write_notes /tmp/x"),
            ("other", "Run Run mcp_swarm_write_notes"),
            ("other", "Run rm"),
            ("other", "Run"),
        ] {
            assert!(
                !super::tool_allowed(true, false, Some(kind), Some(title)),
                "a scout: {kind} {title}"
            );
        }
        // The Advisor's tools arrive under the same server name and title form.
        let advisor = |kind, title| super::tool_allowed(true, true, Some(kind), Some(title));
        assert!(advisor("other", "Run mcp_swarm_raise_decision"));
        assert!(advisor("other", "Run mcp_swarm_advisor_memory"));
        assert!(!advisor("other", "Run mcp_swarm_write_notes"));
        assert!(!advisor("other", "Run write_file raise_decision"));
        assert!(!advisor("edit", "File a.rs"));
    }

    #[test]
    fn stderr_tail_keeps_a_spawn_failure_a_spawn_failure() {
        use crate::adapters::provider::ProviderError;
        let member = MemberName::coordinator();
        let cmd = vec!["agy".to_owned(), "acp".to_owned()];
        let spawn = ProviderError::SpawnFailed {
            member: member.to_string(),
            reason: "initialize failed".to_owned(),
        };
        let err = super::attach_stderr_tail(spawn, &member, &cmd, "HTTP 429 while logging in");
        assert!(
            matches!(&err, ProviderError::SpawnFailed { reason, .. } if reason.contains("HTTP 429")),
            "{err:?}"
        );
        let quota = ProviderError::QuotaExhausted {
            member: member.to_string(),
            model: "neon".to_owned(),
        };
        let err = super::attach_stderr_tail(quota, &member, &cmd, "quota exceeded");
        assert!(
            matches!(err, ProviderError::QuotaExhausted { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn select_acp_auth_method_handles_single_and_multiple_methods() {
        let single = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "authMethods": [
                    { "id": "oauth-personal", "name": "Google OAuth" }
                ]
            }
        });
        assert_eq!(
            select_acp_auth_method(&single).as_deref(),
            Some("oauth-personal")
        );

        let multi = json!({
            "result": {
                "authMethods": [
                    { "id": "  api-key  ", "name": "API Key" },
                    { "id": "oauth-personal", "name": "OAuth" }
                ]
            }
        });
        assert_eq!(select_acp_auth_method(&multi).as_deref(), Some("api-key"));
    }

    #[test]
    fn select_acp_auth_method_skips_malformed_and_returns_none_when_empty() {
        let skipped = json!({
            "result": {
                "authMethods": [
                    { "name": "missing-id" },
                    { "id": "   " },
                    { "id": 42 },
                    { "id": null },
                    "not-an-object",
                    { "id": "\tchatgpt-oauth\n" }
                ]
            }
        });
        assert_eq!(
            select_acp_auth_method(&skipped).as_deref(),
            Some("chatgpt-oauth")
        );

        let empty_arr = json!({ "result": { "authMethods": [] } });
        assert_eq!(select_acp_auth_method(&empty_arr), None);

        let missing_key = json!({ "result": { "protocolVersion": 1 } });
        assert_eq!(select_acp_auth_method(&missing_key), None);

        let wrong_type = json!({ "result": { "authMethods": { "id": "oauth" } } });
        assert_eq!(select_acp_auth_method(&wrong_type), None);

        let no_result = json!({ "error": { "code": -32000, "message": "oops" } });
        assert_eq!(select_acp_auth_method(&no_result), None);
    }

    #[test]
    fn antigravity_detection_distinguishes_third_party_acp_servers() {
        assert!(is_antigravity_acp_command(&[]));
        assert!(is_antigravity_acp_command(&[
            "agy".to_owned(),
            "acp".to_owned()
        ]));
        assert!(is_antigravity_acp_command(&[
            "/opt/tools/antigravity-acp".to_owned()
        ]));
        assert!(is_antigravity_acp_command(&[
            "/Users/dev/.t3/tools/antigravity-acp/darwin-arm64/versions/1.0/antigravity".to_owned(),
            "acp".to_owned()
        ]));
        assert!(is_antigravity_acp_request(&sample_req(Vec::new())));

        assert!(!is_antigravity_acp_command(&[
            "omp".to_owned(),
            "acp".to_owned()
        ]));
        assert!(!is_antigravity_acp_command(&[
            "opencode".to_owned(),
            "acp".to_owned()
        ]));
        assert!(!is_antigravity_acp_command(&["codex-acp".to_owned()]));
        assert!(!is_antigravity_acp_request(&sample_req(vec![
            "/Users/dev/.bun/bin/omp".to_owned(),
            "acp".to_owned()
        ])));
        assert_eq!(
            acp_binary_label(&["omp".to_owned(), "acp".to_owned()]),
            "omp"
        );
        assert_eq!(acp_binary_label(&[]), "antigravity-acp");
    }

    #[test]
    fn poll_tool_title_matching_identifies_manage_task_and_swarm_wait_only() {
        for poll in [
            "manage_task",
            "Run manage_task",
            "mcp_swarm_manage_task",
            "swarm_wait",
            "Run mcp_swarm_swarm_wait",
            "mcp_swarm_swarm_wait",
            "Run mcp_swarm_swarm_wait (Swarm MCP Server)",
        ] {
            assert!(
                super::is_poll_tool_title(poll),
                "expected poll title: {poll}"
            );
        }
        for work in [
            "edit_file",
            "write_file",
            "read_file",
            "Run mcp_swarm_run_check",
            "Run mcp_swarm_post_message",
            "File manage_task.rs",
        ] {
            assert!(
                !super::is_poll_tool_title(work),
                "unexpected poll title match: {work}"
            );
        }
    }

    #[test]
    fn auth_and_transport_error_formatting_scopes_antigravity_hints() {
        let auth_err = json!({ "code": -32000, "message": "No browser is available" });

        let agy_msg = format_acp_auth_error(&[], "oauth-personal", &auth_err);
        assert!(
            agy_msg
                .as_deref()
                .is_some_and(|m| m.contains("swarm-runner auth antigravity")),
            "Antigravity auth failure should include swarm-runner auth hint: {agy_msg:?}"
        );

        let omp_cmd = vec!["omp".to_owned(), "acp".to_owned()];
        let omp_msg = format_acp_auth_error(&omp_cmd, "bearer", &auth_err);
        assert!(
            omp_msg
                .as_deref()
                .is_some_and(|m| m.contains("omp") && !m.contains("Antigravity")),
            "third-party ACP auth failure must name binary without Antigravity hint: {omp_msg:?}"
        );

        let method_not_found = json!({ "code": -32601, "message": "Method not found" });
        assert_eq!(
            format_acp_auth_error(&omp_cmd, "bearer", &method_not_found),
            None
        );

        let codex_cmd = vec!["codex-acp".to_owned()];
        let transport_msg = format_acp_transport_error(&codex_cmd, "EOF on stdout");
        assert!(transport_msg.contains("codex-acp"));
        assert!(!transport_msg.contains("Antigravity"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn acp_run_turn_skips_auth_when_absent_and_uses_advertised_method_when_present() {
        use super::AcpDriver;

        let hub_res = tempfile::TempDir::new();
        assert!(hub_res.is_ok(), "failed to create TempDir: {hub_res:?}");
        let Ok(hub) = hub_res else {
            return;
        };
        let driver = AcpDriver::with_hub_home(hub.path().to_path_buf());

        // 1. Auth-less ACP server (no authMethods in initialize response) must NOT receive `authenticate`.
        let script_no_auth = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"authMethods":[]}}\n'
      ;;
    *'"method":"authenticate"'*)
      printf '{"jsonrpc":"2.0","id":2,"error":{"code":-32000,"message":"unexpected authenticate"}}\n'
      ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":3,"result":{"sessionId":"acp-noauth-1"}}\n'
      ;;
    *'"method":"session/prompt"'*)
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"authless ok"}}}}\n'
      printf '{"jsonrpc":"2.0","id":5,"result":{"stopReason":"end_turn"}}\n'
      exit 0
      ;;
  esac
done
"#;
        let mut req = sample_req(vec![
            "sh".to_owned(),
            "-c".to_owned(),
            script_no_auth.to_owned(),
        ]);
        req.model.clear();
        let outcome = driver.run_turn(req).await;
        assert!(outcome.is_ok(), "auth-less ACP turn failed: {outcome:?}");
        if let Ok(ok) = outcome {
            assert_eq!(ok.session_id.as_deref(), Some("acp-noauth-1"));
            assert_eq!(ok.final_text, "authless ok");
        }

        // 2. ACP server advertising custom auth method receives that exact `methodId`.
        let script_custom_auth = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"authMethods":[{"id":"custom-token"}]}}\n'
      ;;
    *'"method":"authenticate"'*'"methodId":"custom-token"'*)
      printf '{"jsonrpc":"2.0","id":2,"result":{"authenticated":true}}\n'
      ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":3,"result":{"sessionId":"acp-auth-2"}}\n'
      ;;
    *'"method":"session/prompt"'*)
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"custom auth ok"}}}}\n'
      printf '{"jsonrpc":"2.0","id":5,"result":{"stopReason":"end_turn"}}\n'
      exit 0
      ;;
  esac
done
"#;
        let mut req2 = sample_req(vec![
            "sh".to_owned(),
            "-c".to_owned(),
            script_custom_auth.to_owned(),
        ]);
        req2.model.clear();
        let outcome2 = driver.run_turn(req2).await;
        assert!(
            outcome2.is_ok(),
            "dynamic auth ACP turn failed: {outcome2:?}"
        );
        if let Ok(ok) = outcome2 {
            assert_eq!(ok.session_id.as_deref(), Some("acp-auth-2"));
            assert_eq!(ok.final_text, "custom auth ok");
        }
    }
}
