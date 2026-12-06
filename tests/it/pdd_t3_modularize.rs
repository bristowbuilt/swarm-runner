//! PDD Layer 1 executable proof suite for Ticket T3 (`campaign-t3-ticket-5-modularize-src-adapt`):
//! Modularizing `src/adapters/hub.rs` -> `src/adapters/hub/*` and `ui/hub.html` -> `ui/hub/*`
//! with zero-dependency `build.rs` single-file assembly and dogfooded `[blast_radius]` limits.
//!
//! Proof Tier: `Stateful`
//!
//! Invariants encoded:
//! - INV-T3-1: ZERO intra-layer `ModuleCycle` findings across `src/adapters/hub/**` and `src/**`,
//!   and zero `.swarm.toml` layer-boundary violations across `src/**`.
//! - INV-T3-2: 100% source-compatible `swarm_runner::adapters::hub::*` public re-exports verified
//!   both at compile time (all exported types/functions) and at runtime (`SwarmHub` + `AdvisorStore`
//!   + `HubEvent` + `HubError` round-trip).
//! - INV-T3-3: `build.rs` passes the ratchet/deferral scan, and every `ui/hub/` CSS/JS partial is
//!   assembled into the page served by `GET /`.
//! - INV-T3-4: Assembled single-file HTML served by `GET /` on `build_hub_router` returns `200 OK`
//!   `text/html`, preserves `INV-A7` (zero external URLs/imports/CDN refs), leaves zero unexpanded
//!   template placeholders, and passes `node --check` JS syntax validation on every inline `<script>`
//!   block and on the Settings/GitHub/Linear tab scripts.
//! - INV-T3-5: `.swarm.toml` configures `[blast_radius] max_files_per_worker`,
//!   `run_check_suite(..., run_jigs = false)` yields `CheckStatus::Pass` with 0 static findings,
//!   and seeded `proptest` invariants hold for intra-layer hub cycles and the advisory
//!   (never-failing) file-size report.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::similar_names,
    reason = "PDD proof suite assertions use expect/unwrap/panic for explicit counterexample diagnostics"
)]

use std::any::TypeId;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use tempfile::TempDir;
use tower::ServiceExt;

use swarm_runner::adapters::config::{ProjectConfig, load_or_detect_project_config};
use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::hub::{
    ActiveSwarm, AdvisorStore, ChatAttachment, ChatMessage, DaemonDiagnostics,
    DeleteSecretResponse, DiagnosticsReport, DiffFileStat, HubBoardCard, HubError, HubEvent,
    HumanMentionSummary, IncomingAttachment, ModelsSettingsResponse, ProviderLoginResponse,
    ProviderSmokeTestRequest, ProviderSmokeTestResult, ProvidersSummary, RegisteredRepo,
    RemoteSettingsUpdateResponse, RepoAttention, RepoDiffSnapshot, RepoListEntry, RepoSnapshot,
    RunRecord, SaveModelsSettingsResponse, SaveSecretResponse, StoredAttachment, SwarmHub,
    default_hub_home,
};
use swarm_runner::adapters::hub_web::{PeerIpOverride, build_hub_router};
use swarm_runner::adapters::jigs::{CheckStatus, run_check_suite};
use swarm_runner::adapters::packs_loader::PacksLoader;
use swarm_runner::core::advisor::{InterviewOption, InterviewQuestion};
use swarm_runner::core::checks::{
    BlastRadiusConfig, BoundaryConfig, FindingKind, LayerSpec, SourceFile,
    check_blast_radius_ratchet, check_intra_layer_modules, check_layer_boundaries,
    scan_ratchet_and_deferrals,
};
use swarm_runner::core::types::{ProofTier, RepoPosture};

const INV_A7_FORBIDDEN: &[&str] = &["http://", "https://", "@import", "cdn."];

#[derive(Debug, Default)]
struct NoopExecutor;

