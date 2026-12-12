use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use ignore::WalkBuilder;
use serde::{Deserialize, Serialize};

use crate::adapters::config::ProjectConfig;
use crate::adapters::git;
use crate::adapters::packs_loader::PacksLoader;
use crate::adapters::platform::find_executable_in_path;
use crate::adapters::providers::{evaluate_provider_preflight, run_spawn_preflight};
use crate::core::check_cache::should_short_circuit_jigs;
pub use crate::core::check_mode::{CheckMode, JigSpec, select_jigs_for_diff};
use crate::core::checks::{
    BlastRadiusFootprint, SourceFile, StaticFinding, check_blast_radius_ratchet,
    check_contract_fixtures, check_dead_exports, check_intra_layer_modules, check_layer_boundaries,
    check_manifest_purity, compute_modules_touched, compute_new_module_edges,
    scan_ratchet_and_deferrals, verify_owned_paths,
};
use crate::core::pdd::{PddSpec, verify_locked_spec_unchanged};
use crate::core::providers::ProviderId;

#[path = "jigs_exec.rs"]
mod jigs_exec;
pub use jigs_exec::classify_jig_outcome;
pub(crate) use jigs_exec::{
    CHECK_TIMED_OUT_EXIT, JigExecutionPlan, check_timeout, drain, prepare_jig_execution_plan,
    run_planned_jigs, run_shell_within_limit,
};

