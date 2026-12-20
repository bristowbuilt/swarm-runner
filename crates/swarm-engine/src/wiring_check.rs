//! Mechanical wiring check: extracts newly declared public symbols from a git diff across
//! `.swift`, `.rs`, and `.ts`/`.tsx` and flags any with zero external non-test references on
//! `head_sha`. Pure Rust + read-only `git` commands; never reads the checked-out working tree.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;
use std::process::{Output, Stdio};

use swarm_core::paths::normalize_repo_path;
use tokio::io::AsyncWriteExt;

use crate::review_generated::classify_generated;

const TRIVIAL: &[&str] = &[
    "init", "body", "CodingKeys", "hash", "encode", "decode", "main", "new", "default", "fmt",
    "from", "into", "as_str", "eq", "clone", "drop", "run", "build", "id", "description",
];
const RUST_KINDS: &[&str] = &["const", "fn", "struct", "enum", "trait", "type"];
const SWIFT_MODS: &[&str] = &[
    "final", "static", "override", "convenience", "required", "nonisolated", "mutating",
    "nonmutating", "consuming", "borrowing", "indirect", "dynamic", "lazy", "weak", "unowned",
    "optional", "distributed", "async",
];
const SWIFT_KINDS: &[&str] = &["class", "func", "struct", "enum", "protocol", "actor", "typealias", "var", "let"];
const TS_KINDS: &[&str] = &["class", "interface", "type", "enum", "const", "let", "var"];
const GREP_CHUNK: usize = 40;
const MAX_BLOB: usize = 2 * 1024 * 1024;
const NO_HOOKS: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };
const SCRUB_ENV: &[&str] = &["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_NAMESPACE", "GIT_PREFIX"];
const TEST_DIRS: &[&str] = &["tests", "test", "__tests__", "__mocks__", "testing", "uitests", "unittests", "e2e"];
const TEST_SUFS: &[&str] = &["_tests.rs", "_test.rs", "tests.swift", "test.swift", "spec.swift", ".test.ts", ".test.tsx", ".spec.ts", ".spec.tsx"];

/// A newly declared public symbol with zero external non-test references on `head_sha`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct UnusedPublicSymbol {
    pub file: String,
    pub line: usize,
    pub kind: &'static str,
    pub symbol: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lang { Rust, Swift, Ts }

fn ext_of(norm: &str) -> Option<String> {
    Some(norm.rsplit('/').next().unwrap_or(norm).rsplit_once('.')?.1.to_ascii_lowercase())
}

fn lang_for_path(norm: &str) -> Option<Lang> {
    match ext_of(norm)?.as_str() {
        "rs" => Some(Lang::Rust),
        "swift" => Some(Lang::Swift),
        "ts" | "tsx" => Some(Lang::Ts),
        _ => None,
    }
}

fn is_test_path(norm: &str) -> bool {
    let mut parts = norm.split('/').peekable();
    while let Some(seg) = parts.next() {
        let lo = seg.to_ascii_lowercase();
        let dir = parts.peek().is_some();
        if (dir && (TEST_DIRS.contains(&lo.as_str()) || lo.ends_with("_tests") || seg.ends_with("Tests") || seg.ends_with("UITests")))
            || (!dir && (lo == "tests.rs" || (lo.starts_with("test_") && lo.ends_with(".rs")) || TEST_SUFS.iter().any(|s| lo.ends_with(s))))
        {
            return true;
        }
    }
    false
}

fn is_doc_path(norm: &str) -> bool {
    ext_of(norm).is_some_and(|e| {
        matches!(e.as_str(), "md" | "markdown" | "txt" | "rst" | "adoc" | "lock" | "snap" | "svg")
    })
}