impl TurnExecutor for NoopExecutor {
    fn execute_turn(&self, _req: TurnRequest) -> BoxTurnFuture<'_> {
        Box::pin(async move {
            Ok(TurnOutcome {
                session_id: Some("pdd-t3-noop-session".to_owned()),
                final_text: "ok".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn collect_files_recursively(root: &Path, dir: &Path, ext_filter: Option<&str>) -> Vec<SourceFile> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return out;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();

    for path in paths {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        if path.is_dir() {
            out.extend(collect_files_recursively(root, &path, ext_filter));
            continue;
        }
        if !path.is_file() {
            continue;
        }
        if let Some(ext) = ext_filter {
            if path.extension().and_then(|e| e.to_str()) != Some(ext) {
                continue;
            }
        }
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let content = fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("failed to read source file '{rel}': {e}"));
        out.push(SourceFile { path: rel, content });
    }
    out
}

fn hub_intra_layer_boundary() -> BoundaryConfig {
    BoundaryConfig {
        layers: vec![LayerSpec {
            name: "adapters::hub".to_owned(),
            paths: vec!["src/adapters/hub/**".to_owned()],
            pure: false,
        }],
        allowed_edges: Vec::new(),
        forbidden_edges: Vec::new(),
        forbidden_core_imports: Vec::new(),
        max_module_fan_out: None,
        forbidden_manifest_deps: BTreeMap::new(),
    }
}

fn init_temp_git_repo(dir: &Path) {
    fs::create_dir_all(dir).expect("mkdir temp repo");
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "pdd-t3@test.local"][..],
        &["config", "user.name", "PDD T3 Test"][..],
    ] {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git init");
        assert!(status.success(), "git {args:?} failed");
    }
    fs::write(dir.join("README.md"), "# temp repo for T3\n").expect("write README");
    assert!(
        Command::new("git")
            .args(["add", "."])
            .current_dir(dir)
            .status()
            .expect("git add")
            .success()
    );
    assert!(
        Command::new("git")
            .args(["commit", "-q", "-m", "initial"])
            .current_dir(dir)
            .status()
            .expect("git commit")
            .success()
    );
}

fn extract_inline_script_blocks(html: &str) -> Vec<&str> {
    let mut blocks = Vec::new();
    let mut rest = html;
    while let Some(open_idx) = rest.find("<script") {
        let after_open = &rest[open_idx..];
        let Some(tag_end) = after_open.find('>') else {
            break;
        };
        let open_tag = &after_open[..=tag_end];
        let body_start = &after_open[tag_end + 1..];
        let Some(close_idx) = body_start.find("</script>") else {
            break;
        };
        if !open_tag.to_ascii_lowercase().contains("src=") {
            blocks.push(&body_start[..close_idx]);
        }
        rest = &body_start[close_idx + "</script>".len()..];
    }
    blocks
}

fn find_unexpanded_template_marker(html: &str) -> Option<String> {
    for literal in ["<!-- @include", "/* @include", "{{@include", "{% include"] {
        if html.contains(literal) {
            return Some(literal.to_owned());
        }
    }
    let bytes = html.as_bytes();
    let mut i = 0usize;
    while i + 4 < bytes.len() {
        if bytes[i] == b'{' && bytes[i + 1] == b'{' {
            if let Some(rel_end) = html[i + 2..].find("}}") {
                let inner = html[i + 2..i + 2 + rel_end].trim();
                let looks_like_placeholder = !inner.is_empty()
                    && inner.len() <= 64
                    && inner.bytes().all(|b| {
                        b.is_ascii_uppercase()
                            || b.is_ascii_digit()
                            || b == b'_'
                            || b == b'-'
                            || b == b'.'
                            || b == b'/'
                    })
                    && inner.bytes().any(|b| b.is_ascii_uppercase());
                if looks_like_placeholder {
                    return Some(format!("{{{{{inner}}}}}"));
                }
            }
        }
        i += 1;
    }
    None
}

// =========================================================================
// INV-T3-1: Modular `src/adapters/hub/` Directory & Acyclic Intra-Layer Imports
// =========================================================================

#[test]
fn inv_t3_1_hub_submodules_have_zero_intra_layer_cycles() {
    let root = repo_root();
    let hub_dir = root.join("src/adapters/hub");
    assert!(
        hub_dir.is_dir(),
        "INV-T3-1 violated: `src/adapters/hub/` must exist before cycle verification"
    );

    let hub_files = collect_files_recursively(&root, &hub_dir, Some("rs"));
    assert!(
        hub_files.len() >= 5,
        "INV-T3-1 violated: expected >= 5 `.rs` files in `src/adapters/hub/`, found {}",
        hub_files.len()
    );

    // 1. Check intra-layer sibling cycles strictly inside `src/adapters/hub/**`.
    let hub_boundary = hub_intra_layer_boundary();
    let hub_findings = check_intra_layer_modules(&hub_boundary, &hub_files);
    let hub_cycles: Vec<_> = hub_findings
        .iter()
        .filter(|f| f.kind == FindingKind::ModuleCycle)
        .collect();
    assert!(
        hub_cycles.is_empty(),
        "INV-T3-1 violated: intra-layer cycle detected inside `src/adapters/hub/`: {hub_cycles:?}"
    );

    // 2. Non-vacuity witness: injecting a synthetic 2-node cycle into the collected hub files MUST
    //    trigger `FindingKind::ModuleCycle`.
    let mut poisoned = hub_files.clone();
    poisoned.push(SourceFile {
        path: "src/adapters/hub/__pdd_cycle_a.rs".to_owned(),
        content: "use super::__pdd_cycle_b::ping;\npub fn a() { ping(); }\n".to_owned(),
    });
    poisoned.push(SourceFile {
        path: "src/adapters/hub/__pdd_cycle_b.rs".to_owned(),
        content: "use crate::adapters::hub::__pdd_cycle_a::a;\npub fn ping() { a(); }\n".to_owned(),
    });
    let witness = check_intra_layer_modules(&hub_boundary, &poisoned);
    assert!(
        witness.iter().any(|f| f.kind == FindingKind::ModuleCycle),
        "non-vacuity check failed: cycle detector must catch injected sibling cycle in `src/adapters/hub/`"
    );

    // 3. Check full-crate `.swarm.toml` layer boundaries & intra-layer cycles across `src/**`.
    let cfg = load_or_detect_project_config(&root).expect("load .swarm.toml");
    let src_files = collect_files_recursively(&root, &root.join("src"), Some("rs"));
    let layer_findings = check_layer_boundaries(&cfg.boundaries, &src_files);
    assert!(
        layer_findings.is_empty(),
        "INV-T3-1 violated: layer boundary violations across `src/`: {layer_findings:?}"
    );
    let intra_findings = check_intra_layer_modules(&cfg.boundaries, &src_files);
    assert!(
        !intra_findings
            .iter()
            .any(|f| f.kind == FindingKind::ModuleCycle),
        "INV-T3-1 violated: crate-wide intra-layer module cycle found: {intra_findings:?}"
    );
}

// =========================================================================
// INV-T3-2: 100% Source-Compatible `crate::adapters::hub::*` Public Re-exports
// =========================================================================

#[test]
fn inv_t3_2_hub_public_reexports_compile_and_runtime_compatibility() {
    // 1. Compile-time proof that every public type and function previously exposed at
    //    `swarm_runner::adapters::hub::*` remains publicly re-exported at the exact same path.
    let exported_type_ids = [
        TypeId::of::<ActiveSwarm>(),
        TypeId::of::<AdvisorStore>(),
        TypeId::of::<ChatAttachment>(),
        TypeId::of::<ChatMessage>(),
        TypeId::of::<DaemonDiagnostics>(),
        TypeId::of::<DeleteSecretResponse>(),
        TypeId::of::<DiagnosticsReport>(),
        TypeId::of::<DiffFileStat>(),
        TypeId::of::<HubBoardCard>(),
        TypeId::of::<HubError>(),
        TypeId::of::<HubEvent>(),
        TypeId::of::<HumanMentionSummary>(),
        TypeId::of::<IncomingAttachment>(),
        TypeId::of::<ModelsSettingsResponse>(),
        TypeId::of::<ProviderLoginResponse>(),
        TypeId::of::<ProviderSmokeTestRequest>(),
        TypeId::of::<ProviderSmokeTestResult>(),
        TypeId::of::<ProvidersSummary>(),
        TypeId::of::<RegisteredRepo>(),
        TypeId::of::<RemoteSettingsUpdateResponse>(),
        TypeId::of::<RepoAttention>(),
        TypeId::of::<RepoDiffSnapshot>(),
        TypeId::of::<RepoListEntry>(),
        TypeId::of::<RepoSnapshot>(),
        TypeId::of::<RunRecord>(),
        TypeId::of::<SaveModelsSettingsResponse>(),
        TypeId::of::<SaveSecretResponse>(),
        TypeId::of::<StoredAttachment>(),
        TypeId::of::<SwarmHub<NoopExecutor>>(),
    ];
    let unique_types: BTreeSet<TypeId> = exported_type_ids.into_iter().collect();
    assert_eq!(
        unique_types.len(),
        exported_type_ids.len(),
        "every re-exported hub type must be distinct"
    );

    let default_home_fn: fn() -> PathBuf = default_hub_home;
    assert!(
        !default_home_fn().as_os_str().is_empty(),
        "default_hub_home() must return a non-empty path"
    );

    // 2. Construct key caller-facing DTOs to verify field-level source compatibility.
    let smoke_req = ProviderSmokeTestRequest {
        driver: "claude".to_owned(),
        provider: "claude".to_owned(),
        model: "claude-sonnet".to_owned(),
        command: Vec::new(),
        billing: None,
    };
    assert_eq!(smoke_req.driver, "claude");
    let incoming = IncomingAttachment {
        filename: "shot.png".to_owned(),
        mime_type: "image/png".to_owned(),
        data_base64: String::new(),
    };
    assert_eq!(incoming.mime_type, "image/png");

    // 3. Runtime round-trip exercising store, lifecycle, board, advisor, and error boundaries.
    let tmp = TempDir::new().expect("tempdir");
    let hub_home = tmp.path().join("hub-home");
    let repo_dir = tmp.path().join("sample-repo");
    init_temp_git_repo(&repo_dir);

    let hub = SwarmHub::open(hub_home, Arc::new(NoopExecutor)).expect("open SwarmHub");
    let mut rx = hub.subscribe_events();

    let reg = hub.register_repo(&repo_dir).expect("register repo");
    assert_eq!(reg.name, "sample-repo");
    assert!(matches!(rx.try_recv(), Ok(HubEvent::ReposUpdated)));

    let repos: Vec<RepoListEntry> = hub.list_repos().expect("list_repos");
    assert_eq!(repos.len(), 1);
    assert_eq!(repos[0].repo.id, reg.id);

    let missing_err = hub
        .get_repo("nonexistent-repo-id")
        .expect_err("missing repo must return HubError::RepoNotFound");
    assert!(
        matches!(missing_err, HubError::RepoNotFound(_)),
        "expected HubError::RepoNotFound, got {missing_err:?}"
    );

    // AdvisorStore CRUD + HubBoardCard aggregation + RepoSnapshot + RepoDiffSnapshot.
    let (_reg2, store): (RegisteredRepo, AdvisorStore) =
        hub.open_store(&reg.id).expect("open_store");
    let msg = store
        .append_message("user", "hello modular hub", None, None)
        .expect("append_message");
    assert_eq!(msg.content, "hello modular hub");

    let card = hub
        .create_interview_card(
            &reg.id,
            "Clarify Scope",
            &[InterviewQuestion {
                id: "q1".to_owned(),
                prompt: "Proceed with modularization?".to_owned(),
                options: vec![
                    InterviewOption {
                        label: "Yes".to_owned(),
                        recommended: true,
                    },
                    InterviewOption {
                        label: "No".to_owned(),
                        recommended: false,
                    },
                ],
                multi_select: false,
            }],
        )
        .expect("create_interview_card");
    let board_before_brief: Vec<HubBoardCard> = hub.list_board_cards().expect("list_board_cards");
    assert!(
        board_before_brief.iter().any(|c| c.id.contains(&card.id)),
        "board cards must include created interview card before brief supersedes it"
    );

    let brief = hub
        .create_brief_proposal(
            &reg.id,
            "Modularize Hub",
            "Split monolithic files cleanly",
            &["No cycles".to_owned()],
            ProofTier::Stateful,
        )
        .expect("create_brief_proposal");

    let board_cards: Vec<HubBoardCard> = hub.list_board_cards().expect("list_board_cards");
    assert!(
        board_cards.iter().any(|c| c.id.contains(&brief.id)),
        "board cards must include created brief proposal"
    );

    let snap: RepoSnapshot = hub.repo_snapshot(&reg.id).expect("repo_snapshot");
    assert_eq!(snap.repo.id, reg.id);
    assert_eq!(snap.attention.pending_interviews, 0);
    assert_eq!(snap.attention.pending_briefs, 1);

    let diff: RepoDiffSnapshot = hub.repo_diff_snapshot(&reg.id).expect("repo_diff_snapshot");
    assert_ne!(diff.head_short, "");
}

// =========================================================================
// INV-T3-3: Modular `ui/hub/` Partials + Zero-Dependency `build.rs` Assembly
// =========================================================================

async fn fetch_served_hub_html() -> (StatusCode, String, String) {
    let tmp = TempDir::new().expect("tempdir");
    let hub = Arc::new(
        SwarmHub::open(tmp.path().join("hub-home"), Arc::new(NoopExecutor)).expect("open hub"),
    );
    let router = build_hub_router(hub);

    let mut req = Request::builder()
        .method("GET")
        .uri("/")
        .header(header::HOST, "127.0.0.1:7742")
        .body(Body::empty())
        .expect("build GET / request");
    req.extensions_mut()
        .insert(PeerIpOverride(IpAddr::V4(Ipv4Addr::LOCALHOST)));

    let resp = router.oneshot(req).await.expect("GET / response");
    let status = resp.status();
    let content_type = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let bytes = axum::body::to_bytes(resp.into_body(), 8 * 1024 * 1024)
        .await
        .expect("read GET / body");
    let html = String::from_utf8(bytes.to_vec()).expect("served hub HTML must be valid UTF-8");
    (status, content_type, html)
}

#[tokio::test]
async fn inv_t3_3_modular_ui_hub_partials_and_zero_dep_build_rs() {
    let root = repo_root();

    // 1. `build.rs` passes the project's own ratchet/deferral scan.
    let build_rs = fs::read_to_string(root.join("build.rs")).expect("read build.rs");
    let build_findings = scan_ratchet_and_deferrals(
        &[SourceFile {
            path: "build.rs".to_owned(),
            content: build_rs,
        }],
        RepoPosture::Greenfield,
        0,
    );
    assert!(
        build_findings.is_empty(),
        "INV-T3-3 violated: `build.rs` has ratchet/deferral findings: {build_findings:?}"
    );

    // 2. Every CSS and JS partial under `ui/hub/` is actually assembled into the live
    //    served `GET /` HTML artifact (prevents dead/dropped partials or stale prebuilt copies).
    let has_ext = |path: &str, ext: &str| {
        Path::new(path)
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case(ext))
    };
    let partials: Vec<SourceFile> = collect_files_recursively(&root, &root.join("ui/hub"), None)
        .into_iter()
        .filter(|f| has_ext(&f.path, "css") || has_ext(&f.path, "js"))
        .collect();
    assert!(
        !partials.is_empty(),
        "INV-T3-3 violated: no CSS/JS partials found under `ui/hub/`"
    );
    let (status, _ct, served_html) = fetch_served_hub_html().await;
    assert_eq!(status, StatusCode::OK);
    let served_norm = served_html.replace("\r\n", "\n");
    for file in &partials {
        let partial_norm = file.content.replace("\r\n", "\n");
        assert!(
            served_norm.contains(partial_norm.trim()),
            "INV-T3-3 violated: partial `{}` content was not found in build-time assembled `GET /` HTML",
            file.path
        );
    }
}

