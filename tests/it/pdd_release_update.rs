//! PDD Contract Proof Suite for Ticket T3 (`campaign-t3-ticket-3-signed-macos-dmg-pac`).
//!
//! Covers pure-core semantic versioning, GitHub release payload parsing, and fail-open update checks:
//! - INV-U1: `parse_semver` parses `v1.2.3`, `0.2.0-rc.1`, `1.0.0+build.5` accurately and rejects
//!   malformed strings (`""`, `"v1.2"`, `"1.2.3.4"`, `"abc"`, `"1.-2.3"`, `"1.2.3-"`).
//! - INV-U2: `SemVer` ordering is a strict total order (`proptest`) where stable `X.Y.Z` >
//!   prerelease `X.Y.Z-rc.1`, numeric prerelease `rc.10` > `rc.2`, and `major > minor > patch`.
//! - INV-U3: `compare_release_version` returns `UpdateAvailable` + `update_available == true` iff
//!   `latest > current`, `UpToDate` + `update_available == false` when `latest <= current`, and
//!   `Unknown` + `update_available == false` on malformed versions.
//! - INV-U4: `parse_github_latest_release` extracts `(tag_name, html_url)` from valid non-draft
//!   releases, rejects `draft: true`, rejects missing fields / invalid JSON / non-`https://` URLs.
//! - INV-U5: `offline_update_result` returns `UpdateStatus::Offline`, `update_available == false`,
//!   `latest_version == None`, `release_url == None`, preserving `current_version`.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::too_many_lines,
    reason = "PDD proof suite assertions fail tests explicitly with direct diagnostics"
)]

use std::cmp::Ordering;

use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use serde_json::json;

use swarm_runner::core::update::{
    SemVer, UpdateCheckResult, UpdateStatus, compare_release_version, offline_update_result,
    parse_github_latest_release, parse_semver,
};

// =========================================================================
// Independent Reference Oracles & Strategies
// =========================================================================

/// Independent `SemVer` 2.0.0 Section 11 precedence oracle.
fn reference_semver_cmp(a: &SemVer, b: &SemVer) -> Ordering {
    a.major
        .cmp(&b.major)
        .then_with(|| a.minor.cmp(&b.minor))
        .then_with(|| a.patch.cmp(&b.patch))
        .then_with(|| match (&a.pre, &b.pre) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            (Some(ap), Some(bp)) => {
                let mut a_ids = ap.split('.');
                let mut b_ids = bp.split('.');
                loop {
                    match (a_ids.next(), b_ids.next()) {
                        (None, None) => return Ordering::Equal,
                        (None, Some(_)) => return Ordering::Less,
                        (Some(_), None) => return Ordering::Greater,
                        (Some(ai), Some(bi)) => {
                            let a_num = is_ascii_digits(ai)
                                .then(|| ai.parse::<u128>().ok())
                                .flatten();
                            let b_num = is_ascii_digits(bi)
                                .then(|| bi.parse::<u128>().ok())
                                .flatten();
                            let ord = match (a_num, b_num) {
                                (Some(an), Some(bn)) => an.cmp(&bn),
                                (Some(_), None) => Ordering::Less,
                                (None, Some(_)) => Ordering::Greater,
                                (None, None) => ai.cmp(bi),
                            };
                            if ord != Ordering::Equal {
                                return ord;
                            }
                        }
                    }
                }
            }
        })
}

fn is_ascii_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn format_semver_tag(v: &SemVer, prefix: &str, build: Option<&str>) -> String {
    let mut s = format!("{prefix}{}.{}.{}", v.major, v.minor, v.patch);
    if let Some(pre) = &v.pre {
        s.push('-');
        s.push_str(pre);
    }
    if let Some(b) = build {
        s.push('+');
        s.push_str(b);
    }
    s
}

