#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration and proptest assertions fail tests explicitly"
)]

//! Locked PDD Layer-1 invariant suite for Visual QA pure core (`src/core/visual_qa.rs`).
//!
//! Invariants:
//! - INV-V1: `default_visual_qa_viewports()` produces exactly 4 captures covering desktop
//!   `1440x900` and mobile `390x844` in both `Light` and `Dark`, with unique non-empty names.
//! - INV-V2: `grade_visual_qa_report` returns `Pass` iff `checks` is non-empty AND every check
//!   has 0 `console_errors`, 0 `page_errors`, 0 `broken_images`, and `horizontal_overflow_px <= 0`;
//!   any single violation forces `Fail` with non-empty diagnostic `failures`.
//! - INV-V3: `format_screenshot_flag` and `report.screenshot_flags` round-trip cleanly through
//!   `swarm_runner::core::mentions::parse_post_signals`, yielding `is_servable_image() == true`
//!   for valid `.png` absolute paths and `1..=10` word captions.
//! - INV-V4: `validate_visual_qa_url` accepts valid `http://`/`https://` URLs with non-empty host
//!   and rejects empty, `javascript:`, `file://`, whitespace/control chars, and missing-host inputs.

use std::collections::BTreeSet;

use proptest::prelude::*;
use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};

use swarm_runner::core::error::CoreError;
use swarm_runner::core::mentions::parse_post_signals;
use swarm_runner::core::visual_qa::{
    ColorScheme, ViewportCheck, ViewportSpec, VisualQaReport, VisualQaStatus,
    default_visual_qa_viewports, format_screenshot_flag, grade_visual_qa_report,
    validate_visual_qa_url,
};

fn seeded_runner(seed_byte: u8) -> TestRunner {
    TestRunner::new_with_rng(
        Config {
            cases: 128,
            failure_persistence: None,
            ..Config::default()
        },
        TestRng::from_seed(RngAlgorithm::ChaCha, &[seed_byte; 32]),
    )
}

fn clean_check(
    name: &str,
    width: u32,
    height: u32,
    scheme: ColorScheme,
    path: &str,
) -> ViewportCheck {
    ViewportCheck {
        name: name.to_owned(),
        width,
        height,
        color_scheme: scheme,
        screenshot_path: path.to_owned(),
        console_errors: Vec::new(),
        page_errors: Vec::new(),
        broken_images: Vec::new(),
        horizontal_overflow_px: 0,
        cls: Some(0.01),
    }
}

fn arb_color_scheme() -> impl Strategy<Value = ColorScheme> {
    prop_oneof![Just(ColorScheme::Light), Just(ColorScheme::Dark)]
}

fn arb_png_abs_path() -> impl Strategy<Value = String> {
    ("[a-z0-9_-]{1,12}", "[a-z0-9_-]{1,12}", "[a-z0-9_-]{1,16}")
        .prop_map(|(a, b, file)| format!("/tmp/visual-qa/{a}/{b}/{file}.png"))
}

fn arb_error_vec() -> impl Strategy<Value = Vec<String>> {
    prop_oneof![
        3 => Just(Vec::new()),
        1 => prop::collection::vec("[a-zA-Z0-9_ :-]{3,24}", 1..=3),
    ]
}

fn arb_viewport_check() -> impl Strategy<Value = ViewportCheck> {
    (
        "[a-z][a-z0-9_-]{2,14}",
        prop_oneof![
            Just((1440u32, 900u32)),
            Just((390u32, 844u32)),
            Just((1280u32, 720u32))
        ],
        arb_color_scheme(),
        arb_png_abs_path(),
        arb_error_vec(),
        arb_error_vec(),
        arb_error_vec(),
        prop_oneof![3 => -5i32..=0i32, 1 => 1i32..=64i32],
        prop_oneof![
            Just(None),
            Just(Some(0.0)),
            Just(Some(0.04)),
            Just(Some(0.25))
        ],
    )
        .prop_map(
            |(
                name,
                (width, height),
                color_scheme,
                screenshot_path,
                console_errors,
                page_errors,
                broken_images,
                horizontal_overflow_px,
                cls,
            )| ViewportCheck {
                name,
                width,
                height,
                color_scheme,
                screenshot_path,
                console_errors,
                page_errors,
                broken_images,
                horizontal_overflow_px,
                cls,
            },
        )
}

fn is_check_clean(c: &ViewportCheck) -> bool {
    c.console_errors.is_empty()
        && c.page_errors.is_empty()
        && c.broken_images.is_empty()
        && c.horizontal_overflow_px <= 0
}

fn arb_valid_http_url() -> impl Strategy<Value = String> {
    let scheme = prop_oneof![Just("http"), Just("https")];
    let host = prop_oneof![
        Just("localhost".to_owned()),
        Just("127.0.0.1".to_owned()),
        "[a-z][a-z0-9]{1,8}\\.[a-z]{2,5}".prop_map(|h| h),
        "[a-z][a-z0-9]{1,6}\\.[a-z][a-z0-9]{1,6}\\.[a-z]{2,4}".prop_map(|h| h),
    ];
    let port = prop_oneof![
        2 => Just(String::new()),
        1 => (80u16..=65535u16).prop_map(|p| format!(":{p}")),
    ];
    let path = prop_oneof![
        Just(String::new()),
        Just("/".to_owned()),
        "[a-z0-9_-]{1,10}(/[a-z0-9_.-]{1,10}){0,2}".prop_map(|p| format!("/{p}")),
    ];
    let query_frag = prop_oneof![
        2 => Just(String::new()),
        1 => "[a-z]{1,6}=[a-z0-9]{1,8}".prop_map(|q| format!("?{q}")),
        1 => "[a-z0-9_-]{1,8}".prop_map(|f| format!("#{f}")),
    ];

    (scheme, host, port, path, query_frag)
        .prop_map(|(s, h, port, p, qf)| format!("{s}://{h}{port}{p}{qf}"))
}

// ---------------------------------------------------------------------------
// INV-V1: Canonical Visual QA Viewports
// ---------------------------------------------------------------------------

#[test]
fn inv_v1_default_viewports_cover_desktop_and_mobile_in_light_and_dark() {
    let viewports = default_visual_qa_viewports();
    assert_eq!(
        viewports.len(),
        4,
        "expected exactly 4 canonical viewports, got {}",
        viewports.len()
    );

    let expected_matrix: BTreeSet<(u32, u32, ColorScheme)> = BTreeSet::from([
        (1440, 900, ColorScheme::Light),
        (1440, 900, ColorScheme::Dark),
        (390, 844, ColorScheme::Light),
        (390, 844, ColorScheme::Dark),
    ]);
    let actual_matrix: BTreeSet<(u32, u32, ColorScheme)> = viewports
        .iter()
        .map(|v| (v.width, v.height, v.color_scheme))
        .collect();
    assert_eq!(
        actual_matrix, expected_matrix,
        "default viewports must cover 1440x900 and 390x844 in both Light and Dark"
    );

    let mut names = BTreeSet::new();
    for vp in &viewports {
        assert!(
            !vp.name.trim().is_empty(),
            "viewport name must be non-empty"
        );
        assert_eq!(
            vp.name,
            vp.name.trim(),
            "viewport name must not have leading/trailing whitespace: {:?}",
            vp.name
        );
        assert!(
            !vp.name.chars().any(char::is_control),
            "viewport name must not contain control chars: {:?}",
            vp.name
        );
        assert!(
            names.insert(vp.name.clone()),
            "viewport names must be pairwise unique; duplicate {:?}",
            vp.name
        );
    }

    // Determinism across repeated calls.
    assert_eq!(viewports, default_visual_qa_viewports());

    // Serde round-trip and snake_case enum contract.
    let encoded = serde_json::to_string(&viewports).expect("serialize ViewportSpec");
    let decoded: Vec<ViewportSpec> =
        serde_json::from_str(&encoded).expect("deserialize ViewportSpec");
    assert_eq!(decoded, viewports);
    assert_eq!(
        serde_json::to_string(&ColorScheme::Light).expect("ser Light"),
        "\"light\""
    );
    assert_eq!(
        serde_json::to_string(&ColorScheme::Dark).expect("ser Dark"),
        "\"dark\""
    );
}

// ---------------------------------------------------------------------------
// INV-V2: Visual QA Report Grading (Iff Law, Boundary Isolation, Monotonicity)
// ---------------------------------------------------------------------------

#[test]
fn inv_v2_empty_checks_fails_closed() {
    let report = grade_visual_qa_report("http://localhost:3000", Vec::new());
    assert_eq!(report.url, "http://localhost:3000");
    assert_eq!(
        report.status,
        VisualQaStatus::Fail,
        "empty check list MUST fail closed"
    );
    assert!(
        !report.failures.is_empty(),
        "empty check list MUST emit a diagnostic failure reason"
    );
    assert_eq!(report.checks, Vec::<ViewportCheck>::new());
    assert_eq!(report.screenshot_flags, Vec::<String>::new());
}

