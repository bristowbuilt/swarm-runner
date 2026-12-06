//! PDD Layer 1 executable proof suite for Ticket T2: In-App 1-Click Provider
//! Secrets Vault & Pure-Core Auth Contracts (`campaign-t2-ticket-2-in-app-1-click-provi`).
//!
//! Proof Tier: `Stateful`
//!
//! Universal invariants encoded:
//! - INV-S1: `validate_secret_key` accepts all 5 `KNOWN_PROVIDER_SECRET_KEYS` and valid
//!   `^[A-Z][A-Z0-9_]{1,63}$` custom keys (returning lossless `Ok(key)`), and strictly
//!   rejects empty, single-char, >64-char, lowercase, digit/underscore-first, whitespace,
//!   path/special-char, and reserved system environment variables (`PATH`, `HOME`, `USER`,
//!   `SHELL`, `TERM`, `TMPDIR`, `LD_PRELOAD`, `LD_LIBRARY_PATH`, any `DYLD_*`, `IFS`,
//!   `ENV`, `BASH_ENV`, `RUSTFLAGS`).
//! - INV-S2: `validate_secret_value` accepts printable non-empty secrets (returning lossless
//!   `Ok(val)`) and strictly rejects empty strings, whitespace-only strings, and any value
//!   containing `\n`, `\r`, or `\0`.
//! - INV-S3: `mask_secret_value` is deterministic, NEVER returns the raw secret verbatim
//!   for any valid secret (proptest over lengths `1..=128`), NEVER leaks more than a short
//!   prefix (`<= 3` chars) and final 4 chars, returns `"****"` for all inputs with
//!   `len <= 8`, and uses `<prefix>...<last4>` format for longer inputs.
//! - INV-S4: `redact_text_with_secrets` removes ALL occurrences of every non-empty secret
//!   from arbitrary log/error text (replacing with `[REDACTED]` via longest-first ordering),
//!   is idempotent, ignores empty secrets, and leaves text intact when `secrets` is empty.
//! - INV-S5: `build_secret_summaries` always includes all 5 `KNOWN_PROVIDER_SECRET_KEYS`
//!   first in canonical order, appends custom configured keys in sorted order with zero
//!   duplicates, sets `configured: false` / `masked_hint: None` / `updated_at_utc: None`
//!   for unset keys, round-trips cleanly via JSON, and serialized JSON NEVER contains any
//!   raw secret value.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "PDD proof suite assertions use expect/unwrap for explicit counterexample diagnostics"
)]

use std::collections::{BTreeMap, BTreeSet};

use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use serde_json::Value;

use swarm_runner::core::secrets::{
    KNOWN_PROVIDER_SECRET_KEYS, SecretSummary, build_secret_summaries, mask_secret_value,
    redact_text_with_secrets, validate_secret_key, validate_secret_value,
};

const EXPECTED_KNOWN_KEYS: [&str; 5] = [
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "GEMINI_API_KEY",
    "OPENROUTER_API_KEY",
    "DEEPSEEK_API_KEY",
];

const RESERVED_SYSTEM_KEYS: [&str; 12] = [
    "PATH",
    "HOME",
    "USER",
    "SHELL",
    "TERM",
    "TMPDIR",
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "IFS",
    "ENV",
    "BASH_ENV",
    "RUSTFLAGS",
];

fn is_reserved_system_key(key: &str) -> bool {
    RESERVED_SYSTEM_KEYS.contains(&key) || key.starts_with("DYLD_")
}

// =========================================================================
// INV-S1: Secret Key Validation & Reserved System Env Var Defense
// =========================================================================

