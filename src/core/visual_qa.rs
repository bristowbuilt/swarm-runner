use serde::{Deserialize, Serialize};

use crate::core::error::CoreError;

/// Overall outcome of a Visual QA run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VisualQaStatus {
    Pass,
    Fail,
    MissingTool,
}

/// Preferred color scheme emulated during a visual QA capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColorScheme {
    Light,
    Dark,
}

/// Canonical viewport capture specification (dimensions and color scheme).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewportSpec {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub color_scheme: ColorScheme,
}

/// Observed metrics and diagnostics for a single rendered viewport capture.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ViewportCheck {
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
    pub horizontal_overflow_px: i32,
    #[serde(default)]
    pub cls: Option<f64>,
}

/// Graded Visual QA report ready for JSON serialization and board screenshot posting.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VisualQaReport {
    pub url: String,
    pub status: VisualQaStatus,
    #[serde(default)]
    pub checks: Vec<ViewportCheck>,
    #[serde(default)]
    pub failures: Vec<String>,
    #[serde(default)]
    pub screenshot_flags: Vec<String>,
}

/// Returns the 4 canonical Visual QA capture specs:
/// desktop `1440x900` (`Light`, `Dark`) and mobile `390x844` (`Light`, `Dark`),
/// each with a non-empty, pairwise-unique `name`.
pub fn default_visual_qa_viewports() -> Vec<ViewportSpec> {
    vec![
        ViewportSpec {
            name: "desktop-light".to_owned(),
            width: 1440,
            height: 900,
            color_scheme: ColorScheme::Light,
        },
        ViewportSpec {
            name: "desktop-dark".to_owned(),
            width: 1440,
            height: 900,
            color_scheme: ColorScheme::Dark,
        },
        ViewportSpec {
            name: "mobile-light".to_owned(),
            width: 390,
            height: 844,
            color_scheme: ColorScheme::Light,
        },
        ViewportSpec {
            name: "mobile-dark".to_owned(),
            width: 390,
            height: 844,
            color_scheme: ColorScheme::Dark,
        },
    ]
}

/// Formats a single-line board screenshot flag (`Screenshot: <abs_path> | <concise label <= 10 words>`)
/// compatible with `crate::core::mentions::parse_post_signals` and `ScreenshotFlag::is_servable_image`.
///
/// Contracts:
/// - Output is strictly single-line (no `\n` or `\r`).
/// - Caption is normalized to `1..=10` whitespace-separated words (falling back to a concise default
///   if `label` is empty/whitespace-only, and truncating cleanly if `label` exceeds 10 words).
/// - Preserves `abs_path` faithfully (trimmed) so `ScreenshotFlag::is_servable_image` reflects the
///   real path's safety.
pub fn format_screenshot_flag(abs_path: &str, label: &str) -> String {
    let clean_path = abs_path.trim().replace(['\r', '\n'], "");
    let words: Vec<&str> = label.split_whitespace().take(10).collect();
    let caption = if words.is_empty() {
        "Visual QA capture".to_owned()
    } else {
        words.join(" ")
    };
    format!("Screenshot: {clean_path} | {caption}")
}