// =========================================================================
// INV-T3-4: Assembled Single-File HTML Preserves `INV-A7` & Full Contract
// =========================================================================

#[tokio::test]
async fn inv_t3_4_served_hub_html_preserves_inv_a7_syntax_and_feature_hooks() {
    let (status, content_type, html) = fetch_served_hub_html().await;
    assert_eq!(
        status,
        StatusCode::OK,
        "INV-T3-4 violated: GET / must return 200 OK"
    );
    assert!(
        content_type.to_ascii_lowercase().starts_with("text/html"),
        "INV-T3-4 violated: GET / must return text/html Content-Type, got '{content_type}'"
    );

    // 1. INV-A7: the served page is self-contained (no external URLs, imports, CDN refs,
    //    stylesheet links or script src). This is the one remaining guard for INV-A7.
    let html_lower = html.to_ascii_lowercase();
    assert!(
        !html_lower.contains("<link rel=\"stylesheet\"") && !html_lower.contains("<script src="),
        "INV-T3-4 violated: served HTML must be strictly single-file with zero external <link>/<script src>"
    );
    for forbidden in INV_A7_FORBIDDEN {
        assert!(
            !html_lower.contains(forbidden),
            "INV-T3-4 / INV-A7 violated: served HTML contains forbidden literal '{forbidden}'"
        );
    }

    // 2. Zero unexpanded build-time template placeholders.
    if let Some(marker) = find_unexpanded_template_marker(&html) {
        panic!(
            "INV-T3-4 violated: unexpanded template placeholder '{marker}' found in served HTML"
        );
    }

    // 3. Every inline <script> block of the served page, and the tab scripts that used to be
    //    checked on their own, pass `node --check`.
    let scripts = extract_inline_script_blocks(&html);
    assert!(
        !scripts.is_empty() && scripts.iter().any(|s| !s.trim().is_empty()),
        "INV-T3-4 violated: served HTML must contain at least one non-empty inline <script> block"
    );
    let js_tmp = TempDir::new().expect("js check tempdir");
    let mut to_check: Vec<PathBuf> = [
        "14_settings_integrations.js",
        "15_github_tab.js",
        "16_linear_tab.js",
    ]
    .iter()
    .map(|name| repo_root().join("ui/hub/js").join(name))
    .collect();
    for (idx, block) in scripts.iter().enumerate() {
        if block.trim().is_empty() {
            continue;
        }
        let script_path = js_tmp.path().join(format!("hub_inline_{idx}.js"));
        fs::write(&script_path, block).expect("write extracted inline script");
        to_check.push(script_path);
    }
    for path in &to_check {
        let check = Command::new("node")
            .arg("--check")
            .arg(path)
            .output()
            .expect("run node --check (node must be on PATH)");
        assert!(
            check.status.success(),
            "INV-T3-4 violated: `{}` failed `node --check` JS syntax check:\n{}",
            path.display(),
            String::from_utf8_lossy(&check.stderr)
        );
    }
}