fn arb_pre_identifier() -> impl Strategy<Value = String> {
    prop_oneof![
        // Canonical non-negative numeric identifier (no leading zeros)
        (0u64..1_000_000).prop_map(|n| n.to_string()),
        // Common release labels
        prop_oneof![
            Just("alpha".to_owned()),
            Just("beta".to_owned()),
            Just("rc".to_owned()),
            Just("dev".to_owned()),
            Just("nightly".to_owned()),
        ],
        // Arbitrary alphanumeric/hyphen identifier containing at least one ASCII letter
        "[a-zA-Z][a-zA-Z0-9-]{0,6}",
    ]
}

fn arb_prerelease() -> impl Strategy<Value = Option<String>> {
    prop_oneof![
        2 => Just(None),
        3 => prop::collection::vec(arb_pre_identifier(), 1..=4).prop_map(|parts| Some(parts.join("."))),
    ]
}

fn arb_build_metadata() -> impl Strategy<Value = Option<String>> {
    prop_oneof![
        2 => Just(None),
        2 => prop::collection::vec("[0-9a-zA-Z-]{1,8}", 1..=3).prop_map(|parts| Some(parts.join("."))),
    ]
}

fn arb_prefix() -> impl Strategy<Value = &'static str> {
    prop_oneof![Just(""), Just("v"), Just("V")]
}

fn arb_semver() -> impl Strategy<Value = SemVer> {
    (0u64..100, 0u64..100, 0u64..100, arb_prerelease()).prop_map(|(major, minor, patch, pre)| {
        SemVer {
            major,
            minor,
            patch,
            pre,
        }
    })
}

fn arb_semver_wide() -> impl Strategy<Value = SemVer> {
    (any::<u64>(), any::<u64>(), any::<u64>(), arb_prerelease()).prop_map(
        |(major, minor, patch, pre)| SemVer {
            major,
            minor,
            patch,
            pre,
        },
    )
}

fn arb_https_url() -> impl Strategy<Value = String> {
    ("[a-z][a-z0-9-]{1,11}", "[a-z0-9._/-]{1,24}")
        .prop_map(|(host, path)| format!("https://{host}.example.com/{path}"))
}

fn arb_malformed_version() -> impl Strategy<Value = String> {
    prop_oneof![
        Just(String::new()),
        Just("v".to_owned()),
        Just("V".to_owned()),
        Just("abc".to_owned()),
        Just("v1.2".to_owned()),
        Just("1.2.3.4".to_owned()),
        Just("1.-2.3".to_owned()),
        Just("1.2.3-".to_owned()),
        Just("1.2.3+".to_owned()),
        (0u64..1000, 0u64..1000).prop_map(|(a, b)| format!("{a}.{b}")),
        (0u64..1000, 0u64..1000).prop_map(|(a, b)| format!("v{a}.{b}")),
        (0u64..100, 0u64..100, 0u64..100, 0u64..100)
            .prop_map(|(a, b, c, d)| format!("{a}.{b}.{c}.{d}")),
        (0u64..100, 0u64..100, 0u64..100).prop_map(|(a, b, c)| format!("{a}.{b}.{c}-")),
        (0u64..100, 0u64..100, 0u64..100).prop_map(|(a, b, c)| format!("{a}.{b}.{c}+")),
        (0u64..100, 1u64..100, 0u64..100).prop_map(|(a, b, c)| format!("{a}.-{b}.{c}")),
        (0u64..100, 0u64..100, 0u64..100).prop_map(|(a, b, c)| format!("vv{a}.{b}.{c}")),
        (0u64..100, 0u64..100, 0u64..100).prop_map(|(a, b, c)| format!("{a}.{b}.{c} trailing")),
    ]
}

// =========================================================================
// INV-U1: `parse_semver` Accuracy & Malformed Input Rejection
// =========================================================================

