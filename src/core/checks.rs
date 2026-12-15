use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::core::pdd::matches_simple_glob;
use crate::core::types::RepoPosture;

/// Single file snapshot passed into pure static checks (zero filesystem I/O in `core`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceFile {
    pub path: String,
    pub content: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingKind {
    BareSuppression,
    SilentDeferral,
    ForbiddenLayerEdge,
    LayerCycle,
    ImpureCoreImport,
    ModuleCycle,
    ModuleFanOutExceeded,
    ImpureManifestDep,
    BlastRadiusExceeded,
    DeadExport,
    OwnershipViolation,
    MissingContractFixture,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaticFinding {
    pub kind: FindingKind,
    pub path: String,
    pub line: usize,
    pub message: String,
}

/// Comment-hosted suppression markers (only checked inside comments, never string literals).
const COMMENT_SUPPRESSION_TOKENS: &[&str] = &[
    "eslint-disable",
    "@ts-ignore",
    "@ts-expect-error",
    "# type: ignore",
    "# noqa",
];

const WAIVER_MARKERS: &[&str] = &[
    "reason =",
    "reason=",
    "swarm:escape",
    "cqswarm:escape",
    "wurkshop:escape",
];

/// Code-level deferral macros/exceptions (checked outside string literals and comments).
const CODE_DEFERRAL_TOKENS: &[&str] = &["todo!(", "unimplemented!(", "NotImplementedError"];

/// Runtime stub phrases (e.g. `Err("not supported yet")`).
const STUB_PHRASES: &[&str] = &["not supported yet", "not implemented yet"];

/// Fast pure scanner for bare lint/type suppressions and silent runtime deferrals.
/// Skips test files (`tests/`, `*_test.*`, `*.test.*`, `#[cfg(test)]` tail).
pub fn scan_ratchet_and_deferrals(
    files: &[SourceFile],
    posture: RepoPosture,
    brownfield_baseline_suppressions: usize,
) -> Vec<StaticFinding> {
    let mut suppression_findings = Vec::new();
    let mut deferral_findings = Vec::new();

    for file in files {
        if is_test_path(&file.path) {
            continue;
        }
        let mut in_cfg_test = false;
        let lines: Vec<&str> = file.content.lines().collect();
        for (idx, line) in lines.iter().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with("#[cfg(test)]") {
                in_cfg_test = true;
            }
            if in_cfg_test {
                continue;
            }
            let line_no = idx + 1;
            let has_waiver = line_or_attr_has_waiver(&lines, idx);

            if !has_waiver && is_bare_suppression_line(trimmed) {
                suppression_findings.push(StaticFinding {
                    kind: FindingKind::BareSuppression,
                    path: file.path.clone(),
                    line: line_no,
                    message: format!(
                        "bare suppression without explicit reason/waiver: `{trimmed}`"
                    ),
                });
            }

            if !trimmed.contains("swarm:defer")
                && !trimmed.contains("cqswarm:defer")
                && is_silent_deferral_line(trimmed)
            {
                deferral_findings.push(StaticFinding {
                    kind: FindingKind::SilentDeferral,
                    path: file.path.clone(),
                    line: line_no,
                    message: format!(
                        "silent deferral / stub found in production code: `{trimmed}`"
                    ),
                });
            }
        }
    }

    let mut out = deferral_findings;
    match posture {
        RepoPosture::Greenfield => out.extend(suppression_findings),
        RepoPosture::Brownfield => {
            if suppression_findings.len() > brownfield_baseline_suppressions {
                out.extend(suppression_findings);
            }
        }
    }
    out
}

fn line_or_attr_has_waiver(lines: &[&str], idx: usize) -> bool {
    let trimmed = lines[idx].trim();
    if WAIVER_MARKERS.iter().any(|w| trimmed.contains(w)) {
        return true;
    }
    if !(trimmed.starts_with("#[allow(") || trimmed.starts_with("#![allow(")) {
        return false;
    }
    if trimmed.contains(")]") {
        return false;
    }
    for next in lines.iter().skip(idx + 1).take(12) {
        if WAIVER_MARKERS.iter().any(|w| next.contains(w)) {
            return true;
        }
        if next.contains(")]") {
            break;
        }
    }
    false
}

fn is_bare_suppression_line(trimmed: &str) -> bool {
    if trimmed.starts_with("#[allow(") || trimmed.starts_with("#![allow(") {
        return true;
    }
    let Some(comment) = extract_comment_segment(trimmed) else {
        return false;
    };
    COMMENT_SUPPRESSION_TOKENS
        .iter()
        .any(|tok| comment.contains(tok))
}

fn is_silent_deferral_line(trimmed: &str) -> bool {
    if trimmed.starts_with("//")
        || trimmed.starts_with('#')
        || trimmed.starts_with("const ")
        || trimmed.starts_with('"')
    {
        return false;
    }
    let code_no_strings = strip_quoted_strings(trimmed);
    if CODE_DEFERRAL_TOKENS
        .iter()
        .any(|tok| code_no_strings.contains(tok))
    {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    STUB_PHRASES.iter().any(|phrase| lower.contains(phrase))
}

fn extract_comment_segment(line: &str) -> Option<&str> {
    let bytes = line.as_bytes();
    let mut in_quote: Option<u8> = None;
    let mut escaped = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = in_quote {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == q {
                in_quote = None;
            }
            i += 1;
            continue;
        }
        if b == b'"' || b == b'\'' {
            in_quote = Some(b);
            i += 1;
            continue;
        }
        if b == b'#' && !line[i..].starts_with("#[") && !line[i..].starts_with("#![") {
            return Some(&line[i..]);
        }
        if b == b'/' && i + 1 < bytes.len() && (bytes[i + 1] == b'/' || bytes[i + 1] == b'*') {
            return Some(&line[i..]);
        }
        i += 1;
    }
    None
}

fn strip_quoted_strings(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut in_quote: Option<char> = None;
    let mut escaped = false;
    for ch in line.chars() {
        if let Some(q) = in_quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                in_quote = None;
            }
            continue;
        }
        if ch == '"' || ch == '\'' {
            in_quote = Some(ch);
            continue;
        }
        out.push(ch);
    }
    out
}

fn is_test_path(path: &str) -> bool {
    let norm = path.replace('\\', "/");
    norm.starts_with("tests/")
        || norm.contains("/tests/")
        || norm.ends_with("_test.rs")
        || norm.ends_with(".test.ts")
        || norm.ends_with(".test.tsx")
        || norm.ends_with("_test.py")
        || norm.starts_with("test_")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayerSpec {
    pub name: String,
    pub paths: Vec<String>,
    #[serde(default)]
    pub pure: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BoundaryConfig {
    #[serde(default)]
    pub layers: Vec<LayerSpec>,
    #[serde(default)]
    pub allowed_edges: Vec<[String; 2]>,
    #[serde(default)]
    pub forbidden_edges: Vec<[String; 2]>,
    #[serde(default)]
    pub forbidden_core_imports: Vec<String>,
    /// Optional cap on how many distinct sibling modules within the same layer one module may import.
    #[serde(default)]
    pub max_module_fan_out: Option<usize>,
    /// Per-layer (or path-glob) forbidden manifest dependencies (`Cargo.toml` / `package.json`).
    #[serde(default)]
    pub forbidden_manifest_deps: BTreeMap<String, Vec<String>>,
}

/// Configuration for the blast-radius cap and the advisory oversized-file report.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BlastRadiusConfig {
    /// Advisory line threshold: touched files above it that grew are reported in
    /// `BlastRadiusFootprint::oversized_files_grown`, never as a failing finding.
    #[serde(default)]
    pub max_file_lines: Option<usize>,
    /// Maximum number of changed files allowed per worker diff.
    #[serde(default)]
    pub max_files_per_worker: Option<usize>,
}

/// Cross-boundary contract fixture specification pairing a producer and consumer layer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContractSpec {
    pub name: String,
    pub producer_layer: String,
    pub consumer_layer: String,
    pub shared_fixture: String,
}

