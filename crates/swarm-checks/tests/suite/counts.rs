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

pub(super) const UNITTEST_FAILURE: &str = "\
test_add (test_math.MathTests.test_add) ... FAIL
======================================================================
FAIL: test_add (test_math.MathTests.test_add)
----------------------------------------------------------------------
Traceback (most recent call last):
  File \"test_math.py\", line 6, in test_add
    self.assertEqual(add(1, 2), 3, 'unittest.loader._FailedTest')
AssertionError: 2 != 3 : unittest.loader._FailedTest
----------------------------------------------------------------------
Ran 1 test in 0.003s

FAILED (failures=1)
";

pub(super) const UNITTEST_MIXED: &str = "\
test_add (test_math.MathTests.test_add) ... FAIL
test_value (test_math.MathTests.test_value) ... ERROR
test_optional (test_math.MathTests.test_optional) ... skipped 'optional'
test_fixed (test_math.MathTests.test_fixed) ... unexpected success
test_subtract (test_math.MathTests.test_subtract) ... ok
ERROR: test_value (test_math.MathTests.test_value)
AttributeError: 'NoneType' object has no attribute 'value'
----------------------------------------------------------------------
Ran 5 tests in 0.003s

FAILED (failures=1, errors=1, skipped=1, unexpected successes=1)
";

pub(super) const UNITTEST_OK: &str = "Ran 1 test in 0.003s\n\nOK\n";
pub(super) const UNITTEST_SKIPPED: &str = "Ran 3 tests in 0.003s\n\nOK (skipped=1)\n";
pub(super) const UNITTEST_LOADER_ERROR: &str = "\
test_broken (unittest.loader._FailedTest.test_broken) ... ERROR
ERROR: test_broken (unittest.loader._FailedTest.test_broken)
ImportError: Failed to import test module: test_broken
----------------------------------------------------------------------
Ran 1 test in 0.003s

FAILED (errors=1)
";

pub(super) fn unittest_mixed_collection_error() -> String {
    format!(
        "test_add (test_math.MathTests.test_add) ... ok\n{}",
        UNITTEST_LOADER_ERROR.replace("Ran 1 test", "Ran 2 tests")
    )
}

#[test]
fn unittest_counts_failures_errors_and_unexpected_successes() {
    assert_eq!(parse_test_counts(UNITTEST_FAILURE), Some(counts(1, 1)));
    assert!(!has_build_error(UNITTEST_FAILURE));
    assert_eq!(parse_test_counts(UNITTEST_MIXED), Some(counts(4, 3)));
    assert!(!has_build_error(UNITTEST_MIXED));
}

#[test]
fn unittest_counts_failing_methods_once_across_subtests() {
    let report = "ERROR: test_one (m.A.test_one) (value=1)\n\
                  ERROR: test_one (m.A.test_one) (value=2)\n\
                  FAIL: test_one (m.A.test_one) [third] (value=3)\n\
                  FAIL: test_one (m.B.test_one)\n\
                  Ran 2 tests in 0.004s\n\nFAILED (failures=2, errors=2)\n";
    assert_eq!(parse_test_counts(report), Some(counts(2, 2)));
    assert_eq!(
        parse_test_counts(&report.replace("Ran 2 tests", "Ran 8 tests")),
        Some(counts(8, 2))
    );
    let legacy = "FAIL: test_a (m.C) (i=1)\nFAIL: test_a (m.C) (i=2)\n\
                  FAIL: test_b (m.C) (i=1)\nRan 2 tests in 0.1s\nFAILED (failures=3)";
    assert_eq!(parse_test_counts(legacy), Some(counts(2, 2)));
}

#[test]
fn unittest_rejects_unexplained_excess_failure_counts() {
    for report in [
        "ERROR: test_x (m.C) (x=1)\nERROR: test_x (m.C)\nERROR: test_x (m.C)\nRan 1 test in 0.2s\nFAILED (errors=3)",
        "ERROR: test_x (m.C) (x=1)\nERROR: test_x (m.C) (x=2)\nRan 2 tests in 0.2s\nFAILED (errors=1, errors=1)",
        "ERROR: test_x (m.C) (x=1)\nRan 1 test in 0.2s\nOK\nERROR: test_x (m.C) (x=2)\nRan 1 test in 0.2s\nFAILED (errors=2)",
    ] {
        assert_eq!(parse_test_counts(report), None, "{report}");
    }
    for prefix in [
        "",
        "ERROR: test_a (m.C.test_a) (i=1)\n",
        "ERROR: test_a (m.C.test_a)\nERROR: test_b (m.C.test_b)\n",
        "ERROR: test_a (m.C.test_a)\nERROR: test_a (m.C.test_a)\n",
        "FAIL: test_a (m.C.test_a) (i=1)\nFAIL: test_a (m.C.test_a) (i=2)\n",
    ] {
        let output = format!("{prefix}Ran 1 test in 0.2s\nFAILED (errors=2)");
        assert_eq!(parse_test_counts(&output), None, "{prefix}");
    }
}

