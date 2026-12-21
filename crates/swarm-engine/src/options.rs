//! Host-level engine settings (owner-trusted; never read from a repository).

use std::path::{Path, PathBuf};
use std::time::Duration;

use swarm_core::ports::DriverKind;
use swarm_core::types::SandboxMode;
use swarm_drivers::recovery::RecoveryPolicy;
use swarm_git::WorkspaceRoot;

use crate::error::EngineError;

/// Default time limit for one agent turn.
pub(crate) const DEFAULT_TURN_TIMEOUT: Duration = Duration::from_secs(45 * 60);
/// Default time limit for one blind-judge turn: a judge reads a diff and answers, it builds
/// nothing, so it never needs a builder's limit.
pub(crate) const DEFAULT_JUDGE_TURN_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// Default inactivity limit: an agent that writes nothing for this long is stalled. Long
/// enough for one silent tool call (a full workspace build or test run).
pub(crate) const DEFAULT_TURN_INACTIVITY_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Engine configuration.
#[derive(Debug, Clone)]
pub struct EngineOptions {
    /// `~/.swarm-runner`: `hub.db`, `runs/<run-id>/run.db`, `runtime-scratch/`.
    pub hub_home: PathBuf,
    /// Where run worktrees live (`~/.swarm-runner/workspaces`).
    pub workspace_root: WorkspaceRoot,
    /// Owner config layer; `None` means `~/.swarm-runner/config.toml`.
    pub global_config_path: Option<PathBuf>,
    /// Drivers with a healthy binary; `None` probes the host at each launch.
    pub available_drivers: Option<Vec<DriverKind>>,
    /// Time limit per agent turn.
    pub turn_timeout: Duration,
    /// Time limit per blind-judge turn (instead of `turn_timeout`).
    pub judge_turn_timeout: Duration,
    /// A turn whose agent writes nothing for this long ends `Stalled` (`Duration::ZERO` = off).
    pub turn_inactivity_timeout: Duration,
    /// Per check command limit (`Duration::ZERO` = the `CheckRunner` default).
    pub check_timeout: Duration,
    pub recovery: RecoveryPolicy,
    /// Spec test command for red tests and locked spec runs; `None` derives it from the jigs.
    pub spec_test_command: Option<Vec<String>>,
    /// Program + args agent CLIs launch as their stdio MCP server; `None` is
    /// `<current exe> mcp-bridge`.
    pub mcp_bridge_command: Option<Vec<String>>,
    /// Resume every unfinished run on open (`true`). Commands that only read or settle state
    /// open with `false`, so they never start (and then kill) agent turns.
    pub resume_runs: bool,
    /// Optional CLI override for verification/check subprocess sandboxing (`--verify-sandbox`).
    pub verify_sandbox_override: Option<SandboxMode>,
}

impl EngineOptions {
    /// Options rooted at `hub_home` (workspaces in `<hub_home>/workspaces`). The process entry
    /// point roots the runtime scratch with [`Self::root_runtime_scratch`], not this
    /// constructor: tests build many options on throw-away homes in one process.
    pub fn new(hub_home: impl Into<PathBuf>) -> Self {
        let hub_home = hub_home.into();
        Self {
            workspace_root: WorkspaceRoot::from_path(hub_home.join("workspaces")),
            hub_home,
            global_config_path: None,
            available_drivers: None,
            turn_timeout: DEFAULT_TURN_TIMEOUT,
            judge_turn_timeout: DEFAULT_JUDGE_TURN_TIMEOUT,
            turn_inactivity_timeout: DEFAULT_TURN_INACTIVITY_TIMEOUT,
            check_timeout: Duration::ZERO,
            recovery: RecoveryPolicy::default(),
            spec_test_command: None,
            mcp_bridge_command: None,
            resume_runs: true,
            verify_sandbox_override: None,
        }
    }

    /// Roots this process's runtime scratch at `<hub_home>/runtime-scratch` (first call wins).
    /// Only a process entry point calls this: one process serves one Hub home.
    pub fn root_runtime_scratch(&self) {
        swarm_sandbox::platform::set_runtime_scratch_hub_home(&self.hub_home);
    }

    /// Options for the owner's real Hub home (`~/.swarm-runner`).
    pub fn default_home() -> Result<Self, EngineError> {
        let home = swarm_sandbox::platform::user_home_dir()
            .ok_or_else(|| EngineError::Preflight("cannot resolve home directory".to_owned()))?;
        Ok(Self::new(home.join(".swarm-runner")))
    }

