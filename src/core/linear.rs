//! Pure-core domain types, lifecycle state resolution, deterministic comment & brief
//! formatting, and fail-closed input validators for Linear integration (T3).
//!
//! Pure core isolation: zero external I/O, runtime, or transport dependencies.

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::core::error::CoreError;
use crate::core::integrations::LinearRepoBinding;

const MAX_ID_LEN: usize = 128;
const MAX_TITLE_LEN: usize = 512;
const MAX_TEXT_LEN: usize = 65_536;
const MAX_LABELS: usize = 50;

/// Linear team identifier and display metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinearTeam {
    pub id: String,
    pub key: String,
    pub name: String,
}

/// Linear workflow state within a team.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinearWorkflowState {
    pub id: String,
    pub name: String,
    pub state_type: String,
    pub color: String,
}

/// Linear cycle (sprint) metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinearCycle {
    pub id: String,
    pub number: u64,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub starts_at: Option<String>,
    #[serde(default)]
    pub ends_at: Option<String>,
    #[serde(default)]
    pub is_active: bool,
}

/// Linear project summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinearProject {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub state: Option<String>,
}

/// Linear issue label.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinearLabel {
    pub id: String,
    pub name: String,
    pub color: String,
}

/// Linear workspace/team member.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinearUser {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub email: Option<String>,
}

/// Team-scoped metadata bundle used to populate Linear filters and inline pickers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinearTeamMetadata {
    pub team: LinearTeam,
    #[serde(default)]
    pub states: Vec<LinearWorkflowState>,
    #[serde(default)]
    pub cycles: Vec<LinearCycle>,
    #[serde(default)]
    pub projects: Vec<LinearProject>,
    #[serde(default)]
    pub labels: Vec<LinearLabel>,
    #[serde(default)]
    pub users: Vec<LinearUser>,
}

/// Linear issue comment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinearComment {
    pub id: String,
    pub body: String,
    #[serde(default)]
    pub user_name: Option<String>,
    pub created_at: String,
}

/// Linear issue domain model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinearIssue {
    pub id: String,
    pub identifier: String,
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub priority: u8,
    pub url: String,
    #[serde(default)]
    pub state: Option<LinearWorkflowState>,
    #[serde(default)]
    pub assignee: Option<LinearUser>,
    #[serde(default)]
    pub cycle: Option<LinearCycle>,
    #[serde(default)]
    pub project: Option<LinearProject>,
    #[serde(default)]
    pub labels: Vec<LinearLabel>,
    pub created_at: String,
    pub updated_at: String,
}

/// Swarm run lifecycle transition synced back to linked Linear issues.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SwarmLifecycleEvent {
    Launched,
    Completed {
        #[serde(default)]
        pr_url: Option<String>,
    },
    Stopped,
}

/// Input payload for creating a Linear issue.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateLinearIssueInput {
    #[serde(default)]
    pub team_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub priority: Option<u8>,
    #[serde(default)]
    pub state_id: Option<String>,
    #[serde(default)]
    pub assignee_id: Option<String>,
    #[serde(default)]
    pub cycle_id: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub label_ids: Vec<String>,
}

/// Input payload for updating a Linear issue (at least one field must be present).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateLinearIssueInput {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub priority: Option<u8>,
    #[serde(default)]
    pub state_id: Option<String>,
    #[serde(default)]
    pub assignee_id: Option<String>,
    #[serde(default)]
    pub cycle_id: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub label_ids: Option<Vec<String>>,
}

/// Input payload for posting a comment on a Linear issue.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateLinearCommentInput {
    #[serde(default)]
    pub body: String,
}

/// Human-readable Linear priority label (`0..=4`).
pub const fn linear_priority_label(priority: u8) -> &'static str {
    match priority {
        1 => "Urgent (P1)",
        2 => "High (P2)",
        3 => "Medium (P3)",
        4 => "Low (P4)",
        _ => "No priority (P0)",
    }
}