/// Record of a touched file that exceeded `max_file_lines` and grew in line count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OversizedFileGrowth {
    pub path: String,
    pub before_lines: usize,
    pub after_lines: usize,
    pub max_file_lines: usize,
}

/// Structured blast-radius footprint summary for a diff / worker change set.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BlastRadiusFootprint {
    pub files_changed: usize,
    pub modules_touched: Vec<String>,
    pub new_module_edges: Vec<[String; 2]>,
    pub new_pub_symbols: Vec<String>,
    pub unwired_new_exports: Vec<String>,
    pub oversized_files_grown: Vec<OversizedFileGrowth>,
    pub ownership_violations: Vec<String>,
}

/// The advisory notes `run_check` returns as `advisory_warnings`: one line per file of
/// `oversized_files_grown`, naming its path and line counts, and one per symbol of
/// `unwired_new_exports`, naming the symbol. Empty when the footprint has neither. Advisory
/// only: they never change the check's status.
pub fn blast_radius_advisory_warnings(footprint: &BlastRadiusFootprint) -> Vec<String> {
    let grown = footprint.oversized_files_grown.iter().map(|g| {
        format!(
            "`{}` grew from {} to {} lines, over the {}-line cap; split it rather than grow it",
            g.path, g.before_lines, g.after_lines, g.max_file_lines
        )
    });
    let unwired = footprint
        .unwired_new_exports
        .iter()
        .map(|symbol| format!("new export `{symbol}` is used nowhere; wire it in or remove it"));
    grown.chain(unwired).collect()
}

/// Pure static layer-boundary & pure-core import checker (supports Rust `use crate::`,
/// TypeScript/JS `import ... from`, and Python `from ... import` / `import ...`).
pub fn check_layer_boundaries(config: &BoundaryConfig, files: &[SourceFile]) -> Vec<StaticFinding> {
    if config.layers.is_empty() {
        return Vec::new();
    }
    let mut findings = Vec::new();
    let mut observed_edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    for file in files {
        let Some(src_layer) = classify_layer(&config.layers, &file.path) else {
            continue;
        };

        for (idx, raw_line) in file.content.lines().enumerate() {
            let line = raw_line.trim();
            let line_no = idx + 1;

            if src_layer.pure {
                if let Some(bad) = config
                    .forbidden_core_imports
                    .iter()
                    .find(|imp| is_import_line_matching(line, imp))
                {
                    findings.push(StaticFinding {
                        kind: FindingKind::ImpureCoreImport,
                        path: file.path.clone(),
                        line: line_no,
                        message: format!(
                            "pure layer '{}' imports forbidden I/O dependency '{}'",
                            src_layer.name, bad
                        ),
                    });
                }
            }

            for target_layer in &config.layers {
                if target_layer.name == src_layer.name {
                    continue;
                }
                if imports_layer(line, &target_layer.name) {
                    observed_edges
                        .entry(src_layer.name.clone())
                        .or_default()
                        .insert(target_layer.name.clone());

                    let explicitly_forbidden = config
                        .forbidden_edges
                        .iter()
                        .any(|[a, b]| a == &src_layer.name && b == &target_layer.name);
                    let explicitly_allowed = config.allowed_edges.is_empty()
                        || config
                            .allowed_edges
                            .iter()
                            .any(|[a, b]| a == &src_layer.name && b == &target_layer.name);

                    if explicitly_forbidden || !explicitly_allowed {
                        findings.push(StaticFinding {
                            kind: FindingKind::ForbiddenLayerEdge,
                            path: file.path.clone(),
                            line: line_no,
                            message: format!(
                                "layer '{}' must not depend on layer '{}'",
                                src_layer.name, target_layer.name
                            ),
                        });
                    }
                }
            }
        }
    }

    if let Some(cycle) = find_layer_cycle(&observed_edges) {
        findings.push(StaticFinding {
            kind: FindingKind::LayerCycle,
            path: ".swarm.toml".to_owned(),
            line: 1,
            message: format!("cyclic layer dependency detected: {}", cycle.join(" -> ")),
        });
    }

    findings
}

pub(crate) fn classify_layer<'a>(layers: &'a [LayerSpec], path: &str) -> Option<&'a LayerSpec> {
    let norm = path.replace('\\', "/");
    layers.iter().find(|layer| {
        layer
            .paths
            .iter()
            .any(|pat| matches_simple_glob(pat, &norm))
    })
}

fn is_import_line_matching(line: &str, dep: &str) -> bool {
    if !(line.starts_with("use ")
        || line.starts_with("pub use ")
        || line.starts_with("import ")
        || line.starts_with("from "))
    {
        return false;
    }
    line.contains(dep)
}

fn imports_layer(line: &str, layer_name: &str) -> bool {
    if line.starts_with("use ") || line.starts_with("pub use ") {
        let rust_pat = format!("crate::{layer_name}::");
        let rust_mod = format!("crate::{layer_name};");
        return line.contains(&rust_pat) || line.contains(&rust_mod);
    }
    if line.starts_with("import ") || line.starts_with("from ") {
        let slash_pat = format!("/{layer_name}/");
        let dot_pat = format!(".{layer_name}.");
        let py_from = format!("from {layer_name}.");
        return line.contains(&slash_pat) || line.contains(&dot_pat) || line.contains(&py_from);
    }
    false
}

/// Deterministic DFS cycle finder over directed layer dependency edges.
pub fn find_layer_cycle(edges: &BTreeMap<String, BTreeSet<String>>) -> Option<Vec<String>> {
    let mut visited = BTreeSet::new();
    let mut stack = Vec::new();
    let mut on_stack = BTreeSet::new();

    for node in edges.keys() {
        if !visited.contains(node) {
            if let Some(cycle) = dfs_cycle(node, edges, &mut visited, &mut on_stack, &mut stack) {
                return Some(cycle);
            }
        }
    }
    None
}

fn dfs_cycle(
    node: &str,
    edges: &BTreeMap<String, BTreeSet<String>>,
    visited: &mut BTreeSet<String>,
    on_stack: &mut BTreeSet<String>,
    stack: &mut Vec<String>,
) -> Option<Vec<String>> {
    visited.insert(node.to_owned());
    on_stack.insert(node.to_owned());
    stack.push(node.to_owned());

    if let Some(neighbors) = edges.get(node) {
        for next in neighbors {
            if !visited.contains(next) {
                if let Some(cycle) = dfs_cycle(next, edges, visited, on_stack, stack) {
                    return Some(cycle);
                }
            } else if on_stack.contains(next) {
                if let Some(pos) = stack.iter().position(|n| n == next) {
                    let mut cycle = stack[pos..].to_vec();
                    cycle.push(next.clone());
                    return Some(cycle);
                }
            }
        }
    }

    stack.pop();
    on_stack.remove(node);
    None
}

