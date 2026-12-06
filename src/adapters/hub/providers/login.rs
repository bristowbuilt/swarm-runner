use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::adapters::hub::types::HubError;
use crate::adapters::providers::find_provider_binary;
use crate::adapters::secrets::{apply_vault_env_tokio, extract_oauth_url};
use crate::core::error::CoreError;
use crate::core::service::augment_daemon_path;

pub(super) const LOGIN_INITIAL_CAPTURE_TIMEOUT: Duration = Duration::from_secs(4);
pub(super) const LOGIN_URL_GRACE_WINDOW: Duration = Duration::from_millis(400);
pub(super) const LOGIN_BACKGROUND_TIMEOUT: Duration = Duration::from_secs(120);
pub(super) const LOGIN_OUTPUT_MAX_BYTES: usize = 16 * 1024;

pub(super) struct ProviderLoginSpec {
    pub(super) binary: Option<PathBuf>,
    pub(super) bin_label: &'static str,
    pub(super) args: Vec<&'static str>,
    pub(super) install_hint: &'static str,
}

pub(super) fn resolve_provider_login_spec(
    provider_id: &str,
) -> Result<ProviderLoginSpec, HubError> {
    match provider_id {
        "omp" => {
            let mut extras = Vec::new();
            if let Some(home) = std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|p| !p.as_os_str().is_empty())
            {
                extras.push(home.join(".bun/bin/omp"));
            }
            Ok(ProviderLoginSpec {
                binary: find_provider_binary("omp", &extras),
                bin_label: "omp",
                args: vec!["login"],
                install_hint: "bun install -g @oh-my-pi/omp && omp login",
            })
        }
        "antigravity" => {
            let binary = std::env::current_exe()
                .ok()
                .or_else(|| find_provider_binary("swarm-runner", &[]));
            Ok(ProviderLoginSpec {
                binary,
                bin_label: "swarm-runner",
                args: vec!["auth", "antigravity"],
                install_hint: "swarm-runner auth antigravity",
            })
        }
        "claude" => Ok(ProviderLoginSpec {
            binary: find_provider_binary("claude", &[]),
            bin_label: "claude",
            // Claude Code 2 dropped `claude login`; it now starts a session named "login".
            args: vec!["auth", "login"],
            install_hint: "claude auth login",
        }),
        "codex" => Ok(ProviderLoginSpec {
            binary: find_provider_binary("codex", &[]),
            bin_label: "codex",
            args: vec!["login"],
            install_hint: "codex login",
        }),
        "pi" | "opencode" => Err(HubError::Core(CoreError::InvalidConfig(format!(
            "provider '{provider_id}' does not support 1-click OAuth login; configure an API key in API Keys instead"
        )))),
        other => Err(HubError::ProviderNotFound(other.to_owned())),
    }
}

pub(super) fn spawn_login_pipe_reader<R>(
    pipe: R,
    captured: Arc<Mutex<String>>,
    url_notify: Arc<tokio::sync::Notify>,
) -> tokio::task::JoinHandle<()>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        use tokio::io::{AsyncBufReadExt, BufReader};

        let mut lines = BufReader::new(pipe).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let has_url = extract_oauth_url(&line).is_some();
            if let Ok(mut buf) = captured.lock() {
                if buf.len() < LOGIN_OUTPUT_MAX_BYTES {
                    if !buf.is_empty() {
                        buf.push('\n');
                    }
                    let remaining = LOGIN_OUTPUT_MAX_BYTES.saturating_sub(buf.len());
                    if line.len() <= remaining {
                        buf.push_str(&line);
                    } else {
                        let cut = line
                            .char_indices()
                            .take_while(|(idx, _)| *idx < remaining)
                            .last()
                            .map_or(0, |(idx, ch)| idx + ch.len_utf8());
                        buf.push_str(&line[..cut]);
                    }
                }
            }
            if has_url {
                url_notify.notify_one();
            }
        }
    })
}

pub(super) async fn wait_for_login_initial_window(
    child: &mut tokio::process::Child,
    url_notify: &tokio::sync::Notify,
) -> Option<std::process::ExitStatus> {
    let deadline = tokio::time::Instant::now() + LOGIN_INITIAL_CAPTURE_TIMEOUT;
    tokio::select! {
        res = child.wait() => res.ok(),
        () = url_notify.notified() => {
            let grace_deadline = std::cmp::min(
                tokio::time::Instant::now() + LOGIN_URL_GRACE_WINDOW,
                deadline,
            );
            tokio::select! {
                res = child.wait() => res.ok(),
                () = tokio::time::sleep_until(grace_deadline) => child.try_wait().ok().flatten(),
            }
        }
        () = tokio::time::sleep_until(deadline) => child.try_wait().ok().flatten(),
    }
}

pub(super) fn build_login_command(
    provider_id: &str,
    bin_path: &Path,
    args: &[&str],
    hub_home: &Path,
) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(bin_path);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    if let Some(home) = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
    {
        let current = std::env::var("PATH").unwrap_or_default();
        cmd.env(
            "PATH",
            augment_daemon_path(&current, &home.to_string_lossy()),
        );
    }
    if provider_id != "antigravity" {
        apply_vault_env_tokio(&mut cmd, hub_home);
    }
    cmd
}

pub(super) fn build_login_instructions(
    provider_id: &str,
    status: &str,
    ready: bool,
    auth_url: Option<&str>,
    device_code: Option<&str>,
    install_hint: &str,
) -> String {
    match status {
        "completed" if ready => format!("{provider_id} sign-in completed and provider is ready."),
        "completed" => format!(
            "{provider_id} login exited cleanly. Click Refresh Probes if readiness has not updated yet."
        ),
        "awaiting_browser" => {
            let mut parts = Vec::new();
            if auth_url.is_some() {
                parts.push(
                    "Open the sign-in URL below in your browser to finish authentication."
                        .to_owned(),
                );
            } else {
                parts.push("Complete sign-in in the browser window that opened.".to_owned());
            }
            if let Some(code) = device_code {
                parts.push(format!("Device code: {code}."));
            }
            parts.push(
                "Provider readiness will refresh automatically once sign-in finishes.".to_owned(),
            );
            parts.join(" ")
        }
        _ => {
            let mut msg = format!(
                "{provider_id} sign-in did not complete automatically. Run `{install_hint}` in your terminal or configure an API key below."
            );
            if let Some(code) = device_code {
                msg.push_str(" (Device code: ");
                msg.push_str(code);
                msg.push(')');
            }
            msg
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{build_login_instructions, resolve_provider_login_spec};

    #[test]
    fn claude_sign_in_uses_the_current_command_and_says_it_plainly() {
        let Ok(spec) = resolve_provider_login_spec("claude") else {
            unreachable!("claude is a known provider");
        };
        assert_eq!(spec.args, ["auth", "login"]);
        let failed =
            build_login_instructions("claude", "failed", false, None, None, spec.install_hint);
        assert!(
            failed.contains("Run `claude auth login` in your terminal"),
            "{failed}"
        );
    }
}
