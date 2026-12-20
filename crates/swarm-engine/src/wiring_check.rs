//! Mechanical wiring check: extracts newly declared public symbols from a git diff across
//! `.swift`, `.rs`, and `.ts`/`.tsx` and flags any with zero external non-test references on
//! `head_sha`. Pure Rust + read-only `git` commands; never reads the checked-out working tree.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;
use std::process::{Output, Stdio};

use swarm_core::paths::normalize_repo_path;

use crate::review_generated::classify_generated;

const TRIVIAL: &str = "init body CodingKeys hash encode decode main new default fmt from into as_str eq clone drop run build id description";
const SWIFT_MODS: &str = "final static override convenience required nonisolated mutating nonmutating consuming borrowing indirect dynamic lazy weak unowned optional distributed async";
const TEST_DIRS: &str = "tests test __tests__ __mocks__ testing uitests unittests e2e";
const TEST_SUFS: &str =
    "_tests.rs _test.rs tests.swift test.swift spec.swift .test.ts .test.tsx .spec.ts .spec.tsx";
const DOC_EXTS: &str = "md markdown txt rst adoc lock snap svg";
const SCRUB_ENV: &str = "GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_COMMON_DIR GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_NAMESPACE GIT_PREFIX";
const NO_HOOKS: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

/// A newly declared public symbol with zero external non-test references on `head_sha`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct UnusedPublicSymbol {
    pub file: String,
    pub line: usize,
    pub kind: &'static str,
    pub symbol: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lang {
    Rs,
    Sw,
    Ts,
}

fn has(list: &str, item: &str) -> bool {
    list.split(' ').any(|w| w == item)
}

fn ext(p: &str) -> Option<String> {
    let base = p.rsplit('/').next().unwrap_or(p);
    Some(base.rsplit_once('.')?.1.to_ascii_lowercase())
}

fn lang_of(p: &str) -> Option<Lang> {
    match ext(p)?.as_str() {
        "rs" => Some(Lang::Rs),
        "swift" => Some(Lang::Sw),
        "ts" | "tsx" => Some(Lang::Ts),
        _ => None,
    }
}

pub(crate) fn is_test_path(p: &str) -> bool {
    let mut it = p.split('/').peekable();
    while let Some(seg) = it.next() {
        let lo = seg.to_ascii_lowercase();
        let is_dir = it.peek().is_some();
        let dir_hit = has(TEST_DIRS, &lo) || lo.ends_with("_tests") || seg.ends_with("Tests");
        let file_hit = lo == "tests.rs"
            || (lo.starts_with("test_") && ext(&lo).as_deref() == Some("rs"))
            || TEST_SUFS.split(' ').any(|s| lo.ends_with(s));
        if if is_dir { dir_hit } else { file_hit } {
            return true;
        }
    }
    false
}

/// Scans `base..head` in `repo` (never reading the checked-out branch) for newly declared
/// public symbols in `.swift`, `.rs`, and `.ts`/`.tsx` with zero external non-test references
/// on `head`. Logs and returns empty if a git query fails.
pub(crate) async fn scan_unwired_public_symbols(
    repo: &Path,
    base: &str,
    head: &str,
    gen_pats: &[String],
) -> Vec<UnusedPublicSymbol> {
    if base.starts_with('-') || head.starts_with('-') {
        return Vec::new();
    }
    let range = format!("{base}..{head}");
    let args = [
        "-c",
        "core.quotepath=false",
        "diff",
        "-U0",
        "--no-color",
        &range,
    ];
    let Some(out) = run_git(repo, &args).await else {
        return Vec::new();
    };
    if !out.status.success() {
        tracing::warn!(%range, code = ?out.status.code(), "wiring check diff failed");
        return Vec::new();
    }
    let mut cands = extract_diff_symbols(&String::from_utf8_lossy(&out.stdout), gen_pats);
    let mut masks = BTreeMap::new();
    for c in &cands {
        if lang_of(&c.file) == Some(Lang::Rs) && !masks.contains_key(&c.file) {
            let src = show_file(repo, head, &c.file).await.unwrap_or_default();
            masks.insert(c.file.clone(), clean_src(&src, Some(Lang::Rs)).1);
        }
    }
    cands.retain(|c| {
        !masks
            .get(&c.file)
            .is_some_and(|v| v.get(c.line.saturating_sub(1)).copied().unwrap_or(false))
    });
    if cands.is_empty() {
        return Vec::new();
    }
    let syms: BTreeSet<String> = cands.iter().map(|c| c.symbol.clone()).collect();
    let sym_vec: Vec<&str> = syms.iter().map(String::as_str).collect();
    let (lg, mut refs) = (BTreeSet::new(), BTreeMap::<String, BTreeSet<String>>::new());
    for path in grep_files(repo, head, &sym_vec).await {
        if is_test_path(&path)
            || ext(&path).is_some_and(|e| has(DOC_EXTS, &e))
            || classify_generated(&path, &lg, gen_pats).is_some()
        {
            continue;
        }
        let Some(raw) = show_file(repo, head, &path).await else {
            continue;
        };
        for w in clean_src(&raw, lang_of(&path))
            .0
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        {
            if let Some(s) = syms.get(w) {
                refs.entry(s.clone()).or_default().insert(path.clone());
            }
        }
    }
    cands.retain(|c| {
        refs.get(&c.symbol)
            .is_none_or(|fs| fs.iter().all(|f| f == &c.file))
    });
    cands.sort_by(|a, b| (&a.file, a.line, &a.symbol).cmp(&(&b.file, b.line, &b.symbol)));
    cands
}