/// Check exit semantics:
/// `Pass` (0), `CodeFailure` (1 — agent fixes), `MissingTool` (2 — missing executable),
/// `EnvironmentFailure` (2 — host filesystem/cache permission or mount error; escalate immediately).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Pass,
    CodeFailure,
    MissingTool,
    EnvironmentFailure,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JigStepReport {
    pub name: String,
    pub status: CheckStatus,
    pub exit_code: i32,
    pub output: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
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

/// Explicit execution options for [`run_check_suite_with_options`].
#[derive(Debug, Clone, Copy, Default)]
pub struct CheckSuiteOptions {
    pub mode: CheckMode,
    pub run_jigs: bool,
    /// Diagnostic override: when `true`, execute configured jigs even when native static findings
    /// or locked-spec violations already failed. Defaults to `false` (fail-fast).
    pub run_jigs_on_static_failure: bool,
}

/// Live static, ownership-fence, and locked-spec results computed before deciding whether to
/// short-circuit, reuse cached jig results, or execute configured jigs.
#[derive(Debug, Clone)]
pub(crate) struct StaticCheckPhase {
    pub(crate) static_findings: Vec<StaticFinding>,
    pub(crate) locked_spec_violations: Vec<String>,
    pub(crate) pre_jig_steps: Vec<JigStepReport>,
    pub(crate) blast_radius: BlastRadiusFootprint,
    pub(crate) diff_changed: Option<Vec<String>>,
}

/// Runs all fast native static checks, ownership-fence verification, and locked-spec immutability
/// checks live (<50ms). Never skipped by any cache.
///
/// When `known_wt_files` is supplied from a fresh `git::probe_repo_status` snapshot on `target`,
/// locked-spec verification reuses it instead of re-spawning `git diff HEAD` + `git ls-files`.
pub(crate) fn run_static_check_phase(
    target: &Path,
    config: &ProjectConfig,
    base_sha: Option<&str>,
    locked_specs: &[PddSpec],
    fence: OwnershipFence<'_>,
    known_wt_files: Option<&[String]>,
) -> StaticCheckPhase {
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

    let mut pre_jig_steps = Vec::new();
    let (blast_radius, diff_changed) = run_diff_and_ownership_checks(
        target,
        config,
        base_sha,
        fence,
        locked_specs,
        &source_files,
        &mut static_findings,
        &mut pre_jig_steps,
    );

    let mut locked_spec_violations = Vec::new();
    let has_locked_spec = locked_specs.iter().any(|s| {
        s.locked_commit
            .as_deref()
            .is_some_and(|sha| !sha.trim().is_empty())
    });
    let wt_changed: BTreeSet<String> = if !has_locked_spec {
        BTreeSet::new()
    } else if let Some(known) = known_wt_files {
        known.iter().cloned().collect()
    } else {
        git::working_tree_changed_files(target)
            .unwrap_or_default()
            .into_iter()
            .collect()
    };
    for spec in locked_specs {
        let Some(lock_commit) = spec
            .locked_commit
            .as_deref()
            .filter(|sha| !sha.trim().is_empty())
        else {
            continue;
        };
        let spec_on_branch = git::is_ancestor(target, lock_commit, "HEAD")
            || git::is_cherry_picked(target, lock_commit, "HEAD");
        let changed_res = if spec_on_branch && known_wt_files.is_some() {
            git::committed_diff_files(target, lock_commit, "HEAD")
        } else {
            git::changed_files_since(target, lock_commit)
        };
        if let Ok(mut changed) = changed_res {
            if spec_on_branch {
                for dirty in &wt_changed {
                    if !changed.contains(dirty) {
                        changed.push(dirty.clone());
                    }
                }
            }
            // A path a later lock re-pinned is that lock's to guard: a revised spec (v2)
            // changes the file v1 locked, so checking v1 alone would always fail.
            changed.retain(|path| {
                !locked_specs.iter().any(|later| {
                    later.locked_commit.as_deref().is_some_and(|c| {
                        c != lock_commit
                            && verify_locked_spec_unchanged(
                                &later.locked_paths,
                                std::slice::from_ref(path),
                            )
                            .is_err()
                            && git::is_ancestor(target, lock_commit, c)
                    })
                })
            });
            if !spec_on_branch {
                // Unrelated branch where lock_commit is neither an ancestor nor cherry-picked:
                // a locked file absent on this branch is not a deletion violation; only flag
                // a locked file that actually exists on this branch with modified content.
                changed.retain(|path| {
                    target.join(path).exists() || git::blob_oid_at(target, "HEAD", path).is_some()
                });
            }
            if let Err(err) = verify_locked_spec_unchanged(&spec.locked_paths, &changed) {
                locked_spec_violations.push(err.to_string());
            }
        }
    }

    StaticCheckPhase {
        static_findings,
        locked_spec_violations,
        pre_jig_steps,
        blast_radius,
        diff_changed,
    }
}

/// Combines a live [`StaticCheckPhase`] with executed or cached jig steps and computes the final
/// [`CheckStatus`], giving [`CheckStatus::EnvironmentFailure`] precedence over code failures so
/// host permission/mount faults escalate immediately.
pub(crate) fn finalize_check_suite_report(
    phase: StaticCheckPhase,
    mode: CheckMode,
    executed_jig_steps: Vec<JigStepReport>,
) -> CheckSuiteReport {
    let mut jig_steps = phase.pre_jig_steps;
    jig_steps.extend(executed_jig_steps);

    let status = if jig_steps
        .iter()
        .any(|s| s.status == CheckStatus::EnvironmentFailure)
    {
        CheckStatus::EnvironmentFailure
    } else if jig_steps
        .iter()
        .any(|s| s.status == CheckStatus::MissingTool)
    {
        CheckStatus::MissingTool
    } else if !phase.static_findings.is_empty()
        || !phase.locked_spec_violations.is_empty()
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
        static_findings: phase.static_findings,
        locked_spec_violations: phase.locked_spec_violations,
        jig_steps,
        blast_radius: phase.blast_radius,
    }
}

