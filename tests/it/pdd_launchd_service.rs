#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "PDD contract and proptest assertions fail tests explicitly"
)]

//! Locked PDD contract suite for Ticket T5 (`campaign-t5-fix-macos-launchd-bootout-boo`):
//! macOS `launchd` bootstrap retry policy, bootout settle constants, and daemon `PATH` hygiene.

use std::collections::BTreeSet;

use proptest::prelude::*;
use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};

use swarm_runner::core::service::{
    BOOTOUT_POLL_INTERVAL_MS, BOOTOUT_WAIT_TIMEOUT_MS, BOOTSTRAP_RETRY_BACKOFF_MS,
    MAX_BOOTSTRAP_ATTEMPTS, augment_daemon_path, is_transient_daemon_path_entry,
    should_retry_launchctl_bootstrap,
};

fn seeded_runner(seed_byte: u8) -> TestRunner {
    TestRunner::new_with_rng(
        Config {
            cases: 256,
            failure_persistence: None,
            ..Config::default()
        },
        TestRng::from_seed(RngAlgorithm::ChaCha, &[seed_byte; 32]),
    )
}

/// Independent reference predicate used inside `INV-L4` so a dummy `false` stub for
/// `is_transient_daemon_path_entry` can never make `INV-L4` pass vacuously.
fn matches_transient_contract(segment: &str) -> bool {
    segment.contains(".t3/userdata")
        || segment == "/tmp"
        || segment.starts_with("/tmp/")
        || segment == "/private/tmp"
        || segment.starts_with("/private/tmp/")
        || segment.starts_with("/var/folders/")
}

// ============================================================================
// INV-L1: Launchd retry & bootout settle constants match the T5 contract.
// ============================================================================

#[test]
fn inv_l1_launchd_retry_and_bootout_constants_match_contract() {
    assert_eq!(MAX_BOOTSTRAP_ATTEMPTS, 3);
    assert_eq!(BOOTSTRAP_RETRY_BACKOFF_MS, 250);
    assert_eq!(BOOTOUT_POLL_INTERVAL_MS, 100);
    assert_eq!(BOOTOUT_WAIT_TIMEOUT_MS, 3000);

    // Structural ordering & non-zero bounds.
    const {
        assert!(MAX_BOOTSTRAP_ATTEMPTS >= 1);
        assert!(BOOTSTRAP_RETRY_BACKOFF_MS > 0);
        assert!(BOOTOUT_POLL_INTERVAL_MS > 0);
        assert!(BOOTOUT_WAIT_TIMEOUT_MS >= BOOTOUT_POLL_INTERVAL_MS);
    }
}

// ============================================================================
// INV-L2: `should_retry_launchctl_bootstrap` retries transient macOS exit 5 /
// "Input/output error" iff `attempt < max_attempts`, and never retries on
// exhausted attempts or non-transient failures.
// ============================================================================

