//! PDD Layer 1 executable proof suite for Blast-Radius Control, Impact Scanning,
//! Intra-Layer Modularity, Manifest Purity, God-File Ratchet, Dead-Export Detection,
//! Cross-Boundary Contract Fixtures, and the Seam Reviewer Role (`blast-radius-v1`).
//!
//! Proof Tier: `Stateful`
//!
//! Invariants encoded:
//! - INV-B1 (`scan_impact` & `run_impact_scan`): Reverse importers across Rust, TS/JS, Python,
//!   and Swift; dispatch sites (`match`/`switch`/`case`); HTTP/IPC/UI/MCP callers; deterministic
//!   surface-grouped checklist & truncation; input-order invariance; monotonicity; empty targets.
//! - INV-B2 (`verify_owned_paths`, `MemberRecord::owned_paths`, & `BoardStore` persistence):
//!   Empty `owned_paths` always passes (backwards-compatible); non-empty `owned_paths` rejects
//!   out-of-scope edits with `FindingKind::OwnershipViolation` and accepts union-matched paths;
//!   serde backwards compat; `BoardStore` persists `owned_paths` across `insert_member`/load and
//!   migrates legacy SQLite databases lacking the column cleanly.
//! - INV-B3 (`check_intra_layer_modules` & `run_check_suite` non-diff wiring): Acyclic sibling
//!   DAGs yield 0 `ModuleCycle` findings; cyclic sibling graphs yield >=1 `ModuleCycle` finding;
//!   `max_module_fan_out` fails with `ModuleFanOutExceeded` iff distinct sibling fan-out exceeds
//!   cap; `run_check_suite(..., run_jigs=false)` surfaces both `ModuleCycle` and
//!   `ImpureManifestDep` with `CheckStatus::CodeFailure`.
//! - INV-B4 (`check_manifest_purity` & `ProjectConfig` TOML): Forbidden dependencies in
//!   `Cargo.toml` (`[dependencies]`) and `package.json` (`dependencies`) inside pure/matched
//!   layers fail with `ImpureManifestDep`; clean and non-pure manifests pass; legacy TOML compat.
//! - INV-B5 (`check_blast_radius_ratchet`, `BlastRadiusFootprint`, & `run_check_suite` diff wiring):
//!   File size never fails: touched files ending above `max_file_lines` that grow are reported
//!   as advisory `OversizedFileGrowth` only; `changed_files.len() > max_files_per_worker` fails
//!   with `BlastRadiusExceeded`; `run_check_suite(..., Some(base_sha), ..., false)` wires the
//!   advisory growth report plus diff-scoped `DeadExport`, `BlastRadiusExceeded`, and
//!   `MissingContractFixture` checks.
//! - INV-B6 (`check_dead_exports`): Newly added unreferenced public exports (Rust, TS, Python)
//!   fail with `DeadExport`; referenced new exports pass; pre-existing unreferenced exports do
//!   not false-positive; test files, `#[cfg(test)]` tails, and `main.rs` are skipped; subset and
//!   count conservation hold universally.
//! - INV-B7 (`check_contract_fixtures`): Untouched producer & consumer layers yield 0 findings;
//!   touching either layer passes iff `shared_fixture` exists in `all_files` AND is referenced
//!   by a consumer/integration test; otherwise fails with `MissingContractFixture`.
//! - INV-B8 (`RoleId::SeamReviewer` & Advisor `impact_scan`): Parsing (`seam-reviewer`,
//!   `seam_reviewer`, `seam`), `as_str`, PDD separation from `Builder`, `ModelsConfig::resolve`
//!   precedence (`roles["seam-reviewer"] -> roles["reviewer"] -> defaults`), embedded
//!   `PacksLoader` persona covering the 5 seam failure modes & `impact_scan` checklist,
//!   `is_read_only_acp_tool_allowed` permitting `impact_scan`, AND `advisor_tool_definitions()`
//!   registering the `impact_scan` MCP tool.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::similar_names,
    reason = "PDD proof suite assertions use expect/unwrap/panic for explicit counterexample diagnostics"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::process::Command;

use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use tempfile::TempDir;

use swarm_runner::adapters::advisor_mcp::advisor_tool_definitions;
use swarm_runner::adapters::config::{
    FailoverConfig, ModelsConfig, ProjectConfig, RoleModelTarget,
};
use swarm_runner::adapters::impact::run_impact_scan;
use swarm_runner::adapters::jigs::{CheckStatus, run_check_suite};
use swarm_runner::adapters::packs_loader::PacksLoader;
use swarm_runner::adapters::store::BoardStore;
use swarm_runner::core::advisor::is_read_only_acp_tool_allowed;
use swarm_runner::core::board::MemberRecord;
use swarm_runner::core::checks::{
    BlastRadiusConfig, BlastRadiusFootprint, BoundaryConfig, ContractSpec, FindingKind, LayerSpec,
    OversizedFileGrowth, SourceFile, check_blast_radius_ratchet, check_contract_fixtures,
    check_dead_exports, check_intra_layer_modules, check_manifest_purity, verify_owned_paths,
};
use swarm_runner::core::impact::{ImpactHitKind, ImpactTargetKind, scan_impact};
use swarm_runner::core::pdd::validate_role_separation;
use swarm_runner::core::types::{
    ChannelName, MemberName, MemberState, RoleId, Seq, WakeMode, WorkspaceMode,
};

// =========================================================================
// Shared Helpers
// =========================================================================

fn standard_boundaries() -> BoundaryConfig {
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
        allowed_edges: vec![
            ["adapters".to_owned(), "core".to_owned()],
            ["cli".to_owned(), "adapters".to_owned()],
            ["cli".to_owned(), "core".to_owned()],
        ],
        forbidden_edges: vec![
            ["core".to_owned(), "adapters".to_owned()],
            ["core".to_owned(), "cli".to_owned()],
            ["adapters".to_owned(), "cli".to_owned()],
        ],
        forbidden_core_imports: vec!["std::fs".to_owned(), "tokio".to_owned()],
        max_module_fan_out: None,
        forbidden_manifest_deps: BTreeMap::new(),
    }
}

fn sf(path: &str, content: &str) -> SourceFile {
    SourceFile {
        path: path.to_owned(),
        content: content.to_owned(),
    }
}

fn lines_of(n: usize) -> String {
    (0..n)
        .map(|i| format!("pub fn line_{i}() {{}}"))
        .collect::<Vec<_>>()
        .join("\n")
}

// =========================================================================
// INV-B1: `scan_impact` & `run_impact_scan`
// =========================================================================

#[test]
fn inv_b1_empty_and_blank_targets_return_empty_report() {
    let boundaries = standard_boundaries();
    let files = vec![
        sf("src/core/checks.rs", "pub fn alpha() {}\n"),
        sf(
            "src/adapters/jigs.rs",
            "use crate::core::checks::alpha;\npub fn run() { alpha(); }\n",
        ),
    ];

    let empty = scan_impact(&files, &boundaries, &[], None);
    assert!(empty.hits.is_empty(), "empty targets must produce 0 hits");
    assert!(
        empty.checklist.is_empty(),
        "empty targets must produce empty checklist"
    );
    assert_eq!(empty.total_files_matched, 0);
    assert!(!empty.truncated);

    let blank = scan_impact(
        &files,
        &boundaries,
        &["   ".to_owned(), "\t".to_owned()],
        None,
    );
    assert!(blank.hits.is_empty(), "blank targets must produce 0 hits");
    assert!(
        blank.checklist.is_empty(),
        "blank targets must produce empty checklist"
    );
    assert_eq!(blank.total_files_matched, 0);
    assert!(!blank.truncated);
}

#[test]
fn inv_b1_reverse_importers_across_rust_ts_js_python_swift() {
    let boundaries = standard_boundaries();
    let files = vec![
        // Rust
        sf("src/core/checks.rs", "pub struct StaticFinding;\n"),
        sf(
            "src/adapters/jigs.rs",
            "use std::path::Path;\nuse crate::core::checks::StaticFinding;\n",
        ),
        // TypeScript / JavaScript
        sf("web/api/client.ts", "export function fetchBoard() {}\n"),
        sf(
            "web/components/Board.tsx",
            "import { fetchBoard } from \"../api/client\";\nexport const Board = () => fetchBoard();\n",
        ),
        sf(
            "web/legacy.js",
            "const client = require(\"./api/client\");\nmodule.exports = client;\n",
        ),
        // Python
        sf("pkg/engine/scorer.py", "def score(x):\n    return x\n"),
        sf(
            "pkg/cli/run.py",
            "from pkg.engine.scorer import score\nprint(score(1))\n",
        ),
        sf(
            "pkg/worker.py",
            "import pkg.engine.scorer\nval = pkg.engine.scorer.score(2)\n",
        ),
        // Swift
        sf("Sources/CoreKit/Router.swift", "public struct Router {}\n"),
        sf(
            "Sources/App/MainView.swift",
            "import SwiftUI\nimport CoreKit\nstruct MainView {}\n",
        ),
        // Unrelated control file
        sf("src/core/unrelated.rs", "pub fn noop() {}\n"),
    ];

    // Rust reverse importer
    let rust_rep = scan_impact(
        &files,
        &boundaries,
        &["src/core/checks.rs".to_owned()],
        None,
    );
    assert!(
        rust_rep.hits.iter().any(|h| {
            h.path == "src/adapters/jigs.rs"
                && h.line == 2
                && h.kind == ImpactHitKind::ReverseImporter
        }),
        "expected Rust reverse importer hit in src/adapters/jigs.rs:2, got {:?}",
        rust_rep.hits
    );
    assert!(
        !rust_rep
            .hits
            .iter()
            .any(|h| h.path == "src/core/unrelated.rs"),
        "unrelated file must not be matched"
    );

    // TS & JS reverse importers
    let ts_rep = scan_impact(&files, &boundaries, &["web/api/client.ts".to_owned()], None);
    assert!(
        ts_rep.hits.iter().any(|h| {
            h.path == "web/components/Board.tsx"
                && h.line == 1
                && h.kind == ImpactHitKind::ReverseImporter
        }),
        "expected TS reverse importer hit in Board.tsx:1, got {:?}",
        ts_rep.hits
    );
    assert!(
        ts_rep.hits.iter().any(|h| {
            h.path == "web/legacy.js" && h.line == 1 && h.kind == ImpactHitKind::ReverseImporter
        }),
        "expected JS require() reverse importer hit in legacy.js:1, got {:?}",
        ts_rep.hits
    );

    // Python reverse importers
    let py_rep = scan_impact(
        &files,
        &boundaries,
        &["pkg/engine/scorer.py".to_owned()],
        None,
    );
    assert!(
        py_rep.hits.iter().any(|h| {
            h.path == "pkg/cli/run.py" && h.line == 1 && h.kind == ImpactHitKind::ReverseImporter
        }),
        "expected Python from-import hit in pkg/cli/run.py:1, got {:?}",
        py_rep.hits
    );
    assert!(
        py_rep.hits.iter().any(|h| {
            h.path == "pkg/worker.py" && h.line == 1 && h.kind == ImpactHitKind::ReverseImporter
        }),
        "expected Python import hit in pkg/worker.py:1, got {:?}",
        py_rep.hits
    );

    // Swift reverse importer
    let swift_rep = scan_impact(&files, &boundaries, &["CoreKit".to_owned()], None);
    assert!(
        swift_rep.hits.iter().any(|h| {
            h.path == "Sources/App/MainView.swift"
                && h.line == 2
                && h.kind == ImpactHitKind::ReverseImporter
        }),
        "expected Swift import CoreKit hit in MainView.swift:2, got {:?}",
        swift_rep.hits
    );
}