#[test]
fn inv_u1_parse_semver_accepts_canonical_and_optional_decorations() {
    assert_eq!(
        parse_semver("v1.2.3"),
        Some(SemVer {
            major: 1,
            minor: 2,
            patch: 3,
            pre: None,
        })
    );
    assert_eq!(
        parse_semver("V1.2.3"),
        Some(SemVer {
            major: 1,
            minor: 2,
            patch: 3,
            pre: None,
        })
    );
    assert_eq!(
        parse_semver("0.2.0-rc.1"),
        Some(SemVer {
            major: 0,
            minor: 2,
            patch: 0,
            pre: Some("rc.1".to_owned()),
        })
    );
    assert_eq!(
        parse_semver("1.0.0+build.5"),
        Some(SemVer {
            major: 1,
            minor: 0,
            patch: 0,
            pre: None,
        })
    );
    assert_eq!(
        parse_semver("v2.10.4-beta.12+exp.sha.5114f85"),
        Some(SemVer {
            major: 2,
            minor: 10,
            patch: 4,
            pre: Some("beta.12".to_owned()),
        })
    );
    assert_eq!(
        parse_semver("0.0.0"),
        Some(SemVer {
            major: 0,
            minor: 0,
            patch: 0,
            pre: None,
        })
    );
    assert_eq!(
        parse_semver(&format!("{}.{}.{}", u64::MAX, u64::MAX, u64::MAX)),
        Some(SemVer {
            major: u64::MAX,
            minor: u64::MAX,
            patch: u64::MAX,
            pre: None,
        })
    );
}

#[test]
fn inv_u1_parse_semver_rejects_malformed_inputs() {
    let malformed = [
        "",
        " ",
        "v",
        "V",
        "vv1.2.3",
        "v1.2",
        "1",
        "1.2",
        "1.2.",
        ".1.2.3",
        "1.2.3.4",
        "abc",
        "1.a.3",
        "1.-2.3",
        "-1.2.3",
        "+1.2.3",
        "1.+2.3",
        "1.2.+3",
        "1.2.3-",
        "1.2.3+",
        "1.2.3-+",
        "1.2.3-+build",
        "1.2.3-rc..1",
        "1.2.3-.1",
        "1.2.3-1.",
        "1.2.3+build..1",
        "1.2.3+.1",
        "1.2.3+1.",
        "1.2.3foo",
        "1.2.3 ",
        " 1.2.3",
        "1.2.3-rc.1 ",
        "1.2.3-rc!1",
        "99999999999999999999999999999.0.0",
    ];

    for raw in malformed {
        assert_eq!(
            parse_semver(raw),
            None,
            "parse_semver must reject malformed input {raw:?}"
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_0003_0001),
        .. ProptestConfig::default()
    })]

    /// INV-U1 (Property): Any valid `SemVer` formatted with optional `v`/`V` prefix and optional
    /// `+build` metadata parses back to the exact `(major, minor, patch, pre)` tuple with build
    /// metadata stripped.
    #[test]
    fn inv_u1_parse_semver_roundtrip_property(
        expected in arb_semver_wide(),
        prefix in arb_prefix(),
        build in arb_build_metadata(),
    ) {
        let tag = format_semver_tag(&expected, prefix, build.as_deref());
        let parsed = parse_semver(&tag);
        prop_assert_eq!(parsed, Some(expected), "failed to parse valid tag {:?}", tag);
    }

    /// INV-U1 (Property): Malformed version strings are always rejected with `None`.
    #[test]
    fn inv_u1_parse_semver_rejects_malformed_property(bad in arb_malformed_version()) {
        prop_assert_eq!(parse_semver(&bad), None, "malformed version {:?} was accepted", bad);
    }
}

// =========================================================================
// INV-U2: `SemVer` Ordering Is a Strict Total Order (SemVer 2.0.0)
// =========================================================================

