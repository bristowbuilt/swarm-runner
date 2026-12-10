//! Pure TLA+/TLC formal verification models, parsers, Mermaid converter, and gate rules.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::core::error::CoreError;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormalCheckRun {
    pub spec_path: String,
    pub cfg_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_commit_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    pub distinct_states: u64,
    pub states_generated: u64,
    pub arrow_count: u32,
    pub errors: u32,
    pub falsified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub falsification_detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chart_mmd_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_md: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chart_mmd: Option<String>,
    pub recorded_at_utc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner: Option<String>,
}

impl FormalCheckRun {
    pub fn is_passing(&self) -> bool {
        let has_mmd = self
            .chart_mmd
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        self.errors == 0
            && self.distinct_states > 0
            && self.falsified
            && has_mmd
            && self.chart_mmd_path.is_some()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TlcParsedStats {
    pub states_generated: u64,
    pub distinct_states: u64,
    pub errors: u32,
    pub completed_no_error: bool,
    pub violation_summary: Option<String>,
    pub syntax_or_semantic_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormalGateStatus {
    pub passed: bool,
    pub detail: String,
    pub latest_summary: Option<String>,
}

pub fn validate_repo_rel_file(raw: &str, allowed_exts: &[&str]) -> Result<String, CoreError> {
    let t = raw.trim();
    let b = t.as_bytes();
    let drive = b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':';
    let err = || CoreError::InvalidConfig(format!("invalid repo-relative path '{raw}'"));
    if t.is_empty() || t.contains('\0') || t.starts_with(['/', '\\']) || drive {
        return Err(err());
    }
    let replaced = t.replace('\\', "/");
    let mut norm = replaced.as_str();
    while let Some(rest) = norm.strip_prefix("./") {
        norm = rest;
    }
    if norm.is_empty() || norm.split('/').any(|s| s.is_empty() || s == "..") {
        return Err(err());
    }
    let file = norm.rsplit('/').next().unwrap_or(norm);
    let ext = file.rsplit_once('.').map(|(_, e)| e);
    let ok = allowed_exts.is_empty()
        || ext.is_some_and(|e| {
            allowed_exts
                .iter()
                .any(|a| e.eq_ignore_ascii_case(a.trim_start_matches('.')))
        });
    ok.then(|| norm.to_owned()).ok_or_else(err)
}

pub fn parse_tlc_output(output: &str) -> TlcParsedStats {
    const SYNTAX: &[&str] = &[
        "Parse Error",
        "Semantic errors",
        "Could not parse module",
        "*** Errors:",
        "*** Abort messages:",
        "TLC threw an unexpected exception",
        "Parsing or semantic analysis failed",
    ];
    let (mut st, mut generic) = (TlcParsedStats::default(), None);
    let num = |s: &str| s.split_whitespace().last()?.replace(',', "").parse().ok();
    for line in output.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some((bg, ag)) = line.split_once("states generated")
            && let Some((bd, _)) = ag.split_once("distinct states found")
            && let (Some(g), Some(d)) = (num(bg), num(bd))
        {
            (st.states_generated, st.distinct_states) = (g, d);
        }
        st.completed_no_error |=
            line.contains("Model checking completed. No error has been found.");
        let viol = (line.contains("Invariant ") && line.contains("is violated"))
            || line.contains("Deadlock reached.")
            || line.contains("Temporal properties were violated")
            || (line.contains("Assumption ") && line.contains("is violated"));
        let slot = if SYNTAX.iter().any(|m| line.contains(m)) {
            Some(&mut st.syntax_or_semantic_error)
        } else if viol {
            Some(&mut st.violation_summary)
        } else if line.starts_with("Error:") {
            Some(&mut generic)
        } else {
            None
        };
        if let Some(target) = slot {
            target.get_or_insert_with(|| line.to_owned());
            st.errors = st.errors.saturating_add(1);
        }
    }
    if st.violation_summary.is_none() && st.syntax_or_semantic_error.is_none() {
        st.violation_summary = generic;
    }
    st.completed_no_error &= st.errors == 0;
    st
}

pub fn count_mermaid_arrows(chart_mmd: &str) -> u32 {
    let f = |l: &&str| !l.starts_with("%%") && l.contains("-->");
    u32::try_from(chart_mmd.lines().map(str::trim).filter(f).count()).unwrap_or(u32::MAX)
}

pub fn extract_sync_commit_from_skill_md(content: &str) -> Option<String> {
    let hex = |t: &&str| (7..=40).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_hexdigit());
    for line in content.lines() {
        let Some(pos) = line.to_ascii_lowercase().find("sync commit") else {
            continue;
        };
        let rest = &line[pos + 11..];
        let bt = rest.split('`').skip(1).step_by(2).map(str::trim).find(hex);
        let plain = rest.split(|c: char| !c.is_ascii_alphanumeric()).find(hex);
        if let Some(s) = bt.or(plain) {
            return Some(s.to_owned());
        }
    }
    None
}

pub fn evaluate_formal_runs(runs: &[FormalCheckRun], head: Option<&str>) -> FormalGateStatus {
    let latest = match head {
        Some(h) => runs.iter().rev().find(|r| r.head_sha.as_deref() == Some(h)),
        None => runs.last(),
    };
    let Some(r) = latest else {
        return FormalGateStatus {
            passed: false,
            detail: "No TLC formal model-check run recorded on current HEAD.".to_owned(),
            latest_summary: None,
        };
    };
    let s = format!(
        "{} ({} distinct, {} generated, {} errors, falsified={}, arrows={})",
        r.spec_path, r.distinct_states, r.states_generated, r.errors, r.falsified, r.arrow_count
    );
    let passed = r.is_passing();
    let verb = if passed { "passed" } else { "incomplete" };
    FormalGateStatus {
        passed,
        detail: format!("Formal TLC check {verb} on HEAD: {s}."),
        latest_summary: Some(s),
    }
}

pub fn dot_to_mermaid_statechart(dot: &str, title: Option<&str>) -> String {
    const SKIP: &[&str] = &["//", "#", "digraph", "graph", "node ", "edge "];
    let (mut nodes, mut edges) = (BTreeMap::new(), BTreeSet::new());
    for line in dot.lines().map(|l| l.trim().trim_end_matches(';').trim()) {
        if line.is_empty() || matches!(line, "{" | "}") || SKIP.iter().any(|p| line.starts_with(p))
        {
            continue;
        }
        let (head, attrs) = line
            .split_once('[')
            .map_or((line, None), |(h, a)| (h.trim(), Some(a)));
        let label = attrs.and_then(extract_dot_label);
        if let Some((src, dst)) = head.split_once("->") {
            let (s, d) = (mermaid_id(src), mermaid_id(dst));
            if !s.is_empty() && !d.is_empty() {
                edges.insert((s, d, label));
            }
        } else if !head.contains(['=', '{', '}']) {
            let id = mermaid_id(head);
            if let (false, Some(lbl)) = (id.is_empty(), label) {
                nodes.entry(id).or_insert(lbl);
            }
        }
    }
    let clean = |t: &str| {
        t.replace(['"', '\n', '\r'], " ")
            .replace(':', " -")
            .trim()
            .to_owned()
    };
    let mut out = String::new();
    if let Some(t) = title.map(str::trim).filter(|t| !t.is_empty()) {
        let _ = writeln!(out, "---\ntitle: {}\n---", clean(t));
    }
    out.push_str("stateDiagram-v2\n");
    for (id, lbl) in &nodes {
        let _ = writeln!(out, "    state \"{}\" as {id}", clean(lbl));
    }
    for (s, d, lbl) in &edges {
        let suf = lbl
            .as_deref()
            .map_or(String::new(), |l| format!(" : {}", clean(l)));
        let _ = writeln!(out, "    {s} --> {d}{suf}");
    }
    out
}

fn mermaid_id(raw: &str) -> String {
    let t = raw.trim().trim_matches('"');
    if t.is_empty() {
        return String::new();
    }
    let (pre, body) = match t.strip_prefix('-') {
        Some(rest) => ("s_neg_", rest),
        None if !t.as_bytes()[0].is_ascii_alphabetic() && t.as_bytes()[0] != b'_' => ("s_", t),
        None => ("", t),
    };
    let ok = |c: char| {
        if c.is_ascii_alphanumeric() || c == '_' {
            c
        } else {
            '_'
        }
    };
    format!("{pre}{}", body.chars().map(ok).collect::<String>())
}

fn extract_dot_label(attrs: &str) -> Option<String> {
    let after = attrs[attrs.find("label")? + 5..]
        .trim_start()
        .strip_prefix('=')?;
    let (mut out, mut chars) = (String::new(), after.trim_start().strip_prefix('"')?.chars());
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('n' | 'r' | 'l') => out.push_str("; "),
                Some(esc) => out.push(esc),
                None => break,
            },
            '"' => break,
            _ => out.push(c),
        }
    }
    let clean = out.trim();
    (!clean.is_empty()).then(|| clean.to_owned())
}

