use std::fmt;

use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::core::error::CoreError;

/// Normalizes a relative sub-package directory string:
/// trims outer whitespace, converts `\` to `/`, strips leading `./` segments and
/// trailing `/` (while preserving a lone `/` so validation rejects absolute paths),
/// and maps empty or `.` to `None` (repo root).
fn normalize_relative_dir(raw: &str) -> Option<String> {
    let replaced = raw.trim().replace('\\', "/");
    let mut trimmed = replaced.as_str();
    while let Some(rest) = trimmed.strip_prefix("./") {
        trimmed = rest;
    }
    if trimmed.chars().any(|c| c != '/') {
        trimmed = trimmed.trim_end_matches('/');
    }
    if trimmed.is_empty() || trimmed == "." {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Normalizes a git diff path for component-prefix matching against a sub-package dir.
fn normalize_diff_path(raw: &str) -> String {
    let replaced = raw.replace('\\', "/");
    let mut trimmed = replaced.as_str();
    while let Some(rest) = trimmed.strip_prefix("./") {
        trimmed = rest;
    }
    trimmed.trim_end_matches('/').to_owned()
}

/// A configured or auto-detected jig target: either repo-root (`dir: None`)
/// or scoped to a relative sub-package directory (`dir: Some("server")`).
///
/// Deserializes from either a legacy string (`"rust"`) or a table
/// (`{ kind = "typescript", dir = "server" }`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct JigSpec {
    pub kind: String,
    pub dir: Option<String>,
}

impl JigSpec {
    /// Creates a root-scoped jig entry (`dir: None`).
    pub fn root(kind: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            dir: None,
        }
    }

    /// Creates a sub-package jig entry, normalizing relative directory separators
    /// (converting `\` to `/`, stripping leading `./` and trailing `/`, and mapping
    /// empty or `.` to `dir: None`).
    pub fn in_dir(kind: impl Into<String>, dir: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            dir: normalize_relative_dir(&dir.into()),
        }
    }

    /// Validates that `kind` is a safe jig name and `dir` (when present) is a safe
    /// relative path without `..`, absolute roots, drive prefixes, or NUL bytes.
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.kind.is_empty()
            || !self
                .kind
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(CoreError::InvalidConfig(format!(
                "invalid jig kind '{}': must be non-empty ASCII alphanumeric, '-' or '_'",
                self.kind
            )));
        }

        if let Some(dir) = &self.dir {
            if dir.is_empty() {
                return Err(CoreError::InvalidConfig(
                    "invalid jig dir '': empty sub-package directory must be omitted".to_owned(),
                ));
            }
            if dir.bytes().any(|b| b == 0 || b.is_ascii_control()) {
                return Err(CoreError::InvalidConfig(format!(
                    "invalid jig dir '{dir}': must not contain NUL or control characters"
                )));
            }
            if dir.starts_with('/') || dir.starts_with('\\') {
                return Err(CoreError::InvalidConfig(format!(
                    "invalid jig dir '{dir}': absolute paths are not allowed"
                )));
            }
            let bytes = dir.as_bytes();
            if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
                return Err(CoreError::InvalidConfig(format!(
                    "invalid jig dir '{dir}': drive-prefixed paths are not allowed"
                )));
            }
            for seg in dir.split(['/', '\\']) {
                if seg.is_empty() || seg.trim().is_empty() || seg == "." || seg == ".." {
                    return Err(CoreError::InvalidConfig(format!(
                        "invalid jig dir '{dir}': path traversal or empty segments are not allowed"
                    )));
                }
            }
        }

        Ok(())
    }

    /// Formats the report step name: `jig:<kind>` for root, `jig:<kind>@<dir>` for sub-packages.
    pub fn step_name(&self) -> String {
        format!("jig:{self}")
    }
}

impl fmt::Display for JigSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.dir {
            Some(dir) => write!(f, "{}@{dir}", self.kind),
            None => f.write_str(&self.kind),
        }
    }
}

impl AsRef<str> for JigSpec {
    fn as_ref(&self) -> &str {
        self.kind.as_str()
    }
}

