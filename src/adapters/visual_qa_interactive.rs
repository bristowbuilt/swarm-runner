use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::Serialize;
use tokio::process::{Child, Command};
use uuid::Uuid;

use crate::adapters::visual_qa::VisualQaError;
use crate::core::qa::{
    ApiSmokeCheck, ApiSmokeResult, InteractiveQaReport, InteractiveViewportCheck, VisualQaStep,
    grade_interactive_qa_report, validate_api_smoke_checks, validate_visual_qa_steps,
};
use crate::core::visual_qa::{
    ViewportSpec, VisualQaStatus, default_visual_qa_viewports, validate_visual_qa_url,
};

const MISSING_TOOL_MARKER: &str = "SWARM_VISUAL_QA_MISSING_TOOL:";
const INSTALL_HINT: &str = "Install Node.js, Playwright, and Chromium: `npm install -D playwright && npx playwright install chromium`";

const INTERACTIVE_PLAYWRIGHT_JS: &str = include_str!("../../packs/jigs/visual_qa_interactive.cjs");

/// Options for Full-Scope Interactive + Visual + Live-App-Boot QA.
#[derive(Debug, Clone)]
pub struct InteractiveQaOptions {
    pub url: String,
    pub out_dir: PathBuf,
    pub cwd: Option<PathBuf>,
    pub start_command: Option<String>,
    pub ready_timeout: Duration,
    pub steps: Vec<VisualQaStep>,
    pub api_checks: Vec<ApiSmokeCheck>,
    pub per_viewport_timeout: Duration,
    pub overall_timeout: Duration,
    pub node_bin: Option<PathBuf>,
}

impl InteractiveQaOptions {
    pub fn new(url: impl Into<String>, out_dir: PathBuf) -> Self {
        Self {
            url: url.into(),
            out_dir,
            cwd: None,
            start_command: None,
            ready_timeout: Duration::from_secs(30),
            steps: Vec::new(),
            api_checks: Vec::new(),
            per_viewport_timeout: Duration::from_secs(25),
            overall_timeout: Duration::from_secs(120),
            node_bin: None,
        }
    }
}

#[derive(Debug, Serialize)]
struct InteractiveRunnerConfig {
    url: String,
    out_dir: String,
    result_path: String,
    per_viewport_timeout_ms: u64,
    overall_timeout_ms: u64,
    viewports: Vec<ViewportSpec>,
    steps: Vec<VisualQaStep>,
}

struct ChildProcessGuard(Option<Child>);

impl Drop for ChildProcessGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.start_kill();
        }
    }
}

struct TempGuard(Vec<PathBuf>);

impl Drop for TempGuard {
    fn drop(&mut self) {
        for p in &self.0 {
            let _ = fs::remove_file(p);
        }
    }
}

/// Runs Full-Scope QA: optionally boots `start_command` inside `cwd` until `url` responds,
/// runs live HTTP `api_checks`, runs headless Playwright across 4 viewports + interactive `steps`
/// with network 4xx/5xx & `CLS > 0.05` grading, and cleanly kills the booted app on exit.
pub async fn run_interactive_qa(
    options: InteractiveQaOptions,
) -> Result<InteractiveQaReport, VisualQaError> {
    let validated_url = validate_visual_qa_url(&options.url)?;
    validate_visual_qa_steps(&options.steps)?;
    validate_api_smoke_checks(&options.api_checks)?;

    fs::create_dir_all(&options.out_dir)?;
    let canonical_out =
        crate::adapters::platform::canonicalize(&options.out_dir).unwrap_or(options.out_dir);

    let _app_guard = match options
        .start_command
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(cmd) => {
            let child = spawn_app_command(cmd, options.cwd.as_deref())?;
            let guard = ChildProcessGuard(Some(child));
            if let Err(err_msg) = wait_for_url_ready(&validated_url, options.ready_timeout).await {
                let report = InteractiveQaReport {
                    url: validated_url,
                    status: VisualQaStatus::Fail,
                    checks: Vec::new(),
                    api_results: Vec::new(),
                    failures: vec![err_msg],
                    screenshot_flags: Vec::new(),
                };
                persist_interactive_report(&canonical_out, &report);
                return Ok(report);
            }
            guard
        }
        None => ChildProcessGuard(None),
    };

    let api_results = run_api_smoke_checks(&validated_url, &options.api_checks).await;
    let report = run_playwright_capture(
        validated_url,
        &canonical_out,
        options.cwd.as_deref(),
        options.steps,
        options.per_viewport_timeout,
        options.overall_timeout,
        options.node_bin.as_deref(),
        api_results,
    )
    .await?;
    persist_interactive_report(&canonical_out, &report);
    Ok(report)
}

