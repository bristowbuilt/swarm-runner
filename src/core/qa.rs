use serde::{Deserialize, Serialize};

use crate::core::error::CoreError;
use crate::core::visual_qa::{ColorScheme, VisualQaStatus, format_screenshot_flag};

/// Maximum acceptable Cumulative Layout Shift (CLS) before Interactive Visual QA fails.
pub const MAX_INTERACTIVE_QA_CLS: f64 = 0.05;
/// Maximum scripted Playwright actions per interactive QA run to bound execution time.
pub const MAX_VISUAL_QA_STEPS: usize = 32;
/// Maximum HTTP smoke assertions per QA run.
pub const MAX_API_SMOKE_CHECKS: usize = 20;

/// Single interactive browser action executed during real-Chromium QA.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum VisualQaStep {
    Click { selector: String },
    Fill { selector: String, value: String },
    Press { selector: String, key: String },
    Navigate { path_or_url: String },
    WaitForText { text: String },
    WaitForSelector { selector: String },
    AssertVisible { selector: String },
    AssertText { selector: String, contains: String },
    Screenshot { label: String },
}

/// Live HTTP endpoint smoke check run against a booted local app/server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiSmokeCheck {
    #[serde(default = "default_http_method")]
    pub method: String,
    pub path: String,
    #[serde(default = "default_expected_status")]
    pub expected_status: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_contains: Option<String>,
}

fn default_http_method() -> String {
    "GET".to_owned()
}

const fn default_expected_status() -> u16 {
    200
}

/// Outcome of one live HTTP endpoint smoke check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiSmokeResult {
    pub method: String,
    pub url: String,
    pub expected_status: u16,
    pub actual_status: Option<u16>,
    pub passed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Rich viewport observation including network failures, interactive step errors, and CLS.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InteractiveViewportCheck {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub color_scheme: ColorScheme,
    pub screenshot_path: String,
    #[serde(default)]
    pub console_errors: Vec<String>,
    #[serde(default)]
    pub page_errors: Vec<String>,
    #[serde(default)]
    pub broken_images: Vec<String>,
    #[serde(default)]
    pub failed_requests: Vec<String>,
    #[serde(default)]
    pub step_errors: Vec<String>,
    #[serde(default)]
    pub extra_screenshots: Vec<ExtraScreenshot>,
    #[serde(default)]
    pub horizontal_overflow_px: i32,
    #[serde(default)]
    pub cls: Option<f64>,
}

/// Additional screenshot captured mid-journey via a `VisualQaStep::Screenshot` action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtraScreenshot {
    pub label: String,
    pub path: String,
}

/// Graded Full-Scope Interactive + Visual + API QA report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InteractiveQaReport {
    pub url: String,
    pub status: VisualQaStatus,
    #[serde(default)]
    pub checks: Vec<InteractiveViewportCheck>,
    #[serde(default)]
    pub api_results: Vec<ApiSmokeResult>,
    #[serde(default)]
    pub failures: Vec<String>,
    #[serde(default)]
    pub screenshot_flags: Vec<String>,
}