#[test]
fn inv_b1_dispatch_sites_and_http_ipc_ui_mcp_callers() {
    let boundaries = standard_boundaries();
    let files = vec![
        sf(
            "src/adapters/packs_loader.rs",
            "fn label(role: RoleId) -> &'static str {\n    match role {\n        RoleId::SeamReviewer => \"seam\",\n        _ => \"other\",\n    }\n}\n",
        ),
        sf(
            "web/status.ts",
            "export function renderKind(kind: string) {\n  switch (kind) {\n    case \"FindingKind\": return 1;\n  }\n}\n",
        ),
        sf(
            "web/api/impact.ts",
            "export async function loadImpact() {\n  return fetch('/api/runs/impact', { method: 'POST' });\n}\n",
        ),
        sf(
            "src/adapters/hub_web.rs",
            "pub fn routes() {\n    router.route(\"/api/runs/impact\", post(handle_impact));\n}\n",
        ),
        sf(
            "desktop/src/bridge.ts",
            "export const scan = () => invoke('run_impact_scan', { targets: [] });\n",
        ),
        sf(
            "web/components/App.tsx",
            "export function App() {\n  return <ImpactPanel open={true} />;\n}\n",
        ),
        sf(
            "src/adapters/advisor_mcp.rs",
            "const TOOLS: &[&str] = &[\"impact_scan\"];\nfn dispatch(tool: &str) { if tool == \"impact_scan\" {} }\n",
        ),
    ];

    // Dispatch sites (Rust match + TS case/switch)
    let dispatch_rep = scan_impact(
        &files,
        &boundaries,
        &["RoleId".to_owned(), "FindingKind".to_owned()],
        None,
    );
    assert!(
        dispatch_rep
            .hits
            .iter()
            .any(|h| h.path == "src/adapters/packs_loader.rs"
                && h.kind == ImpactHitKind::DispatchSite),
        "expected Rust match DispatchSite hit, got {:?}",
        dispatch_rep.hits
    );
    assert!(
        dispatch_rep
            .hits
            .iter()
            .any(|h| h.path == "web/status.ts" && h.kind == ImpactHitKind::DispatchSite),
        "expected TS switch/case DispatchSite hit, got {:?}",
        dispatch_rep.hits
    );

    // HTTP callers
    let http_rep = scan_impact(&files, &boundaries, &["/api/runs/impact".to_owned()], None);
    assert!(
        http_rep.hits.iter().any(|h| {
            h.path == "web/api/impact.ts"
                && h.kind == ImpactHitKind::HttpCaller
                && h.target_kind == ImpactTargetKind::Route
        }),
        "expected frontend HttpCaller hit for /api/runs/impact, got {:?}",
        http_rep.hits
    );
    assert!(
        http_rep.hits.iter().any(|h| {
            h.path == "src/adapters/hub_web.rs"
                && h.kind == ImpactHitKind::HttpCaller
                && h.target_kind == ImpactTargetKind::Route
        }),
        "expected backend route HttpCaller hit for /api/runs/impact, got {:?}",
        http_rep.hits
    );

    // IPC caller
    let ipc_rep = scan_impact(&files, &boundaries, &["run_impact_scan".to_owned()], None);
    assert!(
        ipc_rep
            .hits
            .iter()
            .any(|h| h.path == "desktop/src/bridge.ts" && h.kind == ImpactHitKind::IpcCaller),
        "expected IpcCaller hit for invoke('run_impact_scan'), got {:?}",
        ipc_rep.hits
    );

    // UI caller
    let ui_rep = scan_impact(&files, &boundaries, &["ImpactPanel".to_owned()], None);
    assert!(
        ui_rep
            .hits
            .iter()
            .any(|h| h.path == "web/components/App.tsx" && h.kind == ImpactHitKind::UiCaller),
        "expected UiCaller hit for <ImpactPanel />, got {:?}",
        ui_rep.hits
    );

    // MCP tool caller
    let mcp_rep = scan_impact(&files, &boundaries, &["impact_scan".to_owned()], None);
    assert!(
        mcp_rep
            .hits
            .iter()
            .any(|h| h.path == "src/adapters/advisor_mcp.rs" && h.kind == ImpactHitKind::McpTool),
        "expected McpTool hit for impact_scan, got {:?}",
        mcp_rep.hits
    );
}

#[test]
fn inv_b1_surface_grouped_checklist_and_max_results_truncation() {
    let boundaries = standard_boundaries();
    let files = vec![
        sf(
            "src/cli/cmd.rs",
            "use crate::core::checks::BlastRadiusConfig;\n",
        ),
        sf(
            "src/adapters/a.rs",
            "use crate::core::checks::BlastRadiusConfig;\n",
        ),
        sf(
            "src/adapters/b.rs",
            "use crate::core::checks::BlastRadiusConfig;\nlet _ = BlastRadiusConfig::default();\n",
        ),
        sf(
            "tests/integration.rs",
            "use swarm_runner::core::checks::BlastRadiusConfig;\n",
        ),
    ];

    let full = scan_impact(&files, &boundaries, &["BlastRadiusConfig".to_owned()], None);
    assert!(!full.truncated);
    assert!(
        full.hits.len() >= 4,
        "expected >=4 hits, got {:?}",
        full.hits
    );
    assert_eq!(full.total_files_matched, 4);

    // Checklist surfaces must be deterministically sorted lexicographically.
    let surfaces: Vec<&str> = full.checklist.iter().map(|g| g.surface.as_str()).collect();
    let mut sorted_surfaces = surfaces.clone();
    sorted_surfaces.sort_unstable();
    sorted_surfaces.dedup();
    assert_eq!(
        surfaces, sorted_surfaces,
        "checklist surfaces must be unique and sorted"
    );
    assert!(surfaces.contains(&"adapters"));
    assert!(surfaces.contains(&"cli"));

    // Within each surface group, files must be unique and sorted; hit_count must sum to hits.len().
    let mut sum_hits = 0usize;
    let mut unique_files = BTreeSet::new();
    for group in &full.checklist {
        let mut sorted_files = group.files.clone();
        sorted_files.sort();
        sorted_files.dedup();
        assert_eq!(group.files, sorted_files);
        assert!(group.hit_count >= group.files.len());
        sum_hits += group.hit_count;
        for f in &group.files {
            unique_files.insert(f.clone());
        }
    }
    assert_eq!(sum_hits, full.hits.len());
    assert_eq!(unique_files.len(), full.total_files_matched);

    // Truncation bound
    let capped = scan_impact(
        &files,
        &boundaries,
        &["BlastRadiusConfig".to_owned()],
        Some(2),
    );
    assert!(
        capped.truncated,
        "expected truncated=true when hits exceed cap"
    );
    assert!(capped.hits.len() <= 2);
}

