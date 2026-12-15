use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use uuid::Uuid;

use crate::core::packs::{BUILTIN_PRINCIPLE_NAMES, principle_names_for_role};
use crate::core::types::{ProofTier, RoleId, WorkflowMode};

// =========================================================================
// Embedded Built-In Packs (Tier 3 fallback when neither repo nor disk packs exist)
// =========================================================================

const EMBEDDED_ROLE_BUILDER: &str = include_str!("../../packs/roles/builder.md");
const EMBEDDED_ROLE_COORDINATOR: &str = include_str!("../../packs/roles/coordinator.md");
const EMBEDDED_ROLE_COUNCIL_JUDGE: &str = include_str!("../../packs/roles/council-judge.md");
const EMBEDDED_ROLE_FORMAL_VERIFIER: &str = include_str!("../../packs/roles/formal-verifier.md");
const EMBEDDED_ROLE_MECHANIC: &str = include_str!("../../packs/roles/mechanic.md");
const EMBEDDED_ROLE_QA: &str = include_str!("../../packs/roles/qa.md");
const EMBEDDED_ROLE_REVIEWER: &str = include_str!("../../packs/roles/reviewer.md");
const EMBEDDED_ROLE_SCOUT: &str = include_str!("../../packs/roles/scout.md");
const EMBEDDED_ROLE_SPEC_AUTHOR: &str = include_str!("../../packs/roles/spec-author.md");
const EMBEDDED_ROLE_SPEC_CHALLENGER: &str = include_str!("../../packs/roles/spec-challenger.md");
const EMBEDDED_ROLE_VISUAL_CRITIC: &str = include_str!("../../packs/roles/visual-critic.md");

const EMBEDDED_PRINCIPLE_PROVE_IT_WORKS: &str =
    include_str!("../../packs/principles/prove-it-works.md");
const EMBEDDED_PRINCIPLE_BUILD_THE_LEVER: &str =
    include_str!("../../packs/principles/build-the-lever.md");
const EMBEDDED_PRINCIPLE_BLAST_RADIUS: &str =
    include_str!("../../packs/principles/blast-radius.md");
const EMBEDDED_PRINCIPLE_VERIFICATION_LEVER: &str =
    include_str!("../../packs/principles/verification-lever.md");
const EMBEDDED_PRINCIPLE_EXPLAIN_THE_NUMBER: &str =
    include_str!("../../packs/principles/explain-the-number.md");
const EMBEDDED_PRINCIPLE_JIG_OPERATOR: &str =
    include_str!("../../packs/principles/jig-operator.md");

const EMBEDDED_ARCH_CLI_LIBRARY: &str =
    include_str!("../../packs/profiles/architectures/cli-library.md");
const EMBEDDED_DOMAIN_ANALYTICS_SIMULATION: &str =
    include_str!("../../packs/profiles/domains/analytics-simulation.md");
const EMBEDDED_DOMAIN_CLI_DEVTOOLS: &str =
    include_str!("../../packs/profiles/domains/cli-devtools.md");
const EMBEDDED_DOMAIN_FRONTEND_UI: &str =
    include_str!("../../packs/profiles/domains/frontend-ui.md");

const BUILTIN_JIG_NAMES: &[&str] = &[
    "python",
    "rust",
    "typescript",
    "openapi",
    "swift",
    "sql-migrations",
];

const EMBEDDED_JIG_HINTS_PYTHON: &str = include_str!("../../packs/jigs/python/prompt-hints.md");
const EMBEDDED_JIG_HINTS_RUST: &str = include_str!("../../packs/jigs/rust/prompt-hints.md");
const EMBEDDED_JIG_HINTS_TYPESCRIPT: &str =
    include_str!("../../packs/jigs/typescript/prompt-hints.md");
const EMBEDDED_JIG_HINTS_OPENAPI: &str = include_str!("../../packs/jigs/openapi/prompt-hints.md");
const EMBEDDED_JIG_HINTS_SWIFT: &str = include_str!("../../packs/jigs/swift/prompt-hints.md");
const EMBEDDED_JIG_HINTS_SQL_MIGRATIONS: &str =
    include_str!("../../packs/jigs/sql-migrations/prompt-hints.md");