/// Renders a bounded Markdown audit table, or `None` when empty or `max == 0`.
pub(crate) fn format_wiring_audit(items: &[UnusedPublicSymbol], max: usize) -> Option<String> {
    if items.is_empty() || max == 0 {
        return None;
    }
    let mut out = String::from(
        "## Mechanical Wiring Audit\nNewly declared public symbols with zero external non-test references on this tree:\n\n| File | Line | Kind | Symbol |\n| --- | ---: | --- | --- |\n",
    );
    let shown = items.len().min(max);
    for it in &items[..shown] {
        let (f, s) = (it.file.replace('|', "\\|"), it.symbol.replace('|', "\\|"));
        let _ = writeln!(out, "| `{f}` | {} | `{}` | `{s}` |", it.line, it.kind);
    }
    if items.len() > shown {
        let _ = writeln!(
            out,
            "\n...and {} more omitted (showing {shown} of {}).",
            items.len() - shown,
            items.len()
        );
    }
    Some(out)
}

pub(crate) fn extract_diff_symbols(diff: &str, gen_pats: &[String]) -> Vec<UnusedPublicSymbol> {
    let (lg, mut out, mut cur, mut hdr, mut ln) =
        (BTreeSet::new(), BTreeMap::new(), None, false, 0);
    for raw in diff.lines() {
        let l = raw.strip_suffix('\r').unwrap_or(raw);
        if l.starts_with("diff --git ") {
            (cur, hdr) = (None, true);
            continue;
        }
        if hdr && let Some(p) = l.strip_prefix("+++ b/") {
            cur = normalize_repo_path(p)
                .filter(|n| !is_test_path(n) && classify_generated(n, &lg, gen_pats).is_none())
                .and_then(|n| lang_of(&n).map(|lg| (n, lg)));
        } else if let Some(r) = l.strip_prefix("@@ ") {
            hdr = false;
            ln = r
                .split_once('+')
                .map_or("", |x| x.1)
                .chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
                .parse()
                .unwrap_or(0);
        } else if !hdr
            && let Some((f, lang)) = cur.as_ref()
            && let Some(add) = l.strip_prefix('+')
        {
            if let Some((kind, symbol)) = extract_sym(*lang, add)
                && !has(TRIVIAL, &symbol)
            {
                out.entry((f.clone(), symbol.clone()))
                    .or_insert(UnusedPublicSymbol {
                        file: f.clone(),
                        line: ln,
                        kind,
                        symbol,
                    });
            }
            ln += 1;
        }
    }
    out.into_values().collect()
}

fn skip_bal(s: &str, open: char, close: char) -> Option<&str> {
    let mut d = 1usize;
    for (i, ch) in s.char_indices() {
        d = d + usize::from(ch == open) - usize::from(ch == close);
        if d == 0 {
            return Some(&s[i + ch.len_utf8()..]);
        }
    }
    None
}

fn word(s: &str) -> (&str, &str) {
    let s = s.trim_start();
    let e = s
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(s.len());
    (&s[..e], &s[e..])
}