#[test]
fn inv_b1_adapter_run_impact_scan_reads_repo_and_respects_excludes() {
    let tmp = TempDir::new().expect("tempdir");
    fs::create_dir_all(tmp.path().join("src/core")).expect("mkdir core");
    fs::create_dir_all(tmp.path().join("src/adapters")).expect("mkdir adapters");
    fs::create_dir_all(tmp.path().join("target/generated")).expect("mkdir target");

    fs::write(
        tmp.path().join("src/core/ledger.rs"),
        "pub struct LedgerEntry;\n",
    )
    .expect("write core");
    fs::write(
        tmp.path().join("src/adapters/ledger_io.rs"),
        "use crate::core::ledger::LedgerEntry;\n",
    )
    .expect("write adapter");
    fs::write(
        tmp.path().join("target/generated/noise.rs"),
        "use crate::core::ledger::LedgerEntry;\n",
    )
    .expect("write excluded target");

    let cfg = ProjectConfig {
        boundaries: standard_boundaries(),
        ..ProjectConfig::default()
    };

    let report = run_impact_scan(tmp.path(), &cfg, &["src/core/ledger.rs".to_owned()], None);
    assert!(
        report
            .hits
            .iter()
            .any(|h| h.path == "src/adapters/ledger_io.rs"),
        "adapter run_impact_scan must find src/adapters/ledger_io.rs, got {:?}",
        report.hits
    );
    assert!(
        !report.hits.iter().any(|h| h.path.starts_with("target/")),
        "adapter run_impact_scan must exclude config.ratchet.exclude_dirs"
    );
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 96,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_B1A5_0001),
        .. ProptestConfig::default()
    })]

    /// INV-B1 (Order Invariance + Monotonicity):
    /// 1. Permuting the input `files` slice yields the exact same `ImpactReport`.
    /// 2. Adding a referencing file never shrinks `total_files_matched`, preserves all previously
    ///    matched files, and includes the new referencing file.
    /// 3. Adding an unrelated file leaves `hits` identical.
    #[test]
    fn inv_b1_proptest_order_invariance_and_monotonicity(
        target_mod in "[a-z][a-z0-9_]{2,10}",
        caller_stems in prop::collection::btree_set("[a-z][a-z0-9]{2,8}", 1..=5),
        extra_stem in "[a-z][a-z0-9]{2,8}",
        unrelated_stem in "[a-z][a-z0-9]{2,8}",
    ) {
        prop_assume!(!caller_stems.contains(&extra_stem));
        prop_assume!(!caller_stems.contains(&unrelated_stem));
        prop_assume!(extra_stem != unrelated_stem);
        prop_assume!(unrelated_stem != target_mod);

        let boundaries = standard_boundaries();
        let target_path = format!("src/core/{target_mod}.rs");
        let mut files = vec![sf(&target_path, "pub fn entry() {}\n")];
        for stem in &caller_stems {
            files.push(sf(
                &format!("src/adapters/{stem}.rs"),
                &format!("use crate::core::{target_mod}::entry;\npub fn call_{stem}() {{ entry(); }}\n"),
            ));
        }

        let targets = vec![target_path];
        let forward = scan_impact(&files, &boundaries, &targets, None);

        let mut reversed = files.clone();
        reversed.reverse();
        let backward = scan_impact(&reversed, &boundaries, &targets, None);

        prop_assert_eq!(&forward, &backward, "scan_impact must be invariant under file ordering");
        prop_assert!(
            forward.total_files_matched >= caller_stems.len(),
            "expected all {} callers to match, got {:?}",
            caller_stems.len(),
            forward
        );

        let before_paths: BTreeSet<String> = forward.hits.iter().map(|h| h.path.clone()).collect();

        // Monotonicity: adding a referencing file never shrinks matched files and adds the new file.
        let extra_path = format!("src/cli/{extra_stem}.rs");
        let mut with_extra = files.clone();
        with_extra.push(sf(
            &extra_path,
            &format!("use crate::core::{target_mod}::entry;\n"),
        ));
        let after_extra = scan_impact(&with_extra, &boundaries, &targets, None);
        let after_paths: BTreeSet<String> = after_extra.hits.iter().map(|h| h.path.clone()).collect();

        prop_assert!(after_extra.total_files_matched >= forward.total_files_matched);
        prop_assert!(before_paths.is_subset(&after_paths));
        prop_assert!(after_paths.contains(&extra_path));

        // Adding an unrelated file does not change hits.
        let mut with_unrelated = files;
        with_unrelated.push(sf(
            &format!("src/cli/{unrelated_stem}.rs"),
            "pub fn completely_different() -> usize { 42 }\n",
        ));
        let after_unrelated = scan_impact(&with_unrelated, &boundaries, &targets, None);
        prop_assert_eq!(after_unrelated.hits, forward.hits);
    }
}

// =========================================================================
// INV-B2: `verify_owned_paths` & `MemberRecord::owned_paths`
// =========================================================================

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 160,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_B1A5_0002),
        .. ProptestConfig::default()
    })]

    /// INV-B2:
    /// - Empty `owned_paths` always passes (0 findings) for any changed files.
    /// - Non-empty `owned_paths` accepts any file matching at least one glob and rejects every
    ///   file matching none with `FindingKind::OwnershipViolation`.
    #[test]
    fn inv_b2_proptest_owned_paths_enforcement(
        allowed_dir in "[a-z]{3,8}",
        extra_dir in "[a-z]{3,8}",
        forbidden_dir in "[a-z]{3,8}",
        ok_stem in "[a-z]{2,8}",
        ok_stem_2 in "[a-z]{2,8}",
        bad_stem in "[a-z]{2,8}",
    ) {
        prop_assume!(forbidden_dir != allowed_dir && forbidden_dir != extra_dir);

        let in_scope_1 = format!("src/{allowed_dir}/{ok_stem}.rs");
        let in_scope_2 = format!("src/{extra_dir}/sub/{ok_stem_2}.rs");
        let out_of_scope = format!("src/{forbidden_dir}/{bad_stem}.rs");

        // Backwards compatibility: empty owned_paths never flags anything.
        let empty_findings = verify_owned_paths(
            &[],
            &[in_scope_1.clone(), in_scope_2.clone(), out_of_scope.clone()],
        );
        prop_assert!(empty_findings.is_empty());

        // Non-empty owned_paths: union of globs accepted, out-of-scope rejected.
        let owned = vec![
            format!("src/{allowed_dir}/**"),
            format!("src/{extra_dir}/**"),
        ];

        let clean = verify_owned_paths(&owned, &[in_scope_1.clone(), in_scope_2.clone()]);
        prop_assert!(clean.is_empty(), "all in-scope paths must pass: {:?}", clean);

        let mixed = verify_owned_paths(
            &owned,
            &[in_scope_1, out_of_scope.clone(), in_scope_2],
        );
        prop_assert_eq!(mixed.len(), 1, "expected exactly 1 violation, got {:?}", mixed);
        prop_assert_eq!(mixed[0].kind, FindingKind::OwnershipViolation);
        prop_assert_eq!(&mixed[0].path, &out_of_scope);
    }
}

#[test]
fn inv_b2_member_record_owned_paths_serde_backwards_compat() {
    let legacy_json = r#"{
        "name": "builder-1",
        "role": "builder",
        "parent": "coordinator",
        "model": "neon",
        "workspace_mode": "share",
        "workspace_path": "/tmp/wt",
        "channels": ["main"],
        "state": "waiting",
        "wake_mode": "mentions",
        "wait_since": 0,
        "last_read_seq": 0,
        "last_post_seq": 0,
        "last_error": null
    }"#;
    let parsed: MemberRecord =
        serde_json::from_str(legacy_json).expect("legacy MemberRecord JSON must deserialize");
    assert!(
        parsed.owned_paths.is_empty(),
        "legacy MemberRecord without owned_paths must default to empty"
    );

    let with_owned = MemberRecord {
        name: MemberName::parse_worker("builder-1").expect("worker"),
        role: RoleId::Builder,
        parent: Some(MemberName::coordinator()),
        model: "neon".to_owned(),
        workspace_mode: WorkspaceMode::Share,
        workspace_path: "/tmp/wt".to_owned(),
        channels: vec![ChannelName::main()],
        state: MemberState::Waiting,
        wake_mode: WakeMode::Mentions,
        wait_since: Seq::ZERO,
        last_read_seq: Seq::ZERO,
        last_post_seq: Seq::ZERO,
        last_error: None,
        owned_paths: vec![
            "src/core/**".to_owned(),
            "src/adapters/impact.rs".to_owned(),
        ],
    };
    let encoded = serde_json::to_string(&with_owned).expect("serialize");
    let decoded: MemberRecord = serde_json::from_str(&encoded).expect("deserialize");
    assert_eq!(decoded.owned_paths, with_owned.owned_paths);
}