#[allow(
    clippy::too_many_arguments,
    reason = "executes isolated Playwright capture with explicit url, out_dir, cwd, steps, timeouts, node bin, and API results"
)]
async fn run_playwright_capture(
    validated_url: String,
    canonical_out: &Path,
    cwd: Option<&Path>,
    steps: Vec<VisualQaStep>,
    per_viewport_timeout: Duration,
    overall_timeout: Duration,
    node_bin: Option<&Path>,
    api_results: Vec<ApiSmokeResult>,
) -> Result<InteractiveQaReport, VisualQaError> {
    let node_program = resolve_node_bin(node_bin);
    let run_id = Uuid::new_v4();
    let tmp = std::env::temp_dir();
    let script_path = tmp.join(format!("swarm-iq-{run_id}.cjs"));
    let config_path = tmp.join(format!("swarm-iq-{run_id}.config.json"));
    let result_path = tmp.join(format!("swarm-iq-{run_id}.result.json"));
    let _tmp_guard = TempGuard(vec![
        script_path.clone(),
        config_path.clone(),
        result_path.clone(),
    ]);
    fs::write(&script_path, INTERACTIVE_PLAYWRIGHT_JS)?;

    let cfg = InteractiveRunnerConfig {
        url: validated_url.clone(),
        out_dir: canonical_out.to_string_lossy().to_string(),
        result_path: result_path.to_string_lossy().to_string(),
        per_viewport_timeout_ms: u64::try_from(per_viewport_timeout.as_millis()).unwrap_or(25_000),
        overall_timeout_ms: u64::try_from(overall_timeout.as_millis()).unwrap_or(120_000),
        viewports: default_visual_qa_viewports(),
        steps,
    };
    fs::write(
        &config_path,
        serde_json::to_vec(&cfg).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?,
    )?;

    let mut cmd = Command::new(&node_program);
    cmd.arg(&script_path)
        .arg(&config_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }

    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(fail_interactive_report(
                validated_url,
                VisualQaStatus::MissingTool,
                api_results,
                format!(
                    "Node.js '{}' not found. {INSTALL_HINT}",
                    node_program.display()
                ),
            ));
        }
        Err(err) => return Err(VisualQaError::Io(err)),
    };

    let output = match tokio::time::timeout(overall_timeout, child.wait_with_output()).await {
        Ok(Ok(out)) => out,
        Ok(Err(err)) => return Err(VisualQaError::Io(err)),
        Err(_) => {
            return Ok(fail_interactive_report(
                validated_url,
                VisualQaStatus::Fail,
                api_results,
                format!(
                    "interactive QA timed out after {}s",
                    overall_timeout.as_secs()
                ),
            ));
        }
    };

    Ok(interpret_interactive_output(
        validated_url,
        &output,
        &result_path,
        api_results,
    ))
}

fn spawn_app_command(command: &str, cwd: Option<&Path>) -> Result<Child, io::Error> {
    let mut cmd = Command::new(crate::adapters::platform::shell_program());
    cmd.arg("-c")
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd.spawn()
}

async fn wait_for_url_ready(url: &str, timeout: Duration) -> Result<(), String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .map_err(|e| format!("failed to build readiness HTTP client: {e}"))?;
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if let Ok(resp) = client.get(url).send().await {
            if resp.status().as_u16() < 500 {
                return Ok(());
            }
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    Err(format!(
        "booted app did not become reachable at '{url}' within {}s",
        timeout.as_secs()
    ))
}

