use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use uuid::Uuid;

use crate::core::types::RoleId;

// =========================================================================
// Embedded Built-In Packs (Tier 3 fallback when neither repo nor disk packs exist)
// =========================================================================

const EMBEDDED_ROLE_BUILDER: &str = include_str!("../../packs/roles/builder.md");
const EMBEDDED_ROLE_CHALLENGER: &str = include_str!("../../packs/roles/challenger.md");
const EMBEDDED_ROLE_COORDINATOR: &str = include_str!("../../packs/roles/coordinator.md");
const EMBEDDED_ROLE_MECHANIC: &str = include_str!("../../packs/roles/mechanic.md");
const EMBEDDED_ROLE_QA: &str = include_str!("../../packs/roles/qa.md");
const EMBEDDED_ROLE_REVIEWER: &str = include_str!("../../packs/roles/reviewer.md");
const EMBEDDED_ROLE_SCOUT: &str = include_str!("../../packs/roles/scout.md");
const EMBEDDED_ROLE_SEAM_REVIEWER: &str = include_str!("../../packs/roles/seam-reviewer.md");
const EMBEDDED_ROLE_SPEC_AUTHOR: &str = include_str!("../../packs/roles/spec-author.md");
const EMBEDDED_ROLE_SPEC_CHALLENGER: &str = include_str!("../../packs/roles/spec-challenger.md");
const EMBEDDED_ROLE_TESTER: &str = include_str!("../../packs/roles/tester.md");
const EMBEDDED_ROLE_VISUAL_CRITIC: &str = include_str!("../../packs/roles/visual-critic.md");

const EMBEDDED_ARCH_CLI_LIBRARY: &str =
    include_str!("../../packs/profiles/architectures/cli-library.md");
const EMBEDDED_DOMAIN_ANALYTICS_SIMULATION: &str =
    include_str!("../../packs/profiles/domains/analytics-simulation.md");
const EMBEDDED_DOMAIN_CLI_DEVTOOLS: &str =
    include_str!("../../packs/profiles/domains/cli-devtools.md");
const EMBEDDED_DOMAIN_FRONTEND_UI: &str =
    include_str!("../../packs/profiles/domains/frontend-ui.md");

const EMBEDDED_JIG_HINTS_PYTHON: &str = include_str!("../../packs/jigs/python/prompt-hints.md");
const EMBEDDED_JIG_HINTS_RUST: &str = include_str!("../../packs/jigs/rust/prompt-hints.md");
const EMBEDDED_JIG_HINTS_TYPESCRIPT: &str =
    include_str!("../../packs/jigs/typescript/prompt-hints.md");

const EMBEDDED_JIG_CHECK_PYTHON: &str = include_str!("../../packs/jigs/python/check");
const EMBEDDED_JIG_CHECK_RUST: &str = include_str!("../../packs/jigs/rust/check");
const EMBEDDED_JIG_CHECK_TYPESCRIPT: &str = include_str!("../../packs/jigs/typescript/check");

fn embedded_role_persona(role: RoleId) -> Option<&'static str> {
    match role {
        RoleId::Builder => Some(EMBEDDED_ROLE_BUILDER),
        RoleId::Challenger => Some(EMBEDDED_ROLE_CHALLENGER),
        RoleId::Coordinator => Some(EMBEDDED_ROLE_COORDINATOR),
        RoleId::Mechanic => Some(EMBEDDED_ROLE_MECHANIC),
        RoleId::Qa => Some(EMBEDDED_ROLE_QA),
        RoleId::Reviewer => Some(EMBEDDED_ROLE_REVIEWER),
        RoleId::Scout => Some(EMBEDDED_ROLE_SCOUT),
        RoleId::SeamReviewer => Some(EMBEDDED_ROLE_SEAM_REVIEWER),
        RoleId::SpecAuthor => Some(EMBEDDED_ROLE_SPEC_AUTHOR),
        RoleId::SpecChallenger => Some(EMBEDDED_ROLE_SPEC_CHALLENGER),
        RoleId::Tester => Some(EMBEDDED_ROLE_TESTER),
        RoleId::VisualCritic => Some(EMBEDDED_ROLE_VISUAL_CRITIC),
        RoleId::Helper => None,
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
        _ => None,
    }
}

fn embedded_jig_check_script(jig: &str) -> Option<&'static str> {
    match jig {
        "python" => Some(EMBEDDED_JIG_CHECK_PYTHON),
        "rust" => Some(EMBEDDED_JIG_CHECK_RUST),
        "typescript" => Some(EMBEDDED_JIG_CHECK_TYPESCRIPT),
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

    /// Returns `true` iff every compiled-in role persona, profile, jig hint, and executable
    /// jig check script is present and non-empty.
    pub fn verify_embedded_packs_available() -> bool {
        let roles_ok = [
            RoleId::Builder,
            RoleId::Challenger,
            RoleId::Coordinator,
            RoleId::Mechanic,
            RoleId::Qa,
            RoleId::Reviewer,
            RoleId::Scout,
            RoleId::SeamReviewer,
            RoleId::SpecAuthor,
            RoleId::SpecChallenger,
            RoleId::Tester,
            RoleId::VisualCritic,
        ]
        .into_iter()
        .all(|role| embedded_role_persona(role).is_some_and(|s| !s.trim().is_empty()));

        let profiles_ok = [
            ("architectures", "cli-library"),
            ("domains", "analytics-simulation"),
            ("domains", "cli-devtools"),
            ("domains", "frontend-ui"),
        ]
        .into_iter()
        .all(|(sub, name)| embedded_profile(sub, name).is_some_and(|s| !s.trim().is_empty()));

        let jig_hints_ok = ["python", "rust", "typescript"]
            .into_iter()
            .all(|jig| embedded_jig_hints(jig).is_some_and(|s| !s.trim().is_empty()));

        let jig_scripts_ok = ["python", "rust", "typescript"]
            .into_iter()
            .all(|jig| embedded_jig_check_script(jig).is_some_and(|s| !s.trim().is_empty()));

        roles_ok && profiles_ok && jig_hints_ok && jig_scripts_ok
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

    pub fn load_jig_hints(&self, target: &Path, jigs: &[String]) -> Vec<String> {
        let mut hints = Vec::new();
        for jig in jigs.iter().filter(|j| is_safe_name(j)) {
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
    let script_body = embedded_jig_check_script(jig)?;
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
    if fs::rename(&tmp_path, &dest_path).is_err() {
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