#[test]
fn inv_l2_retry_policy_concrete_boundaries() {
    // Exit code 5 retries for attempts 0, 1, 2 with MAX_BOOTSTRAP_ATTEMPTS (3) and stops at 3+.
    for attempt in 0..MAX_BOOTSTRAP_ATTEMPTS {
        assert!(
            should_retry_launchctl_bootstrap(Some(5), "", attempt, MAX_BOOTSTRAP_ATTEMPTS),
            "expected exit code 5 to retry at attempt {attempt} < {MAX_BOOTSTRAP_ATTEMPTS}"
        );
        assert!(
            should_retry_launchctl_bootstrap(
                Some(5),
                "Bootstrap failed: 5: Input/output error",
                attempt,
                MAX_BOOTSTRAP_ATTEMPTS,
            ),
            "expected exit 5 + Input/output error to retry at attempt {attempt}"
        );
    }
    for exhausted in [
        MAX_BOOTSTRAP_ATTEMPTS,
        MAX_BOOTSTRAP_ATTEMPTS + 1,
        10,
        usize::MAX,
    ] {
        assert!(
            !should_retry_launchctl_bootstrap(
                Some(5),
                "Bootstrap failed: 5: Input/output error",
                exhausted,
                MAX_BOOTSTRAP_ATTEMPTS,
            ),
            "expected attempt {exhausted} >= {MAX_BOOTSTRAP_ATTEMPTS} NOT to retry"
        );
    }

    // max_attempts == 0 never retries even on attempt 0.
    assert!(!should_retry_launchctl_bootstrap(
        Some(5),
        "Bootstrap failed: 5: Input/output error",
        0,
        0,
    ));

    // Stderr matching "Input/output error" (exact & case-insensitive) retries even when exit_code is None or another non-zero code.
    for msg in [
        "Bootstrap failed: 5: Input/output error",
        "bootstrap failed: 5: input/output error",
        "INPUT/OUTPUT ERROR",
        "launchctl: Input/Output Error while loading plist",
    ] {
        for code in [Some(5), None, Some(1), Some(125)] {
            assert!(
                should_retry_launchctl_bootstrap(code, msg, 0, MAX_BOOTSTRAP_ATTEMPTS),
                "expected stderr '{msg}' with code {code:?} to retry on attempt 0"
            );
            assert!(
                should_retry_launchctl_bootstrap(code, msg, 2, MAX_BOOTSTRAP_ATTEMPTS),
                "expected stderr '{msg}' with code {code:?} to retry on attempt 2"
            );
            assert!(
                !should_retry_launchctl_bootstrap(code, msg, 3, MAX_BOOTSTRAP_ATTEMPTS),
                "expected stderr '{msg}' with code {code:?} NOT to retry on attempt 3"
            );
        }
    }

    // Non-transient exit codes without "Input/output error" never retry.
    for code in [Some(0), Some(1), Some(2), Some(64), Some(126), None] {
        for msg in [
            "",
            "Boot-out failed: 3: No such process",
            "Bootstrap failed: 125: Domain does not support specified action",
            "Permission denied",
            "Invalid property list",
        ] {
            for attempt in 0..=MAX_BOOTSTRAP_ATTEMPTS {
                assert!(
                    !should_retry_launchctl_bootstrap(code, msg, attempt, MAX_BOOTSTRAP_ATTEMPTS),
                    "expected non-transient code {code:?} / stderr '{msg}' NOT to retry at attempt {attempt}"
                );
            }
        }
    }
}

#[test]
fn inv_l2_retry_policy_proptest_universal_laws() {
    let mut runner = seeded_runner(0xA2);
    let strategy = (
        0usize..12,
        0usize..8,
        prop_oneof![
            Just(None),
            (-2i32..200)
                .prop_filter("non-5 exit code", |c| *c != 5)
                .prop_map(Some),
        ],
        prop_oneof![Just(None), (1i32..200).prop_map(Some),],
        "[a-zA-Z0-9 :_/-]{0,24}",
        "[a-zA-Z0-9 :_/-]{0,24}",
        prop_oneof![
            Just("Input/output error"),
            Just("input/output error"),
            Just("INPUT/OUTPUT ERROR"),
            Just("Input/Output Error"),
        ],
    );

    runner
        .run(
            &strategy,
            |(attempt, max_attempts, non_five_code, non_zero_or_none, prefix, suffix, io_phrase)| {
                let benign_stderr = format!("{prefix} {suffix}");
                prop_assume!(
                    !benign_stderr
                        .to_ascii_lowercase()
                        .contains("input/output error")
                );

                // Law 2a: Exit code Some(5) retries iff attempt < max_attempts.
                prop_assert_eq!(
                    should_retry_launchctl_bootstrap(Some(5), &benign_stderr, attempt, max_attempts),
                    attempt < max_attempts,
                    "exit code 5 law violated for attempt={}, max={}",
                    attempt,
                    max_attempts
                );

                // Law 2b: Stderr containing "Input/output error" (any ASCII case) with non-zero/None exit code retries iff attempt < max_attempts.
                let io_stderr = format!("{prefix}{io_phrase}{suffix}");
                prop_assert_eq!(
                    should_retry_launchctl_bootstrap(
                        non_zero_or_none,
                        &io_stderr,
                        attempt,
                        max_attempts,
                    ),
                    attempt < max_attempts,
                    "stderr Input/output error law violated for code={:?}, attempt={}, max={}",
                    non_zero_or_none,
                    attempt,
                    max_attempts
                );

                // Law 2c: Non-5 exit code with benign stderr never retries.
                prop_assert!(
                    !should_retry_launchctl_bootstrap(
                        non_five_code,
                        &benign_stderr,
                        attempt,
                        max_attempts,
                    ),
                    "non-transient failure retried for code={non_five_code:?}, stderr='{benign_stderr}'"
                );

                // Law 2d: Monotonic exhaustion — attempt >= max_attempts never retries regardless of error.
                let exhausted = max_attempts.saturating_add(attempt);
                prop_assert!(
                    !should_retry_launchctl_bootstrap(Some(5), &io_stderr, exhausted, max_attempts),
                    "exhausted attempt {exhausted} >= {max_attempts} must never retry"
                );
                Ok(())
            },
        )
        .unwrap();
}

