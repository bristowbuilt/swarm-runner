use std::fs;
use std::path::Path;
use std::process::Command;

use ignore::WalkBuilder;
use serde::{Deserialize, Serialize};

use crate::adapters::config::ProjectConfig;
use crate::adapters::git;
use crate::adapters::packs_loader::PacksLoader;
use crate::core::check_mode::CheckMode;
use crate::core::checks::{
    BlastRadiusFootprint, SourceFile, StaticFinding, check_blast_radius_ratchet,
    check_contract_fixtures, check_dead_exports, check_intra_layer_modules, check_layer_boundaries,
    check_manifest_purity, compute_modules_touched, compute_new_module_edges,
    scan_ratchet_and_deferrals, verify_owned_paths,
};
use crate::core::pdd::{PddSpec, verify_locked_spec_unchanged};

#[path = "jigs_exec.rs"]
mod jigs_exec;
pub(crate) use jigs_exec::{CHECK_TIMED_OUT_EXIT, check_timeout, run_shell_within_limit};

/// Wurkshop-compatible 3-way exit semantics:
/// `Pass` (0), `CodeFailure` (1 — agent fixes), `MissingTool` (2 — escalate to owner).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Pass,
    CodeFailure,
    MissingTool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JigStepReport {
    pub name: String,
    pub status: CheckStatus,
    pub exit_code: i32,
    pub output: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckSuiteReport {
    pub status: CheckStatus,
    #[serde(default)]
    pub mode: CheckMode,
    pub static_findings: Vec<StaticFinding>,
    pub locked_spec_violations: Vec<String>,
    pub jig_steps: Vec<JigStepReport>,
    #[serde(default)]
    pub blast_radius: BlastRadiusFootprint,
}

/// Authoritative worker ownership fence enforced during static checks.
#[derive(Debug, Clone, Copy, Default)]
pub struct OwnershipFence<'a> {
    pub owned_paths: &'a [String],
    /// Stored per-worker base revision used for `owned_paths` enforcement so caller-supplied
    /// `base_sha` values (e.g. `"HEAD"` or invalid refs) cannot weaken or bypass the fence.
    pub base_sha: Option<&'a str>,
}

/// Runs fast native Rust checks (suppression ratchet, anti-deferral, layer DAG, intra-layer
/// modularity, manifest purity, diff-scoped blast-radius/dead-export/contract checks, locked PDD
/// specs) PLUS configured executable jigs (`--base <sha>` when supplied) and optional external
/// oracle checks.
pub fn run_check_suite(
    target: &Path,
    config: &ProjectConfig,
    packs: &PacksLoader,
    base_sha: Option<&str>,
    locked_specs: &[PddSpec],
    run_jigs: bool,
) -> CheckSuiteReport {
    run_check_suite_with_fence_and_mode(
        target,
        config,
        packs,
        base_sha,
        locked_specs,
        run_jigs,
        OwnershipFence::default(),
        CheckMode::Full,
    )
}

/// Same as [`run_check_suite`], accepting an explicit [`CheckMode`] (`Fast` or `Full`).
pub fn run_check_suite_with_mode(
    target: &Path,
    config: &ProjectConfig,
    packs: &PacksLoader,
    base_sha: Option<&str>,
    locked_specs: &[PddSpec],
    run_jigs: bool,
    mode: CheckMode,
) -> CheckSuiteReport {
    run_check_suite_with_fence_and_mode(
        target,
        config,
        packs,
        base_sha,
        locked_specs,
        run_jigs,
        OwnershipFence::default(),
        mode,
    )
}

/// Same as [`run_check_suite`], enforcing an explicit [`OwnershipFence`] whose authoritative
/// `base_sha` cannot be overridden by a caller-supplied `base_sha`.
pub fn run_check_suite_with_fence(
    target: &Path,
    config: &ProjectConfig,
    packs: &PacksLoader,
    base_sha: Option<&str>,
    locked_specs: &[PddSpec],
    run_jigs: bool,
    fence: OwnershipFence<'_>,
) -> CheckSuiteReport {
    run_check_suite_with_fence_and_mode(
        target,
        config,
        packs,
        base_sha,
        locked_specs,
        run_jigs,
        fence,
        CheckMode::Full,
    )
}