impl From<&str> for JigSpec {
    fn from(kind: &str) -> Self {
        Self::root(kind)
    }
}

impl From<String> for JigSpec {
    fn from(kind: String) -> Self {
        Self::root(kind)
    }
}

#[derive(Serialize)]
struct JigSpecTableRef<'a> {
    kind: &'a str,
    dir: &'a str,
}

impl Serialize for JigSpec {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match &self.dir {
            Some(dir) => JigSpecTableRef {
                kind: &self.kind,
                dir,
            }
            .serialize(serializer),
            None => serializer.serialize_str(&self.kind),
        }
    }
}

impl<'de> Deserialize<'de> for JigSpec {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct JigSpecVisitor;

        impl<'de> Visitor<'de> for JigSpecVisitor {
            type Value = JigSpec;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a jig kind string or a { kind, dir? } table")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                let spec = JigSpec::root(value);
                spec.validate().map_err(E::custom)?;
                Ok(spec)
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut kind: Option<String> = None;
                let mut dir: Option<Option<String>> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "kind" => {
                            if kind.is_some() {
                                return Err(de::Error::duplicate_field("kind"));
                            }
                            kind = Some(map.next_value()?);
                        }
                        "dir" => {
                            if dir.is_some() {
                                return Err(de::Error::duplicate_field("dir"));
                            }
                            dir = Some(map.next_value()?);
                        }
                        other => {
                            return Err(de::Error::unknown_field(other, &["kind", "dir"]));
                        }
                    }
                }
                let kind = kind.ok_or_else(|| de::Error::missing_field("kind"))?;
                let spec = match dir.flatten() {
                    Some(raw_dir) => JigSpec::in_dir(kind, raw_dir),
                    None => JigSpec::root(kind),
                };
                spec.validate().map_err(de::Error::custom)?;
                Ok(spec)
            }
        }

        deserializer.deserialize_any(JigSpecVisitor)
    }
}

/// Selects which configured jigs should run given the git diff's changed repo-relative paths.
///
/// - When `changed_files` is `None` or empty, returns all configured `jigs` in original order.
/// - When `changed_files` is non-empty:
///   - A root jig (`dir: None`) is always selected (strictly additive: preserves existing root
///     coverage; repos that want to skip a slow root suite omit it in `[project] jigs`).
///   - A sub-package jig (`dir: Some(d)`) is selected iff at least one changed file lies under `d`
///     (exact match or `"{d}/..."` component prefix after normalizing `\` and leading `./`).
pub fn select_jigs_for_diff(jigs: &[JigSpec], changed_files: Option<&[String]>) -> Vec<JigSpec> {
    let Some(files) = changed_files.filter(|f| !f.is_empty()) else {
        return jigs.to_vec();
    };

    let norm_files: Vec<String> = files.iter().map(|f| normalize_diff_path(f)).collect();

    jigs.iter()
        .filter(
            |jig| match jig.dir.as_deref().and_then(normalize_relative_dir) {
                None => true,
                Some(dir) => {
                    let prefix = format!("{dir}/");
                    norm_files
                        .iter()
                        .any(|file| file == &dir || file.starts_with(&prefix))
                }
            },
        )
        .cloned()
        .collect()
}

/// Extensions treated as pure documentation/assets strictly under `docs/`.
const DOCS_DIR_ALLOWED_EXTENSIONS: &[&str] = &[
    "md", "mdx", "markdown", "txt", "rst", "adoc", "png", "jpg", "jpeg", "gif", "svg", "webp",
];