// =========================================================================
// INV-B3: `check_intra_layer_modules` (Cycles & Fan-Out Cap)
// =========================================================================

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_B1A5_0003),
        .. ProptestConfig::default()
    })]

    /// INV-B3a: Any strictly acyclic intra-layer sibling DAG produces ZERO `ModuleCycle` findings.
    #[test]
    fn inv_b3_proptest_random_dags_have_zero_module_cycles(
        node_count in 2usize..=7,
        edge_mask in any::<u32>(),
    ) {
        let boundaries = standard_boundaries();
        let mut files = Vec::new();
        let mut bit = 0u32;
        for i in 0..node_count {
            let mut body = String::new();
            for j in (i + 1)..node_count {
                if ((edge_mask >> (bit % 32)) & 1) == 1 {
                    let _ = writeln!(body, "use crate::core::mod_{j}::item;");
                }
                bit += 1;
            }
            body.push_str("pub fn item() {}\n");
            files.push(sf(&format!("src/core/mod_{i}.rs"), &body));
        }

        let findings = check_intra_layer_modules(&boundaries, &files);
        let cycle_findings: Vec<_> = findings
            .iter()
            .filter(|f| f.kind == FindingKind::ModuleCycle)
            .collect();
        prop_assert!(
            cycle_findings.is_empty(),
            "acyclic DAG must yield 0 ModuleCycle findings, got {:?}",
            cycle_findings
        );
    }

    /// INV-B3b: Any intra-layer sibling graph containing a directed cycle of length `k >= 2`
    /// MUST produce at least one `FindingKind::ModuleCycle` finding.
    #[test]
    fn inv_b3_proptest_cyclic_sibling_graphs_always_detected(
        cycle_len in 2usize..=6,
        extra_nodes in 0usize..=3,
    ) {
        let boundaries = standard_boundaries();
        let mut files = Vec::new();
        for i in 0..cycle_len {
            let next = (i + 1) % cycle_len;
            files.push(sf(
                &format!("src/core/cyc_{i}.rs"),
                &format!("use crate::core::cyc_{next}::ping;\npub fn ping() {{}}\n"),
            ));
        }
        for e in 0..extra_nodes {
            files.push(sf(
                &format!("src/core/leaf_{e}.rs"),
                "pub fn leaf() {}\n",
            ));
        }

        let findings = check_intra_layer_modules(&boundaries, &files);
        prop_assert!(
            findings.iter().any(|f| f.kind == FindingKind::ModuleCycle),
            "expected ModuleCycle for cycle_len={}, got {:?}",
            cycle_len,
            findings
        );
    }

    /// INV-B3c: `max_module_fan_out = Some(cap)` emits `FindingKind::ModuleFanOutExceeded`
    /// IF AND ONLY IF a module imports strictly more than `cap` distinct sibling modules.
    #[test]
    fn inv_b3_proptest_module_fan_out_cap_exact_threshold(
        fan_out in 0usize..=8,
        cap in 0usize..=8,
    ) {
        let mut boundaries = standard_boundaries();
        boundaries.max_module_fan_out = Some(cap);

        let mut hub_body = String::new();
        let mut files = Vec::new();
        for i in 0..fan_out {
            // Import each sibling twice to prove distinct sibling counting (not raw line count).
            let _ = writeln!(hub_body, "use crate::core::dep_{i}::a;");
            let _ = writeln!(hub_body, "use crate::core::dep_{i}::b;");
            files.push(sf(
                &format!("src/core/dep_{i}.rs"),
                "pub fn a() {}\npub fn b() {}\n",
            ));
        }
        hub_body.push_str("pub fn hub() {}\n");
        files.push(sf("src/core/hub.rs", &hub_body));

        let findings = check_intra_layer_modules(&boundaries, &files);
        let has_fan_out = findings
            .iter()
            .any(|f| f.kind == FindingKind::ModuleFanOutExceeded);
        let has_cycle = findings.iter().any(|f| f.kind == FindingKind::ModuleCycle);

        prop_assert!(!has_cycle, "star graph is acyclic, got {:?}", findings);
        prop_assert_eq!(
            has_fan_out,
            fan_out > cap,
            "fan_out={}, cap={}, findings={:?}",
            fan_out,
            cap,
            findings
        );
    }
}

#[test]
fn inv_b3_ts_relative_intra_layer_cycle_detected() {
    let config = BoundaryConfig {
        layers: vec![LayerSpec {
            name: "domain".to_owned(),
            paths: vec!["web/domain/**".to_owned()],
            pure: true,
        }],
        ..BoundaryConfig::default()
    };
    let files = vec![
        sf(
            "web/domain/alpha.ts",
            "import { beta } from \"./beta\";\nexport const alpha = () => beta();\n",
        ),
        sf(
            "web/domain/beta.ts",
            "import { alpha } from \"./alpha\";\nexport const beta = () => alpha();\n",
        ),
    ];

    let findings = check_intra_layer_modules(&config, &files);
    assert!(
        findings.iter().any(|f| f.kind == FindingKind::ModuleCycle),
        "expected TS intra-layer ModuleCycle, got {findings:?}"
    );
}

// =========================================================================
// INV-B4: `check_manifest_purity` & `ProjectConfig` TOML Compatibility
// =========================================================================

#[test]
fn inv_b4_cargo_and_package_json_manifest_purity() {
    let mut forbidden_manifest_deps = BTreeMap::new();
    forbidden_manifest_deps.insert(
        "core".to_owned(),
        vec![
            "tokio".to_owned(),
            "rusqlite".to_owned(),
            "fs-extra".to_owned(),
        ],
    );

    let config = BoundaryConfig {
        layers: vec![
            LayerSpec {
                name: "core".to_owned(),
                paths: vec!["crates/core/**".to_owned(), "packages/core/**".to_owned()],
                pure: true,
            },
            LayerSpec {
                name: "adapters".to_owned(),
                paths: vec!["crates/adapters/**".to_owned()],
                pure: false,
            },
        ],
        forbidden_manifest_deps,
        ..BoundaryConfig::default()
    };

    let bad_cargo = sf(
        "crates/core/Cargo.toml",
        "[package]\nname = \"core\"\nversion = \"0.1.0\"\n\n[dependencies]\nserde = \"1.0\"\ntokio = { version = \"1\", features = [\"full\"] }\n",
    );
    let bad_pkg = sf(
        "packages/core/package.json",
        r#"{"name":"@app/core","dependencies":{"zod":"^3.23.0","fs-extra":"^11.2.0"}}"#,
    );
    let clean_cargo = sf(
        "crates/core/Cargo.toml",
        "[package]\nname = \"core\"\nversion = \"0.1.0\"\n\n[dependencies]\nserde = \"1.0\"\nthiserror = \"2.0\"\n",
    );
    let clean_pkg = sf(
        "packages/core/package.json",
        r#"{"name":"@app/core","dependencies":{"zod":"^3.23.0"}}"#,
    );
    let adapter_cargo = sf(
        "crates/adapters/Cargo.toml",
        "[package]\nname = \"adapters\"\nversion = \"0.1.0\"\n\n[dependencies]\ntokio = \"1\"\nrusqlite = \"0.34\"\n",
    );

    let bad_cargo_findings = check_manifest_purity(&config, &[bad_cargo]);
    assert!(
        bad_cargo_findings
            .iter()
            .any(|f| f.kind == FindingKind::ImpureManifestDep
                && f.path == "crates/core/Cargo.toml"
                && f.message.contains("tokio")),
        "expected ImpureManifestDep for tokio in crates/core/Cargo.toml, got {bad_cargo_findings:?}"
    );

    let bad_pkg_findings = check_manifest_purity(&config, &[bad_pkg]);
    assert!(
        bad_pkg_findings
            .iter()
            .any(|f| f.kind == FindingKind::ImpureManifestDep
                && f.path == "packages/core/package.json"
                && f.message.contains("fs-extra")),
        "expected ImpureManifestDep for fs-extra in packages/core/package.json, got {bad_pkg_findings:?}"
    );

    assert!(
        check_manifest_purity(&config, &[clean_cargo, clean_pkg, adapter_cargo]).is_empty(),
        "clean pure manifests and impure non-pure layer manifests must pass"
    );
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 120,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_B1A5_0004),
        .. ProptestConfig::default()
    })]

    /// INV-B4 (Manifest Purity Exactness):
    /// In a pure layer with forbidden dep `bad_dep`, `check_manifest_purity` emits
    /// `ImpureManifestDep` IF AND ONLY IF `bad_dep` is present in `[dependencies]` (`Cargo.toml`)
    /// or `"dependencies"` (`package.json`).
    #[test]
    fn inv_b4_proptest_manifest_purity_exact_detection(
        clean_dep in "[a-z][a-z0-9]{2,8}",
        bad_dep in "[a-z][a-z0-9]{2,8}",
        inject_bad in any::<bool>(),
        use_package_json in any::<bool>(),
    ) {
        prop_assume!(clean_dep != bad_dep);

        let mut forbidden = BTreeMap::new();
        forbidden.insert("core".to_owned(), vec![bad_dep.clone()]);
        let config = BoundaryConfig {
            layers: vec![LayerSpec {
                name: "core".to_owned(),
                paths: vec!["crates/core/**".to_owned()],
                pure: true,
            }],
            forbidden_manifest_deps: forbidden,
            ..BoundaryConfig::default()
        };

        let manifest = if use_package_json {
            let body = if inject_bad {
                format!(
                    r#"{{"name":"core","dependencies":{{"{clean_dep}":"^1.0.0","{bad_dep}":"^2.0.0"}}}}"#
                )
            } else {
                format!(r#"{{"name":"core","dependencies":{{"{clean_dep}":"^1.0.0"}}}}"#)
            };
            sf("crates/core/package.json", &body)
        } else {
            let body = if inject_bad {
                format!("[package]\nname = \"core\"\n\n[dependencies]\n{clean_dep} = \"1\"\n{bad_dep} = \"2\"\n")
            } else {
                format!("[package]\nname = \"core\"\n\n[dependencies]\n{clean_dep} = \"1\"\n")
            };
            sf("crates/core/Cargo.toml", &body)
        };

        let findings = check_manifest_purity(&config, &[manifest]);
        let has_impure = findings
            .iter()
            .any(|f| f.kind == FindingKind::ImpureManifestDep);
        prop_assert_eq!(has_impure, inject_bad, "findings={:?}", findings);
    }
}

#[test]
fn inv_b4_project_config_toml_backwards_compat_and_new_fields() {
    let legacy_toml = r#"
[project]
name = "legacy-app"
posture = "greenfield"

[boundaries]
layers = [{ name = "core", paths = ["src/core/**"], pure = true }]
"#;
    let legacy: ProjectConfig =
        toml::from_str(legacy_toml).expect("legacy .swarm.toml must parse cleanly");
    assert_eq!(legacy.boundaries.max_module_fan_out, None);
    assert!(legacy.boundaries.forbidden_manifest_deps.is_empty());
    assert_eq!(legacy.blast_radius, BlastRadiusConfig::default());
    assert!(
        legacy.contracts.is_empty(),
        "legacy .swarm.toml without contracts must default to empty"
    );

    let extended_toml = r#"
[project]
name = "blast-app"

[boundaries]
layers = [
  { name = "core", paths = ["src/core/**"], pure = true },
  { name = "ui", paths = ["web/**"], pure = false },
]
max_module_fan_out = 6

[boundaries.forbidden_manifest_deps]
core = ["tokio", "rusqlite"]

[blast_radius]
max_file_lines = 400
max_files_per_worker = 12

[[contracts]]
name = "board-api"
producer_layer = "core"
consumer_layer = "ui"
shared_fixture = "fixtures/board_api.json"
"#;
    let ext: ProjectConfig =
        toml::from_str(extended_toml).expect("extended .swarm.toml must parse cleanly");
    assert_eq!(ext.boundaries.max_module_fan_out, Some(6));
    assert_eq!(
        ext.boundaries.forbidden_manifest_deps.get("core"),
        Some(&vec!["tokio".to_owned(), "rusqlite".to_owned()])
    );
    assert_eq!(ext.blast_radius.max_file_lines, Some(400));
    assert_eq!(ext.blast_radius.max_files_per_worker, Some(12));
    assert_eq!(ext.contracts.len(), 1);
    assert_eq!(ext.contracts[0].name, "board-api");
    assert_eq!(ext.contracts[0].shared_fixture, "fixtures/board_api.json");
}

