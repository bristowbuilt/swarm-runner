// Uses Unix-only APIs (std::os::unix), so this target is empty on Windows.
#![cfg(unix)]
//! PDD Layer 1 executable proof suite for Universal Harnesses, Embedded Packs,
//! Daemon PATH Augmentation, Advisor Routing Precedence, Provider Discovery/Smoke Test,
//! Global Model Settings, and Diagnostics (`universal-harnesses-v1`).
//!
//! Proof Tier: `Stateful`
//!
//! Invariants encoded:
//! - INV-U1: Embedded Packs + 3-Tier Precedence (`repo/.swarm` > disk `packs_root` > embedded)
//!   + Executable Embedded Rust Jig (0/1/2 exit semantics via `run_check_suite`).
//! - INV-U2: Daemon `PATH` augmentation includes `{home_dir}/.bun/bin` with zero duplicates,
//!   preservation of all non-empty entries, and idempotency.
//! - INV-U3: Hub Advisor routing & `ModelsConfig` precedence (`repo/.swarm/models.toml` >
//!   `<hub_home>/models.toml` > defaults, and within a config `roles.advisor` >
//!   `roles.coordinator` > `defaults`).
//! - INV-U4: Hub Provider Discovery (`GET /api/providers`) & bounded read-only smoke test
//!   (`POST /api/providers/test`) via injected `TurnExecutor` without mutating repo files.
//! - INV-U5: Hub Global Model Settings (`GET`/`PUT /api/settings/models`) & Diagnostics
//!   (`GET /api/diagnostics`) with fail-closed validation, atomic persistence, and
//!   cross-endpoint summary conservation.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::similar_names,
    reason = "PDD proof suite assertions use expect/unwrap/panic for explicit counterexample diagnostics"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use serde_json::{Value, json};
use tempfile::TempDir;

#[path = "it/isolated.rs"]
mod isolated;

use swarm_runner::adapters::config::{
    ConfigError, FailoverConfig, ModelsConfig, ProjectConfig, RoleModelTarget,
    save_global_models_config,
};
use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::hub::SwarmHub;
use swarm_runner::adapters::hub_web::build_hub_router;
use swarm_runner::adapters::jigs::{CheckStatus, run_check_suite};
use swarm_runner::adapters::packs_loader::PacksLoader;
use swarm_runner::adapters::provider::ProviderError;
use swarm_runner::adapters::providers::{discover_providers, resolve_effective_models_config};
use swarm_runner::core::providers::{ModelsConfigSource, ProviderId};
use swarm_runner::core::service::augment_daemon_path;
use swarm_runner::core::types::RoleId;

const BUILTIN_ROLES: [RoleId; 9] = [
    RoleId::Builder,
    RoleId::Coordinator,
    RoleId::FormalVerifier,
    RoleId::Mechanic,
    RoleId::Qa,
    RoleId::Reviewer,
    RoleId::Scout,
    RoleId::SpecAuthor,
    RoleId::VisualCritic,
];

const BUILTIN_DOMAINS: [&str; 3] = ["analytics-simulation", "cli-devtools", "frontend-ui"];
const BUILTIN_ARCH: &str = "cli-library";
const BUILTIN_JIGS: [&str; 3] = ["python", "rust", "typescript"];

const REQUIRED_HARNESS_IDS: [&str; 6] = ["omp", "claude", "antigravity", "codex", "pi", "opencode"];

// =========================================================================
// Shared Test Fixtures
// =========================================================================

fn init_temp_git_repo(dir: &Path) {
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "pdd@test.local"][..],
        &["config", "user.name", "PDD Test"][..],
    ] {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git init/config");
        assert!(status.success(), "git {args:?} failed");
    }
    fs::write(dir.join("README.md"), "# temp repo\n").expect("write README.md");
    let add = Command::new("git")
        .args(["add", "."])
        .current_dir(dir)
        .status()
        .expect("git add");
    assert!(add.success(), "git add failed");
    let commit = Command::new("git")
        .args(["commit", "-q", "-m", "initial"])
        .current_dir(dir)
        .status()
        .expect("git commit");
    assert!(commit.success(), "git commit failed");
}

#[derive(Debug, Default)]
struct RecordingExecutor {
    turns: Mutex<Vec<TurnRequest>>,
    fail_reason: Mutex<Option<String>>,
}

impl RecordingExecutor {
    fn recorded_turns(&self) -> Vec<TurnRequest> {
        self.turns.lock().expect("lock turns").clone()
    }

    fn clear_turns(&self) {
        self.turns.lock().expect("lock turns").clear();
    }

    fn set_fail_reason(&self, reason: Option<&str>) {
        *self.fail_reason.lock().expect("lock fail_reason") = reason.map(ToOwned::to_owned);
    }
}

impl TurnExecutor for RecordingExecutor {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_> {
        let maybe_err = self.fail_reason.lock().expect("lock fail_reason").clone();
        let driver = req.driver.clone();
        let model = req.model.clone();
        let member = req.member.as_str().to_owned();
        self.turns.lock().expect("lock turns").push(req);
        Box::pin(async move {
            if let Some(reason) = maybe_err {
                return Err(ProviderError::SpawnFailed { member, reason });
            }
            Ok(TurnOutcome {
                session_id: Some(format!("sess-{driver}-{model}")),
                final_text: format!("ok:{driver}:{model}"),
                quota_exhausted: false,
            })
        })
    }
}