/// Returns `true` when `path` is a pure documentation file (after normalizing `\` to `/` and
/// stripping leading `./`):
/// - any `*.md` file anywhere in the repo (case-insensitive), or
/// - a file under `docs/` with a pure documentation or image extension (`md`, `mdx`, `markdown`,
///   `txt`, `rst`, `adoc`, `png`, `jpg`, `jpeg`, `gif`, `svg`, `webp`, case-insensitive).
///
/// Code/config files under `docs/` (such as `docs/src/index.tsx`, `docs/conf.py`,
/// `docs/package.json`) and paths that are empty, absolute, or contain `..` traversal segments
/// fail closed (`false`).
pub fn is_docs_only_path(path: &str) -> bool {
    if path.is_empty() || path.trim() != path {
        return false;
    }
    let replaced = path.replace('\\', "/");
    let bytes = replaced.as_bytes();
    if replaced.starts_with('/')
        || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
    {
        return false;
    }
    let mut trimmed = replaced.as_str();
    while let Some(rest) = trimmed.strip_prefix("./") {
        trimmed = rest;
    }
    if trimmed.is_empty() || trimmed.ends_with('/') {
        return false;
    }
    let segments: Vec<&str> = trimmed.split('/').collect();
    if segments
        .iter()
        .any(|seg| seg.is_empty() || *seg == "." || *seg == "..")
    {
        return false;
    }
    let Some(file_name) = segments.last() else {
        return false;
    };
    let Some((stem, raw_ext)) = file_name.rsplit_once('.') else {
        return false;
    };
    if stem.is_empty() || raw_ext.is_empty() {
        return false;
    }
    let ext = raw_ext.to_ascii_lowercase();
    if ext == "md" {
        return true;
    }
    segments.len() >= 2
        && segments[0] == "docs"
        && DOCS_DIR_ALLOWED_EXTENSIONS.contains(&ext.as_str())
}

/// Returns `true` iff `changed_files` is `Some(non_empty)` and every path satisfies
/// [`is_docs_only_path`]. `None` or empty diffs always fail closed (`false`) so heavy code jigs
/// are never skipped when the diff scope is unknown or empty.
pub fn is_docs_only_diff(changed_files: Option<&[String]>) -> bool {
    changed_files
        .is_some_and(|files| !files.is_empty() && files.iter().all(|p| is_docs_only_path(p)))
}

/// Returns `true` for documentation-focused jig kinds (`docs`, `markdown`, `markdownlint`) that
/// should still run on docs-only diffs; all other jig kinds (`rust`, `typescript`, `xcode`,
/// `python`, `swift`, etc.) are treated as code jigs.
pub fn is_doc_jig_kind(kind: &str) -> bool {
    matches!(
        kind.trim().to_ascii_lowercase().as_str(),
        "docs" | "markdown" | "markdownlint"
    )
}

/// Selects configured jigs for a diff with docs-only skip policy and explicit `force` override.
///
/// - When `force == true`, never skips code jigs for docs-only diffs.
/// - When `force == false` and [`is_docs_only_diff(changed_files)`] is `true`, skips all code jigs
///   while retaining any doc-scoped jigs matching [`is_doc_jig_kind`].
/// - Otherwise delegates to [`select_jigs_for_diff`].
pub fn select_jigs_for_diff_with_policy(
    jigs: &[JigSpec],
    changed_files: Option<&[String]>,
    force: bool,
) -> Vec<JigSpec> {
    let selected = select_jigs_for_diff(jigs, changed_files);
    if !force && is_docs_only_diff(changed_files) {
        selected
            .into_iter()
            .filter(|jig| is_doc_jig_kind(&jig.kind))
            .collect()
    } else {
        selected
    }
}

fn strip_ansi_escapes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            let _ = chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

const HOST_PERMISSION_MARKERS: &[&str] = &[
    "permission denied",
    "operation not permitted",
    "eacces",
    "eperm",
    "read-only file system",
    "erofs",
    "access is denied",
];

const HOST_CACHE_PATH_MARKERS: &[&str] = &[
    "deriveddata",
    "modulecache",
    "cargo_target_dir",
    "cargo-target",
    ".cargo",
    "sccache",
    "build-cache",
    "build_cache",
    "library/caches",
    "/var/cache",
    "node_modules/.cache",
    ".next/cache",
    ".build/",
];