/// Runs the check suite with explicit [`OwnershipFence`] and [`CheckSuiteOptions`], defaulting to
/// fail-fast jig short-circuiting while allowing diagnostic override via
/// `options.run_jigs_on_static_failure`.
pub fn run_check_suite_with_options(
    target: &Path,
    config: &ProjectConfig,
    packs: &PacksLoader,
    base_sha: Option<&str>,
    locked_specs: &[PddSpec],
    fence: OwnershipFence<'_>,
    options: CheckSuiteOptions,
) -> CheckSuiteReport {
    let phase = run_static_check_phase(target, config, base_sha, locked_specs, fence, None);
    let short_circuit = should_short_circuit_jigs(
        phase.static_findings.len(),
        phase.locked_spec_violations.len(),
        options.run_jigs_on_static_failure,
    );
    let executed_jigs = if options.run_jigs && !short_circuit {
        jigs_exec::run_configured_jigs(
            target,
            config,
            packs,
            base_sha,
            phase.diff_changed.as_deref(),
            options.mode,
            false,
        )
    } else {
        Vec::new()
    };
    finalize_check_suite_report(phase, options.mode, executed_jigs)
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
    run_check_suite_with_options(
        target,
        config,
        packs,
        base_sha,
        locked_specs,
        fence,
        CheckSuiteOptions {
            mode,
            run_jigs,
            run_jigs_on_static_failure: false,
        },
    )
}

#[allow(
    clippy::too_many_arguments,
    reason = "explicit diff and ownership check parameters"
)]
fn run_diff_and_ownership_checks(
    target: &Path,
    config: &ProjectConfig,
    base_sha: Option<&str>,
    fence: OwnershipFence<'_>,
    locked_specs: &[PddSpec],
    source_files: &[SourceFile],
    static_findings: &mut Vec<StaticFinding>,
    jig_steps: &mut Vec<JigStepReport>,
) -> (BlastRadiusFootprint, Option<Vec<String>>) {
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
                    locked_specs,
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
                    duration_ms: None,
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
                let exempt_spec_paths = fence
                    .base_sha
                    .map(|owner_sha| exempt_locked_spec_paths(target, owner_sha, locked_specs))
                    .unwrap_or_default();
                let effective_owner_changed: Vec<String> = if exempt_spec_paths.is_empty() {
                    owner_changed
                } else {
                    owner_changed
                        .into_iter()
                        .filter(|p| !exempt_spec_paths.contains(p))
                        .collect()
                };
                let ownership_findings =
                    verify_owned_paths(fence.owned_paths, &effective_owner_changed);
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
                        duration_ms: None,
                    });
                }
            }
        }
    }

    (blast_radius, diff_changed)
}

fn exempt_locked_spec_paths(
    target: &Path,
    owner_sha: &str,
    locked_specs: &[PddSpec],
) -> BTreeSet<String> {
    let mut exempt = BTreeSet::new();
    let wt_changed: BTreeSet<String> = git::working_tree_changed_files(target)
        .unwrap_or_default()
        .into_iter()
        .collect();
    for spec in locked_specs {
        let Some(lock_commit) = spec
            .locked_commit
            .as_deref()
            .filter(|sha| !sha.trim().is_empty())
        else {
            continue;
        };
        let spec_on_branch = git::is_ancestor(target, lock_commit, "HEAD")
            || git::is_cherry_picked(target, lock_commit, "HEAD");
        if !spec_on_branch {
            continue;
        }
        let Some(mb) = git::merge_base(target, owner_sha, lock_commit) else {
            continue;
        };
        let Ok(spec_introduced) = git::committed_diff_files(target, &mb, lock_commit) else {
            continue;
        };
        for path in spec_introduced {
            if wt_changed.contains(&path) {
                continue;
            }
            if git::blob_oid_at(target, "HEAD", &path)
                == git::blob_oid_at(target, lock_commit, &path)
            {
                exempt.insert(path);
            }
        }
    }
    exempt
}

fn is_locked_spec_file(path: &str, locked_specs: &[PddSpec]) -> bool {
    locked_specs.iter().any(|spec| {
        spec.locked_commit
            .as_deref()
            .is_some_and(|sha| !sha.trim().is_empty())
            && verify_locked_spec_unchanged(&spec.locked_paths, &[path.to_owned()]).is_err()
    })
}

