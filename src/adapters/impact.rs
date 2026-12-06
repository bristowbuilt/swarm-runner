//! Adapter entry point for filesystem-backed impact scanning.

use std::fs;
use std::path::Path;

use ignore::WalkBuilder;

use crate::adapters::config::ProjectConfig;
use crate::core::checks::SourceFile;
use crate::core::impact::{ImpactReport, scan_impact};

const MAX_SCAN_FILE_BYTES: u64 = 2 * 1024 * 1024;

const IMPACT_SCAN_EXTS: &[&str] = &[
    ".rs", ".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".py", ".go", ".swift", ".html", ".htm",
    ".toml", ".json",
];

/// Collects repository source & surface files (respecting `.gitignore` and
/// `config.ratchet.exclude_dirs`) and delegates to pure `crate::core::impact::scan_impact`.
pub fn run_impact_scan(
    target: &Path,
    config: &ProjectConfig,
    targets: &[String],
    max_results: Option<usize>,
) -> ImpactReport {
    if targets.iter().all(|t| t.trim().is_empty()) || !target.is_dir() {
        return ImpactReport::default();
    }

    let files = collect_impact_files(target, &config.ratchet.exclude_dirs);
    scan_impact(&files, &config.boundaries, targets, max_results)
}

fn collect_impact_files(target: &Path, exclude_dirs: &[String]) -> Vec<SourceFile> {
    let normalized_excludes: Vec<String> = exclude_dirs
        .iter()
        .map(|ex| ex.trim().replace('\\', "/").trim_matches('/').to_owned())
        .filter(|ex| !ex.is_empty())
        .collect();

    let target_root = target.to_path_buf();
    let excludes_for_filter = normalized_excludes.clone();

    let walker = WalkBuilder::new(target)
        .hidden(false)
        .git_ignore(true)
        .git_global(false)
        .filter_entry(move |entry| {
            let Ok(rel) = entry.path().strip_prefix(&target_root) else {
                return true;
            };
            if rel.as_os_str().is_empty() {
                return true;
            }
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            if rel_str == ".git" || rel_str.starts_with(".git/") {
                return false;
            }
            !is_excluded(&rel_str, &excludes_for_filter)
        })
        .build();

    let mut files = Vec::new();
    for entry in walker.flatten() {
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(target) else {
            continue;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if is_excluded(&rel_str, &normalized_excludes) || !is_impact_surface_ext(&rel_str) {
            continue;
        }
        if entry
            .metadata()
            .is_ok_and(|meta| meta.len() > MAX_SCAN_FILE_BYTES)
        {
            continue;
        }
        if let Ok(content) = fs::read_to_string(entry.path()) {
            files.push(SourceFile {
                path: rel_str,
                content,
            });
        }
    }
    files
}

fn is_excluded(rel_str: &str, exclude_dirs: &[String]) -> bool {
    exclude_dirs
        .iter()
        .any(|ex| rel_str == ex.as_str() || rel_str.starts_with(&format!("{ex}/")))
}

fn is_impact_surface_ext(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    IMPACT_SCAN_EXTS.iter().any(|ext| lower.ends_with(ext))
}
