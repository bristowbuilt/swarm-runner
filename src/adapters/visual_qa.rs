use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use chrono::Utc;
use serde::Serialize;
use thiserror::Error;
use tokio::process::Command;
use uuid::Uuid;

use crate::core::error::CoreError;
use crate::core::visual_qa::{
    ViewportCheck, ViewportSpec, VisualQaReport, VisualQaStatus, default_visual_qa_viewports,
    grade_visual_qa_report, validate_visual_qa_url,
};

const DEFAULT_PER_VIEWPORT_TIMEOUT_SECS: u64 = 20;
const DEFAULT_OVERALL_TIMEOUT_SECS: u64 = 90;
const MISSING_TOOL_MARKER: &str = "SWARM_VISUAL_QA_MISSING_TOOL:";
const INSTALL_HINT: &str = "Install Node.js, Playwright, and Chromium: `npm install -D playwright && npx playwright install chromium`";

const PLAYWRIGHT_RUNNER_JS: &str = r"
'use strict';

const fs = require('fs');
const path = require('path');
const { createRequire } = require('module');

const MISSING_MARKER = 'SWARM_VISUAL_QA_MISSING_TOOL:';

function failMissing(message) {
  process.stderr.write(`${MISSING_MARKER} ${message}\n`);
  process.exit(2);
}

function loadPlaywright() {
  const searchPaths = [process.cwd(), ...module.paths];
  if (process.env.NODE_PATH) {
    for (const entry of process.env.NODE_PATH.split(path.delimiter)) {
      if (entry) searchPaths.push(entry);
    }
  }
  for (const pkg of ['playwright', 'playwright-core']) {
    try {
      const resolved = require.resolve(pkg, { paths: searchPaths });
      return require(resolved);
    } catch (_) {}
    try {
      const cwdRequire = createRequire(path.join(process.cwd(), 'package.json'));
      return cwdRequire(pkg);
    } catch (_) {}
  }
  return null;
}