struct UniversalHubHarness {
    _tmp: TempDir,
    hub_home: PathBuf,
    repo_a: PathBuf,
    repo_b: PathBuf,
    hub: Arc<SwarmHub<RecordingExecutor>>,
    executor: Arc<RecordingExecutor>,
    base_url: String,
    client: reqwest::Client,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for UniversalHubHarness {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl UniversalHubHarness {
    async fn start() -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let hub_home = tmp.path().join("hub-home");
        let repo_a = tmp.path().join("repo-alpha");
        let repo_b = tmp.path().join("repo-beta");
        fs::create_dir_all(&repo_a).expect("mkdir repo_a");
        fs::create_dir_all(&repo_b).expect("mkdir repo_b");
        init_temp_git_repo(&repo_a);
        init_temp_git_repo(&repo_b);

        let executor = Arc::new(RecordingExecutor::default());
        let hub =
            Arc::new(SwarmHub::open(hub_home.clone(), Arc::clone(&executor)).expect("open hub"));
        let app = build_hub_router(Arc::clone(&hub));
        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("bind");
        let bound = listener.local_addr().expect("local_addr");
        let base_url = format!("http://{bound}");
        hub.set_base_url(base_url.clone());

        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        Self {
            _tmp: tmp,
            hub_home,
            repo_a,
            repo_b,
            hub,
            executor,
            base_url,
            client: reqwest::Client::new(),
            server,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }
}

async fn wait_until<F, Fut>(timeout: Duration, mut pred: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if pred().await {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for condition"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_for_advisor_turns(
    hub: &SwarmHub<RecordingExecutor>,
    executor: &RecordingExecutor,
    repo_id: &str,
    expected_count: usize,
) {
    wait_until(Duration::from_secs(5), || {
        let busy = hub.repo_attention(repo_id).advisor_busy;
        let count = executor.recorded_turns().len();
        async move { !busy && count >= expected_count }
    })
    .await;
}

fn is_generic_role_fallback(role: RoleId, persona: &str) -> bool {
    let expected_fallback = format!(
        "You are `{}`. Act autonomously with full workspace tools, cite `#seq` posts, and verify work objectively.",
        role.as_str()
    );
    persona.trim() == expected_fallback
        || persona.contains("Act autonomously with full workspace tools, cite `#seq` posts")
}

fn write_minimal_cargo_crate(dir: &Path, lib_rs: &str) {
    fs::create_dir_all(dir.join("src")).expect("mkdir src");
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"pdd_embedded_jig_probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("write Cargo.toml");
    fs::write(dir.join("src/lib.rs"), lib_rs).expect("write src/lib.rs");
}

fn target_spec(driver: &str, provider: &str, model: &str, cmd: &[&str]) -> RoleModelTarget {
    RoleModelTarget {
        driver: driver.to_owned(),
        provider: provider.to_owned(),
        model: model.to_owned(),
        command: cmd.iter().map(|s| (*s).to_owned()).collect(),
        reasoning_effort: None,
        billing: None,
        fallbacks: Vec::new(),
    }
}
fn assert_models_config_eq(actual: &ModelsConfig, expected: &ModelsConfig) {
    assert_eq!(actual.defaults, expected.defaults, "defaults mismatch");
    assert_eq!(actual.roles, expected.roles, "roles mismatch");
    assert_eq!(
        actual.failover.chain, expected.failover.chain,
        "failover.chain mismatch"
    );
}

// =========================================================================
// INV-U1: Embedded Packs + 3-Tier Precedence + Executable Embedded Rust Jig
// =========================================================================

#[test]
fn inv_u1_embedded_packs_load_without_disk_packs_root() {
    let tmp = TempDir::new().expect("tempdir");
    let nonexistent_packs = tmp.path().join("definitely-missing-packs-dir");
    let empty_repo = tmp.path().join("empty-repo");
    fs::create_dir_all(&empty_repo).expect("mkdir empty_repo");

    let loader = PacksLoader::new(nonexistent_packs);

    // 1. All 8 built-in roles load rich, distinct, non-fallback embedded personas.
    let mut seen_personas = BTreeSet::new();
    for role in BUILTIN_ROLES {
        let persona = loader.load_role_persona(&empty_repo, role);
        assert!(
            !persona.trim().is_empty(),
            "embedded persona for role '{}' must not be empty",
            role.as_str()
        );
        assert!(
            !is_generic_role_fallback(role, &persona),
            "embedded persona for role '{}' must not fall back to generic string; got: {persona}",
            role.as_str()
        );
        assert!(
            persona.len() >= 80,
            "embedded persona for role '{}' must be substantive (>= 80 chars), got {} chars",
            role.as_str(),
            persona.len()
        );
        assert!(
            seen_personas.insert(persona),
            "embedded persona for role '{}' must be distinct from other roles",
            role.as_str()
        );
    }

    // 2. Built-in profiles (3 domains + cli-library architecture) load non-empty distinct content.
    let domain_vec: Vec<String> = BUILTIN_DOMAINS.iter().map(|s| (*s).to_owned()).collect();
    let profile_hints = loader.load_profile_hints(&empty_repo, &domain_vec, Some(BUILTIN_ARCH));
    assert_eq!(
        profile_hints.len(),
        BUILTIN_DOMAINS.len() + 1,
        "expected all 3 built-in domain profiles + 1 architecture profile to load from embedded packs"
    );
    let mut seen_profiles = BTreeSet::new();
    for hint in &profile_hints {
        assert!(
            hint.trim().len() >= 30,
            "embedded profile hint must be substantive, got: {hint}"
        );
        assert!(
            seen_profiles.insert(hint.clone()),
            "embedded profile hints must be distinct across domains/architecture"
        );
    }
    // Unknown profile and path-traversal names must still return empty.
    assert!(
        loader
            .load_profile_hints(
                &empty_repo,
                &[
                    "nonexistent-domain-xyz".to_owned(),
                    "../roles/builder".to_owned()
                ],
                Some("nonexistent-arch-xyz"),
            )
            .is_empty(),
        "unknown or unsafe profile names must not fabricate embedded content"
    );

    // 3. Built-in jig hints (python, rust, typescript) load non-empty distinct content.
    let jig_vec: Vec<String> = BUILTIN_JIGS.iter().map(|s| (*s).to_owned()).collect();
    let jig_hints = loader.load_jig_hints(&empty_repo, &jig_vec);
    assert_eq!(
        jig_hints.len(),
        BUILTIN_JIGS.len(),
        "expected python, rust, and typescript jig hints to load from embedded packs"
    );
    let mut seen_jigs = BTreeSet::new();
    for hint in &jig_hints {
        assert!(
            hint.trim().len() >= 30,
            "embedded jig hint must be substantive, got: {hint}"
        );
        assert!(
            seen_jigs.insert(hint.clone()),
            "embedded jig hints must be distinct across jigs"
        );
    }
    assert!(
        loader
            .load_jig_hints(
                &empty_repo,
                &[
                    "nonexistent-jig-xyz".to_owned(),
                    "../roles/builder".to_owned()
                ],
            )
            .is_empty(),
        "unknown or unsafe jig names must not fabricate embedded hints"
    );
}

#[test]
fn inv_u1_embedded_rust_jig_executes_with_three_way_exit_semantics() {
    let tmp = TempDir::new().expect("tempdir");
    let nonexistent_packs = tmp.path().join("no-disk-packs");
    let loader = PacksLoader::new(nonexistent_packs);

    let mut cfg = ProjectConfig::default();
    cfg.project.jigs = vec!["rust".into()];

    // Case A: Passing minimal Cargo crate -> jig:rust executes and returns Pass (exit 0).
    let pass_crate = tmp.path().join("pass-crate");
    write_minimal_cargo_crate(
        &pass_crate,
        "pub fn add(left: i32, right: i32) -> i32 {\n    left + right\n}\n\n#[cfg(test)]\nmod tests {\n    use super::add;\n\n    #[test]\n    fn adds_numbers() {\n        assert_eq!(add(2, 2), 4);\n    }\n}\n",
    );
    let pass_report = run_check_suite(&pass_crate, &cfg, &loader, None, &[], true);
    let pass_step = pass_report
        .jig_steps
        .iter()
        .find(|s| s.name == "jig:rust")
        .expect("embedded rust jig must execute and populate jig:rust in report.jig_steps");
    assert_eq!(
        pass_step.exit_code, 0,
        "clean minimal Cargo crate must pass embedded rust jig (exit 0); output:\n{}",
        pass_step.output
    );
    assert_eq!(pass_step.status, CheckStatus::Pass);
    assert_eq!(pass_report.status, CheckStatus::Pass);

    // Case B: Failing minimal Cargo crate -> jig:rust executes and returns CodeFailure (exit 1).
    let fail_crate = tmp.path().join("fail-crate");
    write_minimal_cargo_crate(
        &fail_crate,
        "pub fn broken() -> i32 {\n    \"not_an_int\"\n}\n",
    );
    let fail_report = run_check_suite(&fail_crate, &cfg, &loader, None, &[], true);
    let fail_step = fail_report
        .jig_steps
        .iter()
        .find(|s| s.name == "jig:rust")
        .expect("embedded rust jig must execute on failing crate and populate jig:rust");
    assert_eq!(
        fail_step.exit_code, 1,
        "broken minimal Cargo crate must fail embedded rust jig with exit 1; output:\n{}",
        fail_step.output
    );
    assert_eq!(fail_step.status, CheckStatus::CodeFailure);
    assert_eq!(fail_report.status, CheckStatus::CodeFailure);

    // Case C: Invalid --base commit -> jig:rust executes and returns MissingTool/config error (exit 2).
    init_temp_git_repo(&pass_crate);
    let bad_base_report = run_check_suite(
        &pass_crate,
        &cfg,
        &loader,
        Some("nonexistent-commit-deadbeef-0000"),
        &[],
        true,
    );
    let bad_base_step = bad_base_report
        .jig_steps
        .iter()
        .find(|s| s.name == "jig:rust")
        .expect("embedded rust jig must execute when --base is provided");
    assert_eq!(
        bad_base_step.exit_code, 2,
        "unresolvable --base commit must yield exit 2 from embedded rust jig; output:\n{}",
        bad_base_step.output
    );
    assert_eq!(bad_base_step.status, CheckStatus::MissingTool);
    assert_eq!(bad_base_report.status, CheckStatus::MissingTool);
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 40,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5A17_0001),
        .. ProptestConfig::default()
    })]

    /// INV-U1 (3-Tier Precedence Property):
    /// For arbitrary marker strings and built-in roles/profiles/jigs:
    /// `<target>/.swarm/...` > `<packs_root>/...` > embedded built-in.
    #[test]
    fn inv_u1_three_tier_precedence_property(
        role_idx in 0usize..BUILTIN_ROLES.len(),
        domain_idx in 0usize..BUILTIN_DOMAINS.len(),
        jig_idx in 0usize..BUILTIN_JIGS.len(),
        disk_token in "[a-zA-Z0-9_-]{6,24}",
        repo_token in "[a-zA-Z0-9_-]{6,24}",
    ) {
        prop_assume!(disk_token != repo_token);

        let role = BUILTIN_ROLES[role_idx];
        let domain = BUILTIN_DOMAINS[domain_idx];
        let jig = BUILTIN_JIGS[jig_idx];

        let disk_marker = format!("# DISK_PACK_{disk_token}\nSubstantive disk override for test.");
        let repo_marker = format!("# REPO_PACK_{repo_token}\nSubstantive repo override for test.");

        let tmp = TempDir::new().expect("tempdir");
        let packs_root = tmp.path().join("packs");
        let target = tmp.path().join("target-repo");
        fs::create_dir_all(&target).expect("mkdir target");

        let loader = PacksLoader::new(packs_root.clone());

        // Tier 3 (embedded): neither repo nor disk exists.
        let emb_role = loader.load_role_persona(&target, role);
        prop_assert!(!is_generic_role_fallback(role, &emb_role));
        prop_assert_ne!(&emb_role, &disk_marker);
        prop_assert_ne!(&emb_role, &repo_marker);

        let emb_domain = loader.load_profile_hints(&target, &[domain.to_owned()], None);
        prop_assert_eq!(emb_domain.len(), 1);
        prop_assert_ne!(&emb_domain[0], &disk_marker);
        prop_assert_ne!(&emb_domain[0], &repo_marker);

        let emb_arch = loader.load_profile_hints(&target, &[], Some(BUILTIN_ARCH));
        prop_assert_eq!(emb_arch.len(), 1);

        let emb_jig = loader.load_jig_hints(&target, &[jig.to_owned()]);
        prop_assert_eq!(emb_jig.len(), 1);
        prop_assert_ne!(&emb_jig[0], &disk_marker);
        prop_assert_ne!(&emb_jig[0], &repo_marker);

        // Tier 2 (disk packs_root): overrides embedded when repo .swarm/ is absent.
        let disk_role_path = packs_root.join("roles").join(format!("{}.md", role.as_str()));
        fs::create_dir_all(disk_role_path.parent().expect("parent")).expect("mkdir disk roles");
        fs::write(&disk_role_path, &disk_marker).expect("write disk role");

        let disk_domain_path = packs_root.join("profiles/domains").join(format!("{domain}.md"));
        fs::create_dir_all(disk_domain_path.parent().expect("parent")).expect("mkdir disk domains");
        fs::write(&disk_domain_path, &disk_marker).expect("write disk domain");

        let disk_arch_path = packs_root.join("profiles/architectures").join(format!("{BUILTIN_ARCH}.md"));
        fs::create_dir_all(disk_arch_path.parent().expect("parent")).expect("mkdir disk arch");
        fs::write(&disk_arch_path, &disk_marker).expect("write disk arch");

        let disk_jig_path = packs_root.join("jigs").join(jig).join("prompt-hints.md");
        fs::create_dir_all(disk_jig_path.parent().expect("parent")).expect("mkdir disk jig");
        fs::write(&disk_jig_path, &disk_marker).expect("write disk jig");

        prop_assert_eq!(loader.load_role_persona(&target, role), disk_marker.clone());
        prop_assert_eq!(
            loader.load_profile_hints(&target, &[domain.to_owned()], None),
            vec![disk_marker.clone()]
        );
        prop_assert_eq!(
            loader.load_profile_hints(&target, &[], Some(BUILTIN_ARCH)),
            vec![disk_marker.clone()]
        );
        prop_assert_eq!(
            loader.load_jig_hints(&target, &[jig.to_owned()]),
            vec![disk_marker]
        );

        // Tier 1 (repo .swarm/): overrides both disk packs_root and embedded.
        let repo_role_path = target.join(".swarm/roles").join(format!("{}.md", role.as_str()));
        fs::create_dir_all(repo_role_path.parent().expect("parent")).expect("mkdir repo roles");
        fs::write(&repo_role_path, &repo_marker).expect("write repo role");

        let repo_domain_path = target.join(".swarm/profiles/domains").join(format!("{domain}.md"));
        fs::create_dir_all(repo_domain_path.parent().expect("parent")).expect("mkdir repo domains");
        fs::write(&repo_domain_path, &repo_marker).expect("write repo domain");

        let repo_arch_path = target.join(".swarm/profiles/architectures").join(format!("{BUILTIN_ARCH}.md"));
        fs::create_dir_all(repo_arch_path.parent().expect("parent")).expect("mkdir repo arch");
        fs::write(&repo_arch_path, &repo_marker).expect("write repo arch");

        let repo_jig_path = target.join(".swarm/jigs").join(jig).join("prompt-hints.md");
        fs::create_dir_all(repo_jig_path.parent().expect("parent")).expect("mkdir repo jig");
        fs::write(&repo_jig_path, &repo_marker).expect("write repo jig");

        prop_assert_eq!(loader.load_role_persona(&target, role), repo_marker.clone());
        prop_assert_eq!(
            loader.load_profile_hints(&target, &[domain.to_owned()], None),
            vec![repo_marker.clone()]
        );
        prop_assert_eq!(
            loader.load_profile_hints(&target, &[], Some(BUILTIN_ARCH)),
            vec![repo_marker.clone()]
        );
        prop_assert_eq!(
            loader.load_jig_hints(&target, &[jig.to_owned()]),
            vec![repo_marker]
        );
    }
}

