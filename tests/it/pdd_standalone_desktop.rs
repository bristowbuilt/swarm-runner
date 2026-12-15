//! PDD Layer 1 executable proof obligations for the Standalone Desktop App (`Swarm Runner.app`).
//!
//! Spec ID: `standalone-desktop-app` (Tier: `Stateful`).
//!
//! Covers:
//! - INV-S1 (`classify_desktop_launch`): Dual-mode dispatch for the unified `swarm-runner-desktop`
//!   binary — empty args, macOS Finder `-psn_*` args, and unknown macOS/launch flags classify as
//!   `DesktopLaunchMode::Gui`; known headless CLI subcommands (`mcp-stdio`, `ui`, `service`,
//!   `check`, `doctor`, `status`, `auth`, `run`, `resume`, `board`, `mcp-serve`, `render-prompt`,
//!   `help`) and help/version flags (`--help`, `-h`, `--version`, `-V`) as first argument with
//!   arbitrary trailing args ALWAYS classify as `DesktopLaunchMode::HeadlessCli`.
//! - INV-S2 (`validate_service_binary_candidate` & `is_swarm_runner_cli_binary`): Accepts BOTH
//!   `swarm-runner` and `swarm-runner-desktop` (and `.exe` variants) in arbitrary valid parent
//!   directories preserving exact input path; fail-closed rejects unrelated executables, wrong
//!   extensions (e.g. `swarm-runner.sh`), empty paths, and directory-only paths, with exact
//!   equivalence `is_swarm_runner_cli_binary(&p) == validate_service_binary_candidate(p).is_ok()`.
//! - INV-S3 (`render_macos_info_plist` & `MacOsBundleConfig::swarm_runner_default`): Exact default
//!   bundle metadata, valid XML 1.0 Apple plist header/DTD/structure, all required bundle keys,
//!   and complete XML entity escaping (`&`, `<`, `>`, `"`, `'`) with lossless round-trip.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::too_many_lines,
    reason = "PDD proof suite uses explicit assertions and reference parsers for clear counterexamples"
)]

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

use proptest::prelude::*;
use proptest::test_runner::RngSeed;

use swarm_runner::adapters::service::{
    is_swarm_runner_cli_binary, validate_service_binary_candidate,
};
use swarm_runner::core::desktop::{
    DesktopLaunchMode, MacOsBundleConfig, classify_desktop_launch, render_macos_info_plist,
};

// =========================================================================
// INV-S1: Unified Desktop Binary Launch Classification (`classify_desktop_launch`)
// =========================================================================

const HEADLESS_CLI_FIRST_ARGS: &[&str] = &[
    "mcp-stdio",
    "hub-mcp",
    "ui",
    "service",
    "check",
    "doctor",
    "status",
    "auth",
    "run",
    "resume",
    "board",
    "mcp-serve",
    "render-prompt",
    "visual-qa",
    "impact",
    "pair",
    "gc",
    "eval",
    "stop",
    "pr-babysit",
    "help",
    "--help",
    "-h",
    "--version",
    "-V",
];

/// The app's program is the command-line tool too. A subcommand missing from the list in
/// `classify_desktop_launch` opens the app window instead of running.
#[test]
fn every_cli_subcommand_runs_headless_from_the_desktop_binary() {
    use clap::CommandFactory;

    let cli = swarm_runner::cli::Cli::command();
    let names: Vec<&str> = cli.get_subcommands().map(clap::Command::get_name).collect();
    assert!(names.contains(&"gc") && names.contains(&"ui"), "{names:?}");
    for name in names {
        assert_eq!(
            classify_desktop_launch(&[name.to_owned()]),
            DesktopLaunchMode::HeadlessCli,
            "`{name}` would open the app window instead of running"
        );
        assert!(
            is_known_headless_first_arg(name),
            "add `{name}` to this file's list too"
        );
    }
}

fn is_known_headless_first_arg(arg: &str) -> bool {
    HEADLESS_CLI_FIRST_ARGS.contains(&arg)
}

fn arb_headless_first_arg() -> impl Strategy<Value = String> {
    prop::sample::select(HEADLESS_CLI_FIRST_ARGS).prop_map(ToOwned::to_owned)
}

fn arb_psn_arg() -> impl Strategy<Value = String> {
    (0u32..=999_999u32, 0u32..=999_999u32).prop_map(|(hi, lo)| format!("-psn_{hi}_{lo}"))
}

