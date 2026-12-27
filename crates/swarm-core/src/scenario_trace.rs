//! Pure acceptance-scenario to test traceability verification.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

/// Placeholder test identifiers rejected by [`verify_scenario_mapping`].
const PLACEHOLDER_TEST_NAMES: [&str; 5] = ["todo", "tbd", "none", "n/a", "manual"];

/// Links one ticket acceptance scenario to a concrete test name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScenarioTestRef {
    pub scenario: String,
    pub test: String,
}

/// Verifies that every entry in `acceptance_scenarios` is traced to at least one
/// non-blank, non-placeholder test reference, and that every entry in `refs`
/// matches a single scenario with no duplicate `(scenario_index, normalized_test)` pairs.
///
/// Returns `Ok(())` when `acceptance_scenarios` is empty.
pub fn verify_scenario_mapping(
    acceptance_scenarios: &[String],
    refs: &[ScenarioTestRef],
) -> Result<(), Vec<String>> {
    if acceptance_scenarios.is_empty() {
        return Ok(());
    }

    let norm_scenarios: Vec<String> = acceptance_scenarios
        .iter()
        .map(|s| normalize_text(s))
        .collect();
    let mut errors = Vec::new();
    let mut seen_pairs: BTreeSet<(usize, String)> = BTreeSet::new();
    let mut covered: Vec<bool> = vec![false; acceptance_scenarios.len()];

    for (ref_pos, item) in refs.iter().enumerate() {
        let candidate_scenario = normalize_text(&item.scenario);
        let norm_test = normalize_text(&item.test);

        let matched_idx = if candidate_scenario.is_empty() {
            errors.push(format!(
                "scenario_trace[{ref_pos}].scenario must not be blank"
            ));
            None
        } else {
            match match_scenario(
                &norm_scenarios,
                item.scenario.trim(),
                &candidate_scenario,
                ref_pos,
            ) {
                Ok(idx) => Some(idx),
                Err(msg) => {
                    errors.push(msg);
                    None
                }
            }
        };

        let valid_test = if norm_test.is_empty() {
            errors.push(format!("scenario_trace[{ref_pos}].test must not be blank"));
            false
        } else if PLACEHOLDER_TEST_NAMES.contains(&norm_test.as_str()) {
            errors.push(format!(
                "scenario_trace[{ref_pos}].test '{}' is a placeholder",
                item.test.trim()
            ));
            false
        } else {
            true
        };

        if let Some(idx) = matched_idx
            && valid_test
        {
            if !seen_pairs.insert((idx, norm_test)) {
                errors.push(format!(
                    "scenario_trace[{ref_pos}] duplicates mapping for scenario {} and test '{}'",
                    idx + 1,
                    item.test.trim()
                ));
            }
            if let Some(flag) = covered.get_mut(idx) {
                *flag = true;
            }
        }
    }

    for (idx, is_covered) in covered.iter().enumerate() {
        if !is_covered {
            let label = acceptance_scenarios[idx].trim();
            if label.is_empty() {
                errors.push(format!(
                    "acceptance scenario {} is blank and cannot be covered",
                    idx + 1
                ));
            } else {
                errors.push(format!(
                    "acceptance scenario {} is not covered by any test: '{label}'",
                    idx + 1
                ));
            }
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

pub(crate) fn normalize_text(value: &str) -> String {
    value
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

fn match_scenario(
    norm_scenarios: &[String],
    raw_ref: &str,
    norm_ref: &str,
    ref_pos: usize,
) -> Result<usize, String> {
    let exact = matching_indices(norm_scenarios, |s| !s.is_empty() && s == norm_ref);
    if let Some(result) = resolve_matches(&exact, raw_ref, ref_pos, "exact") {
        return result;
    }

    let prefix = matching_indices(norm_scenarios, |s| !s.is_empty() && s.starts_with(norm_ref));
    if let Some(result) = resolve_matches(&prefix, raw_ref, ref_pos, "prefix") {
        return result;
    }

    let substring = matching_indices(norm_scenarios, |s| !s.is_empty() && s.contains(norm_ref));
    if let Some(result) = resolve_matches(&substring, raw_ref, ref_pos, "substring") {
        return result;
    }

    Err(format!(
        "scenario_trace[{ref_pos}].scenario '{raw_ref}' does not match any acceptance scenario"
    ))
}

fn matching_indices(norm_scenarios: &[String], predicate: impl Fn(&str) -> bool) -> Vec<usize> {
    norm_scenarios
        .iter()
        .enumerate()
        .filter_map(|(idx, scenario)| predicate(scenario).then_some(idx))
        .collect()
}

fn resolve_matches(
    matches: &[usize],
    raw_ref: &str,
    ref_pos: usize,
    kind: &str,
) -> Option<Result<usize, String>> {
    match matches {
        [] => None,
        [only] => Some(Ok(*only)),
        many => Some(Err(format!(
            "scenario_trace[{ref_pos}].scenario '{raw_ref}' is ambiguous ({kind} match for scenarios {})",
            format_one_based(many)
        ))),
    }
}

fn format_one_based(indices: &[usize]) -> String {
    indices
        .iter()
        .map(|idx| (idx + 1).to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::{ScenarioTestRef, verify_scenario_mapping};

    fn scenarios(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    fn r(scenario: &str, test: &str) -> ScenarioTestRef {
        ScenarioTestRef {
            scenario: scenario.to_owned(),
            test: test.to_owned(),
        }
    }

    #[test]
    fn empty_scenarios_always_ok() {
        assert_eq!(verify_scenario_mapping(&[], &[]), Ok(()));
        assert_eq!(verify_scenario_mapping(&[], &[r("", "todo")]), Ok(()));
    }

    #[test]
    fn exact_normalized_prefix_and_substring_matching() {
        let s = scenarios(&[
            "Happy Path: login succeeds",
            "Error Path: invalid token returns 401",
            "Offline Mode: serves cached profile",
        ]);
        let refs = vec![
            r("  happy   PATH:\tlogin succeeds  ", "auth::login_ok"),
            r("error path: invalid", "auth::invalid_token_401"),
            r("cached profile", "profile::offline_cache"),
        ];
        assert_eq!(verify_scenario_mapping(&s, &refs), Ok(()));
    }

    #[test]
    fn exact_match_wins_over_prefix_of_longer_scenario() {
        let s = scenarios(&["Login succeeds", "Login succeeds with MFA"]);
        let refs = vec![
            r("login succeeds", "auth::login_basic"),
            r("login succeeds with mfa", "auth::login_mfa"),
        ];
        assert_eq!(verify_scenario_mapping(&s, &refs), Ok(()));
    }

    #[test]
    fn allows_one_to_many_and_many_to_one() {
        let s = scenarios(&["Create order", "Cancel order", "Refund payment"]);
        let refs = vec![
            r("Create order", "orders::create_valid"),
            r("Create order", "orders::create_idempotent"),
            r("Cancel order", "orders::lifecycle_flow"),
            r("Refund payment", "orders::lifecycle_flow"),
        ];
        assert_eq!(verify_scenario_mapping(&s, &refs), Ok(()));
    }

    #[test]
    fn rejects_blank_scenario_and_blank_test() -> Result<(), String> {
        let s = scenarios(&["User signs in"]);
        let refs = vec![r("   \t ", "  \n ")];
        let Err(errors) = verify_scenario_mapping(&s, &refs) else {
            return Err("expected validation errors for blank fields".to_owned());
        };
        assert!(
            errors
                .iter()
                .any(|e| e.contains("scenario must not be blank"))
        );
        assert!(errors.iter().any(|e| e.contains("test must not be blank")));
        assert!(errors.iter().any(|e| e.contains("not covered")));
        Ok(())
    }

    #[test]
    fn rejects_placeholder_test_names_case_insensitive_after_trim() -> Result<(), String> {
        let s = scenarios(&["User signs in"]);
        for placeholder in [
            "todo", " TODO ", "tbd", "TBD", "none", "None", "n/a", " N/A ", "manual", "Manual",
        ] {
            let Err(errors) = verify_scenario_mapping(&s, &[r("User signs in", placeholder)])
            else {
                return Err(format!(
                    "expected placeholder '{placeholder}' to be rejected"
                ));
            };
            assert!(
                errors.iter().any(|e| e.contains("placeholder")),
                "missing placeholder error for '{placeholder}': {errors:?}"
            );
            assert!(
                errors.iter().any(|e| e.contains("not covered")),
                "placeholder should not count as coverage for '{placeholder}': {errors:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn allows_non_placeholder_test_names_containing_placeholder_words() {
        let s = scenarios(&["User signs in"]);
        let refs = vec![r("User signs in", "auth::manual_retry_todo_flow")];
        assert_eq!(verify_scenario_mapping(&s, &refs), Ok(()));
    }

    #[test]
    fn rejects_unmatched_and_ambiguous_scenarios() -> Result<(), String> {
        let s = scenarios(&["User signs in", "User signs out", "Token refresh fails"]);
        let refs = vec![
            r("Delete account", "auth::delete"),
            r("User signs", "auth::signs"),
            r("signs", "auth::signs_sub"),
            r("Token refresh", "auth::refresh_ok"),
        ];
        let Err(errors) = verify_scenario_mapping(&s, &refs) else {
            return Err("expected unmatched and ambiguous errors".to_owned());
        };
        let has_err = |msg: &str| errors.iter().any(|e| e.contains(msg));
        assert!(has_err("does not match"));
        assert!(errors.iter().any(|e| {
            e.contains("ambiguous") && e.contains("prefix match") && e.contains("1, 2")
        }));
        assert!(errors.iter().any(|e| {
            e.contains("ambiguous") && e.contains("substring match") && e.contains("1, 2")
        }));
        assert!(has_err("scenario 1 is not covered"));
        assert!(has_err("scenario 2 is not covered"));
        assert!(!has_err("scenario 3 is not covered"));
        Ok(())
    }

    #[test]
    fn rejects_duplicate_exact_scenario_entries() -> Result<(), String> {
        let s = scenarios(&["Same text", "Same text"]);
        let refs = vec![r("same text", "tests::one")];
        let Err(errors) = verify_scenario_mapping(&s, &refs) else {
            return Err("expected ambiguous exact match".to_owned());
        };
        assert!(errors.iter().any(|e| {
            e.contains("ambiguous") && e.contains("exact match") && e.contains("1, 2")
        }));
        Ok(())
    }

    #[test]
    fn rejects_duplicate_scenario_index_and_normalized_test_pair() -> Result<(), String> {
        let s = scenarios(&["Create order", "Delete order"]);
        let refs = vec![
            r("Create order", "Orders::Create_OK"),
            r("create", "  orders::create_ok  "),
            r("Delete order", "orders::delete_ok"),
        ];
        let Err(errors) = verify_scenario_mapping(&s, &refs) else {
            return Err("expected duplicate mapping error".to_owned());
        };
        assert_eq!(errors.len(), 1, "unexpected errors: {errors:?}");
        assert!(errors[0].contains("duplicates mapping for scenario 1"));
        Ok(())
    }

    #[test]
    fn rejects_missing_scenario_coverage() -> Result<(), String> {
        let s = scenarios(&["Alpha", "Beta", "Gamma"]);
        let refs = vec![r("Alpha", "test_alpha"), r("Gamma", "test_gamma")];
        let Err(errors) = verify_scenario_mapping(&s, &refs) else {
            return Err("expected missing coverage error".to_owned());
        };
        assert_eq!(errors.len(), 1, "unexpected errors: {errors:?}");
        assert!(errors[0].contains("scenario 2 is not covered"));
        assert!(errors[0].contains("Beta"));
        Ok(())
    }

    #[test]
    fn rejects_blank_acceptance_scenario_entry() -> Result<(), String> {
        let s = scenarios(&["Alpha", "   "]);
        let refs = vec![r("Alpha", "test_alpha")];
        let Err(errors) = verify_scenario_mapping(&s, &refs) else {
            return Err("expected blank acceptance scenario error".to_owned());
        };
        assert_eq!(errors.len(), 1, "unexpected errors: {errors:?}");
        assert!(errors[0].contains("scenario 2 is blank"));
        Ok(())
    }

    #[test]
    fn serde_round_trip_preserves_fields() -> Result<(), serde_json::Error> {
        let original = r("Happy path", "crate::happy_test");
        let json = serde_json::to_string(&original)?;
        let decoded: ScenarioTestRef = serde_json::from_str(&json)?;
        assert_eq!(decoded, original);
        Ok(())
    }
}
