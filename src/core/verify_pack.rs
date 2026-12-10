//! Pure verification pack models, validators, JSON parsers, and gate evaluation.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::core::error::CoreError;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyPackDescriptor {
    pub name: String,
    pub rel_dir: String,
    pub ctl_rel_path: String,
    pub skill_rel_path: Option<String>,
    pub features: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyPackFeatureResult {
    pub id: String,
    pub passed: bool,
    #[serde(default)]
    pub checks: u32,
    #[serde(default)]
    pub detail: String,
}

#[allow(
    clippy::struct_excessive_bools,
    reason = "persisted JSON record stores four independent verification outcome flags"
)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationPackRun {
    pub pack_name: String,
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    pub passed: bool,
    pub doctor_passed: bool,
    pub teardown_clean: bool,
    pub git_clean: bool,
    pub leaked_processes: u32,
    pub evidence_dir: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub features: Vec<VerifyPackFeatureResult>,
    pub summary: String,
    pub recorded_at_utc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner: Option<String>,
}

impl VerificationPackRun {
    pub fn satisfies_gate(&self, current_head_sha: Option<&str>) -> bool {
        self.passed
            && self.doctor_passed
            && self.teardown_clean
            && self.git_clean
            && self.leaked_processes == 0
            && self.target == "all"
            && current_head_sha.is_none_or(|h| self.head_sha.as_deref() == Some(h))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackGateStatus {
    pub passed: bool,
    pub missing_packs: Vec<String>,
    pub detail: String,
}

pub fn validate_pack_name(name: &str) -> Result<(), CoreError> {
    validate_safe_slug(name, 64, "verification pack name")
}

pub fn validate_verify_target(target: &str) -> Result<String, CoreError> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Ok("all".to_owned());
    }
    validate_safe_slug(trimmed, 128, "verification target")?;
    Ok(trimmed.to_owned())
}

fn validate_safe_slug(value: &str, max_len: usize, label: &str) -> Result<(), CoreError> {
    let b = value.as_bytes();
    let ok = (1..=max_len).contains(&b.len())
        && !value.contains("..")
        && b[0].is_ascii_alphanumeric()
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'));
    ok.then_some(())
        .ok_or_else(|| CoreError::InvalidConfig(format!("invalid {label} '{value}'")))
}

pub fn parse_verify_summary_json(raw: &str) -> Vec<VerifyPackFeatureResult> {
    let Ok(root) = serde_json::from_str::<Value>(raw.trim()) else {
        return Vec::new();
    };
    let mut out = root
        .get("features")
        .map(parse_entry_collection)
        .filter(|entries| !entries.is_empty())
        .or_else(|| root.get("steps").map(parse_entry_collection))
        .unwrap_or_default();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

fn parse_entry_collection(collection: &Value) -> Vec<VerifyPackFeatureResult> {
    let mut out = Vec::new();
    match collection {
        Value::Array(items) => {
            for obj in items.iter().filter_map(Value::as_object) {
                if let Some(id) = first_str(obj, &["id", "name", "slug"]) {
                    out.push(parse_feature(id, obj));
                }
            }
        }
        Value::Object(map) => {
            for (k, val) in map {
                let id = k.trim();
                if id.is_empty() {
                    continue;
                }
                if let Some(obj) = val.as_object() {
                    out.push(parse_feature(id.to_owned(), obj));
                } else if let Some(passed) = val.as_bool() {
                    out.push(VerifyPackFeatureResult {
                        id: id.to_owned(),
                        passed,
                        checks: 0,
                        detail: String::new(),
                    });
                }
            }
        }
        _ => {}
    }
    out
}

fn parse_feature(id: String, obj: &Map<String, Value>) -> VerifyPackFeatureResult {
    let passed = obj
        .get("passed")
        .and_then(Value::as_bool)
        .or_else(|| obj.get("ok").and_then(Value::as_bool))
        .unwrap_or_else(|| {
            obj.get("status").and_then(Value::as_str).is_some_and(|s| {
                s.eq_ignore_ascii_case("pass")
                    || s.eq_ignore_ascii_case("passed")
                    || s.eq_ignore_ascii_case("ok")
            })
        });
    let checks = obj
        .get("checks")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(0);
    let detail = first_str(obj, &["detail", "summary"]).unwrap_or_default();
    VerifyPackFeatureResult {
        id,
        passed,
        checks,
        detail,
    }
}

fn first_str(obj: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|k| {
        let s = obj.get(*k)?.as_str()?.trim();
        (!s.is_empty()).then(|| s.to_owned())
    })
}

pub fn parse_leaked_processes(output: &str) -> Option<u32> {
    let from = |s: &str| {
        serde_json::from_str::<Value>(s)
            .ok()
            .and_then(|v| extract_leaked(&v))
    };
    from(output.trim()).or_else(|| {
        output
            .lines()
            .rev()
            .map(str::trim)
            .filter(|l| l.starts_with('{'))
            .find_map(from)
    })
}

fn extract_leaked(val: &Value) -> Option<u32> {
    let obj = val.as_object()?;
    for key in ["lingeringProcesses", "leaked_processes"] {
        if let Some(n) = obj
            .get(key)
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
        {
            return Some(n);
        }
    }
    obj.values().find_map(extract_leaked)
}