#[test]
fn inv_u2_semver_ordering_canonical_chain_and_edge_cases() {
    // SemVer 2.0.0 Section 11 canonical precedence chain
    let ordered_tags = [
        "0.0.1-alpha",
        "0.0.1",
        "0.2.0-alpha.1",
        "0.2.0-rc.2",
        "0.2.0-rc.10",
        "0.2.0",
        "1.0.0-alpha",
        "1.0.0-alpha.1",
        "1.0.0-alpha.beta",
        "1.0.0-beta",
        "1.0.0-beta.2",
        "1.0.0-beta.11",
        "1.0.0-rc.1",
        "1.0.0",
        "1.0.1",
        "1.1.0-alpha",
        "1.1.0",
        "2.0.0-alpha",
        "2.0.0",
    ];

    let parsed: Vec<SemVer> = ordered_tags
        .iter()
        .map(|tag| parse_semver(tag).expect("canonical tag must parse"))
        .collect();

    for i in 0..parsed.len() {
        assert_eq!(parsed[i].cmp(&parsed[i]), Ordering::Equal);
        for j in (i + 1)..parsed.len() {
            assert_eq!(
                parsed[i].cmp(&parsed[j]),
                Ordering::Less,
                "expected {} < {}",
                ordered_tags[i],
                ordered_tags[j]
            );
            assert_eq!(
                parsed[j].cmp(&parsed[i]),
                Ordering::Greater,
                "expected {} > {}",
                ordered_tags[j],
                ordered_tags[i]
            );
            assert!(parsed[i] < parsed[j]);
            assert!(parsed[j] > parsed[i]);
        }
    }

    // Numeric prerelease identifiers always sort before non-numeric identifiers
    let num_pre = SemVer {
        major: 1,
        minor: 0,
        patch: 0,
        pre: Some("999".to_owned()),
    };
    let lex_pre = SemVer {
        major: 1,
        minor: 0,
        patch: 0,
        pre: Some("alpha".to_owned()),
    };
    assert!(num_pre < lex_pre);

    // Build metadata does not affect precedence or equality after parsing
    let b1 = parse_semver("v1.2.3+build.1").expect("valid");
    let b2 = parse_semver("1.2.3+build.999").expect("valid");
    assert_eq!(b1, b2);
    assert_eq!(b1.cmp(&b2), Ordering::Equal);
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_0003_0002),
        .. ProptestConfig::default()
    })]

    /// INV-U2 (Property): `SemVer` ordering satisfies strict total order axioms (reflexivity,
    /// antisymmetry, transitivity, `PartialOrd`/`Ord`/`Eq` consistency) and matches the
    /// independent `SemVer` 2.0.0 Section 11 reference oracle.
    #[test]
    fn inv_u2_semver_strict_total_order_and_oracle(
        a in arb_semver(),
        b in arb_semver(),
        c in arb_semver(),
    ) {
        // Reflexivity
        prop_assert_eq!(a.cmp(&a), Ordering::Equal);
        prop_assert_eq!(a.partial_cmp(&a), Some(Ordering::Equal));

        // PartialOrd / Ord consistency
        prop_assert_eq!(a.partial_cmp(&b), Some(a.cmp(&b)));
        prop_assert_eq!(b.partial_cmp(&c), Some(b.cmp(&c)));
        prop_assert_eq!(a.partial_cmp(&c), Some(a.cmp(&c)));

        // Antisymmetry
        prop_assert_eq!(a.cmp(&b), b.cmp(&a).reverse());
        prop_assert_eq!(b.cmp(&c), c.cmp(&b).reverse());
        prop_assert_eq!(a.cmp(&c), c.cmp(&a).reverse());

        // Eq / Ord consistency (for canonical SemVer without leading zeros in numeric pre)
        prop_assert_eq!(a.cmp(&b) == Ordering::Equal, a == b);

        // Transitivity
        if a <= b && b <= c {
            prop_assert!(a <= c);
        }
        if a < b && b < c {
            prop_assert!(a < c);
        }

        // Exact agreement with independent SemVer 2.0.0 oracle
        prop_assert_eq!(a.cmp(&b), reference_semver_cmp(&a, &b));
        prop_assert_eq!(b.cmp(&c), reference_semver_cmp(&b, &c));
        prop_assert_eq!(a.cmp(&c), reference_semver_cmp(&a, &c));
    }

    /// INV-U2 (Property): Monotonicity across major > minor > patch, stable > prerelease,
    /// and numeric prerelease identifier ordering (`rc.n1 < rc.n2` when `n1 < n2`).
    #[test]
    fn inv_u2_semver_hierarchy_and_prerelease_monotonicity(
        major in 0u64..1000,
        minor in 0u64..1000,
        patch in 0u64..1000,
        minor_hi in 0u64..1000,
        patch_hi in 0u64..1000,
        pre_a in arb_prerelease(),
        pre_b in arb_prerelease(),
        pre_label in "[a-z][a-z0-9-]{0,5}",
        n1 in 0u64..10_000,
        delta in 1u64..10_000,
    ) {
        let n2 = n1 + delta;

        // Major dominates minor, patch, and prerelease
        let lower_major = SemVer { major, minor: minor_hi, patch: patch_hi, pre: pre_a.clone() };
        let higher_major = SemVer { major: major + 1, minor: 0, patch: 0, pre: pre_b.clone() };
        prop_assert!(lower_major < higher_major);

        // Minor dominates patch and prerelease for equal major
        let lower_minor = SemVer { major, minor, patch: patch_hi, pre: pre_a.clone() };
        let higher_minor = SemVer { major, minor: minor + 1, patch: 0, pre: pre_b.clone() };
        prop_assert!(lower_minor < higher_minor);

        // Patch dominates prerelease for equal major & minor
        let lower_patch = SemVer { major, minor, patch, pre: pre_a };
        let higher_patch = SemVer { major, minor, patch: patch + 1, pre: pre_b };
        prop_assert!(lower_patch < higher_patch);

        // Stable release strictly beats any prerelease of the same X.Y.Z
        let prerelease = SemVer {
            major,
            minor,
            patch,
            pre: Some(format!("{pre_label}.{n1}")),
        };
        let stable = SemVer { major, minor, patch, pre: None };
        prop_assert!(prerelease < stable);

        // Numeric prerelease identifiers compare numerically (`rc.10 > rc.2`), not lexically
        let pre_smaller = SemVer {
            major,
            minor,
            patch,
            pre: Some(format!("{pre_label}.{n1}")),
        };
        let pre_larger = SemVer {
            major,
            minor,
            patch,
            pre: Some(format!("{pre_label}.{n2}")),
        };
        prop_assert!(pre_smaller < pre_larger);
    }
}