/// Maps a companion lockfile basename to its required same-directory parent manifest basename.
const COMPANION_LOCKFILE_MANIFESTS: &[(&str, &str)] = &[
    ("Cargo.lock", "Cargo.toml"),
    ("Package.resolved", "Package.swift"),
    ("package-lock.json", "package.json"),
    ("pnpm-lock.yaml", "package.json"),
    ("bun.lock", "package.json"),
    ("bun.lockb", "package.json"),
];

fn companion_manifest_for_lockfile(exact_path: &str) -> Option<String> {
    let (dir_prefix, file_name) = match exact_path.rsplit_once('/') {
        Some((dir, name)) => (Some(dir), name),
        None => (None, exact_path),
    };
    let manifest = COMPANION_LOCKFILE_MANIFESTS
        .iter()
        .find_map(|(lock, manifest)| (*lock == file_name).then_some(*manifest))?;
    Some(match dir_prefix {
        Some(dir) => format!("{dir}/{manifest}"),
        None => manifest.to_owned(),
    })
}

/// Verifies that every changed file matches at least one glob in `owned_paths`.
///
/// When `owned_paths` is empty, enforcement is disabled (backwards-compatible) and zero findings
/// are returned. Companion lockfiles (`Cargo.lock`, `Package.resolved`, `package-lock.json`,
/// `pnpm-lock.yaml`, `bun.lock`, `bun.lockb`) are automatically allowed when their same-directory
/// parent manifest is covered by `owned_paths`. Any other changed file not matching any owned glob
/// produces `FindingKind::OwnershipViolation`.
pub fn verify_owned_paths(owned_paths: &[String], changed_files: &[String]) -> Vec<StaticFinding> {
    if owned_paths.is_empty() {
        return Vec::new();
    }
    let normalized_patterns: Vec<String> = owned_paths
        .iter()
        .map(|p| normalize_rel_path(p))
        .filter(|p| !p.is_empty())
        .collect();
    if normalized_patterns.is_empty() {
        return Vec::new();
    }

    let mut findings = Vec::new();
    for changed in changed_files {
        // A changed path is the exact name git reports. It is not trimmed or rewritten, so a
        // name made of spaces, or with one at either end, or holding a backslash, is judged as
        // the file it is.
        let exact = changed.strip_prefix("./").unwrap_or(changed);
        let matched = normalized_patterns
            .iter()
            .any(|pat| matches_simple_glob(pat, exact))
            || companion_manifest_for_lockfile(exact).is_some_and(|manifest| {
                normalized_patterns
                    .iter()
                    .any(|pat| matches_simple_glob(pat, &manifest))
            });
        if !matched {
            findings.push(StaticFinding {
                kind: FindingKind::OwnershipViolation,
                path: changed.clone(),
                line: 1,
                message: format!(
                    "changed path '{changed}' is outside owned_paths fence ({})",
                    owned_paths.join(", ")
                ),
            });
        }
    }
    findings
}

/// Pure intra-layer module dependency checker.
///
/// - Builds a directed sibling-module graph within each configured layer.
/// - Emits `FindingKind::ModuleCycle` if any cycle exists among distinct sibling modules.
/// - If `config.max_module_fan_out` is `Some(cap)`, emits `FindingKind::ModuleFanOutExceeded`
///   for any module whose distinct intra-layer sibling import count exceeds `cap`.
pub fn check_intra_layer_modules(
    config: &BoundaryConfig,
    files: &[SourceFile],
) -> Vec<StaticFinding> {
    if config.layers.is_empty() {
        return Vec::new();
    }

    let mut findings = Vec::new();

    for layer in &config.layers {
        let graph = build_intra_layer_graph(layer, files);
        if graph.edges.is_empty() {
            continue;
        }

        if let Some(cycle) = find_layer_cycle(&graph.edges) {
            let start_mod = cycle.first().map_or("", String::as_str);
            let path = graph
                .module_files
                .get(start_mod)
                .cloned()
                .unwrap_or_else(|| ".swarm.toml".to_owned());
            let line = cycle
                .windows(2)
                .next()
                .and_then(|pair| {
                    graph
                        .edge_lines
                        .get(&(pair[0].clone(), pair[1].clone()))
                        .copied()
                })
                .unwrap_or(1);
            findings.push(StaticFinding {
                kind: FindingKind::ModuleCycle,
                path,
                line,
                message: format!(
                    "intra-layer module cycle in layer '{}': {}",
                    layer.name,
                    cycle.join(" -> ")
                ),
            });
        }

        if let Some(cap) = config.max_module_fan_out {
            for (src_mod, targets) in &graph.edges {
                if targets.len() > cap {
                    let path = graph
                        .module_files
                        .get(src_mod)
                        .cloned()
                        .unwrap_or_else(|| ".swarm.toml".to_owned());
                    findings.push(StaticFinding {
                        kind: FindingKind::ModuleFanOutExceeded,
                        path,
                        line: 1,
                        message: format!(
                            "module '{}::{src_mod}' imports {} distinct sibling modules (max_module_fan_out = {cap})",
                            layer.name,
                            targets.len()
                        ),
                    });
                }
            }
        }
    }

    findings
}

/// Computes sorted, deduplicated production source module identifiers touched by `changed_files`
/// (skipping dotfiles/metadata, test files, and non-source assets like `packs/*`).
pub fn compute_modules_touched(config: &BoundaryConfig, changed_files: &[String]) -> Vec<String> {
    let mut touched = BTreeSet::new();
    for raw in changed_files {
        let norm = normalize_rel_path(raw);
        if norm.is_empty() || is_non_module_noise_path(&norm) {
            continue;
        }
        if let Some(layer) = classify_layer(&config.layers, &norm) {
            if let Some(mod_id) = module_id_in_layer(layer, &norm) {
                touched.insert(format!("{}::{mod_id}", layer.name));
            } else {
                touched.insert(layer.name.clone());
            }
        } else if is_source_module_ext(&norm) {
            if let Some(stem) = fallback_module_label(&norm) {
                touched.insert(stem);
            }
        }
    }
    touched.into_iter().collect()
}

/// Computes directed intra-layer and cross-layer module edges newly introduced in `after_files`
/// compared against `before_files` (within the context of `all_after_files`).
pub fn compute_new_module_edges(
    config: &BoundaryConfig,
    before_files: &[SourceFile],
    after_files: &[SourceFile],
    all_after_files: &[SourceFile],
) -> Vec<[String; 2]> {
    if config.layers.is_empty() || after_files.is_empty() {
        return Vec::new();
    }

    let known_all = collect_layer_module_index(config, all_after_files);
    let before_edges = extract_qualified_edges(config, before_files, &known_all);
    let after_edges = extract_qualified_edges(config, after_files, &known_all);

    after_edges.difference(&before_edges).cloned().collect()
}