const EMBEDDED_JIG_CHECK_PYTHON: &str = include_str!("../../packs/jigs/python/check");
const EMBEDDED_JIG_CHECK_RUST: &str = include_str!("../../packs/jigs/rust/check");
const EMBEDDED_JIG_CHECK_TYPESCRIPT: &str = include_str!("../../packs/jigs/typescript/check");
const EMBEDDED_JIG_CHECK_OPENAPI: &str = include_str!("../../packs/jigs/openapi/check");
const EMBEDDED_JIG_CHECK_SWIFT: &str = include_str!("../../packs/jigs/swift/check");
const EMBEDDED_JIG_CHECK_SQL_MIGRATIONS: &str =
    include_str!("../../packs/jigs/sql-migrations/check");

fn embedded_role_persona(role: RoleId) -> Option<&'static str> {
    match role {
        RoleId::Builder => Some(EMBEDDED_ROLE_BUILDER),
        RoleId::Coordinator => Some(EMBEDDED_ROLE_COORDINATOR),
        RoleId::FormalVerifier => Some(EMBEDDED_ROLE_FORMAL_VERIFIER),
        RoleId::Mechanic => Some(EMBEDDED_ROLE_MECHANIC),
        RoleId::Qa => Some(EMBEDDED_ROLE_QA),
        RoleId::Reviewer => Some(EMBEDDED_ROLE_REVIEWER),
        RoleId::Scout => Some(EMBEDDED_ROLE_SCOUT),
        RoleId::SpecAuthor => Some(EMBEDDED_ROLE_SPEC_AUTHOR),
        RoleId::VisualCritic => Some(EMBEDDED_ROLE_VISUAL_CRITIC),
        RoleId::Helper => None,
    }
}

fn embedded_principle(name: &str) -> Option<&'static str> {
    match name {
        "prove-it-works" => Some(EMBEDDED_PRINCIPLE_PROVE_IT_WORKS),
        "build-the-lever" => Some(EMBEDDED_PRINCIPLE_BUILD_THE_LEVER),
        "blast-radius" => Some(EMBEDDED_PRINCIPLE_BLAST_RADIUS),
        "verification-lever" => Some(EMBEDDED_PRINCIPLE_VERIFICATION_LEVER),
        "explain-the-number" => Some(EMBEDDED_PRINCIPLE_EXPLAIN_THE_NUMBER),
        _ => None,
    }
}

fn embedded_profile(subdir: &str, name: &str) -> Option<&'static str> {
    match (subdir, name) {
        ("architectures", "cli-library") => Some(EMBEDDED_ARCH_CLI_LIBRARY),
        ("domains", "analytics-simulation") => Some(EMBEDDED_DOMAIN_ANALYTICS_SIMULATION),
        ("domains", "cli-devtools") => Some(EMBEDDED_DOMAIN_CLI_DEVTOOLS),
        ("domains", "frontend-ui") => Some(EMBEDDED_DOMAIN_FRONTEND_UI),
        _ => None,
    }
}

fn embedded_jig_hints(jig: &str) -> Option<&'static str> {
    match jig {
        "python" => Some(EMBEDDED_JIG_HINTS_PYTHON),
        "rust" => Some(EMBEDDED_JIG_HINTS_RUST),
        "typescript" => Some(EMBEDDED_JIG_HINTS_TYPESCRIPT),
        "openapi" => Some(EMBEDDED_JIG_HINTS_OPENAPI),
        "swift" => Some(EMBEDDED_JIG_HINTS_SWIFT),
        "sql-migrations" => Some(EMBEDDED_JIG_HINTS_SQL_MIGRATIONS),
        _ => None,
    }
}

fn embedded_jig_check_script(jig: &str) -> Option<&'static str> {
    match jig {
        "python" => Some(EMBEDDED_JIG_CHECK_PYTHON),
        "rust" => Some(EMBEDDED_JIG_CHECK_RUST),
        "typescript" => Some(EMBEDDED_JIG_CHECK_TYPESCRIPT),
        "openapi" => Some(EMBEDDED_JIG_CHECK_OPENAPI),
        "swift" => Some(EMBEDDED_JIG_CHECK_SWIFT),
        "sql-migrations" => Some(EMBEDDED_JIG_CHECK_SQL_MIGRATIONS),
        _ => None,
    }
}

/// A pack name is one plain path segment: no empty, `.`/`..`, separators, or absolute paths.
fn is_safe_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\', '\0'])
        && !Path::new(name).is_absolute()
}

