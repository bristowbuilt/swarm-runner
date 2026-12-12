use crate::core::advisor::BriefProposal;

const TOP_LEVEL_FILE_EXTS: &[&str] = &[
    "toml", "lock", "rs", "ts", "tsx", "js", "jsx", "json", "yaml", "yml", "md", "sh", "css",
    "html", "py", "go", "txt",
];

const EXTENSIONLESS_PATH_ROOTS: &[&str] = &[
    "packs", "scripts", "bin", ".swarm", ".github", "tools", "hooks", "cmd", "ci", "ops", "deploy",
    "infra", "docker", "nix", "hack", "testdata", "fixtures",
];

const EXTENSIONLESS_SCRIPT_NAMES: &[&str] = &[
    "check",
    "ctl",
    "bench",
    "Makefile",
    "Dockerfile",
    "Justfile",
    "Procfile",
    "gradlew",
    "mvnw",
];

/// Extracts normalized repo-relative file or directory-prefix paths mentioned in a brief's
/// `goal` and `locked_decisions`, ignoring URLs, absolute routes, `..` traversal, and ratios.
pub fn extract_brief_owned_paths(brief: &BriefProposal) -> Vec<String> {
    let mut out = Vec::new();
    for text in std::iter::once(brief.goal.as_str())
        .chain(brief.locked_decisions.iter().map(String::as_str))
    {
        for raw in text.split_whitespace() {
            if let Some(norm) = extract_path_word(raw)
                && !out.contains(&norm)
            {
                out.push(norm);
            }
        }
    }
    out
}

/// Returns `true` when two repo-relative paths refer to the same path or one is a directory
/// prefix of the other (treating trailing `/` or `*` globs as directory prefixes).
pub fn paths_overlap(a: &str, b: &str) -> bool {
    let (na, nb) = (normalize_path(a), normalize_path(b));
    if na.is_empty() || nb.is_empty() {
        return false;
    }
    if na.starts_with('*') || nb.starts_with('*') {
        return true;
    }
    let (pa, pb) = (path_prefix(&na), path_prefix(&nb));
    pa == pb || is_dir_prefix(pa, pb) || is_dir_prefix(pb, pa)
}

fn normalize_path(raw: &str) -> String {
    let mut norm = raw.trim().replace('\\', "/");
    while let Some(rest) = norm.strip_prefix("./") {
        norm = rest.to_owned();
    }
    norm
}

fn path_prefix(norm: &str) -> &str {
    let without_glob = norm.split_once('*').map_or(norm, |(head, _)| head);
    without_glob.trim_end_matches('/')
}

fn is_dir_prefix(prefix: &str, path: &str) -> bool {
    !prefix.is_empty()
        && path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn extract_path_word(raw: &str) -> Option<String> {
    let tok = raw
        .trim_end_matches(['.', ',', ';', ':', '!', '?'])
        .trim_matches([
            '`', '\'', '"', '(', ')', '[', ']', '<', '>', '{', '}', ',', ';', '!', '?',
        ])
        .trim_end_matches(':');
    let tok = tok
        .strip_suffix('.')
        .filter(|s| !s.ends_with('.'))
        .unwrap_or(tok);
    if tok.is_empty() || tok.contains("://") {
        return None;
    }
    let tok = strip_line_ref(tok);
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
    let norm = normalize_path(tok);
    let segs: Vec<&str> = norm.trim_end_matches('/').split('/').collect();
    if !segs.first()?.chars().any(|c| c.is_ascii_alphabetic())
        || !segs.iter().all(|s| {
            !s.is_empty()
                && *s != "."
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
        let is_extensionless_script = !last.contains('.')
            && last.chars().any(|c| c.is_ascii_alphabetic())
            && ((segs.len() >= 2 && EXTENSIONLESS_PATH_ROOTS.contains(&segs[0]))
                || (segs.len() >= 3 && EXTENSIONLESS_SCRIPT_NAMES.contains(&last)));
        (norm.ends_with('/') || norm.contains('*') || has_ext || is_extensionless_script)
            .then_some(norm)
    } else {
        last.rsplit_once('.')
            .is_some_and(|(stem, ext)| {
                stem.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
                    && TOP_LEVEL_FILE_EXTS
                        .iter()
                        .any(|allowed| ext.eq_ignore_ascii_case(allowed))
            })
            .then_some(norm)
    }
}

fn strip_line_ref(mut tok: &str) -> &str {
    if let Some((path, frag)) = tok.rsplit_once('#')
        && let Some(rest) = frag.strip_prefix(['L', 'l'])
        && !rest.is_empty()
        && rest
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'-' | b'L' | b'l'))
    {
        tok = path;
    }
    if let Some((path, suffix)) = tok.split_once(':')
        && suffix.bytes().next().is_some_and(|b| b.is_ascii_digit())
        && suffix
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b':' | b'-'))
    {
        tok = path;
    }
    tok
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::advisor::BriefStatus;
    use crate::core::types::{ProofTier, WorkflowMode};

    #[test]
    fn extracts_repo_paths_and_checks_prefix_overlap() {
        let brief = BriefProposal {
            id: "brief-line-test".to_owned(),
            title: "Line Citation".to_owned(),
            goal: "Fix `src/core/campaign.rs:42` and src/adapters/hub_web.rs:108:12 now.\n\
                   Also check `src/core/advisor.rs#L15` and src/core/pdd.rs#L10-L20 plus Cargo.toml.\n\
                   Ignore https://example.com/a/b.rs:42, http://127.0.0.1:7742/a.rs, foo:bar, example.com, and C:/win/file.rs."
                .to_owned(),
            locked_decisions: vec!["Verify `src/adapters/broker_gates.rs:120-135` stays atomic.".to_owned()],
            proof_tier: ProofTier::Standard,
            workflow_mode: WorkflowMode::Standard,
            benchmark_required: false,
            status: BriefStatus::Pending,
            launched_run_id: None,
            created_at_utc: "2026-12-08T00:00:00Z".to_owned(),
        };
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
                "missing '{expected}': {paths:?}"
            );
        }
        assert!(paths_overlap(
            "src/core/campaign.rs",
            "src/core/campaign.rs"
        ));
        assert!(paths_overlap("src/core/**", "src/core/campaign.rs"));
        assert!(paths_overlap("src/core/", "src/core/campaign.rs"));
        assert!(!paths_overlap("src/core", "src/core_extra/campaign.rs"));
        assert!(!paths_overlap("src/core/**", "src/adapters/**"));
        for rejected in [
            "example.com",
            "foo:bar",
            "C:/win/file.rs",
            "127.0.0.1",
            "https://example.com/a/b.rs",
        ] {
            assert!(
                !paths.iter().any(|p| p.contains(rejected)),
                "extracted '{rejected}': {paths:?}"
            );
        }
    }
}