fn arb_trailing_arg() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("--port".to_owned()),
        Just("7742".to_owned()),
        Just("--hub-home".to_owned()),
        Just("/Users/dev/.swarm-runner".to_owned()),
        Just("--url".to_owned()),
        Just("http://127.0.0.1:7742/mcp".to_owned()),
        Just("--token".to_owned()),
        Just("tok_secret_123".to_owned()),
        Just("--help".to_owned()),
        Just("ui".to_owned()),
        Just("mcp-stdio".to_owned()),
        Just(String::new()),
        arb_psn_arg(),
        "[A-Za-z0-9_./:=+-]{0,24}",
    ]
}

fn arb_non_cli_first_arg() -> impl Strategy<Value = String> {
    prop_oneof![
        arb_psn_arg(),
        Just("-AppleLanguages".to_owned()),
        Just("-NSDocumentRevisionsDebugMode".to_owned()),
        Just("-NSConstraintBasedLayoutVisualizeMutuallyExclusiveConstraints".to_owned()),
        Just("--unknown-flag".to_owned()),
        Just("-v".to_owned()),
        Just("-H".to_owned()),
        Just("UI".to_owned()),
        Just("MCP-STDIO".to_owned()),
        Just("Help".to_owned()),
        Just("ui-extra".to_owned()),
        Just("mcp-stdio2".to_owned()),
        Just("run-now".to_owned()),
        Just(String::new()),
        "[A-Za-z0-9_.-]{1,20}".prop_filter("must not be a known headless CLI token", |s| {
            !is_known_headless_first_arg(s)
        }),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_5001_0001),
        .. ProptestConfig::default()
    })]

    /// INV-S1a: Any known headless CLI subcommand or help/version flag in `args[0]`
    /// MUST classify as `DesktopLaunchMode::HeadlessCli`, regardless of trailing arguments.
    #[test]
    fn inv_s1_known_cli_subcommands_and_flags_classify_headless_proptest(
        first in arb_headless_first_arg(),
        trailing in prop::collection::vec(arb_trailing_arg(), 0..=8),
    ) {
        let mut args = Vec::with_capacity(1 + trailing.len());
        args.push(first);
        args.extend(trailing);

        let mode = classify_desktop_launch(&args);
        prop_assert_eq!(mode, DesktopLaunchMode::HeadlessCli);
        // Pure determinism check.
        prop_assert_eq!(classify_desktop_launch(&args), mode);
    }

    /// INV-S1b: macOS Finder `-psn_*` launch arguments (one or more, with arbitrary trailing args)
    /// MUST ALWAYS classify as `DesktopLaunchMode::Gui`.
    #[test]
    fn inv_s1_macos_finder_psn_args_classify_gui_proptest(
        psn_args in prop::collection::vec(arb_psn_arg(), 1..=4),
        trailing in prop::collection::vec(arb_trailing_arg(), 0..=4),
    ) {
        let mut args = psn_args;
        args.extend(trailing);

        prop_assert_eq!(classify_desktop_launch(&args), DesktopLaunchMode::Gui);
    }

    /// INV-S1c: Non-CLI / unknown macOS launch flags in `args[0]` classify as
    /// `DesktopLaunchMode::Gui` so Finder/LaunchServices invocations never crash.
    #[test]
    fn inv_s1_unknown_non_cli_args_classify_gui_proptest(
        first in arb_non_cli_first_arg(),
        trailing in prop::collection::vec(arb_trailing_arg(), 0..=6),
    ) {
        let mut args = Vec::with_capacity(1 + trailing.len());
        args.push(first);
        args.extend(trailing);

        prop_assert_eq!(classify_desktop_launch(&args), DesktopLaunchMode::Gui);
    }

    /// INV-S1d: Recursive-spawn guard — `mcp-stdio --url ... --token ...` and
    /// `ui --port ... --hub-home ...` MUST ALWAYS classify as `DesktopLaunchMode::HeadlessCli`.
    #[test]
    fn inv_s1_embedded_mcp_stdio_and_launchd_ui_never_spawn_gui_proptest(
        port in 1u16..=65535u16,
        token in "[A-Za-z0-9_-]{8,32}",
        hub_home in "/[A-Za-z0-9._/-]{1,40}",
    ) {
        let mcp_args = vec![
            "mcp-stdio".to_owned(),
            "--url".to_owned(),
            format!("http://127.0.0.1:{port}/mcp"),
            "--token".to_owned(),
            token,
        ];
        prop_assert_eq!(
            classify_desktop_launch(&mcp_args),
            DesktopLaunchMode::HeadlessCli
        );

        let ui_args = vec![
            "ui".to_owned(),
            "--port".to_owned(),
            port.to_string(),
            "--hub-home".to_owned(),
            hub_home,
        ];
        prop_assert_eq!(
            classify_desktop_launch(&ui_args),
            DesktopLaunchMode::HeadlessCli
        );
    }
}

