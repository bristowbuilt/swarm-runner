//! Strict schema-validated verdict salvage for verifier turns that ended in
//! `TurnStatus::Stalled` or `TurnStatus::TimedOut` without an MCP submission.
//!
//! Only `RoleId::Verifier` turns (`DiffReview`, `SpecReview`, `PlanReview`, `BlindJudge`,
//! `TraceAudit`) are ever eligible; `Builder`, `SpecAuthor`, and `Coordinator` turns are
//! strictly excluded. Salvage requires a complete, strictly balanced JSON object at the end of
//! `final_text` (no truncated trailing text), exact deserialization into the lens's reply
//! struct, and valid non-empty `reviewed_files` coverage for file-review lenses.

use serde::de::DeserializeOwned;
use serde_json::Value;
use swarm_core::paths::normalize_repo_path;
use swarm_core::ports::{TurnOutcome, TurnStatus};
use swarm_core::types::{RoleId, VerifierLens};
use swarm_drivers::DriverError;

use crate::prompts::{AuditReply, DiffReviewReply, JudgeReply, PlanReviewReply, SpecVerdictReply};

/// Metadata recorded when a stalled or timed-out verifier turn is salvaged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SalvagedVerdict {
    /// `"salvaged_from_stall"` or `"salvaged_from_timeout"`.
    pub tag: &'static str,
    /// Human-readable audit note recorded on `TurnOutcome::error` / `turn_usage.error_message`.
    pub note: String,
}

/// Attempts to salvage a `TurnStatus::Stalled` or `TurnStatus::TimedOut` verifier turn when no
/// MCP submission was recorded. Returns `Some(SalvagedVerdict)` and upgrades `outcome.status`
/// to `TurnStatus::Completed` only when every strict validation check passes; otherwise leaves
/// `result` untouched so the turn reports `TurnFailed` -> `environment_fault`.
pub(crate) fn try_salvage_verifier_outcome(
    role: RoleId,
    lens: Option<VerifierLens>,
    result: &mut Result<TurnOutcome, DriverError>,
    elapsed_ms: u64,
) -> Option<SalvagedVerdict> {
    if role != RoleId::Verifier {
        return None;
    }
    let lens = lens?;
    let Ok(outcome) = result.as_mut() else {
        return None;
    };
    let tag = match outcome.status {
        TurnStatus::Stalled => "salvaged_from_stall",
        TurnStatus::TimedOut => "salvaged_from_timeout",
        _ => return None,
    };
    if !validate_verifier_reply(lens, &outcome.final_text) {
        return None;
    }
    let prior_error = outcome
        .error
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let note = match prior_error {
        Some(prev) => format!(
            "{tag}: salvaged complete {} verdict ({prev})",
            lens.as_str()
        ),
        None => format!(
            "{tag}: salvaged complete schema-valid {} verdict",
            lens.as_str()
        ),
    };
    outcome.status = TurnStatus::Completed;
    outcome.usage.duration_ms = outcome.usage.duration_ms.max(elapsed_ms);
    outcome.error = Some(note.clone());
    Some(SalvagedVerdict { tag, note })
}

/// Strictly validates that `final_text` ends with a complete, balanced JSON object matching
/// `lens`'s reply schema (and non-empty valid `reviewed_files` for file-review lenses).
pub(crate) fn validate_verifier_reply(lens: VerifierLens, final_text: &str) -> bool {
    let Some(value) = extract_strict_json_object(final_text) else {
        return false;
    };
    match lens {
        VerifierLens::DiffReview => decode_strict::<DiffReviewReply>(value)
            .is_some_and(|r| valid_reviewed_files(&r.reviewed_files)),
        VerifierLens::BlindJudge => decode_strict::<JudgeReply>(value)
            .is_some_and(|r| valid_reviewed_files(&r.reviewed_files)),
        VerifierLens::SpecReview => decode_strict::<SpecVerdictReply>(value)
            .is_some_and(|r| valid_reviewed_files(&r.reviewed_files)),
        VerifierLens::PlanReview => decode_strict::<PlanReviewReply>(value).is_some(),
        VerifierLens::TraceAudit => decode_strict::<AuditReply>(value).is_some(),
    }
}