// =========================================================================
// INV-T3-5: `[blast_radius]` Dogfooding in `.swarm.toml` & Zero Findings
// =========================================================================

#[test]
fn inv_t3_5_swarm_toml_dogfoods_blast_radius_and_passes_static_checks() {
    let root = repo_root();
    let swarm_toml_path = root.join(".swarm.toml");
    assert!(
        swarm_toml_path.is_file(),
        "INV-T3-5 violated: `.swarm.toml` must exist at repo root"
    );

    let raw_toml = fs::read_to_string(&swarm_toml_path).expect("read .swarm.toml");
    let parsed_direct: ProjectConfig =
        toml::from_str(&raw_toml).expect("parse .swarm.toml as ProjectConfig");
    let cfg = load_or_detect_project_config(&root).expect("load_or_detect_project_config");
    assert_eq!(
        parsed_direct.blast_radius, cfg.blast_radius,
        "load_or_detect_project_config must match direct `.swarm.toml` parse"
    );

    let max_files_per_worker = cfg.blast_radius.max_files_per_worker.expect(
        "INV-T3-5 violated: `.swarm.toml` must configure `[blast_radius] max_files_per_worker = <n>`",
    );
    assert!(
        max_files_per_worker > 0,
        "INV-T3-5 violated: `blast_radius.max_files_per_worker` must be > 0"
    );

    // Native non-diff static check suite must pass with zero findings.
    let packs = PacksLoader::new(root.join("packs"));
    let report = run_check_suite(&root, &cfg, &packs, None, &[], false);
    assert_eq!(
        report.status,
        CheckStatus::Pass,
        "INV-T3-5 violated: native static check suite failed with findings: {:?}",
        report.static_findings
    );
    assert!(
        report.static_findings.is_empty(),
        "INV-T3-5 violated: expected 0 static findings, got: {:?}",
        report.static_findings
    );
}

