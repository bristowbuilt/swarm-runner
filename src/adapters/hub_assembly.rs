//! Hub page assembly: `index.tmpl.html` with every `.css` and `.js` partial under the Hub UI
//! directory spliced into its `{{HUB_CSS}}` / `{{HUB_JS}}` placeholders.
//!
//! This file is shared verbatim by `build.rs` (via `#[path]`), which bakes the embedded copy,
//! and by the runtime `SWARM_RUNNER_UI_DIR` override, so the two can never drift. It must stay
//! std-only because build scripts have no access to the crate's dependencies.

use std::fs;
use std::io;
use std::path::Path;

const TEMPLATE_NAME: &str = "index.tmpl.html";
const CSS_PLACEHOLDER: &str = "{{HUB_CSS}}";
const JS_PLACEHOLDER: &str = "{{HUB_JS}}";

/// Every non-hidden directory and file under `root`, as `/`-separated paths relative to `root`,
/// each list sorted.
pub(crate) fn collect_entries(root: &Path) -> io::Result<(Vec<String>, Vec<String>)> {
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    walk(root, root, &mut dirs, &mut files)?;
    dirs.sort();
    files.sort();
    Ok((dirs, files))
}

/// Assembles the Hub page from the UI directory at `root` (the equivalent of `ui/hub`).
pub(crate) fn assemble_hub(root: &Path) -> io::Result<String> {
    let (_, files) = collect_entries(root)?;

    let template_path = root.join(TEMPLATE_NAME);
    let template = fs::read_to_string(&template_path).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("failed to read '{}': {err}", template_path.display()),
        )
    })?;

    for placeholder in [CSS_PLACEHOLDER, JS_PLACEHOLDER] {
        if !template.contains(placeholder) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "template '{}' is missing placeholder '{placeholder}'",
                    template_path.display()
                ),
            ));
        }
    }

    let css_bundle = assemble_partials(root, &files, "css")?;
    let js_bundle = assemble_partials(root, &files, "js")?;

    Ok(template
        .replacen(CSS_PLACEHOLDER, &css_bundle, 1)
        .replacen(JS_PLACEHOLDER, &js_bundle, 1))
}

fn walk(
    root: &Path,
    dir: &Path,
    dirs: &mut Vec<String>,
    files: &mut Vec<String>,
) -> io::Result<()> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir)? {
        entries.push(entry?.path());
    }
    entries.sort();

    for path in entries {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        // `symlink_metadata` does not follow links, so a link loop cannot recurse and a dangling
        // link is an error instead of a silently dropped partial.
        let kind = fs::symlink_metadata(&path)?.file_type();
        if kind.is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("'{rel}' is a symlink; the UI directory must hold real files"),
            ));
        }
        if kind.is_dir() {
            dirs.push(rel);
            walk(root, &path, dirs, files)?;
        } else if kind.is_file() {
            files.push(rel);
        }
    }
    Ok(())
}

fn assemble_partials(root: &Path, rel_files: &[String], ext: &str) -> io::Result<String> {
    let mut combined = String::new();
    let mut count = 0usize;

    for rel in rel_files {
        let is_match = Path::new(rel)
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case(ext));
        if !is_match {
            continue;
        }
        let content = fs::read_to_string(root.join(rel)).map_err(|err| {
            io::Error::new(err.kind(), format!("failed to read partial '{rel}': {err}"))
        })?;
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&content);
        count += 1;
    }

    if count == 0 {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no '.{ext}' partials found under '{}'", root.display()),
        ));
    }

    Ok(combined)
}