fn decode_strict<T: DeserializeOwned>(value: Value) -> Option<T> {
    serde_json::from_value::<T>(value).ok()
}

fn valid_reviewed_files(files: &[String]) -> bool {
    !files.is_empty() && files.iter().all(|p| normalize_repo_path(p).is_some())
}

/// Extracts a strictly balanced JSON object at the very end of `text`, rejecting any trailing
/// truncated text, unclosed outer containers, or partial JSON.
pub(crate) fn extract_strict_json_object(text: &str) -> Option<Value> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(before_close) = trimmed.strip_suffix("```") {
        let (_, body) = before_close.rsplit_once("```")?;
        let candidate = strip_json_fence_tag(body).trim();
        if !candidate.starts_with('{') || !candidate.ends_with('}') {
            return None;
        }
        return match serde_json::from_str::<Value>(candidate) {
            Ok(val @ Value::Object(_)) => Some(val),
            _ => None,
        };
    }
    if !trimmed.ends_with('}') {
        return None;
    }
    for (start, _) in trimmed.match_indices('{') {
        if has_unclosed_json_container(&trimmed[..start]) {
            continue;
        }
        if let Ok(val @ Value::Object(_)) = serde_json::from_str::<Value>(&trimmed[start..]) {
            return Some(val);
        }
    }
    None
}

/// True when `prefix` contains an unclosed `{` or `[` outside JSON string literals,
/// indicating a subsequent `{` is nested inside a truncated outer JSON container rather than
/// starting a standalone JSON object after prose.
fn has_unclosed_json_container(prefix: &str) -> bool {
    let mut in_string = false;
    let mut escaped = false;
    let mut brace_depth: usize = 0;
    let mut bracket_depth: usize = 0;
    for ch in prefix.chars() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => brace_depth = brace_depth.saturating_add(1),
            '}' => brace_depth = brace_depth.saturating_sub(1),
            '[' => bracket_depth = bracket_depth.saturating_add(1),
            ']' => bracket_depth = bracket_depth.saturating_sub(1),
            _ => {}
        }
    }
    brace_depth > 0 || bracket_depth > 0
}

fn strip_json_fence_tag(body: &str) -> &str {
    let rest = body.trim_start_matches([' ', '\t']);
    for tag in ["json", "JSON"] {
        if let Some(after) = rest.strip_prefix(tag)
            && after.starts_with(['\n', '\r', ' ', '\t'])
        {
            return after;
        }
    }
    body
}

#[cfg(test)]
mod tests {
    use swarm_core::ports::{TurnOutcome, TurnStatus};
    use swarm_core::types::{RoleId, UsageMetrics, VerifierLens};

    use super::{extract_strict_json_object, try_salvage_verifier_outcome};
    use crate::turn_attempt::format_turn_failure_error;

    fn outcome(status: TurnStatus, text: &str) -> TurnOutcome {
        TurnOutcome {
            session_id: None,
            final_text: text.to_owned(),
            status,
            usage: UsageMetrics::default(),
            error: None,
        }
    }

    #[test]
    fn salvages_diff_review_on_stall_and_timeout() -> Result<(), &'static str> {
        let valid = r#"{"approved": true, "summary": "LGTM", "reviewed_files": ["crates/a.rs"]}"#;
        let mut stalled = Ok(outcome(TurnStatus::Stalled, valid));
        let salvaged = try_salvage_verifier_outcome(
            RoleId::Verifier,
            Some(VerifierLens::DiffReview),
            &mut stalled,
            1200,
        )
        .ok_or("expected DiffReview stall to salvage")?;
        assert_eq!(salvaged.tag, "salvaged_from_stall");
        assert!(salvaged.note.contains("salvaged_from_stall"));
        if let Ok(o) = &stalled {
            assert_eq!(o.status, TurnStatus::Completed);
            assert_eq!(o.usage.duration_ms, 1200);
            assert!(
                o.error
                    .as_deref()
                    .is_some_and(|e| e.contains("salvaged_from_stall"))
            );
        }

