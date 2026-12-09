use crate::core::advisor::BriefProposal;
use crate::core::pdd::matches_simple_glob;

/// Code/config extensions accepted for top-level repo files without a `/` separator (e.g. `Cargo.toml`).
const TOP_LEVEL_FILE_EXTS: &[&str] = &[
    "toml", "lock", "rs", "ts", "tsx", "js", "jsx", "json", "yaml", "yml", "md", "sh", "css",
    "html", "py", "go", "txt",
];

/// Extracts normalized repo-relative file/glob paths referenced in a brief's `goal` and
/// `locked_decisions`, ignoring URLs, absolute `/api/...` routes, `..` traversal, and prose ratios.
// ponytail: BriefProposal has no dedicated `owned_paths` field yet, so guard 4 extracts paths/globs
// mentioned in `goal` and `locked_decisions`; a brief that names no files cannot trigger an overlap.
pub fn extract_brief_owned_paths(brief: &BriefProposal) -> Vec<String> {
    let mut out = Vec::new();
    for text in std::iter::once(brief.goal.as_str())
        .chain(brief.locked_decisions.iter().map(String::as_str))
    {
        for raw in text.split_whitespace() {
            if let Some(norm) = extract_repo_path_token(raw)
                && !out.contains(&norm)
            {
                out.push(norm);
            }
        }
    }
    out
}

/// Returns `true` when two repo-relative file paths or glob patterns overlap.
pub fn paths_overlap(a: &str, b: &str) -> bool {
    let (na, nb) = (normalize_owned_path(a), normalize_owned_path(b));
    if na.is_empty() || nb.is_empty() {
        return false;
    }
    if na == nb || matches_simple_glob(&na, &nb) || matches_simple_glob(&nb, &na) {
        return true;
    }
    let (segs_a, segs_b) = (pattern_segments(&na), pattern_segments(&nb));
    wildcard_overlap(
        &segs_a,
        &segs_b,
        |s| *s == "**",
        |sa, sb| {
            wildcard_overlap(
                sa.as_bytes(),
                sb.as_bytes(),
                |c| *c == b'*',
                |ca, cb| *ca == b'?' || *cb == b'?' || ca == cb,
            )
        },
    )
}

pub(crate) fn normalize_owned_path(raw: &str) -> String {
    let mut norm = raw.trim().replace('\\', "/");
    while let Some(rest) = norm.strip_prefix("./") {
        norm = rest.to_owned();
    }
    norm
}

fn extract_repo_path_token(raw: &str) -> Option<String> {
    let mut tok = raw.trim_start_matches(['`', '\'', '"', '(', '[', '<', '{']);
    loop {
        let next =
            tok.trim_end_matches(['`', '\'', '"', ')', ']', '>', '}', ',', ';', ':', '!', '?']);
        let next = if next.ends_with('.') && !next.ends_with("..") {
            &next[..next.len() - 1]
        } else {
            next
        };
        if next.len() == tok.len() {
            break;
        }
        tok = next;
    }
    if tok.is_empty() || tok.contains("://") {
        return None;
    }
    if let Some((path_part, frag)) = tok.rsplit_once('#')
        && is_line_fragment(frag)
    {
        tok = path_part;
    }
    if let Some((path_part, suffix)) = tok.split_once(':')
        && is_line_col_suffix(suffix)
    {
        tok = path_part;
    }
    if tok.is_empty()
        || tok.starts_with(['/', '\\'])
        || tok.contains("..")
        || tok.contains("//")
        || tok
            .chars()
            .any(|c| matches!(c, '{' | '}' | '?' | '#' | '@' | ':'))
    {
        return None;
    }
    let norm = normalize_owned_path(tok);
    let trailing_slash = norm.ends_with('/');
    let segs: Vec<&str> = norm.trim_end_matches('/').split('/').collect();
    if !segs.first()?.chars().any(|c| c.is_ascii_alphabetic())
        || !segs.iter().all(|s| {
            !s.is_empty()
                && *s != "."
                && *s != ".."
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '*'))
        })
    {
        return None;
    }
    let last = *segs.last()?;
    if norm.contains('/') {
        let has_ext = last.rsplit_once('.').is_some_and(|(stem, ext)| {
            !stem.is_empty()
                && (1..=10).contains(&ext.len())
                && ext.chars().all(|c| c.is_ascii_alphanumeric())
        });
        (trailing_slash || norm.contains('*') || has_ext).then_some(norm)
    } else {
        let is_top_level = last.rsplit_once('.').is_some_and(|(stem, ext)| {
            !stem.is_empty()
                && stem.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
                && TOP_LEVEL_FILE_EXTS
                    .iter()
                    .any(|allowed| ext.eq_ignore_ascii_case(allowed))
        });
        is_top_level.then_some(norm)
    }
}

