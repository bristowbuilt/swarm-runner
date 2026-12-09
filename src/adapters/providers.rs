//! Async concurrent, timeout-bounded discovery for universal agent harnesses.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use crate::adapters::config::{
    ConfigError, default_hub_home, load_global_models_config, load_repo_models_config,
};
use crate::adapters::drivers::acp::{antigravity_auth_ready, discover_antigravity_acp_command};
use crate::adapters::drivers::claude_cli::{ClaudeLogin, claude_login};
use crate::adapters::platform::{
    augment_path_for_current_platform, background_tokio_command, configure_background_command,
    find_executable_in_path, resolve_command_for_execution, user_appdata_dir, user_home_dir,
    user_local_appdata_dir,
};
use crate::adapters::secrets::{apply_env_map_tokio, load_secret_env_map, redact_with_env_map};
use crate::core::providers::{
    DiscoveredModel, DiscoveredProvider, ModelsConfig, ModelsConfigSource, ProviderCatalog,
    ProviderId, parse_omp_models_json, parse_omp_usage_json,
};

/// Per-subprocess probe timeout so `GET /api/providers` stays fast even if a CLI hangs.
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// Dedicated timeout for spawn preflight checks so cold launches do not false-alarm.
pub const PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(8);

/// Shared effective `ModelsConfig` resolver used across Hub Settings API, Hub Advisor,
/// `SwarmBroker`, and CLI commands.
///
/// Enforces strict whole-file precedence:
/// 1. Repo override (`<repo>/.swarm/models.toml` or `<repo>/models.toml`) -> `ModelsConfigSource::Repo`
/// 2. Global override (`<hub_home>/models.toml`) -> `ModelsConfigSource::Global`
/// 3. Live provider discovery (`discover_providers().await.recommended_config`) -> `ModelsConfigSource::Auto`
///
/// Checks repo and global files synchronously first so explicit configs never pay discovery cost,
/// and propagates parse/validation errors instead of silently falling back to hardcoded defaults.
pub async fn resolve_effective_models_config(
    repo_root: Option<&Path>,
    hub_home: &Path,
) -> Result<(ModelsConfig, ModelsConfigSource), ConfigError> {
    if let Some(repo) = repo_root {
        if let Some(repo_cfg) = load_repo_models_config(repo)? {
            return Ok((repo_cfg, ModelsConfigSource::Repo));
        }
    }
    if let Some(global_cfg) = load_global_models_config(hub_home)? {
        return Ok((global_cfg, ModelsConfigSource::Global));
    }
    let catalog = discover_providers_in(hub_home).await;
    Ok((catalog.recommended_config, ModelsConfigSource::Auto))
}

/// Synchronous companion to [`resolve_effective_models_config`] for sync constructors such as
/// `SwarmBroker::open`. Checks repo and global config files synchronously with zero overhead and
/// only runs `discover_providers_in(hub_home)` on a dedicated helper runtime thread when neither
/// file exists, making it safe to call from both non-Tokio and current-thread/multi-thread Tokio
/// contexts.
pub fn resolve_effective_models_config_blocking(
    repo_root: Option<&Path>,
    hub_home: &Path,
) -> Result<(ModelsConfig, ModelsConfigSource), ConfigError> {
    if let Some(repo) = repo_root {
        if let Some(repo_cfg) = load_repo_models_config(repo)? {
            return Ok((repo_cfg, ModelsConfigSource::Repo));
        }
    }
    if let Some(global_cfg) = load_global_models_config(hub_home)? {
        return Ok((global_cfg, ModelsConfigSource::Global));
    }

    let hub_home_owned = hub_home.to_path_buf();
    let recommended = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()
            .map(|rt| {
                rt.block_on(discover_providers_in(&hub_home_owned))
                    .recommended_config
            })
    })
    .join()
    .ok()
    .flatten()
    .unwrap_or_default();

    Ok((recommended, ModelsConfigSource::Auto))
}

/// Probes all 6 supported provider harnesses concurrently with bounded per-probe timeouts
/// using the default hub home (`~/.swarm-runner` / `SWARM_HUB_HOME`) secrets vault and computes
/// smart default routing recommendations.
pub async fn discover_providers() -> ProviderCatalog {
    discover_providers_in(&default_hub_home()).await
}

/// Probes all 6 supported provider harnesses concurrently with bounded per-probe timeouts,
/// injecting validated secrets from `<hub_home>/secrets.json` without overwriting explicit
/// user environment overrides.
pub async fn discover_providers_in(hub_home: &Path) -> ProviderCatalog {
    let vault_env = load_secret_env_map(hub_home);
    let claude_vault = vault_env.clone();
    let codex_vault = vault_env.clone();
    let (omp, claude, antigravity, codex, pi, opencode) = tokio::join!(
        probe_omp(&vault_env),
        probe_blocking(ProviderId::Claude, move || probe_claude(&claude_vault)),
        probe_blocking(ProviderId::Antigravity, probe_antigravity),
        probe_blocking(ProviderId::Codex, move || probe_codex(&codex_vault)),
        probe_pi(&vault_env),
        probe_opencode(&vault_env),
    );

    ProviderCatalog::from_providers(vec![omp, claude, antigravity, codex, pi, opencode])
}

async fn probe_blocking<F>(id: ProviderId, f: F) -> DiscoveredProvider
where
    F: FnOnce() -> DiscoveredProvider + Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(provider) => provider,
        Err(_) => DiscoveredProvider {
            id,
            label: id.as_str().to_owned(),
            driver: id.default_driver().to_owned(),
            installed: false,
            ready: false,
            detail: "blocking probe task cancelled".to_owned(),
            models: Vec::new(),
            accounts: Vec::new(),
        },
    }
}