#[test]
fn inv_v2_proptest_pass_iff_non_empty_and_zero_violations() {
    let mut runner = seeded_runner(0x11);
    runner
        .run(
            &(
                arb_valid_http_url(),
                prop::collection::vec(arb_viewport_check(), 1..=6),
            ),
            |(url, checks)| {
                let all_clean = checks.iter().all(is_check_clean);
                let report = grade_visual_qa_report(url.clone(), checks.clone());

                prop_assert_eq!(report.url, url);
                prop_assert_eq!(report.checks.len(), checks.len());
                prop_assert_ne!(
                    report.status,
                    VisualQaStatus::MissingTool,
                    "grade_visual_qa_report must return Pass or Fail, never MissingTool"
                );

                if all_clean {
                    prop_assert_eq!(
                        report.status,
                        VisualQaStatus::Pass,
                        "all-clean checks must grade Pass; failures={:?}",
                        report.failures
                    );
                    prop_assert!(
                        report.failures.is_empty(),
                        "Pass report must have zero failures; got {:?}",
                        report.failures
                    );
                } else {
                    prop_assert_eq!(
                        report.status,
                        VisualQaStatus::Fail,
                        "any violation must force Fail"
                    );
                    prop_assert!(
                        !report.failures.is_empty(),
                        "Fail report must populate non-empty diagnostic failures"
                    );
                    prop_assert!(
                        report.failures.iter().all(|f| !f.trim().is_empty()),
                        "every failure entry must be non-empty"
                    );
                }

                // Every generated check has a valid non-empty `.png` path, so flags must be 1:1.
                prop_assert_eq!(report.screenshot_flags.len(), checks.len());
                Ok(())
            },
        )
        .unwrap();
}

#[test]
fn inv_v2_single_violation_isolation_and_overflow_boundary() {
    type CheckMutation = fn(&mut ViewportCheck);

    let base = vec![
        clean_check(
            "desktop-light",
            1440,
            900,
            ColorScheme::Light,
            "/tmp/qa/desktop-light.png",
        ),
        clean_check(
            "mobile-dark",
            390,
            844,
            ColorScheme::Dark,
            "/tmp/qa/mobile-dark.png",
        ),
    ];

    // Baseline clean checks pass.
    let pass_report = grade_visual_qa_report("https://app.example.com", base.clone());
    assert_eq!(pass_report.status, VisualQaStatus::Pass);
    assert_eq!(pass_report.failures, Vec::<String>::new());

    // Negative overflow (<= 0) is also clean.
    let mut neg_overflow = base.clone();
    neg_overflow[1].horizontal_overflow_px = -4;
    let neg_report = grade_visual_qa_report("https://app.example.com", neg_overflow);
    assert_eq!(neg_report.status, VisualQaStatus::Pass);
    assert_eq!(neg_report.failures, Vec::<String>::new());

    // Mutate ONLY check #1 with each individual failure mode (kills check[0]-only stubs).
    let mutations: [(&str, CheckMutation); 4] = [
        ("console_error", |c| {
            c.console_errors.push("TypeError: boom".to_owned());
        }),
        ("page_error", |c| {
            c.page_errors.push("Unhandled rejection".to_owned());
        }),
        ("broken_image", |c| {
            c.broken_images.push("/assets/missing.png".to_owned());
        }),
        ("horizontal_overflow_1px", |c| {
            c.horizontal_overflow_px = 1;
        }),
    ];

    for (label, mutate) in mutations {
        let mut mutated = base.clone();
        mutate(&mut mutated[1]);
        let rep = grade_visual_qa_report("https://app.example.com", mutated);
        assert_eq!(
            rep.status,
            VisualQaStatus::Fail,
            "single violation '{label}' on check #1 must force Fail"
        );
        assert!(
            !rep.failures.is_empty(),
            "single violation '{label}' must record diagnostic failure"
        );
        assert!(
            rep.failures.iter().any(|f| f.contains("mobile-dark")),
            "diagnostic failures for '{label}' should identify failing viewport 'mobile-dark'; got {:?}",
            rep.failures
        );
    }

    // Serde round-trip for VisualQaReport and VisualQaStatus.
    let encoded = serde_json::to_string(&pass_report).expect("serialize VisualQaReport");
    let decoded: VisualQaReport =
        serde_json::from_str(&encoded).expect("deserialize VisualQaReport");
    assert_eq!(decoded, pass_report);
    assert_eq!(
        serde_json::to_string(&VisualQaStatus::MissingTool).expect("ser MissingTool"),
        "\"missing_tool\""
    );
}

#[test]
fn inv_v2_proptest_failure_monotonicity() {
    let mut runner = seeded_runner(0x22);
    runner
        .run(
            &(
                prop::collection::vec(arb_viewport_check(), 1..=4),
                arb_viewport_check(),
            ),
            |(mut checks, mut bad_extra)| {
                if is_check_clean(&bad_extra) {
                    bad_extra.console_errors.push("synthetic error".to_owned());
                }
                let before = grade_visual_qa_report("http://127.0.0.1:4173", checks.clone());
                checks.push(bad_extra);
                let after = grade_visual_qa_report("http://127.0.0.1:4173", checks);

                prop_assert_eq!(after.status, VisualQaStatus::Fail);
                prop_assert!(
                    !after.failures.is_empty(),
                    "failing report after appending a failing check must have non-empty failures"
                );
                prop_assert!(
                    after.failures.len() >= before.failures.len(),
                    "appending a failing check must never reduce failure count ({} < {})",
                    after.failures.len(),
                    before.failures.len()
                );
                Ok(())
            },
        )
        .unwrap();
}

// ---------------------------------------------------------------------------
// INV-V3: Screenshot Flag Formatting & Mentions Round-Trip
// ---------------------------------------------------------------------------

#[test]
fn inv_v3_proptest_format_screenshot_flag_round_trips_through_mentions() {
    let mut runner = seeded_runner(0x33);
    runner
        .run(
            &(
                arb_png_abs_path(),
                prop::collection::vec("[a-zA-Z0-9]{1,8}", 1..=22),
                prop_oneof![Just(" "), Just("   "), Just("\t"), Just("\n")],
            ),
            |(abs_path, words, sep)| {
                let raw_label = words.join(sep);
                let flag = format_screenshot_flag(&abs_path, &raw_label);

                prop_assert!(
                    !flag.contains('\n') && !flag.contains('\r'),
                    "screenshot flag must be strictly single-line: {flag:?}"
                );
                prop_assert!(
                    flag.starts_with("Screenshot: "),
                    "flag must begin with 'Screenshot: '; got {flag:?}"
                );

                let signals = parse_post_signals(&flag);
                prop_assert_eq!(
                    signals.screenshots.len(),
                    1,
                    "parse_post_signals must extract exactly 1 ScreenshotFlag from {:?}",
                    flag
                );
                let parsed = &signals.screenshots[0];
                prop_assert_eq!(&parsed.path, &abs_path);
                prop_assert!(
                    parsed.is_servable_image(),
                    "valid .png abs path must satisfy is_servable_image(): {:?}",
                    parsed.path
                );

                let parsed_words: Vec<&str> = parsed.caption.split_whitespace().collect();
                prop_assert!(
                    (1..=10).contains(&parsed_words.len()),
                    "caption must have 1..=10 words, got {} in {:?}",
                    parsed_words.len(),
                    parsed.caption
                );

                // When input has <= 10 clean words, preserve them in order (kills constant-caption stubs).
                if words.len() <= 10 {
                    let expected: Vec<&str> = words.iter().map(String::as_str).collect();
                    prop_assert_eq!(
                        parsed_words,
                        expected,
                        "labels <= 10 clean words must preserve words in order"
                    );
                }
                Ok(())
            },
        )
        .unwrap();
}

#[test]
fn inv_v3_empty_label_fallback_and_non_servable_path_preservation() {
    // Blank label still yields a parseable flag with 1..=10 word fallback caption.
    let blank_flag = format_screenshot_flag("/tmp/visual-qa/home.png", "   \n\t  ");
    assert!(!blank_flag.contains('\n') && !blank_flag.contains('\r'));
    let blank_signals = parse_post_signals(&blank_flag);
    assert_eq!(blank_signals.screenshots.len(), 1);
    assert_eq!(blank_signals.screenshots[0].path, "/tmp/visual-qa/home.png");
    assert!(blank_signals.screenshots[0].is_servable_image());
    let wc = blank_signals.screenshots[0]
        .caption
        .split_whitespace()
        .count();
    assert!((1..=10).contains(&wc), "fallback caption word count={wc}");

    // Non-servable paths must be preserved honestly so `is_servable_image()` rejects them
    // (kills stubs that hardcode a constant `/tmp/fake.png` path).
    for unsafe_path in ["relative.png", "/tmp/../escape.png", "/tmp/report.txt"] {
        let flag = format_screenshot_flag(unsafe_path, "Desktop light capture");
        let sig = parse_post_signals(&flag);
        assert_eq!(
            sig.screenshots.len(),
            1,
            "flag should still parse: {flag:?}"
        );
        assert_eq!(sig.screenshots[0].path, unsafe_path);
        assert!(
            !sig.screenshots[0].is_servable_image(),
            "unsafe path {unsafe_path:?} must remain non-servable"
        );
    }
}

#[test]
fn inv_v3_report_screenshot_flags_round_trip_in_board_post() {
    let viewports = default_visual_qa_viewports();
    assert_eq!(viewports.len(), 4);

    let checks: Vec<ViewportCheck> = viewports
        .iter()
        .enumerate()
        .map(|(i, vp)| {
            clean_check(
                &vp.name,
                vp.width,
                vp.height,
                vp.color_scheme,
                &format!("/tmp/visual-qa/capture-{i}.png"),
            )
        })
        .collect();
    let expected_paths: Vec<String> = checks.iter().map(|c| c.screenshot_path.clone()).collect();

    let report = grade_visual_qa_report("http://127.0.0.1:4173", checks);
    assert_eq!(report.status, VisualQaStatus::Pass);
    assert_eq!(report.screenshot_flags.len(), 4);

    let board_post = format!(
        "@coordinator [done] Visual QA passed\n{}",
        report.screenshot_flags.join("\n")
    );
    let signals = parse_post_signals(&board_post);
    assert_eq!(
        signals.screenshots.len(),
        4,
        "all 4 report screenshot flags must parse from a board post"
    );

    let parsed_paths: Vec<String> = signals.screenshots.iter().map(|s| s.path.clone()).collect();
    assert_eq!(parsed_paths, expected_paths);

    for sf in &signals.screenshots {
        assert!(
            sf.is_servable_image(),
            "report screenshot flag path must be servable: {:?}",
            sf.path
        );
        let wc = sf.caption.split_whitespace().count();
        assert!(
            (1..=10).contains(&wc),
            "report screenshot caption must be 1..=10 words, got {wc}: {:?}",
            sf.caption
        );
    }
}