#[test]
fn unittest_counts_passing_runs_excluding_skips() {
    assert_eq!(parse_test_counts(UNITTEST_OK), Some(counts(1, 0)));
    assert_eq!(parse_test_counts(UNITTEST_SKIPPED), Some(counts(2, 0)));
    assert_eq!(
        parse_test_counts("Ran 1 test in 0.003s\n\nOK (skipped=1)"),
        Some(counts(0, 0))
    );
}

#[test]
fn unittest_loader_errors_are_build_errors_even_when_other_tests_run() {
    let mixed = unittest_mixed_collection_error();
    for (output, total) in [(UNITTEST_LOADER_ERROR, 1), (mixed.as_str(), 2)] {
        assert_eq!(parse_test_counts(output), Some(counts(total, 1)));
        assert!(has_build_error(output));
    }
    assert!(has_build_error(
        "test_broken (unittest.loader._FailedTest.test_broken) ... ERROR"
    ));
    assert!(has_build_error(
        "ERROR: test_broken (unittest.loader._FailedTest.test_broken)"
    ));
    // Python 3.10 and older.
    assert!(has_build_error(
        "ERROR: test_broken (unittest.loader._FailedTest)"
    ));
}

#[test]
fn unittest_requires_a_paired_summary_and_preserves_other_formats() {
    for output in [
        "test_add (test_math.MathTests.test_add) ... FAIL",
        "Ran 1 test in 0.003s",
        "OK",
        "FAILED (failures=1)",
        "Ran 1 test in 0.003s\nUnrelated output\nOK",
    ] {
        assert_eq!(parse_test_counts(output), None, "{output}");
    }
    let mixed = format!("{UNITTEST_FAILURE}--- PASS: TestAdd (0.00s)\nPASS\n");
    assert_eq!(parse_test_counts(&mixed), Some(counts(1, 0)));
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

const XCTEST_PASS: &str = "\
Test Suite 'All tests' started at 2026-12-16 10:00:00.000.
Test Suite 'AppPackageTests.xctest' started at 2026-12-16 10:00:00.000.
Test Suite 'ParserTests' started at 2026-12-16 10:00:00.000.
Test Case '-[AppTests.ParserTests testA]' passed (0.001 seconds).
Test Suite 'ParserTests' passed at 2026-12-16 10:00:00.100.
\t Executed 400 tests, with 1 test skipped and 0 failures (0 unexpected) in 0.1 (0.1) seconds
Test Suite 'StoreTests' passed at 2026-12-16 10:00:00.200.
\t Executed 8 tests, with 0 failures (0 unexpected) in 0.1 (0.1) seconds
Test Suite 'AppPackageTests.xctest' passed at 2026-12-16 10:00:00.200.
\t Executed 408 tests, with 1 test skipped and 0 failures (0 unexpected) in 0.2 (0.2) seconds
Test Suite 'All tests' passed at 2026-12-16 10:00:00.200.
\t Executed 408 tests, with 1 test skipped and 0 failures (0 unexpected) in 0.2 (0.2) seconds
";

#[test]
fn swift6_xctest_counts_the_outermost_suite_plus_empty_swift_testing() {
    // Skipped tests did not run (as with cargo's `ignored`): 408 - 1.
    let out = format!(
        "{XCTEST_PASS}\u{2714} Test run with 0 tests in 0 suites passed after 0.001 seconds.\n"
    );
    assert_eq!(parse_test_counts(&out), Some(counts(407, 0)));
    // Multiple `All tests` blocks (multi-bundle / multi-process runs) sum instead of keeping last.
    let second_all = "Test Suite 'All tests' failed at 2026-12-16 10:00:01.000.\n\
                      \t Executed 12 tests, with 2 failures (0 unexpected) in 0.1 (0.1) seconds\n";
    let two_all = format!("{XCTEST_PASS}{second_all}");
    assert_eq!(parse_test_counts(&two_all), Some(counts(407 + 12, 2)));
    // Without `All tests`, the `.xctest` bundles are summed, never the per-class suites.
    let bundles = XCTEST_PASS.replace("'All tests'", "'MoreTests.xctest'");
    assert_eq!(parse_test_counts(&bundles), Some(counts(407 + 407, 0)));
}

#[test]
fn xctest_and_swift_testing_failures_add_up() {
    let xctest = "Test Suite 'Selected tests' failed at 2026-12-16.\n\
                  \t Executed 1 test, with 1 failure (0 unexpected) in 0.001 (0.001) seconds\n";
    assert_eq!(parse_test_counts(xctest), Some(counts(1, 1)));
    let testing =
        "\u{2718} Test run with 3 tests in 1 suite failed after 0.004 seconds with 2 issues.";
    assert_eq!(parse_test_counts(testing), Some(counts(3, 2)));
    let both = format!("{xctest}{testing}\n");
    assert_eq!(parse_test_counts(&both), Some(counts(4, 3)));
    let bare = "Test run with 2 tests in 1 suite failed after 0.1 seconds.";
    assert_eq!(parse_test_counts(bare), Some(counts(2, 1)));
}

#[test]
fn swift_build_errors_are_not_test_failures() {
    assert!(has_build_error(
        "/r/Sources/App/Parser.swift:12:5: error: cannot find 'x' in scope"
    ));
    assert!(has_build_error(
        "error: compile command failed due to signal 6"
    ));
    assert!(has_build_error(
        "error: Invalid manifest (compiled with: ...)"
    ));
    let failure = "/r/Tests/AppTests/ParserTests.swift:9: error: -[AppTests.ParserTests testA] : \
                   XCTAssertEqual failed: (\"1\") is not equal to (\"2\")\n\
                   \u{2718} Test a() recorded an issue at ParserTests.swift:4:5: Expectation failed";
    assert!(!has_build_error(failure));
    // Compiler-error-shaped text printed inside running test logs must never override a parsed
    // test summary.
    let logged_diag = "/r/Sources/App/Parser.swift:12:5: error: simulated diagnostic in test log\n\
                       Test Suite 'All tests' failed at 2026-12-16.\n\
                       \t Executed 3 tests, with 1 failure (0 unexpected) in 0.01 (0.01) seconds\n";
    assert_eq!(parse_test_counts(logged_diag), Some(counts(3, 1)));
    assert!(!has_build_error(logged_diag));
    assert_eq!(parse_test_counts("Building for debugging...\n"), None);
}

#[test]
fn go_test_verbose_counts_pass_and_fail_excluding_skip_across_packages_and_subtests() {
    let out = "\
=== RUN   TestAdd
--- PASS: TestAdd (0.00s)
=== RUN   TestMath
=== RUN   TestMath/add
=== RUN   TestMath/sub
=== RUN   TestMath/skip
    math_test.go:18: skipped on macOS
--- FAIL: TestMath (0.00s)
    --- PASS: TestMath/add (0.00s)
    --- FAIL: TestMath/sub (0.00s)
    --- SKIP: TestMath/skip (0.00s)
FAIL
FAIL\texample.com/pkg1\t0.003s
=== RUN   TestClient
--- PASS: TestClient (0.01s)
=== RUN   TestSkippedTop
    client_test.go:9: skipped
--- SKIP: TestSkippedTop (0.00s)
PASS
ok  \texample.com/pkg2\t0.012s
";
    // 3 PASS (TestAdd, TestMath/add, TestClient) + 2 FAIL (TestMath, TestMath/sub); 2 SKIP excluded.
    assert_eq!(parse_test_counts(out), Some(counts(5, 2)));
    // Only skipped tests: nothing ran to pass or fail.
    let only_skip = "=== RUN   TestOnlySkip\n--- SKIP: TestOnlySkip (0.00s)\nPASS\n";
    assert_eq!(parse_test_counts(only_skip), None);
}

#[test]
fn go_test_json_counts_test_events_and_ignores_package_skip_and_output_events() {
    let out = concat!(
        "{\"Time\":\"2026-12-21T10:00:00Z\",\"Action\":\"start\",\"Package\":\"example.com/a\"}\n",
        "{\"Time\":\"2026-12-21T10:00:00Z\",\"Action\":\"run\",\"Package\":\"example.com/a\",\"Test\":\"TestOne\"}\n",
        "{\"Time\":\"2026-12-21T10:00:00Z\",\"Action\":\"output\",\"Package\":\"example.com/a\",\"Test\":\"TestOne\",\"Output\":\"--- PASS: TestOne (0.00s)\\n\"}\n",
        "{\"Time\":\"2026-12-21T10:00:00Z\",\"Action\":\"pass\",\"Package\":\"example.com/a\",\"Test\":\"TestOne\",\"Elapsed\":0}\n",
        "{\"Time\":\"2026-12-21T10:00:00Z\",\"Action\":\"run\",\"Package\":\"example.com/a\",\"Test\":\"TestTwo\"}\n",
        "{\"Time\":\"2026-12-21T10:00:00Z\",\"Action\":\"output\",\"Package\":\"example.com/a\",\"Test\":\"TestTwo\",\"Output\":\"--- FAIL: TestTwo (0.00s)\\n\"}\n",
        "{\"Time\":\"2026-12-21T10:00:00Z\",\"Action\":\"fail\",\"Package\":\"example.com/a\",\"Test\":\"TestTwo\",\"Elapsed\":0}\n",
        "{\"Time\":\"2026-12-21T10:00:00Z\",\"Action\":\"skip\",\"Package\":\"example.com/a\",\"Test\":\"TestThree\",\"Elapsed\":0}\n",
        "{\"Time\":\"2026-12-21T10:00:00Z\",\"Action\":\"fail\",\"Package\":\"example.com/a\",\"Elapsed\":0.01}\n",
        "{\"Time\":\"2026-12-21T10:00:00Z\",\"Action\":\"pass\",\"Package\":\"example.com/b\",\"Test\":\"TestB\",\"Elapsed\":0}\n",
        "{\"Time\":\"2026-12-21T10:00:00Z\",\"Action\":\"pass\",\"Package\":\"example.com/b\",\"Elapsed\":0.01}\n",
    );
    // 2 test passes (TestOne, TestB) + 1 test fail (TestTwo); package-level pass/fail, skip, and output ignored.
    assert_eq!(parse_test_counts(out), Some(counts(3, 1)));
    // Package-only events without a "Test" field return None.
    let pkg_only = "{\"Action\":\"pass\",\"Package\":\"example.com/empty\",\"Elapsed\":0.01}\n\
                    {\"Action\":\"fail\",\"Package\":\"example.com/broken\",\"Elapsed\":0.01}\n";
    assert_eq!(parse_test_counts(pkg_only), None);
}

#[test]
fn go_build_error_markers_detected_and_normal_output_not_flagged() {
    let build_failed = "# example.com/pkg [example.com/pkg.test]\n\
                        ./pkg.go:10:2: undefined: missingFunc\n\
                        FAIL\texample.com/pkg [build failed]\n";
    assert!(has_build_error(build_failed));
    assert_eq!(parse_test_counts(build_failed), None);

    let json_build_fail = "{\"ImportPath\":\"example.com/pkg\",\"Action\":\"build-output\",\"Output\":\"# example.com/pkg\\n\"}\n\
                           {\"ImportPath\":\"example.com/pkg\",\"Action\":\"build-fail\"}\n";
    assert!(has_build_error(json_build_fail));
    assert_eq!(parse_test_counts(json_build_fail), None);

    let passing =
        "=== RUN   TestOk\n--- PASS: TestOk (0.00s)\nPASS\nok  \texample.com/pkg\t0.002s\n";
    assert!(!has_build_error(passing));

    let assertion_fail = "=== RUN   TestEq\n    eq_test.go:8: got 1, want 2\n--- FAIL: TestEq (0.00s)\nFAIL\nFAIL\texample.com/pkg\t0.002s\n";
    assert!(!has_build_error(assertion_fail));

    let json_assertion_fail = "{\"Action\":\"fail\",\"Package\":\"example.com/pkg\",\"Test\":\"TestEq\",\"Elapsed\":0}\n\
                               {\"Action\":\"fail\",\"Package\":\"example.com/pkg\",\"Elapsed\":0.01}\n";
    assert!(!has_build_error(json_assertion_fail));
}
