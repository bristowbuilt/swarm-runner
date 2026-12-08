//! PDD Layer 1 executable proof suite for First-Class Windows Desktop UI, Native CLI Discovery,
//! and Windows CI (`windows-support`).
//!
//! Proof Tier: `Stateful`
//!
//! Invariants encoded:
//! - `INV-W1`: `augment_path_for_platform` preserves the exact Unix `:` contract when
//!   `is_windows == false`, and on Windows (`is_windows == true`) splits/joins on `;`, preserves
//!   `C:\...` drive-letter paths, strips Windows transient temp directories without harming
//!   prefix-boundary lookalikes, deduplicates case-insensitively, appends `<home>\.bun\bin`,
//!   `<home>\.cargo\bin`, and `<home>\.local\bin`, and is idempotent.
//! - `INV-W2`: `windows_executable_candidates` expands bare CLI names using `PATHEXT` (defaulting
//!   to `.EXE`, `.CMD`, `.BAT`, `.COM`), preserves pre-suffixed names case-insensitively without
//!   double-appending, deduplicates and orders custom `PATHEXT`, and handles empty input cleanly.
//! - `INV-W3`: `expand_home_tilde` expands `~`, `~/...`, and `~\...` cleanly against Unix and
//!   Windows home directories without double separators, leaves absolute Windows (`C:\...`,
//!   `\\server\...`), Unix (`/path`), other-user (`~bob/...`), and relative paths intact, and is
//!   idempotent.
//! - `INV-W4`: Repeated atomic overwrites and deletes against `<hub_home>/secrets.json` maintain
//!   exact state-machine parity with a reference map, valid JSON on disk, zero orphaned
//!   `.tmp`/`.bak` files, masked summaries, and `0o600` permissions on Unix.
//! - `INV-W5`: `HUB_HTML` satisfies `INV-A7` (zero external URLs/`@import`/`cdn.`/external tags),
//!   every inline `<script>` passes `node --check`, and every partial under `ui/hub/**` fits
//!   within the `<= 500` line budget.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::similar_names,
    reason = "PDD proof suite assertions use expect/unwrap/panic for explicit counterexample diagnostics"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use tempfile::TempDir;

use swarm_runner::adapters::hub_web::HUB_HTML;
use swarm_runner::adapters::secrets::{
    delete_secret, list_secret_summaries, load_secret_env_map, secrets_vault_path, set_secret,
};
use swarm_runner::core::providers::windows_executable_candidates;
use swarm_runner::core::service::{
    augment_daemon_path, augment_path_for_platform, expand_home_tilde,
};

const INV_A7_FORBIDDEN: &[&str] = &[
    "http://",
    "https://",
    "@import",
    "cdn.",
    "<link rel=\"stylesheet\"",
    "<script src=",
];

const DEFAULT_WINDOWS_PATHEXT: [&str; 4] = [".exe", ".cmd", ".bat", ".com"];
const MAX_UI_HUB_LINES: usize = 500;

fn is_expected_windows_transient(entry: &str) -> bool {
    let norm = entry.trim().replace('/', "\\").to_ascii_lowercase();
    let matches_dir = |needle: &str| {
        norm.ends_with(needle)
            || norm.contains(&format!("{needle}\\"))
            || norm == needle.trim_start_matches('\\')
    };
    norm.contains(".t3\\userdata")
        || matches_dir("\\appdata\\local\\temp")
        || matches_dir("\\windows\\temp")
}

fn normalize_home(home: &str) -> &str {
    home.trim().trim_end_matches(['\\', '/'])
}

fn extract_inline_script_blocks(html: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let lower = html.to_ascii_lowercase();
    let mut cursor = 0usize;
    while let Some(rel_start) = lower[cursor..].find("<script") {
        let tag_start = cursor + rel_start;
        let Some(rel_open_end) = html[tag_start..].find('>') else {
            break;
        };
        let body_start = tag_start + rel_open_end + 1;
        let Some(rel_close) = lower[body_start..].find("</script>") else {
            break;
        };
        blocks.push(html[body_start..body_start + rel_close].to_owned());
        cursor = body_start + rel_close + "</script>".len();
    }
    blocks
}