// =========================================================================
// INV-B5: `check_blast_radius_ratchet` & `BlastRadiusFootprint`
// =========================================================================

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 160,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_B1A5_0005),
        .. ProptestConfig::default()
    })]

    /// INV-B5a (Advisory File-Size Report):
    /// File size never produces a finding. An accurate `OversizedFileGrowth` is reported for a
    /// touched file IF AND ONLY IF it grew and ends above `max_file_lines`; untouched files and
    /// files that shrink or stay equal are never reported.
    #[test]
    fn inv_b5_proptest_oversized_growth_is_advisory(
        max_lines in 10usize..=80,
        legacy_extra in 1usize..=100,
        shrink_before_extra in 1usize..=80,
        shrink_delta in 0usize..=40,
        grow_before in 0usize..=120,
        grow_delta in 1usize..=40,
    ) {
        let cfg = BlastRadiusConfig {
            max_file_lines: Some(max_lines),
            max_files_per_worker: None,
        };

        // (a) Untouched legacy oversized file
        let legacy_lines = max_lines + legacy_extra;
        let legacy = sf("src/legacy_giant.rs", &lines_of(legacy_lines));
        let (f_untouched, g_untouched) = check_blast_radius_ratchet(
            &cfg,
            std::slice::from_ref(&legacy),
            std::slice::from_ref(&legacy),
            &["src/other_small.rs".to_owned()],
        );
        prop_assert!(f_untouched.is_empty(), "untouched file must never fail: {:?}", f_untouched);
        prop_assert!(g_untouched.is_empty());

        // (b) Touched oversized file that shrinks or stays equal
        let shrink_before = max_lines + shrink_before_extra;
        let shrink_after = shrink_before.saturating_sub(shrink_delta).max(1);
        let (f_shrink, g_shrink) = check_blast_radius_ratchet(
            &cfg,
            &[sf("src/big.rs", &lines_of(shrink_before))],
            &[sf("src/big.rs", &lines_of(shrink_after))],
            &["src/big.rs".to_owned()],
        );
        prop_assert!(f_shrink.is_empty(), "shrinking file must never fail: {:?}", f_shrink);
        prop_assert!(g_shrink.is_empty());

        // (c) Touched file that grows
        let grow_after = grow_before + grow_delta;
        let before_vec = if grow_before == 0 {
            Vec::new()
        } else {
            vec![sf("src/target.rs", &lines_of(grow_before))]
        };
        let after_vec = vec![sf("src/target.rs", &lines_of(grow_after))];
        let (f_grow, g_grow) = check_blast_radius_ratchet(
            &cfg,
            &before_vec,
            &after_vec,
            &["src/target.rs".to_owned()],
        );

        prop_assert!(f_grow.is_empty(), "growing file must never fail: {:?}", f_grow);
        if grow_after > max_lines {
            prop_assert_eq!(
                g_grow,
                vec![OversizedFileGrowth {
                    path: "src/target.rs".to_owned(),
                    before_lines: grow_before,
                    after_lines: grow_after,
                    max_file_lines: max_lines,
                }]
            );
        } else {
            prop_assert!(g_grow.is_empty());
        }
    }

    /// INV-B5b (`max_files_per_worker` Cap):
    /// Emits `FindingKind::BlastRadiusExceeded` iff `changed_files.len() > cap`.
    #[test]
    fn inv_b5_proptest_max_files_per_worker_cap(
        changed_count in 0usize..=24,
        cap in 1usize..=20,
    ) {
        let cfg = BlastRadiusConfig {
            max_file_lines: None,
            max_files_per_worker: Some(cap),
        };
        let changed: Vec<String> = (0..changed_count)
            .map(|i| format!("src/mod_{i}.rs"))
            .collect();
        let (findings, growths) = check_blast_radius_ratchet(&cfg, &[], &[], &changed);
        prop_assert!(growths.is_empty());
        let exceeded = findings
            .iter()
            .any(|f| f.kind == FindingKind::BlastRadiusExceeded);
        prop_assert_eq!(
            exceeded,
            changed_count > cap,
            "changed_count={}, cap={}, findings={:?}",
            changed_count,
            cap,
            findings
        );
    }
}

#[test]
fn inv_b5_footprint_struct_serde_roundtrip() {
    let fp = BlastRadiusFootprint {
        files_changed: 3,
        modules_touched: vec!["core::checks".to_owned(), "core::impact".to_owned()],
        new_module_edges: vec![["adapters::impact".to_owned(), "core::impact".to_owned()]],
        new_pub_symbols: vec!["scan_impact".to_owned()],
        unwired_new_exports: vec![],
        oversized_files_grown: vec![OversizedFileGrowth {
            path: "src/core/checks.rs".to_owned(),
            before_lines: 430,
            after_lines: 480,
            max_file_lines: 400,
        }],
        ownership_violations: vec!["src/cli/mod.rs".to_owned()],
    };
    let json = serde_json::to_string(&fp).expect("serialize footprint");
    let roundtrip: BlastRadiusFootprint =
        serde_json::from_str(&json).expect("deserialize footprint");
    assert_eq!(roundtrip, fp);
}

// =========================================================================
// INV-B6: `check_dead_exports`
// =========================================================================

#[test]
fn inv_b6_dead_exports_rust_ts_python_and_exclusions() {
    let before = vec![sf(
        "src/core/existing.rs",
        "pub fn legacy_unused_helper() -> usize { 1 }\n",
    )];

    let after_changed = vec![
        // Modified pre-existing file: legacy_unused_helper was ALREADY there; new_orphan_fn is new & unwired; new_wired_fn is wired.
        sf(
            "src/core/existing.rs",
            "pub fn legacy_unused_helper() -> usize { 1 }\n\
             pub fn new_orphan_fn() -> usize { 2 }\n\
             pub struct OrphanStruct;\n\
             pub enum OrphanEnum { A }\n\
             pub trait OrphanTrait {}\n\
             pub const ORPHAN_CONST: usize = 9;\n\
             pub fn new_wired_fn() -> usize { 3 }\n\
             #[cfg(test)]\n\
             mod tests {\n\
                 pub fn test_only_pub_helper() {}\n\
             }\n",
        ),
        // TypeScript: one unwired, one wired
        sf(
            "web/utils/fmt.ts",
            "export function orphanFmt(x: string) { return x; }\n\
             export const ORPHAN_LIMIT = 10;\n\
             export class OrphanFormatter {}\n\
             export function wiredFmt(x: string) { return x.trim(); }\n",
        ),
        // Python: public unwired, public wired, private _helper skipped
        sf(
            "py/analytics.py",
            "def orphan_score(v):\n    return v\n\n\
             class OrphanModel:\n    pass\n\n\
             def wired_score(v):\n    return v * 2\n\n\
             def _private_helper():\n    return 0\n",
        ),
        // Excluded files: test file & main.rs
        sf("tests/helper_test.rs", "pub fn pub_in_test_file() {}\n"),
        sf(
            "src/main.rs",
            "pub fn main_entry_helper() {}\nfn main() {}\n",
        ),
    ];

    let mut all_after = after_changed.clone();
    all_after.push(sf(
        "src/adapters/caller.rs",
        "use crate::core::existing::new_wired_fn;\npub fn run() { let _ = new_wired_fn(); }\n",
    ));
    all_after.push(sf(
        "web/App.tsx",
        "import { wiredFmt } from \"./utils/fmt\";\nexport const out = wiredFmt(\" hi \");\n",
    ));
    all_after.push(sf(
        "py/cli.py",
        "from py.analytics import wired_score\nprint(wired_score(5))\n",
    ));

    let changed = vec![
        "src/core/existing.rs".to_owned(),
        "web/utils/fmt.ts".to_owned(),
        "py/analytics.py".to_owned(),
        "tests/helper_test.rs".to_owned(),
        "src/main.rs".to_owned(),
    ];

    let (findings, new_syms, unwired) =
        check_dead_exports(&before, &after_changed, &changed, &all_after);

    // Every newly added unwired export across Rust, TS, Python must be caught.
    for expected_dead in [
        "new_orphan_fn",
        "OrphanStruct",
        "OrphanEnum",
        "OrphanTrait",
        "ORPHAN_CONST",
        "orphanFmt",
        "ORPHAN_LIMIT",
        "OrphanFormatter",
        "orphan_score",
        "OrphanModel",
    ] {
        assert!(
            unwired.iter().any(|s| s == expected_dead),
            "expected '{expected_dead}' in unwired_new_exports, got {unwired:?}"
        );
        assert!(
            findings
                .iter()
                .any(|f| f.kind == FindingKind::DeadExport && f.message.contains(expected_dead)),
            "expected DeadExport finding for '{expected_dead}', got {findings:?}"
        );
    }

    // Wired new exports must appear in new_pub_symbols and NOT in unwired_new_exports.
    for expected_wired in ["new_wired_fn", "wiredFmt", "wired_score"] {
        assert!(
            new_syms.iter().any(|s| s == expected_wired),
            "expected '{expected_wired}' in new_pub_symbols, got {new_syms:?}"
        );
        assert!(
            !unwired.iter().any(|s| s == expected_wired),
            "wired symbol '{expected_wired}' must NOT be in unwired_new_exports"
        );
    }

    // Pre-existing unused export, private Python helper, #[cfg(test)], test files, and main.rs must NOT false-positive.
    for must_not_flag in [
        "legacy_unused_helper",
        "_private_helper",
        "test_only_pub_helper",
        "pub_in_test_file",
        "main_entry_helper",
    ] {
        assert!(
            !unwired.iter().any(|s| s == must_not_flag),
            "'{must_not_flag}' must NOT be flagged as unwired"
        );
        assert!(
            !findings.iter().any(|f| f.message.contains(must_not_flag)),
            "'{must_not_flag}' must NOT produce a DeadExport finding"
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_B1A5_0006),
        .. ProptestConfig::default()
    })]

    /// INV-B6 (Dead-Export Truth Table & Conservation):
    /// A symbol is flagged iff `!pre_existing && !is_wired`; `unwired_new_exports` is always a
    /// subset of `new_pub_symbols` and `findings.len() == unwired_new_exports.len()`.
    #[test]
    fn inv_b6_proptest_dead_export_truth_table_and_conservation(
        sym in "[a-z][a-z0-9_]{4,14}",
        pre_existing in any::<bool>(),
        is_wired in any::<bool>(),
    ) {
        let def_src = format!("pub fn {sym}() -> usize {{ 7 }}\n");
        let before = if pre_existing {
            vec![sf("src/core/unit.rs", &def_src)]
        } else {
            vec![sf("src/core/unit.rs", "// empty before\n")]
        };
        let after = vec![sf("src/core/unit.rs", &def_src)];
        let mut all_after = after.clone();
        if is_wired {
            all_after.push(sf(
                "src/adapters/consumer.rs",
                &format!("use crate::core::unit::{sym};\npub fn use_it() {{ let _ = {sym}(); }}\n"),
            ));
        }

        let changed = vec!["src/core/unit.rs".to_owned()];
        let (findings, new_syms, unwired) =
            check_dead_exports(&before, &after, &changed, &all_after);

        let expected_flagged = !pre_existing && !is_wired;
        let expected_new = !pre_existing;

        prop_assert_eq!(new_syms.iter().any(|s| s == &sym), expected_new);
        prop_assert_eq!(unwired.iter().any(|s| s == &sym), expected_flagged);
        prop_assert_eq!(findings.len(), unwired.len());
        prop_assert!(findings.iter().all(|f| f.kind == FindingKind::DeadExport));
        for u in &unwired {
            prop_assert!(
                new_syms.contains(u),
                "unwired export '{}' must be a subset of new_pub_symbols",
                u
            );
        }
    }
}

