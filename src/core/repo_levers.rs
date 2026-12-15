use std::collections::BTreeSet;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::core::formal::extract_sync_commit_from_skill_md;

const MAX_DESC: usize = 180;
const MAX_INV_CHARS: usize = 160;
const MAX_INVS: usize = 12;
pub const MAX_JIG_HINTS_CHARS: usize = 1500;

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DiscoveredJigLever {
    pub name: String,
    pub hints_path: String,
    pub has_check: bool,
    pub prompt_hints: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DiscoveredVerifyLever {
    pub name: String,
    pub skill_path: String,
    pub has_ctl: bool,
    pub description: Option<String>,
    pub features: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DiscoveredFormalLever {
    pub skill_path: String,
    pub sync_commit: Option<String>,
    pub spec_files: Vec<String>,
    pub cfg_files: Vec<String>,
    pub invariants: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DiscoveredBenchLever {
    pub name: String,
    pub skill_path: String,
    pub has_bench: bool,
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DiscoveredSpecLever {
    pub slug: String,
    pub path: String,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RepoLeversSummary {
    pub verify_packs: Vec<DiscoveredVerifyLever>,
    pub formal: Option<DiscoveredFormalLever>,
    pub benchmarks: Vec<DiscoveredBenchLever>,
    #[serde(default)]
    pub jigs: Vec<DiscoveredJigLever>,
    #[serde(default)]
    pub specs: Vec<DiscoveredSpecLever>,
    #[serde(default)]
    pub is_greenfield_empty: bool,
}

impl RepoLeversSummary {
    pub fn is_empty(&self) -> bool {
        self.verify_packs.is_empty()
            && self.formal.is_none()
            && self.benchmarks.is_empty()
            && self.jigs.is_empty()
            && self.specs.is_empty()
            && !self.is_greenfield_empty
    }
}

/// Normalizes CRLF line endings to LF, trims leading/trailing whitespace, and caps a repo-local
/// jig's `prompt-hints.md` content to [`MAX_JIG_HINTS_CHARS`] characters.
/// Returns `None` when the trimmed content is empty.
pub fn normalize_jig_prompt_hints(raw: &str) -> Option<String> {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(truncate_chars(trimmed, MAX_JIG_HINTS_CHARS))
}

/// Extracts YAML frontmatter `description:` (stripping surrounding quotes) or the first
/// non-heading, non-empty prose paragraph; normalizes whitespace and caps to 180 chars.
pub fn extract_skill_description(md: &str) -> Option<String> {
    let norm = md.replace("\r\n", "\n");
    let lines: Vec<&str> = norm.trim_start_matches('\u{feff}').lines().collect();
    let mut start = 0;
    if lines.first().is_some_and(|l| l.trim() == "---")
        && let Some(end) = lines[1..]
            .iter()
            .position(|l| matches!(l.trim(), "---" | "..."))
    {
        if let Some(desc) = parse_fm_desc(&lines[1..=end]) {
            return Some(truncate_chars(&desc, MAX_DESC));
        }
        start = end + 2;
    }
    let (mut fence, mut para) = (false, Vec::new());
    for t in lines[start..].iter().map(|l| l.trim()) {
        if t.starts_with("```") || t.starts_with("~~~") {
            if !para.is_empty() {
                break;
            }
            fence = !fence;
            continue;
        }
        if fence {
            continue;
        }
        let skip = t.is_empty()
            || t.starts_with(['#', '|'])
            || t.starts_with("<!--")
            || is_rule_or_list(t);
        if skip {
            if !para.is_empty() {
                break;
            }
        } else {
            let line = t.trim_start_matches('>').trim();
            if !line.is_empty() {
                para.push(line);
            }
        }
    }
    let joined = normalize_ws(&para.join(" "));
    (!joined.is_empty()).then(|| truncate_chars(&joined, MAX_DESC))
}

fn parse_fm_desc(fm: &[&str]) -> Option<String> {
    let pos = fm.iter().position(|l| {
        !l.starts_with([' ', '\t'])
            && l.trim_start()
                .split_once(':')
                .is_some_and(|(k, _)| k.trim().eq_ignore_ascii_case("description"))
    })?;
    let rest = fm[pos].split_once(':')?.1.trim();
    let mut parts = Vec::new();
    if !rest.is_empty() && !matches!(rest, "|" | ">" | "|-" | ">-" | "|+" | ">+") {
        let q = rest.len() >= 2
            && ((rest.starts_with('"') && rest.ends_with('"'))
                || (rest.starts_with('\'') && rest.ends_with('\'')));
        let unquoted = if q { &rest[1..rest.len() - 1] } else { rest };
        parts.push(unquoted);
    }
    parts.extend(
        fm[pos + 1..]
            .iter()
            .take_while(|l| l.starts_with([' ', '\t']))
            .map(|l| l.trim())
            .filter(|t| !t.is_empty()),
    );
    let joined = normalize_ws(&parts.join(" "));
    (!joined.is_empty()).then_some(joined)
}

/// Extracts `Sync commit` via `crate::core::formal::extract_sync_commit_from_skill_md` and
/// up to 12 invariant/property summaries from markdown tables or bullet items.
pub fn extract_formal_lever_summary(md: &str) -> (Option<String>, Vec<String>) {
    let sync = extract_sync_commit_from_skill_md(md);
    let norm = md.replace("\r\n", "\n");
    let lines: Vec<&str> = norm.lines().collect();
    let (mut invs, mut seen) = (Vec::new(), BTreeSet::new());
    let (mut fence, mut in_sec, mut i) = (false, false, 0);
    let clean = |r: &str| normalize_ws(&r.replace('`', "").replace("**", ""));
    while i < lines.len() && invs.len() < MAX_INVS {
        let t = lines[i].trim();
        if t.starts_with("```") || t.starts_with("~~~") {
            fence = !fence;
        } else if !fence && t.starts_with('#') {
            in_sec = mentions_inv(t.trim_start_matches('#'));
        } else if !fence
            && i + 1 < lines.len()
            && is_table_sep(lines[i + 1].trim())
            && let Some(col) = table_cells(t).iter().position(|h| mentions_inv(h))
        {
            i += 2;
            while i < lines.len() && invs.len() < MAX_INVS && lines[i].contains('|') {
                let cells = table_cells(lines[i]);
                let name = cells.get(col).map(|c| clean(c)).unwrap_or_default();
                let desc = cells.get(col + 1).map(|c| clean(c)).unwrap_or_default();
                if !name.is_empty() {
                    let s = if desc.is_empty() {
                        name
                    } else {
                        format!("{name}: {desc}")
                    };
                    push_inv(&mut invs, &mut seen, &s);
                }
                i += 1;
            }
            continue;
        } else if !fence
            && let Some(body) = strip_list_marker(t)
            && (in_sec || mentions_inv(body))
        {
            push_inv(&mut invs, &mut seen, &clean(body));
        }
        i += 1;
    }
    (sync, invs)
}

/// Formats discovered repository verification, formal, and benchmark levers into an Advisor
/// boot-context section. Returns an empty string when `levers.is_empty()`.
pub fn format_repo_levers_context(levers: &RepoLeversSummary) -> String {
    if levers.is_empty() {
        return String::new();
    }
    let opt = |v: Option<&str>| {
        v.filter(|s| !s.is_empty())
            .map_or(String::new(), |s| format!(": {s}"))
    };
    let list = |v: &[String], p: &str| {
        if v.is_empty() {
            String::new()
        } else {
            format!("{p}{}", v.join(", "))
        }
    };
    let mut out = String::from("## Existing Repository Verification, Formal & Benchmark Levers\n");
    if !levers.verify_packs.is_empty() {
        out.push_str("\n### Verification Packs\n");
        for p in &levers.verify_packs {
            let ctl = if p.has_ctl { "executable" } else { "missing" };
            let d = opt(p.description.as_deref());
            let f = list(&p.features, " | `features/`: ");
            let _ = writeln!(
                out,
                "- **{}** (`{}`, `ctl`: {ctl}){d}{f}",
                p.name, p.skill_path
            );
        }
    }
    if let Some(f) = &levers.formal {
        out.push_str("\n### Formal Model\n");
        let sync = f
            .sync_commit
            .as_deref()
            .map_or("unknown".to_owned(), |s| format!("`{s}`"));
        let sp = list(&f.spec_files, " | `.tla`: ");
        let cf = list(&f.cfg_files, " | `.cfg`: ");
        let _ = writeln!(
            out,
            "- **Formal spec** (`{}`, sync commit: {sync}){sp}{cf}",
            f.skill_path
        );
        for inv in &f.invariants {
            let _ = writeln!(out, "  - {inv}");
        }
    }
    if !levers.benchmarks.is_empty() {
        out.push_str("\n### Benchmarks\n");
        for b in &levers.benchmarks {
            let bin = if b.has_bench { "executable" } else { "missing" };
            let d = opt(b.description.as_deref());
            let _ = writeln!(
                out,
                "- **{}** (`{}`, `bench`: {bin}){d}",
                b.name, b.skill_path
            );
        }
    }
    if !levers.jigs.is_empty() {
        out.push_str("\n### Repo-Local Jigs\n");
        for j in &levers.jigs {
            let chk = if j.has_check { "executable" } else { "missing" };
            let _ = writeln!(out, "- **{}** (`{}`, `check`: {chk})", j.name, j.hints_path);
            if let Some(hints) = j
                .prompt_hints
                .as_deref()
                .and_then(normalize_jig_prompt_hints)
            {
                for line in hints.lines() {
                    if line.trim().is_empty() {
                        out.push('\n');
                    } else {
                        let _ = writeln!(out, "  {line}");
                    }
                }
            }
        }
    }
    append_spec_and_greenfield_levers(&mut out, levers);
    out.push_str(
        "\n### Advisor Lever Guidance\n\
         - Surface matching existing levers to the user so prior verification, formal, and benchmark investments stay active across runs.\n\
         - Weave running and maintaining matching levers (updating `SKILL.md`, `features/*.md`, formal specs/`Sync commit`, or benchmark harnesses) into `propose_swarm_brief` goals and `locked_decisions`.\n\
         - Follow repo-local `.swarm/jigs/*/prompt-hints.md` rules (e.g., frozen paths or repo conventions) when scoping `propose_swarm_brief` goals and `locked_decisions`.\n\
         - Set `benchmark_required: true` in `propose_swarm_brief` (or `update_swarm_brief`) on performance-critical briefs or work touching `.swarm/bench/`.\n",
    );
    out
}

fn append_spec_and_greenfield_levers(out: &mut String, levers: &RepoLeversSummary) {
    if levers.is_greenfield_empty {
        out.push_str("\n### Greenfield Repository\n- No source files yet (greenfield). Guide the owner through the Blueprint Workshop (`propose_blueprint`) first.\n");
    }
    if !levers.specs.is_empty() {
        out.push_str("\n### Architecture Specs\n");
        for s in &levers.specs {
            let _ = writeln!(out, "- **{}** (`{}`, slug: `{}`)", s.title, s.path, s.slug);
        }
    }
}

fn push_inv(out: &mut Vec<String>, seen: &mut BTreeSet<String>, raw: &str) {
    let item = truncate_chars(raw, MAX_INV_CHARS);
    if out.len() < MAX_INVS && !item.is_empty() && seen.insert(item.to_ascii_lowercase()) {
        out.push(item);
    }
}

fn mentions_inv(s: &str) -> bool {
    let low = s.to_ascii_lowercase();
    low.contains("invariant") || low.contains("propert")
}

fn table_cells(line: &str) -> Vec<&str> {
    let trimmed = line.trim().trim_matches('|');
    trimmed.split('|').map(str::trim).collect()
}

fn is_table_sep(line: &str) -> bool {
    let cells = table_cells(line);
    let ok = |c: &&str| {
        !c.is_empty() && c.contains('-') && c.bytes().all(|b| matches!(b, b'-' | b':' | b' '))
    };
    line.contains('-') && line.contains('|') && !cells.is_empty() && cells.iter().all(ok)
}

fn is_rule_or_list(line: &str) -> bool {
    let c: String = line.chars().filter(|ch| !ch.is_whitespace()).collect();
    let rule = c.len() >= 3 && b"-*_".iter().any(|&ch| c.bytes().all(|b| b == ch));
    rule || strip_list_marker(line).is_some()
}

fn strip_list_marker(line: &str) -> Option<&str> {
    if let Some(r) = ["- ", "* ", "+ "].iter().find_map(|p| line.strip_prefix(p)) {
        return Some(r.trim());
    }
    let n = line.bytes().take_while(u8::is_ascii_digit).count();
    let rest = (n > 0).then(|| &line[n..])?;
    rest.strip_prefix(". ")
        .or_else(|| rest.strip_prefix(") "))
        .map(str::trim)
}

fn normalize_ws(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_owned();
    }
    if max <= 3 {
        return s.chars().take(max).collect();
    }
    let end = s.char_indices().nth(max - 3).map_or(s.len(), |(i, _)| i);
    format!("{}...", s[..end].trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_formats_repo_levers() {
        let fm = "---\nname: web\ndescription: \"Drives   the live hub UI.\"\n---\n# H\nBody.\n";
        assert_eq!(
            extract_skill_description(fm).as_deref(),
            Some("Drives the live hub UI.")
        );
        let prose = "# Pack\n\n## Overview\nDrives the CLI\nin a clean dir.\n\n- Bullet\n";
        assert_eq!(
            extract_skill_description(prose).as_deref(),
            Some("Drives the CLI in a clean dir.")
        );
        let cap =
            extract_skill_description(&format!("---\ndescription: '{}'\n---\n", "a".repeat(220)))
                .unwrap_or_default();
        assert!(cap.chars().count() <= MAX_DESC && cap.ends_with("..."));

        let mut md = String::from(
            "# Formal\n- Sync commit: `a1b2c3d4`\n\n## Invariants\n| Invariant | Promise |\n| --- | --- |\n| `NoDoubleMerge` | Ticket merges once |\n| `SingleOwner` | Disjoint paths |\n\n",
        );
        for i in 1..=15 {
            let _ = writeln!(md, "- Invariant `Inv{i}`: Holds for {i}.");
        }
        let (sync, invs) = extract_formal_lever_summary(&md);
        assert_eq!(sync.as_deref(), Some("a1b2c3d4"));
        assert_eq!(invs.len(), 12);
        assert_eq!(invs[0], "NoDoubleMerge: Ticket merges once");
        assert_eq!(invs[1], "SingleOwner: Disjoint paths");
        let empty = RepoLeversSummary::default();
        assert!(empty.is_empty());
        assert_eq!(format_repo_levers_context(&empty), "");
        let raw = r#"{"verify_packs":[{"name":"web","skill_path":".swarm/verify/web/SKILL.md","has_ctl":true,"description":"Verifies hub routes.","features":["board.md","settings.md"]}],"formal":{"skill_path":".swarm/formal/SKILL.md","sync_commit":"deadbeef","spec_files":["Hub.tla"],"cfg_files":["Hub.cfg"],"invariants":["NoOrphanLock: Lock maps to live run"]},"benchmarks":[{"name":"parser","skill_path":".swarm/bench/parser/SKILL.md","has_bench":true,"description":"Measures throughput."}]}"#;
        let summary: RepoLeversSummary = serde_json::from_str(raw).unwrap_or_default();
        let out = format_repo_levers_context(&summary);
        for needle in [
            "## Existing Repository Verification, Formal & Benchmark Levers",
            ".swarm/verify/web/SKILL.md",
            "board.md, settings.md",
            ".swarm/formal/SKILL.md",
            "deadbeef",
            "NoOrphanLock: Lock maps to live run",
            ".swarm/bench/parser/SKILL.md",
            "benchmark_required: true",
        ] {
            assert!(out.contains(needle), "missing {needle:?} in:\n{out}");
        }
    }

    #[test]
    fn normalizes_and_formats_jig_levers_with_backwards_compat() {
        assert_eq!(normalize_jig_prompt_hints("   \r\n\t  "), None);
        assert_eq!(
            normalize_jig_prompt_hints("  Line 1\r\nLine 2  \r\n").as_deref(),
            Some("Line 1\nLine 2")
        );
        let long = format!("head\r\n{}", "a".repeat(MAX_JIG_HINTS_CHARS + 50));
        let capped = normalize_jig_prompt_hints(&long).unwrap_or_default();
        assert!(capped.chars().count() <= MAX_JIG_HINTS_CHARS);
        assert!(capped.ends_with("..."));
        assert!(!capped.contains('\r'));

        let legacy_json = r#"{"verify_packs":[],"formal":null,"benchmarks":[]}"#;
        let legacy: RepoLeversSummary = serde_json::from_str(legacy_json).unwrap_or_default();
        assert!(legacy.is_empty());
        assert_eq!(legacy.jigs, Vec::new());

        let with_jigs = RepoLeversSummary {
            jigs: vec![
                DiscoveredJigLever {
                    name: "frozen-ui".to_owned(),
                    hints_path: ".swarm/jigs/frozen-ui/prompt-hints.md".to_owned(),
                    has_check: true,
                    prompt_hints: Some("Do not edit frozen primitives.\r\n".to_owned()),
                },
                DiscoveredJigLever {
                    name: "notes-only".to_owned(),
                    hints_path: ".swarm/jigs/notes-only/prompt-hints.md".to_owned(),
                    has_check: false,
                    prompt_hints: Some("Keep migrations reversible.".to_owned()),
                },
            ],
            ..RepoLeversSummary::default()
        };
        assert!(!with_jigs.is_empty());

        let formatted = format_repo_levers_context(&with_jigs);
        for needle in [
            "## Existing Repository Verification, Formal & Benchmark Levers",
            "### Repo-Local Jigs",
            "**frozen-ui** (`.swarm/jigs/frozen-ui/prompt-hints.md`, `check`: executable)",
            "Do not edit frozen primitives.",
            "**notes-only** (`.swarm/jigs/notes-only/prompt-hints.md`, `check`: missing)",
            "Keep migrations reversible.",
            ".swarm/jigs/*/prompt-hints.md",
            "locked_decisions",
        ] {
            assert!(
                formatted.contains(needle),
                "missing {needle:?} in:\n{formatted}"
            );
        }
        assert!(!formatted.contains('\r'));

        let boot = crate::core::advisor::compose_advisor_boot_context_with_levers(
            "demo",
            "/tmp/demo",
            "# User",
            "# Advisor",
            &[],
            None,
            &with_jigs,
        );
        assert!(boot.contains("### Repo-Local Jigs"));
        assert!(boot.contains("Do not edit frozen primitives."));
    }
}