// =========================================================================
// INV-U2: Daemon PATH Augmentation Includes `~/.bun/bin`
// =========================================================================

fn arb_home_dir() -> impl Strategy<Value = String> {
    "/Users/[a-z][a-z0-9_-]{1,12}"
}

fn arb_path_segment() -> impl Strategy<Value = String> {
    "/[a-z][a-z0-9_-]{0,8}(/[a-z][a-z0-9_-]{0,8}){0,2}"
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 200,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5A17_0002),
        .. ProptestConfig::default()
    })]

    /// INV-U2: `augment_daemon_path(current_path, home_dir)` MUST include `{home_dir}/.bun/bin`,
    /// MUST NOT duplicate any entry (even when `{home_dir}/.bun/bin` or standard bins are already
    /// in `current_path`), MUST preserve all non-empty entries from `current_path`, and MUST be
    /// idempotent.
    #[test]
    fn inv_u2_augment_daemon_path_includes_bun_without_duplicates(
        home_dir in arb_home_dir(),
        extra_segments in prop::collection::btree_set(arb_path_segment(), 0..6),
        pre_include_bun in any::<bool>(),
        pre_include_cargo in any::<bool>(),
        pre_include_usr_bin in any::<bool>(),
        include_blank_segments in any::<bool>(),
    ) {
        let expected_bun = format!("{home_dir}/.bun/bin");
        let expected_cargo = format!("{home_dir}/.cargo/bin");
        let expected_local = format!("{home_dir}/.local/bin");

        let mut raw_segments: Vec<String> = extra_segments.into_iter().collect();
        if pre_include_bun && !raw_segments.contains(&expected_bun) {
            raw_segments.push(expected_bun.clone());
        }
        if pre_include_cargo && !raw_segments.contains(&expected_cargo) {
            raw_segments.push(expected_cargo.clone());
        }
        if pre_include_usr_bin && !raw_segments.iter().any(|s| s == "/usr/bin") {
            raw_segments.push("/usr/bin".to_owned());
        }

        let expected_preserved: Vec<String> = raw_segments.clone();
        if include_blank_segments {
            raw_segments.insert(0, String::new());
            raw_segments.push("   ".to_owned());
        }
        let current_path = raw_segments.join(":");

        let augmented = augment_daemon_path(&current_path, &home_dir);
        let entries: Vec<&str> = augmented.split(':').collect();

        // No empty segments in output.
        for entry in &entries {
            prop_assert!(!entry.trim().is_empty(), "empty entry in augmented PATH: {augmented}");
        }

        // Zero duplicate entries.
        let unique: BTreeSet<&str> = entries.iter().copied().collect();
        prop_assert_eq!(
            unique.len(),
            entries.len(),
            "augmented PATH must not contain duplicates: {}",
            augmented
        );

        // Must include ~/.bun/bin as well as standard user/system tool dirs.
        prop_assert!(
            entries.contains(&expected_bun.as_str()),
            "augmented PATH must include {expected_bun}: {augmented}"
        );
        prop_assert!(
            entries.contains(&expected_cargo.as_str()),
            "augmented PATH must include {expected_cargo}: {augmented}"
        );
        prop_assert!(
            entries.contains(&expected_local.as_str()),
            "augmented PATH must include {expected_local}: {augmented}"
        );
        for std_dir in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"] {
            prop_assert!(
                entries.contains(&std_dir),
                "augmented PATH must include {std_dir}: {augmented}"
            );
        }

        // Must preserve every non-empty entry from current_path.
        for orig in &expected_preserved {
            prop_assert!(
                entries.contains(&orig.as_str()),
                "augmented PATH dropped original entry '{orig}': {augmented}"
            );
        }

        // Idempotency: applying augment_daemon_path twice produces the exact same string.
        let augmented_twice = augment_daemon_path(&augmented, &home_dir);
        prop_assert_eq!(
            augmented_twice,
            augmented,
            "augment_daemon_path must be idempotent"
        );
    }
}

