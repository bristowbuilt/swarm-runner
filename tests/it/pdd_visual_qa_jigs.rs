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