fn strip_attrs<'a>(mut s: &'a str, pfx: &str, br: bool) -> &'a str {
    while let Some(r) = s.trim_start().strip_prefix(pfx) {
        if br {
            let Some(a) = r.strip_prefix('[').and_then(|x| skip_bal(x, '[', ']')) else {
                break;
            };
            s = a;
        } else {
            let a = r.trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '_');
            s = a
                .strip_prefix('(')
                .and_then(|x| skip_bal(x, '(', ')'))
                .unwrap_or(a);
        }
    }
    s.trim_start()
}

fn sym_kind(lang: Lang, tok: &str, name: &str) -> Option<&'static str> {
    if !name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
        return None;
    }
    let sfx = |s: &str| name.strip_suffix(s).is_some_and(|r| !r.is_empty());
    let cb = name.starts_with("on") && name.as_bytes().get(2).is_some_and(u8::is_ascii_uppercase);
    match (lang, tok) {
        (Lang::Rs, "fn") => Some("rust_fn"),
        (Lang::Ts, "function") => Some("ts_export"),
        (Lang::Ts, "const") if name != "enum" => Some("ts_export"),
        (Lang::Sw, "func") => Some("swift_func"),
        (Lang::Sw, "struct") if sfx("View") => Some("swift_view"),
        (Lang::Sw, "class") if sfx("ViewModel") => Some("swift_vm"),
        (Lang::Sw, "var") if cb => Some("swift_callback"),
        _ => None,
    }
}

pub(crate) fn extract_sym(lang: Lang, line: &str) -> Option<(&'static str, String)> {
    let s = match lang {
        Lang::Rs => strip_attrs(line, "#", true),
        Lang::Sw => strip_attrs(line, "@", false),
        Lang::Ts => line,
    };
    let (vis, mut rest) = word(s);
    let ok = match lang {
        Lang::Rs => vis == "pub" && !rest.trim_start().starts_with('('),
        Lang::Sw => matches!(vis, "public" | "open"),
        Lang::Ts => vis == "export",
    };
    if !ok {
        return None;
    }
    loop {
        let (tok, next) = word(rest);
        let skip = match (lang, tok) {
            (Lang::Rs, "async" | "unsafe")
            | (Lang::Ts, "declare" | "abstract" | "async" | "default") => true,
            (Lang::Rs, "const") => matches!(word(next).0, "fn" | "unsafe"),
            (Lang::Sw, "class") => matches!(word(next).0, "func" | "var" | "let"),
            (Lang::Sw, _) => has(SWIFT_MODS, tok),
            _ => false,
        };
        if skip {
            rest = next;
            continue;
        }
        if lang == Lang::Rs && tok == "extern" {
            let t = next.trim_start();
            rest = t
                .strip_prefix('"')
                .and_then(|q| q.split_once('"'))
                .map_or(t, |x| x.1);
            continue;
        }
        if lang == Lang::Sw && has("private fileprivate internal package", tok) {
            rest = next
                .strip_prefix('(')
                .and_then(|x| skip_bal(x, '(', ')'))
                .unwrap_or(next);
            continue;
        }
        let tgt = if lang == Lang::Ts && tok == "function" {
            next.trim_start().strip_prefix('*').unwrap_or(next)
        } else {
            next
        };
        let name = word(tgt).0;
        return sym_kind(lang, tok, name).map(|k| (k, name.to_owned()));
    }
}

fn cfg_test_tail(tr: &str) -> Option<&str> {
    let s = tr
        .strip_prefix("#[")?
        .trim_start()
        .strip_prefix("cfg")?
        .trim_start()
        .strip_prefix('(')?;
    let after = skip_bal(s, '(', ')')?;
    let c: String = s[..s.len() - after.len() - 1]
        .chars()
        .filter(|x| !x.is_whitespace())
        .collect();
    let hit = c == "test"
        || c.strip_prefix("all(")
            .and_then(|x| x.strip_suffix(')'))
            .is_some_and(|a| a.split(',').any(|p| p == "test"));
    hit.then(|| after.trim_start().strip_prefix(']')).flatten()
}