#[test]
fn inv_s1_classify_desktop_launch_boundary_and_trait_cases() {
    // Empty args -> Gui.
    assert_eq!(classify_desktop_launch(&[]), DesktopLaunchMode::Gui);

    // Finder `-psn_*` args -> Gui.
    assert_eq!(
        classify_desktop_launch(&["-psn_0_12345".to_owned()]),
        DesktopLaunchMode::Gui
    );
    assert_eq!(
        classify_desktop_launch(&["-psn_0_12345".to_owned(), "-psn_0_67890".to_owned()]),
        DesktopLaunchMode::Gui
    );

    // Every single required CLI subcommand and help/version flag classifies as HeadlessCli.
    for cmd in HEADLESS_CLI_FIRST_ARGS {
        assert_eq!(
            classify_desktop_launch(&[(*cmd).to_owned()]),
            DesktopLaunchMode::HeadlessCli,
            "first arg '{cmd}' must classify as HeadlessCli"
        );
    }

    // Critical embedded worker & launchd invocations.
    assert_eq!(
        classify_desktop_launch(&[
            "mcp-stdio".to_owned(),
            "--url".to_owned(),
            "http://127.0.0.1:7742/mcp".to_owned(),
            "--token".to_owned(),
            "tok_123".to_owned(),
        ]),
        DesktopLaunchMode::HeadlessCli
    );
    assert_eq!(
        classify_desktop_launch(&[
            "ui".to_owned(),
            "--port".to_owned(),
            "7742".to_owned(),
            "--hub-home".to_owned(),
            "/Users/dev/.swarm-runner".to_owned(),
        ]),
        DesktopLaunchMode::HeadlessCli
    );

    // Unknown macOS flags & case-mismatched tokens classify as Gui.
    for gui_first in [
        "-AppleLanguages",
        "-NSDocumentRevisionsDebugMode",
        "--unknown",
        "",
        "UI",
        "MCP-STDIO",
        "Help",
        "-v",
        "-H",
        "ui2",
    ] {
        assert_eq!(
            classify_desktop_launch(&[gui_first.to_owned()]),
            DesktopLaunchMode::Gui,
            "unknown/non-CLI first arg '{gui_first}' must classify as Gui"
        );
    }

    // Verify required derives: Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize.
    let mut set = HashSet::new();
    let g = DesktopLaunchMode::Gui;
    let h = DesktopLaunchMode::HeadlessCli;
    let g_copy: DesktopLaunchMode = g;
    assert_eq!(g, g_copy);
    assert_ne!(g, h);
    set.insert(g);
    set.insert(h);
    assert_eq!(set.len(), 2);
    assert_eq!(format!("{g:?}"), "Gui");
    assert_eq!(format!("{h:?}"), "HeadlessCli");

    for mode in [DesktopLaunchMode::Gui, DesktopLaunchMode::HeadlessCli] {
        let json = serde_json::to_string(&mode).expect("serialize DesktopLaunchMode");
        let parsed: DesktopLaunchMode =
            serde_json::from_str(&json).expect("deserialize DesktopLaunchMode");
        assert_eq!(parsed, mode);
    }
}

// =========================================================================
// INV-S2: Service Binary Candidate Validation (`validate_service_binary_candidate`)
// =========================================================================

const VALID_SERVICE_BINARIES: &[&str] = &[
    "swarm-runner",
    "swarm-runner.exe",
    "swarm-runner-desktop",
    "swarm-runner-desktop.exe",
];

fn arb_parent_dir_segment() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("Applications".to_owned()),
        Just("Swarm Runner.app".to_owned()),
        Just("Contents".to_owned()),
        Just("MacOS".to_owned()),
        Just("Users".to_owned()),
        Just(".cargo".to_owned()),
        Just("bin".to_owned()),
        Just("opt".to_owned()),
        Just("homebrew".to_owned()),
        "[A-Za-z0-9._ -]{1,16}".prop_filter("non-empty segment without slashes or dot-only", |s| {
            !s.trim().is_empty() && s != "." && s != ".." && !s.contains('/') && !s.contains('\\')
        }),
    ]
}