/// Grades a set of viewport captures into a deterministic `VisualQaReport`.
///
/// Contracts:
/// - Returns `VisualQaStatus::Pass` with empty `failures` IF AND ONLY IF `checks` is non-empty AND
///   every check has 0 `console_errors`, 0 `page_errors`, 0 `broken_images`, and
///   `horizontal_overflow_px <= 0`.
/// - Otherwise returns `VisualQaStatus::Fail` with non-empty diagnostic `failures` referencing the
///   failing viewport name(s) (or empty-checks reason).
/// - Preserves `url` and `checks`, and populates `screenshot_flags` via `format_screenshot_flag`
///   for each check with a non-empty `screenshot_path`.
pub fn grade_visual_qa_report(
    url: impl Into<String>,
    checks: Vec<ViewportCheck>,
) -> VisualQaReport {
    let url = url.into();
    if checks.is_empty() {
        return VisualQaReport {
            url,
            status: VisualQaStatus::Fail,
            checks,
            failures: vec!["no viewport checks captured".to_owned()],
            screenshot_flags: Vec::new(),
        };
    }

    let mut failures = Vec::new();
    let mut screenshot_flags = Vec::new();

    for check in &checks {
        if !check.screenshot_path.trim().is_empty() {
            let scheme = match check.color_scheme {
                ColorScheme::Light => "light",
                ColorScheme::Dark => "dark",
            };
            let label = format!("{} {}x{} {}", check.name, check.width, check.height, scheme);
            screenshot_flags.push(format_screenshot_flag(&check.screenshot_path, &label));
        }

        if !check.console_errors.is_empty() {
            failures.push(format!(
                "{}: {} console error(s): {}",
                check.name,
                check.console_errors.len(),
                check.console_errors.join("; ")
            ));
        }
        if !check.page_errors.is_empty() {
            failures.push(format!(
                "{}: {} page error(s): {}",
                check.name,
                check.page_errors.len(),
                check.page_errors.join("; ")
            ));
        }
        if !check.broken_images.is_empty() {
            failures.push(format!(
                "{}: {} broken image(s): {}",
                check.name,
                check.broken_images.len(),
                check.broken_images.join("; ")
            ));
        }
        if check.horizontal_overflow_px > 0 {
            failures.push(format!(
                "{}: horizontal overflow {}px",
                check.name, check.horizontal_overflow_px
            ));
        }
    }

    let status = if failures.is_empty() {
        VisualQaStatus::Pass
    } else {
        VisualQaStatus::Fail
    };

    VisualQaReport {
        url,
        status,
        checks,
        failures,
        screenshot_flags,
    }
}

/// Validates a target URL for Visual QA capture.
///
/// Contracts:
/// - Accepts only `http://` or `https://` URLs with a non-empty host component.
/// - Rejects empty strings, non-HTTP(S) schemes (`javascript:`, `file://`, etc.), any whitespace
///   or control character anywhere in the input, and missing-host URLs (e.g. `http://`,
///   `http:///path`, `http://:8080`, `https://?q=1`, `http://#frag`).
/// - Returns `Ok(url.to_owned())` faithfully on success and `Err(CoreError::InvalidConfig(_))` on
///   rejection.
pub fn validate_visual_qa_url(url: &str) -> Result<String, CoreError> {
    if url.is_empty() {
        return Err(CoreError::InvalidConfig(
            "visual QA URL must not be empty".to_owned(),
        ));
    }
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(CoreError::InvalidConfig(
            "visual QA URL must not contain whitespace or control characters".to_owned(),
        ));
    }

    let Some(rest) = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
    else {
        return Err(CoreError::InvalidConfig(format!(
            "visual QA URL must use http:// or https:// scheme: '{url}'"
        )));
    };

    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return Err(CoreError::InvalidConfig(format!(
            "visual QA URL is missing host: '{url}'"
        )));
    }

    validate_authority(authority, url)?;
    Ok(url.to_owned())
}

fn validate_authority(authority: &str, full_url: &str) -> Result<(), CoreError> {
    if authority.starts_with('[') {
        let Some(close_idx) = authority.find(']') else {
            return Err(CoreError::InvalidConfig(format!(
                "visual QA URL has unterminated IPv6 host: '{full_url}'"
            )));
        };
        let ipv6 = &authority[1..close_idx];
        if ipv6.is_empty() {
            return Err(CoreError::InvalidConfig(format!(
                "visual QA URL has empty IPv6 host: '{full_url}'"
            )));
        }
        let after = &authority[close_idx + 1..];
        if !after.is_empty() {
            let Some(port_str) = after.strip_prefix(':') else {
                return Err(CoreError::InvalidConfig(format!(
                    "visual QA URL has invalid authority after IPv6 host: '{full_url}'"
                )));
            };
            validate_port(port_str, full_url)?;
        }
        return Ok(());
    }

    let (host, port_opt) = match authority.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };

    if host.is_empty() || host.contains('@') {
        return Err(CoreError::InvalidConfig(format!(
            "visual QA URL has missing or invalid host: '{full_url}'"
        )));
    }

    if let Some(port_str) = port_opt {
        validate_port(port_str, full_url)?;
    }

    Ok(())
}

fn validate_port(port_str: &str, full_url: &str) -> Result<(), CoreError> {
    if port_str.is_empty()
        || !port_str.bytes().all(|b| b.is_ascii_digit())
        || port_str.parse::<u16>().is_err()
    {
        return Err(CoreError::InvalidConfig(format!(
            "visual QA URL has invalid port '{port_str}': '{full_url}'"
        )));
    }
    Ok(())
}