// ---------------------------------------------------------------------------
// INV-V4: Visual QA URL Validation
// ---------------------------------------------------------------------------

#[test]
fn inv_v4_proptest_accepts_valid_http_and_https_urls_idempotently() {
    let mut runner = seeded_runner(0x44);
    runner
        .run(&arb_valid_http_url(), |url| {
            let validated = validate_visual_qa_url(&url);
            prop_assert_eq!(
                validated.as_deref(),
                Ok(url.as_str()),
                "valid HTTP(S) URL must be accepted faithfully: {:?}",
                url
            );
            // Idempotency law.
            let second = validate_visual_qa_url(validated.as_ref().unwrap());
            prop_assert_eq!(second, validated);
            Ok(())
        })
        .unwrap();
}

#[test]
fn inv_v4_proptest_rejects_disallowed_schemes() {
    let disallowed_scheme = prop_oneof![
        Just("javascript:"),
        Just("JAVASCRIPT:"),
        Just("file://"),
        Just("ftp://"),
        Just("data:"),
        Just("ws://"),
        Just("wss://"),
        Just("about:"),
        Just("mailto:"),
        Just(""),
        Just("//"),
    ];
    let payload = "[a-zA-Z0-9./:_()-]{1,24}";

    let mut runner = seeded_runner(0x55);
    runner
        .run(&(disallowed_scheme, payload), |(scheme, body)| {
            let candidate = format!("{scheme}{body}");
            let res = validate_visual_qa_url(&candidate);
            prop_assert!(
                matches!(res, Err(CoreError::InvalidConfig(_))),
                "non-http(s) URL must be rejected: {candidate:?}, got {res:?}"
            );
            Ok(())
        })
        .unwrap();
}

#[test]
fn inv_v4_proptest_rejects_whitespace_and_control_chars_anywhere() {
    let bad_char = prop_oneof![
        Just(' '),
        Just('\t'),
        Just('\n'),
        Just('\r'),
        Just('\0'),
        Just('\x07'),
        Just('\x1b'),
        Just('\x7f'),
    ];

    let mut runner = seeded_runner(0x66);
    runner
        .run(&(arb_valid_http_url(), bad_char, 0usize..=100usize), |(url, ch, pos_raw)| {
            let idx = pos_raw % (url.len() + 1);
            let mut polluted = String::with_capacity(url.len() + 4);
            polluted.push_str(&url[..idx]);
            polluted.push(ch);
            polluted.push_str(&url[idx..]);

            let res = validate_visual_qa_url(&polluted);
            prop_assert!(
                matches!(res, Err(CoreError::InvalidConfig(_))),
                "URL containing whitespace/control char {ch:?} must be rejected: {polluted:?}, got {res:?}"
            );
            Ok(())
        })
        .unwrap();
}

#[test]
fn inv_v4_rejects_empty_and_missing_host_urls() {
    for bad in [
        "",
        " ",
        "\t\n",
        "http://",
        "https://",
        "http:///path",
        "https:///index.html",
        "http://?query=1",
        "https://#fragment",
        "http://:3000",
        "https://:443/app",
        "http:///",
        "javascript:alert(1)",
        "file:///etc/passwd",
    ] {
        let res = validate_visual_qa_url(bad);
        assert!(
            matches!(res, Err(CoreError::InvalidConfig(_))),
            "expected Err(InvalidConfig) for {bad:?}, got {res:?}"
        );
    }
}

// ===========================================================================
// T3 PDD Invariants: Off-the-Shelf Jigs (openapi, swift, sql-migrations),
// SWARM_BUILTIN_JIG_DIR, JigStepReport::duration_ms, and jig-operator Playbook
// ===========================================================================

