use serde_json::{Value, json};

use crate::adapters::broker::SwarmBroker;
use crate::adapters::visual_qa::{VisualQaOptions, resolve_visual_qa_out_dir, run_visual_qa};
use crate::core::escalation::EscalationCategory;
use crate::core::mentions::{ScreenshotFlag, parse_post_signals};
use crate::core::types::MemberName;
use crate::core::visual_qa::format_screenshot_flag;

pub(super) fn handle_escalate(
    broker: &SwarmBroker,
    actor: &MemberName,
    args: &Value,
) -> Result<Value, String> {
    if !actor.is_coordinator() {
        return Err(format!(
            "only @coordinator may call escalate; worker '@{actor}' must tag @coordinator on the board instead"
        ));
    }
    let category: EscalationCategory = args
        .get("category")
        .ok_or_else(|| "missing 'category'".to_owned())
        .and_then(|v| {
            serde_json::from_value(v.clone()).map_err(|err| {
                format!(
                    "invalid 'category' ({err}); expected product_ambiguity, external_action_required, unrecoverable_failure, interactive_sign_off, or visual_checkpoint"
                )
            })
        })?;
    let summary = args
        .get("summary")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing 'summary'".to_owned())?;
    let details = args.get("details").and_then(Value::as_str);
    let channel = args.get("channel").and_then(Value::as_str);

    let req = broker
        .request_escalation(actor, category, summary, details, channel)
        .map_err(|e| e.to_string())?;
    Ok(json!({
        "status": "escalated",
        "category": req.category,
        "summary": req.summary,
        "details": req.details,
        "channel": req.channel,
        "post_seq": req.post_seq,
    }))
}

pub(super) fn escalate_tool_descriptor() -> Value {
    json!({
        "name": "escalate",
        "description": "Coordinator-only structured escalation to the Hub Advisor triage pipeline. Workers must never call this—tag @coordinator on the board instead.",
        "inputSchema": {
            "type": "object",
            "required": ["category", "summary"],
            "properties": {
                "category": {
                    "type": "string",
                    "enum": [
                        "product_ambiguity",
                        "external_action_required",
                        "unrecoverable_failure",
                        "interactive_sign_off",
                        "visual_checkpoint"
                    ]
                },
                "summary": { "type": "string" },
                "details": { "type": "string" },
                "channel": { "type": "string" }
            }
        }
    })
}

/// Captures `url` at the standard viewports and puts the screenshots in front of the owner; the
/// owner's approval or notes come back to the caller. Design runs only.
pub(super) async fn handle_request_design_check(
    broker: &SwarmBroker,
    actor: &MemberName,
    args: &Value,
) -> Result<Value, String> {
    let field = |key: &str| {
        args.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("missing '{key}'"))
    };
    let (title, summary) = (field("title")?, field("summary")?);
    let url = field("url").ok();
    let images = args.get("images").filter(|v| !v.is_null());
    broker
        .ensure_design_check_allowed(actor)
        .map_err(|e| e.to_string())?;
    let out_dir = resolve_visual_qa_out_dir(broker.run_dir(), None).map_err(|e| e.to_string())?;
    let screenshot_flags = match (url, images) {
        (Some(_), Some(_)) => return Err("give either 'url' or 'images', not both".to_owned()),
        (None, None) => {
            return Err("missing 'url' (a page to capture) or 'images' (files to show)".to_owned());
        }
        (None, Some(images)) => copy_images_for_owner(images, &out_dir)?,
        (Some(url), None) => {
            let mut options = VisualQaOptions::new(url, out_dir.clone());
            options.cwd = Some(match project_dir_arg(args)? {
                Some(dir) => dir,
                None => broker
                    .member_workspace_path(actor)
                    .unwrap_or_else(|_| broker.repo_root().to_path_buf()),
            });
            let report = run_visual_qa(options).await.map_err(|e| e.to_string())?;
            if report.screenshot_flags.is_empty() {
                return Err(format!(
                    "could not capture {url}, so nothing was sent to the owner: {}",
                    report.failures.join("; ")
                ));
            }
            report.screenshot_flags
        }
    };
    // The owner sees only what this capture wrote: no path (after symlinks) outside its folder.
    let capture_dir =
        crate::adapters::platform::canonicalize(&out_dir).map_err(|e| e.to_string())?;
    let outside = screenshot_flags
        .iter()
        .flat_map(|f| parse_post_signals(f).screenshots)
        .any(|f| {
            crate::adapters::platform::canonicalize(&f.path)
                .map_or(true, |p| !p.starts_with(&capture_dir))
        });
    if outside {
        return Err(
            "a screenshot was not inside this capture's folder, so nothing was sent to the owner"
                .to_owned(),
        );
    }
    let req = broker
        .request_design_check(actor, title, summary, &screenshot_flags)
        .map_err(|e| e.to_string())?;
    Ok(json!({
        "status": "sent_to_owner",
        "round": req.design_check.map(|d| d.round),
        "post_seq": req.post_seq,
        "next": "The owner now has your screenshots. End your turn and wait: their approval or notes will be posted to you.",
    }))
}