// =========================================================================
// INV-B7: `check_contract_fixtures`
// =========================================================================

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_B1A5_0007),
        .. ProptestConfig::default()
    })]

    /// INV-B7 (Cross-Boundary Contract Fixture Truth Table):
    /// Fails with `FindingKind::MissingContractFixture` IF AND ONLY IF
    /// `(touched_producer || touched_consumer) && !(fixture_exists && referenced_by_consumer_test)`.
    #[test]
    fn inv_b7_proptest_contract_fixture_truth_table(
        contract_name in "[a-z]{3,8}",
        fixture_stem in "[a-z][a-z0-9_]{2,10}",
        touched_producer in any::<bool>(),
        touched_consumer in any::<bool>(),
        fixture_exists in any::<bool>(),
        referenced_by_consumer_test in any::<bool>(),
    ) {
        let config = BoundaryConfig {
            layers: vec![
                LayerSpec {
                    name: "backend".to_owned(),
                    paths: vec!["src/backend/**".to_owned()],
                    pure: false,
                },
                LayerSpec {
                    name: "frontend".to_owned(),
                    paths: vec!["web/frontend/**".to_owned()],
                    pure: false,
                },
                LayerSpec {
                    name: "docs".to_owned(),
                    paths: vec!["docs/**".to_owned()],
                    pure: false,
                },
            ],
            ..BoundaryConfig::default()
        };

        let fixture_path = format!("fixtures/{fixture_stem}.json");
        let contracts = vec![ContractSpec {
            name: contract_name,
            producer_layer: "backend".to_owned(),
            consumer_layer: "frontend".to_owned(),
            shared_fixture: fixture_path.clone(),
        }];

        let mut changed = vec!["docs/readme.md".to_owned()];
        if touched_producer {
            changed.push("src/backend/api.rs".to_owned());
        }
        if touched_consumer {
            changed.push("web/frontend/client.ts".to_owned());
        }

        let mut all_files = vec![
            sf("src/backend/api.rs", "pub fn serve() {}\n"),
            sf("web/frontend/client.ts", "export function fetchApi() {}\n"),
        ];
        if fixture_exists {
            all_files.push(sf(&fixture_path, r#"{"version":1}"#));
        }
        if referenced_by_consumer_test {
            all_files.push(sf(
                "web/frontend/client.test.ts",
                &format!("import fixture from \"../../{fixture_path}\";\nexpect(fixture.version).toBe(1);\n"),
            ));
        } else {
            all_files.push(sf(
                "web/frontend/client.test.ts",
                "test('smoke', () => expect(1).toBe(1));\n",
            ));
        }

        let findings = check_contract_fixtures(&contracts, &config, &changed, &all_files);
        let has_missing = findings
            .iter()
            .any(|f| f.kind == FindingKind::MissingContractFixture);

        let should_fail =
            (touched_producer || touched_consumer) && !(fixture_exists && referenced_by_consumer_test);
        prop_assert_eq!(
            has_missing,
            should_fail,
            "touched_producer={}, touched_consumer={}, fixture_exists={}, referenced_by_consumer_test={}, findings={:?}",
            touched_producer,
            touched_consumer,
            fixture_exists,
            referenced_by_consumer_test,
            findings
        );
    }
}

#[test]
fn inv_b7_fixture_referenced_only_by_non_test_producer_still_fails() {
    let config = BoundaryConfig {
        layers: vec![
            LayerSpec {
                name: "backend".to_owned(),
                paths: vec!["src/backend/**".to_owned()],
                pure: false,
            },
            LayerSpec {
                name: "frontend".to_owned(),
                paths: vec!["web/frontend/**".to_owned()],
                pure: false,
            },
        ],
        ..BoundaryConfig::default()
    };
    let contracts = vec![ContractSpec {
        name: "events".to_owned(),
        producer_layer: "backend".to_owned(),
        consumer_layer: "frontend".to_owned(),
        shared_fixture: "fixtures/events_contract.json".to_owned(),
    }];
    let all_files = vec![
        sf(
            "src/backend/emit.rs",
            "// mentions fixtures/events_contract.json in prod code only\npub fn emit() {}\n",
        ),
        sf("fixtures/events_contract.json", r#"{"event":"ping"}"#),
        sf("web/frontend/app.ts", "export const ok = true;\n"),
    ];
    let changed = vec!["src/backend/emit.rs".to_owned()];

    let findings = check_contract_fixtures(&contracts, &config, &changed, &all_files);
    assert!(
        findings
            .iter()
            .any(|f| f.kind == FindingKind::MissingContractFixture),
        "fixture present on disk without a consumer/integration test reference must fail, got {findings:?}"
    );
}

// =========================================================================
// INV-B8: Verifier Role Aliases (`RoleId::Reviewer`/`Qa`), `ModelsConfig::resolve`, `PacksLoader`, Advisor `impact_scan`
// =========================================================================

#[test]
fn inv_b8_seam_reviewer_role_parsing_serialization_and_pdd_separation() {
    assert_eq!(RoleId::Reviewer.as_str(), "reviewer");
    assert_eq!(RoleId::parse("reviewer"), Some(RoleId::Reviewer));
    assert_eq!(RoleId::parse("seam-reviewer"), Some(RoleId::Reviewer));
    assert_eq!(RoleId::parse("seam_reviewer"), Some(RoleId::Reviewer));
    assert_eq!(RoleId::parse("seam"), Some(RoleId::Reviewer));
    assert_eq!(RoleId::parse("SEAM-REVIEWER"), Some(RoleId::Reviewer));
    assert_eq!(RoleId::parse("spec-challenger"), Some(RoleId::Reviewer));

    assert_eq!(RoleId::Qa.as_str(), "qa");
    assert_eq!(RoleId::parse("qa"), Some(RoleId::Qa));
    assert_eq!(RoleId::parse("tester"), Some(RoleId::Qa));
    assert_eq!(RoleId::parse("challenger"), Some(RoleId::Qa));

    let json = serde_json::to_string(&RoleId::Reviewer).expect("serialize RoleId");
    assert_eq!(json, "\"reviewer\"");
    let back: RoleId = serde_json::from_str(&json).expect("deserialize RoleId");
    assert_eq!(back, RoleId::Reviewer);
    let legacy_seam: RoleId =
        serde_json::from_str("\"seam-reviewer\"").expect("deserialize legacy seam-reviewer");
    assert_eq!(legacy_seam, RoleId::Reviewer);
    let legacy_spec_challenger: RoleId =
        serde_json::from_str("\"spec-challenger\"").expect("deserialize legacy spec-challenger");
    assert_eq!(legacy_spec_challenger, RoleId::Reviewer);
    let legacy_tester: RoleId =
        serde_json::from_str("\"tester\"").expect("deserialize legacy tester");
    assert_eq!(legacy_tester, RoleId::Qa);
    let legacy_challenger: RoleId =
        serde_json::from_str("\"challenger\"").expect("deserialize legacy challenger");
    assert_eq!(legacy_challenger, RoleId::Qa);

    // PDD strict separation of duties: Builder != Reviewer and Builder != Qa
    let worker = MemberName::parse_worker("worker-a").expect("worker");
    assert!(
        validate_role_separation(&worker, &[RoleId::Builder], RoleId::Reviewer).is_err(),
        "Builder must not also act as Reviewer"
    );
    assert!(
        validate_role_separation(&worker, &[RoleId::Reviewer], RoleId::Builder).is_err(),
        "Reviewer must not also act as Builder"
    );
    assert!(
        validate_role_separation(&worker, &[RoleId::Builder], RoleId::Qa).is_err(),
        "Builder must not also act as Qa"
    );
    assert!(
        validate_role_separation(&worker, &[RoleId::Qa], RoleId::Builder).is_err(),
        "Qa must not also act as Builder"
    );
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 96,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_B1A5_0008),
        .. ProptestConfig::default()
    })]

    /// INV-B8 (Model Routing Precedence for Verifier Roles):
    /// `ModelsConfig::resolve(RoleId::Qa)` follows strict precedence:
    /// `roles["qa"] -> roles["reviewer"] -> defaults`.
    #[test]
    fn inv_b8_proptest_models_config_routes_seam_reviewer_to_reviewer_tier(
        default_model in "[a-z]{3,8}",
        reviewer_model in "[a-z]{3,8}",
        qa_model in "[a-z]{3,8}",
        has_reviewer in any::<bool>(),
        has_qa in any::<bool>(),
    ) {
        prop_assume!(default_model != reviewer_model);
        prop_assume!(default_model != qa_model);
        prop_assume!(reviewer_model != qa_model);

        let mk = |m: &str| RoleModelTarget {
            driver: "claude".to_owned(),
            provider: "claude".to_owned(),
            model: m.to_owned(),
            command: Vec::new(),
            reasoning_effort: None, billing: None, fallbacks: Vec::new(),
};
        let mut roles = BTreeMap::new();
        if has_reviewer {
            roles.insert("reviewer".to_owned(), mk(&reviewer_model));
        }
        if has_qa {
            roles.insert("qa".to_owned(), mk(&qa_model));
        }

        let cfg = ModelsConfig {
            defaults: mk(&default_model),
            roles,
            failover: FailoverConfig::default(),
            tools: std::collections::BTreeMap::new(),
            council: swarm_runner::core::council::CouncilConfig::default(),
        };

        let resolved = cfg.resolve(RoleId::Qa);
        let expected = if has_qa {
            qa_model
        } else if has_reviewer {
            reviewer_model
        } else {
            default_model
        };
        prop_assert_eq!(resolved.model, expected);
    }
}