// ============================================================================
// INV-L3: `is_transient_daemon_path_entry` accurately classifies transient /
// sandbox paths vs. durable paths (including prefix-boundary lookalikes).
// ============================================================================

#[test]
fn inv_l3_transient_path_classification_concrete_cases() {
    let transient_cases = [
        "/Users/alice/.t3/userdata/bin",
        "/Users/alice/.t3/userdata/sandbox/node_modules/.bin",
        "/Users/alice/.t3/userdata",
        ".t3/userdata/bin",
        ".t3/userdata",
        "/tmp",
        "/tmp/",
        "/tmp/worktree-123/bin",
        "/private/tmp",
        "/private/tmp/",
        "/private/tmp/sandbox/bin",
        "/var/folders/",
        "/var/folders/ab/cdef1234567890/T/bin",
    ];
    for entry in transient_cases {
        assert!(
            is_transient_daemon_path_entry(entry),
            "expected transient entry '{entry}' to return true"
        );
    }

    let durable_cases = [
        "/custom/bin",
        "/Users/alice/.cargo/bin",
        "/Users/alice/.local/bin",
        "/Users/alice/.bun/bin",
        "/opt/homebrew/bin",
        "/opt/homebrew/sbin",
        "/usr/local/bin",
        "/usr/bin",
        "/bin",
        // Prefix-boundary lookalikes that MUST NOT be misclassified as transient.
        "/tmpfiles/bin",
        "/private/tmpfs/bin",
        "/var/folders_backup/bin",
        "/Users/alice/tmp/bin",
        "/Users/alice/.t3/config/bin",
    ];
    for entry in durable_cases {
        assert!(
            !is_transient_daemon_path_entry(entry),
            "expected durable entry '{entry}' to return false"
        );
    }
}

#[test]
fn inv_l3_transient_path_classification_proptest() {
    let mut runner = seeded_runner(0xB3);
    let seg = "[a-z][a-z0-9_-]{0,10}";
    let strategy = (seg, seg, seg);

    runner
        .run(&strategy, |(user, a, b)| {
            // All transient patterns must return true.
            let transients = [
                format!("/Users/{user}/.t3/userdata/{a}"),
                format!("/Users/{user}/.t3/userdata/{a}/{b}"),
                format!(".t3/userdata/{a}"),
                format!("/tmp/{a}"),
                format!("/tmp/{a}/{b}"),
                format!("/private/tmp/{a}"),
                format!("/private/tmp/{a}/{b}"),
                format!("/var/folders/{a}/{b}/T/bin"),
            ];
            for entry in transients {
                prop_assert!(
                    is_transient_daemon_path_entry(&entry),
                    "expected transient path '{entry}' to be classified true"
                );
            }

            // Durable paths and prefix-collision paths must return false.
            let durables = [
                format!("/custom/{a}/bin"),
                format!("/opt/{a}/{b}/bin"),
                format!("/Users/{user}/.cargo/bin"),
                format!("/Users/{user}/{a}/bin"),
                format!("/tmp{a}/bin"),
                format!("/private/tmp{a}/bin"),
                format!("/var/folders_{a}/bin"),
            ];
            for entry in durables {
                prop_assert!(
                    !is_transient_daemon_path_entry(&entry),
                    "expected durable path '{entry}' to be classified false"
                );
            }
            Ok(())
        })
        .unwrap();
}