/// Most images one design check shows the owner.
const MAX_DESIGN_CHECK_IMAGE_BYTES: u64 = 20 * 1024 * 1024;
const MAX_DESIGN_CHECK_IMAGES: usize = 40;

/// Copies the images a worker names into this check's own folder, so the owner sees copies the
/// run controls (the same rule as a capture), and returns their `Screenshot:` lines. Each entry
/// is a path, or `{ "path", "caption" }`; the caption defaults to the file name.
fn copy_images_for_owner(images: &Value, out_dir: &std::path::Path) -> Result<Vec<String>, String> {
    let list = images
        .as_array()
        .filter(|list| !list.is_empty())
        .ok_or("'images' must be a non-empty list of image files")?;
    if list.len() > MAX_DESIGN_CHECK_IMAGES {
        return Err(format!(
            "{} images is too many for one check; show at most {MAX_DESIGN_CHECK_IMAGES} and ask again for the rest",
            list.len()
        ));
    }
    std::fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
    let mut flags = Vec::with_capacity(list.len());
    for (idx, entry) in list.iter().enumerate() {
        let (path, caption) = match entry {
            Value::String(path) => (path.as_str(), None),
            Value::Object(obj) => (
                obj.get("path").and_then(Value::as_str).unwrap_or_default(),
                obj.get("caption").and_then(Value::as_str),
            ),
            _ => ("", None),
        };
        let source = std::path::Path::new(path.trim());
        if !source.is_absolute() {
            return Err(format!(
                "image {} ({path}) must be given by its full path",
                idx + 1
            ));
        }
        let real = crate::adapters::platform::canonicalize(source)
            .map_err(|e| format!("image {} ({path}): {e}", idx + 1))?;
        let as_flag = ScreenshotFlag {
            path: real.to_string_lossy().into_owned(),
            caption: String::new(),
        };
        if !real.is_file() || !as_flag.is_servable_image() {
            return Err(format!(
                "image {} ({path}) is not a .png, .jpg, .gif or .webp file given by its full path",
                idx + 1
            ));
        }
        if real.metadata().map_or(0, |m| m.len()) > MAX_DESIGN_CHECK_IMAGE_BYTES {
            return Err(format!("image {} ({path}) is over 20 MB", idx + 1));
        }
        // Named by position only: a file name could carry a `|` or a newline into the post.
        let ext = real
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        let copy = out_dir.join(format!("{:02}.{ext}", idx + 1));
        std::fs::copy(&real, &copy).map_err(|e| format!("image {} ({path}): {e}", idx + 1))?;
        let caption = caption
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map_or_else(
                || {
                    real.file_stem()
                        .map(|s| s.to_string_lossy().replace(['-', '_'], " "))
                        .unwrap_or_default()
                },
                ToOwned::to_owned,
            );
        flags.push(format_screenshot_flag(&copy.to_string_lossy(), &caption));
    }
    Ok(flags)
}

/// The optional `project_dir`: the folder of an app that lives outside the swarm's worktree,
/// so its own Playwright is found.
pub(super) fn project_dir_arg(args: &Value) -> Result<Option<std::path::PathBuf>, String> {
    let Some(raw) = args
        .get("project_dir")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    let dir = std::path::Path::new(raw);
    if !dir.is_absolute() || !dir.is_dir() {
        return Err(format!(
            "'project_dir' must be the full path of a folder: '{raw}'"
        ));
    }
    Ok(Some(dir.to_path_buf()))
}

pub(super) fn request_design_check_tool_descriptor() -> Value {
    json!({
        "name": "request_design_check",
        "description": "Design runs only; workers only (not the coordinator or a scout). Shows the owner screenshots, whose approval or notes come straight back to you. Give either `url` (a page to capture at desktop and mobile sizes) or `images` (screenshot files you already made). Never just list file paths on the board: the owner cannot see them there. Call it when screens are ready to look at, then end your turn and wait.",
        "inputSchema": {
            "type": "object",
            "required": ["title", "summary"],
            "properties": {
                "url": { "type": "string", "description": "A page to capture. Give this or `images`." },
                "images": {
                    "type": "array",
                    "description": "Screenshot files to show, by full path; each a path or { path, caption }. Up to 40. Give this or `url`.",
                    "items": {
                        "anyOf": [
                            { "type": "string" },
                            {
                                "type": "object",
                                "required": ["path"],
                                "properties": { "path": { "type": "string" }, "caption": { "type": "string" } }
                            }
                        ]
                    }
                },
                "project_dir": { "type": "string", "description": "With `url`: the full path of the app's folder when it lives outside your worktree, so its Playwright is used." },
                "title": { "type": "string", "description": "A short question for the owner, e.g. \"Coach dashboard: does this look right?\"" },
                "summary": { "type": "string", "description": "One or two plain sentences on what changed." }
            }
        }
    })
}