#[test]
fn inv_b8_default_models_config_routes_seam_reviewer_to_reviewer() {
    let cfg = ModelsConfig::default();
    assert_eq!(
        cfg.resolve(RoleId::Qa),
        cfg.resolve(RoleId::Reviewer),
        "default ModelsConfig must route Qa to the Reviewer tier"
    );
}

#[test]
fn inv_b8_packs_loader_loads_embedded_seam_reviewer_persona() {
    let tmp = TempDir::new().expect("tempdir");
    let target = tmp.path().join("repo");
    fs::create_dir_all(&target).expect("mkdir target");

    // Force Tier 3 embedded fallback by pointing packs_root to a nonexistent directory.
    let loader = PacksLoader::new(tmp.path().join("missing-packs-dir"));
    for role in [RoleId::Reviewer, RoleId::Qa] {
        let persona = loader.load_role_persona(&target, role);
        assert!(
            !persona.trim().is_empty(),
            "embedded {} persona must be non-empty",
            role.as_str()
        );
        assert!(
            !persona.contains("Act autonomously with full workspace tools"),
            "{} must resolve an embedded persona, not the generic fallback",
            role.as_str()
        );
    }
}

#[test]
fn inv_b8_advisor_mcp_tools_includes_impact_scan() {
    assert!(
        is_read_only_acp_tool_allowed(Some("other"), Some("impact_scan")),
        "Advisor read-only tool allowlist must allow `impact_scan`"
    );
    assert!(
        is_read_only_acp_tool_allowed(Some("other"), Some("mcp__swarm-advisor__impact_scan")),
        "Advisor read-only tool allowlist must allow MCP-prefixed `impact_scan`"
    );
    assert!(
        is_read_only_acp_tool_allowed(None, Some("impact_scan")),
        "Advisor read-only tool allowlist must allow `impact_scan` with kind=None"
    );
    // Fail-closed sanity check: mutating tools remain denied.
    assert!(!is_read_only_acp_tool_allowed(
        Some("edit"),
        Some("src/core/impact.rs")
    ));
    assert!(!is_read_only_acp_tool_allowed(
        Some("other"),
        Some("write_file")
    ));
}

// =========================================================================
// Adapter / Reachability Invariants (Store Persistence, `run_check_suite`, Advisor MCP)
// =========================================================================

fn git_run(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

#[test]
fn inv_b2_store_persists_owned_paths_and_migrates_legacy_db() {
    // 1. Fresh in-memory store persists owned_paths across insert -> list_members / get_member.
    let store = BoardStore::open_in_memory().expect("open in-memory store");
    let fenced = MemberRecord {
        name: MemberName::parse_worker("builder-fenced").expect("worker name"),
        role: RoleId::Builder,
        parent: Some(MemberName::coordinator()),
        model: "neon".to_owned(),
        workspace_mode: WorkspaceMode::Share,
        workspace_path: "/tmp/wt-fenced".to_owned(),
        channels: vec![ChannelName::main()],
        state: MemberState::Waiting,
        wake_mode: WakeMode::Mentions,
        wait_since: Seq::ZERO,
        last_read_seq: Seq::ZERO,
        last_post_seq: Seq::ZERO,
        last_error: None,
        owned_paths: vec![
            "src/core/**".to_owned(),
            "src/adapters/impact.rs".to_owned(),
        ],
    };
    let _token = store.insert_member(&fenced).expect("insert fenced member");

    let listed = store.list_members().expect("list members");
    let loaded = listed
        .iter()
        .find(|m| m.name == fenced.name)
        .expect("fenced member must appear in list_members");
    assert_eq!(
        loaded.owned_paths, fenced.owned_paths,
        "BoardStore::list_members must preserve owned_paths"
    );

    let fetched = store
        .get_member(&fenced.name)
        .expect("get_member")
        .expect("member present");
    assert_eq!(
        fetched.owned_paths, fenced.owned_paths,
        "BoardStore::get_member must preserve owned_paths"
    );

    // 2. Legacy SQLite DB lacking `owned_paths_json` opens and migrates cleanly without data loss.
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("legacy_run.db");
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open raw sqlite");
        conn.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE channels (
                 name TEXT PRIMARY KEY,
                 topic TEXT NOT NULL,
                 creator TEXT NOT NULL,
                 archived INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE messages (
                 seq INTEGER PRIMARY KEY AUTOINCREMENT,
                 timestamp_utc TEXT NOT NULL,
                 channel TEXT NOT NULL,
                 sender TEXT NOT NULL,
                 text TEXT NOT NULL,
                 signals_json TEXT NOT NULL
             );
             CREATE TABLE members (
                 name TEXT PRIMARY KEY,
                 role TEXT NOT NULL,
                 parent TEXT,
                 model TEXT NOT NULL,
                 workspace_mode TEXT NOT NULL,
                 workspace_path TEXT NOT NULL,
                 channels_json TEXT NOT NULL,
                 state TEXT NOT NULL,
                 wake_mode TEXT NOT NULL,
                 wait_since INTEGER NOT NULL DEFAULT 0,
                 last_read_seq INTEGER NOT NULL DEFAULT 0,
                 last_post_seq INTEGER NOT NULL DEFAULT 0,
                 last_error TEXT,
                 auth_token TEXT NOT NULL UNIQUE
             );
             CREATE TABLE pdd_specs (spec_id TEXT PRIMARY KEY, spec_json TEXT NOT NULL);
             INSERT INTO members (
                 name, role, parent, model, workspace_mode, workspace_path,
                 channels_json, state, wake_mode, wait_since, last_read_seq,
                 last_post_seq, last_error, auth_token
             ) VALUES (
                 'legacy-worker', '\"builder\"', 'coordinator', 'neon', '\"inherit\"',
                 '/tmp/legacy', '[\"main\"]', '\"waiting\"', '\"mentions\"',
                 0, 0, 0, NULL, 'legacy-token-1'
             );",
        )
        .expect("seed legacy schema");
    }

    let migrated = BoardStore::open(&db_path).expect("BoardStore::open must migrate legacy DB");
    let members = migrated.list_members().expect("list legacy members");
    let legacy = members
        .iter()
        .find(|m| m.name.as_str() == "legacy-worker")
        .expect("legacy member must survive migration");
    assert!(
        legacy.owned_paths.is_empty(),
        "migrated legacy member without owned_paths must default to empty"
    );

    // Inserting a new fenced member into the migrated DB must also persist owned_paths.
    let new_fenced = MemberRecord {
        name: MemberName::parse_worker("post-migration").expect("worker"),
        owned_paths: vec!["src/cli/**".to_owned()],
        ..fenced
    };
    let _tok = migrated
        .insert_member(&new_fenced)
        .expect("insert into migrated db");
    let reloaded = migrated
        .get_member(&new_fenced.name)
        .expect("get migrated member")
        .expect("present");
    assert_eq!(reloaded.owned_paths, vec!["src/cli/**".to_owned()]);
}

