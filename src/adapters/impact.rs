//! Adapter entry point for filesystem-backed impact scanning.

use std::borrow::Cow;
use std::fs;
use std::io::Read;
use std::path::Path;
use std::sync::{Mutex, PoisonError};

use ignore::{
    DirEntry, Error as IgnoreError, ParallelVisitor, ParallelVisitorBuilder, WalkBuilder, WalkState,
};

use crate::adapters::config::ProjectConfig;
use crate::core::impact::{ImpactHit, ImpactMatcher, ImpactReport, ImpactScratch};

const MAX_SCAN_FILE_BYTES: u64 = 2 * 1024 * 1024;
const INITIAL_READ_BUF_CAP: usize = 64 * 1024;
const MAX_RETAINED_READ_BUF_CAP: usize = 512 * 1024;

const IMPACT_SCAN_EXTS: &[&str] = &[
    ".rs", ".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".py", ".go", ".swift", ".html", ".htm",
    ".toml", ".json",
];

/// Walks repository source & surface files in parallel (respecting `.gitignore` and
/// `config.ratchet.exclude_dirs`) and scans each file through precompiled
/// `crate::core::impact::ImpactMatcher`, producing deterministically ordered `ImpactReport` output.
pub fn run_impact_scan(
    target: &Path,
    config: &ProjectConfig,
    targets: &[String],
    max_results: Option<usize>,
) -> ImpactReport {
    if targets.iter().all(|t| t.trim().is_empty()) || !target.is_dir() {
        return ImpactReport::default();
    }

    let matcher = ImpactMatcher::new(&config.boundaries, targets);
    if matcher.is_empty() {
        return ImpactReport::default();
    }

    let normalized_excludes: Vec<String> = config
        .ratchet
        .exclude_dirs
        .iter()
        .map(|ex| ex.trim().replace('\\', "/").trim_matches('/').to_owned())
        .filter(|ex| !ex.is_empty())
        .collect();

    let threads = std::thread::available_parallelism().map_or(4, |n| n.get().min(8));
    let target_root = target.to_path_buf();
    let excludes_for_filter = normalized_excludes.clone();

    let walker = WalkBuilder::new(target)
        .threads(threads)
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
            let rel_str = path_to_rel_cow(rel);
            if is_unconditionally_excluded(&rel_str) {
                return false;
            }
            !is_excluded(&rel_str, &excludes_for_filter)
        })
        .build_parallel();

    let shared_hits: Mutex<Vec<ImpactHit>> = Mutex::new(Vec::new());
    let mut visitor_builder = ImpactVisitorBuilder {
        target_root: target,
        normalized_excludes: &normalized_excludes,
        matcher: &matcher,
        shared_hits: &shared_hits,
    };
    walker.visit(&mut visitor_builder);

    let hits = shared_hits
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    matcher.finalize_report(hits, max_results)
}

struct ImpactVisitorBuilder<'a> {
    target_root: &'a Path,
    normalized_excludes: &'a [String],
    matcher: &'a ImpactMatcher,
    shared_hits: &'a Mutex<Vec<ImpactHit>>,
}

impl<'s> ParallelVisitorBuilder<'s> for ImpactVisitorBuilder<'s> {
    fn build(&mut self) -> Box<dyn ParallelVisitor + 's> {
        Box::new(ImpactVisitor {
            target_root: self.target_root,
            normalized_excludes: self.normalized_excludes,
            matcher: self.matcher,
            shared_hits: self.shared_hits,
            read_buf: String::with_capacity(INITIAL_READ_BUF_CAP),
            scratch: ImpactScratch::default(),
            local_hits: Vec::new(),
        })
    }
}

struct ImpactVisitor<'a> {
    target_root: &'a Path,
    normalized_excludes: &'a [String],
    matcher: &'a ImpactMatcher,
    shared_hits: &'a Mutex<Vec<ImpactHit>>,
    read_buf: String,
    scratch: ImpactScratch,
    local_hits: Vec<ImpactHit>,
}