// =========================================================================
// INV-U3: `compare_release_version` Classification & Serde Contract
// =========================================================================

#[test]
fn inv_u3_compare_release_version_unit_cases_and_serde() {
    let url = Some("https://github.com/org/swarm-runner/releases/tag/v0.2.0".to_owned());

    // Update available: stable newer than current
    let avail = compare_release_version("0.1.0", "v0.2.0", url.clone());
    assert_eq!(
        avail,
        UpdateCheckResult {
            status: UpdateStatus::UpdateAvailable,
            update_available: true,
            current_version: "0.1.0".to_owned(),
            latest_version: Some("v0.2.0".to_owned()),
            release_url: url.clone(),
        }
    );

    // Update available: stable newer than same-version prerelease
    let pre_to_stable = compare_release_version("0.2.0-rc.1", "v0.2.0", url.clone());
    assert_eq!(pre_to_stable.status, UpdateStatus::UpdateAvailable);
    assert!(pre_to_stable.update_available);

    // Update available: numeric prerelease rc.10 > rc.2
    let rc_upgrade = compare_release_version("0.2.0-rc.2", "v0.2.0-rc.10", None);
    assert_eq!(rc_upgrade.status, UpdateStatus::UpdateAvailable);
    assert!(rc_upgrade.update_available);

    // Up to date: exact match ignoring `v` prefix and `+build` metadata
    let equal = compare_release_version("0.2.0", "v0.2.0+build.42", url.clone());
    assert_eq!(
        equal,
        UpdateCheckResult {
            status: UpdateStatus::UpToDate,
            update_available: false,
            current_version: "0.2.0".to_owned(),
            latest_version: Some("v0.2.0+build.42".to_owned()),
            release_url: url.clone(),
        }
    );

    // Up to date: local version ahead of remote release
    let ahead = compare_release_version("0.3.0", "v0.2.0", url.clone());
    assert_eq!(ahead.status, UpdateStatus::UpToDate);
    assert!(!ahead.update_available);

    // Up to date: local stable ahead of remote prerelease of same X.Y.Z
    let stable_over_rc = compare_release_version("0.2.0", "v0.2.0-rc.9", url.clone());
    assert_eq!(stable_over_rc.status, UpdateStatus::UpToDate);
    assert!(!stable_over_rc.update_available);

    // Unknown: malformed current
    let bad_cur = compare_release_version("not-semver", "v0.2.0", url.clone());
    assert_eq!(
        bad_cur,
        UpdateCheckResult {
            status: UpdateStatus::Unknown,
            update_available: false,
            current_version: "not-semver".to_owned(),
            latest_version: None,
            release_url: None,
        }
    );

    // Unknown: malformed latest_tag
    let bad_latest = compare_release_version("0.2.0", "v0.2", url);
    assert_eq!(
        bad_latest,
        UpdateCheckResult {
            status: UpdateStatus::Unknown,
            update_available: false,
            current_version: "0.2.0".to_owned(),
            latest_version: None,
            release_url: None,
        }
    );

    // Serde `snake_case` wire format for `UpdateStatus`
    assert_eq!(
        serde_json::to_value(UpdateStatus::UpToDate).unwrap(),
        json!("up_to_date")
    );
    assert_eq!(
        serde_json::to_value(UpdateStatus::UpdateAvailable).unwrap(),
        json!("update_available")
    );
    assert_eq!(
        serde_json::to_value(UpdateStatus::Offline).unwrap(),
        json!("offline")
    );
    assert_eq!(
        serde_json::to_value(UpdateStatus::Unknown).unwrap(),
        json!("unknown")
    );

    // Round-trip `UpdateCheckResult`
    let encoded = serde_json::to_string(&avail).unwrap();
    let decoded: UpdateCheckResult = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, avail);
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_0003_0003),
        .. ProptestConfig::default()
    })]

    /// INV-U3 (Property): For any pair of valid `SemVer` tags and optional `release_url`,
    /// `compare_release_version` returns `UpdateAvailable` + `update_available == true` iff
    /// `latest > current` under `SemVer` 2.0.0, and `UpToDate` + `update_available == false`
    /// whenever `latest <= current`.
    #[test]
    fn inv_u3_compare_valid_versions_matches_oracle(
        cur in arb_semver(),
        lat in arb_semver(),
        cur_prefix in arb_prefix(),
        lat_prefix in arb_prefix(),
        cur_build in arb_build_metadata(),
        lat_build in arb_build_metadata(),
        url in prop::option::of(arb_https_url()),
    ) {
        let cur_tag = format_semver_tag(&cur, cur_prefix, cur_build.as_deref());
        let lat_tag = format_semver_tag(&lat, lat_prefix, lat_build.as_deref());
        let res = compare_release_version(&cur_tag, &lat_tag, url.clone());

        let is_newer = reference_semver_cmp(&lat, &cur) == Ordering::Greater;
        let expected_status = if is_newer {
            UpdateStatus::UpdateAvailable
        } else {
            UpdateStatus::UpToDate
        };

        prop_assert_eq!(res.status, expected_status);
        prop_assert_eq!(res.update_available, is_newer);
        prop_assert_eq!(res.current_version, cur_tag);
        prop_assert_eq!(res.latest_version, Some(lat_tag));
        prop_assert_eq!(res.release_url, url);
    }

    /// INV-U3 (Property): Whenever either `current` or `latest_tag` is malformed,
    /// `compare_release_version` returns `UpdateStatus::Unknown` with `update_available == false`.
    #[test]
    fn inv_u3_compare_malformed_returns_unknown(
        valid in arb_semver(),
        bad in arb_malformed_version(),
        url in prop::option::of(arb_https_url()),
    ) {
        let valid_tag = format_semver_tag(&valid, "v", None);

        let r1 = compare_release_version(&bad, &valid_tag, url.clone());
        prop_assert_eq!(r1.status, UpdateStatus::Unknown);
        prop_assert!(!r1.update_available);
        prop_assert_eq!(r1.current_version, bad.clone());
        prop_assert_eq!(r1.latest_version, None);
        prop_assert_eq!(r1.release_url, None);

        let r2 = compare_release_version(&valid_tag, &bad, url.clone());
        prop_assert_eq!(r2.status, UpdateStatus::Unknown);
        prop_assert!(!r2.update_available);
        prop_assert_eq!(r2.current_version, valid_tag);
        prop_assert_eq!(r2.latest_version, None);
        prop_assert_eq!(r2.release_url, None);

        let r3 = compare_release_version(&bad, &bad, url);
        prop_assert_eq!(r3.status, UpdateStatus::Unknown);
        prop_assert!(!r3.update_available);
        prop_assert_eq!(r3.latest_version, None);
        prop_assert_eq!(r3.release_url, None);
    }
}