/// Pure manifest dependency purity checker for `Cargo.toml` (`[dependencies]`) and
/// `package.json` (`dependencies`).
///
/// Resolves forbidden dependencies from `config.forbidden_manifest_deps` (matching either a layer
/// name whose `paths` match the manifest, or a direct path glob key) and emits
/// `FindingKind::ImpureManifestDep` for each forbidden dependency declared.
pub fn check_manifest_purity(
    config: &BoundaryConfig,
    manifests: &[SourceFile],
) -> Vec<StaticFinding> {
    if config.forbidden_manifest_deps.is_empty() {
        return Vec::new();
    }

    let mut findings = Vec::new();

    for manifest in manifests {
        let norm = normalize_rel_path(&manifest.path);
        let forbidden = resolve_forbidden_manifest_deps(config, &norm);
        if forbidden.is_empty() {
            continue;
        }

        let declared = if is_cargo_manifest(&norm) {
            parse_cargo_dependencies(&manifest.content)
        } else if is_package_json_manifest(&norm) {
            parse_package_json_dependencies(&manifest.content)
        } else {
            continue;
        };

        for (dep, line) in declared {
            if forbidden.contains(&dep) {
                findings.push(StaticFinding {
                    kind: FindingKind::ImpureManifestDep,
                    path: manifest.path.clone(),
                    line,
                    message: format!(
                        "manifest '{}' declares forbidden dependency '{dep}'",
                        manifest.path
                    ),
                });
            }
        }
    }

    findings
}

/// Pure blast-radius checker with an advisory file-size report.
///
/// - Touched files ending above `max_file_lines` that grew (`after_lines > before_lines`) are
///   returned as advisory `OversizedFileGrowth` records; they never produce a finding.
/// - Untouched files and files that shrink or stay equal are never reported.
/// - When `max_files_per_worker` is `Some(cap)` and `changed_files.len() > cap`, emits
///   `FindingKind::BlastRadiusExceeded`.
pub fn check_blast_radius_ratchet(
    config: &BlastRadiusConfig,
    before_files: &[SourceFile],
    after_files: &[SourceFile],
    changed_files: &[String],
) -> (Vec<StaticFinding>, Vec<OversizedFileGrowth>) {
    let mut findings = Vec::new();
    let mut growths = Vec::new();

    let mut seen_changed = BTreeSet::new();
    let mut unique_changed: Vec<(String, String)> = Vec::new();
    for raw in changed_files {
        let norm = normalize_rel_path(raw);
        if !norm.is_empty() && seen_changed.insert(norm.clone()) {
            unique_changed.push((raw.clone(), norm));
        }
    }

    if let Some(cap) = config.max_files_per_worker {
        if unique_changed.len() > cap {
            findings.push(StaticFinding {
                kind: FindingKind::BlastRadiusExceeded,
                path: ".swarm.toml".to_owned(),
                line: 1,
                message: format!(
                    "worker modified {} files, exceeding blast_radius.max_files_per_worker ({cap})",
                    unique_changed.len()
                ),
            });
        }
    }

    let Some(max_lines) = config.max_file_lines else {
        return (findings, growths);
    };

    let before_counts: BTreeMap<String, usize> = before_files
        .iter()
        .map(|f| (normalize_rel_path(&f.path), f.content.lines().count()))
        .collect();
    let after_counts: BTreeMap<String, usize> = after_files
        .iter()
        .map(|f| (normalize_rel_path(&f.path), f.content.lines().count()))
        .collect();

    for (raw_path, norm_path) in unique_changed {
        let Some(&after_lines) = after_counts.get(&norm_path) else {
            continue;
        };
        let before_lines = before_counts.get(&norm_path).copied().unwrap_or(0);
        if after_lines > max_lines && after_lines > before_lines {
            growths.push(OversizedFileGrowth {
                path: raw_path,
                before_lines,
                after_lines,
                max_file_lines: max_lines,
            });
        }
    }

    (findings, growths)
}

/// Pure newly-introduced dead-export detector across Rust, TypeScript/JS, and Python.
///
/// - Extracts public/exported symbols introduced in `changed_files` (`after_files` minus
///   `before_files`), skipping test files, `#[cfg(test)]` tails, and `main.rs`.
/// - Returns `(findings, new_pub_symbols, unwired_new_exports)`, emitting `FindingKind::DeadExport`
///   for each newly added public symbol with zero references in any other file of `all_after_files`.
pub fn check_dead_exports(
    before_files: &[SourceFile],
    after_files: &[SourceFile],
    changed_files: &[String],
    all_after_files: &[SourceFile],
) -> (Vec<StaticFinding>, Vec<String>, Vec<String>) {
    let before_map: BTreeMap<String, &str> = before_files
        .iter()
        .map(|f| (normalize_rel_path(&f.path), f.content.as_str()))
        .collect();
    let after_map: BTreeMap<String, &SourceFile> = after_files
        .iter()
        .map(|f| (normalize_rel_path(&f.path), f))
        .collect();
    let all_after_norm: Vec<(String, &str)> = all_after_files
        .iter()
        .map(|f| (normalize_rel_path(&f.path), f.content.as_str()))
        .collect();

    let mut findings = Vec::new();
    let mut new_pub_symbols = Vec::new();
    let mut unwired_new_exports = Vec::new();
    let mut seen_new_syms = BTreeSet::new();
    let mut seen_changed = BTreeSet::new();

    for raw_changed in changed_files {
        let norm = normalize_rel_path(raw_changed);
        if norm.is_empty()
            || !seen_changed.insert(norm.clone())
            || is_test_path(&norm)
            || is_main_entry_path(&norm)
        {
            continue;
        }

        let after_content = after_map
            .get(&norm)
            .map(|f| f.content.as_str())
            .or_else(|| {
                all_after_norm
                    .iter()
                    .find(|(p, _)| p == &norm)
                    .map(|(_, c)| *c)
            });
        let Some(after_content) = after_content else {
            continue;
        };

        let before_syms: BTreeSet<String> = before_map
            .get(&norm)
            .map(|before_content| {
                extract_public_exports(&norm, before_content)
                    .into_iter()
                    .map(|(sym, _)| sym)
                    .collect()
            })
            .unwrap_or_default();

        let after_exports = extract_public_exports(&norm, after_content);
        let mut seen_in_file = BTreeSet::new();

        for (sym, line_no) in after_exports {
            if before_syms.contains(&sym) || !seen_in_file.insert(sym.clone()) {
                continue;
            }
            if !seen_new_syms.insert(sym.clone()) {
                continue;
            }
            new_pub_symbols.push(sym.clone());

            let referenced_elsewhere = all_after_norm.iter().any(|(other_path, other_content)| {
                other_path != &norm && contains_identifier(other_content, &sym)
            });
            let referenced_in_same_file =
                is_referenced_in_defining_file(&norm, after_content, &sym, line_no);
            if !referenced_elsewhere && !referenced_in_same_file {
                unwired_new_exports.push(sym.clone());
                findings.push(StaticFinding {
                    kind: FindingKind::DeadExport,
                    path: raw_changed.clone(),
                    line: line_no,
                    message: format!(
                        "newly exported symbol '{sym}' in '{raw_changed}' has zero references in other files"
                    ),
                });
            }
        }
    }

    (findings, new_pub_symbols, unwired_new_exports)
}