/// Returns `true` when a non-zero jig/build output indicates a host build-cache or filesystem
/// permission/environment failure (such as macOS `NSCocoaErrorDomain Code=513`, or
/// `Permission denied` / `Operation not permitted` / `EACCES` / `Access is denied` /
/// `Read-only file system` referencing `DerivedData`, `ModuleCache`, `CARGO_TARGET_DIR`, `.cargo`,
/// `sccache`, or build-cache directories) that cannot be fixed by code edits and must be
/// escalated immediately rather than classified as a code failure.
pub fn is_host_cache_permission_error(output: &str) -> bool {
    if output.is_empty() {
        return false;
    }
    let clean = strip_ansi_escapes(output)
        .replace('\\', "/")
        .to_ascii_lowercase();
    if clean.contains("nscocoaerrordomain")
        && (clean.contains("code=513") || clean.contains("code = 513"))
    {
        return true;
    }
    clean.lines().any(|line| {
        HOST_PERMISSION_MARKERS
            .iter()
            .any(|marker| line.contains(marker))
            && HOST_CACHE_PATH_MARKERS
                .iter()
                .any(|marker| line.contains(marker))
    })
}

/// Returns `true` when `path` lies strictly inside the runtime `.swarm/` metadata directory
/// (never matching `.swarm.toml` or `.swarm_extra/`).
pub fn is_swarm_internal_path(path: &str) -> bool {
    let replaced = path.replace('\\', "/");
    let mut trimmed = replaced.as_str();
    while let Some(rest) = trimmed.strip_prefix("./") {
        trimmed = rest;
    }
    trimmed == ".swarm" || trimmed.starts_with(".swarm/")
}

/// Checkout state of the target repository at swarm launch time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoCheckoutState {
    /// Target directory is not a git working tree.
    NotGitRepo,
    /// Target directory is a git repo with no `HEAD` commit yet.
    UnbornHead,
    /// Target git working tree has a `HEAD` commit and no non-`.swarm/` uncommitted changes.
    Clean,
    /// Target git working tree has a `HEAD` commit and uncommitted changes outside `.swarm/`.
    Dirty,
}

/// Pure inputs deciding whether a swarm launch should isolate into `<run_dir>/worktrees/run-root`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRootIsolationInput<'a> {
    pub checkout_state: RepoCheckoutState,
    pub pr_per_swarm: bool,
    pub current_branch: Option<&'a str>,
    pub base_branch: Option<&'a str>,
}

/// Decision for whether a launch isolates into `<run_dir>/worktrees/run-root` or runs in root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunRootIsolationDecision {
    IsolateRunRoot,
    UseRepoRoot,
}

/// Pure policy deciding whether to isolate a swarm run into `<run_dir>/worktrees/run-root`.
///
/// Isolates when `checkout_state` is [`RepoCheckoutState::Clean`] or [`RepoCheckoutState::Dirty`]
/// and either:
/// - `pr_per_swarm && current_branch == base_branch`, or
/// - `checkout_state == RepoCheckoutState::Dirty` (preventing dirty root checkouts on feature
///   branches or non-PR runs from stalling swarms mid-run or colliding with uncommitted work).
pub fn decide_run_root_isolation(input: &RunRootIsolationInput<'_>) -> RunRootIsolationDecision {
    match input.checkout_state {
        RepoCheckoutState::NotGitRepo | RepoCheckoutState::UnbornHead => {
            RunRootIsolationDecision::UseRepoRoot
        }
        RepoCheckoutState::Dirty => RunRootIsolationDecision::IsolateRunRoot,
        RepoCheckoutState::Clean => {
            if input.pr_per_swarm
                && input.current_branch.is_some()
                && input.current_branch == input.base_branch
            {
                RunRootIsolationDecision::IsolateRunRoot
            } else {
                RunRootIsolationDecision::UseRepoRoot
            }
        }
    }
}

/// Category of launch-time preflight blocker detected at `t=0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaunchPreflightIssueKind {
    DirtyRoot,
    UnwritableBuildCache,
}

/// Structured launch-time preflight blocker returned before a swarm starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchPreflightIssue {
    pub kind: LaunchPreflightIssueKind,
    pub path: String,
    pub detail: String,
}