async function main() {
  const configPath = process.argv[2];
  if (!configPath) {
    process.stderr.write('missing runner config path\n');
    process.exit(1);
  }
  const config = JSON.parse(fs.readFileSync(configPath, 'utf8'));
  const overallTimeoutMs = Math.max(1000, Number(config.overall_timeout_ms) || 90000);
  const perViewportTimeoutMs = Math.max(1000, Number(config.per_viewport_timeout_ms) || 20000);

  const timer = setTimeout(() => {
    process.stderr.write(`visual QA runner timed out after ${overallTimeoutMs}ms\n`);
    process.exit(124);
  }, overallTimeoutMs);
  if (typeof timer.unref === 'function') {
    timer.unref();
  }

  const playwright = loadPlaywright();
  if (!playwright || !playwright.chromium) {
    failMissing('Playwright (`playwright` or `playwright-core`) is not installed. Run `npm install -D playwright && npx playwright install chromium`.');
  }

  let browser;
  try {
    browser = await playwright.chromium.launch({ headless: true });
  } catch (err) {
    const msg = String(err && err.message ? err.message : err);
    if (/executable doesn't exist|browserType\.launch|Failed to launch|playwright install|ENOENT/i.test(msg)) {
      failMissing(`Playwright Chromium browser binary is unavailable (${msg}). Run \`npx playwright install chromium\`.`);
    }
    throw err;
  }

  const checks = [];
  try {
    for (const vp of config.viewports) {
      const context = await browser.newContext({
        viewport: { width: vp.width, height: vp.height },
        colorScheme: vp.color_scheme,
      });
      const page = await context.newPage();
      page.setDefaultTimeout(perViewportTimeoutMs);
      page.setDefaultNavigationTimeout(perViewportTimeoutMs);

      const consoleErrors = [];
      const pageErrors = [];
      page.on('console', (msg) => {
        if (msg.type() === 'error') {
          consoleErrors.push(msg.text());
        }
      });
      page.on('pageerror', (err) => {
        pageErrors.push(String(err && err.message ? err.message : err));
      });

      await context.addInitScript(() => {
        window.__swarmCls = 0;
        try {
          const observer = new PerformanceObserver((list) => {
            for (const entry of list.getEntries()) {
              if (!entry.hadRecentInput) {
                window.__swarmCls += entry.value || 0;
              }
            }
          });
          observer.observe({ type: 'layout-shift', buffered: true });
        } catch (_) {
          window.__swarmCls = null;
        }
      });

      const screenshotPath = path.resolve(config.out_dir, `${vp.name}.png`);
      let brokenImages = [];
      let horizontalOverflowPx = 0;
      let cls = null;

      try {
        try {
          await page.goto(config.url, {
            waitUntil: 'networkidle',
            timeout: perViewportTimeoutMs,
          });
        } catch (navErr) {
          const msg = String(navErr && navErr.message ? navErr.message : navErr);
          if (/Timeout/i.test(msg)) {
            await page.goto(config.url, {
              waitUntil: 'load',
              timeout: perViewportTimeoutMs,
            });
          } else {
            throw navErr;
          }
        }

        const metrics = await page.evaluate(() => {
          const broken = [];
          for (const img of Array.from(document.querySelectorAll('img'))) {
            if (!img.complete || img.naturalWidth === 0) {
              broken.push(
                img.currentSrc || img.getAttribute('src') || img.alt || '<img without src>'
              );
            }
          }
          const overflow = Math.round(
            (document.documentElement ? document.documentElement.scrollWidth : 0) - window.innerWidth
          );
          const clsVal =
            typeof window.__swarmCls === 'number'
              ? Number(window.__swarmCls.toFixed(4))
              : null;
          return {
            brokenImages: broken,
            horizontalOverflowPx: overflow,
            cls: clsVal,
          };
        });

        brokenImages = metrics.brokenImages;
        horizontalOverflowPx = metrics.horizontalOverflowPx;
        cls = metrics.cls;

        await page.screenshot({
          path: screenshotPath,
          fullPage: true,
          timeout: perViewportTimeoutMs,
        });
      } catch (vpErr) {
        pageErrors.push(String(vpErr && vpErr.message ? vpErr.message : vpErr));
      } finally {
        await context.close();
      }

      checks.push({
        name: vp.name,
        width: vp.width,
        height: vp.height,
        color_scheme: vp.color_scheme,
        screenshot_path: fs.existsSync(screenshotPath) ? screenshotPath : '',
        console_errors: consoleErrors,
        page_errors: pageErrors,
        broken_images: brokenImages,
        horizontal_overflow_px: horizontalOverflowPx,
        cls,
      });
    }
  } finally {
    await browser.close();
  }

  fs.writeFileSync(config.result_path, JSON.stringify(checks, null, 2), 'utf8');
}

main().catch((err) => {
  process.stderr.write(`${String(err && err.stack ? err.stack : err)}\n`);
  process.exit(1);
});
";

