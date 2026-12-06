use std::fmt;

use serde::{Deserialize, Serialize};

use crate::core::error::CoreError;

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
