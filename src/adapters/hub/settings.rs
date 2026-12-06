use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use crate::adapters::config::{
    ModelsConfig, ProjectConfig, global_models_config_path, load_global_models_config,
    save_global_models_config,
};
use crate::adapters::drivers::TurnExecutor;
use crate::adapters::jigs::run_doctor_checks;
use crate::adapters::packs_loader::PacksLoader;
use crate::adapters::providers::resolve_effective_models_config;
use crate::adapters::remote_auth::{
    PairingGrant, RemoteAccessConfig, RemoteSettingsView, build_pairing_url,
    build_remote_settings_view, create_pairing_token as remote_create_pairing_token,
    detect_lan_or_tailscale_ip, read_remote_config as remote_read_config,
    redeem_pairing_token as remote_redeem_pairing_token,
    update_remote_settings as remote_update_settings,
};
use crate::adapters::secrets::{
    delete_secret as vault_delete_secret, list_secret_summaries, set_secret as vault_set_secret,
};
use crate::adapters::service::plist_path as service_plist_path;
use crate::core::error::CoreError;
use crate::core::remote_auth::DEFAULT_PAIR_TTL_SECS;
use crate::core::secrets::SecretSummary;
use crate::core::service::{SERVICE_LABEL, parse_launchctl_pid};

use super::SwarmHub;
use super::types::{
    DaemonDiagnostics, DeleteSecretResponse, DiagnosticsReport, HubError, HubEvent,
    ModelsSettingsResponse, ProvidersSummary, RemoteSettingsUpdateResponse,
    SaveModelsSettingsResponse, SaveSecretResponse,
};

const DAEMON_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

impl<E: TurnExecutor + 'static> SwarmHub<E> {
    pub fn list_secrets(&self) -> Result<Vec<SecretSummary>, HubError> {
        Ok(list_secret_summaries(&self.hub_home)?)
    }

    pub fn save_secret(&self, key: &str, value: &str) -> Result<SaveSecretResponse, HubError> {
        let summary = vault_set_secret(&self.hub_home, key, value)?;
        self.emit(HubEvent::SettingsUpdated);
        Ok(SaveSecretResponse {
            saved: true,
            summary,
        })
    }

    pub fn delete_secret(&self, key: &str) -> Result<DeleteSecretResponse, HubError> {
        let valid_key = vault_delete_secret(&self.hub_home, key)?;
        self.emit(HubEvent::SettingsUpdated);
        Ok(DeleteSecretResponse {
            deleted: true,
            key: valid_key,
        })
    }

    pub fn remote_config(&self) -> Result<RemoteAccessConfig, HubError> {
        Ok(remote_read_config(&self.hub_home)?)
    }

    pub fn get_remote_settings(&self) -> Result<RemoteSettingsView, HubError> {
        Ok(build_remote_settings_view(&self.hub_home, self.hub_port())?)
    }

    pub fn update_remote_settings(
        &self,
        enabled: Option<bool>,
        bind_addr: Option<&str>,
        generate_pair_token: bool,
        ttl_secs: Option<u64>,
    ) -> Result<RemoteSettingsUpdateResponse, HubError> {
        if enabled.is_some() || bind_addr.is_some() {
            let _ = remote_update_settings(&self.hub_home, enabled, bind_addr)?;
        }
        let pairing = if generate_pair_token {
            let (record, _cfg) = remote_create_pairing_token(
                &self.hub_home,
                ttl_secs.unwrap_or(DEFAULT_PAIR_TTL_SECS),
                false,
            )?;
            let host = detect_lan_or_tailscale_ip();
            let port = self.hub_port();
            let url = build_pairing_url(&host, port, &record.token);
            let actual_ttl = record
                .expires_at_epoch_secs
                .saturating_sub(record.created_at_epoch_secs);
            Some(PairingGrant {
                token: record.token,
                url,
                expires_at_epoch_secs: record.expires_at_epoch_secs,
                ttl_secs: actual_ttl,
            })
        } else {
            None
        };
        let settings = self.get_remote_settings()?;
        self.emit(HubEvent::SettingsUpdated);
        Ok(RemoteSettingsUpdateResponse { settings, pairing })
    }

    pub fn redeem_pairing_token(&self, candidate: &str) -> Result<Option<String>, HubError> {
        Ok(remote_redeem_pairing_token(&self.hub_home, candidate)?)
    }

    pub async fn get_models_settings(
        &self,
        repo_id: Option<&str>,
    ) -> Result<ModelsSettingsResponse, HubError> {
        let repo_path = match repo_id {
            Some(id) if !id.trim().is_empty() => {
                let repo = self.get_repo(id.trim())?;
                Some(PathBuf::from(repo.path))
            }
            _ => None,
        };

        let global_config = load_global_models_config(&self.hub_home)?;
        let has_global_override = global_config.is_some();
        let (effective_config, source) =
            resolve_effective_models_config(repo_path.as_deref(), &self.hub_home).await?;
        let global_path = global_models_config_path(&self.hub_home)
            .to_string_lossy()
            .into_owned();

        Ok(ModelsSettingsResponse {
            global_config,
            effective_config,
            source,
            global_path,
            has_global_override,
        })
    }

    pub fn save_global_models_settings(
        &self,
        cfg: ModelsConfig,
    ) -> Result<SaveModelsSettingsResponse, HubError> {
        cfg.validate_for_save().map_err(CoreError::InvalidConfig)?;
        let saved_path = save_global_models_config(&self.hub_home, &cfg)?;
        self.emit(HubEvent::SettingsUpdated);
        Ok(SaveModelsSettingsResponse {
            saved: true,
            config: cfg,
            global_path: saved_path.to_string_lossy().into_owned(),
        })
    }

    pub async fn collect_diagnostics(&self) -> DiagnosticsReport {
        let tools_task = tokio::task::spawn_blocking(|| {
            let mut cfg = ProjectConfig::default();
            cfg.project.jigs.push("typescript".to_owned());
            run_doctor_checks(&cfg)
        });
        let (tools_res, catalog, daemon, self_update) = tokio::join!(
            tools_task,
            self.discover_providers(),
            probe_daemon_diagnostics(),
            self.collect_self_update_status()
        );
        let tools = tools_res.unwrap_or_default();
        let embedded_packs_ok = PacksLoader::verify_embedded_packs_available();
        let hub_home = self.hub_home.to_string_lossy().into_owned();
        let binary_path = std::env::current_exe()
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "swarm-runner".to_owned());
        let providers_summary = ProvidersSummary {
            total: catalog.providers.len(),
            installed: catalog.providers.iter().filter(|p| p.installed).count(),
            ready: catalog.providers.iter().filter(|p| p.ready).count(),
        };

        DiagnosticsReport {
            tools,
            embedded_packs_ok,
            hub_home,
            binary_path,
            providers_summary,
            daemon,
            self_update,
        }
    }
}

