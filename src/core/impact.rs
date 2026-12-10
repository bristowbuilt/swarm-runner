//! Pure impact-scanning models and engine (`core` layer: zero I/O).

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::core::checks::{BoundaryConfig, SourceFile};
use crate::core::pdd::matches_simple_glob;

/// Classification of a requested impact-scan target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImpactTargetKind {
    File,
    Module,
    Symbol,
    Route,
}

/// Classification of how a source line references an impact target.
///
/// Classification rules:
/// - `ReverseImporter`: import/require/use/mod statements referencing the target file or module
///   across Rust (`use crate::...`, `mod ...`), TS/JS (`import ... from`, `require(...)`),
///   Python (`import ...`, `from ... import ...`), and Swift (`import ...`).
/// - `DispatchSite`: `match`/`switch` headers or arm/`case` lines inside a `match`/`switch` block
///   referencing the target.
/// - `HttpCaller`: HTTP route registrations or client requests referencing `/api/...` routes.
/// - `IpcCaller`: desktop/IPC `invoke('...')` or `invoke("...")` calls referencing the target.
/// - `UiCaller`: JSX/TSX/UI component or handler usage (`<Target`, `onClick=...`) referencing the target.
/// - `McpTool`: MCP tool registry/dispatch/invocation references to the target tool name.
/// - `SymbolReference`: any other identifier/symbol reference to the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImpactHitKind {
    ReverseImporter,
    DispatchSite,
    HttpCaller,
    IpcCaller,
    UiCaller,
    McpTool,
    SymbolReference,
}

/// Single deterministic impact hit discovered across a repository snapshot.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ImpactHit {
    pub path: String,
    pub line: usize,
    pub kind: ImpactHitKind,
    pub target: String,
    pub target_kind: ImpactTargetKind,
    pub surface: String,
    pub snippet: String,
}

/// Deterministic architectural surface group of matched files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SurfaceChecklistGroup {
    pub surface: String,
    pub files: Vec<String>,
    pub hit_count: usize,
}

/// Complete, deterministically ordered impact-scan report.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ImpactReport {
    pub targets: Vec<String>,
    pub hits: Vec<ImpactHit>,
    pub checklist: Vec<SurfaceChecklistGroup>,
    pub total_files_matched: usize,
    pub truncated: bool,
}

const KNOWN_FILE_EXTS: &[&str] = &[
    ".rs", ".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".py", ".swift", ".go", ".html", ".htm",
    ".toml", ".json", ".css", ".sql", ".md", ".yaml", ".yml",
];

const JS_TS_EXTS: &[&str] = &[".tsx", ".ts", ".jsx", ".js", ".mjs", ".cjs"];

const UI_FILE_EXTS: &[&str] = &[
    ".tsx", ".jsx", ".html", ".htm", ".vue", ".svelte", ".swift", ".ts", ".js",
];

const MAX_SNIPPET_CHARS: usize = 160;

#[derive(Debug, Clone)]
struct CompiledLayer {
    name: String,
    normalized_paths: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
struct ActiveTarget {
    idx: usize,
    allow_js_rel: bool,
    allow_py_rel: bool,
}

/// Reusable per-worker scratch buffers for zero-allocation line scanning.
#[derive(Debug, Default, Clone)]
pub struct ImpactScratch {
    code_buf: String,
    dispatch_depths: Vec<i32>,
    active_targets: Vec<ActiveTarget>,
}

/// Precompiled, immutable impact matcher (`Send + Sync`) with whole-file fast-reject prefiltering.
#[derive(Debug, Clone)]
pub struct ImpactMatcher {
    parsed_targets: Vec<ParsedTarget>,
    normalized_targets: Vec<String>,
    layers: Vec<CompiledLayer>,
}

#[derive(Debug, Clone)]
struct ParsedTarget {
    raw: String,
    kind: ImpactTargetKind,
    norm_path: String,
    canonical_stem: String,
    rust_mod_path: Option<String>,
    rust_parent_mod: Option<String>,
    rust_parent_dir: Option<String>,
    rust_leaf: Option<String>,
    py_dotted_path: Option<String>,
    py_parent_dotted: Option<String>,
    py_leaf: Option<String>,
    swift_module: Option<String>,
    rust_grouped_prefix: Option<String>,
    rust_super_ref: Option<String>,
    rust_self_ref: Option<String>,
    ui_open_pat: String,
    ui_close_pat: String,
    mcp_prefix_pat: String,
    double_quoted: String,
    single_quoted: String,
    prefilter_needles: Vec<String>,
    prefilter_always_pass: bool,
    js_relative_stem_leaf: Option<String>,
    py_relative_dir_needle: Option<String>,
}

impl ImpactMatcher {
    /// Precompiles boundary layers, parsed targets, and whole-file prefilter needles once.
    pub fn new(boundaries: &BoundaryConfig, targets: &[String]) -> Self {
        let parsed_targets = parse_targets(targets);
        let normalized_targets = parsed_targets.iter().map(|t| t.raw.clone()).collect();
        let layers = boundaries
            .layers
            .iter()
            .map(|layer| CompiledLayer {
                name: layer.name.clone(),
                normalized_paths: layer
                    .paths
                    .iter()
                    .map(|pat| normalize_rel_path(pat))
                    .collect(),
            })
            .collect();

        Self {
            parsed_targets,
            normalized_targets,
            layers,
        }
    }

    /// Returns `true` when no non-empty targets were supplied.
    pub fn is_empty(&self) -> bool {
        self.parsed_targets.is_empty()
    }

    /// Returns the deduplicated, normalized target strings in caller order.
    pub fn targets(&self) -> &[String] {
        &self.normalized_targets
    }

    /// Scans a single file using caller-provided scratch buffers, appending any hits to `out_hits`.
    pub fn scan_file_with_scratch(
        &self,
        path: &str,
        content: &str,
        scratch: &mut ImpactScratch,
        out_hits: &mut Vec<ImpactHit>,
    ) {
        if self.parsed_targets.is_empty() || content.is_empty() {
            return;
        }

        let norm_file = normalize_rel_path_cow(path);
        self.collect_active_targets(&norm_file, content, &mut scratch.active_targets);
        if scratch.active_targets.is_empty() {
            return;
        }

        let needs_dispatch_tracking = scratch
            .active_targets
            .iter()
            .any(|active| self.parsed_targets[active.idx].kind != ImpactTargetKind::Route);

        if needs_dispatch_tracking {
            self.scan_with_dispatch_tracking(&norm_file, content, scratch, out_hits);
        } else {
            self.scan_routes_only(&norm_file, content, &scratch.active_targets, out_hits);
        }
    }

    /// Scans all in-memory `SourceFile` entries and produces a deterministically ordered report.
    pub fn scan_files(&self, files: &[SourceFile], max_results: Option<usize>) -> ImpactReport {
        if self.parsed_targets.is_empty() {
            return ImpactReport::default();
        }
        let mut scratch = ImpactScratch::default();
        let mut hits = Vec::new();
        for file in files {
            self.scan_file_with_scratch(&file.path, &file.content, &mut scratch, &mut hits);
        }
        self.finalize_report(hits, max_results)
    }

    /// Deterministically sorts, deduplicates, truncates, and summarizes collected hits.
    pub fn finalize_report(
        &self,
        mut hits: Vec<ImpactHit>,
        max_results: Option<usize>,
    ) -> ImpactReport {
        if self.parsed_targets.is_empty() {
            return ImpactReport::default();
        }

        // Strict deterministic ordering and deduplication (invariant under file/thread ordering).
        hits.sort();
        hits.dedup();

        let truncated = match max_results {
            Some(cap) if hits.len() > cap => {
                hits.truncate(cap);
                true
            }
            _ => false,
        };

        let (checklist, total_files_matched) = build_surface_checklist(&hits);

        ImpactReport {
            targets: self.normalized_targets.clone(),
            hits,
            checklist,
            total_files_matched,
            truncated,
        }
    }