/// Result of probing a single configured build-cache or `DerivedData` directory for writability.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheWritabilityProbe {
    pub path: String,
    pub writable: bool,
    pub error: Option<String>,
}

/// Pure inputs to [`evaluate_launch_preflight`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchPreflightInput {
    pub isolated_run_root: bool,
    pub dirty_paths: Vec<String>,
    pub cache_probes: Vec<CacheWritabilityProbe>,
}

/// Evaluates launch-time preflight blockers from pure status and cache-writability observations.
///
/// - When `isolated_run_root == false`, any non-`.swarm/` dirty path produces a
///   [`LaunchPreflightIssueKind::DirtyRoot`] blocker.
/// - Regardless of `isolated_run_root`, every non-writable cache probe produces a
///   [`LaunchPreflightIssueKind::UnwritableBuildCache`] blocker.
pub fn evaluate_launch_preflight(input: &LaunchPreflightInput) -> Vec<LaunchPreflightIssue> {
    let mut issues = Vec::new();
    if !input.isolated_run_root {
        let dirty: Vec<&str> = input
            .dirty_paths
            .iter()
            .map(String::as_str)
            .filter(|p| !p.trim().is_empty() && !is_swarm_internal_path(p))
            .collect();
        if let Some(&first) = dirty.first() {
            let preview_limit = 20;
            let preview = dirty
                .iter()
                .take(preview_limit)
                .copied()
                .collect::<Vec<_>>()
                .join(", ");
            let extra = dirty.len().saturating_sub(preview_limit);
            let detail = if extra > 0 {
                format!(
                    "dirty root checkout has {} uncommitted file(s) outside .swarm/: {preview} (+{extra} more); commit/stash them or run in an isolated run-root worktree",
                    dirty.len()
                )
            } else {
                format!(
                    "dirty root checkout has {} uncommitted file(s) outside .swarm/: {preview}; commit/stash them or run in an isolated run-root worktree",
                    dirty.len()
                )
            };
            issues.push(LaunchPreflightIssue {
                kind: LaunchPreflightIssueKind::DirtyRoot,
                path: first.to_owned(),
                detail,
            });
        }
    }

    for probe in &input.cache_probes {
        if !probe.writable {
            let detail = probe
                .error
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map_or_else(
                    || {
                        format!(
                            "configured build cache directory '{}' is not writable",
                            probe.path
                        )
                    },
                    ToOwned::to_owned,
                );
            issues.push(LaunchPreflightIssue {
                kind: LaunchPreflightIssueKind::UnwritableBuildCache,
                path: probe.path.clone(),
                detail,
            });
        }
    }

    issues
}

/// Execution depth for `run_check` and jig verification scripts.
///
/// `Fast` runs rapid inner-loop checks (formatting/typecheck/lint/compile check) during
/// iteration; `Full` runs the complete verification suite (clippy/tests/build) and is
/// mandatory for the `[done]` completion gate and Mechanic merge gate.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckMode {
    Fast,
    #[default]
    Full,
}

impl CheckMode {
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "fast" => Ok(Self::Fast),
            "full" => Ok(Self::Full),
            other => Err(CoreError::InvalidConfig(format!(
                "invalid check mode '{other}': expected 'fast' or 'full'"
            ))),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Full => "full",
        }
    }

    pub const fn is_full(self) -> bool {
        matches!(self, Self::Full)
    }
}

impl fmt::Display for CheckMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Pure check-gate verdict derived from persisted check ledger state and current `HEAD`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckGateVerdict {
    FullPassedOnHead,
    OnlyFastPassedOnHead,
    StaleHead,
    NeverPassed,
}