/// Parses `"TLC reached <N> states"` (case-insensitive, stripping commas) when `tlc.out` lacks
/// the standard TLC count line.
pub fn parse_report_distinct_states(report_md: &str) -> Option<u64> {
    const NEEDLE: &str = "tlc reached ";
    for line in report_md.lines() {
        let lower = line.to_ascii_lowercase();
        let mut search = lower.as_str();
        while let Some(pos) = search.find(NEEDLE) {
            let after = &search[pos + NEEDLE.len()..];
            let mut parts = after.split_whitespace();
            if let Some(raw_num) = parts.next() {
                let cleaned = raw_num
                    .trim_matches(|c: char| !c.is_ascii_digit())
                    .replace(',', "");
                let (w1, w2) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
                if (w1.starts_with("state") || (w1 == "distinct" && w2.starts_with("state")))
                    && let Ok(n) = cleaned.parse::<u64>()
                {
                    return Some(n);
                }
            }
            search = after;
        }
    }
    None
}

/// Returns a trimmed, bounded excerpt (`max_lines` non-empty lines, `max_chars` chars).
pub fn bounded_diagnostic_excerpt(
    text: &str,
    max_lines: usize,
    max_chars: usize,
) -> Option<String> {
    if max_lines == 0 || max_chars == 0 {
        return None;
    }
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(max_lines)
        .collect();
    (!lines.is_empty()).then(|| truncate_chars(&lines.join("\n"), max_chars))
}