fn arb_parent_path() -> impl Strategy<Value = PathBuf> {
    (
        any::<bool>(),
        prop::collection::vec(arb_parent_dir_segment(), 0..=5),
    )
        .prop_map(|(is_abs, segments)| {
            let mut path = if is_abs {
                PathBuf::from("/")
            } else {
                PathBuf::new()
            };
            for seg in segments {
                path.push(seg);
            }
            path
        })
}

fn arb_valid_binary_name() -> impl Strategy<Value = String> {
    prop::sample::select(VALID_SERVICE_BINARIES).prop_map(ToOwned::to_owned)
}

fn arb_invalid_binary_name() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("sh".to_owned()),
        Just("echo".to_owned()),
        Just("foo-gui".to_owned()),
        Just("swarm-runner-gui".to_owned()),
        Just("swarm-runner.sh".to_owned()),
        Just("swarm-runner-desktop.sh".to_owned()),
        Just("swarm-runner.bak".to_owned()),
        Just("swarm-runner.app".to_owned()),
        Just("my-swarm-runner".to_owned()),
        Just("my-swarm-runner-desktop".to_owned()),
        Just("swarm-runner2".to_owned()),
        Just("SWARM-RUNNER".to_owned()),
        Just("swarm-runner-desktop.EXE".to_owned()),
        "[A-Za-z0-9._-]{1,28}".prop_filter("must not be a valid service binary name", |name| {
            !VALID_SERVICE_BINARIES.contains(&name.as_str())
                && name != "."
                && name != ".."
                && !name.contains('/')
                && !name.contains('\\')
        }),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_5002_0001),
        .. ProptestConfig::default()
    })]

    /// INV-S2a: `swarm-runner`, `swarm-runner-desktop`, and their `.exe` variants in any valid
    /// parent directory are accepted with exact `PathBuf` preservation.
    #[test]
    fn inv_s2_valid_service_binaries_accepted_proptest(
        parent in arb_parent_path(),
        bin_name in arb_valid_binary_name(),
    ) {
        let candidate = parent.join(&bin_name);
        prop_assert!(
            is_swarm_runner_cli_binary(&candidate),
            "expected valid service binary to be accepted: {}",
            candidate.display()
        );
        let validated = validate_service_binary_candidate(candidate.clone());
        prop_assert_eq!(validated, Ok(candidate));
    }

    /// INV-S2b: Unrelated executables, wrong extensions (including `swarm-runner.sh`), and
    /// non-matching names fail closed with `Err(_)`, and `is_swarm_runner_cli_binary(&p)` agrees
    /// strictly with `validate_service_binary_candidate(p).is_ok()`.
    #[test]
    fn inv_s2_unrelated_binaries_rejected_proptest(
        parent in arb_parent_path(),
        bad_name in arb_invalid_binary_name(),
    ) {
        let candidate = parent.join(&bad_name);
        let predicate = is_swarm_runner_cli_binary(&candidate);
        let validated = validate_service_binary_candidate(candidate.clone());

        prop_assert!(
            !predicate,
            "expected unrelated binary to be rejected: {}",
            candidate.display()
        );
        prop_assert_eq!(predicate, validated.is_ok());
        if let Err(msg) = validated {
            prop_assert!(!msg.trim().is_empty());
        }
    }
}

