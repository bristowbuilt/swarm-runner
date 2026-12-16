//! Deterministic anti-hollow check for PDD spec test sources.

const ASSERTION_TOKENS: [&str; 6] = [
    "assert",
    "expect(",
    ".should",
    "check(",
    "prop_assert",
    "verify(",
];

const ASSERT_MACROS: [&str; 9] = [
    "assert",
    "assert_eq",
    "assert_ne",
    "debug_assert",
    "debug_assert_eq",
    "debug_assert_ne",
    "prop_assert",
    "prop_assert_eq",
    "prop_assert_ne",
];

const TRIVIAL_JS_ASSERTIONS: [&str; 3] = [
    "expect(true).toBe(true)",
    "expect(false).toBe(true)",
    "expect(true).toBe(false)",
];

/// Rejects spec test sources whose only assertions are commented out, live inside string
/// or char literals, or compare nothing but literals and constants.
pub fn check_non_hollow_test_source(path: &str, source: &str) -> Result<(), String> {
    if path.trim().is_empty() {
        return Err("spec test path must not be empty".to_owned());
    }
    let rust = path
        .rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("rs"));
    let code = strip_comments_and_literals(source, rust);
    if code.trim().is_empty() {
        return Err(format!("spec test file '{path}' contains no code"));
    }
    let without_macros = strip_constant_assert_macros(&code);
    let mut compact: String = without_macros
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    for literal in TRIVIAL_JS_ASSERTIONS {
        compact = compact.replace(literal, "");
    }
    if !ASSERTION_TOKENS.iter().any(|tok| compact.contains(tok)) {
        return Err(format!(
            "spec test file '{path}' contains no non-trivial observable assertion"
        ));
    }
    Ok(())
}

/// Drops `//`, `/* */`, and `#` line comments (keeping `#[` / `#!` attributes), and
/// collapses string literals to `""` and Rust char literals to `''`. Outside Rust,
/// `'` and `` ` `` also delimit strings.
fn strip_comments_and_literals(source: &str, rust: bool) -> String {
    let chars: Vec<char> = source.chars().collect();
    let mut out = String::with_capacity(source.len());
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if (c == '/' && next == Some('/')) || (c == '#' && !matches!(next, Some('[' | '!'))) {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            i += 2;
            while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                i += 1;
            }
            i = (i + 2).min(chars.len());
        } else if let Some(end) = raw_string_end(&chars, i) {
            out.push_str("\"\"");
            i = end;
        } else if c == '"' || (!rust && (c == '\'' || c == '`')) {
            out.push_str("\"\"");
            i = quoted_end(&chars, i + 1, c);
        } else if let Some(end) = rust.then(|| rust_char_end(&chars, i)).flatten() {
            out.push_str("''");
            i = end;
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}

const fn is_ident(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// End index (exclusive) of a raw string `r"…"`, `r#"…"#`, or `br#"…"#` starting at `i`.
fn raw_string_end(chars: &[char], i: usize) -> Option<usize> {
    if chars.get(i) != Some(&'r') {
        return None;
    }
    let prefix_ok = match i {
        0 => true,
        _ if chars[i - 1] == 'b' => i < 2 || !is_ident(chars[i - 2]),
        _ => !is_ident(chars[i - 1]),
    };
    if !prefix_ok {
        return None;
    }
    let mut j = i + 1;
    while chars.get(j) == Some(&'#') {
        j += 1;
    }
    if chars.get(j) != Some(&'"') {
        return None;
    }
    let hashes = j - i - 1;
    let mut k = j + 1;
    while k < chars.len() {
        if chars[k] == '"' && (1..=hashes).all(|h| chars.get(k + h) == Some(&'#')) {
            return Some(k + 1 + hashes);
        }
        k += 1;
    }
    Some(chars.len())
}

/// End index (exclusive) of an escaped quoted literal whose body starts at `start`.
fn quoted_end(chars: &[char], start: usize, quote: char) -> usize {
    let mut k = start;
    while k < chars.len() {
        if chars[k] == '\\' {
            k += 2;
        } else if chars[k] == quote {
            return k + 1;
        } else {
            k += 1;
        }
    }
    chars.len()
}

/// End index (exclusive) of a Rust char literal at `i`; `None` for lifetimes and labels.
fn rust_char_end(chars: &[char], i: usize) -> Option<usize> {
    if chars.get(i) != Some(&'\'') {
        return None;
    }
    if chars.get(i + 1) == Some(&'\\') {
        return Some(quoted_end(chars, i + 3, '\''));
    }
    (chars.get(i + 2) == Some(&'\'')).then_some(i + 3)
}

/// Removes assert-family macro calls whose asserted operands are only literals/constants.
fn strip_constant_assert_macros(code: &str) -> String {
    let chars: Vec<char> = code.chars().collect();
    let mut out = String::with_capacity(code.len());
    let mut i = 0usize;
    while i < chars.len() {
        if !is_ident(chars[i]) || (i > 0 && is_ident(chars[i - 1])) {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && is_ident(chars[i]) {
            i += 1;
        }
        let name: String = chars[start..i].iter().collect();
        if ASSERT_MACROS.contains(&name.as_str())
            && let Some((open, close)) = macro_call_parens(&chars, i)
        {
            let args: String = chars[open + 1..close].iter().collect();
            let operands = if name.ends_with("_eq") || name.ends_with("_ne") {
                2
            } else {
                1
            };
            if is_constant_assertion(&args, operands) {
                i = close + 1;
                continue;
            }
        }
        out.push_str(&name);
    }
    out
}

fn skip_ws(chars: &[char], mut i: usize) -> usize {
    while chars.get(i).is_some_and(|c| c.is_whitespace()) {
        i += 1;
    }
    i
}

/// For `name ! ( … )` with `i` just past `name`, returns the indices of `(` and its match.
fn macro_call_parens(chars: &[char], i: usize) -> Option<(usize, usize)> {
    let bang = skip_ws(chars, i);
    if chars.get(bang) != Some(&'!') {
        return None;
    }
    let open = skip_ws(chars, bang + 1);
    if chars.get(open) != Some(&'(') {
        return None;
    }
    let mut depth = 0usize;
    for (k, &c) in chars.iter().enumerate().skip(open) {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some((open, k));
                }
            }
            _ => {}
        }
    }
    None
}

fn is_constant_assertion(args: &str, operands: usize) -> bool {
    let mut parts = Vec::new();
    let (mut depth, mut start) = (0usize, 0usize);
    for (k, c) in args.char_indices() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(&args[start..k]);
                start = k + 1;
            }
            _ => {}
        }
    }
    parts.push(&args[start..]);
    parts.len() >= operands && parts[..operands].iter().all(|p| is_constant_expr(p))
}

/// `true` when every atom of `expr` is a literal (`""`, `''`, number, bool) or a
/// `SCREAMING_CASE` constant, e.g. `2`, `false`, `1 == 1`, `MAX_LEN`.
fn is_constant_expr(expr: &str) -> bool {
    expr.split(|c: char| c.is_whitespace() || "()[]{}=!<>&|+-*/%^".contains(c))
        .filter(|atom| !atom.is_empty())
        .all(|atom| {
            matches!(atom, "\"\"" | "''" | "true" | "false")
                || atom.starts_with(|c: char| c.is_ascii_digit())
                || (atom.chars().any(|c| c.is_ascii_uppercase())
                    && atom
                        .chars()
                        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'))
        })
}