/// Formats a non-empty diagnostic for a failed `statechart` or `TLC` invocation.
pub fn format_formal_failure(
    tool: &str,
    code: Option<i32>,
    stats: &TlcParsedStats,
    raw_cli_output: &str,
    tlc_output: &str,
    report_md: Option<&str>,
) -> String {
    fn ne_trim(s: Option<&str>) -> Option<&str> {
        s.map(str::trim).filter(|v| !v.is_empty())
    }
    const MAX_LINES: usize = 12;
    const MAX_CHARS: usize = 800;
    let code_str = code.map_or_else(|| "signal".to_owned(), |c| c.to_string());
    let structured = ne_trim(stats.syntax_or_semantic_error.as_deref())
        .or_else(|| ne_trim(stats.violation_summary.as_deref()))
        .map(|s| truncate_chars(s, MAX_CHARS));
    let detail = structured.or_else(|| {
        bounded_diagnostic_excerpt(raw_cli_output, MAX_LINES, MAX_CHARS)
            .or_else(|| bounded_diagnostic_excerpt(tlc_output, MAX_LINES, MAX_CHARS))
            .or_else(|| report_md.and_then(|m| bounded_diagnostic_excerpt(m, MAX_LINES, MAX_CHARS)))
    });
    match detail {
        Some(ex) => format!("{tool} failed (exit {code_str}; tool ran, not missing binary): {ex}"),
        None => format!(
            "{tool} failed (exit {code_str}; tool ran, not missing binary) with no diagnostic output"
        ),
    }
}