// =========================================================================
// INV-U4: `parse_github_latest_release` Extraction & Hard Rejection
// =========================================================================

#[test]
fn inv_u4_parse_github_latest_release_valid_and_rejected_payloads() {
    // Full realistic GitHub /releases/latest payload
    let valid_full = json!({
        "id": 123_456,
        "tag_name": "v0.2.0",
        "name": "Swarm Runner v0.2.0",
        "html_url": "https://github.com/org/swarm-runner/releases/tag/v0.2.0",
        "draft": false,
        "prerelease": false,
        "assets": [{"name": "SwarmRunner.dmg"}]
    })
    .to_string();
    assert_eq!(
        parse_github_latest_release(&valid_full),
        Some((
            "v0.2.0".to_owned(),
            "https://github.com/org/swarm-runner/releases/tag/v0.2.0".to_owned(),
        ))
    );

    // Minimal valid payload with omitted `draft` field (defaults to non-draft)
    let valid_minimal = json!({
        "tag_name": "v1.0.0-rc.1",
        "html_url": "https://github.com/org/repo/releases/tag/v1.0.0-rc.1"
    })
    .to_string();
    assert_eq!(
        parse_github_latest_release(&valid_minimal),
        Some((
            "v1.0.0-rc.1".to_owned(),
            "https://github.com/org/repo/releases/tag/v1.0.0-rc.1".to_owned(),
        ))
    );

    // Draft release must be rejected
    let draft_payload = json!({
        "tag_name": "v0.3.0",
        "html_url": "https://github.com/org/repo/releases/tag/v0.3.0",
        "draft": true
    })
    .to_string();
    assert_eq!(parse_github_latest_release(&draft_payload), None);

    // Invalid JSON / non-object JSON
    for bad_json in ["", "{", "not json", "[]", "null", "42", "\"hello\"", "true"] {
        assert_eq!(
            parse_github_latest_release(bad_json),
            None,
            "must reject invalid/non-object JSON: {bad_json:?}"
        );
    }

    // Missing fields or wrong field types
    let missing_or_bad_types = [
        json!({"html_url": "https://github.com/org/repo/releases/tag/v0.2.0"}),
        json!({"tag_name": "v0.2.0"}),
        json!({"tag_name": 123, "html_url": "https://github.com/org/repo/releases/tag/v0.2.0"}),
        json!({"tag_name": "v0.2.0", "html_url": 123}),
        json!({"tag_name": null, "html_url": "https://github.com/org/repo/releases/tag/v0.2.0"}),
        json!({"tag_name": "v0.2.0", "html_url": null}),
        json!({"tag_name": "", "html_url": "https://github.com/org/repo/releases/tag/v0.2.0"}),
        json!({"tag_name": "   ", "html_url": "https://github.com/org/repo/releases/tag/v0.2.0"}),
    ];
    for payload in missing_or_bad_types {
        let s = payload.to_string();
        assert_eq!(
            parse_github_latest_release(&s),
            None,
            "must reject malformed release payload: {s}"
        );
    }

    // Empty, non-https, bare-scheme, or whitespace-containing URLs
    let bad_urls = [
        "",
        "   ",
        "https://",
        "http://github.com/org/repo/releases/tag/v0.2.0",
        "ftp://github.com/org/repo/releases/tag/v0.2.0",
        "javascript:alert(1)",
        "file:///Applications/SwarmRunner.app",
        "github.com/org/repo/releases/tag/v0.2.0",
        "https://github.com/org/repo/releases/tag/v0.2.0 extra",
    ];
    for url in bad_urls {
        let s = json!({
            "tag_name": "v0.2.0",
            "html_url": url,
            "draft": false
        })
        .to_string();
        assert_eq!(
            parse_github_latest_release(&s),
            None,
            "must reject non-https or malformed html_url: {url:?}"
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_0003_0004),
        .. ProptestConfig::default()
    })]

    /// INV-U4 (Property): Valid GitHub release JSON returns `Some((tag_name, html_url))` iff
    /// `draft == false`, and returns `None` when `draft == true`.
    #[test]
    fn inv_u4_parse_github_release_draft_gate_property(
        v in arb_semver(),
        prefix in arb_prefix(),
        url in arb_https_url(),
        draft in any::<bool>(),
    ) {
        let tag = format_semver_tag(&v, prefix, None);
        let body = json!({
            "tag_name": tag,
            "html_url": url,
            "draft": draft,
            "body": "release notes",
        })
        .to_string();

        let parsed = parse_github_latest_release(&body);
        if draft {
            prop_assert_eq!(parsed, None);
        } else {
            prop_assert_eq!(parsed, Some((tag, url)));
        }
    }

    /// INV-U4 (Property): Non-`https://` URLs are always rejected even when `draft == false`.
    #[test]
    fn inv_u4_parse_github_release_rejects_non_https_property(
        v in arb_semver(),
        scheme in prop_oneof![
            Just("http://"),
            Just("ftp://"),
            Just("file://"),
            Just("ws://"),
            Just("javascript:"),
            Just(""),
        ],
        host in "[a-z0-9-]{2,12}",
        path in "[a-z0-9._/-]{1,16}",
    ) {
        let tag = format_semver_tag(&v, "v", None);
        let bad_url = format!("{scheme}{host}.example.com/{path}");
        let body = json!({
            "tag_name": tag,
            "html_url": bad_url,
            "draft": false,
        })
        .to_string();

        prop_assert_eq!(parse_github_latest_release(&body), None);
    }
}