/// Resolves native Roles, Profiles, and Jigs packs with 3-tier precedence:
/// 1. `<target>/.swarm/<kind>/`
/// 2. `<packs_root>/<kind>/` (on disk, if present)
/// 3. Embedded built-in asset compiled into the binary
#[derive(Debug, Clone)]
pub struct PacksLoader {
    packs_root: PathBuf,
}

impl PacksLoader {
    pub fn new(packs_root: PathBuf) -> Self {
        Self { packs_root }
    }

    pub fn default_from_env_or_cwd() -> Self {
        if let Ok(env_root) = std::env::var("SWARM_RUNNER_PACKS") {
            let path = PathBuf::from(env_root);
            if path.is_dir() {
                return Self::new(path);
            }
        }
        let manifest_packs = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("packs");
        if manifest_packs.is_dir() {
            return Self::new(manifest_packs);
        }
        Self::new(PathBuf::from("packs"))
    }

    /// Returns `true` iff every compiled-in role persona, principle playbook, profile, jig hint,
    /// and executable jig check script is present and non-empty.
    pub fn verify_embedded_packs_available() -> bool {
        let roles_ok = [
            RoleId::Builder,
            RoleId::Coordinator,
            RoleId::FormalVerifier,
            RoleId::Mechanic,
            RoleId::Qa,
            RoleId::Reviewer,
            RoleId::Scout,
            RoleId::SpecAuthor,
            RoleId::VisualCritic,
        ]
        .into_iter()
        .all(|role| embedded_role_persona(role).is_some_and(|s| !s.trim().is_empty()))
            && !EMBEDDED_ROLE_COUNCIL_JUDGE.trim().is_empty()
            && !EMBEDDED_ROLE_SPEC_CHALLENGER.trim().is_empty();

        let principles_ok = BUILTIN_PRINCIPLE_NAMES
            .iter()
            .all(|name| embedded_principle(name).is_some_and(|s| !s.trim().is_empty()))
            && !EMBEDDED_PRINCIPLE_JIG_OPERATOR.trim().is_empty();

        let profiles_ok = [
            ("architectures", "cli-library"),
            ("domains", "analytics-simulation"),
            ("domains", "cli-devtools"),
            ("domains", "frontend-ui"),
        ]
        .into_iter()
        .all(|(sub, name)| embedded_profile(sub, name).is_some_and(|s| !s.trim().is_empty()));

        let jig_hints_ok = BUILTIN_JIG_NAMES
            .iter()
            .all(|jig| embedded_jig_hints(jig).is_some_and(|s| !s.trim().is_empty()));

        let jig_scripts_ok = BUILTIN_JIG_NAMES
            .iter()
            .all(|jig| embedded_jig_check_script(jig).is_some_and(|s| !s.trim().is_empty()));

        roles_ok && principles_ok && profiles_ok && jig_hints_ok && jig_scripts_ok
    }

    /// Loads a craft principle playbook with 3-tier precedence:
    /// 1. `<target>/.swarm/principles/<name>.md`
    /// 2. `<self.packs_root>/principles/<name>.md`
    /// 3. Embedded built-in principle
    pub fn load_principle(&self, target: &Path, name: &str) -> Option<String> {
        if !is_safe_name(name) {
            return None;
        }
        let file = format!("{name}.md");
        let candidates = [
            target.join(".swarm/principles").join(&file),
            self.packs_root.join("principles").join(&file),
        ];
        for path in candidates {
            if let Ok(content) = fs::read_to_string(&path) {
                return Some(content);
            }
        }
        embedded_principle(name).map(ToOwned::to_owned)
    }

    /// Resolves all targeted craft playbooks for `(role, workflow_mode, proof_tier)`.
    pub fn load_principles_for_role(
        &self,
        target: &Path,
        role: RoleId,
        workflow_mode: WorkflowMode,
        proof_tier: ProofTier,
    ) -> Vec<String> {
        principle_names_for_role(role, workflow_mode, proof_tier)
            .iter()
            .filter_map(|name| self.load_principle(target, name))
            .collect()
    }

    /// Loads the `jig-operator` craft playbook with 3-tier precedence
    /// (`<target>/.swarm/principles/jig-operator.md` -> `<packs_root>/principles/jig-operator.md` -> embedded).
    pub fn load_jig_operator_playbook(&self, target: &Path) -> Option<String> {
        let candidates = [
            target.join(".swarm/principles/jig-operator.md"),
            self.packs_root.join("principles/jig-operator.md"),
        ];
        for path in candidates {
            if let Ok(content) = fs::read_to_string(&path) {
                return Some(content);
            }
        }
        Some(EMBEDDED_PRINCIPLE_JIG_OPERATOR.to_owned())
    }

