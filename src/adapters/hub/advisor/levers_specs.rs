//! Symlink-contained `.swarm/specs/*.md` discovery and greenfield empty-repo detection.

use std::fs;
use std::path::Path;

use crate::core::advisor::DiscoveredSpecLever;

pub(super) fn discover_spec_levers(
    canonical_repo: &Path,
    swarm_dir: &Path,
) -> Vec<DiscoveredSpecLever> {
    let Some(specs_dir) = super::contained_canonical(canonical_repo, &swarm_dir.join("specs"))
    else {
        return Vec::new();
    };
    let Ok(rd) = fs::read_dir(&specs_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let Ok(fname) = entry.file_name().into_string() else {
            continue;
        };
        if !super::is_safe_lever_name(&fname) {
            continue;
        }
        let path = specs_dir.join(&fname);
        if !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
        {
            continue;
        }
        let Some(raw) = super::read_capped_utf8(canonical_repo, &path) else {
            continue;
        };
        let slug = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&fname)
            .to_owned();
        let title = raw
            .lines()
            .map(str::trim)
            .find_map(|l| l.strip_prefix("# ").map(str::trim))
            .filter(|t| !t.is_empty())
            .map_or_else(|| slug.clone(), ToOwned::to_owned);
        out.push(DiscoveredSpecLever {
            slug,
            path: format!(".swarm/specs/{fname}"),
            title,
        });
    }
    out.sort_by(|a, b| a.slug.cmp(&b.slug));
    out
}

pub(in crate::adapters::hub) fn detect_is_greenfield_empty(canonical_repo: &Path) -> bool {
    let Ok(rd) = fs::read_dir(canonical_repo) else {
        return false;
    };
    for entry in rd.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            return false;
        };
        if name.starts_with('.') {
            continue;
        }
        let upper = name.to_ascii_uppercase();
        let is_doc_placeholder = upper == "README"
            || upper.starts_with("README.")
            || upper == "LICENSE"
            || upper.starts_with("LICENSE.")
            || upper == "COPYING";
        if !is_doc_placeholder {
            return false;
        }
    }
    true
}