// =========================================================================
// INV-U5: `offline_update_result` Fail-Open Offline Contract
// =========================================================================

#[test]
fn inv_u5_offline_update_result_unit_and_serde() {
    let res = offline_update_result("0.1.0");
    assert_eq!(
        res,
        UpdateCheckResult {
            status: UpdateStatus::Offline,
            update_available: false,
            current_version: "0.1.0".to_owned(),
            latest_version: None,
            release_url: None,
        }
    );

    let val = serde_json::to_value(&res).unwrap();
    assert_eq!(val["status"], json!("offline"));
    assert_eq!(val["update_available"], json!(false));
    assert_eq!(val["current_version"], json!("0.1.0"));
    assert_eq!(val["latest_version"], json!(null));
    assert_eq!(val["release_url"], json!(null));
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_0003_0005),
        .. ProptestConfig::default()
    })]

    /// INV-U5 (Property): For any `current` string, `offline_update_result` always produces
    /// `UpdateStatus::Offline`, `update_available == false`, `latest_version == None`,
    /// `release_url == None`, and preserves `current_version`.
    #[test]
    fn inv_u5_offline_update_result_property(current in ".*") {
        let res = offline_update_result(&current);
        prop_assert_eq!(res.status, UpdateStatus::Offline);
        prop_assert!(!res.update_available);
        prop_assert_eq!(res.current_version, current);
        prop_assert_eq!(res.latest_version, None);
        prop_assert_eq!(res.release_url, None);
    }
}