/// Resolves the target Linear workflow state ID for a swarm lifecycle event.
///
/// Precedence:
/// - `Launched`: explicit `in_progress_state_id` (if valid) -> first `started` state.
/// - `Completed { pr_url: Some(_) }`: explicit `in_review_state_id` -> state named `"In Review"`
///   (case-insensitive) -> explicit `done_state_id` -> first `completed` state.
/// - `Completed { pr_url: None }`: explicit `done_state_id` -> first `completed` state.
/// - `Stopped`: always `None` (never mutates workflow state on manual stop/interrupt).
pub fn resolve_lifecycle_target_state(
    states: &[LinearWorkflowState],
    binding: &LinearRepoBinding,
    event: &SwarmLifecycleEvent,
) -> Option<String> {
    let valid_override = |opt: &Option<String>| {
        opt.as_ref()
            .filter(|id| states.iter().any(|s| &s.id == *id))
            .cloned()
    };
    let by_type = |kind: &str| {
        states
            .iter()
            .find(|s| s.state_type.eq_ignore_ascii_case(kind))
            .map(|s| s.id.clone())
    };
    let in_review_by_name = || {
        states
            .iter()
            .find(|s| s.name.trim().eq_ignore_ascii_case("in review"))
            .map(|s| s.id.clone())
    };

    match event {
        SwarmLifecycleEvent::Launched => {
            valid_override(&binding.in_progress_state_id).or_else(|| by_type("started"))
        }
        SwarmLifecycleEvent::Completed { pr_url: Some(_) } => {
            valid_override(&binding.in_review_state_id)
                .or_else(in_review_by_name)
                .or_else(|| valid_override(&binding.done_state_id))
                .or_else(|| by_type("completed"))
        }
        SwarmLifecycleEvent::Completed { pr_url: None } => {
            valid_override(&binding.done_state_id).or_else(|| by_type("completed"))
        }
        SwarmLifecycleEvent::Stopped => None,
    }
}

/// Deterministically formats a Markdown status comment synced back to a Linear issue
/// when a linked swarm run transitions.
pub fn format_linear_sync_comment(
    run_id: &str,
    title: &str,
    event: &SwarmLifecycleEvent,
    summary: &str,
) -> String {
    let clean_run = run_id.trim();
    let clean_title = title.trim();
    let clean_summary = summary.trim();
    let mut out = String::new();

    match event {
        SwarmLifecycleEvent::Launched => {
            let _ = writeln!(out, "**Swarm Launched** · `{clean_run}`");
        }
        SwarmLifecycleEvent::Completed { pr_url } => {
            let _ = writeln!(out, "**Swarm Completed** · `{clean_run}`");
            if let Some(url) = pr_url.as_deref().map(str::trim).filter(|u| !u.is_empty()) {
                let _ = writeln!(out, "- **Pull Request:** {url}");
            }
        }
        SwarmLifecycleEvent::Stopped => {
            let _ = writeln!(out, "**Swarm Stopped** · `{clean_run}`");
        }
    }

    if !clean_title.is_empty() {
        let _ = writeln!(out, "- **Run:** {clean_title}");
    }
    if !clean_summary.is_empty() {
        let _ = writeln!(out, "\n{clean_summary}");
    }
    out.trim().to_owned()
}

/// Deterministically converts a `LinearIssue` into a Pending Swarm Brief seed
/// `(title, goal, locked_decisions)` ready for single-run launch or Batch staging.
pub fn build_linear_brief_seed(issue: &LinearIssue) -> (String, String, Vec<String>) {
    let key = issue.identifier.trim();
    let raw_title = issue.title.trim();
    let title = if key.is_empty() {
        raw_title.to_owned()
    } else if raw_title.is_empty() {
        key.to_owned()
    } else {
        format!("{key}: {raw_title}")
    };

    let prio_label = linear_priority_label(issue.priority);
    let url = issue.url.trim();
    let mut goal = String::new();
    let _ = writeln!(goal, "Deliver Linear issue `{key}`: {raw_title}");
    let _ = writeln!(goal);
    let _ = writeln!(goal, "- **Linear Issue:** `{key}`");
    let _ = writeln!(goal, "- **Priority:** {prio_label}");
    if !url.is_empty() {
        let _ = writeln!(goal, "- **URL:** {url}");
    }
    if let Some(state) = &issue.state {
        let _ = writeln!(goal, "- **State:** {}", state.name.trim());
    }
    if let Some(cycle) = &issue.cycle {
        let cname = cycle
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(|| format!("Cycle {}", cycle.number), ToOwned::to_owned);
        let _ = writeln!(goal, "- **Cycle:** {cname}");
    }
    if let Some(project) = &issue.project {
        let _ = writeln!(goal, "- **Project:** {}", project.name.trim());
    }
    let labels: Vec<&str> = issue
        .labels
        .iter()
        .map(|l| l.name.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if !labels.is_empty() {
        let _ = writeln!(goal, "- **Labels:** {}", labels.join(", "));
    }
    if let Some(desc) = issue
        .description
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let _ = writeln!(goal, "\n## Linear Description\n{desc}");
    }

    let mut locked_decisions = vec![format!("Source Linear issue: `{key}` ({url})")];
    locked_decisions.push(format!("Linear priority: {prio_label}"));
    if !labels.is_empty() {
        locked_decisions.push(format!("Linear labels: {}", labels.join(", ")));
    }

    (title, goal.trim().to_owned(), locked_decisions)
}