#[test]
fn inv_s1_known_keys_and_boundary_cases() {
    assert_eq!(KNOWN_PROVIDER_SECRET_KEYS, &EXPECTED_KNOWN_KEYS);

    // All 5 canonical known provider keys must be accepted losslessly.
    for &key in KNOWN_PROVIDER_SECRET_KEYS {
        assert_eq!(
            validate_secret_key(key),
            Ok(key.to_owned()),
            "known provider key {key:?} must be accepted"
        );
    }

    // Valid length & character boundary cases (2..=64 chars).
    let max_len_key = format!("A{}", "B".repeat(63));
    assert_eq!(max_len_key.len(), 64);
    for valid in [
        "AA",
        "A0",
        "A_",
        "Z9_CUSTOM_PROVIDER_TOKEN",
        max_len_key.as_str(),
    ] {
        assert_eq!(
            validate_secret_key(valid),
            Ok(valid.to_owned()),
            "valid key {valid:?} must be accepted"
        );
    }

    // Invalid lengths, case, start chars, whitespace, paths, special chars.
    let too_long_key = format!("A{}", "B".repeat(64));
    assert_eq!(too_long_key.len(), 65);
    let invalid_cases = [
        "",
        "A",
        "Z",
        too_long_key.as_str(),
        "anthropic_api_key",
        "OpenAI_API_KEY",
        "OPENAI_API_Key",
        "0API_KEY",
        "9_TOKEN",
        "_API_KEY",
        "__SECRET",
        " OPENAI_API_KEY",
        "OPENAI_API_KEY ",
        "OPENAI API_KEY",
        "OPENAI\tKEY",
        "OPENAI\nKEY",
        "OPENAI\rKEY",
        "FOO/BAR",
        "FOO\\BAR",
        "../SECRET",
        "FOO-BAR",
        "FOO.BAR",
        "KEY=VAL",
        "KEY$1",
        "KEY;RM",
        "KEY\0",
        "ÄPI_KEY",
        "KEY_🚀",
    ];
    for invalid in invalid_cases {
        assert!(
            validate_secret_key(invalid).is_err(),
            "invalid secret key {invalid:?} must be rejected"
        );
    }

    // All reserved system variables and DYLD_* variants must be strictly rejected.
    for reserved in RESERVED_SYSTEM_KEYS {
        assert!(
            validate_secret_key(reserved).is_err(),
            "reserved system var {reserved:?} must be rejected"
        );
    }
    for dyld in [
        "DYLD_",
        "DYLD_INSERT_LIBRARIES",
        "DYLD_LIBRARY_PATH",
        "DYLD_FRAMEWORK_PATH",
        "DYLD_FALLBACK_LIBRARY_PATH",
        "DYLD_PRINT_LIBRARIES",
        "DYLD_0",
    ] {
        assert!(
            validate_secret_key(dyld).is_err(),
            "DYLD_* var {dyld:?} must be rejected"
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_5EC1_0001),
        ..ProptestConfig::default()
    })]

    /// INV-S1a: Every non-reserved key matching `^[A-Z][A-Z0-9_]{1,63}$` is accepted losslessly.
    #[test]
    fn inv_s1_accepts_arbitrary_valid_non_reserved_keys(
        key in "[A-Z][A-Z0-9_]{1,63}".prop_filter("exclude reserved system vars", |k| {
            !is_reserved_system_key(k)
        })
    ) {
        let res = validate_secret_key(&key);
        prop_assert_eq!(res, Ok(key));
    }

    /// INV-S1b: Every `DYLD_*` variable is strictly rejected even when syntactically valid.
    #[test]
    fn inv_s1_rejects_arbitrary_dyld_prefixed_keys(
        suffix in "[A-Z0-9_]{0,58}"
    ) {
        let key = format!("DYLD_{suffix}");
        prop_assert!(
            validate_secret_key(&key).is_err(),
            "DYLD_* key {key:?} must be rejected"
        );
    }

    /// INV-S1c: Keys violating length, start-char, uppercase-only, or charset rules are rejected.
    #[test]
    fn inv_s1_rejects_arbitrary_invalid_keys(
        invalid in prop_oneof![
            Just(String::new()),
            "[A-Z]",
            "[A-Z][A-Z0-9_]{64,80}",
            "[A-Z]{1,12}[a-z][A-Za-z0-9_]{0,12}",
            "[0-9_][A-Z0-9_]{1,30}",
            "[A-Z][A-Z0-9_]{0,12}[ /\\\\.:;=$@!\\t\\n\\r-][A-Z0-9_]{0,12}",
        ]
    ) {
        prop_assert!(
            validate_secret_key(&invalid).is_err(),
            "malformed key {invalid:?} must be rejected"
        );
    }
}