/// Generates a bounded Mermaid `stateDiagram-v2` summary chart when `statechart` passes TLC
/// cleanly but omits `chart.mmd` due to its 500-state chart budget.
pub fn bounded_summary_mermaid_statechart(
    spec_name: &str,
    stats: &TlcParsedStats,
    report_md: Option<&str>,
) -> String {
    let cleaned_spec = clean_mermaid_label(spec_name);
    let base_title = if cleaned_spec.is_empty() {
        "Spec"
    } else {
        cleaned_spec.as_str()
    };
    let title = truncate_chars(&format!("{base_title} (TLC summary)"), 64);
    let states_label = if stats.states_generated > 0 {
        format!(
            "{} distinct; {} generated",
            stats.distinct_states, stats.states_generated
        )
    } else {
        format!("{} distinct states", stats.distinct_states)
    };
    let rules_label = report_md
        .and_then(extract_rules_that_hold)
        .unwrap_or_else(|| "All checked invariants hold".to_owned());
    let mut out = String::new();
    let _ = writeln!(out, "---\ntitle: {title}\n---");
    out.push_str(
        "stateDiagram-v2\n\
         %% statechart omitted full chart.mmd due to 500-state chart budget; see report.md\n\
             state \"TLC passed cleanly\" as verified\n",
    );
    let _ = writeln!(out, "    state \"{states_label}\" as states");
    let _ = writeln!(out, "    state \"{rules_label}\" as rules");
    out.push_str(
        "    state \"Full graph above 500-state budget\" as budget\n\
             [*] --> verified : TLC passed\n\
             verified --> states : explored\n\
             states --> rules : invariants checked\n\
             rules --> budget : see report.md\n",
    );
    out
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_owned();
    }
    if max_chars <= 3 {
        return s.chars().take(max_chars).collect();
    }
    let end = s
        .char_indices()
        .nth(max_chars - 3)
        .map_or(s.len(), |(i, _)| i);
    format!("{}...", s[..end].trim_end())
}

fn clean_mermaid_label(raw: &str) -> String {
    raw.replace(['"', '\n', '\r'], " ")
        .replace(':', " -")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn contains_bad_ui_tone_word(text: &str) -> bool {
    const BAD: &[&str] = &[
        "break", "breaks", "fail", "failed", "failure", "error", "errors", "deadlock", "invalid",
        "panic", "corrupt", "bad",
    ];
    text.to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|w| BAD.contains(&w) || w.starts_with("violat"))
}

