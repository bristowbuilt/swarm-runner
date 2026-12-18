//! `visual`: Playwright visual QA of the URL in `<base_sha>:.swarm/visual/config.json`, using
//! the embedded `visual_qa_interactive.cjs` runner under `node`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::{Value, json};
use swarm_core::gates::ProofKind;
use swarm_core::ports::{CheckOutcome, CheckStatus, ProjectCheckSpec, ProjectCheckTrigger};
use swarm_git::tree::read_file_at_commit;
use swarm_sandbox::platform::{is_executable_file, resolve_executable_in_path};

use crate::error::CheckError;
use crate::exec::{Exit, ScratchDir, command_status, describe, excerpt, run_process};
use crate::jigs::VISUAL_QA_SCRIPT;
use crate::project_check::{BoxFuture, CheckContext, ProjectCheck};

const ID: &str = "visual";
const CONFIG: &str = ".swarm/visual/config.json";
const MISSING_MARKER: &str = "SWARM_VISUAL_QA_MISSING_TOOL:";
/// Issue lists each viewport result may report.
const ISSUE_LISTS: [&str; 5] = [
    "console_errors",
    "page_errors",
    "broken_images",
    "failed_requests",
    "step_errors",
];

/// Opt-in (`visual` flag) browser QA. `node` missing, or the runner reporting Playwright or
/// Chromium missing (exit 2), yields `MissingTool`.
#[derive(Debug, Clone, Default)]
pub struct VisualQaCheck {
    node: Option<PathBuf>,
}

impl VisualQaCheck {
    /// Uses `node` instead of looking it up on the login-shell `PATH`.
    pub fn with_node(node: PathBuf) -> Self {
        Self { node: Some(node) }
    }

    async fn run_visual(&self, ctx: &CheckContext) -> Result<CheckOutcome, CheckError> {
        let kind = ProofKind::ProjectCheck(ID.to_owned());
        let outcome = |status, summary: String, out: Option<String>, ms| {
            ctx.outcome(kind.clone(), status, format!("{ID}: {summary}"), out, ms)
        };
        let env = ctx.env_for(&BTreeMap::new());
        let search_path = env.get("PATH").map_or("", String::as_str);
        let node = match &self.node {
            Some(path) => is_executable_file(path).then(|| path.clone()),
            None => resolve_executable_in_path("node", search_path),
        };
        let Some(node) = node else {
            return Ok(outcome(
                CheckStatus::MissingTool,
                "node not found; install Node.js and Playwright".to_owned(),
                None,
                0,
            ));
        };
        let Some(raw) = read_file_at_commit(&ctx.repo_path, ctx.base_sha.as_str(), CONFIG).await?
        else {
            return Ok(outcome(
                CheckStatus::Failed,
                format!(
                    "opted in but no {CONFIG} (with a \"url\") on base commit {}",
                    ctx.base_sha
                ),
                None,
                0,
            ));
        };
        // The runner script stays in read-only hub scratch; only `out` is writable to it.
        let dir = ScratchDir::new("visual")?;
        let out = ScratchDir::writable("visual-out")?;
        let result_path = out.path().join("result.json");
        let config = runner_config(&serde_json::from_slice(&raw)?, &out, &result_path)?;
        let script = dir.write("visual_qa.cjs", VISUAL_QA_SCRIPT.as_bytes(), false)?;
        let config_path = dir.write("config.json", &serde_json::to_vec(&config)?, false)?;
        let args = [script, config_path].map(|p| p.to_string_lossy().into_owned());
        let program = node.to_string_lossy();
        let res = run_process(
            &program,
            &args,
            &ctx.worktree_path,
            &env,
            &out.grant(&ctx.sandbox),
            ctx.timeout,
        )
        .await;
        let (status, summary) = match &res.exit {
            Exit::Code(0) => grade(&serde_json::from_slice(&std::fs::read(&result_path)?)?),
            Exit::Code(2) if res.output.contains(MISSING_MARKER) => {
                (CheckStatus::MissingTool, missing_detail(&res.output))
            }
            Exit::Code(_) => (
                CheckStatus::Failed,
                describe(CheckStatus::Failed, &res.exit),
            ),
            other => {
                let status = command_status(other);
                (status, describe(status, other))
            }
        };
        Ok(outcome(
            status,
            summary,
            excerpt(&res.output),
            res.duration_ms,
        ))
    }
}

/// The repo config plus runner-owned paths and default viewports.
fn runner_config(
    repo: &Value,
    dir: &ScratchDir,
    result_path: &std::path::Path,
) -> Result<Value, CheckError> {
    let mut config = repo.clone();
    let Some(obj) = config.as_object_mut() else {
        return Err(CheckError::InvalidInput(format!(
            "{CONFIG} must be a JSON object"
        )));
    };
    if !obj.get("url").is_some_and(Value::is_string) {
        return Err(CheckError::InvalidInput(format!(
            "{CONFIG} needs a string \"url\""
        )));
    }
    let out_dir = dir.path().join("shots");
    std::fs::create_dir(&out_dir)?;
    obj.insert("out_dir".to_owned(), json!(out_dir.to_string_lossy()));
    obj.insert(
        "result_path".to_owned(),
        json!(result_path.to_string_lossy()),
    );
    obj.entry("viewports").or_insert_with(|| {
        json!([
            {"name": "desktop", "width": 1280, "height": 800, "color_scheme": "light"},
            {"name": "mobile", "width": 390, "height": 844, "color_scheme": "dark"}
        ])
    });
    Ok(config)
}

/// Fails when any viewport reports an issue list entry or horizontal overflow.
fn grade(result: &Value) -> (CheckStatus, String) {
    let viewports = result.as_array().map(Vec::as_slice).unwrap_or_default();
    let mut issues = Vec::new();
    for vp in viewports {
        let name = vp.get("name").and_then(Value::as_str).unwrap_or("viewport");
        for list in ISSUE_LISTS {
            let n = vp.get(list).and_then(Value::as_array).map_or(0, Vec::len);
            if n > 0 {
                issues.push(format!("{name}: {n} {list}"));
            }
        }
        if vp
            .get("horizontal_overflow_px")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            > 0
        {
            issues.push(format!("{name}: horizontal overflow"));
        }
    }
    if viewports.is_empty() {
        (
            CheckStatus::Failed,
            "runner reported no viewports".to_owned(),
        )
    } else if issues.is_empty() {
        (
            CheckStatus::Passed,
            format!("{} viewport(s) clean", viewports.len()),
        )
    } else {
        (CheckStatus::Failed, issues.join("; "))
    }
}

fn missing_detail(output: &str) -> String {
    output
        .lines()
        .find_map(|l| {
            l.split_once(MISSING_MARKER)
                .map(|(_, rest)| rest.trim().to_owned())
        })
        .unwrap_or_else(|| "Playwright is not installed".to_owned())
}

impl ProjectCheck for VisualQaCheck {
    fn id(&self) -> &str {
        ID
    }

    fn spec(&self) -> ProjectCheckSpec {
        ProjectCheckSpec {
            id: ID.to_owned(),
            description: "Playwright visual QA of the configured URL".to_owned(),
            trigger: ProjectCheckTrigger::OptInFlag(ID.to_owned()),
        }
    }

    fn run<'a>(&'a self, ctx: &'a CheckContext) -> BoxFuture<'a, Result<CheckOutcome, CheckError>> {
        Box::pin(self.run_visual(ctx))
    }
}