    /// Returns `<packs_root>/jigs` when present on disk, or materializes all built-in jigs into
    /// the private embedded jigs root and returns that directory.
    pub fn builtin_jigs_root(&self) -> Option<PathBuf> {
        let disk_jigs = self.packs_root.join("jigs");
        if disk_jigs.is_dir() {
            return Some(disk_jigs);
        }
        for jig in BUILTIN_JIG_NAMES {
            materialize_embedded_jig_script(jig)?;
        }
        private_embedded_jigs_root()
    }

    pub fn load_role_persona(&self, target: &Path, role: RoleId) -> String {
        let filename = format!("{}.md", role.as_str());
        let candidates = [
            target.join(".swarm/roles").join(&filename),
            self.packs_root.join("roles").join(&filename),
        ];
        for path in candidates {
            if let Ok(content) = fs::read_to_string(&path) {
                return content;
            }
        }
        if let Some(embedded) = embedded_role_persona(role) {
            return embedded.to_owned();
        }
        format!(
            "You are `{}`. Act autonomously with full workspace tools, cite `#seq` posts, and verify work objectively.",
            role.as_str()
        )
    }

    /// Loads the dedicated blind council judge persona (`council-judge.md`) with 3-tier
    /// precedence: `<target>/.swarm/roles/council-judge.md` -> `<packs_root>/roles/council-judge.md`
    /// -> embedded `EMBEDDED_ROLE_COUNCIL_JUDGE`.
    pub fn load_council_judge_persona(&self, target: &Path) -> String {
        let candidates = [
            target.join(".swarm/roles/council-judge.md"),
            self.packs_root.join("roles/council-judge.md"),
        ];
        for path in candidates {
            if let Ok(content) = fs::read_to_string(&path) {
                return content;
            }
        }
        EMBEDDED_ROLE_COUNCIL_JUDGE.to_owned()
    }

    /// Loads the dedicated lightweight spec-challenger persona (`spec-challenger.md`) with 3-tier
    /// precedence: `<target>/.swarm/roles/spec-challenger.md` -> `<packs_root>/roles/spec-challenger.md`
    /// -> embedded `EMBEDDED_ROLE_SPEC_CHALLENGER`.
    pub fn load_spec_challenger_persona(&self, target: &Path) -> String {
        let candidates = [
            target.join(".swarm/roles/spec-challenger.md"),
            self.packs_root.join("roles/spec-challenger.md"),
        ];
        for path in candidates {
            if let Ok(content) = fs::read_to_string(&path) {
                return content;
            }
        }
        EMBEDDED_ROLE_SPEC_CHALLENGER.to_owned()
    }

    pub fn load_profile_hints(
        &self,
        target: &Path,
        domains: &[String],
        architecture: Option<&str>,
    ) -> Vec<String> {
        let mut hints = Vec::new();
        for domain in domains {
            if let Some(text) = self.read_profile_file(target, "domains", domain) {
                hints.push(text);
            }
        }
        if let Some(arch) = architecture {
            if let Some(text) = self.read_profile_file(target, "architectures", arch) {
                hints.push(text);
            }
        }
        hints
    }

    pub fn load_jig_hints<S: AsRef<str>>(&self, target: &Path, jigs: &[S]) -> Vec<String> {
        let mut hints = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for jig in jigs.iter().map(AsRef::as_ref).filter(|j| is_safe_name(j)) {
            if !seen.insert(jig) {
                continue;
            }
            let candidates = [
                target.join(".swarm/jigs").join(jig).join("prompt-hints.md"),
                self.packs_root
                    .join("jigs")
                    .join(jig)
                    .join("prompt-hints.md"),
            ];
            let mut found = None;
            for path in candidates {
                if let Ok(content) = fs::read_to_string(&path) {
                    found = Some(content);
                    break;
                }
            }
            if let Some(text) = found.or_else(|| embedded_jig_hints(jig).map(ToOwned::to_owned)) {
                hints.push(text);
            }
        }
        hints
    }