// =========================================================================
// INV-S2: Secret Value Validation (Printable Acceptance & Control Rejection)
// =========================================================================

#[test]
fn inv_s2_value_boundaries_and_control_bytes() {
    for valid in [
        "x",
        "sk-ant-api03-abcdef1234567890",
        "sk-proj-XYZ_123-456",
        "AIzaSyD-1234567890_abcdef",
        "sk-or-v1-deadbeef00112233",
        "p@ss!#$%^&*()_+-=/:;.,?",
        "Bearer tok_12345",
    ] {
        assert_eq!(
            validate_secret_value(valid),
            Ok(valid.to_owned()),
            "valid secret value must be accepted losslessly"
        );
    }

    for invalid in [
        "",
        " ",
        "     ",
        "\t",
        " \t  ",
        "\u{000B}",
        "\u{000C}",
        "\u{00A0}",
        "\n",
        "\r",
        "\0",
        "sk-abc\ndef",
        "sk-abc\rdef",
        "sk-abc\0def",
        "\nsk-abc",
        "sk-abc\n",
        "\rsk-abc",
        "sk-abc\r",
        "\0sk-abc",
        "sk-abc\0",
        "sk-abc\r\ndef",
    ] {
        assert!(
            validate_secret_value(invalid).is_err(),
            "invalid secret value {invalid:?} must be rejected"
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_5EC2_0001),
        ..ProptestConfig::default()
    })]

    /// INV-S2a: Printable non-empty secrets without `\n`, `\r`, `\0` are accepted losslessly.
    #[test]
    fn inv_s2_accepts_arbitrary_printable_secrets(
        val in "[!-~]([ -~]{0,126}[!-~])?"
    ) {
        let res = validate_secret_value(&val);
        prop_assert_eq!(res, Ok(val));
    }

    /// INV-S2b: Empty and whitespace-only values are strictly rejected.
    #[test]
    fn inv_s2_rejects_whitespace_only_values(
        ws in "[ \\t\\u{000B}\\u{000C}]{0,24}"
    ) {
        prop_assert!(
            validate_secret_value(&ws).is_err(),
            "whitespace-only value {ws:?} must be rejected"
        );
    }

    /// INV-S2c: Any value containing `\n`, `\r`, or `\0` anywhere is strictly rejected.
    #[test]
    fn inv_s2_rejects_embedded_newline_cr_or_nul(
        prefix in "[!-~]{0,32}",
        bad in prop_oneof![Just('\n'), Just('\r'), Just('\0')],
        suffix in "[!-~]{0,32}",
    ) {
        let candidate = format!("{prefix}{bad}{suffix}");
        prop_assert!(
            validate_secret_value(&candidate).is_err(),
            "secret containing {bad:?} must be rejected"
        );
    }
}

// =========================================================================
// INV-S3: Deterministic Non-Leaking Secret Masking
// =========================================================================

/// Parse `<prefix>...<last4>` from the end by Unicode scalar count so literal
/// dots in either the prefix or the final 4 characters are never mis-split.
fn parse_long_mask_parts(masked: &str) -> Option<(String, String)> {
    let chars: Vec<char> = masked.chars().collect();
    if chars.len() < 7 {
        return None;
    }
    let split_idx = chars.len() - 4;
    let suffix: String = chars[split_idx..].iter().collect();
    let head: String = chars[..split_idx].iter().collect();
    let prefix = head.strip_suffix("...")?.to_owned();
    Some((prefix, suffix))
}