pub fn evaluate_pack_runs(
    discovered_packs: &[String],
    runs: &[VerificationPackRun],
    current_head_sha: Option<&str>,
) -> PackGateStatus {
    let missing_packs: Vec<String> = discovered_packs
        .iter()
        .filter(|pack| {
            !runs
                .iter()
                .rev()
                .find(|r| r.pack_name == **pack)
                .is_some_and(|r| r.satisfies_gate(current_head_sha))
        })
        .cloned()
        .collect();
    let passed = missing_packs.is_empty();
    let detail = if discovered_packs.is_empty() {
        "No verification packs discovered.".to_owned()
    } else if passed {
        format!(
            "All {} verification pack(s) passed cleanly on HEAD.",
            discovered_packs.len()
        )
    } else {
        format!(
            "Verification pack(s) missing clean full (`target=\"all\"`) pass on HEAD: {}.",
            missing_packs.join(", ")
        )
    };
    PackGateStatus {
        passed,
        missing_packs,
        detail,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok_run(pack: &str, head: &str) -> VerificationPackRun {
        let raw = format!(
            r#"{{"pack_name":"{pack}","target":"all","head_sha":"{head}","passed":true,"doctor_passed":true,"teardown_clean":true,"git_clean":true,"leaked_processes":0,"evidence_dir":"out","summary":"ok","recorded_at_utc":"2026-12-08T00:00:00Z"}}"#
        );
        serde_json::from_str(&raw).unwrap_or_else(|_| unreachable!())
    }

    #[test]
    fn validates_names_targets_summaries_and_gate() {
        assert!(validate_pack_name("api_v1-smoke.pack").is_ok());
        for bad in ["", ".", "..", "a..b", "a/b", "a\\b", "a b", "a\0b", "-bad"] {
            assert!(validate_pack_name(bad).is_err(), "{bad:?}");
        }
        assert!(validate_pack_name(&"a".repeat(65)).is_err());
        assert_eq!(validate_verify_target("  ").as_deref(), Ok("all"));
        assert_eq!(
            validate_verify_target("auth-flow").as_deref(),
            Ok("auth-flow")
        );
        assert!(validate_verify_target("foo;rm -rf /").is_err());

        let arr =
            r#"{"features":[{"name":"z","status":"pass","checks":3},{"id":"a","passed":false}]}"#;
        let p = parse_verify_summary_json(arr);
        assert_eq!((p.len(), p[0].id.as_str(), p[0].passed), (2, "a", false));
        assert_eq!((p[1].id.as_str(), p[1].passed, p[1].checks), ("z", true, 3));
        let map = r#"{"features":{"b":{"status":"pass","checks":2},"a":{"passed":true}}}"#;
        let m = parse_verify_summary_json(map);
        assert_eq!((m[0].id.as_str(), m[1].id.as_str()), ("a", "b"));
        let p0 = parse_leaked_processes(r#"{"lingeringProcesses":0}"#);
        let p2 = parse_leaked_processes("x\n{\"leaked_processes\":2}\n");
        assert_eq!(
            (p0, p2, parse_leaked_processes("nope")),
            (Some(0), Some(2), None)
        );

        let packs = vec!["api".to_owned(), "web".to_owned()];
        let mut bad = ok_run("web", "aaa");
        bad.leaked_processes = 1;
        let res = evaluate_pack_runs(&packs, &[ok_run("api", "aaa"), bad], Some("aaa"));
        assert!(!res.passed && res.missing_packs == vec!["web"]);
        let ok = [ok_run("api", "aaa"), ok_run("web", "aaa")];
        assert!(evaluate_pack_runs(&packs, &ok, Some("aaa")).passed);
        assert!(!evaluate_pack_runs(&packs, &ok, Some("bbb")).passed);
    }

    #[test]
    fn parses_steps_fallback_ok_slug_and_features_precedence() {
        let steps_arr = r#"{"steps":[{"name":"login","ok":true,"checks":4},{"slug":"billing-flow","status":"OK","detail":"settled"},{"name":"cleanup","ok":false}]}"#;
        let parsed = parse_verify_summary_json(steps_arr);
        assert_eq!(parsed.len(), 3);
        assert_eq!(
            (
                parsed[0].id.as_str(),
                parsed[0].passed,
                parsed[0].detail.as_str()
            ),
            ("billing-flow", true, "settled")
        );
        assert_eq!(
            (parsed[1].id.as_str(), parsed[1].passed),
            ("cleanup", false)
        );
        assert_eq!(
            (parsed[2].id.as_str(), parsed[2].passed, parsed[2].checks),
            ("login", true, 4)
        );

        let both = r#"{"features":[{"id":"canonical","passed":true}],"steps":[{"name":"ignored","ok":false}]}"#;
        let pref = parse_verify_summary_json(both);
        assert_eq!(pref.len(), 1);
        assert_eq!((pref[0].id.as_str(), pref[0].passed), ("canonical", true));

        let empty_features = r#"{"features":[],"steps":[{"slug":"fallback-step","status":"ok"}]}"#;
        let fb = parse_verify_summary_json(empty_features);
        assert_eq!(fb.len(), 1);
        assert_eq!((fb[0].id.as_str(), fb[0].passed), ("fallback-step", true));

        let steps_map = r#"{"features":null,"steps":{"boot":{"ok":true,"checks":1},"teardown":true,"probe":{"status":"ok"}}}"#;
        let sm = parse_verify_summary_json(steps_map);
        assert_eq!(sm.len(), 3);
        assert_eq!(
            (sm[0].id.as_str(), sm[0].passed, sm[0].checks),
            ("boot", true, 1)
        );
        assert_eq!((sm[1].id.as_str(), sm[1].passed), ("probe", true));
        assert_eq!((sm[2].id.as_str(), sm[2].passed), ("teardown", true));
    }
}
