use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::core::error::CoreError;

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
        let _ = (kind.into(), dir.into());
        todo!("GH #39: normalize sub-package jig directory")
    }

    /// Validates that `kind` is a safe jig name and `dir` (when present) is a safe
    /// relative path without `..`, absolute roots, drive prefixes, or NUL bytes.
    pub fn validate(&self) -> Result<(), CoreError> {
        todo!("GH #39: validate JigSpec kind and relative dir")
    }

    /// Formats the report step name: `jig:<kind>` for root, `jig:<kind>@<dir>` for sub-packages.
    pub fn step_name(&self) -> String {
        todo!("GH #39: format JigSpec step name")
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

impl Serialize for JigSpec {
    fn serialize<S: Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
        todo!("GH #39: serialize JigSpec as string (root) or {{ kind, dir }} table (sub-package)")
    }
}

impl<'de> Deserialize<'de> for JigSpec {
    fn deserialize<D: Deserializer<'de>>(_deserializer: D) -> Result<Self, D::Error> {
        todo!("GH #39: deserialize JigSpec from string or {{ kind, dir }} table")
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
    let _ = (jigs, changed_files);
    todo!("GH #39: select jigs matching diff-touched directories")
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