fn assert_valid_long_mask(raw: &str, masked: &str) {
    assert_eq!(
        masked,
        mask_secret_value(raw),
        "mask_secret_value must be deterministic"
    );
    assert_ne!(masked, raw, "masked hint must NEVER equal raw secret");
    assert!(
        !masked.contains(raw),
        "masked hint must NEVER contain the full raw secret"
    );
    let (prefix, suffix) = parse_long_mask_parts(masked)
        .expect("long secret mask must match <prefix>...<last4> format");
    let raw_chars: Vec<char> = raw.chars().collect();
    let expected_last4: String = raw_chars[raw_chars.len() - 4..].iter().collect();
    assert_eq!(
        suffix, expected_last4,
        "long secret mask must end with exact last 4 chars of raw secret"
    );
    assert!(
        raw.starts_with(&prefix),
        "masked prefix {prefix:?} must be a prefix of raw secret"
    );
    let prefix_chars = prefix.chars().count();
    assert!(
        prefix_chars <= 3,
        "masked prefix must leak at most 3 chars, leaked {prefix_chars}: {prefix:?}"
    );
    assert!(
        prefix_chars + 4 < raw_chars.len(),
        "mask must strictly hide middle characters"
    );
}

#[test]
fn inv_s3_masking_boundaries_and_adversarial_cases() {
    // All short inputs (len <= 8) must return "****".
    for short in ["", "a", "ab", "1234", "sk-1234", "12345678"] {
        let masked = mask_secret_value(short);
        assert_eq!(
            masked,
            "****",
            "short input of len {} must mask to ****",
            short.len()
        );
        assert_ne!(masked, short);
    }

    // Standard long secrets.
    let anthropic = "sk-ant-api03-SUPERSECRET_MIDDLE_9999";
    let masked_ant = mask_secret_value(anthropic);
    assert_valid_long_mask(anthropic, &masked_ant);
    assert!(!masked_ant.contains("SUPERSECRET"));
    assert!(!masked_ant.contains("MIDDLE"));

    // Exact boundary lengths 9, 10, 11.
    for boundary in ["123456789", "1234567890", "12345678901"] {
        assert_valid_long_mask(boundary, &mask_secret_value(boundary));
    }

    // Adversarial literal collision: input already shaped like `<3-char>...<4-char>` (len 10).
    let adversarial = "sk-...abcd";
    assert_valid_long_mask(adversarial, &mask_secret_value(adversarial));

    // Dots in shown prefix and dots in final 4 chars must parse cleanly without false split.
    for dotted in ["AA.AaaA0A", "!.!AAAaa!", ".0a0AAA!a", "sk-secret_value...z"] {
        assert_valid_long_mask(dotted, &mask_secret_value(dotted));
    }

    // Multi-byte UTF-8 secret must not panic and must respect Unicode scalar boundaries.
    let utf8_secret = "🔑secret_value_long_1234";
    assert_valid_long_mask(utf8_secret, &mask_secret_value(utf8_secret));
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_5EC3_0001),
        ..ProptestConfig::default()
    })]

    /// INV-S3a: Every short secret (`1..=8` chars) masks deterministically to `"****"`.
    #[test]
    fn inv_s3_short_secrets_return_four_stars(
        raw in "[!-~]{1,8}"
    ) {
        let masked = mask_secret_value(&raw);
        prop_assert_eq!(&masked, "****");
        prop_assert_eq!(&masked, &mask_secret_value(&raw));
        if raw != "****" {
            prop_assert_ne!(&masked, &raw);
        }
    }

    /// INV-S3b: Every longer secret (`9..=128` chars) uses `<prefix>...<last4>`,
    /// never equals or contains the raw secret, and hides middle characters.
    #[test]
    fn inv_s3_long_secrets_never_leak_full_or_middle(
        raw in "[!-~]{9,128}"
    ) {
        let masked = mask_secret_value(&raw);
        prop_assert_eq!(&masked, &mask_secret_value(&raw));
        prop_assert_ne!(&masked, &raw);
        prop_assert!(!masked.contains(&raw));

        let Some((prefix, suffix)) = parse_long_mask_parts(&masked) else {
            prop_assert!(
                false,
                "expected <prefix>...<last4> in long secret mask, got {:?}",
                masked
            );
            return Ok(());
        };

        let raw_chars: Vec<char> = raw.chars().collect();
        let expected_last4: String = raw_chars[raw_chars.len() - 4..].iter().collect();
        prop_assert_eq!(suffix, expected_last4);
        prop_assert!(raw.starts_with(&prefix));

        let prefix_len = prefix.chars().count();
        prop_assert!(prefix_len <= 3, "prefix leaked >3 chars: {:?}", prefix);
        prop_assert!(prefix_len + 4 < raw_chars.len());
    }

    /// INV-S3c: Across all token lengths `1..=128`, masked output NEVER equals raw input.
    #[test]
    fn inv_s3_never_equals_raw_across_all_token_lengths(
        raw in "[A-Za-z0-9_/-]{1,128}"
    ) {
        let masked = mask_secret_value(&raw);
        prop_assert_ne!(&masked, &raw);
        if raw.chars().count() <= 8 {
            prop_assert_eq!(masked, "****");
        } else {
            prop_assert!(masked.contains("..."));
        }
    }
}