#[allow(
    clippy::too_many_arguments,
    reason = "diff-scoped checks need target, config, base sha, changed files, locked specs, and accumulators"
)]
fn apply_diff_scoped_checks(
    target: &Path,
    config: &ProjectConfig,
    sha: &str,
    changed_files: &[String],
    locked_specs: &[PddSpec],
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

    // Locked spec/test files are authored before builder work and do not count against
    // `max_files_per_worker`, while `blast_radius.files_changed` stays unfiltered (INV-OF3)
    // and unlocked test files + production files continue counting toward the cap.
    let cap_changed_files: Vec<String> = changed_files
        .iter()
        .filter(|path| !is_locked_spec_file(path, locked_specs))
        .cloned()
        .collect();
    let (ratchet_findings, growths) = check_blast_radius_ratchet(
        &config.blast_radius,
        &before_files,
        &after_files,
        &cap_changed_files,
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

fn normalize_exclude_dirs(exclude_dirs: &[String]) -> Vec<String> {
    exclude_dirs
        .iter()
        .map(|ex| {
            ex.trim()
                .replace('\\', "/")
                .trim_start_matches("./")
                .trim_matches('/')
                .to_owned()
        })
        .filter(|ex| !ex.is_empty())
        .collect()
}

fn is_excluded_rel_path(rel_str: &str, normalized_excludes: &[String]) -> bool {
    if rel_str == ".git"
        || rel_str.starts_with(".git/")
        || rel_str == ".swarm"
        || rel_str.starts_with(".swarm/")
    {
        return true;
    }
    normalized_excludes.iter().any(|ex| {
        rel_str == ex.as_str()
            || rel_str
                .strip_prefix(ex.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

fn build_repo_walker(target: &Path, exclude_dirs: &[String]) -> ignore::Walk {
    let normalized_excludes = normalize_exclude_dirs(exclude_dirs);
    let target_root = target.to_path_buf();
    WalkBuilder::new(target)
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
            !is_excluded_rel_path(&rel_str, &normalized_excludes)
        })
        .build()
}

fn collect_manifest_files(target: &Path, exclude_dirs: &[String]) -> Vec<SourceFile> {
    let mut manifests = Vec::new();
    let walker = build_repo_walker(target, exclude_dirs);

    for entry in walker.flatten() {
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(target) else {
            continue;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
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
    let walker = build_repo_walker(target, exclude_dirs);

    for entry in walker.flatten() {
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(target) else {
            continue;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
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

/// Checks presence and launch readiness of required toolchain & PDD binaries (`doctor`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCheck {
    pub tool: String,
    pub available: bool,
    pub required_for: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

pub fn run_doctor_checks(config: &ProjectConfig) -> Vec<ToolCheck> {
    let claude_program =
        find_executable_in_path("claude", &[]).or_else(|| find_non_exec_on_path("claude"));
    let agy_program = crate::adapters::drivers::acp::discover_antigravity_acp_command()
        .and_then(|cmd| cmd.into_iter().next())
        .map(PathBuf::from)
        .or_else(|| find_non_exec_on_path("agy"));
    let mut checks = vec![
        probe_tool("git", "worktrees & locked-spec diff guard"),
        probe_tool("cargo", "rust jig"),
        probe_tool("cargo-clippy", "rust jig lints"),
        probe_tool("rustfmt", "rust jig formatting"),
        probe_provider_tool_at(
            "claude",
            ProviderId::Claude,
            claude_program.as_deref(),
            "Claude Code reviewer driver (opus)",
        ),
        probe_provider_tool_at(
            "antigravity-acp",
            ProviderId::Antigravity,
            agy_program.as_deref(),
            "Antigravity ACP default driver (neon)",
        ),
        ToolCheck {
            tool: "antigravity-auth".to_owned(),
            available: crate::adapters::drivers::acp::antigravity_auth_ready(),
            required_for:
                "isolated ~/.swarm-runner/antigravity credentials (`swarm-runner auth antigravity`)"
                    .to_owned(),
            detail: None,
        },
        probe_tool("python3", "python jig / optional cqswarm oracle"),
    ];
    if config.project.mutation_testing {
        checks.push(probe_tool(
            "cargo-mutants",
            "opt-in Layer 3 mutation testing (Rust)",
        ));
    }
    if config.project.jigs.iter().any(|j| j.kind == "typescript") {
        checks.push(probe_tool("node", "typescript jig & Playwright Visual QA"));
    }
    for status in
        crate::adapters::formal::probe_formal_tools(&crate::adapters::config::default_hub_home())
    {
        let required_for = match (&status.detail, status.available) {
            (Some(detail), false) => format!("{} — {detail}", status.required_for),
            _ => status.required_for.to_owned(),
        };
        checks.push(ToolCheck {
            tool: status.tool.to_owned(),
            available: status.available,
            required_for,
            detail: status.detail,
        });
    }
    checks
}

fn find_non_exec_on_path(name: &str) -> Option<PathBuf> {
    let raw = std::env::var_os("PATH")?;
    std::env::split_paths(&raw)
        .map(|dir| dir.join(name))
        .find(|cand| cand.is_file())
}

fn probe_provider_tool_at(
    tool: &str,
    provider: ProviderId,
    program: Option<&Path>,
    required_for: &str,
) -> ToolCheck {
    let Some(path) = program else {
        return ToolCheck {
            tool: tool.to_owned(),
            available: false,
            required_for: required_for.to_owned(),
            detail: None,
        };
    };
    let preflight = run_spawn_preflight(provider, path, &BTreeMap::new());
    let ready_detail = format!("ready via {}", preflight.resolved_path().display());
    let (available, detail) =
        evaluate_provider_preflight(provider, true, &preflight, &ready_detail, "");
    let required_for = if available {
        required_for.to_owned()
    } else {
        format!("{required_for} — {detail}")
    };
    ToolCheck {
        tool: tool.to_owned(),
        available,
        required_for,
        detail: Some(detail),
    }
}

fn probe_tool(tool: &str, required_for: &str) -> ToolCheck {
    let available = find_executable_in_path(tool, &[]).is_some();
    ToolCheck {
        tool: tool.to_owned(),
        available,
        required_for: required_for.to_owned(),
        detail: None,
    }
}

#[cfg(all(test, unix))]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "unit tests assert doctor spawn-preflight invariants directly"
)]
mod doctor_preflight_tests {
    use std::os::unix::fs::PermissionsExt;

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn doctor_preflight_marks_non_executable_claude_unavailable_with_path_and_hint() {
        let tmp = TempDir::new().expect("tempdir");
        let non_exec = tmp.path().join("claude");
        fs::write(&non_exec, "#!/bin/sh\necho ok\n").expect("write");
        fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o644)).expect("chmod 644");

        let check = probe_provider_tool_at(
            "claude",
            ProviderId::Claude,
            Some(&non_exec),
            "Claude Code reviewer driver (opus)",
        );
        assert!(!check.available);
        let path_str = non_exec.to_string_lossy();
        assert!(
            check.required_for.contains(path_str.as_ref()),
            "doctor line must name resolved path: {}",
            check.required_for
        );
        assert!(
            check.required_for.contains("can't start") && check.required_for.contains("Fix:"),
            "doctor line must include failure reason and fix hint: {}",
            check.required_for
        );
        let detail = check.detail.as_deref().unwrap_or("");
        assert!(detail.contains(path_str.as_ref()) && detail.contains("Fix:"));
    }

    #[test]
    fn doctor_preflight_distinguishes_runnable_from_failing_provider_binary() {
        let tmp = TempDir::new().expect("tempdir");
        let runnable = tmp.path().join("claude-ok");
        fs::write(&runnable, "#!/bin/sh\necho \"claude 1.0.0\"\nexit 0\n").expect("write");
        fs::set_permissions(&runnable, fs::Permissions::from_mode(0o755)).expect("chmod 755");
        let ok_check = probe_provider_tool_at(
            "claude",
            ProviderId::Claude,
            Some(&runnable),
            "Claude Code reviewer driver (opus)",
        );
        assert!(ok_check.available);
        assert_eq!(ok_check.required_for, "Claude Code reviewer driver (opus)");

        let failing = tmp.path().join("agy-bad");
        fs::write(&failing, "#!/bin/sh\necho \"broken binary\" >&2\nexit 1\n").expect("write");
        fs::set_permissions(&failing, fs::Permissions::from_mode(0o755)).expect("chmod 755");
        let bad_check = probe_provider_tool_at(
            "antigravity-acp",
            ProviderId::Antigravity,
            Some(&failing),
            "Antigravity ACP default driver (neon)",
        );
        assert!(!bad_check.available);
        assert!(
            bad_check
                .required_for
                .contains(failing.to_string_lossy().as_ref())
        );
        assert!(bad_check.required_for.contains("Fix:"));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests {
    use super::*;
    use crate::core::types::MemberName;
    use crate::core::types::ProofTier;

    fn commit(dir: &Path, body: &str) -> String {
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(dir)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        fs::write(dir.join("spec.rs"), body).unwrap();
        run(&["add", "-A"]);
        run(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "c",
        ]);
        run(&["rev-parse", "HEAD"])
    }

    fn locked(id: &str, sha: &str) -> PddSpec {
        let mut spec = PddSpec::new(
            id.to_owned(),
            ProofTier::Standard,
            MemberName::parse_any("spec").unwrap(),
            Vec::new(),
            vec!["spec.rs".to_owned()],
        );
        spec.locked_commit = Some(sha.to_owned());
        spec
    }

    #[test]
    fn a_revised_spec_lock_supersedes_the_earlier_lock_on_the_same_path() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(dir)
                .status()
                .unwrap()
                .success()
        );
        let v1 = commit(dir, "v1");
        let v2 = commit(dir, "v2");
        let packs = PacksLoader::new(dir.join("no-packs"));
        let check = |specs: &[PddSpec]| {
            run_check_suite(dir, &ProjectConfig::default(), &packs, None, specs, false)
                .locked_spec_violations
        };

        assert_eq!(
            check(&[locked("v1", &v1), locked("v2", &v2)]),
            Vec::<String>::new()
        );
        // The later lock still guards the file, and v1 alone still sees v2's edit.
        assert_eq!(check(&[locked("v1", &v1)]).len(), 1);
        commit(dir, "edited after v2");
        assert_eq!(check(&[locked("v1", &v1), locked("v2", &v2)]).len(), 1);
    }

    #[test]
    fn collect_and_check_suite_unconditionally_exclude_swarm_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        fs::write(dir.join(".gitignore"), "target/\n").unwrap();
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/lib.rs"), "pub fn ok() -> u32 { 1 }\n").unwrap();
        fs::create_dir_all(dir.join(".swarm_extra")).unwrap();
        fs::write(
            dir.join(".swarm_extra/helper.rs"),
            "pub fn extra() -> u32 { 2 }\n",
        )
        .unwrap();
        let wt = dir.join(".swarm/runs/run-1/worktrees/spec-author/src");
        fs::create_dir_all(&wt).unwrap();
        fs::write(wt.join("lib.rs"), "pub fn stub() { todo!() }\n").unwrap();
        fs::write(
            dir.join(".swarm/runs/run-1/worktrees/spec-author/Cargo.toml"),
            "[package]\nname = \"wt\"\nversion = \"0.1.0\"\n[dependencies]\nbanned = \"1\"\n",
        )
        .unwrap();

        let mut cfg = ProjectConfig::default();
        cfg.ratchet.exclude_dirs = vec!["target".to_owned()];
        cfg.boundaries
            .forbidden_manifest_deps
            .insert("**".to_owned(), vec!["banned".to_owned()]);

        let sources = collect_source_files(dir, &cfg.ratchet.exclude_dirs);
        assert!(sources.iter().any(|f| f.path == "src/lib.rs"));
        assert!(sources.iter().any(|f| f.path == ".swarm_extra/helper.rs"));
        assert!(!sources.iter().any(|f| f.path.starts_with(".swarm/")));

        let manifests = collect_manifest_files(dir, &cfg.ratchet.exclude_dirs);
        assert!(!manifests.iter().any(|f| f.path.starts_with(".swarm/")));

        let packs = PacksLoader::new(dir.join("no-packs"));
        let report = run_check_suite(dir, &cfg, &packs, None, &[], false);
        assert_eq!(report.status, CheckStatus::Pass);
        assert_eq!(report.static_findings, Vec::new());
    }
}