async fn probe_omp(vault_env: &BTreeMap<String, String>) -> DiscoveredProvider {
    let mut extras = Vec::new();
    if let Some(home) = home_dir() {
        extras.push(home.join(".bun/bin/omp"));
    }
    let Some(omp_bin) = find_binary("omp", &extras) else {
        return DiscoveredProvider {
            id: ProviderId::Omp,
            label: "Oh My Pi (omp)".to_owned(),
            driver: "acp".to_owned(),
            installed: false,
            ready: false,
            detail: "omp binary not found on PATH or ~/.bun/bin/omp".to_owned(),
            models: Vec::new(),
            accounts: Vec::new(),
        };
    };

    let omp_bin_str = omp_bin.to_string_lossy().into_owned();
    let (models_res, usage_res) = tokio::join!(
        run_bounded_command(&omp_bin, &["models", "--json"], vault_env),
        run_bounded_command(&omp_bin, &["usage", "--json"], vault_env),
    );

    let mut models = match &models_res {
        ProbeOutput::Success(stdout, _) => parse_omp_models_json(stdout),
        ProbeOutput::Failed(_) | ProbeOutput::TimedOut => Vec::new(),
    };
    for model in &mut models {
        "acp".clone_into(&mut model.driver);
        model.command = vec![omp_bin_str.clone(), "acp".to_owned()];
    }

    let accounts = match &usage_res {
        ProbeOutput::Success(stdout, _) => parse_omp_usage_json(stdout),
        ProbeOutput::Failed(_) | ProbeOutput::TimedOut => Vec::new(),
    };

    let healthy_models = matches!(models_res, ProbeOutput::Success(..));
    let auth_ready = !models.is_empty() || !accounts.is_empty() || healthy_models;
    let preflight = if healthy_models {
        SpawnPreflightOutcome::Ready {
            resolved_path: omp_bin.clone(),
        }
    } else {
        run_spawn_preflight_async(ProviderId::Omp, omp_bin.clone(), vault_env).await
    };

    let ready_detail = format!(
        "{} models, {} usage reports via {}",
        models.len(),
        accounts.len(),
        omp_bin.display()
    );
    let unauth_detail = match models_res {
        ProbeOutput::TimedOut => format!("omp probe timed out ({})", omp_bin.display()),
        ProbeOutput::Failed(reason) => {
            format!(
                "omp installed at {} but probe failed: {reason}",
                omp_bin.display()
            )
        }
        ProbeOutput::Success(..) => format!("omp installed at {}", omp_bin.display()),
    };
    let (ready, detail) = evaluate_provider_preflight(
        ProviderId::Omp,
        auth_ready,
        &preflight,
        &ready_detail,
        &unauth_detail,
    );

    DiscoveredProvider {
        id: ProviderId::Omp,
        label: "Oh My Pi (omp)".to_owned(),
        driver: "acp".to_owned(),
        installed: true,
        ready,
        detail,
        models,
        accounts,
    }
}

fn probe_claude(vault_env: &BTreeMap<String, String>) -> DiscoveredProvider {
    let bin = find_binary("claude", &[]);
    let installed = bin.is_some();
    let auth_ready = claude_auth_ready(vault_env);

    let models = vec![
        DiscoveredModel {
            id: "opus".to_owned(),
            label: "Claude Opus".to_owned(),
            provider: "claude".to_owned(),
            driver: "claude".to_owned(),
            command: Vec::new(),
            context_window: Some(200_000),
            note: Some("Flagship reasoning & review model".to_owned()),
        },
        DiscoveredModel {
            id: "sonnet".to_owned(),
            label: "Claude Sonnet".to_owned(),
            provider: "claude".to_owned(),
            driver: "claude".to_owned(),
            command: Vec::new(),
            context_window: Some(200_000),
            note: Some("Balanced coding & implementation model".to_owned()),
        },
        DiscoveredModel {
            id: "haiku".to_owned(),
            label: "Claude Haiku".to_owned(),
            provider: "claude".to_owned(),
            driver: "claude".to_owned(),
            command: Vec::new(),
            context_window: Some(200_000),
            note: Some("Fast lightweight model".to_owned()),
        },
    ];

    let (ready, detail) = match &bin {
        Some(path) => {
            let preflight = run_spawn_preflight(ProviderId::Claude, path, vault_env);
            let ready_detail = if auth_ready && preflight.is_ready() {
                match claude_login(&path.to_string_lossy(), &[]) {
                    Some(ClaudeLogin::Subscription(plan)) => format!(
                        "ready via {} · runs on your Claude {}subscription, not an API key",
                        path.display(),
                        plan.map(|p| format!("{} ", capitalize(&p)))
                            .unwrap_or_default()
                    ),
                    Some(ClaudeLogin::NoSubscription)
                        if env_or_vault_non_empty("ANTHROPIC_API_KEY", vault_env) =>
                    {
                        format!(
                            "ready via {} · runs on ANTHROPIC_API_KEY, billed per use (no Claude subscription signed in)",
                            path.display()
                        )
                    }
                    _ => format!("ready via {}", path.display()),
                }
            } else {
                format!("ready via {}", path.display())
            };
            let unauth_detail = format!(
                "installed at {} — run `claude auth login` or set ANTHROPIC_API_KEY",
                path.display()
            );
            evaluate_provider_preflight(
                ProviderId::Claude,
                auth_ready,
                &preflight,
                &ready_detail,
                &unauth_detail,
            )
        }
        None => (false, "claude CLI not found on PATH".to_owned()),
    };

    DiscoveredProvider {
        id: ProviderId::Claude,
        label: "Claude Code".to_owned(),
        driver: "claude".to_owned(),
        installed,
        ready,
        detail,
        models,
        accounts: Vec::new(),
    }
}

fn probe_antigravity() -> DiscoveredProvider {
    let cmd = discover_antigravity_acp_command();
    let installed = cmd.is_some();
    let auth_ready = antigravity_auth_ready();

    let models = vec![DiscoveredModel {
        id: "neon".to_owned(),
        label: "Gemini Neon".to_owned(),
        provider: "antigravity".to_owned(),
        driver: "acp".to_owned(),
        command: Vec::new(),
        context_window: Some(1_000_000),
        note: Some("Antigravity ACP default builder model".to_owned()),
    }];

    let (ready, detail) = match cmd.as_deref().and_then(|c| c.first()) {
        Some(bin) => {
            let preflight =
                run_spawn_preflight(ProviderId::Antigravity, Path::new(bin), &BTreeMap::new());
            evaluate_provider_preflight(
                ProviderId::Antigravity,
                auth_ready,
                &preflight,
                &format!("ready via {bin}"),
                &format!("installed ({bin}) — run `swarm-runner auth antigravity`"),
            )
        }
        None => (false, "agy / antigravity-acp not found".to_owned()),
    };

    DiscoveredProvider {
        id: ProviderId::Antigravity,
        label: "Antigravity ACP".to_owned(),
        driver: "acp".to_owned(),
        installed,
        ready,
        detail,
        models,
        accounts: Vec::new(),
    }
}

