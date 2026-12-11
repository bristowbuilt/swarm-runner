//! Read-only discovery of repository verification, formal, and benchmark levers under `.swarm/`.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::adapters::platform::{canonicalize, is_executable_file};
use crate::core::advisor::{
    DiscoveredBenchLever, DiscoveredFormalLever, DiscoveredVerifyLever, RepoLeversSummary,
    extract_formal_lever_summary, extract_skill_description,
};

const MAX_SKILL_BYTES: u64 = 64 * 1024;

/// Discovers symlink-contained `.swarm/verify/*/SKILL.md`, `.swarm/formal/SKILL.md`, and
/// `.swarm/bench/*/SKILL.md` levers inside `repo_root`, capping every `SKILL.md` read to 64 KiB.
pub(crate) fn discover_repo_levers(repo_root: &Path) -> RepoLeversSummary {
    let Ok(canonical_repo) = canonicalize(repo_root) else {
        return RepoLeversSummary::default();
    };
    if !canonical_repo.is_dir() {
        return RepoLeversSummary::default();
    }
    let Some(swarm_dir) = contained_canonical(&canonical_repo, &canonical_repo.join(".swarm"))
    else {
        return RepoLeversSummary::default();
    };
    if !swarm_dir.is_dir() {
        return RepoLeversSummary::default();
    }

    RepoLeversSummary {
        verify_packs: discover_verify_levers(&canonical_repo, &swarm_dir),
        formal: discover_formal_lever(&canonical_repo, &swarm_dir),
        benchmarks: discover_bench_levers(&canonical_repo, &swarm_dir),
        jigs: Vec::new(),
    }
}

fn contained_canonical(canonical_repo: &Path, candidate: &Path) -> Option<PathBuf> {
    let resolved = canonicalize(candidate).ok()?;
    resolved.starts_with(canonical_repo).then_some(resolved)
}