    fn collect_active_targets(&self, norm_file: &str, content: &str, out: &mut Vec<ActiveTarget>) {
        out.clear();
        let parent_dir = norm_file.rsplit_once('/').map(|(dir, _)| dir);
        let stripped_py_dir = parent_dir.map(|dir| dir.strip_prefix("src/").unwrap_or(dir));

        for (idx, target) in self.parsed_targets.iter().enumerate() {
            if target.kind == ImpactTargetKind::File && norm_file == target.norm_path {
                continue;
            }

            let allow_js_rel = target
                .js_relative_stem_leaf
                .as_deref()
                .is_some_and(|leaf| parent_dir.is_some_and(|dir| dir.contains(leaf)));
            let allow_py_rel = target
                .py_relative_dir_needle
                .as_deref()
                .is_some_and(|needle| stripped_py_dir.is_some_and(|dir| dir.contains(needle)));

            let content_passes = target.prefilter_always_pass
                || target
                    .prefilter_needles
                    .iter()
                    .any(|needle| content.contains(needle.as_str()))
                || (allow_js_rel
                    && (content.contains("import")
                        || content.contains("require(")
                        || content.contains(" from ")))
                || (allow_py_rel && content.contains("from "));

            if content_passes {
                out.push(ActiveTarget {
                    idx,
                    allow_js_rel,
                    allow_py_rel,
                });
            }
        }
    }

    fn scan_routes_only(
        &self,
        norm_file: &str,
        content: &str,
        active_targets: &[ActiveTarget],
        out_hits: &mut Vec<ImpactHit>,
    ) {
        let mut cached_surface: Option<String> = None;

        for (idx, raw_line) in content.lines().enumerate() {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() || is_pure_comment_line(trimmed) {
                continue;
            }
            for &active in active_targets {
                let target = &self.parsed_targets[active.idx];
                if contains_route_token(trimmed, &target.raw) {
                    let surface = cached_surface
                        .get_or_insert_with(|| self.classify_surface(norm_file))
                        .clone();
                    out_hits.push(ImpactHit {
                        path: norm_file.to_owned(),
                        line: idx + 1,
                        kind: ImpactHitKind::HttpCaller,
                        target: target.raw.clone(),
                        target_kind: target.kind,
                        surface,
                        snippet: truncate_snippet(trimmed),
                    });
                }
            }
        }
    }

    fn scan_with_dispatch_tracking(
        &self,
        norm_file: &str,
        content: &str,
        scratch: &mut ImpactScratch,
        out_hits: &mut Vec<ImpactHit>,
    ) {
        let is_ui_file = UI_FILE_EXTS
            .iter()
            .any(|ext| ends_with_ignore_ascii_case(norm_file, ext));
        let is_mcp_file = contains_ignore_ascii_case(norm_file, "mcp");
        let mut cached_surface: Option<String> = None;
        let mut brace_depth: i32 = 0;
        scratch.dispatch_depths.clear();
        let mut pending_dispatch = false;

        for (idx, raw_line) in content.lines().enumerate() {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() || trimmed.starts_with("//") {
                continue;
            }

            let code_only = strip_strings_and_line_comments_into(trimmed, &mut scratch.code_buf);
            let code_trimmed = code_only.trim();
            let is_header = is_dispatch_header(code_trimmed);
            if is_header {
                pending_dispatch = true;
            }

            if !is_pure_comment_line(trimmed) {
                let mut dispatch_ctx: Option<bool> = None;
                for &active in &scratch.active_targets {
                    let target = &self.parsed_targets[active.idx];
                    if !line_might_match_target(trimmed, target, active) {
                        continue;
                    }
                    let in_dispatch = *dispatch_ctx.get_or_insert_with(|| {
                        is_header
                            || pending_dispatch
                            || (!scratch.dispatch_depths.is_empty()
                                && is_dispatch_arm_or_case(code_trimmed))
                            || is_case_line(code_trimmed)
                    });
                    if let Some(hit_kind) = classify_line_hit(
                        norm_file,
                        trimmed,
                        code_trimmed,
                        is_ui_file,
                        is_mcp_file,
                        in_dispatch,
                        target,
                    ) {
                        let surface = cached_surface
                            .get_or_insert_with(|| self.classify_surface(norm_file))
                            .clone();
                        out_hits.push(ImpactHit {
                            path: norm_file.to_owned(),
                            line: idx + 1,
                            kind: hit_kind,
                            target: target.raw.clone(),
                            target_kind: target.kind,
                            surface,
                            snippet: truncate_snippet(trimmed),
                        });
                    }
                }
            }

            update_dispatch_brace_state(
                code_only,
                &mut brace_depth,
                &mut scratch.dispatch_depths,
                &mut pending_dispatch,
            );
        }
    }

    fn classify_surface(&self, norm_path: &str) -> String {
        for layer in &self.layers {
            if layer
                .normalized_paths
                .iter()
                .any(|pat| matches_simple_glob(pat, norm_path))
            {
                return layer.name.clone();
            }
        }
        classify_fallback_surface(norm_path)
    }
}

fn line_might_match_target(trimmed: &str, target: &ParsedTarget, active: ActiveTarget) -> bool {
    if target.kind == ImpactTargetKind::Route {
        return trimmed.contains(&target.raw);
    }
    if target.prefilter_always_pass {
        return true;
    }
    if target
        .prefilter_needles
        .iter()
        .any(|needle| trimmed.contains(needle.as_str()))
    {
        return true;
    }
    if active.allow_js_rel
        && (trimmed.contains("import")
            || trimmed.contains("require(")
            || trimmed.contains(" from "))
    {
        return true;
    }
    active.allow_py_rel && trimmed.starts_with("from ")
}

/// Pure impact scanner across in-memory `SourceFile` snapshots.
///
/// Invariants:
/// - Empty or whitespace-only `targets` yield an empty `ImpactReport`.
/// - Output (`hits`, `checklist`, `total_files_matched`) is strictly deterministic and invariant
///   under arbitrary permutations of `files`.
/// - Monotonicity: adding a referencing file never shrinks matched files.
/// - Surface classification uses `boundaries.layers` (falling back to `"tests"` for test paths
///   or top-level directory segment).
/// - When `max_results` is `Some(cap)` and hits exceed `cap`, `hits.len() <= cap` and
///   `truncated == true`.
pub fn scan_impact(
    files: &[SourceFile],
    boundaries: &BoundaryConfig,
    targets: &[String],
    max_results: Option<usize>,
) -> ImpactReport {
    let matcher = ImpactMatcher::new(boundaries, targets);
    matcher.scan_files(files, max_results)
}

fn parse_targets(targets: &[String]) -> Vec<ParsedTarget> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for raw in targets {
        let trimmed = raw.trim();
        if trimmed.is_empty() || !seen.insert(trimmed.to_owned()) {
            continue;
        }
        out.push(parse_single_target(trimmed));
    }
    out
}

fn parse_single_target(trimmed: &str) -> ParsedTarget {
    if trimmed.starts_with('/') {
        let mut target = ParsedTarget {
            raw: trimmed.to_owned(),
            kind: ImpactTargetKind::Route,
            ..ParsedTarget::empty()
        };
        finalize_parsed_target(&mut target);
        return target;
    }

    let norm = normalize_rel_path(trimmed);
    let has_known_ext = KNOWN_FILE_EXTS
        .iter()
        .any(|ext| ends_with_ignore_ascii_case(&norm, ext));
    if has_known_ext || norm.contains('/') {
        let mut target = parse_file_target(trimmed, norm);
        finalize_parsed_target(&mut target);
        return target;
    }

    if trimmed.contains("::") || trimmed.contains('.') {
        let mut target = parse_module_target(trimmed);
        finalize_parsed_target(&mut target);
        return target;
    }

    let mut target = ParsedTarget {
        raw: trimmed.to_owned(),
        kind: ImpactTargetKind::Symbol,
        ..ParsedTarget::empty()
    };
    finalize_parsed_target(&mut target);
    target
}