fn validate_required_id(field: &str, value: &str) -> Result<(), CoreError> {
    if value.trim().is_empty() || value.len() > MAX_ID_LEN {
        return Err(CoreError::InvalidConfig(format!(
            "Linear {field} must be non-empty and at most {MAX_ID_LEN} characters"
        )));
    }
    if value.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(CoreError::InvalidConfig(format!(
            "Linear {field} must not contain whitespace or control characters"
        )));
    }
    Ok(())
}

fn validate_optional_id(
    field: &str,
    value: Option<&str>,
    allow_clear: bool,
) -> Result<(), CoreError> {
    if let Some(val) = value {
        if allow_clear && val.is_empty() {
            return Ok(());
        }
        validate_required_id(field, val)?;
    }
    Ok(())
}

fn validate_title(title: &str) -> Result<(), CoreError> {
    let trimmed = title.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_TITLE_LEN {
        return Err(CoreError::InvalidConfig(format!(
            "Linear issue title must be non-empty and at most {MAX_TITLE_LEN} characters"
        )));
    }
    if title.chars().any(char::is_control) {
        return Err(CoreError::InvalidConfig(
            "Linear issue title must not contain control characters".to_owned(),
        ));
    }
    Ok(())
}

fn validate_priority(priority: Option<u8>) -> Result<(), CoreError> {
    if let Some(p) = priority
        && p > 4
    {
        return Err(CoreError::InvalidConfig(format!(
            "Linear priority must be in 0..=4, got {p}"
        )));
    }
    Ok(())
}

fn validate_label_ids(label_ids: &[String]) -> Result<(), CoreError> {
    if label_ids.len() > MAX_LABELS {
        return Err(CoreError::InvalidConfig(format!(
            "Linear label_ids must contain at most {MAX_LABELS} entries"
        )));
    }
    for id in label_ids {
        validate_required_id("label_id", id)?;
    }
    Ok(())
}

/// Validates a `CreateLinearIssueInput`, failing closed on blank team/title or out-of-range priority.
pub fn validate_create_linear_issue(input: &CreateLinearIssueInput) -> Result<(), CoreError> {
    validate_required_id("team_id", &input.team_id)?;
    validate_title(&input.title)?;
    validate_priority(input.priority)?;
    if let Some(desc) = &input.description
        && desc.len() > MAX_TEXT_LEN
    {
        return Err(CoreError::InvalidConfig(format!(
            "Linear description exceeds {MAX_TEXT_LEN} bytes"
        )));
    }
    validate_optional_id("state_id", input.state_id.as_deref(), false)?;
    validate_optional_id("assignee_id", input.assignee_id.as_deref(), false)?;
    validate_optional_id("cycle_id", input.cycle_id.as_deref(), false)?;
    validate_optional_id("project_id", input.project_id.as_deref(), false)?;
    validate_label_ids(&input.label_ids)?;
    Ok(())
}

/// Validates an `UpdateLinearIssueInput`, failing closed on empty patch, blank title, or invalid priority.
pub fn validate_update_linear_issue(input: &UpdateLinearIssueInput) -> Result<(), CoreError> {
    let has_any = input.title.is_some()
        || input.description.is_some()
        || input.priority.is_some()
        || input.state_id.is_some()
        || input.assignee_id.is_some()
        || input.cycle_id.is_some()
        || input.project_id.is_some()
        || input.label_ids.is_some();
    if !has_any {
        return Err(CoreError::InvalidConfig(
            "Linear issue update must specify at least one field".to_owned(),
        ));
    }
    if let Some(title) = &input.title {
        validate_title(title)?;
    }
    if let Some(desc) = &input.description
        && desc.len() > MAX_TEXT_LEN
    {
        return Err(CoreError::InvalidConfig(format!(
            "Linear description exceeds {MAX_TEXT_LEN} bytes"
        )));
    }
    validate_priority(input.priority)?;
    validate_optional_id("state_id", input.state_id.as_deref(), false)?;
    validate_optional_id("assignee_id", input.assignee_id.as_deref(), true)?;
    validate_optional_id("cycle_id", input.cycle_id.as_deref(), true)?;
    validate_optional_id("project_id", input.project_id.as_deref(), true)?;
    if let Some(labels) = &input.label_ids {
        validate_label_ids(labels)?;
    }
    Ok(())
}

/// Validates a `CreateLinearCommentInput`, failing closed on empty or oversized bodies.
pub fn validate_create_linear_comment(input: &CreateLinearCommentInput) -> Result<(), CoreError> {
    let trimmed = input.body.trim();
    if trimmed.is_empty() {
        return Err(CoreError::InvalidConfig(
            "Linear comment body must not be empty".to_owned(),
        ));
    }
    if input.body.len() > MAX_TEXT_LEN {
        return Err(CoreError::InvalidConfig(format!(
            "Linear comment body exceeds {MAX_TEXT_LEN} bytes"
        )));
    }
    Ok(())
}