/// Pure cross-boundary contract fixture checker.
///
/// - For each `ContractSpec`, if neither `producer_layer` nor `consumer_layer` is touched by
///   `changed_files`, emits 0 findings.
/// - If either layer is touched, requires `shared_fixture` to exist in `all_files` AND to be
///   referenced by at least one consumer/integration test file in `all_files`; otherwise emits
///   `FindingKind::MissingContractFixture`.
pub fn check_contract_fixtures(
    contracts: &[ContractSpec],
    config: &BoundaryConfig,
    changed_files: &[String],
    all_files: &[SourceFile],
) -> Vec<StaticFinding> {
    if contracts.is_empty() {
        return Vec::new();
    }

    let mut findings = Vec::new();

    for contract in contracts {
        let touches_boundary = changed_files.iter().any(|path| {
            let norm = normalize_rel_path(path);
            classify_layer(&config.layers, &norm).is_some_and(|layer| {
                layer.name == contract.producer_layer || layer.name == contract.consumer_layer
            })
        });
        if !touches_boundary {
            continue;
        }

        let fixture_norm = normalize_rel_path(&contract.shared_fixture);
        let fixture_exists = !fixture_norm.is_empty()
            && all_files
                .iter()
                .any(|f| normalize_rel_path(&f.path) == fixture_norm);

        let referenced_by_consumer_test = !fixture_norm.is_empty()
            && all_files.iter().any(|f| {
                let norm = normalize_rel_path(&f.path);
                if norm == fixture_norm {
                    return false;
                }
                is_consumer_or_integration_test_referencing(
                    &norm,
                    &f.content,
                    &fixture_norm,
                    contract,
                    config,
                )
            });

        if !(fixture_exists && referenced_by_consumer_test) {
            let message = if fixture_exists {
                format!(
                    "contract '{}' ({} -> {}) shared fixture '{}' is not referenced by any consumer/integration test",
                    contract.name,
                    contract.producer_layer,
                    contract.consumer_layer,
                    contract.shared_fixture
                )
            } else {
                format!(
                    "contract '{}' ({} -> {}) requires shared fixture '{}' which does not exist",
                    contract.name,
                    contract.producer_layer,
                    contract.consumer_layer,
                    contract.shared_fixture
                )
            };
            findings.push(StaticFinding {
                kind: FindingKind::MissingContractFixture,
                path: contract.shared_fixture.clone(),
                line: 1,
                message,
            });
        }
    }

    findings
}

// =========================================================================
// Pure Internal Helpers
// =========================================================================

pub(crate) fn normalize_rel_path(raw: &str) -> String {
    raw.trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_owned()
}

fn is_main_entry_path(norm_path: &str) -> bool {
    norm_path == "main.rs" || norm_path.ends_with("/main.rs")
}

fn has_ext(path: &str, ext: &str) -> bool {
    let filename = path.rsplit('/').next().unwrap_or(path);
    filename
        .rsplit_once('.')
        .is_some_and(|(_, found)| found.eq_ignore_ascii_case(ext))
}

fn is_non_module_noise_path(norm_path: &str) -> bool {
    norm_path.split('/').any(|seg| seg.starts_with('.'))
        || norm_path.starts_with("packs/")
        || is_contract_test_path(norm_path)
}

fn is_source_module_ext(norm_path: &str) -> bool {
    has_ext(norm_path, "rs")
        || is_js_ts_path(norm_path)
        || has_ext(norm_path, "py")
        || has_ext(norm_path, "go")
        || has_ext(norm_path, "swift")
}

/// Checks whether `sym` is referenced on any production code line of its own defining file
/// outside its declaration line (`def_line`), stopping before any Rust `#[cfg(test)]` tail.
fn is_referenced_in_defining_file(
    norm_path: &str,
    content: &str,
    sym: &str,
    def_line: usize,
) -> bool {
    let is_rust = has_ext(norm_path, "rs");
    let is_py = has_ext(norm_path, "py");

    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw_line.trim();
        if is_rust && trimmed.starts_with("#[cfg(test)]") {
            break;
        }
        if line_no == def_line || trimmed.is_empty() {
            continue;
        }
        if !is_py && (trimmed.starts_with("/*") || trimmed.starts_with('*')) {
            continue;
        }
        let code = if is_py {
            trimmed.split('#').next().unwrap_or("")
        } else {
            strip_line_comment(trimmed)
        };
        if contains_identifier(code, sym) {
            return true;
        }
    }
    false
}

fn is_contract_test_path(norm_path: &str) -> bool {
    is_test_path(norm_path)
        || norm_path.ends_with(".test.js")
        || norm_path.ends_with(".test.jsx")
        || norm_path.ends_with(".spec.ts")
        || norm_path.ends_with(".spec.tsx")
        || norm_path.ends_with(".spec.js")
        || norm_path.ends_with(".spec.jsx")
        || norm_path.ends_with("_test.go")
        || norm_path.ends_with("Tests.swift")
}

fn is_consumer_or_integration_test_referencing(
    norm_path: &str,
    content: &str,
    fixture_norm: &str,
    contract: &ContractSpec,
    config: &BoundaryConfig,
) -> bool {
    let layer_name = classify_layer(&config.layers, norm_path).map(|l| l.name.as_str());

    if is_contract_test_path(norm_path) {
        // Producer-only unit tests do not satisfy consumer/integration test coverage.
        if layer_name == Some(contract.producer_layer.as_str())
            && contract.producer_layer != contract.consumer_layer
        {
            return false;
        }
        return content.contains(fixture_norm);
    }

    // Inline Rust `#[cfg(test)]` tail inside a consumer-layer file also counts as a consumer test.
    if has_ext(norm_path, "rs") && layer_name == Some(contract.consumer_layer.as_str()) {
        if let Some(pos) = content.find("#[cfg(test)]") {
            return content[pos..].contains(fixture_norm);
        }
    }

    false
}

struct IntraLayerGraph {
    edges: BTreeMap<String, BTreeSet<String>>,
    module_files: BTreeMap<String, String>,
    edge_lines: BTreeMap<(String, String), usize>,
}

fn build_intra_layer_graph(layer: &LayerSpec, files: &[SourceFile]) -> IntraLayerGraph {
    let mut layer_files: Vec<(&SourceFile, String, String)> = Vec::new();
    let mut module_files: BTreeMap<String, String> = BTreeMap::new();
    let mut known_modules: BTreeSet<String> = BTreeSet::new();
    let mut stem_to_mod: BTreeMap<String, String> = BTreeMap::new();

    for file in files {
        let norm = normalize_rel_path(&file.path);
        if is_test_path(&norm) {
            continue;
        }
        if !layer
            .paths
            .iter()
            .any(|pat| matches_simple_glob(&normalize_rel_path(pat), &norm))
        {
            continue;
        }
        let Some(mod_id) = module_id_in_layer(layer, &norm) else {
            continue;
        };
        known_modules.insert(mod_id.clone());
        module_files
            .entry(mod_id.clone())
            .or_insert_with(|| file.path.clone());
        if let Some(stem_key) = js_ts_stem_key(&norm) {
            stem_to_mod.insert(stem_key, mod_id.clone());
        }
        layer_files.push((file, norm, mod_id));
    }

    let mut edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut edge_lines: BTreeMap<(String, String), usize> = BTreeMap::new();

    for (file, norm, src_mod) in &layer_files {
        let imported =
            extract_intra_layer_imports(layer, norm, &file.content, &known_modules, &stem_to_mod);
        for (dst_mod, line_no) in imported {
            if &dst_mod != src_mod && known_modules.contains(&dst_mod) {
                edges
                    .entry(src_mod.clone())
                    .or_default()
                    .insert(dst_mod.clone());
                edge_lines
                    .entry((src_mod.clone(), dst_mod))
                    .or_insert(line_no);
            }
        }
    }

    IntraLayerGraph {
        edges,
        module_files,
        edge_lines,
    }
}