impl ParsedTarget {
    fn empty() -> Self {
        Self {
            raw: String::new(),
            kind: ImpactTargetKind::Symbol,
            norm_path: String::new(),
            canonical_stem: String::new(),
            rust_mod_path: None,
            rust_parent_mod: None,
            rust_parent_dir: None,
            rust_leaf: None,
            py_dotted_path: None,
            py_parent_dotted: None,
            py_leaf: None,
            swift_module: None,
            rust_grouped_prefix: None,
            rust_super_ref: None,
            rust_self_ref: None,
            ui_open_pat: String::new(),
            ui_close_pat: String::new(),
            mcp_prefix_pat: String::new(),
            double_quoted: String::new(),
            single_quoted: String::new(),
            prefilter_needles: Vec::new(),
            prefilter_always_pass: false,
            js_relative_stem_leaf: None,
            py_relative_dir_needle: None,
        }
    }
}

fn finalize_parsed_target(target: &mut ParsedTarget) {
    if let Some(parent) = &target.rust_parent_mod {
        target.rust_grouped_prefix = Some(format!("{parent}::{{"));
    }
    if let Some(leaf) = &target.rust_leaf {
        target.rust_super_ref = Some(format!("super::{leaf}"));
        target.rust_self_ref = Some(format!("self::{leaf}"));
    }
    if target.kind == ImpactTargetKind::Symbol {
        target.ui_open_pat = format!("<{}", target.raw);
        target.ui_close_pat = format!("</{}>", target.raw);
        target.mcp_prefix_pat = format!("__{}", target.raw);
        target.double_quoted = format!("\"{}\"", target.raw);
        target.single_quoted = format!("'{}'", target.raw);
    }

    populate_prefilter_metadata(target);
}

fn populate_prefilter_metadata(target: &mut ParsedTarget) {
    let mut needles = Vec::new();
    match target.kind {
        ImpactTargetKind::Route => {
            needles.push(target.raw.clone());
        }
        ImpactTargetKind::Symbol => {
            needles.push(target.raw.clone());
            target.py_relative_dir_needle = Some(target.raw.clone());
        }
        ImpactTargetKind::Module => {
            if let Some(rm) = &target.rust_mod_path {
                match target.rust_leaf.as_deref() {
                    Some(leaf) if !leaf.is_empty() => needles.push(leaf.to_owned()),
                    _ if !rm.is_empty() => needles.push(rm.clone()),
                    _ => target.prefilter_always_pass = true,
                }
            }
            if target.py_dotted_path.is_some() {
                match target.py_leaf.as_deref() {
                    Some(leaf) if !leaf.is_empty() => {
                        needles.push(leaf.to_owned());
                        target.py_relative_dir_needle = Some(leaf.to_owned());
                    }
                    _ => target.prefilter_always_pass = true,
                }
            }
            if needles.is_empty() && !target.prefilter_always_pass {
                needles.push(target.raw.clone());
            }
        }
        ImpactTargetKind::File => {
            let stem_leaf = target.canonical_stem.rsplit('/').next().unwrap_or("");
            if stem_leaf.is_empty() {
                target.prefilter_always_pass = true;
            } else {
                needles.push(stem_leaf.to_owned());
                target.js_relative_stem_leaf = Some(stem_leaf.to_owned());
            }
            if target.rust_mod_path.is_some() {
                match target.rust_leaf.as_deref() {
                    Some(leaf) if !leaf.is_empty() => needles.push(leaf.to_owned()),
                    _ => target.prefilter_always_pass = true,
                }
            }
            if target.py_dotted_path.is_some() {
                match target.py_leaf.as_deref() {
                    Some(leaf) if !leaf.is_empty() => {
                        needles.push(leaf.to_owned());
                        target.py_relative_dir_needle = Some(leaf.to_owned());
                    }
                    _ => target.prefilter_always_pass = true,
                }
            }
            if let Some(swift_mod) = &target.swift_module {
                if !swift_mod.is_empty() {
                    needles.push(swift_mod.clone());
                }
            }
        }
    }

    if !target.prefilter_always_pass {
        target.prefilter_needles = minimize_prefilter_needles(needles);
    }
}

/// Deduplicates needles and drops any needle that contains a shorter needle in the same OR-set.
fn minimize_prefilter_needles(mut needles: Vec<String>) -> Vec<String> {
    needles.retain(|n| !n.is_empty());
    needles.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
    needles.dedup();
    let mut kept: Vec<String> = Vec::with_capacity(needles.len());
    for needle in needles {
        if !kept.iter().any(|shorter| needle.contains(shorter.as_str())) {
            kept.push(needle);
        }
    }
    kept
}

fn parse_file_target(trimmed: &str, norm: String) -> ParsedTarget {
    let no_ext = strip_known_extension(&norm);
    let canonical_stem = strip_index_suffix(no_ext).to_owned();

    let (rust_mod_path, rust_parent_mod, rust_parent_dir, rust_leaf) = if has_file_ext(&norm, "rs")
    {
        derive_rust_file_keys(&norm, no_ext)
    } else {
        (None, None, None, None)
    };

    let (py_dotted_path, py_parent_dotted, py_leaf) = if has_file_ext(&norm, "py") {
        derive_python_file_keys(no_ext)
    } else {
        (None, None, None)
    };

    let swift_module = if has_file_ext(&norm, "swift") {
        derive_swift_module(&norm)
    } else {
        None
    };

    ParsedTarget {
        raw: trimmed.to_owned(),
        kind: ImpactTargetKind::File,
        norm_path: norm,
        canonical_stem,
        rust_mod_path,
        rust_parent_mod,
        rust_parent_dir,
        rust_leaf,
        py_dotted_path,
        py_parent_dotted,
        py_leaf,
        swift_module,
        ..ParsedTarget::empty()
    }
}

fn parse_module_target(trimmed: &str) -> ParsedTarget {
    let rust_mod_path = if trimmed.contains("::") {
        let stripped = trimmed
            .strip_prefix("crate::")
            .or_else(|| trimmed.strip_prefix("self::"))
            .or_else(|| trimmed.strip_prefix("super::"))
            .unwrap_or(trimmed);
        Some(stripped.to_owned())
    } else {
        None
    };
    let py_dotted_path = if trimmed.contains('.') {
        Some(trimmed.to_owned())
    } else {
        None
    };
    let (rust_parent_mod, rust_leaf) = rust_mod_path
        .as_deref()
        .and_then(|m| m.rsplit_once("::"))
        .map_or((None, None), |(p, l)| {
            (Some(p.to_owned()), Some(l.to_owned()))
        });
    let (py_parent_dotted, py_leaf) = py_dotted_path
        .as_deref()
        .and_then(|m| m.rsplit_once('.'))
        .map_or((None, None), |(p, l)| {
            (Some(p.to_owned()), Some(l.to_owned()))
        });

    ParsedTarget {
        raw: trimmed.to_owned(),
        kind: ImpactTargetKind::Module,
        rust_mod_path,
        rust_parent_mod,
        rust_leaf,
        py_dotted_path,
        py_parent_dotted,
        py_leaf,
        ..ParsedTarget::empty()
    }
}

fn has_file_ext(path: &str, ext_no_dot: &str) -> bool {
    let filename = path.rsplit('/').next().unwrap_or(path);
    filename
        .rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case(ext_no_dot))
}

fn derive_rust_file_keys(
    norm_path: &str,
    no_ext: &str,
) -> (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
) {
    let stripped_src = no_ext.strip_prefix("src/").unwrap_or(no_ext);
    let mod_slash = stripped_src.strip_suffix("/mod").unwrap_or(stripped_src);
    if mod_slash.is_empty() || mod_slash == "lib" || mod_slash == "main" {
        return (None, None, None, None);
    }
    let rust_mod = mod_slash.replace('/', "::");
    let (parent_mod, leaf) = match rust_mod.rsplit_once("::") {
        Some((p, l)) => (Some(p.to_owned()), Some(l.to_owned())),
        None => (None, Some(rust_mod.clone())),
    };
    let parent_dir = norm_path.rsplit_once('/').map(|(dir, _)| dir.to_owned());
    (Some(rust_mod), parent_mod, parent_dir, leaf)
}

fn derive_python_file_keys(no_ext: &str) -> (Option<String>, Option<String>, Option<String>) {
    let stripped_src = no_ext.strip_prefix("src/").unwrap_or(no_ext);
    let mod_slash = stripped_src
        .strip_suffix("/__init__")
        .unwrap_or(stripped_src);
    if mod_slash.is_empty() {
        return (None, None, None);
    }
    let dotted = mod_slash.replace('/', ".");
    let (parent, leaf) = match dotted.rsplit_once('.') {
        Some((p, l)) => (Some(p.to_owned()), Some(l.to_owned())),
        None => (None, Some(dotted.clone())),
    };
    (Some(dotted), parent, leaf)
}