fn probe_codex(vault_env: &BTreeMap<String, String>) -> DiscoveredProvider {
    let codex_bin = find_binary("codex", &[]);
    let codex_acp_bin = find_binary("codex-acp", &[]);
    let installed = codex_bin.is_some() || codex_acp_bin.is_some();
    let auth_ready = codex_auth_ready(vault_env);

    let (driver, command, bin_label) = if let Some(path) = codex_bin {
        ("codex".to_owned(), Vec::new(), Some(path))
    } else if let Some(path) = codex_acp_bin {
        let cmd = vec![path.to_string_lossy().into_owned()];
        ("acp".to_owned(), cmd, Some(path))
    } else {
        ("codex".to_owned(), Vec::new(), None)
    };

    let models = vec![
        DiscoveredModel {
            id: "gpt-5.4".to_owned(),
            label: "GPT-5.4".to_owned(),
            provider: "codex".to_owned(),
            driver: driver.clone(),
            command: command.clone(),
            context_window: Some(272_000),
            note: Some("Flagship Codex reasoning & coding model".to_owned()),
        },
        DiscoveredModel {
            id: "gpt-5-codex".to_owned(),
            label: "GPT-5 Codex".to_owned(),
            provider: "codex".to_owned(),
            driver: driver.clone(),
            command: command.clone(),
            context_window: Some(272_000),
            note: Some("Codex code-specialized model".to_owned()),
        },
        DiscoveredModel {
            id: "o3".to_owned(),
            label: "OpenAI o3".to_owned(),
            provider: "codex".to_owned(),
            driver: driver.clone(),
            command,
            context_window: Some(200_000),
            note: Some("Deep reasoning model".to_owned()),
        },
    ];

    let (ready, detail) = match bin_label {
        Some(path) => {
            let preflight = run_spawn_preflight(ProviderId::Codex, &path, vault_env);
            let ready_detail = match codex_login(vault_env) {
                Some(CodexLogin::ChatGpt) => format!(
                    "ready via {} · runs on your ChatGPT subscription",
                    path.display()
                ),
                Some(CodexLogin::ApiKey) => format!(
                    "ready via {} · runs on OPENAI_API_KEY, billed per use (not signed in with ChatGPT)",
                    path.display()
                ),
                None => format!("ready via {}", path.display()),
            };
            let unauth_detail = format!(
                "installed at {} — run `codex login` or set OPENAI_API_KEY",
                path.display()
            );
            evaluate_provider_preflight(
                ProviderId::Codex,
                auth_ready,
                &preflight,
                &ready_detail,
                &unauth_detail,
            )
        }
        None => (false, "codex / codex-acp not found on PATH".to_owned()),
    };

    DiscoveredProvider {
        id: ProviderId::Codex,
        label: "OpenAI Codex".to_owned(),
        driver,
        installed,
        ready,
        detail,
        models,
        accounts: Vec::new(),
    }
}

async fn probe_pi(vault_env: &BTreeMap<String, String>) -> DiscoveredProvider {
    let Some(pi_bin) = find_binary("pi", &[]) else {
        return DiscoveredProvider {
            id: ProviderId::Pi,
            label: "Pi Coding Agent".to_owned(),
            driver: "pi".to_owned(),
            installed: false,
            ready: false,
            detail: "pi CLI not found on PATH".to_owned(),
            models: pi_fallback_models(),
            accounts: Vec::new(),
        };
    };

    let probe = run_bounded_command(&pi_bin, &["--list-models"], vault_env).await;
    let probe_ok = matches!(probe, ProbeOutput::Success(..));
    let probed_models = match &probe {
        // pi prints its model table to standard error, and nothing to standard output.
        ProbeOutput::Success(stdout, stderr) => parse_pi_model_list(&format!("{stdout}\n{stderr}")),
        ProbeOutput::Failed(_) | ProbeOutput::TimedOut => Vec::new(),
    };

    let preflight = if probe_ok {
        SpawnPreflightOutcome::Ready {
            resolved_path: pi_bin.clone(),
        }
    } else {
        run_spawn_preflight_async(ProviderId::Pi, pi_bin.clone(), vault_env).await
    };
    let auth_ready = pi_auth_ready(vault_env) || !probed_models.is_empty();
    let models = if probed_models.is_empty() {
        pi_fallback_models()
    } else {
        probed_models
    };

    let ready_detail = format!("{} models via {}", models.len(), pi_bin.display());
    let unauth_detail = format!(
        "installed at {} — configure ~/.pi/agent/auth.json or provider API key",
        pi_bin.display()
    );
    let (ready, detail) = evaluate_provider_preflight(
        ProviderId::Pi,
        auth_ready,
        &preflight,
        &ready_detail,
        &unauth_detail,
    );

    DiscoveredProvider {
        id: ProviderId::Pi,
        label: "Pi Coding Agent".to_owned(),
        driver: "pi".to_owned(),
        installed: true,
        ready,
        detail,
        models,
        accounts: Vec::new(),
    }
}

async fn probe_opencode(vault_env: &BTreeMap<String, String>) -> DiscoveredProvider {
    let Some(opencode_bin) = find_binary("opencode", &[]) else {
        return DiscoveredProvider {
            id: ProviderId::Opencode,
            label: "OpenCode".to_owned(),
            driver: "acp".to_owned(),
            installed: false,
            ready: false,
            detail: "opencode CLI not found on PATH".to_owned(),
            models: opencode_fallback_models(&["opencode".to_owned(), "acp".to_owned()]),
            accounts: Vec::new(),
        };
    };

    let acp_cmd = vec![
        opencode_bin.to_string_lossy().into_owned(),
        "acp".to_owned(),
    ];
    let probe = run_bounded_command(&opencode_bin, &["models"], vault_env).await;
    let probe_ok = matches!(probe, ProbeOutput::Success(..));
    let probed_models = match &probe {
        ProbeOutput::Success(stdout, _) => {
            parse_plain_model_list(stdout, "opencode", "acp", &acp_cmd)
        }
        ProbeOutput::Failed(_) | ProbeOutput::TimedOut => Vec::new(),
    };

    let preflight = if probe_ok {
        SpawnPreflightOutcome::Ready {
            resolved_path: opencode_bin.clone(),
        }
    } else {
        run_spawn_preflight_async(ProviderId::Opencode, opencode_bin.clone(), vault_env).await
    };
    let auth_ready = opencode_auth_ready(vault_env) || !probed_models.is_empty();
    let models = if probed_models.is_empty() {
        opencode_fallback_models(&acp_cmd)
    } else {
        probed_models
    };

    let ready_detail = format!("{} models via {}", models.len(), opencode_bin.display());
    let unauth_detail = format!(
        "installed at {} — configure OpenCode provider credentials",
        opencode_bin.display()
    );
    let (ready, detail) = evaluate_provider_preflight(
        ProviderId::Opencode,
        auth_ready,
        &preflight,
        &ready_detail,
        &unauth_detail,
    );

    DiscoveredProvider {
        id: ProviderId::Opencode,
        label: "OpenCode".to_owned(),
        driver: "acp".to_owned(),
        installed: true,
        ready,
        detail,
        models,
        accounts: Vec::new(),
    }
}