#[allow(
    clippy::too_many_lines,
    reason = "integration spec exercises pass and falsification matrices sequentially"
)]
mod t3_jigs_spec {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};
    use std::time::Instant;

    use serde_json::Value;
    use tempfile::TempDir;

    use swarm_runner::adapters::config::ProjectConfig;
    use swarm_runner::adapters::jigs::{CheckStatus, JigStepReport, run_check_suite_with_mode};
    use swarm_runner::adapters::packs_loader::PacksLoader;
    use swarm_runner::core::check_mode::CheckMode;
    use swarm_runner::core::packs::BUILTIN_PRINCIPLE_NAMES;
    use swarm_runner::core::types::{ProofTier, RoleId, WorkflowMode};

    const NEW_JIGS: &[&str] = &["openapi", "swift", "sql-migrations"];
    const ALL_BUILTIN_JIGS: &[&str] = &[
        "rust",
        "python",
        "typescript",
        "openapi",
        "swift",
        "sql-migrations",
    ];

    fn manifest_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
    }

    fn write_executable(path: &Path, body: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent dir");
        }
        fs::write(path, body).expect("write executable file");
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod 755");
    }

    fn combined_output(out: &Output) -> String {
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    }

    fn init_git_repo(dir: &Path) {
        for args in [
            &["init", "-q"][..],
            &["config", "user.email", "t3-spec@example.com"][..],
            &["config", "user.name", "T3 Spec"][..],
        ] {
            let status = Command::new("git")
                .args(args)
                .current_dir(dir)
                .status()
                .expect("run git setup");
            assert!(status.success(), "git {args:?} failed");
        }
    }

    fn git_commit_all(dir: &Path, msg: &str) -> String {
        let add = Command::new("git")
            .args(["add", "-A"])
            .current_dir(dir)
            .status()
            .expect("git add");
        assert!(add.success(), "git add failed");
        let commit = Command::new("git")
            .args(["commit", "-q", "-m", msg])
            .current_dir(dir)
            .status()
            .expect("git commit");
        assert!(commit.success(), "git commit failed");
        let rev = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(dir)
            .output()
            .expect("git rev-parse");
        assert!(rev.status.success(), "git rev-parse failed");
        String::from_utf8_lossy(&rev.stdout).trim().to_owned()
    }

    /// Creates a minimal `PATH` directory containing basic POSIX utilities (if present on the host)
    /// while deliberately excluding language/parser runtimes (`python`, `python3`, `node`, `bun`,
    /// `deno`, `jq`, `swift`).
    fn minimal_posix_bin_dir(tmp: &Path) -> PathBuf {
        let bin_dir = tmp.join("minimal-posix-bin");
        fs::create_dir_all(&bin_dir).expect("mkdir minimal-posix-bin");
        let tools = [
            "awk", "basename", "cat", "cut", "dirname", "find", "grep", "head", "ls", "mktemp",
            "rm", "sed", "sort", "tail", "tr", "wc",
        ];
        for tool in tools {
            for prefix in ["/bin", "/usr/bin"] {
                let src = Path::new(prefix).join(tool);
                if src.is_file() {
                    let dst = bin_dir.join(tool);
                    if !dst.exists() {
                        let _ = std::os::unix::fs::symlink(&src, &dst);
                    }
                    break;
                }
            }
        }
        bin_dir
    }

    fn valid_openapi_spec() -> &'static str {
        r##"{
  "openapi": "3.0.3",
  "info": {
    "title": "Fixture API",
    "version": "1.0.0"
  },
  "paths": {
    "/items": {
      "get": {
        "operationId": "listItems",
        "responses": {
          "200": {
            "description": "List of items",
            "content": {
              "application/json": {
                "schema": { "$ref": "#/components/schemas/ItemList" }
              }
            }
          }
        }
      },
      "post": {
        "operationId": "createItem",
        "responses": {
          "201": {
            "description": "Created item",
            "content": {
              "application/json": {
                "schema": { "$ref": "#/components/schemas/Item" }
              }
            }
          }
        }
      }
    },
    "/health": {
      "get": {
        "operationId": "getHealth",
        "responses": {
          "200": {
            "description": "Health check",
            "content": {
              "application/json": {
                "schema": {
                  "type": "object",
                  "properties": {
                    "ok": { "type": "boolean" }
                  }
                }
              }
            }
          }
        }
      }
    }
  },
  "components": {
    "schemas": {
      "Item": {
        "type": "object",
        "properties": {
          "id": { "type": "string" }
        }
      },
      "ItemList": {
        "type": "array",
        "items": { "$ref": "#/components/schemas/Item" }
      }
    }
  }
}
"##
    }

    fn swift_invoked_for_pkg(log: &str, pkg_raw: &Path, pkg_canon: &Path, subcmd: &str) -> bool {
        let raw_s = pkg_raw.to_string_lossy();
        let canon_s = pkg_canon.to_string_lossy();
        log.lines().any(|line| {
            let Some((cwd, args)) = line.split_once('|') else {
                return false;
            };
            let matches_subcmd = args == subcmd || args.starts_with(&format!("{subcmd} "));
            let matches_dir = cwd == canon_s.as_ref()
                || cwd == raw_s.as_ref()
                || args.contains(canon_s.as_ref())
                || args.contains(raw_s.as_ref());
            matches_subcmd && matches_dir
        })
    }

    fn write_clean_sql_migrations(dir: &Path) {
        let mig = dir.join("migrations");
        fs::create_dir_all(&mig).expect("mkdir migrations");
        fs::write(
            mig.join("0001_create_users.sql"),
            "CREATE TABLE users (\n\
             \tid BIGSERIAL PRIMARY KEY,\n\
             \temail TEXT NOT NULL,\n\
             \tcreated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()\n\
             );\n",
        )
        .expect("write 0001");
        fs::write(
            mig.join("0002_create_orders.sql"),
            "CREATE TABLE orders (\n\
             \tid BIGSERIAL PRIMARY KEY,\n\
             \tuser_id BIGINT NOT NULL REFERENCES users(id),\n\
             \tplaced_at TIMESTAMPTZ NOT NULL DEFAULT NOW()\n\
             );\n\
             CREATE INDEX idx_orders_user_id ON orders (user_id);\n",
        )
        .expect("write 0002");
        fs::write(
            mig.join("0003_drop_legacy_temp.sql"),
            "DROP TABLE IF EXISTS legacy_temp;\n",
        )
        .expect("write 0003");
    }

    // -----------------------------------------------------------------------
    // INV-J1: Off-the-shelf jigs syntax, executable permissions, <=15-line
    // prompt-hints, PacksLoader embedding, and builtin_jigs_root().
    // -----------------------------------------------------------------------

    #[test]
    fn inv_j1_builtin_jigs_syntax_permissions_hints_and_embedded_availability() {
        for jig in NEW_JIGS {
            let check_path = manifest_dir().join("packs/jigs").join(jig).join("check");
            assert!(
                check_path.is_file(),
                "expected jig check script on disk: {}",
                check_path.display()
            );
            let script_src = fs::read_to_string(&check_path).expect("read jig script");
            assert!(
                script_src.starts_with("#!/bin/sh\n") || script_src.starts_with("#!/bin/sh\r\n"),
                "{jig}/check must start with POSIX #!/bin/sh"
            );
            let syntax = Command::new("sh")
                .arg("-n")
                .arg(&check_path)
                .output()
                .expect("run sh -n");
            assert!(
                syntax.status.success(),
                "sh -n failed for {jig}/check: {}",
                combined_output(&syntax)
            );
            let mode = fs::metadata(&check_path)
                .expect("metadata")
                .permissions()
                .mode();
            assert_eq!(
                mode & 0o111,
                0o111,
                "{jig}/check must be executable (0755), mode={mode:o}"
            );

            let hints_path = manifest_dir()
                .join("packs/jigs")
                .join(jig)
                .join("prompt-hints.md");
            assert!(
                hints_path.is_file(),
                "expected prompt-hints.md on disk: {}",
                hints_path.display()
            );
            let hints = fs::read_to_string(&hints_path).expect("read prompt-hints.md");
            assert!(
                !hints.trim().is_empty(),
                "{jig}/prompt-hints.md must be non-empty"
            );
            assert!(
                hints.lines().count() <= 15,
                "{jig}/prompt-hints.md must be <= 15 lines, got {}",
                hints.lines().count()
            );
        }

        assert!(PacksLoader::verify_embedded_packs_available());

        let tmp = TempDir::new().expect("tempdir");
        let target = tmp.path().join("target-repo");
        fs::create_dir_all(&target).expect("mkdir target");

        // Tier 3 embedded fallback (no on-disk packs_root).
        let embedded = PacksLoader::new(tmp.path().join("missing-packs"));
        for jig in ALL_BUILTIN_JIGS {
            let resolved_opt = embedded.resolve_jig_check_script(&target, &[], jig);
            assert!(resolved_opt.is_some(), "embedded jig '{jig}' must resolve");
            let resolved = resolved_opt.expect("checked Some above");
            assert!(resolved.is_file());
            assert!(!resolved.starts_with(&target));
            let mode = fs::metadata(&resolved)
                .expect("resolved meta")
                .permissions()
                .mode();
            assert_eq!(mode & 0o111, 0o111);
        }

        let embedded_hints = embedded.load_jig_hints(
            &target,
            &NEW_JIGS.iter().map(|j| (*j).to_owned()).collect::<Vec<_>>(),
        );
        assert_eq!(
            embedded_hints.len(),
            NEW_JIGS.len(),
            "all 3 new jigs must have embedded prompt-hints.md"
        );
        for hint in &embedded_hints {
            assert_ne!(hint.trim(), "");
            assert!(
                hint.lines().count() <= 15,
                "embedded hint exceeded 15 lines: {}",
                hint.lines().count()
            );
        }

        // builtin_jigs_root() materializes all built-in jigs when packs_root is absent.
        let mat_root = embedded
            .builtin_jigs_root()
            .expect("embedded builtin_jigs_root() must materialize built-in jigs");
        assert!(mat_root.is_dir());
        assert!(!mat_root.starts_with(&target));
        for jig in ALL_BUILTIN_JIGS {
            let script = mat_root.join(jig).join("check");
            assert!(
                script.is_file(),
                "materialized builtin_jigs_root missing {jig}/check at {}",
                script.display()
            );
            let mode = fs::metadata(&script)
                .expect("mat script meta")
                .permissions()
                .mode();
            assert_eq!(mode & 0o111, 0o111);
        }

        // builtin_jigs_root() returns <packs_root>/jigs directly when present on disk.
        let disk_packs = tmp.path().join("disk-packs");
        let disk_jigs = disk_packs.join("jigs");
        fs::create_dir_all(&disk_jigs).expect("mkdir disk jigs");
        let disk_loader = PacksLoader::new(disk_packs);
        assert_eq!(disk_loader.builtin_jigs_root(), Some(disk_jigs));
    }

    // -----------------------------------------------------------------------
    // INV-J2: openapi jig pass, falsification mutations, --base breaking-change
    // detection, and strict 0/1/2 exit codes.
    // -----------------------------------------------------------------------

    #[test]
    fn inv_j2_openapi_jig_pass_falsification_and_exit_codes() {
        let tmp = TempDir::new().expect("tempdir");
        let embedded = PacksLoader::new(tmp.path().join("missing-packs"));
        let proj = tmp.path().join("api-proj");
        fs::create_dir_all(&proj).expect("mkdir api-proj");
        init_git_repo(&proj);
        fs::write(proj.join("openapi.json"), valid_openapi_spec()).expect("write baseline spec");
        let base_sha = git_commit_all(&proj, "baseline openapi");

        let script = embedded
            .resolve_jig_check_script(&proj, &[], "openapi")
            .expect("resolve embedded openapi jig");

        // Exit 2 on invalid --mode, invalid --base, missing dir, and missing parser runtime.
        let bad_mode = Command::new(&script)
            .args(["--mode", "bogus"])
            .arg(&proj)
            .output()
            .expect("openapi bad mode");
        assert_eq!(bad_mode.status.code(), Some(2));

        let bad_base = Command::new(&script)
            .args(["--base", "deadbeef00000000"])
            .arg(&proj)
            .output()
            .expect("openapi bad base");
        assert_eq!(bad_base.status.code(), Some(2));

        let missing_dir = Command::new(&script)
            .arg(tmp.path().join("does-not-exist"))
            .output()
            .expect("openapi missing dir");
        assert_eq!(missing_dir.status.code(), Some(2));

        let min_bin = minimal_posix_bin_dir(tmp.path());
        let missing_runtime = Command::new("/bin/sh")
            .arg(&script)
            .arg(&proj)
            .env("PATH", &min_bin)
            .output()
            .expect("openapi missing runtime");
        let missing_runtime_out = combined_output(&missing_runtime);
        assert_eq!(
            missing_runtime.status.code(),
            Some(2),
            "expected exit 2 when parser runtime is absent; output={missing_runtime_out}"
        );
        let missing_rt_lower = missing_runtime_out.to_ascii_lowercase();
        assert!(
            missing_rt_lower.contains("python")
                || missing_rt_lower.contains("node")
                || missing_rt_lower.contains("jq"),
            "missing parser runtime error must name the missing tool (python/node/jq); output={missing_runtime_out}"
        );

        // Baseline passes in fast, full, and SWARM_CHECK_MODE=fast.
        for (args, env_mode) in [
            (vec!["--mode", "fast"], None),
            (vec!["--mode", "full"], None),
            (vec![], Some("fast")),
        ] {
            let mut cmd = Command::new(&script);
            cmd.args(&args).arg(&proj);
            if let Some(m) = env_mode {
                cmd.env("SWARM_CHECK_MODE", m);
            }
            let out = cmd.output().expect("openapi baseline");
            assert_eq!(
                out.status.code(),
                Some(0),
                "clean openapi spec must pass ({args:?}, {env_mode:?}): {}",
                combined_output(&out)
            );
        }

        // Falsification mutations: each must fail with exit 1 and actionable output.
        let malformed = "{ \"openapi\": \"3.0.3\", ";
        let missing_version = valid_openapi_spec().replace("\"openapi\": \"3.0.3\",", "");
        let invalid_version = valid_openapi_spec().replace("\"3.0.3\"", "\"not-a-version\"");
        let dup_op_id = valid_openapi_spec().replace(
            "\"operationId\": \"createItem\"",
            "\"operationId\": \"listItems\"",
        );
        let broken_ref = valid_openapi_spec().replace(
            "#/components/schemas/ItemList",
            "#/components/schemas/DoesNotExist",
        );
        let untyped_response = valid_openapi_spec().replace(
            "\"description\": \"Health check\",\n            \"content\": {\n              \"application/json\": {\n                \"schema\": {\n                  \"type\": \"object\",\n                  \"properties\": {\n                    \"ok\": { \"type\": \"boolean\" }\n                  }\n                }\n              }\n            }",
            "\"description\": \"Health check without schema\"",
        );
        assert_ne!(
            untyped_response,
            valid_openapi_spec(),
            "test fixture replacement for untyped response must apply"
        );

        let mutations = [
            ("malformed_json", malformed, "openapi.json"),
            ("missing_version", missing_version.as_str(), "openapi.json"),
            ("invalid_version", invalid_version.as_str(), "openapi.json"),
            ("duplicate_operation_id", dup_op_id.as_str(), "listItems"),
            ("broken_local_ref", broken_ref.as_str(), "DoesNotExist"),
            ("untyped_200_response", untyped_response.as_str(), "/health"),
        ];
        for (label, content, expected_token) in mutations {
            let mut_dir = tmp.path().join(format!("openapi-{label}"));
            fs::create_dir_all(&mut_dir).expect("mkdir mut_dir");
            fs::write(mut_dir.join("openapi.json"), content).expect("write mutated spec");
            let out = Command::new(&script)
                .args(["--mode", "full"])
                .arg(&mut_dir)
                .output()
                .expect("run openapi mutation");
            let text = combined_output(&out);
            assert_eq!(
                out.status.code(),
                Some(1),
                "openapi mutation '{label}' must fail with exit 1; output={text}"
            );
            assert!(
                text.contains(expected_token),
                "openapi mutation '{label}' output must name '{expected_token}'; output={text}"
            );
        }

        // --base <sha>: additive endpoint passes; removing a method or path fails with exit 1.
        let mut additive_val: Value =
            serde_json::from_str(valid_openapi_spec()).expect("parse baseline json");
        additive_val["paths"]["/status"] = serde_json::json!({
            "get": {
                "operationId": "getStatus",
                "responses": {
                    "200": {
                        "description": "Status",
                        "content": {
                            "application/json": {
                                "schema": { "type": "string" }
                            }
                        }
                    }
                }
            }
        });
        fs::write(
            proj.join("openapi.json"),
            serde_json::to_string_pretty(&additive_val).expect("ser additive"),
        )
        .expect("write additive");
        let add_out = Command::new(&script)
            .args(["--mode", "full", "--base", &base_sha])
            .arg(&proj)
            .output()
            .expect("run openapi additive");
        assert_eq!(
            add_out.status.code(),
            Some(0),
            "non-breaking additive endpoint must pass vs --base: {}",
            combined_output(&add_out)
        );

        let mut removed_method: Value =
            serde_json::from_str(valid_openapi_spec()).expect("parse baseline json");
        removed_method["paths"]["/items"]
            .as_object_mut()
            .expect("/items obj")
            .remove("post");
        fs::write(
            proj.join("openapi.json"),
            serde_json::to_string_pretty(&removed_method).expect("ser removed_method"),
        )
        .expect("write removed_method");
        let rm_method_out = Command::new(&script)
            .args(["--mode", "full", "--base", &base_sha])
            .arg(&proj)
            .output()
            .expect("run openapi removed method");
        let rm_method_text = combined_output(&rm_method_out);
        assert_eq!(
            rm_method_out.status.code(),
            Some(1),
            "removing POST /items vs --base must exit 1: {rm_method_text}"
        );
        assert!(
            rm_method_text.contains("/items")
                && rm_method_text.to_ascii_lowercase().contains("post"),
            "removing POST /items must name '/items' and 'post' in output: {rm_method_text}"
        );

        let mut removed_path: Value =
            serde_json::from_str(valid_openapi_spec()).expect("parse baseline json");
        removed_path["paths"]
            .as_object_mut()
            .expect("paths obj")
            .remove("/health");
        fs::write(
            proj.join("openapi.json"),
            serde_json::to_string_pretty(&removed_path).expect("ser removed_path"),
        )
        .expect("write removed_path");
        let rm_path_out = Command::new(&script)
            .args(["--mode", "full", "--base", &base_sha])
            .arg(&proj)
            .output()
            .expect("run openapi removed path");
        let rm_path_text = combined_output(&rm_path_out);
        assert_eq!(
            rm_path_out.status.code(),
            Some(1),
            "removing /health path vs --base must exit 1: {rm_path_text}"
        );
        assert!(
            rm_path_text.contains("/health"),
            "removing /health must name '/health' in output: {rm_path_text}"
        );
    }

    // -----------------------------------------------------------------------
    // INV-J3: swift jig Package.swift discovery (<dir> vs <dir>/ios), fast/full
    // mode behavior, missing swift -> exit 2, and build/test falsification.
    // -----------------------------------------------------------------------

    #[test]
    fn inv_j3_swift_jig_discovery_modes_missing_tool_and_falsification() {
        let tmp = TempDir::new().expect("tempdir");
        let embedded = PacksLoader::new(tmp.path().join("missing-packs"));
        let root_pkg = tmp.path().join("swift-root");
        fs::create_dir_all(&root_pkg).expect("mkdir swift-root");
        fs::write(
            root_pkg.join("Package.swift"),
            "// swift-tools-version: 5.9\n",
        )
        .expect("write root Package.swift");
        init_git_repo(&root_pkg);

        let ios_pkg = tmp.path().join("swift-ios");
        fs::create_dir_all(ios_pkg.join("ios")).expect("mkdir swift-ios/ios");
        fs::write(
            ios_pkg.join("ios/Package.swift"),
            "// swift-tools-version: 5.9\n",
        )
        .expect("write ios/Package.swift");

        let script = embedded
            .resolve_jig_check_script(&root_pkg, &[], "swift")
            .expect("resolve embedded swift jig");

        // Invalid args and missing swift binary -> exit 2.
        let bad_mode = Command::new(&script)
            .args(["--mode", "invalid"])
            .arg(&root_pkg)
            .output()
            .expect("swift bad mode");
        assert_eq!(bad_mode.status.code(), Some(2));

        let bad_base = Command::new(&script)
            .args(["--base", "deadbeef00000000"])
            .arg(&root_pkg)
            .output()
            .expect("swift bad base");
        assert_eq!(bad_base.status.code(), Some(2));

        let min_bin = minimal_posix_bin_dir(tmp.path());
        let missing_swift = Command::new("/bin/sh")
            .arg(&script)
            .arg(&root_pkg)
            .env("PATH", &min_bin)
            .output()
            .expect("swift missing binary");
        let missing_swift_out = combined_output(&missing_swift);
        assert_eq!(
            missing_swift.status.code(),
            Some(2),
            "missing swift binary must exit 2; output={missing_swift_out}"
        );
        assert!(
            missing_swift_out.to_ascii_lowercase().contains("swift"),
            "missing swift error must name 'swift'; output={missing_swift_out}"
        );

        // Deterministic fake `swift` shim on PATH.
        let fake_bin = tmp.path().join("fake-swift-bin");
        let log_file = tmp.path().join("swift-invocations.log");
        write_executable(
            &fake_bin.join("swift"),
            &format!(
                "#!/bin/sh\n\
                 printf '%s|%s\\n' \"$(pwd -P)\" \"$*\" >> \"{}\"\n\
                 if [ \"${{FAKE_SWIFT_FAIL:-}}\" = \"$1\" ]; then\n\
                   echo \"synthetic swift $1 error: missing symbol\"\n\
                   exit 1\n\
                 fi\n\
                 exit 0\n",
                log_file.display()
            ),
        );
        let orig_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_owned());
        let test_path = format!("{}:{orig_path}", fake_bin.display());

        // 1. Root Package.swift in fast mode -> `swift build` only, in <root_pkg>.
        fs::write(&log_file, "").expect("reset log");
        let root_fast = Command::new(&script)
            .args(["--mode", "fast"])
            .arg(&root_pkg)
            .env("PATH", &test_path)
            .output()
            .expect("swift root fast");
        assert_eq!(
            root_fast.status.code(),
            Some(0),
            "swift root fast failed: {}",
            combined_output(&root_fast)
        );
        let log = fs::read_to_string(&log_file).expect("read log");
        let root_canon = fs::canonicalize(&root_pkg).expect("canon root_pkg");
        assert!(
            swift_invoked_for_pkg(&log, &root_pkg, &root_canon, "build"),
            "fast mode must invoke swift build in root_pkg; log={log}"
        );
        assert!(
            !log.contains("|test"),
            "fast mode must NOT invoke swift test; log={log}"
        );

        // 2. SWARM_CHECK_MODE=fast env var respected when --mode omitted.
        fs::write(&log_file, "").expect("reset log");
        let env_fast = Command::new(&script)
            .arg(&root_pkg)
            .env("PATH", &test_path)
            .env("SWARM_CHECK_MODE", "fast")
            .output()
            .expect("swift env fast");
        assert_eq!(env_fast.status.code(), Some(0));
        let log = fs::read_to_string(&log_file).expect("read log");
        assert!(log.contains("|build"), "env fast log={log}");
        assert!(!log.contains("|test"), "env fast must skip test; log={log}");

        // 3. Root Package.swift in full mode -> `swift test` in <root_pkg>.
        fs::write(&log_file, "").expect("reset log");
        let root_full = Command::new(&script)
            .args(["--mode", "full"])
            .arg(&root_pkg)
            .env("PATH", &test_path)
            .output()
            .expect("swift root full");
        assert_eq!(
            root_full.status.code(),
            Some(0),
            "swift root full failed: {}",
            combined_output(&root_full)
        );
        let log = fs::read_to_string(&log_file).expect("read log");
        assert!(
            swift_invoked_for_pkg(&log, &root_pkg, &root_canon, "test"),
            "full mode must invoke swift test in root_pkg; log={log}"
        );

        // 4. Nested <dir>/ios/Package.swift discovery in fast & full modes.
        let ios_dir = ios_pkg.join("ios");
        let ios_canon = fs::canonicalize(&ios_dir).expect("canon ios dir");
        fs::write(&log_file, "").expect("reset log");
        let ios_fast = Command::new(&script)
            .args(["--mode", "fast"])
            .arg(&ios_pkg)
            .env("PATH", &test_path)
            .output()
            .expect("swift ios fast");
        assert_eq!(
            ios_fast.status.code(),
            Some(0),
            "swift ios fast failed: {}",
            combined_output(&ios_fast)
        );
        let log = fs::read_to_string(&log_file).expect("read log");
        assert!(
            swift_invoked_for_pkg(&log, &ios_dir, &ios_canon, "build"),
            "must discover <dir>/ios/Package.swift for swift build; log={log}"
        );
        assert!(!log.contains("|test"), "ios fast must skip test; log={log}");

        fs::write(&log_file, "").expect("reset log");
        let ios_full = Command::new(&script)
            .args(["--mode", "full"])
            .arg(&ios_pkg)
            .env("PATH", &test_path)
            .output()
            .expect("swift ios full");
        assert_eq!(ios_full.status.code(), Some(0));
        let log = fs::read_to_string(&log_file).expect("read log");
        assert!(
            swift_invoked_for_pkg(&log, &ios_dir, &ios_canon, "test"),
            "must discover <dir>/ios/Package.swift for swift test; log={log}"
        );

        // 5. Falsification: failing build (fast) and failing test (full) -> exit 1 with output.
        let fail_build = Command::new(&script)
            .args(["--mode", "fast"])
            .arg(&root_pkg)
            .env("PATH", &test_path)
            .env("FAKE_SWIFT_FAIL", "build")
            .output()
            .expect("swift fail build");
        assert_eq!(fail_build.status.code(), Some(1));
        assert!(
            combined_output(&fail_build).contains("synthetic swift build error"),
            "output={}",
            combined_output(&fail_build)
        );

        let fail_test = Command::new(&script)
            .args(["--mode", "full"])
            .arg(&root_pkg)
            .env("PATH", &test_path)
            .env("FAKE_SWIFT_FAIL", "test")
            .output()
            .expect("swift fail test");
        assert_eq!(fail_test.status.code(), Some(1));
        assert!(
            combined_output(&fail_test).contains("synthetic swift test error"),
            "output={}",
            combined_output(&fail_test)
        );
    }

    // -----------------------------------------------------------------------
    // INV-J4: sql-migrations jig static lint pass, falsification mutations,
    // and strict 0/1/2 exit codes (no database required).
    // -----------------------------------------------------------------------

    #[test]
    fn inv_j4_sql_migrations_jig_pass_falsification_and_exit_codes() {
        let tmp = TempDir::new().expect("tempdir");
        let embedded = PacksLoader::new(tmp.path().join("missing-packs"));
        let clean_proj = tmp.path().join("sql-clean");
        write_clean_sql_migrations(&clean_proj);
        init_git_repo(&clean_proj);

        let script = embedded
            .resolve_jig_check_script(&clean_proj, &[], "sql-migrations")
            .expect("resolve embedded sql-migrations jig");

        // Invalid args -> exit 2.
        let bad_mode = Command::new(&script)
            .args(["--mode", "bogus"])
            .arg(&clean_proj)
            .output()
            .expect("sql bad mode");
        assert_eq!(bad_mode.status.code(), Some(2));

        let bad_base = Command::new(&script)
            .args(["--base", "deadbeef00000000"])
            .arg(&clean_proj)
            .output()
            .expect("sql bad base");
        assert_eq!(bad_base.status.code(), Some(2));

        let missing_dir = Command::new(&script)
            .arg(tmp.path().join("no-such-sql-dir"))
            .output()
            .expect("sql missing dir");
        assert_eq!(missing_dir.status.code(), Some(2));

        // Clean baseline passes in fast and full modes without any database.
        for mode in ["fast", "full"] {
            let out = Command::new(&script)
                .args(["--mode", mode])
                .arg(&clean_proj)
                .output()
                .expect("sql baseline");
            assert_eq!(
                out.status.code(),
                Some(0),
                "clean migrations must pass in {mode} mode: {}",
                combined_output(&out)
            );
        }

        // Falsification cases: each single violation must exit 1 with actionable message.
        let cases: &[(&str, &str, &str)] = &[
            (
                "duplicate_numeric_prefix",
                "0002_duplicate_prefix.sql",
                "CREATE TABLE extra (id BIGSERIAL PRIMARY KEY, created_at TIMESTAMPTZ NOT NULL);\n",
            ),
            (
                "unnumbered_filename",
                "add_notes.sql",
                "CREATE TABLE notes (id BIGSERIAL PRIMARY KEY, created_at TIMESTAMPTZ NOT NULL);\n",
            ),
            (
                "unindexed_inline_fk",
                "0004_create_invoices.sql",
                "CREATE TABLE invoices (\n\
                 \tid BIGSERIAL PRIMARY KEY,\n\
                 \torder_id BIGINT NOT NULL REFERENCES orders(id),\n\
                 \tissued_at TIMESTAMPTZ NOT NULL DEFAULT NOW()\n\
                 );\n",
            ),
            (
                "unindexed_table_fk",
                "0004_create_audit_links.sql",
                "CREATE TABLE audit_links (\n\
                 \tid BIGSERIAL PRIMARY KEY,\n\
                 \tuser_id BIGINT NOT NULL,\n\
                 \tlinked_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),\n\
                 \tFOREIGN KEY (user_id) REFERENCES users(id)\n\
                 );\n",
            ),
            (
                "bare_timestamp",
                "0004_bare_timestamp.sql",
                "CREATE TABLE events (\n\
                 \tid BIGSERIAL PRIMARY KEY,\n\
                 \toccurred_at TIMESTAMP NOT NULL DEFAULT NOW()\n\
                 );\n",
            ),
            (
                "unguarded_drop",
                "0004_unguarded_drop.sql",
                "DROP TABLE legacy_temp;\n",
            ),
        ];

        for (label, file_name, sql) in cases {
            let mut_proj = tmp.path().join(format!("sql-{label}"));
            write_clean_sql_migrations(&mut_proj);
            fs::write(mut_proj.join("migrations").join(file_name), sql).expect("write bad sql");
            let out = Command::new(&script)
                .args(["--mode", "full"])
                .arg(&mut_proj)
                .output()
                .expect("run sql mutation");
            let text = combined_output(&out);
            assert_eq!(
                out.status.code(),
                Some(1),
                "sql-migrations mutation '{label}' must fail with exit 1; output={text}"
            );
            assert!(
                text.contains(file_name),
                "sql-migrations mutation '{label}' output must name offending file '{file_name}'; output={text}"
            );
        }
    }

    #[test]
    fn inv_j4_sql_migrations_alter_table_add_fk_regression() {
        let tmp = TempDir::new().expect("tempdir");
        let embedded = PacksLoader::new(tmp.path().join("missing-packs"));
        let probe = tmp.path().join("probe");
        fs::create_dir_all(&probe).expect("mkdir probe");
        let script = embedded
            .resolve_jig_check_script(&probe, &[], "sql-migrations")
            .expect("resolve embedded sql-migrations jig");

        let write_mig = |dir: &Path, name: &str, sql: &str| {
            let mig = dir.join("migrations");
            fs::create_dir_all(&mig).expect("mkdir migrations");
            fs::write(mig.join(name), sql).expect("write sql");
        };

        // 1. ADD CONSTRAINT fk_name FOREIGN KEY (user_id) REFERENCES users(id): indexed -> exit 0.
        let named_indexed = tmp.path().join("alter-named-fk-indexed");
        write_mig(
            &named_indexed,
            "0001_init.sql",
            "CREATE TABLE users (id BIGSERIAL PRIMARY KEY, created_at TIMESTAMPTZ NOT NULL);\n\
             CREATE TABLE orders (id BIGSERIAL PRIMARY KEY, user_id BIGINT NOT NULL, created_at TIMESTAMPTZ NOT NULL);\n\
             ALTER TABLE orders ADD CONSTRAINT fk_orders_user FOREIGN KEY (user_id) REFERENCES users(id);\n\
             CREATE INDEX idx_orders_user_id ON orders (user_id);\n",
        );
        let out = Command::new(&script)
            .args(["--mode", "full"])
            .arg(&named_indexed)
            .output()
            .expect("run named indexed");
        assert_eq!(
            out.status.code(),
            Some(0),
            "indexed ADD CONSTRAINT FOREIGN KEY must exit 0; output={}",
            combined_output(&out)
        );

        // 2. ADD CONSTRAINT fk_name FOREIGN KEY (user_id) REFERENCES users(id): unindexed -> exit 1
        //    naming orders(user_id) and NOT (constraint).
        let named_unindexed = tmp.path().join("alter-named-fk-unindexed");
        write_mig(
            &named_unindexed,
            "0001_init.sql",
            "CREATE TABLE users (id BIGSERIAL PRIMARY KEY, created_at TIMESTAMPTZ NOT NULL);\n\
             CREATE TABLE orders (id BIGSERIAL PRIMARY KEY, user_id BIGINT NOT NULL, created_at TIMESTAMPTZ NOT NULL);\n\
             ALTER TABLE orders ADD CONSTRAINT fk_orders_user FOREIGN KEY (user_id) REFERENCES users(id);\n",
        );
        let out = Command::new(&script)
            .args(["--mode", "full"])
            .arg(&named_unindexed)
            .output()
            .expect("run named unindexed");
        let text = combined_output(&out);
        assert_eq!(
            out.status.code(),
            Some(1),
            "unindexed ADD CONSTRAINT FOREIGN KEY must exit 1; output={text}"
        );
        assert!(
            text.contains("orders(user_id)") && !text.contains("(constraint)"),
            "expected orders(user_id) without phantom (constraint); output={text}"
        );

        // 3. ADD FOREIGN KEY (user_id) REFERENCES users(id): indexed -> exit 0.
        let anon_indexed = tmp.path().join("alter-anon-fk-indexed");
        write_mig(
            &anon_indexed,
            "0001_init.sql",
            "CREATE TABLE users (id BIGSERIAL PRIMARY KEY, created_at TIMESTAMPTZ NOT NULL);\n\
             CREATE TABLE orders (id BIGSERIAL PRIMARY KEY, user_id BIGINT NOT NULL, created_at TIMESTAMPTZ NOT NULL);\n\
             ALTER TABLE orders ADD FOREIGN KEY (user_id) REFERENCES users(id);\n\
             CREATE INDEX idx_orders_user_id ON orders (user_id);\n",
        );
        let out = Command::new(&script)
            .args(["--mode", "full"])
            .arg(&anon_indexed)
            .output()
            .expect("run anon indexed");
        assert_eq!(
            out.status.code(),
            Some(0),
            "indexed ADD FOREIGN KEY must exit 0; output={}",
            combined_output(&out)
        );

        // 4. ADD FOREIGN KEY (user_id) REFERENCES users(id): unindexed -> exit 1
        //    naming orders(user_id) and NOT (foreign).
        let anon_unindexed = tmp.path().join("alter-anon-fk-unindexed");
        write_mig(
            &anon_unindexed,
            "0001_init.sql",
            "CREATE TABLE users (id BIGSERIAL PRIMARY KEY, created_at TIMESTAMPTZ NOT NULL);\n\
             CREATE TABLE orders (id BIGSERIAL PRIMARY KEY, user_id BIGINT NOT NULL, created_at TIMESTAMPTZ NOT NULL);\n\
             ALTER TABLE orders ADD FOREIGN KEY (user_id) REFERENCES users(id);\n",
        );
        let out = Command::new(&script)
            .args(["--mode", "full"])
            .arg(&anon_unindexed)
            .output()
            .expect("run anon unindexed");
        let text = combined_output(&out);
        assert_eq!(
            out.status.code(),
            Some(1),
            "unindexed ADD FOREIGN KEY must exit 1; output={text}"
        );
        assert!(
            text.contains("orders(user_id)") && !text.contains("(foreign)"),
            "expected orders(user_id) without phantom (foreign); output={text}"
        );
    }

    #[test]
    fn inv_j4_sql_migrations_base_scoping_regression() {
        let tmp = TempDir::new().expect("tempdir");
        let embedded = PacksLoader::new(tmp.path().join("missing-packs"));
        let repo = tmp.path().join("sql-base-scoped");
        let mig = repo.join("migrations");
        fs::create_dir_all(&mig).expect("mkdir migrations");
        init_git_repo(&repo);

        // Pre-existing immutable baseline migration with violations (bare TIMESTAMP, unguarded DROP,
        // unindexed FK) plus a valid table+index for cross-migration index coverage.
        fs::write(
            mig.join("0001_legacy.sql"),
            "CREATE TABLE users (id BIGSERIAL PRIMARY KEY, created_at TIMESTAMP NOT NULL);\n\
             CREATE TABLE orgs (id BIGSERIAL PRIMARY KEY, created_at TIMESTAMPTZ NOT NULL);\n\
             CREATE TABLE accounts (id BIGSERIAL PRIMARY KEY, org_id BIGINT NOT NULL, created_at TIMESTAMPTZ NOT NULL);\n\
             CREATE INDEX idx_accounts_org_id ON accounts (org_id);\n\
             CREATE TABLE legacy_orders (id BIGSERIAL PRIMARY KEY, user_id BIGINT NOT NULL REFERENCES users(id));\n\
             DROP TABLE legacy_scratch;\n",
        )
        .expect("write baseline");
        let base_sha = git_commit_all(&repo, "immutable baseline");

        let script = embedded
            .resolve_jig_check_script(&repo, &[], "sql-migrations")
            .expect("resolve embedded sql-migrations jig");

        // Without --base: baseline violations fail.
        let without_base = Command::new(&script)
            .args(["--mode", "full"])
            .arg(&repo)
            .output()
            .expect("run without --base");
        assert_eq!(without_base.status.code(), Some(1));
        assert!(combined_output(&without_base).contains("0001_legacy.sql"));

        // With --base <sha> and unchanged baseline: exit 0.
        let unchanged = Command::new(&script)
            .args(["--mode", "full", "--base", &base_sha])
            .arg(&repo)
            .output()
            .expect("run unchanged --base");
        assert_eq!(
            unchanged.status.code(),
            Some(0),
            "unchanged baseline violations must be ignored under --base; output={}",
            combined_output(&unchanged)
        );

        // Cross-migration indexes (in baseline and in another new migration) satisfy new FKs -> exit 0.
        fs::write(
            mig.join("0002_new_fks.sql"),
            "ALTER TABLE accounts ADD CONSTRAINT fk_accounts_org FOREIGN KEY (org_id) REFERENCES orgs(id);\n\
             CREATE TABLE sessions (id BIGSERIAL PRIMARY KEY, user_id BIGINT NOT NULL REFERENCES users(id), created_at TIMESTAMPTZ NOT NULL);\n",
        )
        .expect("write 0002");
        fs::write(
            mig.join("0003_sessions_idx.sql"),
            "CREATE INDEX idx_sessions_user_id ON sessions (user_id);\n",
        )
        .expect("write 0003");
        let cross_idx = Command::new(&script)
            .args(["--mode", "full", "--base", &base_sha])
            .arg(&repo)
            .output()
            .expect("run cross-migration idx");
        assert_eq!(
            cross_idx.status.code(),
            Some(0),
            "cross-migration indexes must satisfy new FKs under --base; output={}",
            combined_output(&cross_idx)
        );
        let _clean_sha = git_commit_all(&repo, "clean scoped migrations");

        // Untracked new migration with violation -> exit 1 naming new file only.
        let untracked_bad = mig.join("0004_untracked_bad.sql");
        fs::write(
            &untracked_bad,
            "CREATE TABLE events (id BIGSERIAL PRIMARY KEY, occurred_at TIMESTAMP NOT NULL);\n",
        )
        .expect("write untracked bad");
        let untracked_out = Command::new(&script)
            .args(["--mode", "full", "--base", &base_sha])
            .arg(&repo)
            .output()
            .expect("run untracked bad");
        let untracked_text = combined_output(&untracked_out);
        assert_eq!(untracked_out.status.code(), Some(1));
        assert!(
            untracked_text.contains("0004_untracked_bad.sql")
                && !untracked_text.contains("0001_legacy.sql"),
            "output={untracked_text}"
        );
        fs::remove_file(&untracked_bad).expect("remove untracked bad");

        // Duplicate numeric prefix colliding with unchanged baseline -> exit 1.
        for dup_name in ["0001_aaa_dup.sql", "0001_zzz_dup.sql"] {
            let dup_path = mig.join(dup_name);
            fs::write(
                &dup_path,
                "CREATE TABLE dup_tbl (id BIGSERIAL PRIMARY KEY, created_at TIMESTAMPTZ NOT NULL);\n",
            )
            .expect("write dup");
            let dup_out = Command::new(&script)
                .args(["--mode", "full", "--base", &base_sha])
                .arg(&repo)
                .output()
                .expect("run dup prefix");
            let dup_text = combined_output(&dup_out);
            assert_eq!(
                dup_out.status.code(),
                Some(1),
                "duplicate prefix {dup_name} must fail under --base; output={dup_text}"
            );
            assert!(
                dup_text.contains(dup_name),
                "output must name {dup_name}; output={dup_text}"
            );
            fs::remove_file(&dup_path).expect("remove dup");
        }

        // Tracked new migration with violation -> exit 1 naming tracked file only.
        fs::write(mig.join("0004_tracked_bad.sql"), "DROP TABLE temp_old;\n")
            .expect("write tracked bad");
        let _bad_sha = git_commit_all(&repo, "tracked bad migration");
        let tracked_out = Command::new(&script)
            .args(["--mode", "full", "--base", &base_sha])
            .arg(&repo)
            .output()
            .expect("run tracked bad");
        let tracked_text = combined_output(&tracked_out);
        assert_eq!(tracked_out.status.code(), Some(1));
        assert!(
            tracked_text.contains("0004_tracked_bad.sql")
                && !tracked_text.contains("0001_legacy.sql"),
            "output={tracked_text}"
        );

        // Modified baseline migration -> exit 1 naming modified baseline file.
        let mod_repo = tmp.path().join("sql-base-modified");
        let mod_mig = mod_repo.join("migrations");
        fs::create_dir_all(&mod_mig).expect("mkdir mod migrations");
        init_git_repo(&mod_repo);
        fs::write(
            mod_mig.join("0001_base.sql"),
            "CREATE TABLE t (id BIGSERIAL PRIMARY KEY, created_at TIMESTAMP NOT NULL);\n",
        )
        .expect("write mod base");
        let mod_base = git_commit_all(&mod_repo, "mod base");
        fs::write(
            mod_mig.join("0001_base.sql"),
            "CREATE TABLE t (id BIGSERIAL PRIMARY KEY, created_at TIMESTAMP NOT NULL, updated_at TIMESTAMP);\n",
        )
        .expect("modify base");
        let mod_out = Command::new(&script)
            .args(["--mode", "full", "--base", &mod_base])
            .arg(&mod_repo)
            .output()
            .expect("run modified baseline");
        let mod_text = combined_output(&mod_out);
        assert_eq!(mod_out.status.code(), Some(1));
        assert!(mod_text.contains("0001_base.sql"), "output={mod_text}");
    }

    // -----------------------------------------------------------------------
    // INV-J5: SWARM_BUILTIN_JIG_DIR composition hook and JigStepReport::duration_ms.
    // -----------------------------------------------------------------------

    #[test]
    fn inv_j5_builtin_jig_dir_composition_and_duration_ms() {
        // 1. Serde contract on JigStepReport::duration_ms:
        //    - None is omitted on serialization (`skip_serializing_if = "Option::is_none"`).
        //    - Missing field deserializes as None (`#[serde(default)]`).
        //    - Some(ms) round-trips faithfully.
        let without_dur = JigStepReport {
            name: "jig:sample".to_owned(),
            status: CheckStatus::Pass,
            exit_code: 0,
            output: String::new(),
            duration_ms: None,
        };
        let encoded_none: Value =
            serde_json::to_value(&without_dur).expect("serialize JigStepReport without duration");
        assert!(
            encoded_none.get("duration_ms").is_none(),
            "duration_ms: None must be omitted from JSON: {encoded_none}"
        );
        let decoded_legacy: JigStepReport = serde_json::from_value(serde_json::json!({
            "name": "jig:legacy",
            "status": "pass",
            "exit_code": 0,
            "output": ""
        }))
        .expect("deserialize legacy JigStepReport without duration_ms");
        assert_eq!(decoded_legacy.duration_ms, None);

        let with_dur = JigStepReport {
            duration_ms: Some(123),
            ..without_dur
        };
        let decoded_dur: JigStepReport =
            serde_json::from_str(&serde_json::to_string(&with_dur).expect("ser with dur"))
                .expect("deser with dur");
        assert_eq!(decoded_dur.duration_ms, Some(123));

        // 2. Repo-local custom jig delegates to $SWARM_BUILTIN_JIG_DIR/sql-migrations/check
        //    even when PacksLoader has no on-disk packs_root (embedded materialization path).
        let tmp = TempDir::new().expect("tempdir");
        let repo = tmp.path().join("composed-repo");
        write_clean_sql_migrations(&repo);
        write_executable(
            &repo.join(".swarm/jigs/compose-sql/check"),
            "#!/bin/sh\n\
             set -eu\n\
             if [ -z \"${SWARM_BUILTIN_JIG_DIR:-}\" ]; then\n\
               echo \"SWARM_BUILTIN_JIG_DIR not set\" >&2\n\
               exit 1\n\
             fi\n\
             if [ ! -x \"$SWARM_BUILTIN_JIG_DIR/sql-migrations/check\" ]; then\n\
               echo \"missing builtin sql-migrations jig in $SWARM_BUILTIN_JIG_DIR\" >&2\n\
               exit 1\n\
             fi\n\
             sleep 0.3\n\
             exec \"$SWARM_BUILTIN_JIG_DIR/sql-migrations/check\" \"$@\"\n",
        );

        let embedded = PacksLoader::new(tmp.path().join("missing-packs"));
        let mut cfg = ProjectConfig::default();
        cfg.project.jigs = vec!["compose-sql".into()];
        cfg.oracle.extra_checks = vec![
            "test -n \"${SWARM_BUILTIN_JIG_DIR:-}\" && test -x \"$SWARM_BUILTIN_JIG_DIR/openapi/check\""
                .to_owned(),
        ];

        let started = Instant::now();
        let pass_rep =
            run_check_suite_with_mode(&repo, &cfg, &embedded, None, &[], true, CheckMode::Full);
        let wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        assert_eq!(
            pass_rep.status,
            CheckStatus::Pass,
            "composed jig + oracle must pass: {pass_rep:?}"
        );
        let jig_step = pass_rep
            .jig_steps
            .iter()
            .find(|s| s.name == "jig:compose-sql")
            .expect("jig:compose-sql step");
        assert_eq!(jig_step.exit_code, 0);
        let jig_ms = jig_step
            .duration_ms
            .expect("executed jig step must record duration_ms");
        assert!(
            jig_ms >= 250 && jig_ms <= wall_ms,
            "jig duration_ms ({jig_ms}) must reflect real 0.3s sleep within wall clock ({wall_ms}ms)"
        );
        let oracle_step = pass_rep
            .jig_steps
            .iter()
            .find(|s| s.name.starts_with("oracle:"))
            .expect("oracle step");
        assert_eq!(oracle_step.status, CheckStatus::Pass);
        let oracle_ms = oracle_step
            .duration_ms
            .expect("oracle extra_check step must record duration_ms");
        assert!(
            oracle_ms <= wall_ms && oracle_ms < jig_ms,
            "fast oracle duration_ms ({oracle_ms}) must be <= wall ({wall_ms}ms) and strictly less than slow jig ({jig_ms}ms)"
        );

        // 3. Mutating migrations causes delegated built-in jig to fail through composition hook.
        fs::write(
            repo.join("migrations/0004_bad.sql"),
            "DROP TABLE legacy_temp;\n",
        )
        .expect("write bad migration");
        let fail_rep =
            run_check_suite_with_mode(&repo, &cfg, &embedded, None, &[], true, CheckMode::Full);
        assert_eq!(fail_rep.status, CheckStatus::CodeFailure);
        let failed_step = fail_rep
            .jig_steps
            .iter()
            .find(|s| s.name == "jig:compose-sql")
            .expect("failed jig:compose-sql step");
        assert_eq!(failed_step.exit_code, 1);
        assert!(
            failed_step.duration_ms.is_some(),
            "failing jig step must still record duration_ms"
        );
    }

    // -----------------------------------------------------------------------
    // INV-J6: jig-operator playbook content, 3-tier precedence, and isolation
    // from normal worker prompts (`load_principles_for_role` unchanged).
    // -----------------------------------------------------------------------

    #[test]
    fn inv_j6_jig_operator_playbook_precedence_content_and_worker_prompt_isolation() {
        let on_disk = manifest_dir().join("packs/principles/jig-operator.md");
        assert!(
            on_disk.is_file(),
            "expected packs/principles/jig-operator.md on disk"
        );

        let tmp = TempDir::new().expect("tempdir");
        let target = tmp.path().join("repo");
        let packs_root = tmp.path().join("packs-root");
        fs::create_dir_all(&target).expect("mkdir target");
        fs::create_dir_all(&packs_root).expect("mkdir packs_root");

        let loader = PacksLoader::new(packs_root.clone());

        // Tier 3: embedded fallback returns the jig-operator playbook encoding the
        // 5-step acceptance standard and 3 triggers.
        let embedded_playbook = loader
            .load_jig_operator_playbook(&target)
            .expect("embedded jig-operator playbook must load");
        let lower = embedded_playbook.to_ascii_lowercase();
        assert!(
            lower.contains("falsif") || lower.contains("mutation"),
            "jig-operator must encode falsification/mutation step"
        );
        assert!(
            lower.contains("prescriptive"),
            "jig-operator must encode prescriptive error messages"
        );
        assert!(
            lower.contains("5s") && lower.contains("60s") && lower.contains(".swarm/verify"),
            "jig-operator must encode <5s/<60s stateless budget vs .swarm/verify/"
        );
        assert!(
            lower.contains("15") && lower.contains("prompt-hints.md"),
            "jig-operator must encode <=15-line prompt-hints.md rule"
        );
        assert!(
            lower.contains("baseline"),
            "jig-operator must encode clean baseline pass"
        );
        assert!(
            lower.contains("bootstrap") && (lower.contains("2-4") || lower.contains("2–4")),
            "jig-operator must encode bootstrap (2-4 jigs) trigger"
        );
        assert!(
            lower.contains("incident") || lower.contains("ratchet"),
            "jig-operator must encode post-incident ratchet trigger"
        );
        assert!(
            lower.contains("maintenance") || lower.contains("prun"),
            "jig-operator must encode maintenance/pruning trigger"
        );

        // Tier 2: <packs_root>/principles/jig-operator.md overrides embedded.
        let disk_principles = packs_root.join("principles");
        fs::create_dir_all(&disk_principles).expect("mkdir disk principles");
        let disk_override = "# Disk Jig Operator Override\n";
        fs::write(disk_principles.join("jig-operator.md"), disk_override)
            .expect("write disk override");
        assert_eq!(
            loader.load_jig_operator_playbook(&target).as_deref(),
            Some(disk_override)
        );

        // Tier 1: <target>/.swarm/principles/jig-operator.md overrides packs_root & embedded.
        let repo_principles = target.join(".swarm/principles");
        fs::create_dir_all(&repo_principles).expect("mkdir repo principles");
        let sentinel = "SENTINEL_JIG_OPERATOR_DO_NOT_INJECT";
        fs::write(repo_principles.join("jig-operator.md"), sentinel).expect("write repo override");
        assert_eq!(
            loader.load_jig_operator_playbook(&target).as_deref(),
            Some(sentinel)
        );

        // Worker prompt isolation: jig-operator must NOT be in BUILTIN_PRINCIPLE_NAMES
        // and must NEVER be injected by `load_principles_for_role` for any role/mode/tier.
        assert!(
            !BUILTIN_PRINCIPLE_NAMES.contains(&"jig-operator"),
            "BUILTIN_PRINCIPLE_NAMES must not include jig-operator"
        );
        let all_roles = [
            RoleId::Coordinator,
            RoleId::SpecAuthor,
            RoleId::Builder,
            RoleId::Reviewer,
            RoleId::VisualCritic,
            RoleId::Qa,
            RoleId::FormalVerifier,
            RoleId::Mechanic,
            RoleId::Helper,
            RoleId::Scout,
        ];
        let all_modes = [
            WorkflowMode::Standard,
            WorkflowMode::DesignIteration,
            WorkflowMode::QuickFix,
        ];
        let all_tiers = [ProofTier::Fast, ProofTier::Standard, ProofTier::Formal];
        for role in all_roles {
            for mode in all_modes {
                for tier in all_tiers {
                    let role_playbooks = loader.load_principles_for_role(&target, role, mode, tier);
                    assert!(
                        role_playbooks.iter().all(|p| !p.contains(sentinel)
                            && !p.to_ascii_lowercase().contains("jig-operator")
                            && !p.to_ascii_lowercase().contains("jig operator")),
                        "load_principles_for_role({role:?}, {mode:?}, {tier:?}) must not inject jig-operator"
                    );
                }
            }
        }
    }
}