fn extract_rules_that_hold(report_md: &str) -> Option<String> {
    let mut in_section = false;
    let mut items = Vec::new();
    for line in report_md.lines().map(str::trim) {
        if !in_section {
            in_section = line.to_ascii_lowercase().starts_with("## rules that hold");
            continue;
        }
        if line.starts_with('#') {
            break;
        }
        let cleaned = clean_mermaid_label(
            &line
                .trim_start_matches(['-', '*', '+', '>'])
                .replace('`', ""),
        );
        if !cleaned.is_empty() {
            items.push(cleaned);
            if items.len() >= 3 {
                break;
            }
        }
    }
    (!items.is_empty())
        .then(|| truncate_chars(&items.join(", "), 64))
        .filter(|j| !j.is_empty() && !contains_bad_ui_tone_word(j))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_paths_tlc_mermaid_and_gate() {
        let r = validate_repo_rel_file("./specs\\Lock.tla", &["tla"]);
        assert_eq!(r, Ok("specs/Lock.tla".to_owned()));
        for bad in ["", "/a.tla", "C:\\a.tla", "../a.tla", "a/../b.tla", "a.rs"] {
            assert!(validate_repo_rel_file(bad, &["tla"]).is_err(), "{bad:?}");
        }
        let c1 = extract_sync_commit_from_skill_md("- Sync commit: `a1b2c3d4`\n");
        let c2 = extract_sync_commit_from_skill_md("Sync commit: deadbeef12");
        assert_eq!(c1.as_deref(), Some("a1b2c3d4"));
        assert_eq!(c2.as_deref(), Some("deadbeef12"));
        assert_eq!(extract_sync_commit_from_skill_md("Sync commit: none"), None);

        let ok_out = "Model checking completed. No error has been found.\n12,345 states generated, 4,633 distinct states found";
        let ok = parse_tlc_output(ok_out);
        assert!(ok.completed_no_error && ok.errors == 0 && ok.distinct_states == 4_633);
        let v_out =
            "Error: Invariant Safety is violated.\n10 states generated, 5 distinct states found";
        let v = parse_tlc_output(v_out);
        assert!(!v.completed_no_error && v.violation_summary.is_some());
        assert!(v.syntax_or_semantic_error.is_none());
        let s_out =
            "*** Errors: 1\nParse Error in module Foo\nError: Parsing or semantic analysis failed.";
        let syn = parse_tlc_output(s_out);
        assert!(syn.syntax_or_semantic_error.is_some() && syn.violation_summary.is_none());

        let dot = "digraph G {\n -10 [label=\"x=0\\ny=1\"];\n -10 -> 10 [label=\"Go\"];\n}";
        let mmd = dot_to_mermaid_statechart(dot, Some("Lock"));
        assert!(mmd.contains("stateDiagram-v2") && mmd.contains("s_neg_10 --> s_10 : Go"));
        assert_eq!(count_mermaid_arrows(&format!("%% a --> b\n{mmd}")), 1);

        let raw = r#"{"spec_path":"s.tla","cfg_path":"s.cfg","head_sha":"h1","distinct_states":12,"states_generated":40,"arrow_count":1,"errors":0,"falsified":true,"chart_mmd_path":"s.mmd","chart_mmd":"stateDiagram-v2\n a --> b","recorded_at_utc":"2026-12-08T00:00:00Z"}"#;
        let mut run: FormalCheckRun = serde_json::from_str(raw).unwrap_or_else(|_| unreachable!());
        assert!(run.report_md.is_none());
        assert!(evaluate_formal_runs(&[run.clone()], Some("h1")).passed);
        assert!(!evaluate_formal_runs(&[run.clone()], Some("h2")).passed);
        run.falsified = false;
        assert!(!evaluate_formal_runs(&[run], Some("h1")).passed);
    }

    #[test]
    fn formats_failures_parses_report_and_builds_bounded_summary() {
        let empty = TlcParsedStats::default();
        let err = format_formal_failure(
            "statechart",
            Some(2),
            &empty,
            "The view exports default",
            "",
            None,
        );
        assert!(
            err.starts_with("statechart failed (exit 2; tool ran, not missing binary): The view")
        );
        assert!(
            format_formal_failure("statechart", None, &empty, "", "", None).contains("exit signal")
        );
        assert_eq!(
            parse_report_distinct_states("TLC reached 12,345 states."),
            Some(12_345)
        );
        let st = TlcParsedStats {
            states_generated: 2_140,
            distinct_states: 753,
            ..empty
        };
        let mmd =
            bounded_summary_mermaid_statechart("Lock", &st, Some("## Rules that hold\n- TypeOK\n"));
        assert!(mmd.starts_with("---\ntitle: Lock (TLC summary)\n---\nstateDiagram-v2\n"));
        assert_eq!(count_mermaid_arrows(&mmd), 4);
    }
}