fn pi_fallback_models() -> Vec<DiscoveredModel> {
    vec![
        DiscoveredModel {
            id: "claude-sonnet-4-5".to_owned(),
            label: "Claude Sonnet 4.5 (Pi)".to_owned(),
            provider: "pi".to_owned(),
            driver: "pi".to_owned(),
            command: Vec::new(),
            context_window: Some(200_000),
            note: Some("Fallback Pi model".to_owned()),
        },
        DiscoveredModel {
            id: "gpt-5".to_owned(),
            label: "GPT-5 (Pi)".to_owned(),
            provider: "pi".to_owned(),
            driver: "pi".to_owned(),
            command: Vec::new(),
            context_window: Some(200_000),
            note: Some("Fallback Pi model".to_owned()),
        },
    ]
}

fn opencode_fallback_models(acp_cmd: &[String]) -> Vec<DiscoveredModel> {
    vec![DiscoveredModel {
        id: "default".to_owned(),
        label: "OpenCode Default".to_owned(),
        provider: "opencode".to_owned(),
        driver: "acp".to_owned(),
        command: acp_cmd.to_vec(),
        context_window: None,
        note: Some("Default configured OpenCode model".to_owned()),
    }]
}

#[derive(Debug)]
enum ProbeOutput {
    /// Standard output, then standard error.
    Success(String, String),
    Failed(String),
    TimedOut,
}

async fn run_bounded_command(
    bin: &Path,
    args: &[&str],
    vault_env: &BTreeMap<String, String>,
) -> ProbeOutput {
    let mut cmd = background_tokio_command(bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let current = std::env::var("PATH").unwrap_or_default();
    let augmented = augment_path_for_current_platform(&current);
    if !augmented.is_empty() {
        cmd.env("PATH", augmented);
    }
    apply_env_map_tokio(&mut cmd, vault_env, &[]);

    match tokio::time::timeout(PROBE_TIMEOUT, cmd.output()).await {
        Ok(Ok(out)) if out.status.success() => ProbeOutput::Success(
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ),
        Ok(Ok(out)) => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            let code = out.status.code().unwrap_or(1);
            let reason = if stderr.is_empty() {
                format!("exit code {code}")
            } else {
                stderr.lines().next().unwrap_or("non-zero exit").to_owned()
            };
            ProbeOutput::Failed(redact_with_env_map(vault_env, &reason))
        }
        Ok(Err(err)) => ProbeOutput::Failed(redact_with_env_map(vault_env, &err.to_string())),
        Err(_) => ProbeOutput::TimedOut,
    }
}

fn parse_context_tokens(raw: &str) -> Option<u64> {
    let s = raw.trim();
    let (num, scale) = if let Some(n) = s.strip_suffix(['K', 'k']) {
        (n, 1_000.0)
    } else if let Some(n) = s.strip_suffix(['M', 'm']) {
        (n, 1_000_000.0)
    } else {
        (s, 1.0)
    };
    let tokens = num.parse::<f64>().ok()? * scale;
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "checked finite and in range just above"
    )]
    (tokens.is_finite() && (0.0..1e15).contains(&tokens)).then(|| tokens.round() as u64)
}

/// Reads the table `pi --list-models` prints (`provider  model  context …`). Only rows under
/// that header count: with no provider signed in, pi prints a message and file paths instead.
fn parse_pi_model_list(output: &str) -> Vec<DiscoveredModel> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let mut in_table = false;

    for raw_line in output.lines() {
        let line = raw_line.trim();
        let mut words = line.split_whitespace().map(str::to_ascii_lowercase);
        if words.next().as_deref() == Some("provider") && words.next().as_deref() == Some("model") {
            in_table = true;
            continue;
        }
        if !in_table || line.is_empty() || line.starts_with("---") || line.starts_with("===") {
            continue;
        }
        let mut cols = line.split_whitespace();
        let Some(first) = cols.next().map(|t| t.trim_matches(['-', '*', ',', ';'])) else {
            continue;
        };
        if first.is_empty() || first.len() > 160 {
            continue;
        }
        // A row names a provider and a model; anything shorter is not a row of the table.
        let Some(model) = cols.next() else {
            continue;
        };
        let (id, label, context_window) = (
            format!("{first}/{model}"),
            format!("{model} ({first})"),
            cols.next().and_then(parse_context_tokens),
        );
        if seen.insert(id.clone()) {
            out.push(DiscoveredModel {
                id,
                label,
                provider: "pi".to_owned(),
                driver: "pi".to_owned(),
                command: Vec::new(),
                context_window,
                note: None,
            });
        }
    }
    out
}

fn parse_plain_model_list(
    stdout: &str,
    provider: &str,
    driver: &str,
    command: &[String],
) -> Vec<DiscoveredModel> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();

    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if line.is_empty()
            || line.starts_with('#')
            || line.starts_with("---")
            || line.starts_with("===")
            || line.to_ascii_lowercase().starts_with("provider")
            || line.to_ascii_lowercase().starts_with("available models")
        {
            continue;
        }
        let token = line
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim_matches(['-', '*', ',', ';']);
        if token.is_empty() || token.len() > 160 {
            continue;
        }
        if seen.insert(token.to_owned()) {
            out.push(DiscoveredModel {
                id: token.to_owned(),
                label: token.to_owned(),
                provider: provider.to_owned(),
                driver: driver.to_owned(),
                command: command.to_vec(),
                context_window: None,
                note: None,
            });
        }
    }
    out
}

fn home_dir() -> Option<PathBuf> {
    user_home_dir()
}

fn env_non_empty(key: &str) -> bool {
    std::env::var(key).is_ok_and(|v| !v.trim().is_empty())
}