#[test]
fn inv_s2_service_binary_canonical_and_fail_closed_cases() {
    let accepted = [
        "/Applications/Swarm Runner.app/Contents/MacOS/swarm-runner-desktop",
        "/Users/dev/.cargo/bin/swarm-runner",
        "/opt/homebrew/bin/swarm-runner",
        "/usr/local/bin/swarm-runner-desktop",
        "C:/Program Files/Swarm Runner/swarm-runner-desktop.exe",
        "swarm-runner",
        "swarm-runner.exe",
        "swarm-runner-desktop",
        "swarm-runner-desktop.exe",
    ];

    for raw in accepted {
        let path = PathBuf::from(raw);
        assert!(
            is_swarm_runner_cli_binary(&path),
            "expected '{raw}' to be accepted by is_swarm_runner_cli_binary"
        );
        assert_eq!(
            validate_service_binary_candidate(path.clone()),
            Ok(path),
            "expected '{raw}' to preserve exact PathBuf"
        );
    }

    let rejected = [
        "/bin/sh",
        "/bin/echo",
        "foo-gui",
        "/usr/local/bin/foo-gui",
        "swarm-runner-gui",
        "/Applications/Swarm Runner.app/Contents/MacOS/swarm-runner-gui",
        "swarm-runner.sh",
        "/tmp/swarm-runner.sh",
        "swarm-runner-desktop.sh",
        "/Applications/Swarm Runner.app/Contents/MacOS/swarm-runner-desktop.sh",
        "my-swarm-runner",
        "/usr/bin/my-swarm-runner",
        "",
        "/",
        ".",
        "..",
        "/Applications/Swarm Runner.app/Contents/MacOS/",
        "/Users/dev/.cargo/bin/",
        "/tmp/swarm-runner/",
        "/tmp/swarm-runner-desktop/",
    ];

    for raw in rejected {
        let path = PathBuf::from(raw);
        let predicate = is_swarm_runner_cli_binary(&path);
        let validated = validate_service_binary_candidate(path.clone());
        assert!(
            !predicate,
            "expected '{raw}' to fail closed in is_swarm_runner_cli_binary"
        );
        assert_eq!(
            predicate,
            validated.is_ok(),
            "predicate/validator mismatch on '{raw}'"
        );
        let err_msg = validated.expect_err("rejected candidate must return Err");
        assert!(
            !err_msg.trim().is_empty(),
            "rejection error message for '{raw}' must be non-empty"
        );
    }
}

// =========================================================================
// INV-S3: macOS `.app` Bundle `Info.plist` Rendering & XML Escaping
// =========================================================================

const XML_DECL: &str = r#"<?xml version="1.0" encoding="UTF-8"?>"#;
const APPLE_PLIST_DTD: &str = r#"<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">"#;

#[derive(Debug, Clone, PartialEq, Eq)]
enum PlistValue {
    String { raw: String, unescaped: String },
    Bool(bool),
    Integer(String),
}

fn oracle_xml_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

fn validate_and_unescape_xml_text(raw: &str) -> Result<String, String> {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;

    while let Some(ch) = rest.chars().next() {
        match ch {
            '<' | '>' | '"' | '\'' => {
                return Err(format!(
                    "raw unescaped XML delimiter '{ch}' found inside <string> text: {raw:?}"
                ));
            }
            '&' => {
                if let Some(after) = rest.strip_prefix("&amp;") {
                    out.push('&');
                    rest = after;
                } else if let Some(after) = rest.strip_prefix("&lt;") {
                    out.push('<');
                    rest = after;
                } else if let Some(after) = rest.strip_prefix("&gt;") {
                    out.push('>');
                    rest = after;
                } else if let Some(after) = rest.strip_prefix("&quot;") {
                    out.push('"');
                    rest = after;
                } else if let Some(after) = rest.strip_prefix("&apos;") {
                    out.push('\'');
                    rest = after;
                } else {
                    return Err(format!(
                        "unescaped or unknown '&' entity inside <string> text: {raw:?}"
                    ));
                }
            }
            other => {
                out.push(other);
                rest = &rest[other.len_utf8()..];
            }
        }
    }

    Ok(out)
}