#[derive(Debug, Error)]
pub enum VisualQaError {
    #[error(transparent)]
    InvalidUrl(#[from] CoreError),
    #[error("invalid visual QA output directory: {0}")]
    InvalidOutDir(String),
    #[error("visual QA I/O error: {0}")]
    Io(#[from] io::Error),
}

/// Resolves an output directory for a Visual QA run, defaulting inside
/// `<run_dir>/screenshots/<timestamp>-<id>` when `explicit` is omitted or blank.
pub fn resolve_visual_qa_out_dir(
    run_dir: &Path,
    explicit: Option<&str>,
) -> Result<PathBuf, VisualQaError> {
    if let Some(raw) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        let candidate = Path::new(raw);
        if candidate
            .components()
            .any(|c| matches!(c, Component::ParentDir))
        {
            return Err(VisualQaError::InvalidOutDir(format!(
                "path must not contain parent traversal ('..'): '{raw}'"
            )));
        }
        if candidate.is_absolute() {
            if !candidate.starts_with(run_dir) {
                return Err(VisualQaError::InvalidOutDir(format!(
                    "path must stay within run_dir '{}': '{raw}'",
                    run_dir.display()
                )));
            }
            return Ok(candidate.to_path_buf());
        }
        return Ok(run_dir.join(candidate));
    }
    let ts = Utc::now().format("%Y%m%d-%H%M%S");
    let id_full = Uuid::new_v4().to_string();
    let short_id = id_full.get(..8).unwrap_or(&id_full);
    Ok(run_dir.join("screenshots").join(format!("{ts}-{short_id}")))
}

#[derive(Debug, Clone)]
pub struct VisualQaOptions {
    pub url: String,
    pub out_dir: PathBuf,
    pub cwd: Option<PathBuf>,
    pub per_viewport_timeout: Duration,
    pub overall_timeout: Duration,
    pub node_bin: Option<PathBuf>,
}

impl VisualQaOptions {
    pub fn new(url: impl Into<String>, out_dir: PathBuf) -> Self {
        Self {
            url: url.into(),
            out_dir,
            cwd: None,
            per_viewport_timeout: Duration::from_secs(DEFAULT_PER_VIEWPORT_TIMEOUT_SECS),
            overall_timeout: Duration::from_secs(DEFAULT_OVERALL_TIMEOUT_SECS),
            node_bin: None,
        }
    }
}

#[derive(Debug, Serialize)]
struct RunnerConfig {
    url: String,
    out_dir: String,
    result_path: String,
    per_viewport_timeout_ms: u64,
    overall_timeout_ms: u64,
    viewports: Vec<ViewportSpec>,
}

struct TempFileGuard {
    paths: Vec<PathBuf>,
}

impl TempFileGuard {
    fn new(paths: Vec<PathBuf>) -> Self {
        Self { paths }
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        for path in &self.paths {
            let _ = fs::remove_file(path);
        }
    }
}

/// Captures desktop (`1440x900`) and mobile (`390x844`) views in `light` and `dark` color schemes
/// using headless Playwright Chromium and grades them via `crate::core::visual_qa`.
///
/// Missing `node`, `playwright`, or Chromium binaries return cleanly with
/// `VisualQaStatus::MissingTool` and an actionable install hint (never hanging or panicking).
pub async fn run_visual_qa(options: VisualQaOptions) -> Result<VisualQaReport, VisualQaError> {
    let validated_url = validate_visual_qa_url(&options.url)?;

    fs::create_dir_all(&options.out_dir)?;
    let canonical_out =
        crate::adapters::platform::canonicalize(&options.out_dir).unwrap_or(options.out_dir);

    let node_program = resolve_node_program(options.node_bin.as_deref());
    let run_id = Uuid::new_v4();
    let tmp_root = std::env::temp_dir();
    let script_path = tmp_root.join(format!("swarm-visual-qa-{run_id}.cjs"));
    let config_path = tmp_root.join(format!("swarm-visual-qa-{run_id}.config.json"));
    let result_path = tmp_root.join(format!("swarm-visual-qa-{run_id}.result.json"));
    let _guard = TempFileGuard::new(vec![
        script_path.clone(),
        config_path.clone(),
        result_path.clone(),
    ]);

    fs::write(&script_path, PLAYWRIGHT_RUNNER_JS)?;

    let per_viewport_ms = u64::try_from(options.per_viewport_timeout.as_millis()).unwrap_or(20_000);
    let overall_ms = u64::try_from(options.overall_timeout.as_millis()).unwrap_or(90_000);
    let runner_config = RunnerConfig {
        url: validated_url.clone(),
        out_dir: canonical_out.to_string_lossy().to_string(),
        result_path: result_path.to_string_lossy().to_string(),
        per_viewport_timeout_ms: per_viewport_ms,
        overall_timeout_ms: overall_ms,
        viewports: default_visual_qa_viewports(),
    };
    let config_bytes = serde_json::to_vec(&runner_config)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    fs::write(&config_path, config_bytes)?;

    let mut cmd = Command::new(&node_program);
    cmd.arg(&script_path)
        .arg(&config_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(cwd) = options.cwd.as_deref() {
        cmd.current_dir(cwd);
    }

    let child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let report = missing_tool_report(
                &validated_url,
                &format!(
                    "Node.js runtime '{}' not found. {INSTALL_HINT}",
                    node_program.display()
                ),
            );
            persist_report(&canonical_out, &report);
            return Ok(report);
        }
        Err(err) => return Err(VisualQaError::Io(err)),
    };