#[allow(clippy::too_many_arguments, reason = "explicit check suite parameters")]
pub fn run_check_suite_with_fence_and_mode(
    target: &Path,
    config: &ProjectConfig,
    packs: &PacksLoader,
    base_sha: Option<&str>,
    locked_specs: &[PddSpec],
    run_jigs: bool,
    fence: OwnershipFence<'_>,
    mode: CheckMode,
) -> CheckSuiteReport {
    let source_files = collect_source_files(target, &config.ratchet.exclude_dirs);
    let manifest_files = collect_manifest_files(target, &config.ratchet.exclude_dirs);

    let mut static_findings = scan_ratchet_and_deferrals(
        &source_files,
        config.project.posture,
        config.ratchet.baseline_suppressions,
    );
    static_findings.extend(check_layer_boundaries(&config.boundaries, &source_files));
    static_findings.extend(check_intra_layer_modules(&config.boundaries, &source_files));
    static_findings.extend(check_manifest_purity(&config.boundaries, &manifest_files));

    let mut jig_steps = Vec::new();

    let blast_radius = run_diff_and_ownership_checks(
        target,
        config,
        base_sha,
        fence,
        &source_files,
        &mut static_findings,
        &mut jig_steps,
    );

    let mut locked_spec_violations = Vec::new();
    for spec in locked_specs {
        if let Some(lock_commit) = &spec.locked_commit {
            if let Ok(changed) = git::changed_files_since(target, lock_commit) {
                if let Err(err) = verify_locked_spec_unchanged(&spec.locked_paths, &changed) {
                    locked_spec_violations.push(err.to_string());
                }
            }
        }
    }

    if run_jigs {
        jig_steps.extend(jigs_exec::run_configured_jigs(
            target, config, packs, base_sha, mode,
        ));
    }

    let status = if jig_steps
        .iter()
        .any(|s| s.status == CheckStatus::MissingTool)
    {
        CheckStatus::MissingTool
    } else if !static_findings.is_empty()
        || !locked_spec_violations.is_empty()
        || jig_steps
            .iter()
            .any(|s| s.status == CheckStatus::CodeFailure)
    {
        CheckStatus::CodeFailure
    } else {
        CheckStatus::Pass
    };

    CheckSuiteReport {
        status,
        mode,
        static_findings,
        locked_spec_violations,
        jig_steps,
        blast_radius,
    }
}

fn run_diff_and_ownership_checks(
    target: &Path,
    config: &ProjectConfig,
    base_sha: Option<&str>,
    fence: OwnershipFence<'_>,
    source_files: &[SourceFile],
    static_findings: &mut Vec<StaticFinding>,
    jig_steps: &mut Vec<JigStepReport>,
) -> BlastRadiusFootprint {
    let mut blast_radius = BlastRadiusFootprint::default();
    let mut diff_changed: Option<Vec<String>> = None;

    if let Some(sha) = base_sha {
        match git::changed_files_since(target, sha) {
            Ok(changed_files) => {
                blast_radius.files_changed = changed_files.len();
                blast_radius.modules_touched =
                    compute_modules_touched(&config.boundaries, &changed_files);
                apply_diff_scoped_checks(
                    target,
                    config,
                    sha,
                    &changed_files,
                    source_files,
                    static_findings,
                    &mut blast_radius,
                );
                diff_changed = Some(changed_files);
            }
            Err(err) => {
                jig_steps.push(JigStepReport {
                    name: "git-base".to_owned(),
                    status: CheckStatus::MissingTool,
                    exit_code: 2,
                    output: err.to_string(),
                });
            }
        }
    }

    if !fence.owned_paths.is_empty() {
        let owner_res = if let Some(owner_sha) = fence.base_sha {
            if base_sha == Some(owner_sha) {
                if let Some(cached) = diff_changed.as_ref() {
                    Ok(cached.clone())
                } else {
                    git::changed_files_since(target, owner_sha)
                }
            } else {
                git::changed_files_since(target, owner_sha)
            }
        } else {
            git::working_tree_changed_files(target)
        };

        match owner_res {
            Ok(owner_changed) => {
                if diff_changed.is_none() {
                    blast_radius.files_changed = owner_changed.len();
                    blast_radius.modules_touched =
                        compute_modules_touched(&config.boundaries, &owner_changed);
                }
                let ownership_findings = verify_owned_paths(fence.owned_paths, &owner_changed);
                blast_radius.ownership_violations =
                    ownership_findings.iter().map(|f| f.path.clone()).collect();
                static_findings.extend(ownership_findings);
            }
            Err(err) => {
                if !jig_steps.iter().any(|s| s.name == "git-base") {
                    jig_steps.push(JigStepReport {
                        name: "git-base".to_owned(),
                        status: CheckStatus::MissingTool,
                        exit_code: 2,
                        output: err.to_string(),
                    });
                }
            }
        }
    }

    blast_radius
}