fn collect_files_recursively(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return out;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        if path.is_dir() {
            out.extend(collect_files_recursively(&path));
        } else if path.is_file() {
            out.push(path);
        }
    }
    out
}

// =========================================================================
// INV-W1: `augment_path_for_platform` (Windows `;` vs Unix `:` contract)
// =========================================================================

#[test]
fn inv_w1_augment_path_windows_concrete_contract() {
    let home = r"C:\Users\alice\";
    let raw = [
        r"C:\Program Files\Git\cmd",
        r"C:\Users\alice\AppData\Local\Temp",
        r"c:\users\alice\appdata\local\temp\sandbox-1",
        r"C:\Windows\Temp\runner",
        r"C:\Users\alice\.t3\userdata\shims",
        r"C:\Users\alice\AppData\Roaming\npm",
        r"c:\program files\git\cmd",
        r"C:\Templates\bin",
        r"C:\Users\alice\AppData\Local\TemporaryProjects\bin",
        r"c:\users\alice\.cargo\bin",
        "",
        "   ",
    ]
    .join(";");

    let out = augment_path_for_platform(&raw, home, true);
    let parts: Vec<&str> = out.split(';').collect();

    assert!(
        !parts.is_empty() && parts.iter().all(|p| !p.is_empty() && p.trim() == *p),
        "INV-W1 violated: output must contain only trimmed non-empty `;` segments: {out:?}"
    );
    assert!(
        !parts.iter().any(|p| p.len() == 1),
        "INV-W1 violated: drive letter was split on `:`: {parts:?}"
    );

    // Case-insensitive uniqueness.
    let lowered: BTreeSet<String> = parts.iter().map(|p| p.to_ascii_lowercase()).collect();
    assert_eq!(
        lowered.len(),
        parts.len(),
        "INV-W1 violated: duplicate case-variant entries in {parts:?}"
    );

    // First-seen durable order & casing preserved, including prefix-boundary lookalikes.
    assert_eq!(parts[0], r"C:\Program Files\Git\cmd");
    assert_eq!(parts[1], r"C:\Users\alice\AppData\Roaming\npm");
    assert_eq!(parts[2], r"C:\Templates\bin");
    assert_eq!(
        parts[3],
        r"C:\Users\alice\AppData\Local\TemporaryProjects\bin"
    );
    assert_eq!(parts[4], r"c:\users\alice\.cargo\bin");

    // Zero transient directories survive.
    for part in &parts {
        assert!(
            !is_expected_windows_transient(part),
            "INV-W1 violated: transient Windows dir '{part}' leaked into {out:?}"
        );
    }

    // Required Windows user tool dirs present once each, with no double backslash.
    for required in [
        r"C:\Users\alice\.bun\bin",
        r"C:\Users\alice\.cargo\bin",
        r"C:\Users\alice\.local\bin",
    ] {
        let hits: Vec<&&str> = parts
            .iter()
            .filter(|p| p.eq_ignore_ascii_case(required))
            .collect();
        assert_eq!(
            hits.len(),
            1,
            "INV-W1 violated: expected '{required}' once (case-insensitively) in {parts:?}"
        );
        assert!(
            !hits[0].contains(r"\\"),
            "INV-W1 violated: double backslash in appended dir '{}'",
            hits[0]
        );
    }

    // No Unix-only system paths injected on Windows.
    for unix_dir in ["/opt/homebrew/bin", "/usr/bin", "/bin"] {
        assert!(
            !parts.iter().any(|p| p.eq_ignore_ascii_case(unix_dir)),
            "INV-W1 violated: Unix dir '{unix_dir}' must not be appended on Windows: {parts:?}"
        );
    }

    // Idempotent and empty-home safe.
    assert_eq!(augment_path_for_platform(&out, home, true), out);
    let no_home = augment_path_for_platform(r"C:\Tools\bin;c:\tools\bin", "", true);
    assert_eq!(no_home, r"C:\Tools\bin");
}