    pub(crate) fn bridge_command(&self) -> Result<Vec<String>, EngineError> {
        if let Some(cmd) = &self.mcp_bridge_command {
            return Ok(cmd.clone());
        }
        let exe = std::env::current_exe()?;
        Ok(vec![
            exe.to_string_lossy().into_owned(),
            "mcp-bridge".to_owned(),
        ])
    }
}

const PYTHON_TESTS: &str = "if python3 -c \"import pytest\" 2>/dev/null; then exec python3 -m pytest -q; else exec python3 -B -m unittest discover -s . -v; fi";

const RUST_TESTS: [&str; 5] = ["cargo", "test", "--quiet", "--color", "never"];
const NPM_TESTS: [&str; 3] = ["npm", "test", "--silent"];
const GO_TESTS: [&str; 5] = ["go", "test", "-count=1", "-v", "./..."];

fn argv(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

/// `swift test` for the package at `<worktree>` or, failing that, `<worktree>/ios` (the
/// swift jig's discovery order). `--disable-sandbox` avoids macOS's nested `sandbox-exec`
/// ban, and `--config-path` / `--security-path` keep `SwiftPM` config and trust state inside
/// `.build/` so host `~/Library/org.swift.swiftpm` stays read-only while
/// `~/Library/Caches/org.swift.swiftpm` remains active.
fn swift_test_command(worktree: &Path) -> Vec<String> {
    let mut cmd = argv(&["swift", "test", "--disable-sandbox"]);
    if !worktree.join("Package.swift").exists() && worktree.join("ios/Package.swift").exists() {
        cmd.extend(argv(&[
            "--package-path",
            "ios",
            "--config-path",
            "ios/.build/swiftpm-config",
            "--security-path",
            "ios/.build/swiftpm-security",
        ]));
    } else {
        cmd.extend(argv(&[
            "--config-path",
            ".build/swiftpm-config",
            "--security-path",
            ".build/swiftpm-security",
        ]));
    }
    cmd
}

/// The spec test command implied by the run's jigs (first jig with a known runner).
pub(crate) fn default_test_command(jig_ids: &[String], worktree: &Path) -> Option<Vec<String>> {
    jig_ids.iter().find_map(|id| match id.as_str() {
        "rust" => Some(argv(&RUST_TESTS)),
        // Same fallback as `packs/jigs/python/check`: pytest when installed, else unittest.
        "python" => Some(argv(&["sh", "-c", PYTHON_TESTS])),
        "typescript" => Some(argv(&NPM_TESTS)),
        "swift" => Some(swift_test_command(worktree)),
        "go" => Some(argv(&GO_TESTS)),
        _ => None,
    })
}

/// The spec test commands for `paths` (one per language, in first-seen order): `.rs` cargo,
/// `.swift` `swift test`, `.py` pytest/unittest, `.ts`/`.tsx`/`.js`/`.jsx` npm, `.go` `go test`.
/// An `explicit_override` (the owner's `spec_test_command`) always wins; paths in no known
/// language fall back to `fallback` (the jig-implied command).
pub(crate) fn spec_test_commands_for_paths(
    worktree: &Path,
    paths: &[String],
    explicit_override: Option<&[String]>,
    fallback: Option<&[String]>,
) -> Result<Vec<Vec<String>>, EngineError> {
    let mut cmds: Vec<Vec<String>> = Vec::new();
    if explicit_override.is_none() {
        for path in paths {
            let ext = Path::new(path).extension().and_then(|e| e.to_str());
            let cmd = match ext.unwrap_or_default() {
                "rs" => argv(&RUST_TESTS),
                "swift" => swift_test_command(worktree),
                "py" => argv(&["sh", "-c", PYTHON_TESTS]),
                "ts" | "tsx" | "js" | "jsx" => argv(&NPM_TESTS),
                "go" => argv(&GO_TESTS),
                _ => continue,
            };
            if !cmds.contains(&cmd) {
                cmds.push(cmd);
            }
        }
    }
    if cmds.is_empty() {
        let cmd = explicit_override
            .or(fallback)
            .filter(|c| !c.is_empty())
            .ok_or_else(|| {
                EngineError::Preflight("no spec test command for this run".to_owned())
            })?;
        cmds.push(cmd.to_vec());
    }
    Ok(cmds)
}

#[cfg(test)]
mod tests {
    use super::{default_test_command, spec_test_commands_for_paths};
    use crate::error::EngineError;

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn spec_test_commands_follow_the_test_file_languages() -> Result<(), EngineError> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let cargo = v(&["cargo", "test", "--quiet", "--color", "never"]);
        let swift = v(&[
            "swift",
            "test",
            "--disable-sandbox",
            "--config-path",
            ".build/swiftpm-config",
            "--security-path",
            ".build/swiftpm-security",
        ]);
        let ios = v(&[
            "swift",
            "test",
            "--disable-sandbox",
            "--package-path",
            "ios",
            "--config-path",
            "ios/.build/swiftpm-config",
            "--security-path",
            "ios/.build/swiftpm-security",
        ]);
        let paths = v(&["tests/a.rs", "Tests/A.swift", "tests/b.rs", "Tests/B.swift"]);
        let fallback = v(&["make", "test"]);

        // No package manifest at all: plain `swift test`.
        let none = spec_test_commands_for_paths(root, &paths, None, Some(&fallback))?;
        assert_eq!(none, vec![cargo.clone(), swift.clone()]);

        std::fs::create_dir_all(root.join("ios"))?;
        std::fs::write(root.join("ios/Package.swift"), "")?;
        let nested = spec_test_commands_for_paths(root, &paths[1..2], None, None)?;
        assert_eq!(nested, vec![ios.clone()]);
        assert_eq!(default_test_command(&v(&["swift"]), root), Some(ios));

        std::fs::write(root.join("Package.swift"), "")?;
        let rooted = spec_test_commands_for_paths(root, &paths[1..2], None, None)?;
        assert_eq!(rooted, vec![swift.clone()]);
        assert_eq!(default_test_command(&v(&["swift"]), root), Some(swift));

        // Unknown languages use the jig command; an explicit command always wins.
        let other = spec_test_commands_for_paths(root, &v(&["t/a.sh"]), None, Some(&fallback))?;
        assert_eq!(other, vec![fallback.clone()]);
        let explicit = v(&["sh", "-c", "true"]);
        let forced = spec_test_commands_for_paths(root, &paths, Some(&explicit), Some(&fallback))?;
        assert_eq!(forced, vec![explicit]);
        assert!(spec_test_commands_for_paths(root, &paths, Some(&[]), None).is_err());
        assert!(spec_test_commands_for_paths(root, &[], None, None).is_err());
        Ok(())
    }

    #[test]
    fn default_test_command_routes_go_jig() -> Result<(), EngineError> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let go_cmd = v(&["go", "test", "-count=1", "-v", "./..."]);

        assert_eq!(
            default_test_command(&v(&["go"]), root),
            Some(go_cmd.clone())
        );
        assert_eq!(
            default_test_command(&v(&["unknown", "go"]), root),
            Some(go_cmd)
        );
        assert_eq!(default_test_command(&v(&["unknown"]), root), None);
        Ok(())
    }

    #[test]
    fn spec_test_commands_for_paths_routes_go_files() -> Result<(), EngineError> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let cargo = v(&["cargo", "test", "--quiet", "--color", "never"]);
        let go_cmd = v(&["go", "test", "-count=1", "-v", "./..."]);
        let fallback = v(&["make", "test"]);

        // Single and repeated `.go` paths map to `go test` and deduplicate.
        let single =
            spec_test_commands_for_paths(root, &v(&["pkg/foo_test.go"]), None, Some(&fallback))?;
        assert_eq!(single, vec![go_cmd.clone()]);

        let deduped = spec_test_commands_for_paths(
            root,
            &v(&["pkg/a_test.go", "cmd/b_test.go", "internal/c.go"]),
            None,
            Some(&fallback),
        )?;
        assert_eq!(deduped, vec![go_cmd.clone()]);

        // Preserves first-seen multi-language order (e.g. `.rs` + `.go` and `.go` + `.rs`).
        let rs_then_go = spec_test_commands_for_paths(
            root,
            &v(&["tests/a.rs", "pkg/a_test.go", "tests/b.rs", "pkg/b_test.go"]),
            None,
            Some(&fallback),
        )?;
        assert_eq!(rs_then_go, vec![cargo.clone(), go_cmd.clone()]);

        let go_then_rs = spec_test_commands_for_paths(
            root,
            &v(&["pkg/a_test.go", "tests/a.rs"]),
            None,
            Some(&fallback),
        )?;
        assert_eq!(go_then_rs, vec![go_cmd.clone(), cargo]);

        // Explicit override always wins over `.go` paths and fallback.
        let explicit = v(&["go", "test", "./pkg/..."]);
        let forced = spec_test_commands_for_paths(
            root,
            &v(&["pkg/a_test.go"]),
            Some(&explicit),
            Some(&fallback),
        )?;
        assert_eq!(forced, vec![explicit]);

        // Empty explicit override without fallback fails cleanly.
        assert!(
            spec_test_commands_for_paths(root, &v(&["pkg/a_test.go"]), Some(&[]), None).is_err()
        );
        Ok(())
    }
}