fn apply_diff_scoped_checks(
    target: &Path,
    config: &ProjectConfig,
    sha: &str,
    changed_files: &[String],
    source_files: &[SourceFile],
    static_findings: &mut Vec<StaticFinding>,
    blast_radius: &mut BlastRadiusFootprint,
) {
    let before_files = collect_before_files(target, sha, changed_files);
    let after_files = collect_after_files(target, changed_files);

    blast_radius.new_module_edges = compute_new_module_edges(
        &config.boundaries,
        &before_files,
        &after_files,
        source_files,
    );

    let (ratchet_findings, growths) = check_blast_radius_ratchet(
        &config.blast_radius,
        &before_files,
        &after_files,
        changed_files,
    );
    blast_radius.oversized_files_grown = growths;
    static_findings.extend(ratchet_findings);

    let (dead_findings, new_pub_symbols, unwired_new_exports) =
        check_dead_exports(&before_files, &after_files, changed_files, source_files);
    blast_radius.new_pub_symbols = new_pub_symbols;
    blast_radius.unwired_new_exports = unwired_new_exports;
    static_findings.extend(dead_findings);

    if !config.contracts.is_empty() {
        let all_files =
            collect_files_with_contract_fixtures(target, source_files, &config.contracts);
        static_findings.extend(check_contract_fixtures(
            &config.contracts,
            &config.boundaries,
            changed_files,
            &all_files,
        ));
    }
}

fn collect_before_files(
    target: &Path,
    base_sha: &str,
    changed_files: &[String],
) -> Vec<SourceFile> {
    let mut out = Vec::new();
    for rel in changed_files {
        if let Some(content) = git::read_file_at_rev(target, base_sha, rel) {
            out.push(SourceFile {
                path: rel.clone(),
                content,
            });
        }
    }
    out
}

fn collect_after_files(target: &Path, changed_files: &[String]) -> Vec<SourceFile> {
    let mut out = Vec::new();
    for rel in changed_files {
        let full = target.join(rel);
        if full.is_file() {
            if let Ok(content) = fs::read_to_string(&full) {
                out.push(SourceFile {
                    path: rel.clone(),
                    content,
                });
            }
        }
    }
    out
}

fn collect_files_with_contract_fixtures(
    target: &Path,
    source_files: &[SourceFile],
    contracts: &[crate::core::checks::ContractSpec],
) -> Vec<SourceFile> {
    let mut all = source_files.to_vec();
    for contract in contracts {
        let rel = contract
            .shared_fixture
            .trim()
            .replace('\\', "/")
            .trim_start_matches("./")
            .to_owned();
        if rel.is_empty() || rel.contains("..") || all.iter().any(|f| f.path == rel) {
            continue;
        }
        let full = target.join(&rel);
        if full.is_file() {
            let content = fs::read_to_string(&full).unwrap_or_default();
            all.push(SourceFile { path: rel, content });
        }
    }
    all
}