fn is_line_fragment(frag: &str) -> bool {
    let Some(rest) = frag.strip_prefix(['L', 'l']) else {
        return false;
    };
    if let Some((start, end)) = rest.split_once('-') {
        let end = end.strip_prefix(['L', 'l']).unwrap_or(end);
        is_digits(start) && is_digits(end)
    } else {
        is_digits(rest)
    }
}

fn is_line_col_suffix(suffix: &str) -> bool {
    let mut parts = suffix.split([':', '-']);
    let Some(first) = parts.next() else {
        return false;
    };
    is_digits(first) && parts.all(is_digits)
}

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn pattern_segments(pattern: &str) -> Vec<&str> {
    if let Some(dir) = pattern.strip_suffix('/') {
        let mut segs: Vec<&str> = dir.split('/').filter(|s| !s.is_empty()).collect();
        segs.push("**");
        segs
    } else {
        pattern.split('/').filter(|s| !s.is_empty()).collect()
    }
}

fn wildcard_overlap<T>(
    a: &[T],
    b: &[T],
    is_wild: impl Fn(&T) -> bool,
    eq_elem: impl Fn(&T, &T) -> bool,
) -> bool {
    let (m, n) = (a.len(), b.len());
    let mut dp = vec![vec![false; n + 1]; m + 1];
    dp[m][n] = true;
    for i in (0..=m).rev() {
        for j in (0..=n).rev() {
            let mut ok = dp[i][j];
            if i < m && is_wild(&a[i]) {
                ok = ok || dp[i + 1][j] || (j < n && dp[i][j + 1]);
            }
            if j < n && is_wild(&b[j]) {
                ok = ok || dp[i][j + 1] || (i < m && dp[i + 1][j]);
            }
            if !ok && i < m && j < n && !is_wild(&a[i]) && !is_wild(&b[j]) && eq_elem(&a[i], &b[j])
            {
                ok = dp[i + 1][j + 1];
            }
            dp[i][j] = ok;
        }
    }
    dp[0][0]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::advisor::BriefStatus;
    use crate::core::types::{ProofTier, WorkflowMode};

    fn brief_with_goal(goal: &str, decisions: Vec<&str>) -> BriefProposal {
        BriefProposal {
            id: "brief-line-test".to_owned(),
            title: "Line Citation".to_owned(),
            goal: goal.to_owned(),
            locked_decisions: decisions.into_iter().map(ToOwned::to_owned).collect(),
            proof_tier: ProofTier::Stateful,
            workflow_mode: WorkflowMode::Standard,
            status: BriefStatus::Pending,
            launched_run_id: None,
            created_at_utc: "2026-12-08T00:00:00Z".to_owned(),
        }
    }

    #[test]
    fn extracts_file_line_col_hash_and_top_level_paths_while_ignoring_urls() {
        let brief = brief_with_goal(
            "Fix `src/core/campaign.rs:42` and src/adapters/hub_web.rs:108:12 now.\n\
             Also check `src/core/advisor.rs#L15` and src/core/pdd.rs#L10-L20 plus Cargo.toml.\n\
             Ignore https://example.com/a/b.rs:42, http://127.0.0.1:7742/a.rs, foo:bar, example.com, and C:/win/file.rs.",
            vec!["Verify `src/adapters/broker_gates.rs:120-135` stays atomic."],
        );
        let paths = extract_brief_owned_paths(&brief);
        for expected in [
            "src/core/campaign.rs",
            "src/adapters/hub_web.rs",
            "src/core/advisor.rs",
            "src/core/pdd.rs",
            "Cargo.toml",
            "src/adapters/broker_gates.rs",
        ] {
            assert!(
                paths.contains(&expected.to_owned()),
                "missing '{expected}' in {paths:?}"
            );
        }
        assert!(paths_overlap("src/core/campaign.rs", &paths[0]));
        assert!(paths_overlap("src/core/**", &paths[0]));
        for rejected in [
            "example.com",
            "foo:bar",
            "C:/win/file.rs",
            "127.0.0.1",
            "https://example.com/a/b.rs",
        ] {
            assert!(
                !paths.iter().any(|p| p.contains(rejected)),
                "must not extract '{rejected}': {paths:?}"
            );
        }
    }
}