async fn probe_daemon_diagnostics() -> DaemonDiagnostics {
    let plist_buf = service_plist_path()
        .unwrap_or_else(|_| PathBuf::from(format!("~/Library/LaunchAgents/{SERVICE_LABEL}.plist")));
    let installed = plist_buf.is_file();
    let plist_path = plist_buf.to_string_lossy().into_owned();

    let (running, pid) = if cfg!(target_os = "macos") {
        probe_launchd_running_and_pid().await
    } else {
        (false, None)
    };

    DaemonDiagnostics {
        label: SERVICE_LABEL.to_owned(),
        installed,
        running,
        pid,
        plist_path,
    }
}

async fn probe_launchd_running_and_pid() -> (bool, Option<u32>) {
    let mut id_cmd = tokio::process::Command::new("id");
    id_cmd
        .arg("-u")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let Ok(Ok(id_out)) = tokio::time::timeout(DAEMON_PROBE_TIMEOUT, id_cmd.output()).await else {
        return (false, None);
    };
    if !id_out.status.success() {
        return (false, None);
    }
    let uid = String::from_utf8_lossy(&id_out.stdout).trim().to_owned();
    if uid.is_empty() {
        return (false, None);
    }

    let target = format!("gui/{uid}/{SERVICE_LABEL}");
    let mut lc_cmd = tokio::process::Command::new("launchctl");
    lc_cmd
        .args(["print", &target])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let Ok(Ok(lc_out)) = tokio::time::timeout(DAEMON_PROBE_TIMEOUT, lc_cmd.output()).await else {
        return (false, None);
    };
    if !lc_out.status.success() {
        return (false, None);
    }
    let stdout = String::from_utf8_lossy(&lc_out.stdout);
    let pid = parse_launchctl_pid(&stdout);
    let running = pid.is_some() || stdout.contains("state = running");
    (running, pid)
}