impl ParallelVisitor for ImpactVisitor<'_> {
    fn visit(&mut self, entry: Result<DirEntry, IgnoreError>) -> WalkState {
        let Ok(entry) = entry else {
            return WalkState::Continue;
        };
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            return WalkState::Continue;
        }
        let Ok(rel) = entry.path().strip_prefix(self.target_root) else {
            return WalkState::Continue;
        };
        let rel_str = path_to_rel_cow(rel);
        if is_unconditionally_excluded(&rel_str)
            || is_excluded(&rel_str, self.normalized_excludes)
            || !is_impact_surface_ext(&rel_str)
        {
            return WalkState::Continue;
        }

        let Ok(mut file) = fs::File::open(entry.path()) else {
            return WalkState::Continue;
        };
        if file
            .metadata()
            .is_ok_and(|meta| meta.len() > MAX_SCAN_FILE_BYTES)
        {
            return WalkState::Continue;
        }

        self.read_buf.clear();
        if file.read_to_string(&mut self.read_buf).is_ok() {
            self.matcher.scan_file_with_scratch(
                &rel_str,
                &self.read_buf,
                &mut self.scratch,
                &mut self.local_hits,
            );
        }
        if self.read_buf.capacity() > MAX_RETAINED_READ_BUF_CAP {
            self.read_buf.clear();
            self.read_buf.shrink_to(INITIAL_READ_BUF_CAP);
        }
        WalkState::Continue
    }
}

impl Drop for ImpactVisitor<'_> {
    fn drop(&mut self) {
        if !self.local_hits.is_empty() {
            let mut guard = self
                .shared_hits
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            guard.append(&mut self.local_hits);
        }
    }
}

fn path_to_rel_cow(rel: &Path) -> Cow<'_, str> {
    let lossy = rel.to_string_lossy();
    if lossy.contains('\\') {
        Cow::Owned(lossy.replace('\\', "/"))
    } else {
        lossy
    }
}

fn is_unconditionally_excluded(rel_str: &str) -> bool {
    rel_str == ".git"
        || rel_str.starts_with(".git/")
        || rel_str == ".swarm"
        || rel_str.starts_with(".swarm/")
}