fn collect_layer_module_index(
    config: &BoundaryConfig,
    files: &[SourceFile],
) -> BTreeMap<String, BTreeSet<String>> {
    let mut index: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for file in files {
        let norm = normalize_rel_path(&file.path);
        if is_test_path(&norm) {
            continue;
        }
        if let Some(layer) = classify_layer(&config.layers, &norm) {
            if let Some(mod_id) = module_id_in_layer(layer, &norm) {
                index.entry(layer.name.clone()).or_default().insert(mod_id);
            }
        }
    }
    index
}

fn extract_qualified_edges(
    config: &BoundaryConfig,
    files: &[SourceFile],
    known_by_layer: &BTreeMap<String, BTreeSet<String>>,
) -> BTreeSet<[String; 2]> {
    let mut out = BTreeSet::new();
    let mut stem_by_layer: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for file in files {
        let norm = normalize_rel_path(&file.path);
        if let Some(layer) = classify_layer(&config.layers, &norm) {
            if let (Some(mod_id), Some(stem_key)) =
                (module_id_in_layer(layer, &norm), js_ts_stem_key(&norm))
            {
                stem_by_layer
                    .entry(layer.name.clone())
                    .or_default()
                    .insert(stem_key, mod_id);
            }
        }
    }

    for file in files {
        let norm = normalize_rel_path(&file.path);
        if is_test_path(&norm) {
            continue;
        }
        let Some(src_layer) = classify_layer(&config.layers, &norm) else {
            continue;
        };
        let Some(src_mod) = module_id_in_layer(src_layer, &norm) else {
            continue;
        };
        let src_qual = format!("{}::{src_mod}", src_layer.name);

        let empty_set = BTreeSet::new();
        let empty_map = BTreeMap::new();
        let known_same = known_by_layer.get(&src_layer.name).unwrap_or(&empty_set);
        let stem_map = stem_by_layer.get(&src_layer.name).unwrap_or(&empty_map);

        for (dst_mod, _) in
            extract_intra_layer_imports(src_layer, &norm, &file.content, known_same, stem_map)
        {
            if dst_mod != src_mod && known_same.contains(&dst_mod) {
                out.insert([src_qual.clone(), format!("{}::{dst_mod}", src_layer.name)]);
            }
        }

        // Cross-layer Rust imports (`crate::<other_layer>::<mod>`).
        if has_ext(&norm, "rs") {
            for stmt in collect_rust_use_statements(&file.content) {
                for other_layer in &config.layers {
                    if other_layer.name == src_layer.name {
                        continue;
                    }
                    let prefix = format!("crate::{}::", other_layer.name);
                    if let Some(pos) = stmt.text.find(&prefix) {
                        for target in parse_rust_use_targets(&stmt.text[pos + prefix.len()..]) {
                            if known_by_layer
                                .get(&other_layer.name)
                                .is_some_and(|set| set.contains(&target))
                            {
                                out.insert([
                                    src_qual.clone(),
                                    format!("{}::{target}", other_layer.name),
                                ]);
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

fn layer_static_prefix(layer: &LayerSpec, norm_path: &str) -> Option<String> {
    for pat in &layer.paths {
        let norm_pat = normalize_rel_path(pat);
        if !matches_simple_glob(&norm_pat, norm_path) {
            continue;
        }
        let prefix = norm_pat
            .split('*')
            .next()
            .unwrap_or("")
            .trim_end_matches('/');
        if prefix.is_empty() {
            return Some(String::new());
        }
        if norm_path == prefix {
            return Some(String::new());
        }
        if norm_path.starts_with(&format!("{prefix}/")) {
            return Some(format!("{prefix}/"));
        }
    }
    None
}

fn module_id_in_layer(layer: &LayerSpec, norm_path: &str) -> Option<String> {
    let prefix = layer_static_prefix(layer, norm_path)?;
    let rel = norm_path.strip_prefix(&prefix).unwrap_or(norm_path);
    if rel.is_empty() {
        return None;
    }

    if has_ext(norm_path, "rs") {
        if rel == "mod.rs" || rel == "lib.rs" {
            return None;
        }
        let first = rel.split('/').next()?;
        let stem = first.strip_suffix(".rs").unwrap_or(first);
        return (!stem.is_empty()).then(|| stem.to_owned());
    }

    if is_js_ts_path(norm_path) {
        let stripped = strip_js_ts_ext(rel);
        let stripped = stripped.strip_suffix("/index").unwrap_or(stripped);
        if stripped == "index" || stripped.is_empty() {
            return None;
        }
        return Some(stripped.to_owned());
    }

    if has_ext(norm_path, "py") {
        let stripped = rel.strip_suffix(".py").unwrap_or(rel);
        let stripped = stripped.strip_suffix("/__init__").unwrap_or(stripped);
        if stripped == "__init__" || stripped.is_empty() {
            return None;
        }
        return Some(stripped.to_owned());
    }

    fallback_module_label(rel)
}

fn fallback_module_label(norm_path: &str) -> Option<String> {
    let trimmed = norm_path.trim_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let no_ext = trimmed.rsplit_once('.').map_or(trimmed, |(base, _)| base);
    (!no_ext.is_empty()).then(|| no_ext.to_owned())
}

fn is_js_ts_path(path: &str) -> bool {
    const EXTS: &[&str] = &[".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs"];
    EXTS.iter().any(|ext| path.ends_with(ext))
}

fn strip_js_ts_ext(path: &str) -> &str {
    const EXTS: &[&str] = &[".tsx", ".jsx", ".mjs", ".cjs", ".ts", ".js"];
    for ext in EXTS {
        if let Some(s) = path.strip_suffix(ext) {
            return s;
        }
    }
    path
}

fn js_ts_stem_key(norm_path: &str) -> Option<String> {
    if !is_js_ts_path(norm_path) {
        return None;
    }
    let stripped = strip_js_ts_ext(norm_path);
    let stripped = stripped.strip_suffix("/index").unwrap_or(stripped);
    Some(stripped.to_owned())
}

struct RustUseStmt {
    line: usize,
    text: String,
}

fn collect_rust_use_statements(content: &str) -> Vec<RustUseStmt> {
    let mut out = Vec::new();
    let mut accum: Option<(usize, String)> = None;

    for (idx, raw_line) in content.lines().enumerate() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with("#[cfg(test)]") {
            break;
        }
        let code = strip_line_comment(trimmed).trim();
        if code.is_empty() {
            continue;
        }

        if let Some((start_line, mut buf)) = accum.take() {
            buf.push(' ');
            buf.push_str(code);
            if code.contains(';') {
                out.push(RustUseStmt {
                    line: start_line,
                    text: buf,
                });
            } else {
                accum = Some((start_line, buf));
            }
            continue;
        }

        if code.starts_with("use ") || code.starts_with("pub use ") {
            let line_no = idx + 1;
            if code.contains(';') {
                out.push(RustUseStmt {
                    line: line_no,
                    text: code.to_owned(),
                });
            } else {
                accum = Some((line_no, code.to_owned()));
            }
        }
    }
    out
}

fn strip_line_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_quote = false;
    let mut escaped = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_quote {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_quote = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_quote = true;
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            return &line[..i];
        }
        i += 1;
    }
    line
}

fn parse_rust_use_targets(rest: &str) -> Vec<String> {
    let trimmed = rest.trim();
    let mut targets = Vec::new();
    if let Some(inner) = trimmed.strip_prefix('{') {
        let body = inner.split('}').next().unwrap_or("");
        for item in body.split(',') {
            let seg = item
                .trim()
                .split("::")
                .next()
                .unwrap_or("")
                .split_whitespace()
                .next()
                .unwrap_or("");
            if is_valid_ident(seg) && seg != "self" && seg != "super" && seg != "crate" {
                targets.push(seg.to_owned());
            }
        }
    } else {
        let seg = trimmed
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .next()
            .unwrap_or("");
        if is_valid_ident(seg) && seg != "self" && seg != "super" && seg != "crate" {
            targets.push(seg.to_owned());
        }
    }
    targets
}

fn extract_intra_layer_imports(
    layer: &LayerSpec,
    norm_path: &str,
    content: &str,
    known_modules: &BTreeSet<String>,
    stem_to_mod: &BTreeMap<String, String>,
) -> Vec<(String, usize)> {
    let mut imports = Vec::new();

    if has_ext(norm_path, "rs") {
        let prefix = format!("crate::{}::", layer.name);
        let is_top_level_in_layer = layer_static_prefix(layer, norm_path)
            .and_then(|p| norm_path.strip_prefix(&p))
            .is_some_and(|rel| !rel.contains('/'));

        for stmt in collect_rust_use_statements(content) {
            if let Some(pos) = stmt.text.find(&prefix) {
                for target in parse_rust_use_targets(&stmt.text[pos + prefix.len()..]) {
                    if known_modules.contains(&target) {
                        imports.push((target, stmt.line));
                    }
                }
            } else if is_top_level_in_layer {
                if let Some(pos) = stmt.text.find("super::") {
                    for target in parse_rust_use_targets(&stmt.text[pos + "super::".len()..]) {
                        if known_modules.contains(&target) {
                            imports.push((target, stmt.line));
                        }
                    }
                }
            }
        }
        return imports;
    }

    if is_js_ts_path(norm_path) {
        let parent_dir = norm_path.rsplit_once('/').map_or("", |(dir, _)| dir);
        for (idx, raw_line) in content.lines().enumerate() {
            let trimmed = strip_line_comment(raw_line.trim()).trim();
            if !(trimmed.starts_with("import ")
                || trimmed.starts_with("export ")
                || trimmed.contains("require("))
            {
                continue;
            }
            for spec in extract_quoted_strings(trimmed) {
                if !(spec.starts_with("./") || spec.starts_with("../")) {
                    continue;
                }
                let resolved = resolve_relative_path(parent_dir, &spec);
                let resolved_stem = strip_js_ts_ext(&resolved);
                let resolved_stem = resolved_stem
                    .strip_suffix("/index")
                    .unwrap_or(resolved_stem);
                if let Some(target_mod) = stem_to_mod.get(resolved_stem) {
                    imports.push((target_mod.clone(), idx + 1));
                }
            }
        }
        return imports;
    }

    if has_ext(norm_path, "py") {
        let layer_dot = format!("{}.", layer.name);
        for (idx, raw_line) in content.lines().enumerate() {
            let trimmed = raw_line.trim();
            if trimmed.starts_with('#') {
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix("from ") {
                let mod_part = rest.split_whitespace().next().unwrap_or("");
                let candidate = mod_part
                    .strip_prefix('.')
                    .or_else(|| mod_part.strip_prefix(&layer_dot))
                    .unwrap_or("")
                    .trim_start_matches('.')
                    .replace('.', "/");
                if known_modules.contains(&candidate) {
                    imports.push((candidate, idx + 1));
                }
            } else if let Some(rest) = trimmed.strip_prefix("import ") {
                for item in rest.split(',') {
                    let mod_part = item.split_whitespace().next().unwrap_or("");
                    if let Some(sub) = mod_part.strip_prefix(&layer_dot) {
                        let candidate = sub.replace('.', "/");
                        if known_modules.contains(&candidate) {
                            imports.push((candidate, idx + 1));
                        }
                    }
                }
            }
        }
    }

    imports
}

fn extract_quoted_strings(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let q = chars[i];
        if q == '"' || q == '\'' {
            i += 1;
            let mut buf = String::new();
            let mut escaped = false;
            while i < chars.len() {
                let c = chars[i];
                if escaped {
                    buf.push(c);
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == q {
                    break;
                } else {
                    buf.push(c);
                }
                i += 1;
            }
            out.push(buf);
        }
        i += 1;
    }
    out
}

fn resolve_relative_path(base_dir: &str, rel: &str) -> String {
    let mut parts: Vec<&str> = base_dir
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    for seg in rel.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

fn resolve_forbidden_manifest_deps(config: &BoundaryConfig, norm_path: &str) -> BTreeSet<String> {
    let mut forbidden = BTreeSet::new();
    if let Some(layer) = classify_layer(&config.layers, norm_path) {
        if let Some(deps) = config.forbidden_manifest_deps.get(&layer.name) {
            forbidden.extend(deps.iter().cloned());
        }
    }
    for (key, deps) in &config.forbidden_manifest_deps {
        let is_layer_name = config.layers.iter().any(|l| &l.name == key);
        if !is_layer_name && matches_simple_glob(&normalize_rel_path(key), norm_path) {
            forbidden.extend(deps.iter().cloned());
        }
    }
    forbidden
}

fn is_cargo_manifest(norm_path: &str) -> bool {
    norm_path == "Cargo.toml" || norm_path.ends_with("/Cargo.toml")
}

fn is_package_json_manifest(norm_path: &str) -> bool {
    norm_path == "package.json" || norm_path.ends_with("/package.json")
}

fn parse_cargo_dependencies(content: &str) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    if let Ok(val) = toml::from_str::<toml::Value>(content) {
        if let Some(table) = val.get("dependencies").and_then(toml::Value::as_table) {
            for (dep_key, dep_val) in table {
                let line = find_toml_dep_line(content, dep_key).unwrap_or(1);
                out.push((dep_key.clone(), line));
                if let Some(pkg) = dep_val
                    .as_table()
                    .and_then(|t| t.get("package"))
                    .and_then(toml::Value::as_str)
                {
                    if pkg != dep_key {
                        out.push((pkg.to_owned(), line));
                    }
                }
            }
        }
        return out;
    }

    // Fallback line-based parser if TOML has syntax quirks.
    let mut in_deps = false;
    for (idx, raw_line) in content.lines().enumerate() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_deps = trimmed == "[dependencies]";
            continue;
        }
        if in_deps {
            if let Some((key, _)) = trimmed.split_once('=') {
                let dep = key.trim().trim_matches('"').trim_matches('\'');
                if !dep.is_empty() {
                    out.push((dep.to_owned(), idx + 1));
                }
            }
        }
    }
    out
}

fn find_toml_dep_line(content: &str, dep_key: &str) -> Option<usize> {
    let mut in_deps = false;
    for (idx, raw_line) in content.lines().enumerate() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_deps = trimmed == "[dependencies]"
                || trimmed == format!("[dependencies.{dep_key}]")
                || trimmed == format!("[dependencies.\"{dep_key}\"]");
            if trimmed == format!("[dependencies.{dep_key}]")
                || trimmed == format!("[dependencies.\"{dep_key}\"]")
            {
                return Some(idx + 1);
            }
            continue;
        }
        if in_deps {
            if let Some((key, _)) = trimmed.split_once('=') {
                let cleaned = key.trim().trim_matches('"').trim_matches('\'');
                if cleaned == dep_key {
                    return Some(idx + 1);
                }
            }
        }
    }
    None
}

fn parse_package_json_dependencies(content: &str) -> Vec<(String, usize)> {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(content) else {
        return Vec::new();
    };
    let Some(deps) = val
        .get("dependencies")
        .and_then(serde_json::Value::as_object)
    else {
        return Vec::new();
    };
    deps.keys()
        .map(|dep| {
            let quoted = format!("\"{dep}\"");
            let line = content
                .lines()
                .enumerate()
                .find(|(_, l)| l.contains(&quoted))
                .map_or(1, |(i, _)| i + 1);
            (dep.clone(), line)
        })
        .collect()
}

fn extract_public_exports(norm_path: &str, content: &str) -> Vec<(String, usize)> {
    if has_ext(norm_path, "rs") {
        extract_rust_public_exports(content)
    } else if is_js_ts_path(norm_path) {
        extract_ts_public_exports(content)
    } else if has_ext(norm_path, "py") {
        extract_python_public_exports(content)
    } else {
        Vec::new()
    }
}

fn extract_rust_public_exports(content: &str) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    let mut brace_depth = 0usize;

    for (idx, raw_line) in content.lines().enumerate() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with("#[cfg(test)]") {
            break;
        }
        let code = strip_line_comment(trimmed).trim();
        if brace_depth == 0 {
            if let Some(sym) = parse_rust_pub_item_name(code) {
                out.push((sym, idx + 1));
            }
        }
        brace_depth = brace_depth.saturating_add_signed(rust_brace_delta(code));
    }
    out
}