/// Scans `base_sha..head_sha` in `repo_root` (never reading the checked-out branch) for newly
/// declared public symbols in `.swift`, `.rs`, and `.ts`/`.tsx` with zero external non-test
/// references on `head_sha`. Logs and returns empty if a git query fails.
pub(crate) async fn scan_unwired_public_symbols(
    repo_root: &Path,
    base_sha: &str,
    head_sha: &str,
    extra_generated: &[String],
) -> Vec<UnusedPublicSymbol> {
    if base_sha.starts_with('-') || head_sha.starts_with('-') {
        return Vec::new();
    }
    let range = format!("{base_sha}..{head_sha}");
    let args = ["-c", "core.quotepath=false", "diff", "-U0", "--no-color", "--no-ext-diff", "--no-textconv", &range];
    let Some(diff_out) = run_git(repo_root, &args, None).await else { return Vec::new() };
    if !diff_out.status.success() {
        tracing::warn!(%range, status = ?diff_out.status.code(), "wiring check diff failed");
        return Vec::new();
    }
    let mut cands = extract_candidates_from_diff(&String::from_utf8_lossy(&diff_out.stdout), extra_generated);
    let rs_files: Vec<String> = cands.iter().filter(|c| lang_for_path(&c.file) == Some(Lang::Rust)).map(|c| c.file.clone()).collect::<BTreeSet<_>>().into_iter().collect();
    if !rs_files.is_empty() {
        let masks: BTreeMap<String, Vec<bool>> = cat_files(repo_root, head_sha, &rs_files).await.into_iter().map(|(p, s)| (p, rust_cfg_test_lines(&s))).collect();
        cands.retain(|c| masks.get(&c.file).is_none_or(|m| !m.get(c.line.saturating_sub(1)).copied().unwrap_or(false)));
    }
    if cands.is_empty() { return Vec::new(); }
    let syms: Vec<String> = cands.iter().map(|c| c.symbol.clone()).collect::<BTreeSet<_>>().into_iter().collect();
    let sym_set: BTreeSet<&str> = syms.iter().map(String::as_str).collect();
    let lg = BTreeSet::new();
    let ext: Vec<String> = grep_files(repo_root, head_sha, &syms).await.into_iter()
        .filter(|p| !is_test_path(p) && !is_doc_path(p) && classify_generated(p, &lg, extra_generated).is_none())
        .collect();
    let mut refs: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for (path, raw) in cat_files(repo_root, head_sha, &ext).await {
        let clean = match lang_for_path(&path) {
            Some(Lang::Rust) => strip_rust_cfg_test_and_comments(&raw),
            Some(Lang::Swift) => strip_comments(&raw, true, false),
            Some(Lang::Ts) | None => strip_comments(&raw, false, true),
        };
        for w in clean.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
            if let Some(&s) = sym_set.get(w) { refs.entry(s).or_default().insert(path.clone()); }
        }
    }
    cands.retain(|c| refs.get(c.symbol.as_str()).is_none_or(|fs| fs.iter().all(|f| f == &c.file)));
    cands.sort_by(|a, b| (&a.file, a.line, &a.symbol).cmp(&(&b.file, b.line, &b.symbol)));
    cands
}

/// Renders a bounded Markdown audit table, or `None` when empty or `max_items == 0`.
pub(crate) fn format_wiring_audit(findings: &[UnusedPublicSymbol], max_items: usize) -> Option<String> {
    if findings.is_empty() || max_items == 0 { return None; }
    let mut out = String::from(
        "## Mechanical Wiring Audit\n\
         Newly declared public symbols with zero external non-test references on this tree \
         (verify each is wired to a production caller or remove dead entry points):\n\n\
         | File | Line | Kind | Symbol |\n| --- | ---: | --- | --- |\n",
    );
    let shown = findings.len().min(max_items);
    for it in &findings[..shown] {
        let _ = writeln!(out, "| `{}` | {} | `{}` | `{}` |",
            it.file.replace('|', "\\|"), it.line, it.kind, it.symbol.replace('|', "\\|"));
    }
    if findings.len() > shown {
        let _ = writeln!(out, "\n...and {} more unwired symbol(s) omitted (showing {shown} of {}).",
            findings.len() - shown, findings.len());
    }
    Some(out)
}