fn derive_swift_module(norm_path: &str) -> Option<String> {
    let mut parts = norm_path.split('/');
    let first = parts.next()?;
    if first == "Sources" || first == "Tests" {
        let second = parts.next()?;
        if !second.is_empty() && !has_file_ext(second, "swift") {
            return Some(second.to_owned());
        }
    }
    None
}

fn classify_line_hit(
    norm_file: &str,
    trimmed: &str,
    code_trimmed: &str,
    is_ui_file: bool,
    is_mcp_file: bool,
    in_dispatch_context: bool,
    target: &ParsedTarget,
) -> Option<ImpactHitKind> {
    // 1. Route target -> HttpCaller
    if target.kind == ImpactTargetKind::Route {
        if contains_route_token(trimmed, &target.raw) {
            return Some(ImpactHitKind::HttpCaller);
        }
        return None;
    }

    // 2. ReverseImporter (Rust, TS/JS, Python, Swift)
    if is_reverse_importer_line(norm_file, trimmed, target) {
        return Some(ImpactHitKind::ReverseImporter);
    }

    // Check whether this line references the target at all for non-import classifications.
    if !line_references_target(trimmed, target) {
        return None;
    }

    // 3. IpcCaller
    if target.kind == ImpactTargetKind::Symbol && is_ipc_caller_line(trimmed, code_trimmed, target)
    {
        return Some(ImpactHitKind::IpcCaller);
    }

    // 4. UiCaller
    if target.kind == ImpactTargetKind::Symbol && is_ui_file && is_ui_caller_line(trimmed, target) {
        return Some(ImpactHitKind::UiCaller);
    }

    // 5. McpTool
    if target.kind == ImpactTargetKind::Symbol && is_mcp_tool_line(trimmed, is_mcp_file, target) {
        return Some(ImpactHitKind::McpTool);
    }

    // 6. DispatchSite
    if in_dispatch_context {
        return Some(ImpactHitKind::DispatchSite);
    }

    // 7. SymbolReference
    Some(ImpactHitKind::SymbolReference)
}

fn is_reverse_importer_line(norm_file: &str, trimmed: &str, target: &ParsedTarget) -> bool {
    let is_py = has_file_ext(norm_file, "py");
    let is_swift = has_file_ext(norm_file, "swift");

    // Rust `use` / `mod`
    if is_rust_import_line(trimmed) && matches_rust_import(norm_file, trimmed, target) {
        return true;
    }

    // TypeScript / JavaScript `import ... from`, `export ... from`, `require(...)`
    if (trimmed.contains("import") || trimmed.contains("require(") || trimmed.contains(" from "))
        && matches_js_ts_import(norm_file, trimmed, target)
    {
        return true;
    }

    // Python `from ... import ...` / `import ...`
    if (is_py || trimmed.starts_with("from "))
        && (trimmed.starts_with("from ") || trimmed.starts_with("import "))
        && matches_python_import(norm_file, trimmed, target)
    {
        return true;
    }

    // Swift `import <Module>` / `@testable import <Module>`
    if (is_swift || (!is_py && !trimmed.contains(" from ")))
        && matches_swift_import(trimmed, target)
    {
        return true;
    }

    false
}

fn is_rust_import_line(trimmed: &str) -> bool {
    trimmed.starts_with("use ")
        || trimmed.starts_with("pub use ")
        || trimmed.starts_with("pub(crate) use ")
        || trimmed.starts_with("pub(super) use ")
        || trimmed.starts_with("mod ")
        || trimmed.starts_with("pub mod ")
        || trimmed.starts_with("pub(crate) mod ")
        || trimmed.starts_with("pub(super) mod ")
}

fn matches_rust_import(norm_file: &str, trimmed: &str, target: &ParsedTarget) -> bool {
    match target.kind {
        ImpactTargetKind::File | ImpactTargetKind::Module => {
            if let Some(mod_path) = &target.rust_mod_path {
                if contains_rust_path(trimmed, mod_path) {
                    return true;
                }
            }
            // Grouped import: `use crate::core::{checks, types};`
            if let (Some(grouped_prefix), Some(leaf)) =
                (&target.rust_grouped_prefix, &target.rust_leaf)
            {
                if let Some(pos) = trimmed.find(grouped_prefix.as_str()) {
                    let after = &trimmed[pos + grouped_prefix.len()..];
                    if contains_ident(after, leaf) {
                        return true;
                    }
                }
            }
            // Sibling `super::<leaf>` or parent `mod <leaf>;`
            if let (Some(parent_dir), Some(leaf)) = (&target.rust_parent_dir, &target.rust_leaf) {
                let importer_dir = norm_file.rsplit_once('/').map(|(d, _)| d);
                if importer_dir == Some(parent_dir.as_str()) {
                    let super_hit = target
                        .rust_super_ref
                        .as_deref()
                        .is_some_and(|r| contains_rust_path(trimmed, r));
                    let self_hit = target
                        .rust_self_ref
                        .as_deref()
                        .is_some_and(|r| contains_rust_path(trimmed, r));
                    if super_hit || self_hit || matches_rust_mod_decl(trimmed, leaf) {
                        return true;
                    }
                }
            }
            false
        }
        ImpactTargetKind::Symbol => contains_ident(trimmed, &target.raw),
        ImpactTargetKind::Route => false,
    }
}

fn matches_rust_mod_decl(trimmed: &str, leaf: &str) -> bool {
    let rest = trimmed
        .strip_prefix("pub(crate) mod ")
        .or_else(|| trimmed.strip_prefix("pub(super) mod "))
        .or_else(|| trimmed.strip_prefix("pub mod "))
        .or_else(|| trimmed.strip_prefix("mod "));
    let Some(after) = rest else {
        return false;
    };
    let name = after
        .trim()
        .trim_end_matches(';')
        .trim_end_matches('{')
        .trim();
    name == leaf
}

fn matches_js_ts_import(norm_file: &str, trimmed: &str, target: &ParsedTarget) -> bool {
    match target.kind {
        ImpactTargetKind::File => any_js_import_specifier(trimmed, |spec| {
            let resolved = resolve_js_specifier(norm_file, spec);
            if resolved == target.canonical_stem {
                return true;
            }
            if !spec.starts_with('.') {
                let cleaned = strip_index_suffix(strip_js_ext(
                    spec.trim_start_matches("@/").trim_start_matches("~/"),
                ));
                if cleaned == target.canonical_stem
                    || ends_with_slash_suffix(&target.canonical_stem, cleaned)
                {
                    return true;
                }
            }
            false
        }),
        ImpactTargetKind::Module => any_js_import_specifier(trimmed, |spec| spec == target.raw),
        ImpactTargetKind::Symbol => {
            let ident_on_line = contains_ident(trimmed, &target.raw);
            any_js_import_specifier(trimmed, |spec| ident_on_line || spec == target.raw)
        }
        ImpactTargetKind::Route => false,
    }
}

fn ends_with_slash_suffix(haystack: &str, suffix: &str) -> bool {
    haystack
        .strip_suffix(suffix)
        .is_some_and(|prefix| prefix.ends_with('/'))
}

fn any_js_import_specifier(trimmed: &str, mut predicate: impl FnMut(&str) -> bool) -> bool {
    // `import ... from "..."` or `export ... from '...'`
    if let Some(pos) = trimmed.find(" from ") {
        if let Some(quoted) = extract_first_quoted(&trimmed[pos + 6..]) {
            if predicate(quoted) {
                return true;
            }
        }
    }

    // Side-effect `import "..."` / `import '...'`
    if let Some(after) = trimmed.strip_prefix("import ") {
        let after_trim = after.trim_start();
        if after_trim.starts_with('"') || after_trim.starts_with('\'') {
            if let Some(quoted) = extract_first_quoted(after_trim) {
                if predicate(quoted) {
                    return true;
                }
            }
        }
    }

    // `require("...")` / `require('...')`
    let mut search = trimmed;
    while let Some(pos) = search.find("require(") {
        let after = &search[pos + 8..];
        if let Some(quoted) = extract_first_quoted(after.trim_start()) {
            if predicate(quoted) {
                return true;
            }
        }
        search = after;
    }

    // Dynamic `import("...")` / `import('...')`
    let mut dyn_search = trimmed;
    while let Some(pos) = dyn_search.find("import(") {
        let after = &dyn_search[pos + 7..];
        if let Some(quoted) = extract_first_quoted(after.trim_start()) {
            if predicate(quoted) {
                return true;
            }
        }
        dyn_search = after;
    }

    false
}