fn env_or_vault_non_empty(key: &str, vault_env: &BTreeMap<String, String>) -> bool {
    env_non_empty(key) || vault_env.get(key).is_some_and(|v| !v.trim().is_empty())
}

fn file_non_empty(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() > 0)
}

fn capitalize(word: &str) -> String {
    let mut chars = word.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

fn claude_auth_paths(home: Option<&Path>, appdata: Option<&Path>) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(h) = home {
        candidates.extend([
            h.join(".claude/.credentials.json"),
            h.join(".claude/credentials.json"),
            h.join(".claude/settings.json"),
            h.join(".claude/.claude.json"),
            h.join(".claude.json"),
        ]);
    }
    if let Some(a) = appdata {
        candidates.extend([
            a.join("Claude/credentials.json"),
            a.join("Claude/.credentials.json"),
            a.join("claude/credentials.json"),
            a.join("claude/settings.json"),
        ]);
    }
    candidates
}

fn claude_auth_ready(vault_env: &BTreeMap<String, String>) -> bool {
    if env_or_vault_non_empty("ANTHROPIC_API_KEY", vault_env) {
        return true;
    }
    let home = home_dir();
    let appdata = user_appdata_dir();
    claude_auth_paths(home.as_deref(), appdata.as_deref())
        .iter()
        .any(|p| file_non_empty(p))
}

fn codex_auth_paths(
    home: Option<&Path>,
    appdata: Option<&Path>,
    codex_home: Option<&Path>,
) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(ch) = codex_home {
        candidates.push(ch.join("auth.json"));
    }
    if let Some(h) = home {
        candidates.push(h.join(".codex/auth.json"));
    }
    if let Some(a) = appdata {
        candidates.push(a.join("codex/auth.json"));
        candidates.push(a.join("Codex/auth.json"));
    }
    candidates
}

fn codex_home_dir() -> Option<PathBuf> {
    std::env::var_os("CODEX_HOME")
        .filter(|v| !v.to_string_lossy().trim().is_empty())
        .map(PathBuf::from)
}

fn codex_auth_ready(vault_env: &BTreeMap<String, String>) -> bool {
    if env_or_vault_non_empty("OPENAI_API_KEY", vault_env) {
        return true;
    }
    let home = home_dir();
    let appdata = user_appdata_dir();
    let codex_home = codex_home_dir();
    codex_auth_paths(home.as_deref(), appdata.as_deref(), codex_home.as_deref())
        .iter()
        .any(|p| file_non_empty(p))
}

/// How Codex signs in, as far as its files and the saved keys tell.
#[derive(Debug, PartialEq, Eq)]
enum CodexLogin {
    ChatGpt,
    ApiKey,
}

/// `codex login` signs in with `ChatGPT`; with no `ChatGPT` sign-in, a key in `auth.json` or in the
/// environment / vault is what Codex runs on. `None` when it cannot tell.
fn codex_login(vault_env: &BTreeMap<String, String>) -> Option<CodexLogin> {
    let home = home_dir();
    let appdata = user_appdata_dir();
    let codex_home = codex_home_dir();
    let from_file = codex_auth_paths(home.as_deref(), appdata.as_deref(), codex_home.as_deref())
        .into_iter()
        .find_map(|path| {
            let raw = std::fs::read_to_string(path).ok()?;
            parse_codex_auth_json(&raw)
        });
    from_file.or_else(|| {
        env_or_vault_non_empty("OPENAI_API_KEY", vault_env).then_some(CodexLogin::ApiKey)
    })
}

/// Reads `~/.codex/auth.json`: its `auth_mode` when it has one, else `ChatGPT` tokens mean a
/// `ChatGPT` sign-in and a bare `OPENAI_API_KEY` means a key. `None` if it says neither.
fn parse_codex_auth_json(raw: &str) -> Option<CodexLogin> {
    let auth = serde_json::from_str::<serde_json::Value>(raw).ok()?;
    match auth["auth_mode"]
        .as_str()
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some(mode) if mode.starts_with("chatgpt") => return Some(CodexLogin::ChatGpt),
        Some("apikey" | "api_key") => return Some(CodexLogin::ApiKey),
        _ => {}
    }
    if auth["tokens"].is_object() {
        return Some(CodexLogin::ChatGpt);
    }
    auth["OPENAI_API_KEY"]
        .as_str()
        .is_some_and(|k| !k.trim().is_empty())
        .then_some(CodexLogin::ApiKey)
}

fn pi_auth_paths(home: Option<&Path>, appdata: Option<&Path>) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(h) = home {
        candidates.extend([
            h.join(".pi/agent/auth.json"),
            h.join(".pi/agent/models.json"),
        ]);
    }
    if let Some(a) = appdata {
        candidates.extend([a.join("pi/agent/auth.json"), a.join("pi/agent/models.json")]);
    }
    candidates
}

fn pi_auth_ready(vault_env: &BTreeMap<String, String>) -> bool {
    if env_or_vault_non_empty("ANTHROPIC_API_KEY", vault_env)
        || env_or_vault_non_empty("OPENAI_API_KEY", vault_env)
        || env_or_vault_non_empty("GEMINI_API_KEY", vault_env)
        || env_or_vault_non_empty("OPENROUTER_API_KEY", vault_env)
        || env_or_vault_non_empty("DEEPSEEK_API_KEY", vault_env)
    {
        return true;
    }
    let home = home_dir();
    let appdata = user_appdata_dir();
    pi_auth_paths(home.as_deref(), appdata.as_deref())
        .iter()
        .any(|p| file_non_empty(p))
}

fn opencode_auth_paths(
    home: Option<&Path>,
    appdata: Option<&Path>,
    local_appdata: Option<&Path>,
) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(h) = home {
        candidates.extend([
            h.join(".local/share/opencode/auth.json"),
            h.join(".config/opencode/opencode.json"),
            h.join(".config/opencode/config.json"),
        ]);
    }
    if let Some(a) = appdata {
        candidates.extend([
            a.join("opencode/auth.json"),
            a.join("opencode/opencode.json"),
            a.join("opencode/config.json"),
        ]);
    }
    if let Some(la) = local_appdata {
        candidates.push(la.join("opencode/auth.json"));
    }
    candidates
}