// =========================================================================
// INV-U3: Hub Advisor Routing & Models Config Precedence
// =========================================================================

#[test]
fn inv_u3_models_config_supports_explicit_roles_advisor_toml_and_json() {
    let toml_raw = r#"
[defaults]
driver = "acp"
provider = "antigravity"
model = "neon"

[roles.advisor]
driver = "codex"
provider = "codex"
model = "gpt-5"
command = ["codex-acp", "--sandbox"]

[failover]
chain = ["gpt-5", "opus"]
"#;
    let parsed: ModelsConfig = toml::from_str(toml_raw).expect("parse ModelsConfig TOML");
    let advisor = parsed
        .roles
        .get("advisor")
        .expect("roles.advisor must deserialize from TOML");
    assert_eq!(
        advisor,
        &target_spec("codex", "codex", "gpt-5", &["codex-acp", "--sandbox"])
    );

    let as_json = serde_json::to_value(&parsed).expect("serialize ModelsConfig JSON");
    assert_eq!(as_json["roles"]["advisor"]["driver"], "codex");
    assert_eq!(as_json["roles"]["advisor"]["model"], "gpt-5");
    let round_trip: ModelsConfig =
        serde_json::from_value(as_json).expect("deserialize ModelsConfig JSON");
    assert_models_config_eq(&round_trip, &parsed);
}