    pub fn resolve_jig_dir(
        &self,
        target: &Path,
        extra_jig_dirs: &[PathBuf],
        jig: &str,
    ) -> Option<PathBuf> {
        if !is_safe_name(jig) {
            return None;
        }
        let local = target.join(".swarm/jigs").join(jig);
        if local.is_dir() {
            return Some(local);
        }
        let builtin = self.packs_root.join("jigs").join(jig);
        if builtin.is_dir() {
            return Some(builtin);
        }
        for extra in extra_jig_dirs {
            let cand = extra.join(jig);
            if cand.is_dir() {
                return Some(cand);
            }
        }
        materialize_embedded_jig_script(jig)
            .and_then(|script| script.parent().map(Path::to_path_buf))
    }

    /// Resolves an executable `<jig>/check` script with strict precedence:
    /// 1. `<target>/.swarm/jigs/<jig>/check`
    /// 2. `<packs_root>/jigs/<jig>/check`
    /// 3. `<extra_jig_dir>/<jig>/check`
    /// 4. Embedded jig check script materialized safely in `std::env::temp_dir()` (never inside `target`).
    pub fn resolve_jig_check_script(
        &self,
        target: &Path,
        extra_jig_dirs: &[PathBuf],
        jig: &str,
    ) -> Option<PathBuf> {
        if !is_safe_name(jig) {
            return None;
        }
        let local = target.join(".swarm/jigs").join(jig).join("check");
        if local.is_file() {
            return Some(local);
        }
        let builtin = self.packs_root.join("jigs").join(jig).join("check");
        if builtin.is_file() {
            return Some(builtin);
        }
        for extra in extra_jig_dirs {
            let cand = extra.join(jig).join("check");
            if cand.is_file() {
                return Some(cand);
            }
        }
        materialize_embedded_jig_script(jig)
    }

    fn read_profile_file(&self, target: &Path, subdir: &str, name: &str) -> Option<String> {
        if !is_safe_name(subdir) || !is_safe_name(name) {
            return None;
        }
        let file = format!("{name}.md");
        let candidates = [
            target.join(".swarm/profiles").join(subdir).join(&file),
            self.packs_root.join("profiles").join(subdir).join(&file),
        ];
        for path in candidates {
            if let Ok(content) = fs::read_to_string(&path) {
                return Some(content);
            }
        }
        embedded_profile(subdir, name).map(ToOwned::to_owned)
    }
}

fn private_embedded_jigs_root() -> Option<PathBuf> {
    static ROOT: OnceLock<Option<PathBuf>> = OnceLock::new();
    ROOT.get_or_init(|| {
        let dir_name = format!(
            "swarm-runner-embedded-jigs-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        );
        let root = std::env::temp_dir().join(dir_name);
        if create_private_dir(&root).is_ok() {
            Some(root)
        } else {
            None
        }
    })
    .clone()
}

#[cfg(unix)]
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    let mut builder = fs::DirBuilder::new();
    builder.mode(0o700);
    builder.create(path)?;
    // Re-apply 0o700 explicitly in case process umask widened/altered anything unexpected.
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    fs::create_dir(path)
}

#[cfg(unix)]
fn ensure_private_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    if !path.is_dir() {
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        if let Err(err) = builder.create(path) {
            if err.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(err);
            }
        }
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn ensure_private_dir(path: &Path) -> std::io::Result<()> {
    fs::create_dir_all(path)
}

fn materialize_embedded_jig_script(jig: &str) -> Option<PathBuf> {
    if !is_safe_name(jig) {
        return None;
    }
    let script_body = embedded_jig_check_script(jig)?.replace("\r\n", "\n");
    let root = private_embedded_jigs_root()?;
    let cache_dir = root.join(jig);
    ensure_private_dir(&cache_dir).ok()?;
    let dest_path = cache_dir.join("check");

    if let Ok(existing) = fs::read_to_string(&dest_path) {
        if existing == script_body {
            ensure_executable_mode(&dest_path);
            return Some(dest_path);
        }
    }

    let tmp_path = cache_dir.join(format!(".check-{}.tmp", Uuid::new_v4()));
    if fs::write(&tmp_path, script_body.as_bytes()).is_err() {
        let _ = fs::remove_file(&tmp_path);
        return None;
    }
    ensure_executable_mode(&tmp_path);
    if crate::adapters::platform::atomic_replace_file(&tmp_path, &dest_path).is_err() {
        let _ = fs::remove_file(&tmp_path);
        // Another concurrent thread may have raced and materialized `dest_path`.
        if dest_path.is_file() {
            return Some(dest_path);
        }
        return None;
    }
    Some(dest_path)
}