fn read_capped_utf8(canonical_repo: &Path, path: &Path) -> Option<String> {
    let resolved = contained_canonical(canonical_repo, path)?;
    let file = fs::File::open(&resolved).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut buf = Vec::new();
    file.take(MAX_SKILL_BYTES).read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn is_safe_lever_name(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('.') && !name.contains(['/', '\\', '\0']) && name != ".."
}

fn discover_verify_levers(canonical_repo: &Path, swarm_dir: &Path) -> Vec<DiscoveredVerifyLever> {
    let Some(verify_dir) = contained_canonical(canonical_repo, &swarm_dir.join("verify")) else {
        return Vec::new();
    };
    let Ok(rd) = fs::read_dir(&verify_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !is_safe_lever_name(&name) {
            continue;
        }
        let Some(pack_dir) = contained_canonical(canonical_repo, &verify_dir.join(&name)) else {
            continue;
        };
        if !pack_dir.is_dir() {
            continue;
        }
        let Some(skill_md) = read_capped_utf8(canonical_repo, &pack_dir.join("SKILL.md")) else {
            continue;
        };
        let has_ctl = contained_canonical(canonical_repo, &pack_dir.join("ctl"))
            .is_some_and(|p| is_executable_file(&p));
        let description = extract_skill_description(&skill_md);
        let features = discover_feature_docs(canonical_repo, &pack_dir);
        out.push(DiscoveredVerifyLever {
            skill_path: format!(".swarm/verify/{name}/SKILL.md"),
            name,
            has_ctl,
            description,
            features,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn discover_feature_docs(canonical_repo: &Path, pack_dir: &Path) -> Vec<String> {
    let Some(features_dir) = contained_canonical(canonical_repo, &pack_dir.join("features")) else {
        return Vec::new();
    };
    let Ok(rd) = fs::read_dir(&features_dir) else {
        return Vec::new();
    };
    let mut features = Vec::new();
    for entry in rd.flatten() {
        let Ok(fname) = entry.file_name().into_string() else {
            continue;
        };
        let path = features_dir.join(&fname);
        let is_md = path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("md"));
        if is_md && contained_canonical(canonical_repo, &path).is_some_and(|c| c.is_file()) {
            features.push(fname);
        }
    }
    features.sort();
    features
}

fn discover_formal_lever(canonical_repo: &Path, swarm_dir: &Path) -> Option<DiscoveredFormalLever> {
    let formal_dir = contained_canonical(canonical_repo, &swarm_dir.join("formal"))?;
    if !formal_dir.is_dir() {
        return None;
    }
    let skill_md = read_capped_utf8(canonical_repo, &formal_dir.join("SKILL.md"))?;
    let (sync_commit, invariants) = extract_formal_lever_summary(&skill_md);

    let mut spec_files = Vec::new();
    let mut cfg_files = Vec::new();
    if let Ok(rd) = fs::read_dir(&formal_dir) {
        for entry in rd.flatten() {
            let Ok(fname) = entry.file_name().into_string() else {
                continue;
            };
            let path = formal_dir.join(&fname);
            let Some(resolved) = contained_canonical(canonical_repo, &path) else {
                continue;
            };
            if !resolved.is_file() {
                continue;
            }
            if let Some(ext) = resolved.extension().and_then(|e| e.to_str()) {
                if ext.eq_ignore_ascii_case("tla") {
                    spec_files.push(fname);
                } else if ext.eq_ignore_ascii_case("cfg") {
                    cfg_files.push(fname);
                }
            }
        }
    }
    spec_files.sort();
    cfg_files.sort();

    Some(DiscoveredFormalLever {
        skill_path: ".swarm/formal/SKILL.md".to_owned(),
        sync_commit,
        spec_files,
        cfg_files,
        invariants,
    })
}

fn discover_bench_levers(canonical_repo: &Path, swarm_dir: &Path) -> Vec<DiscoveredBenchLever> {
    let Some(bench_dir) = contained_canonical(canonical_repo, &swarm_dir.join("bench")) else {
        return Vec::new();
    };
    let Ok(rd) = fs::read_dir(&bench_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !is_safe_lever_name(&name) {
            continue;
        }
        let Some(item_dir) = contained_canonical(canonical_repo, &bench_dir.join(&name)) else {
            continue;
        };
        if !item_dir.is_dir() {
            continue;
        }
        let Some(skill_md) = read_capped_utf8(canonical_repo, &item_dir.join("SKILL.md")) else {
            continue;
        };
        let has_bench = contained_canonical(canonical_repo, &item_dir.join("bench"))
            .is_some_and(|p| is_executable_file(&p));
        let description = extract_skill_description(&skill_md);
        out.push(DiscoveredBenchLever {
            skill_path: format!(".swarm/bench/{name}/SKILL.md"),
            name,
            has_bench,
            description,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "unit tests assert filesystem lever discovery directly"
)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[cfg(unix)]
    fn make_executable(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(path).expect("metadata").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).expect("chmod");
    }

    #[cfg(not(unix))]
    fn make_executable(_path: &Path) {}

    #[test]
    fn discovers_verify_formal_and_bench_levers_sorted_and_capped() {
        let tmp = TempDir::new().expect("tempdir");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).expect("mkdir repo");
        assert!(discover_repo_levers(&repo).is_empty());

        // Verify pack with executable ctl and features
        let web_dir = repo.join(".swarm/verify/web");
        fs::create_dir_all(web_dir.join("features")).expect("mkdir verify");
        fs::write(
            web_dir.join("SKILL.md"),
            "---\ndescription: \"Drives the hub UI.\"\n---\n# Web Pack\n",
        )
        .expect("write verify SKILL.md");
        fs::write(web_dir.join("ctl"), "#!/bin/sh\nexit 0\n").expect("write ctl");
        make_executable(&web_dir.join("ctl"));
        fs::write(web_dir.join("features/z_settings.md"), "# Settings\n").expect("write feat");
        fs::write(web_dir.join("features/a_board.md"), "# Board\n").expect("write feat");
        fs::write(web_dir.join("features/ignore.txt"), "ignored").expect("write txt");

        // Formal pack
        let formal_dir = repo.join(".swarm/formal");
        fs::create_dir_all(&formal_dir).expect("mkdir formal");
        fs::write(
            formal_dir.join("SKILL.md"),
            "# Formal Model\n- Sync commit: `deadbeef12`\n\n## Invariants\n\
             | Invariant | Promise |\n| --- | --- |\n| `Safety` | No double merge |\n",
        )
        .expect("write formal SKILL.md");
        fs::write(formal_dir.join("B.tla"), "---- MODULE B ----\n====\n").expect("tla");
        fs::write(formal_dir.join("A.tla"), "---- MODULE A ----\n====\n").expect("tla");
        fs::write(formal_dir.join("A.cfg"), "SPECIFICATION Spec\n").expect("cfg");

        // Benchmark pack with >64 KiB SKILL.md to verify bounded read
        let bench_dir = repo.join(".swarm/bench/parser");
        fs::create_dir_all(&bench_dir).expect("mkdir bench");
        let mut oversized = String::from("# Parser Bench\n\nMeasures log parser throughput.\n\n");
        oversized.push_str(&"x".repeat(96 * 1024));
        fs::write(bench_dir.join("SKILL.md"), oversized).expect("write bench SKILL.md");
        fs::write(bench_dir.join("bench"), "#!/bin/sh\nexit 0\n").expect("write bench");
        make_executable(&bench_dir.join("bench"));

        let summary = discover_repo_levers(&repo);
        assert_eq!(summary.verify_packs.len(), 1);
        let vp = &summary.verify_packs[0];
        assert_eq!(vp.name, "web");
        assert_eq!(vp.skill_path, ".swarm/verify/web/SKILL.md");
        assert!(vp.has_ctl);
        assert_eq!(vp.description.as_deref(), Some("Drives the hub UI."));
        assert_eq!(vp.features, vec!["a_board.md", "z_settings.md"]);

        let formal = summary.formal.as_ref().expect("formal lever");
        assert_eq!(formal.skill_path, ".swarm/formal/SKILL.md");
        assert_eq!(formal.sync_commit.as_deref(), Some("deadbeef12"));
        assert_eq!(formal.spec_files, vec!["A.tla", "B.tla"]);
        assert_eq!(formal.cfg_files, vec!["A.cfg"]);
        assert_eq!(formal.invariants, vec!["Safety: No double merge"]);

        assert_eq!(summary.benchmarks.len(), 1);
        let bench = &summary.benchmarks[0];
        assert_eq!(bench.name, "parser");
        assert_eq!(bench.skill_path, ".swarm/bench/parser/SKILL.md");
        assert!(bench.has_bench);
        assert_eq!(
            bench.description.as_deref(),
            Some("Measures log parser throughput.")
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinks_escaping_repo_root() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().expect("tempdir");
        let outside = tmp.path().join("outside");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&outside).expect("mkdir outside");
        fs::create_dir_all(repo.join(".swarm/verify/good/features")).expect("mkdir good");
        fs::create_dir_all(repo.join(".swarm/bench/escape_file")).expect("mkdir bench");
        fs::create_dir_all(repo.join(".swarm/formal")).expect("mkdir formal");

        // Secret files outside the repo
        fs::write(outside.join("SKILL.md"), "SECRET OUTSIDE SKILL\n").expect("write outside");
        fs::write(outside.join("secret.md"), "# Secret\n").expect("write secret feat");
        fs::write(outside.join("ctl"), "#!/bin/sh\nexit 0\n").expect("write outside ctl");
        make_executable(&outside.join("ctl"));
        fs::write(
            outside.join("Escape.tla"),
            "---- MODULE Escape ----\n====\n",
        )
        .expect("tla");

        // 1. Whole verify pack directory is a symlink outside repo
        symlink(&outside, repo.join(".swarm/verify/escaped_pack")).expect("symlink pack");

        // 2. Good verify pack with escaped ctl and escaped feature doc
        fs::write(
            repo.join(".swarm/verify/good/SKILL.md"),
            "# Good\n\nSafe inside repo.\n",
        )
        .expect("write good skill");
        symlink(outside.join("ctl"), repo.join(".swarm/verify/good/ctl")).expect("symlink ctl");
        symlink(
            outside.join("secret.md"),
            repo.join(".swarm/verify/good/features/secret.md"),
        )
        .expect("symlink feat");
        fs::write(repo.join(".swarm/verify/good/features/ok.md"), "# OK\n").expect("write ok");

        // 3. Bench SKILL.md symlinked outside repo
        symlink(
            outside.join("SKILL.md"),
            repo.join(".swarm/bench/escape_file/SKILL.md"),
        )
        .expect("symlink bench skill");

        // 4. Formal SKILL.md safe, but .tla symlinked outside repo
        fs::write(
            repo.join(".swarm/formal/SKILL.md"),
            "# Formal\n- Sync commit: `1234567`\n",
        )
        .expect("write formal skill");
        symlink(
            outside.join("Escape.tla"),
            repo.join(".swarm/formal/Escape.tla"),
        )
        .expect("symlink tla");

        let summary = discover_repo_levers(&repo);
        assert_eq!(summary.verify_packs.len(), 1);
        assert_eq!(summary.verify_packs[0].name, "good");
        assert!(
            !summary.verify_packs[0].has_ctl,
            "escaped ctl symlink must be rejected"
        );
        assert_eq!(
            summary.verify_packs[0].features,
            vec!["ok.md"],
            "escaped feature symlink must be excluded"
        );
        assert!(
            summary.benchmarks.is_empty(),
            "escaped bench SKILL.md symlink must be rejected"
        );
        let formal = summary.formal.as_ref().expect("formal");
        assert!(
            formal.spec_files.is_empty(),
            "escaped .tla symlink must be excluded"
        );
    }
}