#[test]
fn inv_b3_b4_run_check_suite_wires_non_diff_checks() {
    let tmp = TempDir::new().expect("tempdir");
    fs::create_dir_all(tmp.path().join("src/core")).expect("mkdir core");

    // 2-file intra-layer cycle + impure Cargo.toml dependency in pure core layer.
    fs::write(
        tmp.path().join("src/core/alpha.rs"),
        "use crate::core::beta::b;\npub fn a() { b(); }\n",
    )
    .expect("write alpha");
    fs::write(
        tmp.path().join("src/core/beta.rs"),
        "use crate::core::alpha::a;\npub fn b() { a(); }\n",
    )
    .expect("write beta");
    fs::write(
        tmp.path().join("src/core/Cargo.toml"),
        "[package]\nname = \"core\"\nversion = \"0.1.0\"\n\n[dependencies]\ntokio = \"1\"\n",
    )
    .expect("write Cargo.toml");

    let mut forbidden_manifest_deps = BTreeMap::new();
    forbidden_manifest_deps.insert("core".to_owned(), vec!["tokio".to_owned()]);
    let config = ProjectConfig {
        boundaries: BoundaryConfig {
            layers: vec![LayerSpec {
                name: "core".to_owned(),
                paths: vec!["src/core/**".to_owned()],
                pure: true,
            }],
            forbidden_manifest_deps,
            ..BoundaryConfig::default()
        },
        ..ProjectConfig::default()
    };
    let packs = PacksLoader::new(tmp.path().join("missing-packs"));

    let report = run_check_suite(tmp.path(), &config, &packs, None, &[], false);
    assert_eq!(
        report.status,
        CheckStatus::CodeFailure,
        "run_check_suite must fail on ModuleCycle + ImpureManifestDep, got {report:?}"
    );
    assert!(
        report
            .static_findings
            .iter()
            .any(|f| f.kind == FindingKind::ModuleCycle),
        "run_check_suite must wire check_intra_layer_modules (ModuleCycle), got {:?}",
        report.static_findings
    );
    assert!(
        report
            .static_findings
            .iter()
            .any(|f| f.kind == FindingKind::ImpureManifestDep),
        "run_check_suite must wire check_manifest_purity (ImpureManifestDep), got {:?}",
        report.static_findings
    );

    // Fixing both defects must return Pass with 0 static findings.
    fs::write(tmp.path().join("src/core/beta.rs"), "pub fn b() {}\n").expect("fix beta");
    fs::write(
        tmp.path().join("src/core/Cargo.toml"),
        "[package]\nname = \"core\"\nversion = \"0.1.0\"\n\n[dependencies]\nserde = \"1\"\n",
    )
    .expect("fix Cargo.toml");

    let clean = run_check_suite(tmp.path(), &config, &packs, None, &[], false);
    assert_eq!(
        clean.status,
        CheckStatus::Pass,
        "clean repo must pass run_check_suite, got {clean:?}"
    );
    assert!(
        clean.static_findings.is_empty(),
        "clean repo must have 0 static findings, got {:?}",
        clean.static_findings
    );
}

#[test]
fn inv_b5_b6_b7_run_check_suite_wires_diff_scoped_checks_with_base_sha() {
    let tmp = TempDir::new().expect("tempdir");
    git_run(tmp.path(), &["init", "-q"]);
    git_run(tmp.path(), &["config", "user.email", "pdd@test.local"]);
    git_run(tmp.path(), &["config", "user.name", "PDD Test"]);

    fs::create_dir_all(tmp.path().join("src/core")).expect("mkdir core");
    fs::create_dir_all(tmp.path().join("src/adapters")).expect("mkdir adapters");

    // Base commit: already-oversized `big.rs` (25 lines > max 20) + pre-existing unused export.
    fs::write(tmp.path().join("src/core/big.rs"), lines_of(25)).expect("write base big.rs");
    fs::write(
        tmp.path().join("src/core/mod_a.rs"),
        "pub fn old_unused() -> usize { 1 }\n",
    )
    .expect("write base mod_a.rs");
    fs::write(
        tmp.path().join("src/adapters/use_it.rs"),
        "pub fn noop() {}\n",
    )
    .expect("write base adapter");

    git_run(tmp.path(), &["add", "."]);
    git_run(tmp.path(), &["commit", "-q", "-m", "base"]);
    let base_sha = git_run(tmp.path(), &["rev-parse", "HEAD"]);

    // Diff past base_sha:
    // 1. Grow oversized `src/core/big.rs` from 25 -> 30 lines (advisory growth, no finding).
    // 2. Add new unreferenced `pub fn brand_new_unreferenced_fn` (DeadExport; old_unused ignored).
    // 3. 2 changed files > max_files_per_worker=1 (BlastRadiusExceeded).
    // 4. Touching `core` producer layer with missing shared fixture (MissingContractFixture).
    fs::write(tmp.path().join("src/core/big.rs"), lines_of(30)).expect("grow big.rs");
    fs::write(
        tmp.path().join("src/core/mod_a.rs"),
        "pub fn old_unused() -> usize { 1 }\npub fn brand_new_unreferenced_fn() -> usize { 42 }\n",
    )
    .expect("grow mod_a.rs");
    git_run(tmp.path(), &["add", "."]);
    git_run(tmp.path(), &["commit", "-q", "-m", "change"]);

    let config = ProjectConfig {
        boundaries: standard_boundaries(),
        blast_radius: BlastRadiusConfig {
            max_file_lines: Some(20),
            max_files_per_worker: Some(1),
        },
        contracts: vec![ContractSpec {
            name: "core-adapters-wire".to_owned(),
            producer_layer: "core".to_owned(),
            consumer_layer: "adapters".to_owned(),
            shared_fixture: "fixtures/core_adapters.json".to_owned(),
        }],
        ..ProjectConfig::default()
    };
    let packs = PacksLoader::new(tmp.path().join("missing-packs"));

    let report = run_check_suite(tmp.path(), &config, &packs, Some(&base_sha), &[], false);
    assert_eq!(
        report.status,
        CheckStatus::CodeFailure,
        "diff-scoped violations must yield CodeFailure, got {report:?}"
    );
    assert_eq!(
        report.blast_radius.oversized_files_grown,
        vec![OversizedFileGrowth {
            path: "src/core/big.rs".to_owned(),
            before_lines: 25,
            after_lines: 30,
            max_file_lines: 20,
        }],
        "run_check_suite must report the oversized growth as advisory"
    );
    assert!(
        report
            .static_findings
            .iter()
            .any(|f| f.kind == FindingKind::DeadExport
                && f.message.contains("brand_new_unreferenced_fn")),
        "run_check_suite must wire DeadExport against base_sha, got {:?}",
        report.static_findings
    );
    assert!(
        !report
            .static_findings
            .iter()
            .any(|f| f.kind == FindingKind::DeadExport && f.message.contains("old_unused")),
        "pre-existing unused export in base_sha must not false-positive in run_check_suite"
    );
    assert!(
        report
            .static_findings
            .iter()
            .any(|f| f.kind == FindingKind::BlastRadiusExceeded),
        "run_check_suite must wire BlastRadiusExceeded against base_sha, got {:?}",
        report.static_findings
    );
    assert!(
        report
            .static_findings
            .iter()
            .any(|f| f.kind == FindingKind::MissingContractFixture),
        "run_check_suite must wire MissingContractFixture against base_sha, got {:?}",
        report.static_findings
    );
}

#[test]
fn run_check_suite_passes_when_a_diff_grows_an_oversized_file() {
    let tmp = TempDir::new().expect("tempdir");
    git_run(tmp.path(), &["init", "-q"]);
    git_run(tmp.path(), &["config", "user.email", "pdd@test.local"]);
    git_run(tmp.path(), &["config", "user.name", "PDD Test"]);
    fs::create_dir_all(tmp.path().join("src")).expect("mkdir src");
    let comments = |n: usize| "// line\n".repeat(n);
    fs::write(tmp.path().join("src/big.rs"), comments(25)).expect("write base big.rs");
    git_run(tmp.path(), &["add", "."]);
    git_run(tmp.path(), &["commit", "-q", "-m", "base"]);
    let base_sha = git_run(tmp.path(), &["rev-parse", "HEAD"]);
    fs::write(tmp.path().join("src/big.rs"), comments(40)).expect("grow big.rs");
    git_run(tmp.path(), &["commit", "-q", "-am", "grow"]);

    let config = ProjectConfig {
        blast_radius: BlastRadiusConfig {
            max_file_lines: Some(20),
            max_files_per_worker: None,
        },
        ..ProjectConfig::default()
    };
    let packs = PacksLoader::new(tmp.path().join("missing-packs"));
    let report = run_check_suite(tmp.path(), &config, &packs, Some(&base_sha), &[], false);
    assert_eq!(report.status, CheckStatus::Pass, "{report:?}");
    assert_eq!(report.blast_radius.oversized_files_grown.len(), 1);
}

#[test]
fn inv_b8_advisor_mcp_registers_impact_scan_tool() {
    let defs = advisor_tool_definitions();
    let tools = defs
        .as_array()
        .expect("advisor_tool_definitions must return a JSON array");
    let impact_tool = tools
        .iter()
        .find(|t| t.get("name").and_then(serde_json::Value::as_str) == Some("impact_scan"))
        .expect("advisor_tool_definitions must register an `impact_scan` MCP tool");
    let props = impact_tool
        .get("inputSchema")
        .and_then(|s| s.get("properties"))
        .and_then(serde_json::Value::as_object)
        .expect("impact_scan tool must declare inputSchema.properties");
    assert!(
        props.contains_key("targets"),
        "impact_scan tool schema must accept `targets`, got {props:?}"
    );
}