fn parse_and_verify_plist(xml: &str) -> Result<BTreeMap<String, PlistValue>, String> {
    let rest = xml
        .trim()
        .strip_prefix(XML_DECL)
        .ok_or_else(|| "missing XML 1.0 UTF-8 declaration header".to_owned())?
        .trim_start();
    let rest = rest
        .strip_prefix(APPLE_PLIST_DTD)
        .ok_or_else(|| "missing Apple PropertyList-1.0 DTD".to_owned())?
        .trim_start();
    let rest = rest
        .strip_prefix(r#"<plist version="1.0">"#)
        .ok_or_else(|| "missing <plist version=\"1.0\"> root tag".to_owned())?
        .trim_start();
    let rest = rest
        .strip_suffix("</plist>")
        .ok_or_else(|| "missing closing </plist> tag".to_owned())?
        .trim_end();
    let rest = rest
        .strip_prefix("<dict>")
        .ok_or_else(|| "missing root <dict> tag".to_owned())?
        .strip_suffix("</dict>")
        .ok_or_else(|| "missing closing </dict> tag".to_owned())?
        .trim();

    let mut entries = BTreeMap::new();
    let mut cursor = rest;

    while !cursor.is_empty() {
        let after_key_open = cursor
            .strip_prefix("<key>")
            .ok_or_else(|| format!("expected <key> at: {cursor:?}"))?;
        let key_end = after_key_open
            .find("</key>")
            .ok_or_else(|| "unclosed <key> element".to_owned())?;
        let key = &after_key_open[..key_end];
        if key.is_empty() || key.contains('<') || key.contains('>') {
            return Err(format!("invalid plist key: {key:?}"));
        }
        cursor = after_key_open[key_end + "</key>".len()..].trim_start();

        let value = if let Some(after_str_open) = cursor.strip_prefix("<string>") {
            let str_end = after_str_open
                .find("</string>")
                .ok_or_else(|| format!("unclosed <string> for key '{key}'"))?;
            let raw = &after_str_open[..str_end];
            let unescaped = validate_and_unescape_xml_text(raw)?;
            cursor = after_str_open[str_end + "</string>".len()..].trim_start();
            PlistValue::String {
                raw: raw.to_owned(),
                unescaped,
            }
        } else if let Some(after_true) = cursor.strip_prefix("<true/>") {
            cursor = after_true.trim_start();
            PlistValue::Bool(true)
        } else if let Some(after_false) = cursor.strip_prefix("<false/>") {
            cursor = after_false.trim_start();
            PlistValue::Bool(false)
        } else if let Some(after_int_open) = cursor.strip_prefix("<integer>") {
            let int_end = after_int_open
                .find("</integer>")
                .ok_or_else(|| format!("unclosed <integer> for key '{key}'"))?;
            let raw = &after_int_open[..int_end];
            cursor = after_int_open[int_end + "</integer>".len()..].trim_start();
            PlistValue::Integer(raw.to_owned())
        } else {
            return Err(format!(
                "unsupported or malformed plist value for key '{key}' at: {cursor:?}"
            ));
        };

        if entries.insert(key.to_owned(), value).is_some() {
            return Err(format!("duplicate plist key '{key}'"));
        }
    }

    Ok(entries)
}

fn assert_plist_matches_config(xml: &str, cfg: &MacOsBundleConfig) -> Result<(), String> {
    let entries = parse_and_verify_plist(xml)?;

    let expected_strings: [(&str, &str); 8] = [
        ("CFBundleName", &cfg.bundle_name),
        ("CFBundleDisplayName", &cfg.display_name),
        ("CFBundleIdentifier", &cfg.identifier),
        ("CFBundleExecutable", &cfg.executable),
        ("CFBundleIconFile", &cfg.icon_file),
        ("CFBundlePackageType", "APPL"),
        ("CFBundleShortVersionString", &cfg.short_version),
        ("LSMinimumSystemVersion", &cfg.min_system_version),
    ];

    for (key, expected_plain) in expected_strings {
        let Some(PlistValue::String { raw, unescaped }) = entries.get(key) else {
            return Err(format!(
                "plist missing required <string> key '{key}' (got {:?})",
                entries.get(key)
            ));
        };
        let expected_escaped = oracle_xml_escape(expected_plain);
        if raw != &expected_escaped {
            return Err(format!(
                "key '{key}' escaped text mismatch: got {raw:?}, expected {expected_escaped:?}"
            ));
        }
        if unescaped != expected_plain {
            return Err(format!(
                "key '{key}' round-trip mismatch: got {unescaped:?}, expected {expected_plain:?}"
            ));
        }
    }

    if entries.get("NSHighResolutionCapable") != Some(&PlistValue::Bool(true)) {
        return Err(format!(
            "NSHighResolutionCapable must be <true/> (got {:?})",
            entries.get("NSHighResolutionCapable")
        ));
    }

    Ok(())
}

fn arb_xml_tricky_string() -> impl Strategy<Value = String> {
    let atom = prop_oneof![
        3 => "[A-Za-z0-9._ -]{1,8}",
        1 => Just("&".to_owned()),
        1 => Just("<".to_owned()),
        1 => Just(">".to_owned()),
        1 => Just("\"".to_owned()),
        1 => Just("'".to_owned()),
        1 => Just("&amp;".to_owned()),
        1 => Just("</string>".to_owned()),
        1 => Just("<key>Evil</key>".to_owned()),
    ];
    prop::collection::vec(atom, 1..=5).prop_map(|parts| parts.concat())
}

fn arb_bundle_config() -> impl Strategy<Value = MacOsBundleConfig> {
    (
        arb_xml_tricky_string(),
        arb_xml_tricky_string(),
        arb_xml_tricky_string(),
        arb_xml_tricky_string(),
        arb_xml_tricky_string(),
        arb_xml_tricky_string(),
        arb_xml_tricky_string(),
    )
        .prop_map(
            |(
                bundle_name,
                display_name,
                identifier,
                executable,
                icon_file,
                short_version,
                min_system_version,
            )| MacOsBundleConfig {
                bundle_name,
                display_name,
                identifier,
                executable,
                icon_file,
                short_version,
                min_system_version,
            },
        )
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_5003_0001),
        .. ProptestConfig::default()
    })]

    /// INV-S3a: `MacOsBundleConfig::swarm_runner_default(version)` sets exact canonical macOS
    /// bundle defaults and renders a valid Info.plist preserving `version`.
    #[test]
    fn inv_s3_default_bundle_config_proptest(version in arb_xml_tricky_string()) {
        let cfg = MacOsBundleConfig::swarm_runner_default(&version);
        prop_assert_eq!(&cfg.bundle_name, "Swarm Runner");
        prop_assert_eq!(&cfg.display_name, "Swarm Runner");
        prop_assert_eq!(&cfg.identifier, "com.swarmrunner.desktop");
        prop_assert_eq!(&cfg.executable, "swarm-runner-desktop");
        prop_assert_eq!(&cfg.icon_file, "icon.icns");
        prop_assert_eq!(&cfg.short_version, &version);
        prop_assert_eq!(&cfg.min_system_version, "11.0");

        let plist = render_macos_info_plist(&cfg);
        if let Err(err) = assert_plist_matches_config(&plist, &cfg) {
            prop_assert!(false, "default plist failed INV-S3 verification: {err}\n{plist}");
        }
    }

    /// INV-S3b: `render_macos_info_plist` emits valid XML 1.0 plist structure, includes all
    /// required keys, and escapes `&`, `<`, `>`, `"`, `'` across arbitrary field contents so no
    /// raw unescaped XML delimiters or tag breakouts ever occur inside `<string>...</string>`.
    #[test]
    fn inv_s3_render_macos_info_plist_escaping_and_structure_proptest(cfg in arb_bundle_config()) {
        let plist = render_macos_info_plist(&cfg);
        if let Err(err) = assert_plist_matches_config(&plist, &cfg) {
            prop_assert!(false, "rendered plist failed INV-S3 verification: {err}\n{plist}");
        }
    }
}