fn is_excluded(rel_str: &str, exclude_dirs: &[String]) -> bool {
    exclude_dirs.iter().any(|ex| {
        rel_str == ex.as_str()
            || rel_str
                .strip_prefix(ex.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

fn is_impact_surface_ext(path: &str) -> bool {
    let bytes = path.as_bytes();
    IMPACT_SCAN_EXTS.iter().any(|ext| {
        let ext_bytes = ext.as_bytes();
        bytes.len() >= ext_bytes.len()
            && bytes[bytes.len() - ext_bytes.len()..].eq_ignore_ascii_case(ext_bytes)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::checks::SourceFile;
    use crate::core::impact::scan_impact;

    fn reference_sequential_run_impact_scan(
        target: &Path,
        config: &ProjectConfig,
        targets: &[String],
        max_results: Option<usize>,
    ) -> ImpactReport {
        if targets.iter().all(|t| t.trim().is_empty()) || !target.is_dir() {
            return ImpactReport::default();
        }
        let normalized_excludes: Vec<String> = config
            .ratchet
            .exclude_dirs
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
                if is_unconditionally_excluded(&rel_str) {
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
            if is_unconditionally_excluded(&rel_str)
                || is_excluded(&rel_str, &normalized_excludes)
                || !is_impact_surface_ext(&rel_str)
            {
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
        scan_impact(&files, &config.boundaries, targets, max_results)
    }

    fn write_fixture_file(root: &Path, rel: &str, bytes: &[u8]) -> std::io::Result<()> {
        let full = root.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(full, bytes)
    }

    #[test]
    fn parallel_run_impact_scan_matches_sequential_baseline_on_temp_repo() -> std::io::Result<()> {
        let tmp = tempfile::TempDir::new()?;
        let root = tmp.path();

        write_fixture_file(root, "src/core/checks.rs", b"pub struct GateCheck;\n")?;
        write_fixture_file(
            root,
            "src/adapters/runner.rs",
            b"use crate::core::checks::GateCheck;\nfn eval() { match x { GateCheck => evaluate_completion_gate(), _ => {} } }\nlet s = r#\"evaluate_completion_gate\"#;\n",
        )?;
        write_fixture_file(
            root,
            "web/api/index.ts",
            b"export const load = () => fetch('/board');\n",
        )?;
        write_fixture_file(
            root,
            "web/api/sub/view.tsx",
            b"import { load } from \"..\";\nconst msg = \"\xce\xb1\xce\xb2\xce\xb3\";\nexport const V = () => <BoardPanel />;\n",
        )?;
        write_fixture_file(
            root,
            "pkg/engine/sub.py",
            b"# comment evaluate_completion_gate\nfrom . import helper\nfrom pkg.engine.scorer import score\n",
        )?;
        write_fixture_file(
            root,
            "target/ignored.rs",
            b"use crate::core::checks::GateCheck;\n",
        )?;
        // Invalid UTF-8 bytes in a `.rs` file must be cleanly skipped without error.
        write_fixture_file(
            root,
            "src/adapters/invalid_utf8.rs",
            b"\xff\xfe evaluate_completion_gate \x80\n",
        )?;
        // Oversized (> 2 MiB) file must be skipped identically to sequential baseline.
        let oversized = vec![b'a'; 2 * 1024 * 1024 + 64];
        write_fixture_file(root, "src/adapters/huge.rs", &oversized)?;

        let config = ProjectConfig::default();
        let targets: Vec<String> = [
            "src/core/checks.rs",
            "web/api/index.ts",
            "pkg.engine.scorer",
            "evaluate_completion_gate",
            "BoardPanel",
            "engine",
            "αβγ",
            "/board",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();

        for cap in [None, Some(3)] {
            let expected = reference_sequential_run_impact_scan(root, &config, &targets, cap);
            let expected_json = serde_json::to_string(&expected).ok();
            assert!(expected_json.is_some());

            for _ in 0..4 {
                let actual = run_impact_scan(root, &config, &targets, cap);
                assert_eq!(actual, expected, "parallel mismatch for cap={cap:?}");
                assert_eq!(
                    serde_json::to_string(&actual).ok(),
                    expected_json,
                    "parallel JSON mismatch for cap={cap:?}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn parallel_run_impact_scan_matches_sequential_baseline_on_repo_checkout() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let config = ProjectConfig::default();
        let targets: Vec<String> = [
            "src/core/verification/mod.rs",
            "src/adapters/broker_gates.rs",
            "/board",
            "evaluate_completion_gate",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();

        for cap in [None, Some(15)] {
            let expected = reference_sequential_run_impact_scan(repo_root, &config, &targets, cap);
            let actual_first = run_impact_scan(repo_root, &config, &targets, cap);
            let actual_second = run_impact_scan(repo_root, &config, &targets, cap);

            assert_eq!(actual_first, expected, "repo checkout parity mismatch");
            assert_eq!(
                actual_second, expected,
                "repo checkout determinism mismatch"
            );
            assert_eq!(
                serde_json::to_string(&actual_first).ok(),
                serde_json::to_string(&expected).ok()
            );
            assert_ne!(actual_first.hits.len(), 0);
        }
    }

    #[test]
    fn impact_scan_unconditionally_excludes_swarm_without_gitignore_or_config()
    -> std::io::Result<()> {
        let tmp = tempfile::TempDir::new()?;
        let root = tmp.path();

        write_fixture_file(root, ".gitignore", b"target/\n")?;
        write_fixture_file(
            root,
            "src/lib.rs",
            b"pub fn vorta_target_fn() -> u32 { 1 }\n",
        )?;
        write_fixture_file(
            root,
            "src/caller.rs",
            b"pub fn run() -> u32 { vorta_target_fn() }\n",
        )?;
        write_fixture_file(
            root,
            ".swarm/runs/run-1/worktrees/spec-author/src/lib.rs",
            b"pub fn stub() { let _ = vorta_target_fn(); todo!() }\n",
        )?;
        write_fixture_file(
            root,
            ".swarm_extra/caller.rs",
            b"pub fn sibling() -> u32 { vorta_target_fn() }\n",
        )?;

        let mut config = ProjectConfig::default();
        config.ratchet.exclude_dirs = vec!["target".to_owned()];
        let targets = vec!["vorta_target_fn".to_owned()];

        let parallel = run_impact_scan(root, &config, &targets, None);
        let sequential = reference_sequential_run_impact_scan(root, &config, &targets, None);
        assert_eq!(parallel, sequential);
        assert!(parallel.hits.iter().any(|h| h.path == "src/caller.rs"));
        assert!(
            parallel
                .hits
                .iter()
                .any(|h| h.path == ".swarm_extra/caller.rs")
        );
        assert!(
            !parallel
                .hits
                .iter()
                .any(|h| h.path == ".swarm" || h.path.starts_with(".swarm/")),
            "unexpected .swarm hit: {:?}",
            parallel.hits
        );
        Ok(())
    }
}