#[tokio::test]
async fn inv_u3_hub_advisor_routing_and_models_config_precedence() {
    // Scenario 1: Repo `.swarm/models.toml` [roles.advisor] overrides `<hub_home>/models.toml` and defaults.
    {
        let h = UniversalHubHarness::start().await;
        let repo = h.hub.register_repo(&h.repo_a).expect("register repo_a");

        let global_toml = r#"
[defaults]
driver = "acp"
provider = "antigravity"
model = "global-default-model"

[roles.advisor]
driver = "claude"
provider = "claude"
model = "global-advisor-model"
command = ["claude-global"]
"#;
        fs::write(h.hub_home.join("models.toml"), global_toml).expect("write global models.toml");

        let repo_toml = r#"
[defaults]
driver = "acp"
provider = "antigravity"
model = "repo-default-model"

[roles.advisor]
driver = "codex"
provider = "codex"
model = "repo-advisor-gpt5"
command = ["repo-codex-acp", "--flag"]
"#;
        fs::write(h.repo_a.join(".swarm/models.toml"), repo_toml).expect("write repo models.toml");

        h.hub
            .send_advisor_message(&repo.id, "Check repo advisor routing")
            .expect("send advisor msg");
        wait_for_advisor_turns(&h.hub, &h.executor, &repo.id, 1).await;

        let turns = h.executor.recorded_turns();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].driver, "codex");
        assert_eq!(turns[0].model, "repo-advisor-gpt5");
        assert_eq!(
            turns[0].acp_command,
            vec!["repo-codex-acp".to_owned(), "--flag".to_owned()]
        );
        assert!(turns[0].read_only, "advisor turn must stay read_only");
    }

    // Scenario 2: Repo has NO models.toml -> `<hub_home>/models.toml` [roles.advisor] wins.
    {
        let h = UniversalHubHarness::start().await;
        let repo = h.hub.register_repo(&h.repo_a).expect("register repo_a");
        assert!(!h.repo_a.join(".swarm/models.toml").exists());

        let global_toml = r#"
[defaults]
driver = "acp"
provider = "antigravity"
model = "global-default-only"

[roles.coordinator]
driver = "claude"
provider = "claude"
model = "global-coordinator-only"

[roles.advisor]
driver = "pi"
provider = "pi"
model = "global-pi-advisor"
command = ["pi", "--mode", "rpc"]
"#;
        fs::write(h.hub_home.join("models.toml"), global_toml).expect("write global models.toml");

        h.hub
            .send_advisor_message(&repo.id, "Check global advisor routing")
            .expect("send advisor msg");
        wait_for_advisor_turns(&h.hub, &h.executor, &repo.id, 1).await;

        let turns = h.executor.recorded_turns();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].driver, "pi");
        assert_eq!(turns[0].model, "global-pi-advisor");
        assert_eq!(
            turns[0].acp_command,
            vec!["pi".to_owned(), "--mode".to_owned(), "rpc".to_owned()]
        );
        assert!(turns[0].read_only);
    }

    // Scenario 3a: `roles.advisor` omitted, `roles.coordinator` set -> advisor falls back to `roles.coordinator`.
    {
        let h = UniversalHubHarness::start().await;
        let repo = h.hub.register_repo(&h.repo_a).expect("register repo_a");

        let global_toml = r#"
[defaults]
driver = "omp"
provider = "omp"
model = "global-default-fallback"

[roles.coordinator]
driver = "claude"
provider = "claude"
model = "coord-fallback-opus"
command = ["claude-coord-bin"]
"#;
        fs::write(h.hub_home.join("models.toml"), global_toml).expect("write global models.toml");

        h.hub
            .send_advisor_message(&repo.id, "Check coordinator fallback")
            .expect("send advisor msg");
        wait_for_advisor_turns(&h.hub, &h.executor, &repo.id, 1).await;

        let turns = h.executor.recorded_turns();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].driver, "claude");
        assert_eq!(turns[0].model, "coord-fallback-opus");
        assert_eq!(turns[0].acp_command, vec!["claude-coord-bin".to_owned()]);
    }

    // Scenario 3b: Both `roles.advisor` and `roles.coordinator` omitted -> advisor falls back to `defaults`.
    {
        let h = UniversalHubHarness::start().await;
        let repo = h.hub.register_repo(&h.repo_a).expect("register repo_a");

        let global_toml = r#"
[defaults]
driver = "omp"
provider = "omp"
model = "defaults-only-sonnet"
command = ["omp", "--acp"]
"#;
        fs::write(h.hub_home.join("models.toml"), global_toml).expect("write global models.toml");

        h.hub
            .send_advisor_message(&repo.id, "Check defaults fallback")
            .expect("send advisor msg");
        wait_for_advisor_turns(&h.hub, &h.executor, &repo.id, 1).await;

        let turns = h.executor.recorded_turns();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].driver, "omp");
        assert_eq!(turns[0].model, "defaults-only-sonnet");
        assert_eq!(
            turns[0].acp_command,
            vec!["omp".to_owned(), "--acp".to_owned()]
        );
    }
}

// =========================================================================
// INV-U4: Hub Provider Discovery & Bounded Read-Only Smoke Test API
// =========================================================================

