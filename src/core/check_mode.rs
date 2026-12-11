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
}