fn extract_candidates_from_diff(diff: &str, extra_gen: &[String]) -> Vec<UnusedPublicSymbol> {
    let lg = BTreeSet::new();
    let mut dedup: BTreeMap<(String, String), UnusedPublicSymbol> = BTreeMap::new();
    let (mut cur, mut in_hdr, mut line_no) = (None::<(String, Lang)>, false, 0usize);
    for raw in diff.lines() {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if line.starts_with("diff --git ") { (cur, in_hdr) = (None, true); }
        else if in_hdr && let Some(rest) = line.strip_prefix("+++ ") {
            cur = rest.strip_prefix("b/").and_then(|p| {
                let n = normalize_repo_path(p)?;
                let skip = is_test_path(&n) || classify_generated(&n, &lg, extra_gen).is_some();
                (!skip).then(|| lang_for_path(&n).map(|l| (n, l))).flatten()
            });
        } else if let Some(rest) = line.strip_prefix("@@ ") {
            in_hdr = false;
            line_no = rest.split_once('+').and_then(|(_, a)| {
                a.chars().take_while(char::is_ascii_digit).collect::<String>().parse().ok()
            }).unwrap_or(0);
        } else if !in_hdr && let Some((file, lang)) = cur.as_ref()
            && let Some(added) = line.strip_prefix('+')
        {
            let sym = match lang {
                Lang::Rust => extract_rust_pub(added),
                Lang::Swift => extract_swift_pub(added),
                Lang::Ts => extract_ts_export(added),
            };
            if let Some((kind, symbol)) = sym && !TRIVIAL.contains(&symbol.as_str()) {
                dedup.entry((file.clone(), symbol.clone())).or_insert(UnusedPublicSymbol {
                    file: file.clone(), line: line_no, kind, symbol,
                });
            }
            line_no = line_no.saturating_add(1);
        }
    }
    dedup.into_values().collect()
}