fn collect_manifest_files(target: &Path, exclude_dirs: &[String]) -> Vec<SourceFile> {
    let mut manifests = Vec::new();
    let walker = WalkBuilder::new(target)
        .hidden(false)
        .git_ignore(true)
        .git_global(false)
        .build();

    for entry in walker.flatten() {
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(target) else {
            continue;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if exclude_dirs
            .iter()
            .any(|ex| rel_str == *ex || rel_str.starts_with(&format!("{ex}/")))
        {
            continue;
        }
        let is_manifest = rel_str == "Cargo.toml"
            || rel_str.ends_with("/Cargo.toml")
            || rel_str == "package.json"
            || rel_str.ends_with("/package.json");
        if !is_manifest {
            continue;
        }
        if let Ok(content) = fs::read_to_string(entry.path()) {
            manifests.push(SourceFile {
                path: rel_str,
                content,
            });
        }
    }
    manifests
}

/// `.gitignore`-aware fast file collector using `ignore` (from ripgrep).
pub fn collect_source_files(target: &Path, exclude_dirs: &[String]) -> Vec<SourceFile> {
    let mut files = Vec::new();
    let walker = WalkBuilder::new(target)
        .hidden(false)
        .git_ignore(true)
        .git_global(false)
        .build();

    for entry in walker.flatten() {
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(target) else {
            continue;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if exclude_dirs
            .iter()
            .any(|ex| rel_str == *ex || rel_str.starts_with(&format!("{ex}/")))
        {
            continue;
        }
        if !is_checked_source_ext(&rel_str) {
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

fn is_checked_source_ext(path: &str) -> bool {
    const EXTS: &[&str] = &[".rs", ".ts", ".tsx", ".js", ".jsx", ".py", ".go", ".swift"];
    EXTS.iter().any(|ext| path.ends_with(ext))
}

/// Checks presence of required toolchain & PDD binaries (`doctor`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCheck {
    pub tool: String,
    pub available: bool,
    pub required_for: String,
}

pub fn run_doctor_checks(config: &ProjectConfig) -> Vec<ToolCheck> {
    let mut checks = vec![
        probe_tool("git", "worktrees & locked-spec diff guard"),
        probe_tool("cargo", "rust jig"),
        probe_tool("cargo-clippy", "rust jig lints"),
        probe_tool("rustfmt", "rust jig formatting"),
        probe_tool("claude", "Claude Code reviewer driver (opus)"),
        ToolCheck {
            tool: "antigravity-acp".to_owned(),
            available: crate::adapters::drivers::acp::discover_antigravity_acp_command().is_some(),
            required_for: "Antigravity ACP default driver (neon)".to_owned(),
        },
        ToolCheck {
            tool: "antigravity-auth".to_owned(),
            available: crate::adapters::drivers::acp::antigravity_auth_ready(),
            required_for:
                "isolated ~/.swarm-runner/antigravity credentials (`swarm-runner auth antigravity`)"
                    .to_owned(),
        },
        probe_tool("python3", "python jig / optional cqswarm oracle"),
    ];
    if config.project.mutation_testing {
        checks.push(probe_tool(
            "cargo-mutants",
            "opt-in Layer 3 mutation testing (Rust)",
        ));
    }
    if config.project.jigs.iter().any(|j| j == "typescript") {
        checks.push(probe_tool("node", "typescript jig & Playwright Visual QA"));
    }
    checks
}

fn probe_tool(tool: &str, required_for: &str) -> ToolCheck {
    let available = Command::new("sh")
        .arg("-c")
        .arg(format!("command -v {tool} >/dev/null 2>&1"))
        .status()
        .is_ok_and(|s| s.success());
    ToolCheck {
        tool: tool.to_owned(),
        available,
        required_for: required_for.to_owned(),
    }
}