fn opencode_auth_ready(vault_env: &BTreeMap<String, String>) -> bool {
    if env_or_vault_non_empty("ANTHROPIC_API_KEY", vault_env)
        || env_or_vault_non_empty("OPENAI_API_KEY", vault_env)
        || env_or_vault_non_empty("GEMINI_API_KEY", vault_env)
        || env_or_vault_non_empty("OPENROUTER_API_KEY", vault_env)
        || env_or_vault_non_empty("DEEPSEEK_API_KEY", vault_env)
    {
        return true;
    }
    let home = home_dir();
    let appdata = user_appdata_dir();
    let local_appdata = user_local_appdata_dir();
    opencode_auth_paths(
        home.as_deref(),
        appdata.as_deref(),
        local_appdata.as_deref(),
    )
    .iter()
    .any(|p| file_non_empty(p))
}

/// Locates a provider CLI binary across explicit extra paths and the augmented daemon `PATH`.
pub fn find_provider_binary(name: &str, extra_candidates: &[PathBuf]) -> Option<PathBuf> {
    find_binary(name, extra_candidates)
}

/// Result of a bounded-timeout spawn preflight against a resolved provider executable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpawnPreflightOutcome {
    /// The resolved executable launched cleanly with the worker-shaped probe.
    Ready { resolved_path: PathBuf },
    /// Launching the resolved executable failed.
    Failed {
        resolved_path: PathBuf,
        error: String,
        fix_hint: String,
    },
}

impl SpawnPreflightOutcome {
    /// Whether the spawn preflight succeeded.
    pub const fn is_ready(&self) -> bool {
        matches!(self, Self::Ready { .. })
    }

    /// The resolved executable path checked by preflight.
    pub fn resolved_path(&self) -> &Path {
        match self {
            Self::Ready { resolved_path } | Self::Failed { resolved_path, .. } => resolved_path,
        }
    }
}

/// Resolves a known [`ProviderId`] from optional `provider` and `driver` labels (checking
/// `provider` first, then `driver`). Returns `None` for unknown or generic `acp` configurations.
pub fn resolve_provider_id(provider: Option<&str>, driver: Option<&str>) -> Option<ProviderId> {
    let by_id = |raw: &str| {
        let trimmed = raw.trim();
        ProviderId::ALL
            .into_iter()
            .find(|p| p.as_str().eq_ignore_ascii_case(trimmed))
    };
    provider.and_then(by_id).or_else(|| driver.and_then(by_id))
}

fn provider_install_hint(provider: ProviderId) -> &'static str {
    match provider {
        ProviderId::Claude => {
            "reinstall Claude Code (`npm i -g @anthropic-ai/claude-code` or native installer)"
        }
        ProviderId::Codex => "reinstall Codex CLI (`npm i -g @openai/codex`)",
        ProviderId::Antigravity => {
            "reinstall Antigravity ACP or run `swarm-runner auth antigravity`"
        }
        ProviderId::Omp => "reinstall omp (`~/.bun/bin/omp`)",
        ProviderId::Pi => "reinstall Pi (`npm i -g @mariozechner/pi-coding-agent`)",
        ProviderId::Opencode => "reinstall OpenCode CLI",
    }
}

const GENERIC_INSTALL_HINT: &str = "reinstall this tool or check its command in Settings → Tools";

fn format_spawn_fix_hint(install_hint: &str, resolved_path: &Path, error: &str) -> String {
    let lower = error.to_ascii_lowercase();
    let path_str = resolved_path.display();

    if lower.contains("batch file arguments") || lower.contains("invalidinput") {
        format!(
            "Windows `.cmd`/`.bat` shim at `{path_str}` rejected multi-line arguments; point PATH to the native `.exe` or {install_hint}."
        )
    } else if lower.contains("os error 206") || lower.contains("filename or extension is too long")
    {
        format!(
            "Windows command line limit hit while launching `{path_str}`; upgrade Swarm Runner / CLI to use stdin prompts or shorten PATH."
        )
    } else if lower.contains("os error 193")
        || lower.contains("not a valid win32 application")
        || lower.contains("exec format error")
    {
        format!(
            "`{path_str}` is not a runnable native executable for this OS (e.g. a shell shim on Windows or corrupt binary); fix PATH order or {install_hint}."
        )
    } else if lower.contains("no such file")
        || lower.contains("os error 2")
        || lower.contains("cannot find the file")
        || lower.contains("not found")
    {
        format!(
            "`{path_str}` (or the target referenced by its shim) does not exist; update PATH or {install_hint}."
        )
    } else if lower.contains("permission denied")
        || lower.contains("os error 13")
        || lower.contains("access is denied")
        || lower.contains("os error 5")
    {
        format!(
            "`{path_str}` is not executable (permission denied); grant execute permission (`chmod +x` on Unix or unblock in Windows security) or {install_hint}."
        )
    } else if lower.contains("timed out") {
        format!(
            "`{path_str}` timed out while checking it starts; run it manually in a terminal to clear prompts or updates."
        )
    } else {
        format!("Verify `{path_str}` launches cleanly in a terminal, or {install_hint}.")
    }
}

/// Resolves an actionable spawn-failure fix hint from optional `provider` and `driver` labels,
/// falling back to a generic reinstall/PATH hint when neither identifies a known provider.
pub fn resolve_spawn_fix_hint(
    provider: Option<&str>,
    driver: Option<&str>,
    resolved_path: &Path,
    error: &str,
) -> String {
    let install_hint =
        resolve_provider_id(provider, driver).map_or(GENERIC_INSTALL_HINT, provider_install_hint);
    format_spawn_fix_hint(install_hint, resolved_path, error)
}

/// Derives an actionable fix hint for a provider spawn-preflight error and resolved executable path.
pub fn spawn_preflight_fix_hint(provider: ProviderId, resolved_path: &Path, error: &str) -> String {
    format_spawn_fix_hint(provider_install_hint(provider), resolved_path, error)
}

/// Combines authentication status and spawn preflight outcome into honest `(ready, detail)`.
///
/// Reports `ready == true` ONLY when both `auth_ready` and `preflight.is_ready()` are `true`.
/// On preflight failure, reports `ready == false` and names the resolved executable path, error,
/// and actionable fix hint in `detail`.
pub fn evaluate_provider_preflight(
    provider: ProviderId,
    auth_ready: bool,
    preflight: &SpawnPreflightOutcome,
    ready_detail: &str,
    unauthenticated_detail: &str,
) -> (bool, String) {
    match preflight {
        SpawnPreflightOutcome::Ready { .. } => {
            if auth_ready {
                (true, ready_detail.to_owned())
            } else {
                (false, unauthenticated_detail.to_owned())
            }
        }
        SpawnPreflightOutcome::Failed {
            resolved_path,
            error,
            fix_hint,
        } => (
            false,
            format!(
                "can't start {} ({}): {} — Fix: {}",
                provider.as_str(),
                resolved_path.display(),
                error.trim(),
                fix_hint.trim(),
            ),
        ),
    }
}