fn extract_first_quoted(s: &str) -> Option<&str> {
    let trimmed = s.trim_start();
    let quote = trimmed.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let rest = &trimmed[quote.len_utf8()..];
    let end = rest.find(quote)?;
    let inner = &rest[..end];
    if inner.is_empty() { None } else { Some(inner) }
}

fn resolve_js_specifier(from_file: &str, spec: &str) -> String {
    if !spec.starts_with('.') {
        return strip_index_suffix(strip_js_ext(spec)).to_owned();
    }
    let mut stack: Vec<&str> = from_file
        .rsplit_once('/')
        .map(|(dir, _)| dir.split('/').filter(|s| !s.is_empty()).collect())
        .unwrap_or_default();

    for seg in spec.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                stack.pop();
            }
            other => stack.push(other),
        }
    }
    let joined = stack.join("/");
    strip_index_suffix(strip_js_ext(&joined)).to_owned()
}

fn matches_python_import(norm_file: &str, trimmed: &str, target: &ParsedTarget) -> bool {
    if let Some(after_from) = trimmed.strip_prefix("from ") {
        let Some((mod_part, items_part)) = after_from.split_once(" import ") else {
            return false;
        };
        let resolved_mod = resolve_python_module(norm_file, mod_part.trim());
        match target.kind {
            ImpactTargetKind::File | ImpactTargetKind::Module => {
                if let Some(dotted) = &target.py_dotted_path {
                    if python_module_matches(&resolved_mod, dotted) {
                        return true;
                    }
                }
                if let (Some(parent), Some(leaf)) = (&target.py_parent_dotted, &target.py_leaf) {
                    if python_module_matches(&resolved_mod, parent)
                        && contains_ident(items_part, leaf)
                    {
                        return true;
                    }
                }
                false
            }
            ImpactTargetKind::Symbol => {
                contains_ident(&resolved_mod, &target.raw)
                    || contains_ident(items_part, &target.raw)
            }
            ImpactTargetKind::Route => false,
        }
    } else if let Some(after_import) = trimmed.strip_prefix("import ") {
        let entries = after_import.split(',');
        for entry in entries {
            let mod_token = entry.split_whitespace().next().unwrap_or("");
            if mod_token.is_empty() {
                continue;
            }
            match target.kind {
                ImpactTargetKind::File | ImpactTargetKind::Module => {
                    if let Some(dotted) = &target.py_dotted_path {
                        if python_module_matches(mod_token, dotted) {
                            return true;
                        }
                    }
                }
                ImpactTargetKind::Symbol => {
                    if contains_ident(mod_token, &target.raw) {
                        return true;
                    }
                }
                ImpactTargetKind::Route => {}
            }
        }
        false
    } else {
        false
    }
}