// ============================================================================
// INV-L4: `augment_daemon_path` strips all transient/sandbox entries while
// preserving durable custom directories, appending required standard daemon
// directories once with zero duplicates, and maintaining idempotency.
// ============================================================================

fn expected_standard_dirs(home_dir: &str) -> Vec<String> {
    vec![
        format!("{home_dir}/.cargo/bin"),
        format!("{home_dir}/.local/bin"),
        format!("{home_dir}/.bun/bin"),
        "/opt/homebrew/bin".to_owned(),
        "/opt/homebrew/sbin".to_owned(),
        "/usr/local/bin".to_owned(),
        "/usr/bin".to_owned(),
        "/bin".to_owned(),
    ]
}

#[test]
fn inv_l4_augment_daemon_path_strips_transient_and_preserves_durable_concrete() {
    let home = "/Users/alice";
    let raw_path = [
        "/Users/alice/.t3/userdata/bin",
        "/custom/bin",
        "/tmp",
        "/tmp/ephemeral/bin",
        "/private/tmp",
        "/private/tmp/sandbox/bin",
        "/var/folders/ab/cdef/T/tools",
        "/usr/bin",
        "/custom/bin",
        ".t3/userdata/shims",
        "",
    ]
    .join(":");

    let augmented = augment_daemon_path(&raw_path, home);
    let parts: Vec<&str> = augmented.split(':').collect();

    // No empty segments, no duplicates.
    assert!(parts.iter().all(|p| !p.is_empty()));
    let unique: BTreeSet<&str> = parts.iter().copied().collect();
    assert_eq!(
        unique.len(),
        parts.len(),
        "duplicate entries in {augmented}"
    );

    // Zero transient entries survive.
    for part in &parts {
        assert!(
            !matches_transient_contract(part),
            "transient entry '{part}' leaked into augmented PATH: {augmented}"
        );
        assert!(
            !is_transient_daemon_path_entry(part),
            "is_transient_daemon_path_entry flagged surviving entry '{part}'"
        );
    }

    // Durable custom directory and order preserved.
    assert_eq!(parts[0], "/custom/bin");
    assert_eq!(parts[1], "/usr/bin");

    // All standard directories present exactly once.
    for std_dir in expected_standard_dirs(home) {
        let count = parts.iter().filter(|&&p| p == std_dir).count();
        assert_eq!(
            count, 1,
            "expected '{std_dir}' exactly once in '{augmented}', found {count}"
        );
    }

    // Idempotency.
    assert_eq!(augment_daemon_path(&augmented, home), augmented);
}

#[derive(Debug, Clone)]
enum PathPiece {
    TransientT3(String),
    TransientT3Relative(String),
    TransientTmpExact,
    TransientTmpSub(String),
    TransientPrivateTmpExact,
    TransientPrivateTmpSub(String),
    TransientVarFolders(String, String),
    DurableCustom(String),
    DurablePrefixLookalike(String),
    StandardPreset(usize),
    Empty,
}

fn arb_path_piece() -> impl Strategy<Value = PathPiece> {
    let seg = "[a-z][a-z0-9_-]{0,8}";
    prop_oneof![
        seg.prop_map(PathPiece::TransientT3),
        seg.prop_map(PathPiece::TransientT3Relative),
        Just(PathPiece::TransientTmpExact),
        seg.prop_map(PathPiece::TransientTmpSub),
        Just(PathPiece::TransientPrivateTmpExact),
        seg.prop_map(PathPiece::TransientPrivateTmpSub),
        (seg, seg).prop_map(|(a, b)| PathPiece::TransientVarFolders(a, b)),
        seg.prop_map(PathPiece::DurableCustom),
        seg.prop_map(PathPiece::DurablePrefixLookalike),
        (0usize..8).prop_map(PathPiece::StandardPreset),
        Just(PathPiece::Empty),
    ]
}