/// User-facing error string when the blocking spawn-preflight task is cancelled.
pub const PREFLIGHT_CANCELLED_ERROR: &str = "couldn't check this tool";

async fn run_spawn_preflight_async(
    provider: ProviderId,
    program: PathBuf,
    vault_env: &BTreeMap<String, String>,
) -> SpawnPreflightOutcome {
    let vault = vault_env.clone();
    let fallback_path = program.clone();
    tokio::task::spawn_blocking(move || run_spawn_preflight(provider, &program, &vault))
        .await
        .unwrap_or_else(|_| {
            let error = PREFLIGHT_CANCELLED_ERROR.to_owned();
            let fix_hint = spawn_preflight_fix_hint(provider, &fallback_path, &error);
            SpawnPreflightOutcome::Failed {
                resolved_path: fallback_path,
                error,
                fix_hint,
            }
        })
}

fn preflight_probe_args(provider: ProviderId) -> &'static [&'static str] {
    match provider {
        // Multi-line argument exercises the exact Windows `.cmd` CVE-2024-24576 boundary without
        // burning tokens: `--version` exits 0 immediately when the binary is runnable.
        ProviderId::Claude => &["--append-system-prompt", "preflight\nprobe", "--version"],
        ProviderId::Codex
        | ProviderId::Antigravity
        | ProviderId::Omp
        | ProviderId::Pi
        | ProviderId::Opencode => &["--version"],
    }
}

fn preflight_failed(
    provider: ProviderId,
    resolved_path: PathBuf,
    error: String,
) -> SpawnPreflightOutcome {
    let fix_hint = spawn_preflight_fix_hint(provider, &resolved_path, &error);
    SpawnPreflightOutcome::Failed {
        resolved_path,
        error,
        fix_hint,
    }
}

const PREFLIGHT_DRAIN_GRACE: Duration = Duration::from_millis(200);

fn join_pipe_within(handle: std::thread::JoinHandle<Vec<u8>>, deadline: Instant) -> String {
    while !handle.is_finished() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    if handle.is_finished() {
        String::from_utf8_lossy(&handle.join().unwrap_or_default()).into_owned()
    } else {
        String::new()
    }
}

fn read_preflight_exit_error(
    stderr_handle: std::thread::JoinHandle<Vec<u8>>,
    stdout_handle: std::thread::JoinHandle<Vec<u8>>,
    drain_deadline: Instant,
    status: std::process::ExitStatus,
    vault_env: &BTreeMap<String, String>,
) -> String {
    let stderr_buf = join_pipe_within(stderr_handle, drain_deadline);
    let stdout_buf = if stderr_buf.trim().is_empty() {
        join_pipe_within(stdout_handle, drain_deadline)
    } else {
        String::new()
    };
    let first_line = stderr_buf
        .lines()
        .chain(stdout_buf.lines())
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let code = status.code().unwrap_or(1);
    let raw_err = if first_line.is_empty() {
        format!("exited with code {code}")
    } else {
        format!("exited with code {code}: {first_line}")
    };
    redact_with_env_map(vault_env, &raw_err)
}

fn wait_for_preflight_child(
    provider: ProviderId,
    exec_program: PathBuf,
    mut child: std::process::Child,
    vault_env: &BTreeMap<String, String>,
) -> SpawnPreflightOutcome {
    let stderr_handle = crate::adapters::jigs::drain(child.stderr.take());
    let stdout_handle = crate::adapters::jigs::drain(child.stdout.take());
    let deadline = Instant::now() + PREFLIGHT_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => {
                return SpawnPreflightOutcome::Ready {
                    resolved_path: exec_program,
                };
            }
            Ok(Some(status)) => {
                let drain_deadline = (Instant::now() + PREFLIGHT_DRAIN_GRACE).min(deadline);
                let error = read_preflight_exit_error(
                    stderr_handle,
                    stdout_handle,
                    drain_deadline,
                    status,
                    vault_env,
                );
                return preflight_failed(provider, exec_program, error);
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let error = format!("timed out after {}s", PREFLIGHT_TIMEOUT.as_secs());
                    return preflight_failed(provider, exec_program, error);
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                let error = redact_with_env_map(vault_env, &err.to_string());
                return preflight_failed(provider, exec_program, error);
            }
        }
    }
}

/// Runs a bounded-timeout spawn preflight against `program` using a real worker-shaped
/// (multi-line / non-token-burning) probe so Settings and `doctor` report Ready honestly.
pub fn run_spawn_preflight(
    provider: ProviderId,
    program: &Path,
    vault_env: &BTreeMap<String, String>,
) -> SpawnPreflightOutcome {
    let initial_path = if program.is_absolute() || program.components().count() > 1 {
        program.to_path_buf()
    } else {
        program
            .to_str()
            .and_then(|name| find_binary(name, &[]))
            .unwrap_or_else(|| program.to_path_buf())
    };
    let (exec_program, prefix_args) = resolve_command_for_execution(initial_path.as_os_str());
    if exec_program.as_os_str().is_empty() {
        return preflight_failed(provider, exec_program, "empty executable path".to_owned());
    }

    let mut cmd = std::process::Command::new(&exec_program);
    cmd.args(&prefix_args)
        .args(preflight_probe_args(provider))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_background_command(&mut cmd);

    let current_path = std::env::var("PATH").unwrap_or_default();
    let augmented = augment_path_for_current_platform(&current_path);
    if !augmented.is_empty() {
        cmd.env("PATH", augmented);
    }
    for (key, val) in vault_env {
        if std::env::var_os(key).is_none() {
            cmd.env(key, val);
        }
    }

    match cmd.spawn() {
        Ok(child) => wait_for_preflight_child(provider, exec_program, child, vault_env),
        Err(err) => {
            let error = redact_with_env_map(vault_env, &err.to_string());
            preflight_failed(provider, exec_program, error)
        }
    }
}