// =========================================================================
// INV-S4: Log & Error Text Secret Redaction (Longest-First, Complete, Idempotent)
// =========================================================================

#[test]
fn inv_s4_redaction_empty_and_longest_first_cases() {
    let sample = "provider request failed with status=401 path=/v1/messages";
    assert_eq!(redact_text_with_secrets(sample, &[]), sample);
    assert_eq!(redact_text_with_secrets(sample, &["", ""]), sample);

    // Empty secret entries mixed with real secrets must be ignored cleanly.
    let mixed = "Authorization: Bearer sk-live-9876543210 failed";
    assert_eq!(
        redact_text_with_secrets(mixed, &["", "sk-live-9876543210", ""]),
        "Authorization: Bearer [REDACTED] failed"
    );

    // Longest-first replacement must hold regardless of slice ordering.
    let text = "auth=secret-extended-token fallback=secret done";
    let expected = "auth=[REDACTED] fallback=[REDACTED] done";
    assert_eq!(
        redact_text_with_secrets(text, &["secret", "secret-extended-token"]),
        expected
    );
    assert_eq!(
        redact_text_with_secrets(text, &["secret-extended-token", "secret"]),
        expected
    );
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_5EC4_0001),
        ..ProptestConfig::default()
    })]

    /// INV-S4a: Empty secret lists (or only empty strings) leave arbitrary text verbatim.
    #[test]
    fn inv_s4_empty_secrets_preserve_text_verbatim(
        text in "[ -~\\n\\t]{0,200}"
    ) {
        prop_assert_eq!(redact_text_with_secrets(&text, &[]), text.clone());
        prop_assert_eq!(redact_text_with_secrets(&text, &["", ""]), text);
    }

    /// INV-S4b: Every occurrence of every non-empty secret is scrubbed from arbitrary log text,
    /// non-secret framing is retained, and redaction is idempotent.
    #[test]
    fn inv_s4_scrubs_all_occurrences_and_is_idempotent(
        secrets in prop::collection::vec("[a-z0-9_-]{8,32}", 1..=5),
        segments in prop::collection::vec("[A-Z .,:=|]{1,20}", 2..=6),
    ) {
        let mut log_text = String::new();
        for (i, seg) in segments.iter().enumerate() {
            log_text.push_str(seg);
            let s = &secrets[i % secrets.len()];
            log_text.push_str(s);
            if i == 0 {
                // Ensure repeated occurrences of the same secret in one message.
                log_text.push_str(" | ");
                log_text.push_str(s);
            }
        }
        log_text.push_str(" END");

        let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        let redacted = redact_text_with_secrets(&log_text, &refs);

        for s in &secrets {
            prop_assert!(
                !redacted.contains(s.as_str()),
                "redacted text still leaked secret {s:?}: {redacted:?}"
            );
        }
        prop_assert!(redacted.contains("[REDACTED]"));
        prop_assert!(redacted.ends_with(" END"));
        prop_assert_eq!(redact_text_with_secrets(&redacted, &refs), redacted);
    }

    /// INV-S4c: When one secret is a prefix of another, longest-first replacement prevents
    /// leaking the extended suffix regardless of slice order.
    #[test]
    fn inv_s4_longest_first_prevents_suffix_leak(
        base in "tok_[a-z0-9]{6,16}",
        tail in "_ext_[a-z0-9]{6,16}",
    ) {
        let extended = format!("{base}{tail}");
        let text = format!("A={extended} B={base} C={extended}");
        let expected = "A=[REDACTED] B=[REDACTED] C=[REDACTED]";

        prop_assert_eq!(
            redact_text_with_secrets(&text, &[base.as_str(), extended.as_str()]),
            expected
        );
        prop_assert_eq!(
            redact_text_with_secrets(&text, &[extended.as_str(), base.as_str()]),
            expected
        );
    }
}

