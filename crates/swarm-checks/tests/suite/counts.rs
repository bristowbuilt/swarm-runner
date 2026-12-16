//! Structured test-count parsing across runner formats.

use swarm_checks::test_counts::has_build_error;
use swarm_checks::{TestCounts, parse_test_counts};

fn counts(total: u32, failed: u32) -> TestCounts {
    TestCounts { total, failed }
}

#[test]
fn cargo_summaries_sum_across_binaries() {
    let out = "running 2 tests\ntest result: FAILED. 1 passed; 1 failed; 3 ignored; 0 measured\n\
               test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured\n";
    assert_eq!(parse_test_counts(out), Some(counts(6, 1)));
}

#[test]
fn junit_counts_suites_not_the_wrapper() {
    let out = r#"<testsuites tests="9" failures="9">
<testsuite name="a" tests="3" failures="1" errors="1"></testsuite>
<testsuite name="b" tests="2" failures="0"></testsuite></testsuites>"#;
    assert_eq!(parse_test_counts(out), Some(counts(5, 2)));
}

#[test]
fn pytest_summary_and_collection_errors() {
    assert_eq!(
        parse_test_counts("=== 1 failed, 2 passed, 1 skipped in 0.12s ==="),
        Some(counts(3, 1))
    );
    assert_eq!(parse_test_counts("3 passed in 0.01s"), Some(counts(3, 0)));
    // Only collection errors: nothing ran, so it did not "compile".
    assert_eq!(parse_test_counts("==== 1 error in 0.10s ===="), None);
}

#[test]
fn tap_plan_and_not_ok_lines() {
    let out = "TAP version 13\n1..3\nok 1 - a\nnot ok 2 - b\nok 3 - c\n";
    assert_eq!(parse_test_counts(out), Some(counts(3, 1)));
}

#[test]
fn unrecognized_output_and_build_errors() {
    assert_eq!(parse_test_counts("Compiling x\nFinished in 0.5s\n"), None);
    assert!(has_build_error("error[E0425]: cannot find value `x`"));
    assert!(has_build_error("error: could not compile `red` (lib)"));
    assert!(!has_build_error("test result: ok. 1 passed; 0 failed"));
}