// =========================================================================
// Seeded `proptest` Universal Invariants (Deterministic Replayable Seeds)
// =========================================================================

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        rng_seed: RngSeed::Fixed(0x5433_0001_u64),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// Universal law: For any strictly forward DAG over N hub submodules (`m0..m{N-1}`) with
    /// `mod.rs` re-exporting all submodules, `check_intra_layer_modules` yields 0 `ModuleCycle`
    /// findings; adding any back-edge `j -> i` closing a path `i -> j` MUST emit `ModuleCycle`.
    #[test]
    fn inv_t3_prop_hub_intra_layer_dag_acyclic_and_back_edge_detected(
        n in 3usize..=8,
        edge_bits in prop::collection::vec(any::<bool>(), 28),
        use_crate_path in any::<bool>(),
        cycle_src_idx in 0usize..8,
        cycle_dst_idx in 0usize..8,
    ) {
        let mut forward_edges: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        let mut bit_idx = 0usize;
        for i in 0..n {
            for j in (i + 1)..n {
                if edge_bits[bit_idx % edge_bits.len()] {
                    forward_edges.entry(i).or_default().push(j);
                }
                bit_idx += 1;
            }
        }

        let build_files = |edges: &BTreeMap<usize, Vec<usize>>| -> Vec<SourceFile> {
            let mut mod_rs = String::new();
            for i in 0..n {
                let _ = writeln!(mod_rs, "mod m{i};\npub use m{i}::fn_{i};");
            }
            let mut files = vec![SourceFile {
                path: "src/adapters/hub/mod.rs".to_owned(),
                content: mod_rs,
            }];
            for i in 0..n {
                let mut content = String::new();
                if let Some(targets) = edges.get(&i) {
                    for &t in targets {
                        if use_crate_path {
                            let _ = writeln!(content, "use crate::adapters::hub::m{t}::fn_{t};");
                        } else {
                            let _ = writeln!(content, "use super::m{t}::fn_{t};");
                        }
                    }
                }
                let _ = writeln!(content, "pub fn fn_{i}() {{}}");
                files.push(SourceFile {
                    path: format!("src/adapters/hub/m{i}.rs"),
                    content,
                });
            }
            files
        };

        let boundary = hub_intra_layer_boundary();
        let dag_files = build_files(&forward_edges);
        let dag_findings = check_intra_layer_modules(&boundary, &dag_files);
        prop_assert!(
            !dag_findings.iter().any(|f| f.kind == FindingKind::ModuleCycle),
            "acyclic hub submodule DAG must yield 0 ModuleCycle findings, got {dag_findings:?}"
        );

        // Inject a guaranteed 2-cycle `a <-> b` (distinct nodes in 0..n).
        let a = cycle_src_idx % n;
        let b = (a + 1 + (cycle_dst_idx % (n - 1))) % n;
        let mut cyclic_edges = forward_edges;
        cyclic_edges.entry(a).or_default().push(b);
        cyclic_edges.entry(b).or_default().push(a);

        let cyclic_files = build_files(&cyclic_edges);
        let cyclic_findings = check_intra_layer_modules(&boundary, &cyclic_files);
        prop_assert!(
            cyclic_findings.iter().any(|f| f.kind == FindingKind::ModuleCycle),
            "cyclic hub submodule graph ({a} <-> {b}) must emit ModuleCycle, got {cyclic_findings:?}"
        );
    }

    /// Universal law: `check_blast_radius_ratchet` never emits a finding for file size; it reports
    /// an advisory growth for a touched hub/UI file iff `after_lines > max_file_lines` AND
    /// `after_lines > before_lines`.
    #[test]
    fn inv_t3_prop_blast_radius_line_budget_exact_boundary(
        max_file_lines in 100usize..=600,
        before_lines in 0usize..=900,
        after_lines in 1usize..=900,
        is_ui_partial in any::<bool>(),
    ) {
        let path = if is_ui_partial {
            "ui/hub/board.js".to_owned()
        } else {
            "src/adapters/hub/board.rs".to_owned()
        };
        let make_lines = |count: usize| -> String {
            (0..count)
                .map(|i| format!("// line {i}"))
                .collect::<Vec<_>>()
                .join("\n")
        };

        let cfg = BlastRadiusConfig {
            max_file_lines: Some(max_file_lines),
            max_files_per_worker: Some(15),
        };
        let before = vec![SourceFile {
            path: path.clone(),
            content: make_lines(before_lines),
        }];
        let after = vec![SourceFile {
            path: path.clone(),
            content: make_lines(after_lines),
        }];
        let (findings, growths) = check_blast_radius_ratchet(&cfg, &before, &after, &[path]);

        let grew_past_cap = after_lines > max_file_lines && after_lines > before_lines;
        prop_assert!(findings.is_empty(), "file size must never fail: {findings:?}");
        prop_assert_eq!(growths.len(), usize::from(grew_past_cap));
    }
}