#[cfg(unix)]
fn ensure_executable_mode(path: &Path) {
    use std::os::unix::fs::PermissionsExt;

    if let Ok(meta) = fs::metadata(path) {
        let mut perms = meta.permissions();
        if perms.mode() & 0o777 != 0o755 {
            perms.set_mode(0o755);
            let _ = fs::set_permissions(path, perms);
        }
    }
}

#[cfg(not(unix))]
fn ensure_executable_mode(_path: &Path) {}

/// Resolves the council scoring rubric in strict precedence order:
/// 1. configured `council.rubric_path` (repo-relative)
/// 2. `<repo>/.swarm/council-rubric.md`
/// 3. `<repo>/docs/BAKEOFF-RUBRIC.md`
/// 4. Built-in 100-point 7-category default rubric
///
/// Guarantees Rule 5 (Baseline-Delta & Spec-Conflict Rule) is always present in the returned content.
pub fn resolve_council_rubric(
    repo_root: &Path,
    configured_path: Option<&str>,
) -> Result<crate::core::council::ResolvedRubric, crate::adapters::config::ConfigError> {
    use crate::adapters::config::ConfigError;
    use crate::core::council::{
        DEFAULT_RUBRIC_MAX_SCORE, ResolvedRubric, RubricSource, default_council_rubric_categories,
        default_council_rubric_markdown, ensure_rule_5_enforced,
        validate_repo_relative_rubric_path,
    };

    let categories = default_council_rubric_categories();

    if let Some(raw_rel) = configured_path {
        let rel =
            validate_repo_relative_rubric_path(raw_rel).map_err(|err| ConfigError::Invalid {
                reason: err.to_string(),
            })?;
        let full_path = repo_root.join(&rel);
        let raw = fs::read_to_string(&full_path).map_err(|source| ConfigError::Read {
            path: full_path,
            source,
        })?;
        return Ok(ResolvedRubric {
            source: RubricSource::ConfiguredPath,
            path: Some(rel),
            content: ensure_rule_5_enforced(&raw),
            max_score: DEFAULT_RUBRIC_MAX_SCORE,
            categories,
        });
    }

    let swarm_rubric = repo_root.join(".swarm/council-rubric.md");
    if swarm_rubric.is_file() {
        let raw = fs::read_to_string(&swarm_rubric).map_err(|source| ConfigError::Read {
            path: swarm_rubric,
            source,
        })?;
        return Ok(ResolvedRubric {
            source: RubricSource::RepoSwarmRubric,
            path: Some(".swarm/council-rubric.md".to_owned()),
            content: ensure_rule_5_enforced(&raw),
            max_score: DEFAULT_RUBRIC_MAX_SCORE,
            categories,
        });
    }

    let bakeoff_rubric = repo_root.join("docs/BAKEOFF-RUBRIC.md");
    if bakeoff_rubric.is_file() {
        let raw = fs::read_to_string(&bakeoff_rubric).map_err(|source| ConfigError::Read {
            path: bakeoff_rubric,
            source,
        })?;
        return Ok(ResolvedRubric {
            source: RubricSource::RepoBakeoffRubric,
            path: Some("docs/BAKEOFF-RUBRIC.md".to_owned()),
            content: ensure_rule_5_enforced(&raw),
            max_score: DEFAULT_RUBRIC_MAX_SCORE,
            categories,
        });
    }

    Ok(ResolvedRubric {
        source: RubricSource::BuiltinDefault,
        path: None,
        content: ensure_rule_5_enforced(&default_council_rubric_markdown()),
        max_score: DEFAULT_RUBRIC_MAX_SCORE,
        categories,
    })
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "unit tests assert invariants directly"
)]
mod tests {
    use super::*;

    #[test]
    fn verify_embedded_packs_available_returns_true() {
        assert!(PacksLoader::verify_embedded_packs_available());
    }

    #[test]
    fn principle_loading_respects_three_tier_precedence_and_rejects_traversal() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let target = tmp.path().join("target-repo");
        let packs_root = tmp.path().join("packs-root");
        fs::create_dir_all(&target).expect("mkdir target");
        fs::create_dir_all(&packs_root).expect("mkdir packs_root");