pub(crate) fn clean_src(src: &str, lang: Option<Lang>) -> (String, Vec<bool>) {
    let (is_rs, nested) = (lang == Some(Lang::Rs), lang != Some(Lang::Ts));
    let (mut out, mut mask, mut blk, mut quote) = (
        String::with_capacity(src.len()),
        Vec::new(),
        0usize,
        None::<u8>,
    );
    let (mut depth, mut pend, mut exit_d) = (0usize, false, None);
    for line in src.lines() {
        let code = scan_line(line, &mut blk, &mut quote, nested);
        let tr = code.trim();
        let mut hide = is_rs && exit_d.is_some();
        let act = if is_rs
            && !hide
            && !pend
            && let Some(r) = cfg_test_tail(tr)
        {
            (pend, hide) = (true, true);
            r.trim()
        } else {
            tr
        };
        if pend {
            hide = true;
            if !act.is_empty() && !act.starts_with("#[") && act.contains('{') {
                (exit_d, pend) = (Some(depth), false);
            } else if !act.is_empty() && !act.starts_with("#[") && act.contains(';') {
                pend = false;
            }
        }
        if is_rs {
            for ch in act.chars() {
                depth += usize::from(ch == '{');
                if ch == '}' {
                    depth = depth.saturating_sub(1);
                    if exit_d == Some(depth) {
                        exit_d = None;
                    }
                }
            }
        }
        if !hide {
            out.push_str(&code);
        }
        out.push('\n');
        mask.push(hide);
    }
    (out, mask)
}

fn scan_line(line: &str, blk: &mut usize, quote: &mut Option<u8>, nested: bool) -> String {
    let (b, mut out, mut i) = (line.as_bytes(), String::with_capacity(line.len()), 0);
    while i < b.len() {
        let two = b.get(i..i + 2);
        if *blk > 0 {
            if nested && two == Some(b"/*") {
                (*blk, i) = (*blk + 1, i + 2);
            } else if two == Some(b"*/") {
                (*blk, i) = (*blk - 1, i + 2);
                out.push(' ');
            } else {
                i += 1;
            }
        } else if let Some(q) = *quote {
            if b[i] == b'\\' {
                i += 2.min(b.len() - i);
                continue;
            }
            if b[i] == q {
                *quote = None;
                out.push(' ');
            }
            i += 1;
        } else if two == Some(b"//") {
            break;
        } else if two == Some(b"/*") {
            (*blk, i) = (1, i + 2);
            out.push(' ');
        } else if b[i] == b'"' || (!nested && b[i] == b'\'') {
            (*quote, i) = (Some(b[i]), i + 1);
            out.push(' ');
        } else if nested && b[i] == b'\'' {
            let skip = if b.get(i + 2) == Some(&b'\'') {
                3
            } else if b.get(i + 1) == Some(&b'\\') && b.get(i + 3) == Some(&b'\'') {
                4
            } else {
                1
            };
            out.push(' ');
            i += skip;
        } else {
            let ch = line[i..].chars().next().unwrap_or(' ');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

async fn grep_files(repo: &Path, head: &str, syms: &[&str]) -> BTreeSet<String> {
    let (mut files, prefix) = (BTreeSet::new(), format!("{head}:"));
    for chunk in syms.chunks(40) {
        let mut args = vec!["grep", "-I", "-l", "-w", "-F", "-z"];
        for &s in chunk {
            args.extend(["-e", s]);
        }
        args.push(head);
        let Some(out) = run_git(repo, &args).await.filter(|o| o.status.success()) else {
            continue;
        };
        for e in out.stdout.split(|&b| b == 0).filter(|s| !s.is_empty()) {
            let t = String::from_utf8_lossy(e);
            if let Some(n) = normalize_repo_path(t.strip_prefix(&prefix).unwrap_or(&t)) {
                files.insert(n);
            }
        }
    }
    files
}

async fn show_file(repo: &Path, head: &str, path: &str) -> Option<String> {
    let out = run_git(repo, &["show", &format!("{head}:{path}")])
        .await
        .filter(|o| o.status.success())?;
    (out.stdout.len() <= 2 * 1024 * 1024).then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

pub(crate) async fn run_git(repo: &Path, args: &[&str]) -> Option<Output> {
    let hooks = format!("core.hooksPath={NO_HOOKS}");
    let mut cmd = swarm_sandbox::platform::command_with_path("git");
    cmd.arg("-C")
        .arg(repo)
        .args([
            "-c",
            "gc.auto=0",
            "-c",
            "core.fsmonitor=false",
            "-c",
            &hooks,
        ])
        .args(args);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .env("LC_ALL", "C");
    for k in SCRUB_ENV.split(' ') {
        cmd.env_remove(k);
    }
    cmd.output().await.ok()
}