#[test]
fn inv_s3_macos_info_plist_boundary_and_injection_cases() {
    let default_cfg = MacOsBundleConfig::swarm_runner_default("0.1.0");
    assert_eq!(default_cfg.bundle_name, "Swarm Runner");
    assert_eq!(default_cfg.display_name, "Swarm Runner");
    assert_eq!(default_cfg.identifier, "com.swarmrunner.desktop");
    assert_eq!(default_cfg.executable, "swarm-runner-desktop");
    assert_eq!(default_cfg.icon_file, "icon.icns");
    assert_eq!(default_cfg.short_version, "0.1.0");
    assert_eq!(default_cfg.min_system_version, "11.0");

    let default_plist = render_macos_info_plist(&default_cfg);
    assert_plist_matches_config(&default_plist, &default_cfg)
        .expect("default Swarm Runner Info.plist must satisfy INV-S3");

    // Adversarial XML special-character and tag-breakout payloads in every string field.
    let hostile_cfg = MacOsBundleConfig {
        bundle_name: r#"Swarm & <Runner> "App" '1'"#.to_owned(),
        display_name: "</string><key>Injected</key><string>pwned".to_owned(),
        identifier: "com.swarm&runner.<desktop>".to_owned(),
        executable: r#"swarm-runner-'desktop'-"bin""#.to_owned(),
        icon_file: "icon&amp;<1>.icns".to_owned(),
        short_version: "0.1.0-alpha+a&b<c>\"d\"'e'".to_owned(),
        min_system_version: "11.0 & >10.15".to_owned(),
    };
    let hostile_plist = render_macos_info_plist(&hostile_cfg);
    assert_plist_matches_config(&hostile_plist, &hostile_cfg)
        .expect("hostile XML characters must be fully escaped without tag breakout");
    assert!(
        !hostile_plist.contains("<key>Injected</key>"),
        "XML tag injection must never escape <string> boundary"
    );
}