/// Validates scripted interactive Playwright steps fail-closed before invoking Chromium.
pub fn validate_visual_qa_steps(steps: &[VisualQaStep]) -> Result<(), CoreError> {
    if steps.len() > MAX_VISUAL_QA_STEPS {
        return Err(CoreError::InvalidConfig(format!(
            "too many visual QA steps ({} > max {MAX_VISUAL_QA_STEPS})",
            steps.len()
        )));
    }
    for (idx, step) in steps.iter().enumerate() {
        let pos = idx + 1;
        match step {
            VisualQaStep::Click { selector }
            | VisualQaStep::WaitForSelector { selector }
            | VisualQaStep::AssertVisible { selector } => {
                if selector.trim().is_empty() {
                    return Err(CoreError::InvalidConfig(format!(
                        "visual QA step #{pos} has empty selector"
                    )));
                }
            }
            VisualQaStep::Fill { selector, .. } => {
                if selector.trim().is_empty() {
                    return Err(CoreError::InvalidConfig(format!(
                        "visual QA step #{pos} (fill) has empty selector"
                    )));
                }
            }
            VisualQaStep::Press { selector, key } => {
                if selector.trim().is_empty() || key.trim().is_empty() {
                    return Err(CoreError::InvalidConfig(format!(
                        "visual QA step #{pos} (press) requires non-empty selector and key"
                    )));
                }
            }
            VisualQaStep::Navigate { path_or_url } => {
                if path_or_url.trim().is_empty()
                    || path_or_url
                        .chars()
                        .any(|c| c.is_whitespace() || c.is_control())
                {
                    return Err(CoreError::InvalidConfig(format!(
                        "visual QA step #{pos} (navigate) has invalid path_or_url"
                    )));
                }
            }
            VisualQaStep::WaitForText { text } => {
                if text.trim().is_empty() {
                    return Err(CoreError::InvalidConfig(format!(
                        "visual QA step #{pos} (wait_for_text) has empty text"
                    )));
                }
            }
            VisualQaStep::AssertText { selector, contains } => {
                if selector.trim().is_empty() || contains.trim().is_empty() {
                    return Err(CoreError::InvalidConfig(format!(
                        "visual QA step #{pos} (assert_text) requires non-empty selector and contains"
                    )));
                }
            }
            VisualQaStep::Screenshot { label } => {
                if label.trim().is_empty() {
                    return Err(CoreError::InvalidConfig(format!(
                        "visual QA step #{pos} (screenshot) has empty label"
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Validates HTTP API smoke checks fail-closed.
pub fn validate_api_smoke_checks(checks: &[ApiSmokeCheck]) -> Result<(), CoreError> {
    if checks.len() > MAX_API_SMOKE_CHECKS {
        return Err(CoreError::InvalidConfig(format!(
            "too many API smoke checks ({} > max {MAX_API_SMOKE_CHECKS})",
            checks.len()
        )));
    }
    for (idx, chk) in checks.iter().enumerate() {
        let method = chk.method.trim().to_ascii_uppercase();
        if !matches!(
            method.as_str(),
            "GET" | "HEAD" | "POST" | "PUT" | "PATCH" | "DELETE"
        ) {
            return Err(CoreError::InvalidConfig(format!(
                "API smoke check #{} has unsupported HTTP method '{}'",
                idx + 1,
                chk.method
            )));
        }
        let path = chk.path.trim();
        if path.is_empty() || path.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(CoreError::InvalidConfig(format!(
                "API smoke check #{} has invalid path '{}'",
                idx + 1,
                chk.path
            )));
        }
        if !(100..=599).contains(&chk.expected_status) {
            return Err(CoreError::InvalidConfig(format!(
                "API smoke check #{} has invalid HTTP status {}",
                idx + 1,
                chk.expected_status
            )));
        }
    }
    Ok(())
}

/// Grades an Interactive + Visual + API QA capture strictly:
/// fails on console errors, page errors, broken images, HTTP 4xx/5xx or failed network requests,
/// failed interactive Playwright steps, horizontal overflow > 0, `CLS > 0.05`, or any failed API
/// smoke check.
pub fn grade_interactive_qa_report(
    url: impl Into<String>,
    checks: Vec<InteractiveViewportCheck>,
    api_results: Vec<ApiSmokeResult>,
) -> InteractiveQaReport {
    let url = url.into();
    if checks.is_empty() && api_results.is_empty() {
        return InteractiveQaReport {
            url,
            status: VisualQaStatus::Fail,
            checks,
            api_results,
            failures: vec!["no viewport or API QA checks captured".to_owned()],
            screenshot_flags: Vec::new(),
        };
    }

    let mut failures = Vec::new();
    let mut screenshot_flags = Vec::new();

    for check in &checks {
        grade_single_viewport_check(check, &mut failures, &mut screenshot_flags);
    }

    for api in &api_results {
        if !api.passed {
            let reason = api.error.clone().unwrap_or_else(|| {
                format!(
                    "expected HTTP {}, got {:?}",
                    api.expected_status, api.actual_status
                )
            });
            failures.push(format!("api {} {}: {reason}", api.method, api.url));
        }
    }

    let status = if failures.is_empty() {
        VisualQaStatus::Pass
    } else {
        VisualQaStatus::Fail
    };

    InteractiveQaReport {
        url,
        status,
        checks,
        api_results,
        failures,
        screenshot_flags,
    }
}

fn grade_single_viewport_check(
    check: &InteractiveViewportCheck,
    failures: &mut Vec<String>,
    screenshot_flags: &mut Vec<String>,
) {
    if !check.screenshot_path.trim().is_empty() {
        let scheme = match check.color_scheme {
            ColorScheme::Light => "light",
            ColorScheme::Dark => "dark",
        };
        let label = format!("{} {}x{} {}", check.name, check.width, check.height, scheme);
        screenshot_flags.push(format_screenshot_flag(&check.screenshot_path, &label));
    }
    for extra in &check.extra_screenshots {
        if !extra.path.trim().is_empty() {
            screenshot_flags.push(format_screenshot_flag(&extra.path, &extra.label));
        }
    }

    for (label, list) in [
        ("console error(s)", &check.console_errors),
        ("page error(s)", &check.page_errors),
        ("broken image(s)", &check.broken_images),
        ("failed network request(s)", &check.failed_requests),
        ("interactive step failure(s)", &check.step_errors),
    ] {
        if !list.is_empty() {
            failures.push(format!(
                "{}: {} {label}: {}",
                check.name,
                list.len(),
                list.join("; ")
            ));
        }
    }
    if check.horizontal_overflow_px > 0 {
        failures.push(format!(
            "{}: horizontal overflow {}px",
            check.name, check.horizontal_overflow_px
        ));
    }
    if let Some(cls) = check.cls {
        if cls > MAX_INTERACTIVE_QA_CLS {
            failures.push(format!(
                "{}: CLS {:.4} exceeds max {:.2}",
                check.name, cls, MAX_INTERACTIVE_QA_CLS
            ));
        }
    }
}
