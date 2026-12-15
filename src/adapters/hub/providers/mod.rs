mod login;

use std::fs;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use login::{
    LOGIN_BACKGROUND_TIMEOUT, build_login_command, build_login_instructions,
    resolve_provider_login_spec, spawn_login_pipe_reader, wait_for_login_initial_window,
};

use crate::adapters::drivers::{TurnExecutor, TurnRequest};
use crate::adapters::hub::SwarmHub;
use crate::adapters::hub::types::{
    HubError, HubEvent, ProviderLoginResponse, ProviderSmokeTestRequest, ProviderSmokeTestResult,
};
use crate::adapters::providers::discover_providers_in;
use crate::adapters::secrets::{extract_device_code, extract_oauth_url, redact_with_vault_secrets};
use crate::core::error::CoreError;
use crate::core::providers::ProviderCatalog;
use crate::core::types::{MemberName, RoleId};

const SMOKE_TEST_TIMEOUT: Duration = Duration::from_secs(20);

impl<E: TurnExecutor + 'static> SwarmHub<E> {
    /// Stores the latest discovered `ProviderCatalog` so runs launched or resumed later receive it,
    /// and pushes it into every active run broker. Drops `last_provider_catalog` before locking
    /// `active_swarms` to keep lock ordering acyclic.
    pub fn record_provider_catalog(&self, catalog: &ProviderCatalog) {
        if let Ok(mut guard) = self.last_provider_catalog.lock() {
            *guard = Some(catalog.clone());
        }
        if let Ok(active) = self.active_swarms.lock() {
            for swarm in active.values() {
                swarm.broker.record_provider_catalog(catalog);
            }
        }
    }

    pub(super) fn apply_cached_provider_catalog(
        &self,
        broker: &crate::adapters::broker::SwarmBroker,
    ) {
        let cached = self
            .last_provider_catalog
            .lock()
            .ok()
            .and_then(|g| g.clone());
        if let Some(catalog) = cached {
            broker.record_provider_catalog(&catalog);
        }
    }

    /// Probes the provider CLIs, caches the catalog for subsequent launches, and tells every active
    /// run which ones are ready ([`crate::adapters::broker::SwarmBroker::record_provider_catalog`]).
    pub async fn discover_providers(&self) -> ProviderCatalog {
        let catalog = discover_providers_in(&self.hub_home).await;
        self.record_provider_catalog(&catalog);
        catalog
    }

    /// Triggers an interactive OAuth login flow for a supported provider (`omp`, `antigravity`,
    /// `claude`, `codex`) with bounded capture so the Hub HTTP server never blocks.
    pub async fn login_provider(
        self: &Arc<Self>,
        provider_id: &str,
    ) -> Result<ProviderLoginResponse, HubError> {
        let id = provider_id.trim().to_ascii_lowercase();
        let spec = resolve_provider_login_spec(&id)?;

        let Some(bin_path) = spec.binary else {
            return Ok(ProviderLoginResponse {
                provider: id,
                status: "not_installed".to_owned(),
                auth_url: None,
                instructions: format!("Install CLI first: {}", spec.install_hint),
                output: format!("{} CLI not found on PATH", spec.bin_label),
                ready: false,
            });
        };

        self.abort_active_login(&id);

        let mut child =
            match build_login_command(&id, &bin_path, &spec.args, &self.hub_home).spawn() {
                Ok(child) => child,
                Err(err) => {
                    let reason = redact_with_vault_secrets(&self.hub_home, &err.to_string());
                    return Ok(ProviderLoginResponse {
                        provider: id,
                        status: "failed".to_owned(),
                        auth_url: None,
                        instructions: format!(
                            "Could not start `{}`. Try running `{}` in your terminal.",
                            spec.bin_label, spec.install_hint
                        ),
                        output: format!("failed to spawn `{}`: {reason}", spec.bin_label),
                        ready: false,
                    });
                }
            };

        let captured = Arc::new(Mutex::new(String::new()));
        let url_notify = Arc::new(tokio::sync::Notify::new());
        let stdout_task = child.stdout.take().map(|pipe| {
            spawn_login_pipe_reader(pipe, Arc::clone(&captured), Arc::clone(&url_notify))
        });
        let stderr_task = child.stderr.take().map(|pipe| {
            spawn_login_pipe_reader(pipe, Arc::clone(&captured), Arc::clone(&url_notify))
        });

        let exited_status = wait_for_login_initial_window(&mut child, &url_notify).await;

        if let Some(exit_status) = exited_status {
            return Ok(self
                .finish_exited_login(
                    id,
                    spec.install_hint,
                    exit_status,
                    &captured,
                    stdout_task,
                    stderr_task,
                )
                .await);
        }

        Ok(self.spawn_background_login_reaper(
            id,
            spec.install_hint,
            child,
            &captured,
            stdout_task,
            stderr_task,
        ))
    }

    async fn finish_exited_login(
        &self,
        id: String,
        install_hint: &str,
        exit_status: std::process::ExitStatus,
        captured: &Mutex<String>,
        stdout_task: Option<tokio::task::JoinHandle<()>>,
        stderr_task: Option<tokio::task::JoinHandle<()>>,
    ) -> ProviderLoginResponse {
        if let Some(h) = stdout_task {
            let _ = tokio::time::timeout(Duration::from_millis(250), h).await;
        }
        if let Some(h) = stderr_task {
            let _ = tokio::time::timeout(Duration::from_millis(250), h).await;
        }
        let raw_output = captured.lock().map(|g| g.clone()).unwrap_or_default();
        let output = redact_with_vault_secrets(&self.hub_home, raw_output.trim());
        let auth_url = extract_oauth_url(&output);
        let device_code = extract_device_code(&output);
        let catalog = self.discover_providers().await;
        let ready = catalog
            .providers
            .iter()
            .any(|p| p.id.as_str() == id && p.ready);
        self.emit(HubEvent::SettingsUpdated);

        let status = if exit_status.success() {
            "completed"
        } else {
            "failed"
        };
        let instructions = build_login_instructions(
            &id,
            status,
            ready,
            auth_url.as_deref(),
            device_code.as_deref(),
            install_hint,
        );
        ProviderLoginResponse {
            provider: id,
            status: status.to_owned(),
            auth_url,
            instructions,
            output,
            ready,
        }
    }

    fn spawn_background_login_reaper(
        self: &Arc<Self>,
        id: String,
        install_hint: &str,
        mut child: tokio::process::Child,
        captured: &Mutex<String>,
        stdout_task: Option<tokio::task::JoinHandle<()>>,
        stderr_task: Option<tokio::task::JoinHandle<()>>,
    ) -> ProviderLoginResponse {
        let raw_output = captured.lock().map(|g| g.clone()).unwrap_or_default();
        let output = redact_with_vault_secrets(&self.hub_home, raw_output.trim());
        let auth_url = extract_oauth_url(&output);
        let device_code = extract_device_code(&output);

        let bg_hub = Arc::clone(self);
        let bg_id = id.clone();
        let handle = tokio::spawn(async move {
            let _ = tokio::time::timeout(LOGIN_BACKGROUND_TIMEOUT, child.wait()).await;
            let _ = child.kill().await;
            let _ = child.wait().await;
            if let Some(h) = stdout_task {
                h.abort();
            }
            if let Some(h) = stderr_task {
                h.abort();
            }
            if let Ok(mut map) = bg_hub.active_logins.lock() {
                map.remove(&bg_id);
            }
            bg_hub.emit(HubEvent::SettingsUpdated);
        });
        if let Ok(mut map) = self.active_logins.lock() {
            map.insert(id.clone(), handle.abort_handle());
        }

        let instructions = build_login_instructions(
            &id,
            "awaiting_browser",
            false,
            auth_url.as_deref(),
            device_code.as_deref(),
            install_hint,
        );

        ProviderLoginResponse {
            provider: id,
            status: "awaiting_browser".to_owned(),
            auth_url,
            instructions,
            output,
            ready: false,
        }
    }

    fn abort_active_login(&self, provider_id: &str) {
        if let Ok(mut map) = self.active_logins.lock() {
            if let Some(handle) = map.remove(provider_id) {
                handle.abort();
            }
        }
    }

    pub async fn test_provider_model(
        &self,
        req: ProviderSmokeTestRequest,
    ) -> Result<ProviderSmokeTestResult, HubError> {
        let driver = req.driver.trim();
        let model = req.model.trim();
        if driver.is_empty() {
            return Err(HubError::Core(CoreError::InvalidConfig(
                "driver must not be empty".to_owned(),
            )));
        }
        if model.is_empty() {
            return Err(HubError::Core(CoreError::InvalidConfig(
                "model must not be empty".to_owned(),
            )));
        }

        let scratch_dir = self.hub_home.join("smoke-test");
        let work_dir = if fs::create_dir_all(&scratch_dir).is_ok() {
            scratch_dir
        } else {
            std::env::temp_dir()
        };

        let member = MemberName::parse_any("probe").unwrap_or_else(|_| MemberName::coordinator());
        let turn_req = TurnRequest {
            member,
            role: RoleId::Coordinator,
            driver: driver.to_owned(),
            model: model.to_owned(),
            acp_command: req.command,
            billing: req.billing,
            cwd: work_dir.clone(),
            run_dir: work_dir,
            system_prompt:
                "You are responding to a connectivity smoke test. Reply briefly with OK.".to_owned(),
            user_message: "Reply with OK".to_owned(),
            attachments: Vec::new(),
            mcp_url: String::new(),
            mcp_token: String::new(),
            resume_session_id: None,
            fork_session: false,
            read_only: true,
            keep_warm: false,
            reasoning_effort: None,
            activity_tx: None,
        };

        let started = Instant::now();
        let outcome =
            tokio::time::timeout(SMOKE_TEST_TIMEOUT, self.executor.execute_turn(turn_req)).await;
        let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

        match outcome {
            Ok(Ok(turn)) => Ok(ProviderSmokeTestResult {
                ok: true,
                latency_ms,
                output: redact_with_vault_secrets(&self.hub_home, &turn.final_text),
                error: None,
            }),
            Ok(Err(err)) => Ok(ProviderSmokeTestResult {
                ok: false,
                latency_ms,
                output: String::new(),
                error: Some(redact_with_vault_secrets(&self.hub_home, &err.to_string())),
            }),
            Err(_) => Ok(ProviderSmokeTestResult {
                ok: false,
                latency_ms,
                output: String::new(),
                error: Some(format!(
                    "smoke test timed out after {}s",
                    SMOKE_TEST_TIMEOUT.as_secs()
                )),
            }),
        }
    }
}