        let fenced = format!("Review complete.\n```json\n{valid}\n```");
        let mut timed_out = Ok(outcome(TurnStatus::TimedOut, &fenced));
        let salvaged = try_salvage_verifier_outcome(
            RoleId::Verifier,
            Some(VerifierLens::DiffReview),
            &mut timed_out,
            2500,
        )
        .ok_or("expected DiffReview timeout to salvage")?;
        assert_eq!(salvaged.tag, "salvaged_from_timeout");
        assert!(salvaged.note.contains("salvaged_from_timeout"));
        let colon_prose = format!("Here is my verdict:\n{valid}");
        let mut colon_stalled = Ok(outcome(TurnStatus::Stalled, &colon_prose));
        let salvaged = try_salvage_verifier_outcome(
            RoleId::Verifier,
            Some(VerifierLens::DiffReview),
            &mut colon_stalled,
            1500,
        )
        .ok_or("expected DiffReview after colon-terminated prose to salvage")?;
        assert_eq!(salvaged.tag, "salvaged_from_stall");
        assert!(matches!(colon_stalled, Ok(ref o) if o.status == TurnStatus::Completed));
        Ok(())
    }

    #[test]
    fn salvages_blind_judge_on_stall_and_timeout() {
        let valid = r#"{"findings": [{"severity": "P1", "file_path": "src/a.rs", "summary": "bug"}], "reviewed_files": ["src/a.rs"]}"#;
        let mut stalled = Ok(outcome(TurnStatus::Stalled, valid));
        let salvaged = try_salvage_verifier_outcome(
            RoleId::Verifier,
            Some(VerifierLens::BlindJudge),
            &mut stalled,
            500,
        );
        assert!(salvaged.is_some_and(|s| s.tag == "salvaged_from_stall"));
        assert!(matches!(stalled, Ok(ref o) if o.status == TurnStatus::Completed));

        let clean = r#"{"findings": [], "reviewed_files": ["src/a.rs", "src/b.rs"]}"#;
        let mut timed_out = Ok(outcome(TurnStatus::TimedOut, clean));
        let salvaged = try_salvage_verifier_outcome(
            RoleId::Verifier,
            Some(VerifierLens::BlindJudge),
            &mut timed_out,
            800,
        );
        assert!(salvaged.is_some_and(|s| s.tag == "salvaged_from_timeout"));
        assert!(matches!(timed_out, Ok(ref o) if o.status == TurnStatus::Completed));

        // Colon-terminated prose before unfenced JSON must salvage cleanly.
        let with_colon_prose = format!("Here is my verdict:\n{valid}");
        let mut colon_stalled = Ok(outcome(TurnStatus::Stalled, &with_colon_prose));
        let salvaged = try_salvage_verifier_outcome(
            RoleId::Verifier,
            Some(VerifierLens::BlindJudge),
            &mut colon_stalled,
            600,
        );
        assert!(salvaged.is_some_and(|s| s.tag == "salvaged_from_stall"));
        assert!(matches!(colon_stalled, Ok(ref o) if o.status == TurnStatus::Completed));
    }

    #[test]
    fn rejects_truncated_trailing_missing_fields_and_invalid_reviewed_files() {
        let bad_diff_cases = [
            // Truncated JSON
            r#"{"approved": true, "summary": "ok", "reviewed_files": ["src/a.rs""#,
            // Trailing truncated text after valid JSON
            r#"{"approved": true, "summary": "ok", "reviewed_files": ["src/a.rs"]} wait let me also"#,
            // Nested inside unclosed outer JSON object or array
            r#"{"outer": {"approved": true, "summary": "ok", "reviewed_files": ["src/a.rs"]}"#,
            r#"[{"approved": true, "summary": "ok", "reviewed_files": ["src/a.rs"]}"#,
            // Missing required `approved` field
            r#"{"summary": "ok", "reviewed_files": ["src/a.rs"]}"#,
            // Empty `reviewed_files`
            r#"{"approved": true, "summary": "ok", "reviewed_files": []}"#,
            // Omitted `reviewed_files`
            r#"{"approved": true, "summary": "ok"}"#,
            // Invalid path in `reviewed_files`
            r#"{"approved": true, "summary": "ok", "reviewed_files": ["../etc/passwd"]}"#,
            r#"{"approved": true, "summary": "ok", "reviewed_files": [""]}"#,
        ];
        for text in bad_diff_cases {
            let mut res = Ok(outcome(TurnStatus::Stalled, text));
            assert!(
                try_salvage_verifier_outcome(
                    RoleId::Verifier,
                    Some(VerifierLens::DiffReview),
                    &mut res,
                    100,
                )
                .is_none(),
                "must reject DiffReview text: {text}"
            );
            assert!(matches!(res, Ok(ref o) if o.status == TurnStatus::Stalled));
        }

        let bad_judge_cases = [
            // Missing required `findings`
            r#"{"reviewed_files": ["src/a.rs"]}"#,
            // Empty `reviewed_files`
            r#"{"findings": [], "reviewed_files": []}"#,
            // Truncated finding
            r#"{"findings": [{"severity": "P1", "file_path": "src/a.rs""#,
            // Trailing text after fence
            "```json\n{\"findings\": [], \"reviewed_files\": [\"src/a.rs\"]}\n```\nstill checking",
        ];
        for text in bad_judge_cases {
            let mut res = Ok(outcome(TurnStatus::TimedOut, text));
            assert!(
                try_salvage_verifier_outcome(
                    RoleId::Verifier,
                    Some(VerifierLens::BlindJudge),
                    &mut res,
                    100,
                )
                .is_none(),
                "must reject BlindJudge text: {text}"
            );
            assert!(matches!(res, Ok(ref o) if o.status == TurnStatus::TimedOut));
        }
    }

    #[test]
    fn never_salvages_non_verifier_roles_or_non_stall_timeout_statuses() {
        let valid = r#"{"approved": true, "summary": "ok", "reviewed_files": ["src/a.rs"]}"#;
        for role in [RoleId::Builder, RoleId::SpecAuthor, RoleId::Coordinator] {
            for status in [TurnStatus::Stalled, TurnStatus::TimedOut] {
                let mut res = Ok(outcome(status.clone(), valid));
                assert!(
                    try_salvage_verifier_outcome(
                        role,
                        Some(VerifierLens::DiffReview),
                        &mut res,
                        100,
                    )
                    .is_none(),
                    "must never salvage {role:?} on {status:?}"
                );
                assert!(matches!(res, Ok(ref o) if o.status == status));
            }
        }
        for status in [
            TurnStatus::Cancelled,
            TurnStatus::QuotaExhausted,
            TurnStatus::Failed("crash".to_owned()),
        ] {
            let mut res = Ok(outcome(status.clone(), valid));
            assert!(
                try_salvage_verifier_outcome(
                    RoleId::Verifier,
                    Some(VerifierLens::DiffReview),
                    &mut res,
                    100,
                )
                .is_none()
            );
            assert!(matches!(res, Ok(ref o) if o.status == status));
        }
    }

    #[test]
    fn unparsed_judge_output_warning_is_included_only_for_non_empty_blind_judge_failures() {
        let judge_out = Ok(outcome(TurnStatus::TimedOut, "partial review notes..."));
        let (_, judge_err) =
            format_turn_failure_error(Some(VerifierLens::BlindJudge), "turn-7", &judge_out);
        assert!(judge_err.contains("turn_usage.final_text"));
        assert!(judge_err.contains("Proceed Without Judge"));
        assert!(judge_err.contains("turn-7"));

        let empty_judge = Ok(outcome(TurnStatus::TimedOut, "   "));
        let (_, empty_err) =
            format_turn_failure_error(Some(VerifierLens::BlindJudge), "turn-8", &empty_judge);
        assert!(!empty_err.contains("turn_usage.final_text"));

        let builder_out = Ok(outcome(TurnStatus::TimedOut, "partial build notes..."));
        let (_, builder_err) = format_turn_failure_error(None, "turn-9", &builder_out);
        assert!(!builder_err.contains("turn_usage.final_text"));

        assert!(extract_strict_json_object("plain prose").is_none());
    }
}