#[test]
fn inv_l4_augment_daemon_path_proptest_arbitrary_mixtures() {
    let mut runner = seeded_runner(0xC4);
    let strategy = (
        "[a-z][a-z0-9]{1,8}",
        prop::collection::vec(arb_path_piece(), 0..20),
    );

    runner
        .run(&strategy, |(user, pieces)| {
            let home = format!("/Users/{user}");
            let std_dirs = expected_standard_dirs(&home);

            let rendered: Vec<String> = pieces
                .into_iter()
                .map(|piece| match piece {
                    PathPiece::TransientT3(sub) => format!("{home}/.t3/userdata/{sub}"),
                    PathPiece::TransientT3Relative(sub) => format!(".t3/userdata/{sub}"),
                    PathPiece::TransientTmpExact => "/tmp".to_owned(),
                    PathPiece::TransientTmpSub(sub) => format!("/tmp/{sub}/bin"),
                    PathPiece::TransientPrivateTmpExact => "/private/tmp".to_owned(),
                    PathPiece::TransientPrivateTmpSub(sub) => format!("/private/tmp/{sub}/bin"),
                    PathPiece::TransientVarFolders(a, b) => format!("/var/folders/{a}/{b}/T/bin"),
                    PathPiece::DurableCustom(sub) => format!("/custom/{sub}/bin"),
                    PathPiece::DurablePrefixLookalike(sub) => format!("/tmpfiles/{sub}/bin"),
                    PathPiece::StandardPreset(idx) => std_dirs[idx % std_dirs.len()].clone(),
                    PathPiece::Empty => String::new(),
                })
                .collect();

            let raw_path = rendered.join(":");
            let augmented = augment_daemon_path(&raw_path, &home);
            let parts: Vec<&str> = augmented.split(':').collect();

            // Law 4a: No empty segments and zero duplicates.
            prop_assert!(
                parts.iter().all(|p| !p.is_empty()),
                "empty segment in '{augmented}'"
            );
            let unique: BTreeSet<&str> = parts.iter().copied().collect();
            prop_assert_eq!(
                unique.len(),
                parts.len(),
                "duplicate entries in '{}'",
                augmented
            );

            // Law 4b: Zero transient/sandbox entries survive (verified independently + via helper).
            for part in &parts {
                prop_assert!(
                    !matches_transient_contract(part),
                    "transient entry '{part}' leaked into '{augmented}'"
                );
                prop_assert!(
                    !is_transient_daemon_path_entry(part),
                    "helper classified surviving entry '{part}' as transient"
                );
            }

            // Law 4c: All unique durable input entries are preserved in first-appearance order as prefix.
            let mut expected_durable_prefix: Vec<&str> = Vec::new();
            for raw_seg in &rendered {
                let seg = raw_seg.trim();
                if !seg.is_empty()
                    && !matches_transient_contract(seg)
                    && !expected_durable_prefix.contains(&seg)
                {
                    expected_durable_prefix.push(seg);
                }
            }
            prop_assert!(
                parts.starts_with(&expected_durable_prefix),
                "expected durable prefix {expected_durable_prefix:?} at start of {parts:?}"
            );

            // Law 4d: Every required standard daemon directory appears exactly once.
            for std_dir in &std_dirs {
                let count = parts.iter().filter(|&&p| p == std_dir.as_str()).count();
                prop_assert_eq!(
                    count,
                    1,
                    "standard dir '{}' appeared {} times in '{}'",
                    std_dir,
                    count,
                    augmented
                );
            }

            // Law 4e: Idempotency.
            prop_assert_eq!(
                augment_daemon_path(&augmented, &home),
                augmented,
                "augment_daemon_path is not idempotent"
            );
            Ok(())
        })
        .unwrap();
}
