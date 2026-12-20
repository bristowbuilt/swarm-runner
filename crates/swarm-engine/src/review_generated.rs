//! Generated and vendored file classification for reviewer packets.
//!
//! Files matched here are named in the reviewer manifest as "generated, not reviewed line by
//! line" with their change counts, excluded from diff pasting, and never counted against
//! reviewer coverage.

use std::collections::BTreeSet;
use std::path::Path;

use swarm_core::paths::{matches_owned_path, normalize_repo_path};

/// Diff byte threshold above which a `.json` data/OpenAPI blob is summarized in the manifest
/// instead of being split across multiple diff batches.
pub(crate) const OVERSIZED_JSON_BLOB_BYTES: usize = 256 * 1024;

/// Lockfiles excluded from line-by-line diff pasting (named in the manifest instead).
const LOCKFILE_BASENAMES: &[&str] = &[
    "Cargo.lock",
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
    "poetry.lock",
    "uv.lock",
    "Pipfile.lock",
    "Gemfile.lock",
    "composer.lock",
    "go.sum",
    "Podfile.lock",
    "Package.resolved",
    "flake.lock",
    "mix.lock",
    "pubspec.lock",
];

/// Built-in glob patterns for generated / vendored files (matched via `matches_owned_path`).
const GENERATED_PATTERNS: &[&str] = &[
    ".sqlx/**",
    "**/.sqlx/**",
    "*.snap",
    "**/*.snap",
    "*.snap.new",
    "**/*.snap.new",
    "__snapshots__/**",
    "**/__snapshots__/**",
    "Generated/**",
    "**/Generated/**",
    "*.min.js",
    "**/*.min.js",
    "*.min.css",
    "**/*.min.css",
    "*.min.mjs",
    "**/*.min.mjs",
    "*.bundle.js",
    "**/*.bundle.js",
    "*.js.map",
    "**/*.js.map",
    "*.css.map",
    "**/*.css.map",
    "*.pb.go",
    "**/*.pb.go",
    "*.pb.rs",
    "**/*.pb.rs",
    "*.pb.ts",
    "**/*.pb.ts",
    "*.generated.*",
    "**/*.generated.*",
    "*.g.dart",
    "**/*.g.dart",
    "*.freezed.dart",
    "**/*.freezed.dart",
    "vendor/**",
    "third_party/**",
    "node_modules/**",
    "dist/**",
];

/// Classifies `path` as generated/vendored (returning the reason) or hand-written (`None`).
/// Config files that govern the run (`.gitattributes`, `.swarm.toml`, and `.swarm/**`) are
/// always treated as hand-written so changes to them are always reviewed.
pub(crate) fn classify_generated(
    path: &str,
    linguist_generated: &BTreeSet<String>,
    extra_patterns: &[String],
) -> Option<String> {
    let norm = normalize_repo_path(path).unwrap_or_else(|| path.to_owned());
    if is_always_hand_written(&norm) {
        return None;
    }
    let basename = norm.rsplit('/').next().unwrap_or(&norm);
    if linguist_generated.contains(path) || linguist_generated.contains(&norm) {
        return Some("linguist-generated".to_owned());
    }
    if LOCKFILE_BASENAMES.contains(&basename) {
        return Some("lockfile".to_owned());
    }
    for pat in GENERATED_PATTERNS {
        if matches_owned_path(&norm, pat) {
            return Some(format!("pattern `{pat}`"));
        }
    }
    for pat in extra_patterns {
        let trimmed = pat.trim();
        if !trimmed.is_empty() && matches_owned_path(&norm, trimmed) {
            return Some(format!("config pattern `{trimmed}`"));
        }
    }
    None
}

fn is_always_hand_written(norm: &str) -> bool {
    let basename = norm.rsplit('/').next().unwrap_or(norm);
    basename.eq_ignore_ascii_case(".gitattributes")
        || basename.eq_ignore_ascii_case(".swarm.toml")
        || norm == ".swarm"
        || norm.starts_with(".swarm/")
}

fn has_json_extension(norm: &str) -> bool {
    let basename = norm.rsplit('/').next().unwrap_or(norm);
    Path::new(basename)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
}

/// Classifies an oversized `.json` data/OpenAPI blob (`diff_bytes > OVERSIZED_JSON_BLOB_BYTES`)
/// so it is summarized in the manifest instead of exploding into multi-batch diffs.
/// Never collapses `.swarm/**` or any non-`.json` source file regardless of size.
pub(crate) fn classify_oversized_json_blob(path: &str, diff_bytes: usize) -> Option<String> {
    if diff_bytes <= OVERSIZED_JSON_BLOB_BYTES {
        return None;
    }
    let norm = normalize_repo_path(path).unwrap_or_else(|| path.to_owned());
    if is_always_hand_written(&norm) || !has_json_extension(&norm) {
        return None;
    }
    Some(format!(
        "oversized JSON data blob ({diff_bytes} B > {OVERSIZED_JSON_BLOB_BYTES} B)"
    ))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::classify_generated;

    #[test]
    fn classifies_generated_directories_and_keeps_project_pbxproj_hand_written() {
        let linguist = BTreeSet::new();
        assert_eq!(
            classify_generated("Generated/Types.swift", &linguist, &[]).as_deref(),
            Some("pattern `Generated/**`")
        );
        assert_eq!(
            classify_generated(
                "ios/Sources/VortaClient/Generated/Types.swift",
                &linguist,
                &[]
            )
            .as_deref(),
            Some("pattern `**/Generated/**`")
        );
        assert_eq!(
            classify_generated(
                "ios/Sources/VortaClient/Generated/Nested/Client.swift",
                &linguist,
                &[]
            )
            .as_deref(),
            Some("pattern `**/Generated/**`")
        );
        assert_eq!(
            classify_generated("ios/Vorta.xcodeproj/project.pbxproj", &linguist, &[]),
            None
        );
        assert_eq!(
            classify_generated(
                "ios/Sources/VortaClient/GeneratedHelper.swift",
                &linguist,
                &[]
            ),
            None
        );
    }
}