fn find_kind(t: &[&'static str], tok: &str) -> Option<&'static str> { t.iter().copied().find(|&k| k == tok) }
fn skip_bal(s: &str, o: char, c: char) -> Option<&str> {
    let mut d = 1usize;
    for (i, ch) in s.char_indices() {
        if ch == o { d += 1; } else if ch == c { d -= 1; if d == 0 { return Some(&s[i + ch.len_utf8()..]); } }
    }
    None
}
fn word(s: &str) -> (&str, &str) {
    let s = s.trim_start();
    let e = s.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(s.len());
    (&s[..e], &s[e..])
}
fn ident(s: &str) -> Option<String> {
    let (w, _) = word(s);
    w.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_').then(|| w.to_owned())
}

fn strip_attrs(mut s: &str, pfx: &str, bracketed: bool) -> &str {
    loop {
        s = s.trim_start();
        let Some(r) = s.strip_prefix(pfx) else { return s };
        if !bracketed {
            let a = r.trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '_');
            s = a.strip_prefix('(').and_then(|x| skip_bal(x, '(', ')')).unwrap_or(a);
        } else if let Some(a) = r.strip_prefix('[').and_then(|x| skip_bal(x, '[', ']')) { s = a; }
        else { return s; }
    }
}
fn extract_rust_pub(line: &str) -> Option<(&'static str, String)> {
    let (vis, mut rest) = word(strip_attrs(line, "#", true));
    if vis != "pub" || rest.trim_start().starts_with('(') { return None; }
    loop {
        let (tok, next) = word(rest);
        match tok {
            "async" | "unsafe" => rest = next,
            "extern" => {
                let t = next.trim_start();
                rest = t.strip_prefix('"').and_then(|q| q.split_once('"')).map_or(t, |(_, r)| r);
            }
            "const" if matches!(word(next).0, "fn" | "unsafe") => rest = next,
            "static" => {
                let (m, a) = word(next);
                return Some(("static", ident(if m == "mut" { a } else { next })?));
            }
            _ => return Some((find_kind(RUST_KINDS, tok)?, ident(next)?)),
        }
    }
}

fn extract_swift_pub(line: &str) -> Option<(&'static str, String)> {
    let (vis, mut rest) = word(strip_attrs(line, "@", false));
    if !matches!(vis, "public" | "open") { return None; }
    loop {
        let (tok, next) = word(rest);
        if SWIFT_MODS.contains(&tok) || (tok == "class" && matches!(word(next).0, "func" | "var" | "let")) {
            rest = next;
        } else if matches!(tok, "private" | "fileprivate" | "internal" | "package") {
            rest = next.strip_prefix('(').and_then(|x| skip_bal(x, '(', ')')).unwrap_or(next);
        } else {
            return Some((find_kind(SWIFT_KINDS, tok)?, ident(next)?));
        }
    }
}

fn extract_ts_export(line: &str) -> Option<(&'static str, String)> {
    let (vis, mut rest) = word(line);
    if vis != "export" { return None; }
    loop {
        let (tok, next) = word(rest);
        match tok {
            "declare" | "abstract" | "async" | "default" => rest = next,
            "function" => return Some(("function", ident(next.trim_start().strip_prefix('*').unwrap_or(next))?)),
            "const" if word(next).0 == "enum" => return Some(("enum", ident(word(next).1)?)),
            _ => return Some((find_kind(TS_KINDS, tok)?, ident(next)?)),
        }
    }
}

#[derive(Default)]
struct Lex { block: usize, quote: Option<u8>, raw: Option<usize> }

fn split_cfg_test(trimmed: &str) -> Option<&str> {
    let s = trimmed.strip_prefix("#[")?.trim_start().strip_prefix("cfg")?.trim_start().strip_prefix('(')?;
    let after = skip_bal(s, '(', ')')?;
    let c: String = s[..s.len() - after.len() - 1].chars().filter(|ch| !ch.is_whitespace()).collect();
    let ok = c == "test" || c.strip_prefix("all(").and_then(|x| x.strip_suffix(')'))
        .is_some_and(|a| a.split(',').any(|p| p == "test"));
    ok.then(|| after.trim_start().strip_prefix(']')).flatten()
}

fn rust_cfg_test_lines(src: &str) -> Vec<bool> {
    let (mut mask, mut lex, mut depth, mut pend, mut exit_d) =
        (Vec::new(), Lex::default(), 0usize, false, None::<usize>);
    for line in src.lines() {
        let code = scan_line(line, &mut lex, true, false);
        let tr = code.trim();
        let mut mark = exit_d.is_some();
        let act = if !mark && !pend && let Some(r) = split_cfg_test(tr) {
            (pend, mark) = (true, true);
            r.trim()
        } else { tr };
        if pend && !act.is_empty() && !act.starts_with("#[") {
            mark = true;
            if act.contains('{') { (exit_d, pend) = (Some(depth), false); }
            else if act.contains(';') { pend = false; }
        } else if pend { mark = true; }
        for ch in act.chars() {
            if ch == '{' { depth += 1; }
            else if ch == '}' { depth = depth.saturating_sub(1); if exit_d == Some(depth) { exit_d = None; } }
        }
        mask.push(mark);
    }
    mask
}

fn strip_rust_cfg_test_and_comments(src: &str) -> String {
    let (mask, mut lex, mut out) = (rust_cfg_test_lines(src), Lex::default(), String::with_capacity(src.len()));
    for (i, line) in src.lines().enumerate() {
        let code = scan_line(line, &mut lex, true, false);
        if !mask.get(i).copied().unwrap_or(false) { out.push_str(&code); }
        out.push('\n');
    }
    out
}

fn strip_comments(src: &str, nested: bool, single_q: bool) -> String {
    let (mut lex, mut out) = (Lex::default(), String::with_capacity(src.len()));
    for line in src.lines() { out.push_str(&scan_line(line, &mut lex, nested, single_q)); out.push('\n'); }
    out
}

fn scan_line(line: &str, lex: &mut Lex, nested: bool, single_q: bool) -> String {
    let (b, mut out, mut i) = (line.as_bytes(), String::with_capacity(line.len()), 0usize);
    while i < b.len() {
        if lex.block > 0 {
            if nested && b[i] == b'/' && b.get(i + 1) == Some(&b'*') { (lex.block, i) = (lex.block + 1, i + 2); }
            else if b[i] == b'*' && b.get(i + 1) == Some(&b'/') { (lex.block, i) = (lex.block - 1, i + 2); out.push(' '); }
            else { i += 1; }
        } else if let Some(h) = lex.raw {
            if b[i] == b'"' && b[i + 1..].len() >= h && b[i + 1..i + 1 + h].iter().all(|&x| x == b'#') {
                (lex.raw, i) = (None, i + 1 + h); out.push(' ');
            } else { i += 1; }
        } else if let Some(q) = lex.quote {
            if b[i] == b'\\' { i += 2.min(b.len() - i); }
            else if b[i] == q { (lex.quote, i) = (None, i + 1); out.push(' '); }
            else { i += 1; }
        } else if b[i] == b'/' && b.get(i + 1) == Some(&b'/') { break; }
        else if b[i] == b'/' && b.get(i + 1) == Some(&b'*') { (lex.block, i) = (1, i + 2); out.push(' '); }
        else if nested && b[i] == b'r'
            && i.checked_sub(1).is_none_or(|p| !(b[p].is_ascii_alphanumeric() || b[p] == b'_'))
            && let Some(j) = (i + 1..=b.len()).find(|&k| b.get(k) != Some(&b'#')) && b.get(j) == Some(&b'"')
        { (lex.raw, i) = (Some(j - (i + 1)), j + 1); out.push(' '); }
        else if b[i] == b'"' || (single_q && b[i] == b'\'') { (lex.quote, i) = (Some(b[i]), i + 1); out.push(' '); }
        else if !single_q && b[i] == b'\''
            && let Some(sk) = (b.len() >= i + 4 && b[i + 1] == b'\\' && b[i + 3] == b'\'').then_some(4)
                .or_else(|| (b.len() >= i + 3 && b[i + 2] == b'\'').then_some(3))
        { out.push(' '); i += sk; }
        else { let ch = line[i..].chars().next().unwrap_or(' '); out.push(ch); i += ch.len_utf8(); }
    }
    out
}

async fn grep_files(repo: &Path, head: &str, syms: &[String]) -> BTreeSet<String> {
    let (mut files, prefix) = (BTreeSet::new(), format!("{head}:"));
    for chunk in syms.chunks(GREP_CHUNK) {
        let mut args = vec!["grep", "-I", "-l", "-w", "-F", "-z"];
        for s in chunk { args.extend(["-e", s.as_str()]); }
        args.push(head);
        let Some(out) = run_git(repo, &args, None).await else { continue };
        if !out.status.success() {
            if out.status.code() != Some(1) { tracing::warn!(status = ?out.status.code(), "wiring grep failed"); }
            continue;
        }
        for e in out.stdout.split(|b| *b == 0).filter(|s| !s.is_empty()) {
            let t = String::from_utf8_lossy(e);
            if let Some(n) = normalize_repo_path(t.strip_prefix(&prefix).unwrap_or(&t)) { files.insert(n); }
        }
    }
    files
}

async fn cat_files(repo: &Path, head: &str, paths: &[String]) -> BTreeMap<String, String> {
    if paths.is_empty() { return BTreeMap::new(); }
    let mut stdin = Vec::new();
    for p in paths {
        stdin.extend_from_slice(head.as_bytes());
        stdin.push(b':');
        stdin.extend_from_slice(p.as_bytes());
        stdin.push(b'\n');
    }
    let Some(out) = run_git(repo, &["cat-file", "--batch"], Some(&stdin)).await else { return BTreeMap::new() };
    if !out.status.success() {
        tracing::warn!(status = ?out.status.code(), "wiring cat-file failed");
        return BTreeMap::new();
    }
    let (mut res, buf, mut pos) = (BTreeMap::new(), &out.stdout, 0usize);
    for path in paths {
        let Some(nl) = buf[pos..].iter().position(|&x| x == b'\n') else { break };
        let hdr = String::from_utf8_lossy(&buf[pos..pos + nl]);
        pos += nl + 1;
        if hdr.ends_with(" missing") { continue; }
        let mut p = hdr.split(' ');
        let (Some(_), Some(kind), Some(sz_s)) = (p.next(), p.next(), p.next()) else { break };
        let Ok(sz) = sz_s.parse::<usize>() else { break };
        if pos.saturating_add(sz) > buf.len() { break; }
        if kind == "blob" && sz <= MAX_BLOB {
            res.insert(path.clone(), String::from_utf8_lossy(&buf[pos..pos + sz]).into_owned());
        }
        pos = pos.saturating_add(sz).saturating_add(1).min(buf.len());
    }
    res
}

async fn run_git(repo: &Path, args: &[&str], stdin_data: Option<&[u8]>) -> Option<Output> {
    let mut cmd = swarm_sandbox::platform::command_with_path("git");
    cmd.arg("-C").arg(repo).args([
        "-c", "gc.auto=0", "-c", "maintenance.auto=false", "-c", "core.fsmonitor=false",
        "-c", &format!("core.hooksPath={NO_HOOKS}"),
    ]).args(args)
        .stdin(if stdin_data.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true)
        .env("GIT_TERMINAL_PROMPT", "0").env("GCM_INTERACTIVE", "never").env("LC_ALL", "C");
    for k in SCRUB_ENV { cmd.env_remove(k); }
    let Some(data) = stdin_data else { return cmd.output().await.ok() };
    let mut child = cmd.spawn().ok()?;
    let stdin = child.stdin.take();
    let writer = async move {
        if let Some(mut s) = stdin { let _ = s.write_all(data).await; let _ = s.shutdown().await; }
    };
    let ((), out) = tokio::join!(writer, child.wait_with_output());
    out.ok()
}

#[cfg(test)]
mod tests {
    use super::{
        UnusedPublicSymbol, extract_candidates_from_diff, extract_rust_pub, extract_swift_pub,
        extract_ts_export, format_wiring_audit, is_test_path, run_git, scan_unwired_public_symbols,
        strip_rust_cfg_test_and_comments,
    };
    #[test]
    fn extracts_filters_dedups_and_formats() {
        for (src, exp) in [
            ("pub async fn sync_now() {}", Some(("fn", "sync_now"))), ("#[inline] pub struct Widget;", Some(("struct", "Widget"))),
            ("pub static mut COUNT: usize = 0;", Some(("static", "COUNT"))), ("pub(crate) fn i() {}", None),
            ("pub(super) struct P;", None), ("pub(in crate::a) enum E {}", None), ("pub use foo::Bar;", None),
        ] { assert_eq!(extract_rust_pub(src), exp.map(|(k, n)| (k, n.to_owned()))); }
        for (src, exp) in [
            ("@MainActor public final class AppState {}", Some(("class", "AppState"))), ("public class func shared() {}", Some(("func", "shared"))),
            ("open func overrideMe() {}", Some(("func", "overrideMe"))), ("private func hidden() {}", None),
        ] { assert_eq!(extract_swift_pub(src), exp.map(|(k, n)| (k, n.to_owned()))); }
        for (src, exp) in [
            ("export default function Dashboard() {}", Some(("function", "Dashboard"))), ("export const enum Flags { A }", Some(("enum", "Flags"))),
            ("export { foo, bar };", None),
        ] { assert_eq!(extract_ts_export(src), exp.map(|(k, n)| (k, n.to_owned()))); }
        let diff = "diff --git a/src/a.rs b/src/a.rs\n+++ b/src/a.rs\n@@ -0,0 +1,4 @@\n+pub fn new() {}\n+pub fn orphan() {}\n+pub fn orphan() {}\n+pub(crate) fn p() {}\ndiff --git a/src/a_tests.rs b/src/a_tests.rs\n+++ b/src/a_tests.rs\n@@ -0,0 +1 @@\n+pub fn t() {}\ndiff --git a/Generated/G.swift b/Generated/G.swift\n+++ b/Generated/G.swift\n@@ -0,0 +1 @@\n+public func g() {}\n";
        let got = extract_candidates_from_diff(diff, &[]);
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].file.as_str(), got[0].line, got[0].symbol.as_str()), ("src/a.rs", 2, "orphan"));
        assert!(is_test_path("ios/VortaTests/Foo.swift") && is_test_path("src/app.test.tsx") && !is_test_path("src/contest/r.rs"));
        let clean = strip_rust_cfg_test_and_comments("pub fn live() {}\n#[cfg(test)]\nmod t { pub fn h() { dead(); } }\npub fn ok() {}\n");
        assert!(clean.contains("live") && clean.contains("ok") && !clean.contains("dead") && !clean.contains("h()"));
        assert_eq!(format_wiring_audit(&[], 10), None);
        let mk = |s: &str, l| UnusedPublicSymbol { file: "src/a.rs".to_owned(), line: l, kind: "fn", symbol: s.to_owned() };
        assert_eq!(format_wiring_audit(&[mk("a", 1)], 0), None);
        let md = format_wiring_audit(&[mk("a", 1), mk("b", 2), mk("c", 3)], 2).unwrap_or_default();
        assert!(md.contains("## Mechanical Wiring Audit") && md.contains("`a`") && md.contains("`b`") && !md.contains("`c`") && md.contains("1 more unwired symbol(s) omitted (showing 2 of 3)"));
    }
    #[tokio::test]
    async fn scans_commits_on_non_checked_out_branch() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let r = dir.path();
        for cmd in [&["init", "-b", "main"][..], &["config", "user.email", "t@e.com"], &["config", "user.name", "t"]] {
            assert!(run_git(r, cmd, None).await.ok_or("git cfg")?.status.success());
        }
        std::fs::create_dir_all(r.join("src"))?;
        std::fs::write(r.join("src/lib.rs"), "pub fn base_fn() {}\n")?;
        assert!(run_git(r, &["add", "."], None).await.ok_or("a1")?.status.success());
        assert!(run_git(r, &["commit", "-m", "base"], None).await.ok_or("c1")?.status.success());
        let base = String::from_utf8_lossy(&run_git(r, &["rev-parse", "HEAD"], None).await.ok_or("r1")?.stdout).trim().to_owned();
        std::fs::write(r.join("src/api.rs"), "pub fn wired_fn() {}\npub fn orphan_fn() {}\npub(crate) fn priv_fn() {}\n#[cfg(test)]\nmod t { pub fn cfg_fn() {} fn call() { orphan_fn(); } }\n")?;
        std::fs::write(r.join("src/caller.rs"), "fn call() { crate::api::wired_fn(); }\n#[cfg(test)]\nmod tests { fn t() { crate::api::orphan_fn(); } }\n")?;
        assert!(run_git(r, &["add", "."], None).await.ok_or("a2")?.status.success());
        assert!(run_git(r, &["commit", "-m", "feat"], None).await.ok_or("c2")?.status.success());
        let head = String::from_utf8_lossy(&run_git(r, &["rev-parse", "HEAD"], None).await.ok_or("r2")?.stdout).trim().to_owned();
        assert!(run_git(r, &["checkout", &base], None).await.ok_or("co")?.status.success());
        assert_eq!(scan_unwired_public_symbols(r, &base, &head, &[]).await, vec![UnusedPublicSymbol { file: "src/api.rs".to_owned(), line: 2, kind: "fn", symbol: "orphan_fn".to_owned() }]);
        assert!(scan_unwired_public_symbols(r, "badref", &head, &[]).await.is_empty());
        Ok(())
    }
}