async fn run_api_smoke_checks(base_url: &str, checks: &[ApiSmokeCheck]) -> Vec<ApiSmokeResult> {
    if checks.is_empty() {
        return Vec::new();
    }
    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
    else {
        return checks
            .iter()
            .map(|c| ApiSmokeResult {
                method: c.method.to_ascii_uppercase(),
                url: c.path.clone(),
                expected_status: c.expected_status,
                actual_status: None,
                passed: false,
                error: Some("failed to construct HTTP client".to_owned()),
            })
            .collect();
    };
    let trimmed_base = base_url.trim_end_matches('/');
    let mut results = Vec::with_capacity(checks.len());
    for chk in checks {
        let method_str = chk.method.trim().to_ascii_uppercase();
        let target_url = if chk.path.starts_with("http://") || chk.path.starts_with("https://") {
            chk.path.clone()
        } else if chk.path.starts_with('/') {
            format!("{trimmed_base}{}", chk.path)
        } else {
            format!("{trimmed_base}/{}", chk.path)
        };
        let Ok(method) = reqwest::Method::from_bytes(method_str.as_bytes()) else {
            results.push(ApiSmokeResult {
                method: method_str,
                url: target_url,
                expected_status: chk.expected_status,
                actual_status: None,
                passed: false,
                error: Some("invalid HTTP method".to_owned()),
            });
            continue;
        };
        match client.request(method, &target_url).send().await {
            Ok(resp) => {
                let code = resp.status().as_u16();
                let body = resp.text().await.unwrap_or_default();
                let status_ok = code == chk.expected_status;
                let body_ok = chk
                    .body_contains
                    .as_deref()
                    .is_none_or(|needle| body.contains(needle));
                let error = if !status_ok {
                    Some(format!(
                        "expected HTTP {}, got HTTP {code}",
                        chk.expected_status
                    ))
                } else if !body_ok {
                    Some(format!(
                        "response body missing expected substring '{}'",
                        chk.body_contains.as_deref().unwrap_or("")
                    ))
                } else {
                    None
                };
                results.push(ApiSmokeResult {
                    method: method_str,
                    url: target_url,
                    expected_status: chk.expected_status,
                    actual_status: Some(code),
                    passed: status_ok && body_ok,
                    error,
                });
            }
            Err(err) => results.push(ApiSmokeResult {
                method: method_str,
                url: target_url,
                expected_status: chk.expected_status,
                actual_status: None,
                passed: false,
                error: Some(err.to_string()),
            }),
        }
    }
    results
}

fn fail_interactive_report(
    url: String,
    status: VisualQaStatus,
    api_results: Vec<ApiSmokeResult>,
    msg: String,
) -> InteractiveQaReport {
    InteractiveQaReport {
        url,
        status,
        checks: Vec::new(),
        api_results,
        failures: vec![msg],
        screenshot_flags: Vec::new(),
    }
}

fn interpret_interactive_output(
    url: String,
    output: &std::process::Output,
    result_path: &Path,
    api_results: Vec<ApiSmokeResult>,
) -> InteractiveQaReport {
    let code = output.status.code().unwrap_or(1);
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    if code == 2 || stderr.contains(MISSING_TOOL_MARKER) {
        let detail = stderr
            .lines()
            .find_map(|l| {
                l.split_once(MISSING_TOOL_MARKER)
                    .map(|(_, r)| r.trim().to_owned())
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("Playwright or Chromium unavailable. {INSTALL_HINT}"));
        return fail_interactive_report(url, VisualQaStatus::MissingTool, api_results, detail);
    }
    if code != 0 {
        return fail_interactive_report(
            url,
            VisualQaStatus::Fail,
            api_results,
            format!("interactive QA runner exited with code {code}: {stderr}"),
        );
    }
    let raw = match fs::read_to_string(result_path) {
        Ok(s) => s,
        Err(e) => {
            return fail_interactive_report(
                url,
                VisualQaStatus::Fail,
                api_results,
                format!("interactive QA produced no result payload: {e}"),
            );
        }
    };
    let checks: Vec<InteractiveViewportCheck> = match serde_json::from_str(&raw) {
        Ok(c) => c,
        Err(e) => {
            return fail_interactive_report(
                url,
                VisualQaStatus::Fail,
                api_results,
                format!("invalid interactive QA payload: {e}"),
            );
        }
    };
    grade_interactive_qa_report(url, checks, api_results)
}

fn resolve_node_bin(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    if let Ok(env_bin) = std::env::var("SWARM_RUNNER_VISUAL_QA_NODE") {
        if !env_bin.trim().is_empty() {
            return PathBuf::from(env_bin.trim());
        }
    }
    PathBuf::from("node")
}

fn persist_interactive_report(out_dir: &Path, report: &InteractiveQaReport) {
    if let Ok(json) = serde_json::to_string_pretty(report) {
        let _ = fs::write(out_dir.join("visual-qa-report.json"), json);
    }
}