#[derive(Debug, Clone)]
enum WinPathPiece {
    Durable(char, String),
    DurableUpperDup(char, String),
    Lookalike(String),
    TempLocal(Option<String>),
    TempWindows(Option<String>),
    T3Userdata(String),
    CargoLower,
    Empty,
}

fn arb_win_piece() -> impl Strategy<Value = WinPathPiece> {
    let seg = "[a-z][a-z0-9_-]{0,8}";
    let drive = prop_oneof![Just('C'), Just('D'), Just('E')];
    prop_oneof![
        (drive.clone(), seg).prop_map(|(d, s)| WinPathPiece::Durable(d, s)),
        (drive, seg).prop_map(|(d, s)| WinPathPiece::DurableUpperDup(d, s)),
        seg.prop_map(WinPathPiece::Lookalike),
        prop::option::of(seg).prop_map(WinPathPiece::TempLocal),
        prop::option::of(seg).prop_map(WinPathPiece::TempWindows),
        seg.prop_map(WinPathPiece::T3Userdata),
        Just(WinPathPiece::CargoLower),
        Just(WinPathPiece::Empty),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        rng_seed: RngSeed::Fixed(0x5EED_0001_0001),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn inv_w1_windows_and_unix_path_augmentation_laws(
        user in "[a-z][a-z0-9]{1,8}",
        trailing_sep in any::<bool>(),
        pieces in prop::collection::vec(arb_win_piece(), 0..16),
    ) {
        let base_home = format!(r"C:\Users\{user}");
        let home_arg = if trailing_sep {
            format!(r"{base_home}\")
        } else {
            base_home.clone()
        };

        let mut raw_entries = Vec::new();
        let mut expected_durable_order: Vec<String> = Vec::new();
        let mut seen_lower = BTreeSet::new();

        for piece in pieces {
            let entry = match piece {
                WinPathPiece::Durable(d, s) => format!(r"{d}:\Tools\{s}\bin"),
                WinPathPiece::DurableUpperDup(d, s) => {
                    let first = format!(r"{d}:\Tools\{s}\bin");
                    raw_entries.push(first.clone());
                    if seen_lower.insert(first.to_ascii_lowercase()) {
                        expected_durable_order.push(first);
                    }
                    format!(r"{}:\tools\{}\BIN", d.to_ascii_lowercase(), s.to_ascii_uppercase())
                }
                WinPathPiece::Lookalike(s) => format!(r"C:\Temp{s}\bin"),
                WinPathPiece::TempLocal(None) => format!(r"{base_home}\AppData\Local\Temp"),
                WinPathPiece::TempLocal(Some(s)) => format!(r"{base_home}\AppData\Local\Temp\{s}"),
                WinPathPiece::TempWindows(None) => r"C:\Windows\Temp".to_owned(),
                WinPathPiece::TempWindows(Some(s)) => format!(r"C:\Windows\Temp\{s}"),
                WinPathPiece::T3Userdata(s) => format!(r"{base_home}\.t3\userdata\{s}"),
                WinPathPiece::CargoLower => format!(r"c:\users\{user}\.cargo\bin"),
                WinPathPiece::Empty => String::new(),
            };
            if !entry.is_empty() && !is_expected_windows_transient(&entry)
                && seen_lower.insert(entry.to_ascii_lowercase())
            {
                expected_durable_order.push(entry.clone());
            }
            raw_entries.push(entry);
        }

        let current_path = raw_entries.join(";");
        let out = augment_path_for_platform(&current_path, &home_arg, true);
        let parts: Vec<&str> = out.split(';').collect();

        prop_assert!(parts.iter().all(|p| !p.is_empty() && p.trim() == *p));
        let unique_lower: BTreeSet<String> = parts.iter().map(|p| p.to_ascii_lowercase()).collect();
        prop_assert_eq!(unique_lower.len(), parts.len());
        prop_assert!(parts.iter().all(|p| !is_expected_windows_transient(p)));

        // Durable input entries survive in exact first-seen order at the front.
        prop_assert!(parts.len() >= expected_durable_order.len());
        for (idx, durable) in expected_durable_order.iter().enumerate() {
            prop_assert_eq!(parts[idx], durable.as_str());
        }

        // Standard Windows user tool dirs present exactly once each.
        for suffix in [r".bun\bin", r".cargo\bin", r".local\bin"] {
            let expected = format!(r"{base_home}\{suffix}");
            let count = parts.iter().filter(|p| p.eq_ignore_ascii_case(&expected)).count();
            prop_assert_eq!(count, 1, "missing or duplicated {} in {:?}", expected, parts);
        }

        // Idempotency.
        prop_assert_eq!(augment_path_for_platform(&out, &home_arg, true), out);

        // Unix parity contract (`is_windows == false`).
        let unix_home = format!("/Users/{user}");
        let unix_path = format!("/tmp/ephemeral:/custom/{user}/bin:/usr/bin:/custom/{user}/bin");
        prop_assert_eq!(
            augment_path_for_platform(&unix_path, &unix_home, false),
            augment_daemon_path(&unix_path, &unix_home)
        );
    }
}

// =========================================================================
// INV-W2: `windows_executable_candidates` (`PATHEXT` expansion & dedup)
// =========================================================================

#[test]
fn inv_w2_windows_executable_candidates_concrete_cases() {
    // Empty / whitespace input.
    assert_eq!(
        windows_executable_candidates("", None),
        Vec::<String>::new()
    );
    assert_eq!(
        windows_executable_candidates("   \t ", Some(".EXE;.CMD")),
        Vec::<String>::new()
    );

    // Standard bare CLIs with default PATHEXT (None / empty / blank).
    for cli in [
        "git", "claude", "codex", "pi", "opencode", "omp", "gh", "node",
    ] {
        for pathext in [None, Some(""), Some(" ; ; ")] {
            let cands = windows_executable_candidates(cli, pathext);
            let lowered: Vec<String> = cands.iter().map(|c| c.to_ascii_lowercase()).collect();
            let expected: Vec<String> = DEFAULT_WINDOWS_PATHEXT
                .iter()
                .map(|ext| format!("{cli}{ext}"))
                .collect();
            assert_eq!(
                lowered, expected,
                "INV-W2 violated for bare cli '{cli}' with pathext={pathext:?}: got {cands:?}"
            );
        }
    }

    // Names with non-executable dots still expand.
    let py = windows_executable_candidates("python3.12", None);
    let py_lower: Vec<String> = py.iter().map(|c| c.to_ascii_lowercase()).collect();
    assert_eq!(
        py_lower,
        vec![
            "python3.12.exe",
            "python3.12.cmd",
            "python3.12.bat",
            "python3.12.com"
        ]
    );

    // Pre-suffixed names preserved verbatim without double-appending (any case).
    for existing in [
        "claude.exe",
        "CLAUDE.EXE",
        "codex.cmd",
        "codex.CMD",
        "pi.Bat",
        "tool.CoM",
        "my.cli.exe",
    ] {
        assert_eq!(
            windows_executable_candidates(existing, None),
            vec![existing.to_owned()],
            "INV-W2 violated: pre-suffixed '{existing}' must not be double-appended"
        );
    }

    // Custom PATHEXT ordering, trimming, case-insensitive dedup, and pre-suffixed custom ext.
    let custom = windows_executable_candidates("codex", Some(" .CMD ; .EXE ; .cmd ; ; .PS1 "));
    let custom_lower: Vec<String> = custom.iter().map(|c| c.to_ascii_lowercase()).collect();
    assert_eq!(custom_lower, vec!["codex.cmd", "codex.exe", "codex.ps1"]);
    assert_eq!(
        windows_executable_candidates("script.PS1", Some(".EXE;.ps1;.CMD")),
        vec!["script.PS1".to_owned()]
    );
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        rng_seed: RngSeed::Fixed(0x5EED_0002_0001),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn inv_w2_windows_executable_candidates_proptest_laws(
        stem in "[a-zA-Z][a-zA-Z0-9_-]{0,12}",
        exts in prop::collection::vec(
            prop_oneof![
                Just(".EXE"),
                Just(".exe"),
                Just(".CMD"),
                Just(".cmd"),
                Just(".BAT"),
                Just(".bat"),
                Just(".COM"),
                Just(".PS1"),
                Just(".ps1"),
                Just(".MSI"),
            ],
            1..7,
        ),
        pick_idx in 0usize..10,
    ) {
        let mut expected_exts = Vec::new();
        let mut seen = BTreeSet::new();
        for ext in &exts {
            let low = ext.to_ascii_lowercase();
            if seen.insert(low.clone()) {
                expected_exts.push(low);
            }
        }
        let pathext_str = exts.join(";");

        // Bare stem expands in exact deduplicated PATHEXT order with zero case duplicates.
        let cands = windows_executable_candidates(&stem, Some(&pathext_str));
        prop_assert_eq!(cands.len(), expected_exts.len());
        let unique: BTreeSet<String> = cands.iter().map(|c| c.to_ascii_lowercase()).collect();
        prop_assert_eq!(unique.len(), cands.len());
        for (cand, exp_ext) in cands.iter().zip(&expected_exts) {
            prop_assert!(cand.starts_with(&stem));
            prop_assert_eq!(cand.to_ascii_lowercase(), format!("{}{}", stem.to_ascii_lowercase(), exp_ext));
        }

        // Pre-suffixed stem with any extension from PATHEXT (in upper or lower case) never double-appends.
        let chosen_ext = &expected_exts[pick_idx % expected_exts.len()];
        let suffixed_lower = format!("{stem}{chosen_ext}");
        let suffixed_upper = format!("{stem}{}", chosen_ext.to_ascii_uppercase());
        prop_assert_eq!(
            windows_executable_candidates(&suffixed_lower, Some(&pathext_str)),
            vec![suffixed_lower]
        );
        prop_assert_eq!(
            windows_executable_candidates(&suffixed_upper, Some(&pathext_str)),
            vec![suffixed_upper]
        );
    }
}

// =========================================================================
// INV-W3: `expand_home_tilde` (Unix `~/...`, Windows `~\...`, absolute paths)
// =========================================================================

#[test]
fn inv_w3_expand_home_tilde_concrete_cases() {
    // Unix home.
    assert_eq!(expand_home_tilde("~", "/Users/alice"), "/Users/alice");
    assert_eq!(expand_home_tilde("~/", "/Users/alice/"), "/Users/alice");
    assert_eq!(
        expand_home_tilde("~/projects/app", "/Users/alice"),
        "/Users/alice/projects/app"
    );
    assert_eq!(
        expand_home_tilde("  ~/projects/app  ", "/Users/alice/"),
        "/Users/alice/projects/app"
    );

    // Windows home with both `~\...` and `~/...`.
    assert_eq!(expand_home_tilde("~", r"C:\Users\alice"), r"C:\Users\alice");
    assert_eq!(
        expand_home_tilde(r"~\", r"C:\Users\alice\"),
        r"C:\Users\alice"
    );
    assert_eq!(
        expand_home_tilde(r"~\projects\app", r"C:\Users\alice"),
        r"C:\Users\alice\projects\app"
    );
    assert_eq!(
        expand_home_tilde(r"~\projects\app", r"C:\Users\alice\"),
        r"C:\Users\alice\projects\app"
    );
    let win_forward = expand_home_tilde("~/projects/app", r"C:\Users\alice\");
    assert!(
        !win_forward.starts_with('~')
            && !win_forward.contains(r"\\")
            && !win_forward.contains("//"),
        "INV-W3 violated: unexpected expansion '{win_forward}'"
    );
    assert_eq!(
        win_forward.replace('/', "\\"),
        r"C:\Users\alice\projects\app"
    );

    // Absolute Windows, UNC, Unix, other-user tilde, relative, and empty-home cases stay intact.
    for untouched in [
        r"C:\Users\alice\repo",
        r"D:\work\my-app",
        "c:/Users/alice/repo",
        r"\\server\share\repo",
        r"\\fileserver\team\proj",
        "/Users/alice/repo",
        "/opt/work/app",
        "~bob/repo",
        r"~bob\repo",
        "~other",
        "./relative/repo",
        "foo/~/bar",
    ] {
        assert_eq!(
            expand_home_tilde(untouched, r"C:\Users\alice"),
            untouched,
            "INV-W3 violated: path '{untouched}' must remain intact"
        );
        assert_eq!(
            expand_home_tilde(untouched, "/Users/alice"),
            untouched,
            "INV-W3 violated: path '{untouched}' must remain intact"
        );
    }

    // Empty home never strips tilde into a root/relative path.
    assert_eq!(expand_home_tilde(" ~/repo ", ""), "~/repo");
    assert_eq!(expand_home_tilde(r"~\repo", "   "), r"~\repo");
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        rng_seed: RngSeed::Fixed(0x5EED_0003_0001),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn inv_w3_expand_home_tilde_proptest_laws(
        user in "[a-z][a-z0-9]{1,8}",
        a in "[a-zA-Z0-9_-]{1,10}",
        b in "[a-zA-Z0-9_-]{1,10}",
        trailing in any::<bool>(),
    ) {
        let win_home = if trailing {
            format!(r"C:\Users\{user}\")
        } else {
            format!(r"C:\Users\{user}")
        };
        let unix_home = if trailing {
            format!("/Users/{user}/")
        } else {
            format!("/Users/{user}")
        };
        let win_norm = normalize_home(&win_home);
        let unix_norm = normalize_home(&unix_home);

        // Windows `~\a\b` and `~/a/b` expand cleanly and are idempotent.
        let w_back = expand_home_tilde(&format!(r"~\{a}\{b}"), &win_home);
        let expected_w_back = format!(r"{win_norm}\{a}\{b}");
        prop_assert_eq!(w_back.as_str(), expected_w_back.as_str());
        prop_assert_eq!(expand_home_tilde(&w_back, &win_home), w_back);

        let w_fwd = expand_home_tilde(&format!("~/{a}/{b}"), &win_home);
        prop_assert!(!w_fwd.starts_with('~') && !w_fwd.contains(r"\\") && !w_fwd.contains("//"));
        prop_assert_eq!(w_fwd.replace('/', "\\"), expected_w_back);
        prop_assert_eq!(expand_home_tilde(&w_fwd, &win_home), w_fwd);

        // Unix `~/a/b` and `~\a\b` expand cleanly and are idempotent.
        let u_fwd = expand_home_tilde(&format!("~/{a}/{b}"), &unix_home);
        let expected_u_fwd = format!("{unix_norm}/{a}/{b}");
        prop_assert_eq!(u_fwd.as_str(), expected_u_fwd.as_str());
        prop_assert_eq!(expand_home_tilde(&u_fwd, &unix_home), u_fwd);

        let u_back = expand_home_tilde(&format!(r"~\{a}\{b}"), &unix_home);
        prop_assert!(!u_back.starts_with('~') && !u_back.contains(r"\\") && !u_back.contains("//"));
        prop_assert_eq!(u_back.replace('\\', "/"), expected_u_fwd);
        prop_assert_eq!(expand_home_tilde(&u_back, &unix_home), u_back);

        // Absolute Windows drive, UNC, Unix, and other-user paths remain completely unchanged.
        for untouched in [
            format!(r"D:\{a}\{b}"),
            format!(r"\\{a}\{b}\repo"),
            format!("/{a}/{b}"),
            format!("~{a}/{b}"),
        ] {
            prop_assert_eq!(expand_home_tilde(&untouched, &win_home), untouched.clone());
            prop_assert_eq!(expand_home_tilde(&untouched, &unix_home), untouched);
        }
    }
}

// =========================================================================
// INV-W4: Repeated Atomic Overwrite of `secrets.json` (Windows-Safe Replace)
// =========================================================================

fn assert_vault_dir_clean(hub_home: &Path, expected: &BTreeMap<String, String>) {
    let vault_path = secrets_vault_path(hub_home);
    assert!(
        vault_path.is_file(),
        "INV-W4 violated: secrets.json missing at {}",
        vault_path.display()
    );

    let raw = fs::read_to_string(&vault_path).expect("read secrets.json");
    let parsed: serde_json::Value =
        serde_json::from_str(&raw).expect("secrets.json must always remain valid JSON");
    assert!(parsed.is_object(), "secrets.json root must be JSON object");

    // Zero leftover temporary or backup files in hub_home.
    let entries: Vec<String> = fs::read_dir(hub_home)
        .expect("read hub_home")
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    assert_eq!(
        entries,
        vec!["secrets.json".to_owned()],
        "INV-W4 violated: orphaned temp/backup files left in hub_home: {entries:?}"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&vault_path)
            .expect("vault metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode, 0o600,
            "INV-W4 violated: secrets.json mode drifted to {mode:#o}"
        );
    }

    let loaded = load_secret_env_map(hub_home);
    assert_eq!(&loaded, expected, "INV-W4 violated: vault map mismatch");

    let summaries = list_secret_summaries(hub_home).expect("list summaries");
    let debug_dump = format!("{summaries:?}");
    for val in expected.values() {
        assert!(
            !debug_dump.contains(val),
            "INV-W4 violated: raw secret value leaked in summary debug output"
        );
    }
}

#[test]
fn inv_w4_secrets_repeated_atomic_overwrite_concrete() {
    let tmp = TempDir::new().expect("tempdir");
    let hub_home = tmp.path().join("hub-home");
    let mut model = BTreeMap::new();

    for i in 0..10u32 {
        let val = format!("sk-ant-overwrite-test-token-value-{i:02}");
        set_secret(&hub_home, "ANTHROPIC_API_KEY", &val).expect("overwrite ANTHROPIC_API_KEY");
        model.insert("ANTHROPIC_API_KEY".to_owned(), val);
        assert_vault_dir_clean(&hub_home, &model);
    }

    set_secret(&hub_home, "OPENAI_API_KEY", "sk-openai-first-value-9999")
        .expect("set OPENAI_API_KEY");
    model.insert(
        "OPENAI_API_KEY".to_owned(),
        "sk-openai-first-value-9999".to_owned(),
    );
    assert_vault_dir_clean(&hub_home, &model);

    delete_secret(&hub_home, "ANTHROPIC_API_KEY").expect("delete ANTHROPIC_API_KEY");
    model.remove("ANTHROPIC_API_KEY");
    assert_vault_dir_clean(&hub_home, &model);

    set_secret(&hub_home, "OPENAI_API_KEY", "sk-openai-second-value-8888")
        .expect("overwrite OPENAI_API_KEY after delete");
    model.insert(
        "OPENAI_API_KEY".to_owned(),
        "sk-openai-second-value-8888".to_owned(),
    );
    assert_vault_dir_clean(&hub_home, &model);
}

#[derive(Debug, Clone)]
enum VaultOp {
    Set(usize, String),
    Delete(usize),
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 32,
        rng_seed: RngSeed::Fixed(0x5EED_0004_0001),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn inv_w4_secrets_stateful_overwrite_proptest(
        ops in prop::collection::vec(
            prop_oneof![
                3 => (0usize..4, "[a-zA-Z0-9_-]{12,28}").prop_map(|(k, v)| VaultOp::Set(k, format!("tok_{v}"))),
                1 => (0usize..4).prop_map(VaultOp::Delete),
            ],
            3..15,
        ),
    ) {
        const KEYS: [&str; 4] = [
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "GEMINI_API_KEY",
            "CUSTOM_WIN_TOKEN",
        ];

        let tmp = TempDir::new().expect("tempdir");
        let hub_home = tmp.path().join("vault");
        let mut model = BTreeMap::new();
        let mut created = false;

        for op in ops {
            match op {
                VaultOp::Set(idx, val) => {
                    let key = KEYS[idx % KEYS.len()];
                    set_secret(&hub_home, key, &val).expect("set_secret must succeed on overwrite");
                    model.insert(key.to_owned(), val);
                    created = true;
                }
                VaultOp::Delete(idx) => {
                    let key = KEYS[idx % KEYS.len()];
                    delete_secret(&hub_home, key).expect("delete_secret must succeed");
                    model.remove(key);
                }
            }
            if created {
                assert_vault_dir_clean(&hub_home, &model);
            } else {
                prop_assert!(load_secret_env_map(&hub_home).is_empty());
            }
        }
    }
}

// =========================================================================
// INV-W5: `HUB_HTML` `INV-A7`, `node --check`, and `ui/hub/**` `<= 500` Lines
// =========================================================================

#[test]
fn inv_w5_hub_html_inv_a7_and_node_syntax_check() {
    let lower = HUB_HTML.to_ascii_lowercase();
    assert!(
        lower.trim_start().starts_with("<!doctype html>"),
        "INV-W5 violated: HUB_HTML must start with <!doctype html>"
    );
    assert!(
        !HUB_HTML.contains("{{HUB_CSS}}") && !HUB_HTML.contains("{{HUB_JS}}"),
        "INV-W5 violated: unexpanded template placeholder in HUB_HTML"
    );

    for forbidden in INV_A7_FORBIDDEN {
        assert!(
            !lower.contains(forbidden),
            "INV-W5 / INV-A7 violated: HUB_HTML contains forbidden literal '{forbidden}'"
        );
    }

    let scripts = extract_inline_script_blocks(HUB_HTML);
    assert!(
        !scripts.is_empty() && scripts.iter().any(|s| !s.trim().is_empty()),
        "INV-W5 violated: HUB_HTML must contain at least one non-empty inline <script> block"
    );

    let tmp = TempDir::new().expect("tempdir for node --check");
    for (idx, block) in scripts.iter().enumerate() {
        if block.trim().is_empty() {
            continue;
        }
        let script_path = tmp.path().join(format!("hub_inline_{idx}.js"));
        fs::write(&script_path, block).expect("write inline script");
        let output = Command::new("node")
            .arg("--check")
            .arg(&script_path)
            .output()
            .expect("execute `node --check` (node must be available on PATH)");
        assert!(
            output.status.success(),
            "INV-W5 violated: inline <script> #{idx} failed `node --check`:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn inv_w5_ui_hub_partials_respect_500_line_budget() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let ui_hub_dir = root.join("ui/hub");
    assert!(ui_hub_dir.is_dir(), "ui/hub directory must exist");

    let files = collect_files_recursively(&ui_hub_dir);
    assert!(
        files.len() >= 10,
        "expected modular ui/hub/** partials, found only {}",
        files.len()
    );

    let mut offenders = Vec::new();
    for path in &files {
        let content = fs::read_to_string(path).expect("read ui/hub file");
        let lines = content.lines().count();
        if lines > MAX_UI_HUB_LINES {
            let rel = path
                .strip_prefix(&root)
                .unwrap_or(path)
                .display()
                .to_string();
            offenders.push(format!("{rel} ({lines} lines > {MAX_UI_HUB_LINES})"));
        }
    }

    assert!(
        offenders.is_empty(),
        "INV-W5 violated: ui/hub/** partials exceed {MAX_UI_HUB_LINES}-line budget:\n  {}",
        offenders.join("\n  ")
    );
}