// =========================================================================
// INV-S5: Safe Secret Summaries & Structural Zero-Leak JSON Serialization
// =========================================================================

#[test]
fn inv_s5_empty_and_mixed_secret_summaries_contract() {
    // Empty vault still surfaces all 5 canonical known provider keys as unconfigured.
    let empty_summaries = build_secret_summaries(&BTreeMap::new());
    assert_eq!(empty_summaries.len(), EXPECTED_KNOWN_KEYS.len());
    for (idx, expected_key) in EXPECTED_KNOWN_KEYS.iter().enumerate() {
        assert_eq!(
            empty_summaries[idx],
            SecretSummary {
                key: (*expected_key).to_owned(),
                configured: false,
                masked_hint: None,
                updated_at_utc: None,
            }
        );
    }

    // Mix of configured known keys and custom keys.
    let mut stored = BTreeMap::new();
    let openai_raw = "sk-proj-VERY_SECRET_OPENAI_VALUE_7777";
    let z_custom_raw = "custom-token-ZZZZ-9999";
    let a_custom_raw = "short77";
    stored.insert(
        "OPENAI_API_KEY".to_owned(),
        (openai_raw.to_owned(), "2026-12-01T10:00:00Z".to_owned()),
    );
    stored.insert(
        "Z_CUSTOM_KEY".to_owned(),
        (z_custom_raw.to_owned(), "2026-12-01T11:00:00Z".to_owned()),
    );
    stored.insert(
        "A_CUSTOM_KEY".to_owned(),
        (a_custom_raw.to_owned(), "2026-12-01T12:00:00Z".to_owned()),
    );

    let summaries = build_secret_summaries(&stored);
    let keys: Vec<&str> = summaries.iter().map(|s| s.key.as_str()).collect();
    assert_eq!(
        keys,
        vec![
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "GEMINI_API_KEY",
            "OPENROUTER_API_KEY",
            "DEEPSEEK_API_KEY",
            "A_CUSTOM_KEY",
            "Z_CUSTOM_KEY",
        ]
    );

    assert!(!summaries[0].configured);
    assert_eq!(summaries[0].masked_hint, None);
    assert_eq!(summaries[0].updated_at_utc, None);

    assert!(summaries[1].configured);
    assert_eq!(
        summaries[1].masked_hint,
        Some(mask_secret_value(openai_raw))
    );
    assert_eq!(
        summaries[1].updated_at_utc.as_deref(),
        Some("2026-12-01T10:00:00Z")
    );

    assert!(summaries[5].configured);
    assert_eq!(summaries[5].masked_hint.as_deref(), Some("****"));
    assert_eq!(
        summaries[5].updated_at_utc.as_deref(),
        Some("2026-12-01T12:00:00Z")
    );

    // JSON serialization must expose strictly metadata fields and never leak any raw secret.
    let json = serde_json::to_string(&summaries).expect("serialize summaries");
    for raw in [openai_raw, z_custom_raw, a_custom_raw] {
        assert!(!json.contains(raw), "JSON leaked raw secret {raw:?}");
    }
    let parsed: Value = serde_json::from_str(&json).expect("parse JSON value");
    let items = parsed.as_array().expect("JSON array");
    let expected_fields: BTreeSet<&str> = ["key", "configured", "masked_hint", "updated_at_utc"]
        .into_iter()
        .collect();
    for item in items {
        let obj = item.as_object().expect("summary JSON object");
        let actual_fields: BTreeSet<&str> = obj.keys().map(String::as_str).collect();
        assert_eq!(actual_fields, expected_fields);
    }
}