/// Evaluates whether a passing `Full` check has been recorded on `current_head_sha`.
/// Backward-compatible with legacy ledgers where `last_check_mode` is `None`.
pub fn evaluate_full_check_verdict(
    current_head_sha: Option<&str>,
    last_check_passed: bool,
    last_check_head_sha: Option<&str>,
    last_check_mode: Option<CheckMode>,
    last_full_check_head_sha: Option<&str>,
) -> CheckGateVerdict {
    let sha_matches = |checked: Option<&str>| match (current_head_sha, checked) {
        (Some(cur), Some(c)) => cur == c,
        (None, Some(_)) => true,
        (_, None) => false,
    };
    let legacy_sha_matches = |checked: Option<&str>| match (current_head_sha, checked) {
        (Some(cur), Some(c)) => cur == c,
        (None, _) => true,
        (Some(_), None) => false,
    };

    if sha_matches(last_full_check_head_sha)
        || (last_check_passed
            && last_check_mode != Some(CheckMode::Fast)
            && legacy_sha_matches(last_check_head_sha))
    {
        return CheckGateVerdict::FullPassedOnHead;
    }

    if last_check_passed
        && last_check_mode == Some(CheckMode::Fast)
        && legacy_sha_matches(last_check_head_sha)
    {
        return CheckGateVerdict::OnlyFastPassedOnHead;
    }

    if last_check_passed || last_full_check_head_sha.is_some() {
        CheckGateVerdict::StaleHead
    } else {
        CheckGateVerdict::NeverPassed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jig_spec_validate_rejects_unsafe_paths_and_kinds() {
        for bad in [
            JigSpec::root(""),
            JigSpec::root("   "),
            JigSpec::root("../evil"),
            JigSpec::root("rust/extra"),
            JigSpec::in_dir("rust", "../escape"),
            JigSpec::in_dir("rust", "a/../../b"),
            JigSpec::in_dir("rust", "/etc"),
            JigSpec::in_dir("rust", "/"),
            JigSpec::in_dir("rust", "C:\\Windows"),
            JigSpec::in_dir("rust", "C:relative"),
            JigSpec::in_dir("rust", "server\0bad"),
            JigSpec {
                kind: "rust".to_owned(),
                dir: Some(String::new()),
            },
            JigSpec {
                kind: "rust".to_owned(),
                dir: Some("server/   ".to_owned()),
            },
        ] {
            assert!(
                bad.validate().is_err(),
                "expected invalid JigSpec to fail validation: {bad:?}"
            );
        }
    }

    #[test]
    fn jig_spec_deser_rejects_missing_kind_and_duplicate_fields() {
        assert!(serde_json::from_str::<JigSpec>(r#"{"dir":"server"}"#).is_err());
        assert!(serde_json::from_str::<JigSpec>(r#"{"kind":"rust","path":"engine"}"#).is_err());
        assert!(serde_json::from_str::<JigSpec>(r#"{"kind":"rust","dir":null}"#).is_ok());
    }

    #[test]
    fn host_cache_permission_error_requires_same_line_cooccurrence() {
        // Real build logs mention DerivedData / .build/ / .cargo on build header or stack lines;
        // unrelated app/test failures mentioning "Permission denied" on another line must NOT
        // trigger EnvironmentFailure.
        let xcode_xctest_failure = "\
Building in /Users/dev/Library/Developer/Xcode/DerivedData/MyApp/Build/Products\n\
Test Case 'CameraPermissionsTests.testDenied' failed: expected Permission denied alert";
        assert!(!is_host_cache_permission_error(xcode_xctest_failure));

        let swiftpm_test_failure = "\
Building for debugging...\n\
Linking /repo/.build/arm64-apple-macosx/debug/AppPackageTests.xctest\n\
XCTAssertEqual failed: Operation not permitted";
        assert!(!is_host_cache_permission_error(swiftpm_test_failure));

        let rust_backtrace_failure = "\
   at /Users/dev/.cargo/registry/src/crate-1.0/src/lib.rs:42\n\
test auth::tests::rejects_read ... FAILED: Permission denied";
        assert!(!is_host_cache_permission_error(rust_backtrace_failure));

        // Same-line cache path + permission error and whole-output Code=513 still match.
        assert!(is_host_cache_permission_error(
            "xcodebuild: error: /Users/dev/Library/Developer/Xcode/DerivedData/App/ModuleCache: Permission denied"
        ));
        assert!(is_host_cache_permission_error(
            "Error Domain=NSCocoaErrorDomain\nCode=513"
        ));
    }
}
