//! Pure unit tests for baseline failure fingerprinting, structured jig reports, truncation,
//! and fail-closed `compare_failure_to_baseline`.

use swarm_core::baseline::{
    BaselineFailure, BaselineMatch, CommandFailure, STRUCTURED_REPORT_BEGIN, STRUCTURED_REPORT_END,
    build_failure_signature, compare_failure_to_baseline, extract_failure_signature,
    strip_structured_report,
};
use swarm_core::gates::ProofKind;

fn bf(summary: &str, output: &str) -> BaselineFailure {
    BaselineFailure {
        step: "proof-1".to_owned(),
        signature: extract_failure_signature(&ProofKind::FullCheck, summary, Some(output)),
        summary: summary.to_owned(),
        output_excerpt: Some(output.to_owned()),
    }
}

#[test]
fn identical_rust_test_failure_is_inherited_and_compile_or_new_test_is_new() {
    let base = vec![bf(
        "full check: rust: failed (exit 1)",
        "running 2 tests\ntest a::ok ... ok\ntest b::legacy ... FAILED\n",
    )];
    let same = extract_failure_signature(
        &ProofKind::FullCheck,
        "full check: rust: failed (exit 1)",
        Some("running 3 tests\ntest a::ok ... ok\ntest b::legacy ... FAILED\n"),
    );
    assert!(matches!(
        compare_failure_to_baseline(&base, &same),
        BaselineMatch::Inherited { .. }
    ));

    let with_new = extract_failure_signature(
        &ProofKind::FullCheck,
        "full check: rust: failed (exit 1)",
        Some("test b::legacy ... FAILED\ntest c::broken ... FAILED\n"),
    );
    assert!(matches!(
        compare_failure_to_baseline(&base, &with_new),
        BaselineMatch::New { reason } if reason.contains("c::broken")
    ));

    let legacy_plus_compile = extract_failure_signature(
        &ProofKind::FullCheck,
        "full check: rust: failed (exit 1)",
        Some("test b::legacy ... FAILED\nerror[E0308]: mismatched types\n"),
    );
    assert!(matches!(
        compare_failure_to_baseline(&base, &legacy_plus_compile),
        BaselineMatch::New { .. }
    ));

    let legacy_plus_custom = extract_failure_signature(
        &ProofKind::FullCheck,
        "full check: rust: failed (exit 1)",
        Some("test b::legacy ... FAILED\ncustom check failed on src/lib.rs\n"),
    );
    assert!(matches!(
        compare_failure_to_baseline(&base, &legacy_plus_custom),
        BaselineMatch::New { .. }
    ));
}

#[test]
fn structured_jig_report_catches_new_stage_and_truncation() {
    let base_out = format!(
        "cargo test failed:\n{STRUCTURED_REPORT_BEGIN}\nstage:rust:test\ntest:tiny tests::legacy\n{STRUCTURED_REPORT_END}\n"
    );
    assert_eq!(strip_structured_report(&base_out), "cargo test failed:");
    let base = vec![BaselineFailure {
        step: "proof-1".to_owned(),
        signature: build_failure_signature(
            &ProofKind::FullCheck,
            &[CommandFailure {
                label: "rust",
                output: &base_out,
                truncated: false,
            }],
        ),
        summary: "full check: rust: failed (exit 1)".to_owned(),
        output_excerpt: None,
    }];
    let with_clippy = format!(
        "cargo clippy failed:\n{STRUCTURED_REPORT_BEGIN}\nstage:rust:clippy\ndetail:error: unused\nstage:rust:test\ntest:tiny tests::legacy\n{STRUCTURED_REPORT_END}\n"
    );
    let sig_clippy = build_failure_signature(
        &ProofKind::FullCheck,
        &[CommandFailure {
            label: "rust",
            output: &with_clippy,
            truncated: false,
        }],
    );
    assert!(matches!(
        compare_failure_to_baseline(&base, &sig_clippy),
        BaselineMatch::New { reason } if reason.contains("rust:clippy")
    ));

    let sig_trunc = build_failure_signature(
        &ProofKind::FullCheck,
        &[CommandFailure {
            label: "rust",
            output: &base_out,
            truncated: true,
        }],
    );
    assert!(matches!(
        compare_failure_to_baseline(&base, &sig_trunc),
        BaselineMatch::New { reason } if reason.contains("truncated")
    ));
}

#[test]
fn custom_command_matches_only_when_command_and_output_match() {
    let base = vec![bf(
        "full checks: `lint.sh`: failed (exit 1)",
        "== lint.sh ==\nlegacy warning in old.rs\n",
    )];
    let same = extract_failure_signature(
        &ProofKind::FullCheck,
        "full checks: `lint.sh`: failed (exit 1)",
        Some("== lint.sh ==\nlegacy warning in old.rs\n"),
    );
    assert!(matches!(
        compare_failure_to_baseline(&base, &same),
        BaselineMatch::Inherited { .. }
    ));

    let changed = extract_failure_signature(
        &ProofKind::FullCheck,
        "full checks: `lint.sh`: failed (exit 1)",
        Some("== lint.sh ==\nlegacy warning in old.rs\nnew error in src/t1.rs\n"),
    );
    assert!(matches!(
        compare_failure_to_baseline(&base, &changed),
        BaselineMatch::New { .. }
    ));
}