fn arb_secret_entry_value() -> impl Strategy<Value = (String, String)> {
    let secret = prop_oneof!["sk-[a-zA-Z0-9_-]{12,48}", "v[0-9]{4,7}",];
    let ts = "2026-12-0[1-9]T0[0-9]:[0-5][0-9]:[0-5][0-9]Z";
    (secret, ts)
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_5EC5_0001),
        ..ProptestConfig::default()
    })]

    /// INV-S5: Summary ordering, completeness, unset metadata, JSON round-trip,
    /// and strict non-leakage of all stored raw secret values.
    #[test]
    fn inv_s5_summaries_preserve_known_and_custom_keys_without_leaking_json(
        known_flags in prop::array::uniform5(any::<bool>()),
        known_vals in prop::array::uniform5(arb_secret_entry_value()),
        custom_entries in prop::collection::btree_map(
            "[A-Z][A-Z0-9_]{3,20}".prop_filter("exclude known provider keys", |k| {
                !EXPECTED_KNOWN_KEYS.contains(&k.as_str())
            }),
            arb_secret_entry_value(),
            0..=6
        ),
    ) {
        let mut stored: BTreeMap<String, (String, String)> = BTreeMap::new();
        for i in 0..EXPECTED_KNOWN_KEYS.len() {
            if known_flags[i] {
                stored.insert(EXPECTED_KNOWN_KEYS[i].to_owned(), known_vals[i].clone());
            }
        }
        for (k, v) in &custom_entries {
            stored.insert(k.clone(), v.clone());
        }

        let summaries = build_secret_summaries(&stored);

        // Exact cardinality: 5 known keys + all custom keys, no duplicates.
        prop_assert_eq!(summaries.len(), EXPECTED_KNOWN_KEYS.len() + custom_entries.len());

        // First 5 entries are always the canonical KNOWN_PROVIDER_SECRET_KEYS in order.
        for (idx, expected_key) in EXPECTED_KNOWN_KEYS.iter().enumerate() {
            prop_assert_eq!(summaries[idx].key.as_str(), *expected_key);
        }

        // Remaining entries are exactly the custom keys in sorted order.
        let expected_custom_keys: Vec<String> = custom_entries.keys().cloned().collect();
        let actual_custom_keys: Vec<String> = summaries[EXPECTED_KNOWN_KEYS.len()..]
            .iter()
            .map(|s| s.key.clone())
            .collect();
        prop_assert_eq!(actual_custom_keys, expected_custom_keys);

        // Every summary's fields must accurately reflect configured vs unset state.
        let mut seen_keys = BTreeSet::new();
        for summary in &summaries {
            prop_assert!(seen_keys.insert(summary.key.clone()), "duplicate summary key");
            if let Some((raw_val, updated_at)) = stored.get(&summary.key) {
                prop_assert!(summary.configured);
                let expected_mask = mask_secret_value(raw_val);
                prop_assert_eq!(
                    summary.masked_hint.as_deref(),
                    Some(expected_mask.as_str())
                );
                prop_assert_eq!(summary.updated_at_utc.as_deref(), Some(updated_at.as_str()));
            } else {
                prop_assert!(!summary.configured);
                prop_assert_eq!(&summary.masked_hint, &None);
                prop_assert_eq!(&summary.updated_at_utc, &None);
            }
        }

        // Serialized JSON must round-trip cleanly and NEVER contain any raw secret value.
        let json = serde_json::to_string(&summaries).expect("serialize summaries");
        let roundtrip: Vec<SecretSummary> =
            serde_json::from_str(&json).expect("deserialize summaries");
        prop_assert_eq!(&roundtrip, &summaries);

        for (raw_val, _) in stored.values() {
            prop_assert!(
                !json.contains(raw_val.as_str()),
                "serialized summary JSON leaked raw secret value"
            );
        }
    }
}