        // Tier 3: embedded fallback when neither repo nor packs_root has the file.
        let loader = PacksLoader::new(packs_root.clone());
        let embedded = loader
            .load_principle(&target, "prove-it-works")
            .expect("embedded prove-it-works principle");
        assert!(embedded.contains("Prove It Works"));

        // Path traversal and unknown names are rejected.
        assert!(
            loader
                .load_principle(&target, "../prove-it-works")
                .is_none()
        );
        assert!(loader.load_principle(&target, "a/b").is_none());
        assert!(
            loader
                .load_principle(&target, "nonexistent-principle")
                .is_none()
        );

        // Tier 2: packs_root overrides embedded.
        let packs_principles = packs_root.join("principles");
        fs::create_dir_all(&packs_principles).expect("mkdir packs principles");
        let disk_override = "# Disk Override Principle\n";
        fs::write(packs_principles.join("prove-it-works.md"), disk_override)
            .expect("write disk override");
        assert_eq!(
            loader.load_principle(&target, "prove-it-works").as_deref(),
            Some(disk_override)
        );

        // Tier 1: repo `.swarm/principles/` overrides packs_root and embedded.
        let repo_principles = target.join(".swarm/principles");
        fs::create_dir_all(&repo_principles).expect("mkdir repo principles");
        let repo_override = "# Repo Override Principle\n";
        fs::write(repo_principles.join("prove-it-works.md"), repo_override)
            .expect("write repo override");
        assert_eq!(
            loader.load_principle(&target, "prove-it-works").as_deref(),
            Some(repo_override)
        );
    }

    #[test]
    fn load_principles_for_role_and_formal_verifier_embedded_persona() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let target = tmp.path().join("target-repo");
        fs::create_dir_all(&target).expect("mkdir target");
        let loader = PacksLoader::new(tmp.path().join("missing-packs"));

        let persona = loader.load_role_persona(&target, RoleId::FormalVerifier);
        assert!(persona.contains("Formal Verifier"));
        assert!(persona.contains("run_formal_check"));

        let quick_fix = loader.load_principles_for_role(
            &target,
            RoleId::Builder,
            WorkflowMode::QuickFix,
            ProofTier::Standard,
        );
        assert_eq!(quick_fix, Vec::<String>::new());

        let qa_standard = loader.load_principles_for_role(
            &target,
            RoleId::Qa,
            WorkflowMode::Standard,
            ProofTier::Standard,
        );
        assert_eq!(qa_standard.len(), 3);
        assert!(qa_standard[0].contains("Prove It Works"));
        assert!(qa_standard[1].contains("Verification Lever"));
        assert!(qa_standard[2].contains("Explain the Number"));

        let reviewer_standard = loader.load_principles_for_role(
            &target,
            RoleId::Reviewer,
            WorkflowMode::Standard,
            ProofTier::Standard,
        );
        assert_eq!(reviewer_standard.len(), 2);
        assert!(reviewer_standard[0].contains("Prove It Works"));
        assert!(reviewer_standard[1].contains("Blast Radius"));
    }

    #[test]
    fn materialized_embedded_rust_jig_is_outside_target_and_executable() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let target = tmp.path().join("target-repo");
        fs::create_dir_all(&target).expect("mkdir target");
        let loader = PacksLoader::new(tmp.path().join("missing-packs"));

        let script = loader
            .resolve_jig_check_script(&target, &[], "rust")
            .expect("embedded rust check script");
        assert!(script.is_file());
        assert!(
            !script.starts_with(&target),
            "materialized script must never live inside target repo"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&script).expect("meta").permissions().mode();
            assert_eq!(mode & 0o111, 0o111);
            let jig_dir = script.parent().expect("jig parent dir");
            let jig_dir_mode = fs::metadata(jig_dir)
                .expect("jig dir meta")
                .permissions()
                .mode();
            assert_eq!(
                jig_dir_mode & 0o777,
                0o700,
                "embedded jig cache dir must be 0o700 private"
            );
            let root_dir = jig_dir.parent().expect("root cache dir");
            let root_mode = fs::metadata(root_dir)
                .expect("root meta")
                .permissions()
                .mode();
            assert_eq!(
                root_mode & 0o777,
                0o700,
                "embedded jigs root dir must be 0o700 private"
            );
        }
        assert!(
            loader
                .resolve_jig_check_script(&target, &[], "../rust")
                .is_none()
        );
        assert!(
            loader
                .resolve_jig_check_script(&target, &[], "unknown-jig")
                .is_none()
        );
    }
}
