//! Mechanical disk verification of acceptance-scenario-to-test traceability.
//!
//! Validates that every acceptance scenario maps to at least one real, non-placeholder test
//! symbol via [`swarm_core::scenario_trace::verify_scenario_mapping`], and that each mapped
//! test symbol appears at word boundaries in a readable candidate file under `worktree`
//! (including inline `#[cfg(test)]` modules inside `src/*.rs`) that passes
//! [`swarm_core::hollow::check_non_hollow_test_source`].

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use swarm_core::hollow::check_non_hollow_test_source;
use swarm_core::paths::normalize_repo_path;
use swarm_core::scenario_trace::{ScenarioTestRef, verify_scenario_mapping};

/// Verifies scenario-to-test mappings and confirms each referenced test symbol exists on disk
/// in a non-hollow candidate file under `worktree`.
///
/// Missing, deleted, escaped-symlink, directory, binary, and unreadable candidate paths are
/// safely skipped without panicking. Spawns zero LLM turns.
pub(crate) fn verify_ticket_scenario_tests(
    worktree: &Path,
    candidate_files: &[String],
    acceptance_scenarios: &[String],
    refs: &[ScenarioTestRef],
) -> Result<(), Vec<String>> {
    if acceptance_scenarios.is_empty() {
        return Ok(());
    }
    verify_scenario_mapping(acceptance_scenarios, refs)?;

    let loaded = load_candidate_files(worktree, candidate_files);
    let mut hollow_cache: BTreeMap<String, Result<(), String>> = BTreeMap::new();
    let mut errors = Vec::new();

    for item in refs {
        let test_name = item.test.trim();
        let scenario_name = item.scenario.trim();
        let matching_files: Vec<&(String, String)> = loaded
            .iter()
            .filter(|(_, content)| matches_test_symbol(content, test_name))
            .collect();

        if matching_files.is_empty() {
            errors.push(format!(
                "scenario test '{test_name}' for scenario '{scenario_name}' was not found at word boundaries in any readable candidate file"
            ));
            continue;
        }

        let mut hollow_failures = Vec::new();
        let mut passed = false;
        for (norm_path, content) in matching_files {
            let check = hollow_cache
                .entry(norm_path.clone())
                .or_insert_with(|| check_non_hollow_test_source(norm_path, content));
            match check {
                Ok(()) => {
                    passed = true;
                    break;
                }
                Err(reason) => {
                    hollow_failures.push(format!("{norm_path}: {reason}"));
                }
            }
        }

        if !passed {
            errors.push(format!(
                "scenario test '{test_name}' for scenario '{scenario_name}' only appears in hollow test file(s): {}",
                hollow_failures.join("; ")
            ));
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

fn load_candidate_files(worktree: &Path, candidate_files: &[String]) -> Vec<(String, String)> {
    let Ok(root) = fs::canonicalize(worktree) else {
        return Vec::new();
    };
    let unique_paths: BTreeSet<String> = candidate_files
        .iter()
        .filter_map(|raw| normalize_repo_path(raw))
        .collect();
    let mut loaded = Vec::with_capacity(unique_paths.len());
    for norm in unique_paths {
        let candidate = norm.split('/').fold(root.clone(), |acc, seg| acc.join(seg));
        let Ok(resolved) = fs::canonicalize(&candidate) else {
            continue;
        };
        if !resolved.starts_with(&root) {
            continue;
        }
        let Ok(meta) = fs::metadata(&resolved) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Ok(bytes) = fs::read(&resolved) else {
            continue;
        };
        if bytes.contains(&0) {
            continue;
        }
        let Ok(content) = String::from_utf8(bytes) else {
            continue;
        };
        loaded.push((norm, content));
    }
    loaded
}

fn matches_test_symbol(content: &str, raw_test: &str) -> bool {
    let trimmed = raw_test.trim();
    if trimmed.is_empty() {
        return false;
    }
    if contains_at_word_boundaries(content, trimmed) {
        return true;
    }
    test_symbol_leaf(trimmed).is_some_and(|leaf| contains_at_word_boundaries(content, leaf))
}

fn test_symbol_leaf(trimmed: &str) -> Option<&str> {
    let after_colon = trimmed.rsplit("::").next().unwrap_or(trimmed);
    let leaf = if trimmed.chars().any(char::is_whitespace) {
        after_colon
    } else {
        after_colon.rsplit('.').next().unwrap_or(after_colon)
    };
    let leaf = leaf.trim();
    (!leaf.is_empty() && leaf != trimmed).then_some(leaf)
}

fn contains_at_word_boundaries(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let mut offset = 0;
    while let Some(rel_idx) = haystack[offset..].find(needle) {
        let start = offset + rel_idx;
        let end = start + needle.len();
        let before_ok = haystack[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !is_word_char(c));
        let after_ok = haystack[end..]
            .chars()
            .next()
            .is_none_or(|c| !is_word_char(c));
        if before_ok && after_ok {
            return true;
        }
        let Some(step) = haystack[start..].chars().next().map(char::len_utf8) else {
            break;
        };
        offset = start + step;
    }
    false
}

const fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use swarm_core::scenario_trace::ScenarioTestRef;

    use super::verify_ticket_scenario_tests;

    type R = Result<(), Box<dyn std::error::Error>>;

    fn scenario_ref(scenario: &str, test: &str) -> ScenarioTestRef {
        ScenarioTestRef {
            scenario: scenario.to_owned(),
            test: test.to_owned(),
        }
    }

    fn write_file(root: &Path, rel: &str, content: &[u8]) -> R {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, content)?;
        Ok(())
    }

    #[test]
    fn empty_scenarios_returns_ok_without_reading_disk() {
        let missing_dir = Path::new("/nonexistent-swarm-scenario-check-dir");
        assert_eq!(
            verify_ticket_scenario_tests(missing_dir, &[], &[], &[]),
            Ok(())
        );
    }

    #[test]
    fn rejects_missing_scenario_mapping() -> R {
        let dir = tempfile::tempdir()?;
        let scenarios = vec!["Alpha works".to_owned(), "Beta fails gracefully".to_owned()];
        let refs = vec![scenario_ref("Alpha works", "test_alpha")];

        let Err(errors) = verify_ticket_scenario_tests(dir.path(), &[], &scenarios, &refs) else {
            return Err("expected missing scenario mapping error".into());
        };
        assert_eq!(errors.len(), 1, "unexpected errors: {errors:?}");
        assert!(errors[0].contains("Beta fails gracefully"));
        assert!(errors[0].contains("not covered"));
        Ok(())
    }

    #[test]
    fn rejects_nonexistent_test_symbol_and_enforces_word_boundaries() -> R {
        let dir = tempfile::tempdir()?;
        write_file(
            dir.path(),
            "tests/auth.rs",
            br"
#[test]
fn test_login_succeeds_with_token() {
    let ok = perform_login();
    assert!(ok);
}
",
        )?;
        let files = vec!["tests/auth.rs".to_owned()];
        let scenarios = vec!["Missing symbol".to_owned(), "Partial word".to_owned()];
        let refs = vec![
            scenario_ref("Missing symbol", "tests::does_not_exist"),
            scenario_ref("Partial word", "test_login"),
        ];

        let Err(errors) = verify_ticket_scenario_tests(dir.path(), &files, &scenarios, &refs)
        else {
            return Err("expected nonexistent symbol errors".into());
        };
        assert_eq!(errors.len(), 2, "unexpected errors: {errors:?}");
        assert!(errors[0].contains("tests::does_not_exist"));
        assert!(errors[0].contains("Missing symbol"));
        assert!(errors[1].contains("test_login"));
        assert!(errors[1].contains("Partial word"));
        Ok(())
    }

    #[test]
    fn rejects_hollow_test_file_with_check_reason() -> R {
        let dir = tempfile::tempdir()?;
        write_file(
            dir.path(),
            "tests/hollow.rs",
            br"
#[test]
fn hollow_case() {
    assert!(true);
}
",
        )?;
        let files = vec!["tests/hollow.rs".to_owned()];
        let scenarios = vec!["Hollow case".to_owned()];
        let refs = vec![scenario_ref("Hollow case", "hollow_case")];

        let Err(errors) = verify_ticket_scenario_tests(dir.path(), &files, &scenarios, &refs)
        else {
            return Err("expected hollow test error".into());
        };
        assert_eq!(errors.len(), 1, "unexpected errors: {errors:?}");
        assert!(errors[0].contains("hollow_case"));
        assert!(errors[0].contains("tests/hollow.rs"));
        assert!(errors[0].contains("no non-trivial observable assertion"));
        Ok(())
    }

    #[test]
    fn passes_for_inline_cfg_test_in_src_rs_with_backslash_path() -> R {
        let dir = tempfile::tempdir()?;
        write_file(
            dir.path(),
            "src/widget.rs",
            br"
pub fn compute(x: i32) -> i32 {
    x + 1
}

#[cfg(test)]
mod tests {
    use super::compute;

    #[test]
    fn inline_happy_path() {
        assert_eq!(compute(41), 42);
    }
}
",
        )?;
        let files = vec![r".\src\widget.rs".to_owned(), "src/widget.rs".to_owned()];
        let scenarios = vec!["Computes successor".to_owned()];
        let refs = vec![scenario_ref(
            "Computes successor",
            "tests::inline_happy_path",
        )];

        assert_eq!(
            verify_ticket_scenario_tests(dir.path(), &files, &scenarios, &refs),
            Ok(())
        );
        Ok(())
    }

    #[test]
    fn passes_for_external_test_file_and_skips_bad_candidates() -> R {
        let dir = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        write_file(
            outside.path(),
            "escape.rs",
            br"
#[test]
fn escaped_symbol() {
    assert_eq!(run_outside(), 1);
}
",
        )?;
        write_file(
            dir.path(),
            "tests/integration.rs",
            br"
#[test]
fn external_happy_path() {
    let status = fetch_status();
    assert_eq!(status, 200);
}
",
        )?;
        write_file(dir.path(), "tests/binary.bin", &[0x00, 0x01, 0xff, 0xfe])?;
        write_file(dir.path(), "tests/bad_utf8.rs", &[0xff, 0xfe, b'a', b'b'])?;
        fs::create_dir_all(dir.path().join("tests/subdir"))?;

        #[cfg(unix)]
        std::os::unix::fs::symlink(
            outside.path().join("escape.rs"),
            dir.path().join("tests/escape_link.rs"),
        )?;

        let files = vec![
            "tests/deleted.rs".to_owned(),
            "tests/binary.bin".to_owned(),
            "tests/bad_utf8.rs".to_owned(),
            "tests/subdir".to_owned(),
            "../outside/escape.rs".to_owned(),
            "tests/escape_link.rs".to_owned(),
            r"tests\integration.rs".to_owned(),
        ];
        let scenarios = vec![
            "External test runs".to_owned(),
            "Escaped file ignored".to_owned(),
        ];
        let refs = vec![
            scenario_ref("External test runs", "external_happy_path"),
            scenario_ref("Escaped file ignored", "escaped_symbol"),
        ];

        let Err(errors) = verify_ticket_scenario_tests(dir.path(), &files, &scenarios, &refs)
        else {
            return Err("expected escaped symlink symbol to be skipped and rejected".into());
        };
        assert_eq!(errors.len(), 1, "unexpected errors: {errors:?}");
        assert!(errors[0].contains("escaped_symbol"));

        let ok_scenarios = vec!["External test runs".to_owned()];
        let ok_refs = vec![scenario_ref("External test runs", "external_happy_path")];
        assert_eq!(
            verify_ticket_scenario_tests(dir.path(), &files, &ok_scenarios, &ok_refs),
            Ok(())
        );
        Ok(())
    }

    #[test]
    fn passes_when_symbol_exists_in_both_hollow_and_real_files() -> R {
        let dir = tempfile::tempdir()?;
        write_file(
            dir.path(),
            "tests/a_hollow.rs",
            br"
#[test]
fn shared_case() {
    assert!(true);
}
",
        )?;
        write_file(
            dir.path(),
            "tests/b_real.rs",
            br"
#[test]
fn shared_case() {
    let actual = run_service();
    assert_eq!(actual, 1);
}
",
        )?;
        let files = vec!["tests/a_hollow.rs".to_owned(), "tests/b_real.rs".to_owned()];
        let scenarios = vec!["Shared case passes".to_owned()];
        let refs = vec![scenario_ref("Shared case passes", "shared_case")];

        assert_eq!(
            verify_ticket_scenario_tests(dir.path(), &files, &scenarios, &refs),
            Ok(())
        );
        Ok(())
    }

    #[test]
    fn supports_dot_qualified_and_spaced_test_names() -> R {
        let dir = tempfile::tempdir()?;
        write_file(
            dir.path(),
            "Tests/AppTests.swift",
            br"
final class AppTests {
    func testOfflineFallback() {
        XCTAssertEqual(loadCached(), expected)
    }
}
",
        )?;
        write_file(
            dir.path(),
            "ui/app.test.ts",
            br#"
it("GET /health returns 200", () => {
    expect(status).toBe(200);
});
"#,
        )?;
        let files = vec![
            "Tests/AppTests.swift".to_owned(),
            "ui/app.test.ts".to_owned(),
        ];
        let scenarios = vec![
            "Offline fallback".to_owned(),
            "Health endpoint returns 200".to_owned(),
        ];
        let refs = vec![
            scenario_ref("Offline fallback", "AppTests.testOfflineFallback"),
            scenario_ref("Health endpoint returns 200", "GET /health returns 200"),
        ];

        assert_eq!(
            verify_ticket_scenario_tests(dir.path(), &files, &scenarios, &refs),
            Ok(())
        );
        Ok(())
    }
}