    let output = match tokio::time::timeout(options.overall_timeout, child.wait_with_output()).await
    {
        Ok(Ok(out)) => out,
        Ok(Err(err)) => return Err(VisualQaError::Io(err)),
        Err(_) => {
            let report = fail_report(
                validated_url,
                format!(
                    "visual QA capture timed out after {}s",
                    options.overall_timeout.as_secs()
                ),
            );
            persist_report(&canonical_out, &report);
            return Ok(report);
        }
    };

    let report = interpret_runner_output(validated_url, &output, &result_path);
    persist_report(&canonical_out, &report);
    Ok(report)
}

fn interpret_runner_output(
    validated_url: String,
    output: &std::process::Output,
    result_path: &Path,
) -> VisualQaReport {
    let exit_code = output.status.code().unwrap_or(1);
    let stderr_text = String::from_utf8_lossy(&output.stderr).trim().to_owned();

    if exit_code == 2 || stderr_text.contains(MISSING_TOOL_MARKER) {
        let detail = extract_missing_tool_detail(&stderr_text);
        return missing_tool_report(&validated_url, &detail);
    }

    if exit_code != 0 {
        let diag = if stderr_text.is_empty() {
            format!("playwright visual QA runner exited with code {exit_code}")
        } else {
            format!(
                "playwright visual QA runner exited with code {exit_code}: {}",
                last_lines(&stderr_text, 10)
            )
        };
        return fail_report(validated_url, diag);
    }

    let raw_checks = match fs::read_to_string(result_path) {
        Ok(text) => text,
        Err(err) => {
            return fail_report(
                validated_url,
                format!("playwright runner produced no result payload: {err}"),
            );
        }
    };

    let checks: Vec<ViewportCheck> = match serde_json::from_str(&raw_checks) {
        Ok(parsed) => parsed,
        Err(err) => {
            return fail_report(
                validated_url,
                format!("invalid visual QA result payload: {err}"),
            );
        }
    };

    grade_visual_qa_report(validated_url, checks)
}

fn fail_report(url: String, diagnostic: String) -> VisualQaReport {
    VisualQaReport {
        url,
        status: VisualQaStatus::Fail,
        checks: Vec::new(),
        failures: vec![diagnostic],
        screenshot_flags: Vec::new(),
    }
}

fn resolve_node_program(explicit: Option<&Path>) -> PathBuf {
    if let Some(bin) = explicit {
        return bin.to_path_buf();
    }
    if let Ok(env_bin) = std::env::var("SWARM_RUNNER_VISUAL_QA_NODE") {
        let trimmed = env_bin.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    PathBuf::from("node")
}

fn missing_tool_report(url: &str, detail: &str) -> VisualQaReport {
    VisualQaReport {
        url: url.to_owned(),
        status: VisualQaStatus::MissingTool,
        checks: Vec::new(),
        failures: vec![detail.to_owned()],
        screenshot_flags: Vec::new(),
    }
}

fn extract_missing_tool_detail(stderr_text: &str) -> String {
    for line in stderr_text.lines() {
        if let Some((_, rest)) = line.split_once(MISSING_TOOL_MARKER) {
            let trimmed = rest.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    if stderr_text.is_empty() {
        format!("Playwright or Chromium is unavailable. {INSTALL_HINT}")
    } else {
        format!(
            "Playwright or Chromium is unavailable ({}). {INSTALL_HINT}",
            last_lines(stderr_text, 4)
        )
    }
}

fn last_lines(text: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= max_lines {
        text.trim().to_owned()
    } else {
        lines[lines.len() - max_lines..].join("\n")
    }
}

fn persist_report(out_dir: &Path, report: &VisualQaReport) {
    if let Ok(json) = serde_json::to_string_pretty(report) {
        let _ = fs::write(out_dir.join("visual-qa-report.json"), json);
    }
}