fn resolve_python_module(from_file: &str, raw_mod: &str) -> String {
    let dots = raw_mod.bytes().take_while(|&b| b == b'.').count();
    if dots == 0 {
        return raw_mod.to_owned();
    }
    let remainder = &raw_mod[dots..];
    let mut parts: Vec<&str> = from_file
        .rsplit_once('/')
        .map(|(dir, _)| {
            dir.strip_prefix("src/")
                .unwrap_or(dir)
                .split('/')
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    for _ in 1..dots {
        parts.pop();
    }
    if !remainder.is_empty() {
        for seg in remainder.split('.') {
            if !seg.is_empty() {
                parts.push(seg);
            }
        }
    }
    parts.join(".")
}

fn python_module_matches(imported: &str, target_dotted: &str) -> bool {
    imported == target_dotted
        || imported
            .strip_prefix(target_dotted)
            .is_some_and(|rest| rest.starts_with('.'))
        || imported
            .strip_suffix(target_dotted)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

fn matches_swift_import(trimmed: &str, target: &ParsedTarget) -> bool {
    let Some(imported) = extract_swift_imported_module(trimmed) else {
        return false;
    };
    let root_mod = imported.split('.').next().unwrap_or(imported);
    match target.kind {
        ImpactTargetKind::Symbol | ImpactTargetKind::Module => {
            root_mod == target.raw || imported == target.raw
        }
        ImpactTargetKind::File => target
            .swift_module
            .as_deref()
            .is_some_and(|m| root_mod == m),
        ImpactTargetKind::Route => false,
    }
}

fn extract_swift_imported_module(trimmed: &str) -> Option<&str> {
    let mut s = trimmed;
    loop {
        if let Some(rest) = s.strip_prefix("@testable ") {
            s = rest.trim_start();
        } else if let Some(rest) = s.strip_prefix("@_exported ") {
            s = rest.trim_start();
        } else if let Some(rest) = s.strip_prefix("public ") {
            s = rest.trim_start();
        } else if let Some(rest) = s.strip_prefix("internal ") {
            s = rest.trim_start();
        } else if let Some(rest) = s.strip_prefix("private ") {
            s = rest.trim_start();
        } else if let Some(rest) = s.strip_prefix("fileprivate ") {
            s = rest.trim_start();
        } else if let Some(rest) = s.strip_prefix("package ") {
            s = rest.trim_start();
        } else {
            break;
        }
    }

    let after_import = s.strip_prefix("import ")?.trim_start();
    // Exclude JS/TS `import { ... }` / `import "..."` / `import * as ...`
    if after_import.starts_with('{')
        || after_import.starts_with('"')
        || after_import.starts_with('\'')
        || after_import.starts_with('*')
    {
        return None;
    }

    let mut tokens = after_import.split_whitespace();
    let first = tokens.next()?;
    let candidate = match first {
        "typealias" | "struct" | "class" | "enum" | "protocol" | "let" | "var" | "func" => {
            tokens.next()?
        }
        _ => first,
    };
    let cleaned = candidate.trim_end_matches(';');
    if cleaned.is_empty()
        || !cleaned
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
    {
        return None;
    }
    Some(cleaned)
}

fn line_references_target(trimmed: &str, target: &ParsedTarget) -> bool {
    match target.kind {
        ImpactTargetKind::Route => contains_route_token(trimmed, &target.raw),
        ImpactTargetKind::Symbol => contains_ident(trimmed, &target.raw),
        ImpactTargetKind::Module => {
            if let Some(rm) = &target.rust_mod_path {
                if contains_rust_path(trimmed, rm) {
                    return true;
                }
            }
            if let Some(pm) = &target.py_dotted_path {
                if contains_dotted_path(trimmed, pm) {
                    return true;
                }
            }
            false
        }
        ImpactTargetKind::File => {
            if let Some(rm) = &target.rust_mod_path {
                if contains_rust_path(trimmed, rm) {
                    return true;
                }
            }
            if let Some(pm) = &target.py_dotted_path {
                if contains_dotted_path(trimmed, pm) {
                    return true;
                }
            }
            trimmed.contains(&target.norm_path)
        }
    }
}

fn is_ipc_caller_line(trimmed: &str, code_trimmed: &str, target: &ParsedTarget) -> bool {
    let has_ipc_call = code_trimmed.contains("invoke(")
        || code_trimmed.contains("invoke<")
        || code_trimmed.contains("ipcRenderer.")
        || code_trimmed.contains("tauri::command")
        || code_trimmed.contains("emit(")
        || code_trimmed.contains("listen(");
    has_ipc_call
        && (contains_quoted_literal(trimmed, target) || contains_ident(code_trimmed, &target.raw))
}

fn is_ui_caller_line(trimmed: &str, target: &ParsedTarget) -> bool {
    // JSX / HTML component tag: `<Target ...` or `</Target>`
    let open_pat = target.ui_open_pat.as_str();
    let bytes = trimmed.as_bytes();
    let mut start = 0usize;
    while let Some(rel) = trimmed[start..].find(open_pat) {
        let abs = start + rel;
        let prev_ok = abs == 0 || !is_ident_byte(bytes[abs - 1]) && bytes[abs - 1] != b':';
        let after_idx = abs + open_pat.len();
        let next_ok = after_idx == bytes.len()
            || matches!(
                bytes[after_idx],
                b' ' | b'\t' | b'/' | b'>' | b'.' | b'\r' | b'\n'
            );
        if prev_ok && next_ok {
            return true;
        }
        start = abs + open_pat.len();
    }

    if trimmed.contains(&target.ui_close_pat) {
        return true;
    }

    // Event handler usage (`onClick={target}`, `addEventListener('target', ...)`)
    let has_ui_event = trimmed.contains("onClick=")
        || trimmed.contains("onChange=")
        || trimmed.contains("onSubmit=")
        || trimmed.contains("onInput=")
        || trimmed.contains("onKeyDown=")
        || trimmed.contains("addEventListener(");
    has_ui_event && contains_ident(trimmed, &target.raw)
}

fn is_mcp_tool_line(trimmed: &str, is_mcp_file: bool, target: &ParsedTarget) -> bool {
    let has_mcp_prefix = trimmed.contains(&target.mcp_prefix_pat);
    let has_quoted = contains_quoted_literal(trimmed, target);
    if !has_quoted && !has_mcp_prefix {
        return false;
    }
    if is_mcp_file || has_mcp_prefix {
        return true;
    }
    contains_ignore_ascii_case(trimmed, "mcp")
        || contains_ignore_ascii_case(trimmed, "tools/call")
        || contains_ignore_ascii_case(trimmed, "tool_definitions")
        || contains_ignore_ascii_case(trimmed, "advisor_mcp_tools")
}

fn contains_quoted_literal(line: &str, target: &ParsedTarget) -> bool {
    line.contains(&target.double_quoted) || line.contains(&target.single_quoted)
}

fn contains_route_token(line: &str, route: &str) -> bool {
    contains_bounded(line, route, is_route_ident_byte)
}

fn is_route_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn contains_ident(haystack: &str, needle: &str) -> bool {
    contains_bounded(haystack, needle, is_ident_byte)
}

fn contains_rust_path(haystack: &str, mod_path: &str) -> bool {
    contains_bounded(haystack, mod_path, is_ident_byte)
}

fn contains_dotted_path(haystack: &str, dotted: &str) -> bool {
    contains_bounded(haystack, dotted, is_ident_byte)
}

fn contains_bounded(haystack: &str, needle: &str, is_word_byte: fn(u8) -> bool) -> bool {
    if needle.is_empty() {
        return false;
    }
    let bytes = haystack.as_bytes();
    let mut start = 0usize;
    while let Some(rel) = haystack[start..].find(needle) {
        let abs = start + rel;
        let prev_ok = abs == 0 || !is_word_byte(bytes[abs - 1]);
        let end = abs + needle.len();
        let next_ok = end == bytes.len() || !is_word_byte(bytes[end]);
        if prev_ok && next_ok {
            return true;
        }
        start = end;
    }
    false
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_dispatch_header(code_trimmed: &str) -> bool {
    code_trimmed.len() >= 6
        && (contains_keyword(code_trimmed, "match") || contains_keyword(code_trimmed, "switch"))
}

fn contains_keyword(code: &str, kw: &str) -> bool {
    let bytes = code.as_bytes();
    let mut start = 0usize;
    while let Some(rel) = code[start..].find(kw) {
        let abs = start + rel;
        let prev_ok = abs == 0 || !is_ident_byte(bytes[abs - 1]);
        let end = abs + kw.len();
        let next_ok = end < bytes.len() && matches!(bytes[end], b' ' | b'\t' | b'(' | b'{');
        if prev_ok && next_ok {
            return true;
        }
        start = end;
    }
    false
}

fn is_dispatch_arm_or_case(code_trimmed: &str) -> bool {
    code_trimmed.contains("=>")
        || is_case_line(code_trimmed)
        || code_trimmed.starts_with("default:")
        || code_trimmed.starts_with("default ")
}

fn is_case_line(code_trimmed: &str) -> bool {
    code_trimmed.starts_with("case ")
        || code_trimmed.starts_with("case(")
        || code_trimmed.starts_with("case.")
}

fn is_pure_comment_line(trimmed: &str) -> bool {
    trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with("* ")
}

/// Single-pass UTF-8-safe string/line-comment stripper.
///
/// Borrows `line` directly without copying when no quotes appear before `//` or EOL;
/// otherwise writes contiguous non-quote chunks into reusable `buf`.
fn strip_strings_and_line_comments_into<'a>(line: &'a str, buf: &'a mut String) -> &'a str {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        let b = bytes[i];
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            return &line[..i];
        }
        if b == b'"' || b == b'\'' || b == b'`' {
            break;
        }
        i += 1;
    }

    if i == len {
        return line;
    }

    buf.clear();
    buf.push_str(&line[..i]);
    buf.push(' ');
    let mut in_quote: Option<u8> = Some(bytes[i]);
    let mut escaped = false;
    i += 1;
    let mut copy_start = i;

    while i < len {
        let b = bytes[i];
        if let Some(q) = in_quote {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == q {
                in_quote = None;
                copy_start = i + 1;
            }
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            buf.push_str(&line[copy_start..i]);
            return buf.as_str();
        }
        if b == b'"' || b == b'\'' || b == b'`' {
            buf.push_str(&line[copy_start..i]);
            buf.push(' ');
            in_quote = Some(b);
            i += 1;
            continue;
        }
        i += 1;
    }

    if in_quote.is_none() {
        buf.push_str(&line[copy_start..len]);
    }
    buf.as_str()
}

fn update_dispatch_brace_state(
    code_only: &str,
    brace_depth: &mut i32,
    dispatch_depths: &mut Vec<i32>,
    pending_dispatch: &mut bool,
) {
    for &b in code_only.as_bytes() {
        match b {
            b'{' => {
                *brace_depth += 1;
                if *pending_dispatch {
                    dispatch_depths.push(*brace_depth);
                    *pending_dispatch = false;
                }
            }
            b'}' => {
                *brace_depth = (*brace_depth - 1).max(0);
                while dispatch_depths.last().is_some_and(|&d| *brace_depth < d) {
                    dispatch_depths.pop();
                }
            }
            b';' => {
                // Single-statement header termination without a brace block (rare/malformed).
                if *pending_dispatch {
                    *pending_dispatch = false;
                }
            }
            _ => {}
        }
    }
}

fn classify_fallback_surface(norm_path: &str) -> String {
    if is_test_surface(norm_path) {
        return "tests".to_owned();
    }

    let mut parts = norm_path.split('/');
    let Some(first) = parts.next() else {
        return "root".to_owned();
    };
    let second = parts.next();
    let third = parts.next();

    if second.is_none() {
        return "root".to_owned();
    }
    if first == "src" {
        if let (Some(sub), Some(_)) = (second, third) {
            return sub.to_owned();
        }
    }
    first.to_owned()
}

fn is_test_surface(norm_path: &str) -> bool {
    norm_path.starts_with("tests/")
        || norm_path.contains("/tests/")
        || norm_path.starts_with("Tests/")
        || norm_path.contains("/Tests/")
        || norm_path.ends_with("_test.rs")
        || norm_path.ends_with(".test.ts")
        || norm_path.ends_with(".test.tsx")
        || norm_path.ends_with(".spec.ts")
        || norm_path.ends_with(".spec.tsx")
        || norm_path.ends_with("_test.py")
        || norm_path.starts_with("test_")
}

fn build_surface_checklist(hits: &[ImpactHit]) -> (Vec<SurfaceChecklistGroup>, usize) {
    let mut by_surface: BTreeMap<String, (BTreeSet<String>, usize)> = BTreeMap::new();
    let mut all_files = BTreeSet::new();

    for hit in hits {
        let entry = by_surface
            .entry(hit.surface.clone())
            .or_insert_with(|| (BTreeSet::new(), 0));
        entry.0.insert(hit.path.clone());
        entry.1 += 1;
        all_files.insert(hit.path.clone());
    }

    let checklist = by_surface
        .into_iter()
        .map(|(surface, (files, hit_count))| SurfaceChecklistGroup {
            surface,
            files: files.into_iter().collect(),
            hit_count,
        })
        .collect();

    (checklist, all_files.len())
}

fn normalize_rel_path(raw: &str) -> String {
    normalize_rel_path_cow(raw).into_owned()
}

fn normalize_rel_path_cow(raw: &str) -> Cow<'_, str> {
    let trimmed = raw.trim();
    if trimmed.contains('\\') {
        let replaced = trimmed.replace('\\', "/");
        Cow::Owned(replaced.trim_start_matches("./").to_owned())
    } else {
        Cow::Borrowed(trimmed.trim_start_matches("./"))
    }
}

fn ends_with_ignore_ascii_case(haystack: &str, ascii_suffix: &str) -> bool {
    let h = haystack.as_bytes();
    let s = ascii_suffix.as_bytes();
    h.len() >= s.len() && h[h.len() - s.len()..].eq_ignore_ascii_case(s)
}

fn contains_ignore_ascii_case(haystack: &str, ascii_lower_needle: &str) -> bool {
    let h = haystack.as_bytes();
    let n = ascii_lower_needle.as_bytes();
    if n.is_empty() {
        return true;
    }
    if h.len() < n.len() {
        return false;
    }
    let first_lo = n[0];
    let first_hi = first_lo.to_ascii_uppercase();
    let last_start = h.len() - n.len();
    for i in 0..=last_start {
        let b = h[i];
        if (b == first_lo || b == first_hi) && h[i..i + n.len()].eq_ignore_ascii_case(n) {
            return true;
        }
    }
    false
}

fn strip_known_extension(path: &str) -> &str {
    for ext in KNOWN_FILE_EXTS {
        if ends_with_ignore_ascii_case(path, ext) {
            return &path[..path.len() - ext.len()];
        }
    }
    path
}

fn strip_js_ext(path: &str) -> &str {
    for ext in JS_TS_EXTS {
        if ends_with_ignore_ascii_case(path, ext) {
            return &path[..path.len() - ext.len()];
        }
    }
    path
}

fn strip_index_suffix(path: &str) -> &str {
    path.strip_suffix("/index")
        .or_else(|| path.strip_suffix("/mod"))
        .or_else(|| path.strip_suffix("/__init__"))
        .unwrap_or(path)
}

fn truncate_snippet(trimmed: &str) -> String {
    if trimmed.len() <= MAX_SNIPPET_CHARS {
        return trimmed.to_owned();
    }
    match trimmed.char_indices().nth(MAX_SNIPPET_CHARS) {
        None => trimmed.to_owned(),
        Some((byte_idx, _)) => {
            let mut out = String::with_capacity(byte_idx + 3);
            out.push_str(&trimmed[..byte_idx]);
            out.push_str("...");
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::checks::LayerSpec;

    fn boundaries() -> BoundaryConfig {
        BoundaryConfig {
            layers: vec![
                LayerSpec {
                    name: "core".to_owned(),
                    paths: vec!["src/core/**".to_owned()],
                    pure: true,
                },
                LayerSpec {
                    name: "adapters".to_owned(),
                    paths: vec!["src/adapters/**".to_owned()],
                    pure: false,
                },
                LayerSpec {
                    name: "cli".to_owned(),
                    paths: vec!["src/cli/**".to_owned(), "src/main.rs".to_owned()],
                    pure: false,
                },
            ],
            ..BoundaryConfig::default()
        }
    }

    fn sf(path: &str, content: &str) -> SourceFile {
        SourceFile {
            path: path.to_owned(),
            content: content.to_owned(),
        }
    }

    #[test]
    fn rust_generics_are_not_misclassified_as_ui_caller() {
        let files = vec![sf(
            "src/adapters/a.rs",
            "pub fn f(items: Vec<RoleId>) -> Option<RoleId> { items.into_iter().next() }\n",
        )];
        let rep = scan_impact(&files, &boundaries(), &["RoleId".to_owned()], None);
        assert_eq!(rep.hits.len(), 1);
        assert_eq!(rep.hits[0].kind, ImpactHitKind::SymbolReference);
    }

    #[test]
    fn grouped_rust_use_and_mod_decl_match_file_target() {
        let files = vec![
            sf("src/core/mod.rs", "pub mod checks;\n"),
            sf("src/adapters/x.rs", "use crate::core::{checks, types};\n"),
            sf("src/core/checks.rs", "pub struct A;\n"),
        ];
        let rep = scan_impact(
            &files,
            &boundaries(),
            &["src/core/checks.rs".to_owned()],
            None,
        );
        assert!(
            rep.hits
                .iter()
                .any(|h| h.path == "src/core/mod.rs" && h.kind == ImpactHitKind::ReverseImporter)
        );
        assert!(
            rep.hits
                .iter()
                .any(|h| h.path == "src/adapters/x.rs" && h.kind == ImpactHitKind::ReverseImporter)
        );
        assert!(!rep.hits.iter().any(|h| h.path == "src/core/checks.rs"));
    }

    #[test]
    fn route_match_respects_boundary() {
        let files = vec![
            sf("web/a.ts", "fetch('/api/runs/impact');\n"),
            sf("web/b.ts", "fetch('/api/runs/impact_other');\n"),
        ];
        let rep = scan_impact(
            &files,
            &boundaries(),
            &["/api/runs/impact".to_owned()],
            None,
        );
        assert_eq!(rep.hits.len(), 1);
        assert_eq!(rep.hits[0].path, "web/a.ts");
        assert_eq!(rep.hits[0].kind, ImpactHitKind::HttpCaller);
    }

    #[test]
    fn unicode_targets_and_content_never_panic() {
        let files = vec![sf(
            "web/unicode.tsx",
            "const msg = \"αβγ_extra — → αβγ\";\nconst tag = <αβγ_extra />;\n",
        )];
        let rep = scan_impact(&files, &boundaries(), &["αβγ".to_owned()], None);
        assert_eq!(rep.hits.len(), 1);
    }

    fn reference_strip_strings_and_line_comments(line: &str) -> String {
        let mut out = String::with_capacity(line.len());
        let chars: Vec<char> = line.chars().collect();
        let mut in_quote: Option<char> = None;
        let mut escaped = false;
        let mut i = 0usize;

        while i < chars.len() {
            let ch = chars[i];
            if let Some(q) = in_quote {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == q {
                    in_quote = None;
                }
                i += 1;
                continue;
            }
            if ch == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
                break;
            }
            if ch == '"' || ch == '\'' || ch == '`' {
                in_quote = Some(ch);
                out.push(' ');
                i += 1;
                continue;
            }
            out.push(ch);
            i += 1;
        }
        out
    }

    fn reference_classify_surface(boundaries: &BoundaryConfig, norm_path: &str) -> String {
        for layer in &boundaries.layers {
            if layer
                .paths
                .iter()
                .any(|pat| matches_simple_glob(&normalize_rel_path(pat), norm_path))
            {
                return layer.name.clone();
            }
        }
        classify_fallback_surface(norm_path)
    }

    /// Unfiltered sequential reference scanner mirroring pre-optimization behavior line-for-line.
    fn reference_scan_impact_no_prefilter(
        files: &[SourceFile],
        boundaries: &BoundaryConfig,
        targets: &[String],
        max_results: Option<usize>,
    ) -> ImpactReport {
        let parsed_targets = parse_targets(targets);
        if parsed_targets.is_empty() {
            return ImpactReport::default();
        }
        let normalized_targets: Vec<String> =
            parsed_targets.iter().map(|t| t.raw.clone()).collect();
        let mut hits = Vec::new();

        for file in files {
            let norm_file = normalize_rel_path(&file.path);
            let surface = reference_classify_surface(boundaries, &norm_file);
            let file_lower = norm_file.to_ascii_lowercase();
            let is_ui_file = UI_FILE_EXTS.iter().any(|ext| file_lower.ends_with(ext));
            let is_mcp_file = file_lower.contains("mcp");

            let mut brace_depth: i32 = 0;
            let mut dispatch_depths: Vec<i32> = Vec::new();
            let mut pending_dispatch = false;

            for (idx, raw_line) in file.content.lines().enumerate() {
                let trimmed = raw_line.trim();
                let code_only = reference_strip_strings_and_line_comments(trimmed);
                let code_trimmed = code_only.trim();

                let is_header = is_dispatch_header(code_trimmed);
                if is_header {
                    pending_dispatch = true;
                }
                let in_dispatch_context = is_header
                    || pending_dispatch
                    || (!dispatch_depths.is_empty() && is_dispatch_arm_or_case(code_trimmed))
                    || is_case_line(code_trimmed);

                if !trimmed.is_empty() && !is_pure_comment_line(trimmed) {
                    for target in &parsed_targets {
                        if target.kind == ImpactTargetKind::File && norm_file == target.norm_path {
                            continue;
                        }
                        if let Some(hit_kind) = classify_line_hit(
                            &norm_file,
                            trimmed,
                            code_trimmed,
                            is_ui_file,
                            is_mcp_file,
                            in_dispatch_context,
                            target,
                        ) {
                            hits.push(ImpactHit {
                                path: norm_file.clone(),
                                line: idx + 1,
                                kind: hit_kind,
                                target: target.raw.clone(),
                                target_kind: target.kind,
                                surface: surface.clone(),
                                snippet: truncate_snippet(trimmed),
                            });
                        }
                    }
                }

                update_dispatch_brace_state(
                    &code_only,
                    &mut brace_depth,
                    &mut dispatch_depths,
                    &mut pending_dispatch,
                );
            }
        }

        hits.sort();
        hits.dedup();
        let truncated = match max_results {
            Some(cap) if hits.len() > cap => {
                hits.truncate(cap);
                true
            }
            _ => false,
        };
        let (checklist, total_files_matched) = build_surface_checklist(&hits);
        ImpactReport {
            targets: normalized_targets,
            hits,
            checklist,
            total_files_matched,
            truncated,
        }
    }

    fn parity_corpus_files() -> Vec<SourceFile> {
        let long_unicode = format!(
            "const note = \"{}evaluate_completion_gate{}\";\n",
            "αβ".repeat(90),
            "γδ".repeat(30)
        );
        vec![
            sf("src/core/checks.rs", "pub struct Checks;\n"),
            sf(
                "src/core/mod.rs",
                "pub mod checks;\npub use self::checks::Checks;\n",
            ),
            sf(
                "src/core/sibling.rs",
                "use super::checks::Checks;\nlet _ = Checks;\n",
            ),
            sf(
                "src/adapters/broker_gates.rs",
                "// comment referencing evaluate_completion_gate\n/* match x { */\nfn g(r: RoleId) {\n    match r {\n        RoleId::Builder => evaluate_completion_gate(),\n        _ => {}\n    }\n}\nlet raw = r#\"evaluate_completion_gate { not a brace }\"#;\n",
            ),
            sf(
                "src/adapters/mcp.rs",
                "const T: &str = \"impact_scan\";\nfn call() { let _ = \"__impact_scan\"; }\n",
            ),
            sf(
                "web/api/index.ts",
                "export const board = () => fetch('/board');\n",
            ),
            sf(
                "web/api/sub/consumer.tsx",
                "import { board } from \"..\";\nimport * as alias from \"@/api/client.TS\";\nexport const C = () => <ImpactPanel onClick={run_impact_scan} />;\nconst a = fetch('/board/42');\nconst b = fetch('/board_extra');\nconst c = invoke('run_impact_scan');\n",
            ),
            sf("web/api/client.ts", "export const x = 1;\n"),
            sf(
                "pkg/engine/__init__.py",
                "# python comment mentioning evaluate_completion_gate\n",
            ),
            sf(
                "pkg/engine/sub.py",
                "from . import helper\nfrom pkg.engine.scorer import score\n",
            ),
            sf("Sources/CoreKit/Router.swift", "public struct Router {}\n"),
            sf(
                "Sources/App/App.swift",
                "@testable import CoreKit\nlet _ = \"αβγ\";\n",
            ),
            sf("web/long_unicode.ts", &long_unicode),
            sf(
                "src/core/unrelated.rs",
                "pub fn totally_unrelated() { let _ = 42; }\n",
            ),
        ]
    }

    #[test]
    fn impact_matcher_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        fn assert_send<T: Send>() {}
        assert_send_sync::<ImpactMatcher>();
        assert_send::<ImpactScratch>();
    }

    #[test]
    fn strip_strings_and_line_comments_matches_reference_on_all_edge_cases() {
        let cases = [
            "",
            "let x = 1;",
            "let x = 1; // comment \"ignored\"",
            "// pure comment",
            "/* block comment { match x */",
            "let s = \"hello\"; // c",
            "let s = \"unterminated",
            "let s = \"a\\\"b\" + 'c' + `tmpl { }`",
            "let s = \"α\\β\" + γ // δ",
            "let r = r#\"foo { bar }\"#; // tail",
            "let c = '\\''; let d = \"\\\\\"; x",
            "# python comment with 'quote' and // slash",
            "\"emoji 🚀 \\\" escaped\" + '✓'",
        ];

        let mut buf = String::new();
        for case in cases {
            let expected = reference_strip_strings_and_line_comments(case);
            let actual = strip_strings_and_line_comments_into(case, &mut buf);
            assert_eq!(actual, expected, "mismatch on line: {case:?}");
        }
    }

    #[test]
    fn impact_matcher_matches_reference_across_all_target_kinds_and_caps() {
        let files = parity_corpus_files();
        let mut reversed_files = files.clone();
        reversed_files.reverse();

        let targets: Vec<String> = [
            "src/core/checks.rs",
            "web/api/index.ts",
            "web/api/client.ts",
            "pkg/engine/__init__.py",
            "Sources/CoreKit/Router.swift",
            "crate::core::checks",
            "pkg.engine.scorer",
            "evaluate_completion_gate",
            "RoleId",
            "ImpactPanel",
            "run_impact_scan",
            "impact_scan",
            "engine",
            "αβγ",
            "/board",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();

        let bounds = boundaries();
        let matcher = ImpactMatcher::new(&bounds, &targets);
        assert_eq!(matcher.targets().len(), targets.len());

        for cap in [None, Some(0), Some(1), Some(5), Some(100)] {
            let expected = reference_scan_impact_no_prefilter(&files, &bounds, &targets, cap);
            let actual = scan_impact(&files, &bounds, &targets, cap);
            let reversed = matcher.scan_files(&reversed_files, cap);

            assert_eq!(actual, expected, "parity mismatch for cap={cap:?}");
            assert_eq!(
                reversed, expected,
                "order-determinism mismatch for cap={cap:?}"
            );
            assert_eq!(
                serde_json::to_string(&actual).ok(),
                serde_json::to_string(&expected).ok(),
                "JSON parity mismatch for cap={cap:?}"
            );
        }

        // Verify relative JS `..` and relative Python `from .` hits were NOT missed by prefilter.
        let full = matcher.scan_files(&files, None);
        assert!(full.hits.iter().any(|h| {
            h.path == "web/api/sub/consumer.tsx"
                && h.target == "web/api/index.ts"
                && h.kind == ImpactHitKind::ReverseImporter
        }));
        assert!(full.hits.iter().any(|h| {
            h.path == "pkg/engine/sub.py"
                && h.target == "pkg/engine/__init__.py"
                && h.kind == ImpactHitKind::ReverseImporter
        }));
        assert!(full.hits.iter().any(|h| {
            h.path == "pkg/engine/sub.py"
                && h.target == "engine"
                && h.kind == ImpactHitKind::ReverseImporter
        }));
        assert!(!full.hits.iter().any(|h| h.path == "src/core/unrelated.rs"));
    }

    #[test]
    fn route_only_fast_path_matches_reference() {
        let files = parity_corpus_files();
        let targets = vec!["/board".to_owned()];
        let bounds = boundaries();
        let expected = reference_scan_impact_no_prefilter(&files, &bounds, &targets, None);
        let actual = scan_impact(&files, &bounds, &targets, None);
        assert_eq!(actual, expected);
        assert_ne!(actual.hits.len(), 0);
    }
}