fn parse_rust_pub_item_name(code: &str) -> Option<String> {
    let rest = code.strip_prefix("pub ")?.trim_start();
    // Skip modifiers (`async`, `const` before `fn`, `unsafe`, `extern "..."`)
    let mut tokens = rest.split_whitespace();
    let first = tokens.next()?;
    let ident_raw = match first {
        "fn" | "struct" | "enum" | "trait" | "static" | "type" => tokens.next()?,
        "const" => {
            let next = tokens.next()?;
            if next == "fn" || next == "unsafe" {
                if next == "unsafe" {
                    let kw = tokens.next()?;
                    if kw != "fn" {
                        return None;
                    }
                    tokens.next()?
                } else {
                    tokens.next()?
                }
            } else {
                next
            }
        }
        "async" => {
            let next = tokens.next()?;
            if next == "unsafe" {
                if tokens.next()? != "fn" {
                    return None;
                }
                tokens.next()?
            } else if next == "fn" {
                tokens.next()?
            } else {
                return None;
            }
        }
        "unsafe" => {
            let next = tokens.next()?;
            if next == "fn" || next == "trait" {
                tokens.next()?
            } else {
                return None;
            }
        }
        _ => return None,
    };

    let ident = leading_ident(ident_raw);
    (!ident.is_empty()).then(|| ident.to_owned())
}