#[tokio::test]
async fn inv_u4_provider_discovery_and_read_only_smoke_test_api() {
    if !isolated::rerun("inv_u4_provider_discovery_and_read_only_smoke_test_api") {
        return;
    }
    let h = UniversalHubHarness::start().await;
    let _repo = h.hub.register_repo(&h.repo_a).expect("register repo_a");
    let sentinel_path = h.repo_a.join("SENTINEL.txt");
    let sentinel_body = "do-not-mutate-during-smoke-test\n";
    fs::write(&sentinel_path, sentinel_body).expect("write sentinel");

    // 1. GET /api/providers schema, 6 required harnesses, any_ready consistency, and valid recommended_config.
    let prov_resp = h
        .client
        .get(h.url("/api/providers"))
        .send()
        .await
        .expect("GET /api/providers");
    assert_eq!(
        prov_resp.status(),
        200,
        "GET /api/providers must return 200 OK"
    );
    let prov_body: Value = prov_resp.json().await.expect("providers json");

    let providers = prov_body["providers"]
        .as_array()
        .expect("providers must be a JSON array");
    let mut found_ids = BTreeSet::new();
    for p in providers {
        let id = p["id"].as_str().expect("provider.id must be string");
        assert!(
            found_ids.insert(id.to_owned()),
            "duplicate provider id '{id}'"
        );
        assert!(
            !p["label"].as_str().unwrap_or("").trim().is_empty(),
            "provider '{id}' must have non-empty label"
        );
        assert!(
            !p["driver"].as_str().unwrap_or("").trim().is_empty(),
            "provider '{id}' must have non-empty driver"
        );
        assert!(
            p["installed"].is_boolean(),
            "provider '{id}' installed must be bool"
        );
        assert!(
            p["ready"].is_boolean(),
            "provider '{id}' ready must be bool"
        );
        assert!(
            p["detail"].is_string(),
            "provider '{id}' detail must be string"
        );
        assert!(
            p["models"].is_array(),
            "provider '{id}' models must be array"
        );
        assert!(
            p["accounts"].is_array(),
            "provider '{id}' accounts must be array"
        );
    }
    for required_id in REQUIRED_HARNESS_IDS {
        assert!(
            found_ids.contains(required_id),
            "GET /api/providers missing required harness '{required_id}'; found: {found_ids:?}"
        );
    }

    let any_ready = prov_body["any_ready"]
        .as_bool()
        .expect("any_ready must be bool");
    let computed_any_ready = providers.iter().any(|p| p["ready"].as_bool() == Some(true));
    assert_eq!(
        any_ready, computed_any_ready,
        "any_ready must strictly equal providers.iter().any(|p| p.ready)"
    );

    let rec_val = prov_body
        .get("recommended_config")
        .expect("recommended_config must be present");
    assert!(
        rec_val.get("defaults").is_some()
            && rec_val.get("roles").is_some()
            && rec_val.get("failover").is_some(),
        "recommended_config must include defaults, roles, and failover"
    );
    let rec_cfg: ModelsConfig = serde_json::from_value(rec_val.clone())
        .expect("recommended_config must deserialize cleanly into ModelsConfig");
    assert!(
        !rec_cfg.defaults.driver.trim().is_empty() && !rec_cfg.defaults.model.trim().is_empty(),
        "recommended_config.defaults must have non-empty driver and model"
    );

    // 2. POST /api/providers/test rejects empty/whitespace driver or model with 400 Bad Request.
    for bad_payload in [
        json!({ "driver": "", "provider": "codex", "model": "gpt-5", "command": [] }),
        json!({ "driver": "   ", "provider": "codex", "model": "gpt-5", "command": [] }),
        json!({ "driver": "codex", "provider": "codex", "model": "", "command": [] }),
        json!({ "driver": "codex", "provider": "codex", "model": " \t\n ", "command": [] }),
    ] {
        let resp = h
            .client
            .post(h.url("/api/providers/test"))
            .json(&bad_payload)
            .send()
            .await
            .expect("POST /api/providers/test bad");
        assert_eq!(
            resp.status(),
            400,
            "POST /api/providers/test must return 400 for {bad_payload}"
        );
    }
    assert!(
        h.executor.recorded_turns().is_empty(),
        "rejected smoke tests must not invoke TurnExecutor"
    );

    // 3. POST /api/providers/test invokes injected TurnExecutor with read_only=true across drivers.
    let smoke_cases: [(&str, &str, &str, Vec<&str>); 4] = [
        ("codex", "codex", "gpt-5", vec![]),
        ("pi", "pi", "claude-sonnet-4-5", vec![]),
        ("acp", "antigravity", "neon", vec!["custom-acp", "--stdio"]),
        ("claude", "claude", "opus", vec![]),
    ];
    for (driver, provider, model, command) in smoke_cases {
        h.executor.clear_turns();
        h.executor.set_fail_reason(None);

        let resp = h
            .client
            .post(h.url("/api/providers/test"))
            .json(&json!({
                "driver": driver,
                "provider": provider,
                "model": model,
                "command": command,
            }))
            .send()
            .await
            .expect("POST /api/providers/test ok");
        assert_eq!(
            resp.status(),
            200,
            "POST /api/providers/test must return 200 for {driver}/{model}"
        );
        let body: Value = resp.json().await.expect("smoke test json");
        assert_eq!(body["ok"], json!(true), "expected ok=true, got {body}");
        assert!(
            body["latency_ms"].as_u64().is_some(),
            "latency_ms must be u64, got {body}"
        );
        let expected_output = format!("ok:{driver}:{model}");
        let output = body["output"]
            .as_str()
            .expect("output must be a string on success");
        assert!(
            output.contains(&expected_output),
            "output must propagate executor final_text '{expected_output}', got '{output}'"
        );
        assert_eq!(
            body.get("error"),
            Some(&Value::Null),
            "error must be null on success, got {body}"
        );

        let recorded = h.executor.recorded_turns();
        assert_eq!(
            recorded.len(),
            1,
            "smoke test must invoke TurnExecutor exactly once"
        );
        assert!(
            recorded[0].read_only,
            "smoke test TurnRequest must set read_only == true"
        );
        assert_eq!(recorded[0].driver, driver);
        assert_eq!(recorded[0].model, model);
        let expected_cmd: Vec<String> = command.iter().map(|s| (*s).to_owned()).collect();
        assert_eq!(recorded[0].acp_command, expected_cmd);
    }

    // 4. Error path: when TurnExecutor returns an error, POST /api/providers/test returns
    //    200 OK with { ok: false, error: <non-empty> }.
    h.executor.clear_turns();
    h.executor
        .set_fail_reason(Some("simulated-provider-probe-failure-77"));
    let err_resp = h
        .client
        .post(h.url("/api/providers/test"))
        .json(&json!({
            "driver": "codex",
            "provider": "codex",
            "model": "gpt-5",
            "command": [],
        }))
        .send()
        .await
        .expect("POST /api/providers/test err");
    assert_eq!(err_resp.status(), 200);
    let err_body: Value = err_resp.json().await.expect("smoke err json");
    assert_eq!(
        err_body["ok"],
        json!(false),
        "expected ok=false, got {err_body}"
    );
    assert!(err_body["latency_ms"].as_u64().is_some());
    let err_str = err_body["error"]
        .as_str()
        .expect("error must be a non-empty string when executor fails");
    assert!(
        err_str.contains("simulated-provider-probe-failure-77"),
        "error message must include executor error details, got '{err_str}'"
    );

    // 5. Verify zero mutation of repo files during smoke tests.
    let sentinel_after = fs::read_to_string(&sentinel_path).expect("read sentinel");
    assert_eq!(
        sentinel_after, sentinel_body,
        "provider smoke tests must not mutate any repo file"
    );
}

// =========================================================================
// INV-U5: Hub Global Model Settings & Diagnostics APIs
// =========================================================================