fn find_binary(name: &str, extra_candidates: &[PathBuf]) -> Option<PathBuf> {
    find_executable_in_path(name, extra_candidates)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "unit tests assert invariants directly"
)]
mod tests {
    use super::*;

    #[test]
    fn parse_codex_auth_json_tells_chatgpt_from_api_key() {
        let chatgpt = r#"{"OPENAI_API_KEY":null,"tokens":{"id_token":"x","access_token":"y"},"last_refresh":"2026-01-01T00:00:00Z"}"#;
        assert_eq!(parse_codex_auth_json(chatgpt), Some(CodexLogin::ChatGpt));
        // An older ChatGPT sign-in also stored a key it was given; the tokens still win.
        let chatgpt_with_key = r#"{"OPENAI_API_KEY":"sk-x","tokens":{"id_token":"x"}}"#;
        assert_eq!(
            parse_codex_auth_json(chatgpt_with_key),
            Some(CodexLogin::ChatGpt)
        );
        let key = r#"{"OPENAI_API_KEY":"sk-x","tokens":null}"#;
        assert_eq!(parse_codex_auth_json(key), Some(CodexLogin::ApiKey));
        let mode_key =
            r#"{"auth_mode":"apikey","OPENAI_API_KEY":"sk-x","tokens":{"id_token":"x"}}"#;
        assert_eq!(parse_codex_auth_json(mode_key), Some(CodexLogin::ApiKey));
        let mode_chatgpt = r#"{"auth_mode":"chatgpt","OPENAI_API_KEY":null}"#;
        assert_eq!(
            parse_codex_auth_json(mode_chatgpt),
            Some(CodexLogin::ChatGpt)
        );
        assert_eq!(parse_codex_auth_json(r#"{"OPENAI_API_KEY":"  "}"#), None);
        assert_eq!(parse_codex_auth_json("not json"), None);
    }

    #[test]
    fn parse_plain_model_list_extracts_unique_model_tokens() {
        let raw = "# header\nAvailable models:\nclaude-sonnet-4-5   Anthropic\ngpt-5.4 OpenAI\nclaude-sonnet-4-5 duplicate\n";
        let parsed = parse_plain_model_list(raw, "pi", "pi", &[]);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].id, "claude-sonnet-4-5");
        assert_eq!(parsed[1].id, "gpt-5.4");
    }

    #[test]
    fn parse_pi_model_list_parses_table_context_and_dedups() {
        let raw = "\
# pi models
provider   model               context  max-out  thinking  images
---------  ------------------  -------  -------  --------  ------
anthropic  claude-opus-4-7     1M       128K     yes       yes
anthropic  claude-sonnet-4-6   200K     64K      yes       yes
anthropic  claude-opus-4-7     1M       128K     yes       yes
deepseek   deepseek-v4-pro     1M       384K     yes       no
solo-model
";
        let parsed = parse_pi_model_list(raw);
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].id, "anthropic/claude-opus-4-7");
        assert_eq!(parsed[0].label, "claude-opus-4-7 (anthropic)");
        assert_eq!(parsed[0].context_window, Some(1_000_000));
        assert_eq!(parsed[1].id, "anthropic/claude-sonnet-4-6");
        assert_eq!(parsed[1].context_window, Some(200_000));
        assert_eq!(parsed[2].id, "deepseek/deepseek-v4-pro");
        assert_eq!(parsed[2].label, "deepseek-v4-pro (deepseek)");
    }

    #[test]
    fn parse_pi_model_list_ignores_the_not_signed_in_message() {
        let raw =
            "No models available. Use /login to log into a provider via OAuth or API key. See:
  /usr/lib/node_modules/@mariozechner/pi-coding-agent/docs/providers.md
  /usr/lib/node_modules/@mariozechner/pi-coding-agent/docs/models.md
";
        assert_eq!(parse_pi_model_list(raw).len(), 0);
        assert_eq!(parse_context_tokens("1.05M"), Some(1_050_000));
        assert_eq!(parse_context_tokens("8.2K"), Some(8_200));
        assert_eq!(parse_context_tokens("yes"), None);
    }

    #[test]
    fn windows_auth_paths_include_userprofile_and_appdata_candidates() {
        let home = Path::new("/win/users/alice");
        let appdata = Path::new("/win/users/alice/AppData/Roaming");
        let local = Path::new("/win/users/alice/AppData/Local");

        let claude = claude_auth_paths(Some(home), Some(appdata));
        assert!(claude.contains(&home.join(".claude/.credentials.json")));
        assert!(claude.contains(&appdata.join("Claude/credentials.json")));

        let codex = codex_auth_paths(Some(home), Some(appdata), None);
        assert!(codex.contains(&home.join(".codex/auth.json")));
        assert!(codex.contains(&appdata.join("codex/auth.json")));

        let pi = pi_auth_paths(Some(home), Some(appdata));
        assert!(pi.contains(&home.join(".pi/agent/auth.json")));
        assert!(pi.contains(&appdata.join("pi/agent/auth.json")));

        let opencode = opencode_auth_paths(Some(home), Some(appdata), Some(local));
        assert!(opencode.contains(&home.join(".local/share/opencode/auth.json")));
        assert!(opencode.contains(&appdata.join("opencode/auth.json")));
        assert!(opencode.contains(&local.join("opencode/auth.json")));
    }

    #[test]
    fn resolve_spawn_fix_hint_uses_generic_fallback_for_unknown_acp_and_opencode() {
        let bin = PathBuf::from("opt").join("tools").join("opencode");
        let bin_str = bin.display().to_string();

        let unknown = resolve_spawn_fix_hint(Some("custom-acp"), Some("acp"), &bin, "not found");
        assert!(unknown.contains(&bin_str), "{unknown}");
        assert!(
            !unknown.to_ascii_lowercase().contains("antigravity"),
            "{unknown}"
        );
        assert!(unknown.contains("Settings → Tools"), "{unknown}");

        let bare_acp = resolve_spawn_fix_hint(None, Some("acp"), &bin, "permission denied");
        assert!(bare_acp.contains(&bin_str), "{bare_acp}");
        assert!(
            !bare_acp.to_ascii_lowercase().contains("antigravity"),
            "{bare_acp}"
        );

        let opencode = resolve_spawn_fix_hint(Some("opencode"), Some("acp"), &bin, "not found");
        assert!(opencode.contains("OpenCode"), "{opencode}");
        assert!(
            !opencode.to_ascii_lowercase().contains("antigravity"),
            "{opencode}"
        );
    }
}