fn rust_brace_delta(code: &str) -> isize {
    let bytes = code.as_bytes();
    let mut delta = 0isize;
    let mut in_str = false;
    let mut escaped = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_str = true;
            i += 1;
            continue;
        }
        // Skip single-char literals like `'{'` or `'}'`.
        if b == b'\'' && i + 2 < bytes.len() && bytes[i + 2] == b'\'' {
            i += 3;
            continue;
        }
        if b == b'{' {
            delta += 1;
        } else if b == b'}' {
            delta -= 1;
        }
        i += 1;
    }
    delta
}

fn extract_ts_public_exports(content: &str) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    for (idx, raw_line) in content.lines().enumerate() {
        let code = strip_line_comment(raw_line.trim()).trim();
        let Some(rest) = code.strip_prefix("export ") else {
            continue;
        };
        let rest = rest.trim_start();
        let rest = rest.strip_prefix("declare ").unwrap_or(rest).trim_start();
        let rest = rest.strip_prefix("default ").unwrap_or(rest).trim_start();
        let rest = rest.strip_prefix("async ").unwrap_or(rest).trim_start();
        let rest = rest.strip_prefix("abstract ").unwrap_or(rest).trim_start();

        let mut tokens = rest.split_whitespace();
        let Some(kw) = tokens.next() else {
            continue;
        };
        if matches!(
            kw,
            "function" | "const" | "let" | "var" | "class" | "interface" | "type" | "enum"
        ) {
            if let Some(raw_ident) = tokens.next() {
                let ident = leading_ident(raw_ident);
                if !ident.is_empty() {
                    out.push((ident.to_owned(), idx + 1));
                }
            }
        }
    }
    out
}

fn extract_python_public_exports(content: &str) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    for (idx, raw_line) in content.lines().enumerate() {
        // Only top-level definitions (0 indentation).
        if raw_line.starts_with(' ') || raw_line.starts_with('\t') {
            continue;
        }
        let trimmed = raw_line.trim();
        let rest = trimmed
            .strip_prefix("async def ")
            .or_else(|| trimmed.strip_prefix("def "))
            .or_else(|| trimmed.strip_prefix("class "));
        let Some(after_kw) = rest else {
            continue;
        };
        let ident = leading_ident(after_kw.trim_start());
        if !ident.is_empty() && !ident.starts_with('_') {
            out.push((ident.to_owned(), idx + 1));
        }
    }
    out
}

fn leading_ident(s: &str) -> &str {
    let end = s.bytes().take_while(|b| is_ident_byte(*b)).count();
    let candidate = &s[..end];
    if is_valid_ident(candidate) {
        candidate
    } else {
        ""
    }
}

fn is_valid_ident(s: &str) -> bool {
    let mut bytes = s.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_') && bytes.all(is_ident_byte)
}

fn contains_identifier(haystack: &str, ident: &str) -> bool {
    if ident.is_empty() {
        return false;
    }
    let bytes = haystack.as_bytes();
    let mut offset = 0usize;
    while let Some(pos) = haystack[offset..].find(ident) {
        let start = offset + pos;
        let end = start + ident.len();
        let before_ok = start == 0 || !is_ident_byte(bytes[start - 1]);
        let after_ok = end == bytes.len() || !is_ident_byte(bytes[end]);
        if before_ok && after_ok {
            return true;
        }
        offset = start + 1;
    }
    false
}

const fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}