#[tokio::test]
async fn inv_u5_global_model_settings_and_diagnostics_apis() {
    if !isolated::rerun("inv_u5_global_model_settings_and_diagnostics_apis") {
        return;
    }
    let h = UniversalHubHarness::start().await;
    let repo_a = h.hub.register_repo(&h.repo_a).expect("register repo_a");
    let repo_b = h.hub.register_repo(&h.repo_b).expect("register repo_b");

    // 1. Fresh hub_home GET /api/settings/models -> source == "auto", no global override.
    let fresh_resp = h
        .client
        .get(h.url("/api/settings/models"))
        .send()
        .await
        .expect("GET /api/settings/models");
    assert_eq!(fresh_resp.status(), 200);
    let fresh: Value = fresh_resp.json().await.expect("fresh settings json");
    assert_eq!(fresh["source"], json!("auto"));
    assert_eq!(fresh["has_global_override"], json!(false));
    assert_eq!(fresh.get("global_config"), Some(&Value::Null));
    let global_path = fresh["global_path"]
        .as_str()
        .expect("global_path must be a string");
    assert!(
        global_path.ends_with("models.toml"),
        "global_path must end with models.toml, got '{global_path}'"
    );
    let fresh_eff: ModelsConfig = serde_json::from_value(fresh["effective_config"].clone())
        .expect("effective_config must be valid ModelsConfig");
    assert_ne!(fresh_eff.defaults.driver.trim(), "");
    assert_ne!(fresh_eff.defaults.model.trim(), "");

    // 2. GET /api/settings/models?repo_id=<unknown> -> 404 Not Found.
    let unknown_resp = h
        .client
        .get(h.url("/api/settings/models?repo_id=nonexistent-repo-404"))
        .send()
        .await
        .expect("GET unknown repo_id");
    assert_eq!(
        unknown_resp.status(),
        404,
        "unknown repo_id must return 404 Not Found"
    );

    // 3. Repo override before global override exists -> source == "repo", has_global_override == false.
    let mut repo_b_roles = BTreeMap::new();
    repo_b_roles.insert(
        "advisor".to_owned(),
        target_spec("pi", "pi", "repo-b-advisor", &["pi", "--rpc"]),
    );
    let repo_b_cfg = ModelsConfig {
        defaults: target_spec("omp", "omp", "repo-b-default", &[]),
        roles: repo_b_roles,
        failover: FailoverConfig {
            chain: vec!["repo-b-default".to_owned()],
        },
        tools: std::collections::BTreeMap::new(),
        council: swarm_runner::core::council::CouncilConfig::default(),
    };
    fs::write(
        h.repo_b.join(".swarm/models.toml"),
        toml::to_string_pretty(&repo_b_cfg).expect("encode repo_b toml"),
    )
    .expect("write repo_b models.toml");

    let repo_only_resp = h
        .client
        .get(h.url(&format!("/api/settings/models?repo_id={}", repo_b.id)))
        .send()
        .await
        .expect("GET repo_b settings");
    assert_eq!(repo_only_resp.status(), 200);
    let repo_only: Value = repo_only_resp.json().await.expect("repo_b settings json");
    assert_eq!(repo_only["source"], json!("repo"));
    assert_eq!(repo_only["has_global_override"], json!(false));
    let repo_only_eff: ModelsConfig = serde_json::from_value(repo_only["effective_config"].clone())
        .expect("repo effective_config");
    assert_models_config_eq(&repo_only_eff, &repo_b_cfg);

    // 4. PUT /api/settings/models rejects empty/whitespace defaults.driver or defaults.model (400)
    //    and leaves disk untouched.
    for (bad_driver, bad_model) in [
        ("", "gpt-5"),
        ("   ", "gpt-5"),
        ("codex", ""),
        ("codex", "  "),
    ] {
        let bad_cfg = json!({
            "defaults": { "driver": bad_driver, "provider": "codex", "model": bad_model, "command": [] },
            "roles": {},
            "failover": { "chain": [] }
        });
        let put_bad = h
            .client
            .put(h.url("/api/settings/models"))
            .json(&bad_cfg)
            .send()
            .await
            .expect("PUT bad settings");
        assert_eq!(
            put_bad.status(),
            400,
            "PUT /api/settings/models must reject driver='{bad_driver}', model='{bad_model}'"
        );
    }
    assert!(
        !h.hub_home.join("models.toml").exists(),
        "rejected PUT /api/settings/models must not create models.toml"
    );

    // 5. PUT /api/settings/models accepts valid ModelsConfig, writes `<hub_home>/models.toml`
    //    atomically, and updates subsequent GET responses.
    let mut global_roles = BTreeMap::new();
    global_roles.insert(
        "advisor".to_owned(),
        target_spec("codex", "codex", "gpt-5-advisor", &["codex-acp"]),
    );
    global_roles.insert(
        "reviewer".to_owned(),
        target_spec("claude", "claude", "opus", &[]),
    );
    let desired_global = ModelsConfig {
        defaults: target_spec("omp", "omp", "sonnet-builder", &[]),
        roles: global_roles,
        failover: FailoverConfig {
            chain: vec!["sonnet-builder".to_owned(), "opus".to_owned()],
        },
        tools: std::collections::BTreeMap::new(),
        council: swarm_runner::core::council::CouncilConfig::default(),
    };

    let put_ok = h
        .client
        .put(h.url("/api/settings/models"))
        .json(&desired_global)
        .send()
        .await
        .expect("PUT valid settings");
    assert_eq!(put_ok.status(), 200);
    let put_body: Value = put_ok.json().await.expect("PUT ok json");
    assert_eq!(put_body["saved"], json!(true));
    let saved_cfg: ModelsConfig =
        serde_json::from_value(put_body["config"].clone()).expect("saved config");
    assert_models_config_eq(&saved_cfg, &desired_global);

    // Verify file on disk parses identically and no temp files remain.
    let disk_toml = fs::read_to_string(h.hub_home.join("models.toml"))
        .expect("<hub_home>/models.toml must exist after PUT");
    let parsed_disk: ModelsConfig =
        toml::from_str(&disk_toml).expect("<hub_home>/models.toml must be valid TOML");
    assert_models_config_eq(&parsed_disk, &desired_global);
    for entry in fs::read_dir(&h.hub_home).expect("read_dir hub_home") {
        let name = entry.expect("dir entry").file_name();
        let name_str = name.to_string_lossy();
        assert!(
            !name_str.ends_with(".tmp"),
            "atomic write must not leave temp file '{name_str}' in hub_home"
        );
    }

    // Subsequent GET /api/settings/models returns source == "global", has_global_override == true.
    let after_resp = h
        .client
        .get(h.url("/api/settings/models"))
        .send()
        .await
        .expect("GET after PUT");
    assert_eq!(after_resp.status(), 200);
    let after: Value = after_resp.json().await.expect("after json");
    assert_eq!(after["source"], json!("global"));
    assert_eq!(after["has_global_override"], json!(true));
    let after_global: ModelsConfig =
        serde_json::from_value(after["global_config"].clone()).expect("after global_config");
    let after_eff: ModelsConfig =
        serde_json::from_value(after["effective_config"].clone()).expect("after effective_config");
    assert_models_config_eq(&after_global, &desired_global);
    assert_models_config_eq(&after_eff, &desired_global);

    // Repo A (no repo override) inherits global override; Repo B (has repo override) returns source == "repo"
    // while has_global_override == true.
    let repo_a_settings: Value = h
        .client
        .get(h.url(&format!("/api/settings/models?repo_id={}", repo_a.id)))
        .send()
        .await
        .expect("GET repo_a settings")
        .json()
        .await
        .expect("repo_a settings json");
    assert_eq!(repo_a_settings["source"], json!("global"));
    assert_eq!(repo_a_settings["has_global_override"], json!(true));
    let repo_a_eff: ModelsConfig =
        serde_json::from_value(repo_a_settings["effective_config"].clone())
            .expect("repo_a effective_config");
    assert_models_config_eq(&repo_a_eff, &desired_global);

    let repo_b_settings: Value = h
        .client
        .get(h.url(&format!("/api/settings/models?repo_id={}", repo_b.id)))
        .send()
        .await
        .expect("GET repo_b settings")
        .json()
        .await
        .expect("repo_b settings json");
    assert_eq!(repo_b_settings["source"], json!("repo"));
    assert_eq!(repo_b_settings["has_global_override"], json!(true));
    let repo_b_eff: ModelsConfig =
        serde_json::from_value(repo_b_settings["effective_config"].clone())
            .expect("repo_b effective_config");
    assert_models_config_eq(&repo_b_eff, &repo_b_cfg);

    // 6. GET /api/diagnostics returns full environment, tools, embedded_packs_ok, providers_summary, daemon.
    let providers_val: Value = h
        .client
        .get(h.url("/api/providers"))
        .send()
        .await
        .expect("GET /api/providers")
        .json()
        .await
        .expect("providers json");
    let prov_arr = providers_val["providers"]
        .as_array()
        .expect("providers array");

    let diag_resp = h
        .client
        .get(h.url("/api/diagnostics"))
        .send()
        .await
        .expect("GET /api/diagnostics");
    assert_eq!(diag_resp.status(), 200);
    let diag: Value = diag_resp.json().await.expect("diagnostics json");

    let tools = diag["tools"]
        .as_array()
        .expect("diagnostics.tools must be array");
    assert!(!tools.is_empty(), "diagnostics.tools must not be empty");
    let tool_names: BTreeSet<&str> = tools
        .iter()
        .filter_map(|t| {
            assert!(
                t["available"].is_boolean(),
                "tool entry must have boolean available: {t}"
            );
            t["tool"].as_str().or_else(|| t["name"].as_str())
        })
        .collect();
    for required_tool in ["git", "cargo", "rustfmt", "python3"] {
        assert!(
            tool_names.contains(required_tool),
            "diagnostics.tools missing '{required_tool}'; found: {tool_names:?}"
        );
    }

    assert_eq!(
        diag["embedded_packs_ok"],
        json!(true),
        "diagnostics.embedded_packs_ok must be true"
    );

    let diag_hub_home = diag["hub_home"]
        .as_str()
        .expect("diagnostics.hub_home must be string");
    assert_ne!(diag_hub_home.trim(), "");
    assert_eq!(
        Path::new(diag_hub_home),
        h.hub_home.as_path(),
        "diagnostics.hub_home must report the active hub_home path"
    );

    let binary_path = diag["binary_path"]
        .as_str()
        .expect("diagnostics.binary_path must be string");
    assert!(
        !binary_path.trim().is_empty(),
        "diagnostics.binary_path must be non-empty"
    );

    // Cross-endpoint conservation invariant: providers_summary matches /api/providers counts.
    let summary = &diag["providers_summary"];
    let total = summary["total"]
        .as_u64()
        .expect("providers_summary.total must be u64");
    let installed = summary["installed"]
        .as_u64()
        .expect("providers_summary.installed must be u64");
    let ready = summary["ready"]
        .as_u64()
        .expect("providers_summary.ready must be u64");
    assert_eq!(
        total,
        u64::try_from(prov_arr.len()).expect("len u64"),
        "providers_summary.total must equal /api/providers count"
    );
    let expected_installed = u64::try_from(
        prov_arr
            .iter()
            .filter(|p| p["installed"].as_bool() == Some(true))
            .count(),
    )
    .expect("installed u64");
    let expected_ready = u64::try_from(
        prov_arr
            .iter()
            .filter(|p| p["ready"].as_bool() == Some(true))
            .count(),
    )
    .expect("ready u64");
    assert_eq!(installed, expected_installed);
    assert_eq!(ready, expected_ready);

    // Daemon object schema.
    let daemon = diag["daemon"]
        .as_object()
        .expect("diagnostics.daemon must be an object");
    assert!(
        !daemon
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .is_empty(),
        "daemon.label must be a non-empty string"
    );
    assert!(
        daemon.get("installed").is_some_and(Value::is_boolean),
        "daemon.installed must be bool"
    );
    assert!(
        daemon.get("running").is_some_and(Value::is_boolean),
        "daemon.running must be bool"
    );
    let pid_val = daemon.get("pid").expect("daemon.pid key must be present");
    assert!(
        pid_val.is_null() || pid_val.as_u64().is_some(),
        "daemon.pid must be null or u64, got {pid_val}"
    );
    assert!(
        !daemon
            .get("plist_path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .is_empty(),
        "daemon.plist_path must be a non-empty string"
    );
}

// =========================================================================
// Provider discovery and models.toml precedence, run with stand-ins for every agent tool
// =========================================================================

#[tokio::test]
async fn discover_providers_returns_all_six_harnesses_with_consistent_any_ready() {
    if !isolated::rerun("discover_providers_returns_all_six_harnesses_with_consistent_any_ready") {
        return;
    }
    let catalog = discover_providers().await;
    assert_eq!(catalog.providers.len(), 6);
    let ids: BTreeSet<ProviderId> = catalog.providers.iter().map(|p| p.id).collect();
    for required in ProviderId::ALL {
        assert!(ids.contains(&required), "missing provider {required}");
    }
    assert_eq!(catalog.any_ready, catalog.providers.iter().any(|p| p.ready));
    assert!(catalog.recommended_config.validate().is_ok());
}

#[tokio::test]
async fn resolve_effective_models_config_prefers_repo_then_global_then_auto() {
    if !isolated::rerun("resolve_effective_models_config_prefers_repo_then_global_then_auto") {
        return;
    }
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let hub_home = tmp.path().join("hub-home");
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(repo.join(".swarm")).expect("mkdir .swarm");

    // 1. Neither repo nor global -> Auto (uses discover_providers().recommended_config)
    let (auto_cfg, auto_src) = resolve_effective_models_config(Some(&repo), &hub_home)
        .await
        .expect("auto resolve");
    assert_eq!(auto_src, ModelsConfigSource::Auto);
    assert!(auto_cfg.validate().is_ok());

    let mk_cfg = |d: &str, m: &str| ModelsConfig {
        defaults: RoleModelTarget {
            driver: d.to_owned(),
            provider: d.to_owned(),
            model: m.to_owned(),
            command: Vec::new(),
            reasoning_effort: None,
            billing: None,
            fallbacks: Vec::new(),
        },
        roles: BTreeMap::new(),
        failover: FailoverConfig::default(),
        tools: std::collections::BTreeMap::new(),
        council: swarm_runner::core::council::CouncilConfig::default(),
    };

    // 2. Global exists -> Global
    let global_cfg = mk_cfg("codex", "gpt-5.4");
    save_global_models_config(&hub_home, &global_cfg).expect("save global");

    let (eff, src) = resolve_effective_models_config(Some(&repo), &hub_home)
        .await
        .expect("global resolve");
    assert_eq!(src, ModelsConfigSource::Global);
    assert_eq!(eff, global_cfg);

    // 3. Repo override exists -> Repo wins whole-file
    let repo_cfg = mk_cfg("claude", "opus");
    std::fs::write(
        repo.join(".swarm/models.toml"),
        toml::to_string_pretty(&repo_cfg).expect("encode repo"),
    )
    .expect("write repo models");

    let (eff, src) = resolve_effective_models_config(Some(&repo), &hub_home)
        .await
        .expect("repo resolve");
    assert_eq!(src, ModelsConfigSource::Repo);
    assert_eq!(eff, repo_cfg);

    // 4. Malformed repo models.toml propagates ConfigError::Parse instead of silent fallback
    std::fs::write(repo.join(".swarm/models.toml"), "[[[invalid toml")
        .expect("write malformed repo models");
    let err = resolve_effective_models_config(Some(&repo), &hub_home).await;
    assert!(matches!(err, Err(ConfigError::Parse { .. })));
}
