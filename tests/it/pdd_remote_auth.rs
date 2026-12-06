//! Locked PDD invariant & seeded property proof suite for Ticket T4:
//! Secure Remote Phone Access (`campaign-t4-ticket-4-secure-remote-phone`).
//!
//! Invariants:
//! - INV-R1: `constant_time_eq(a, b) == (a == b)` across arbitrary byte slices.
//! - INV-R2: `is_loopback_ip` strictly classifies loopback (`127.0.0.0/8`, `::1`,
//!   `[::1]`, expanded IPv6 loopback, `::ffff:127.0.0.0/8`) and rejects all
//!   non-loopback IPs, hostnames, ports, lists, and malformed strings.
//! - INV-R3: `hmac_sha256` matches RFC 4231 test vectors (including >64-byte keys);
//!   `mint_session_token` + `verify_session_token` use canonical HMAC-SHA256 tokens
//!   (`v1.<issued_at>.<hex>`), enforce server-side expiration (`now <= issued_at + max_age`)
//!   and forward clock-skew bounds (`issued_at <= now + MAX_SESSION_CLOCK_SKEW_SECS`),
//!   never leak raw secrets, and fail closed on wrong secret, tamper, or empty secret.
//! - INV-R4: `consume_pairing_token` succeeds at most once for a valid unexpired token,
//!   flips only the matched record to `used = true`, rejects immediate replay, and fails
//!   closed on expired (`now > expires_at`), already-used, empty, or wrong tokens.
//! - INV-R5: `build_session_cookie_header` + `extract_cookie_value` round-trip and
//!   always emit `HttpOnly`, `SameSite=Lax`, `Path=/`, `Max-Age=<n>`, and `Secure` iff
//!   `secure == true`; `extract_bearer_token` strictly parses `Bearer` headers.
//! - INV-R6: `authorize_remote_request` enforces the fail-closed authorization matrix
//!   across loopback bypass, public routes, protected API/WS/run routes, cookie/bearer
//!   auth, server-side session expiration/skew, path-prefix spoofing, and empty-secret
//!   fail-closed behavior.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "PDD invariant suite assertions use direct checks and comprehensive cases"
)]

use std::fmt::Write as _;

use proptest::prelude::*;
use proptest::test_runner::RngSeed;

use swarm_runner::core::remote_auth::{
    DEFAULT_PAIR_TTL_SECS, DEFAULT_SESSION_MAX_AGE_SECS, MAX_SESSION_CLOCK_SKEW_SECS,
    PairingTokenRecord, RemoteAuthDecision, SESSION_COOKIE_NAME, authorize_remote_request,
    build_session_cookie_header, constant_time_eq, consume_pairing_token, extract_bearer_token,
    extract_cookie_value, hmac_sha256, is_loopback_ip, mint_session_token, verify_session_token,
};

// =========================================================================
// Shared Generators & Helpers
// =========================================================================

fn arb_non_empty_secret() -> impl Strategy<Value = String> {
    "[a-zA-Z0-9_\\-]{8,48}"
}

fn arb_url_safe_token() -> impl Strategy<Value = String> {
    "[a-zA-Z0-9_\\-.]{1,64}"
}

fn arb_non_loopback_ipv4() -> impl Strategy<Value = String> {
    (0u8..=255, 0u8..=255, 0u8..=255, 0u8..=255)
        .prop_filter("exclude 127.0.0.0/8", |(a, _, _, _)| *a != 127)
        .prop_map(|(a, b, c, d)| format!("{a}.{b}.{c}.{d}"))
}

fn arb_loopback_ip() -> impl Strategy<Value = String> {
    prop_oneof![
        (0u8..=255, 0u8..=255, 0u8..=255).prop_map(|(b, c, d)| format!("127.{b}.{c}.{d}")),
        (0u8..=255, 0u8..=255, 0u8..=255).prop_map(|(b, c, d)| format!("::ffff:127.{b}.{c}.{d}")),
        (0u8..=255, 0u8..=255, 0u8..=255).prop_map(|(b, c, d)| format!("::FFFF:127.{b}.{c}.{d}")),
        (0u8..=255, 0u8..=255, 0u8..=255).prop_map(|(b, c, d)| format!("[::ffff:127.{b}.{c}.{d}]")),
        Just("::1".to_owned()),
        Just("[::1]".to_owned()),
        Just("0:0:0:0:0:0:0:1".to_owned()),
        Just("0000:0000:0000:0000:0000:0000:0000:0001".to_owned()),
        Just("[0:0:0:0:0:0:0:1]".to_owned()),
    ]
}

fn arb_protected_path() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("/api/repos".to_owned()),
        Just("/api/settings/secrets".to_owned()),
        Just("/ws".to_owned()),
        Just("/runs/r1/run1/board".to_owned()),
        Just("/runs/r1/run1/ws".to_owned()),
        "[a-z0-9_-]{1,16}".prop_map(|seg| format!("/api/{seg}")),
        ("[a-z0-9_-]{1,12}", "[a-z0-9_-]{1,12}")
            .prop_map(|(repo, run)| format!("/runs/{repo}/{run}/board")),
    ]
}

fn is_url_safe_token(tok: &str) -> bool {
    !tok.is_empty()
        && tok
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~'))
}

fn to_lower_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

// =========================================================================
// Contract Constants & Serialization Smoke
// =========================================================================

#[test]
fn constants_and_record_serde_contract() {
    assert_eq!(SESSION_COOKIE_NAME, "swarm_session");
    assert_eq!(DEFAULT_PAIR_TTL_SECS, 600);
    assert_eq!(DEFAULT_SESSION_MAX_AGE_SECS, 60 * 60 * 24 * 30);
    assert_eq!(MAX_SESSION_CLOCK_SKEW_SECS, 60);

    let record = PairingTokenRecord {
        token: "pair-tok-123".to_owned(),
        created_at_epoch_secs: 1_700_000_000,
        expires_at_epoch_secs: 1_700_000_600,
        used: false,
    };
    let json = serde_json::to_string(&record).expect("serialize PairingTokenRecord");
    let roundtrip: PairingTokenRecord =
        serde_json::from_str(&json).expect("deserialize PairingTokenRecord");
    assert_eq!(roundtrip, record);

    let decisions = [
        RemoteAuthDecision::AllowLoopback,
        RemoteAuthDecision::AllowPublicRoute,
        RemoteAuthDecision::AllowAuthenticated,
        RemoteAuthDecision::DenyUnauthorized,
    ];
    for i in 0..decisions.len() {
        for j in (i + 1)..decisions.len() {
            assert_ne!(decisions[i], decisions[j]);
        }
    }
}

// =========================================================================
// INV-R1: Constant-Time Byte Slice Equality
// =========================================================================

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_0004_0001),
        ..ProptestConfig::default()
    })]

    /// INV-R1: `constant_time_eq(a, b)` equals `a == b` for arbitrary slices,
    /// preserves reflexivity, symmetry, single-bit sensitivity, and length sensitivity.
    #[test]
    fn inv_r1_constant_time_eq_universal(
        a in proptest::collection::vec(any::<u8>(), 0..96),
        b in proptest::collection::vec(any::<u8>(), 0..96),
        flip_idx in any::<usize>(),
        bit_pos in 0u8..8,
        extra in proptest::collection::vec(any::<u8>(), 1..16),
    ) {
        prop_assert_eq!(constant_time_eq(&a, &b), a == b);
        prop_assert_eq!(constant_time_eq(&a, &b), constant_time_eq(&b, &a));
        prop_assert!(constant_time_eq(&a, &a));

        if !a.is_empty() {
            let mut mutated = a.clone();
            let idx = flip_idx % mutated.len();
            mutated[idx] ^= 1u8 << bit_pos;
            prop_assert!(!constant_time_eq(&a, &mutated));
            prop_assert!(!constant_time_eq(&mutated, &a));
        }

        let mut extended = a.clone();
        extended.extend_from_slice(&extra);
        prop_assert!(!constant_time_eq(&a, &extended));
        prop_assert!(!constant_time_eq(&extended, &a));
    }
}

#[test]
fn inv_r1_constant_time_eq_edge_cases() {
    assert!(constant_time_eq(&[], &[]));
    assert!(!constant_time_eq(&[], &[0]));
    assert!(!constant_time_eq(&[0], &[]));
    assert!(constant_time_eq(b"swarm-secret-key", b"swarm-secret-key"));
    assert!(!constant_time_eq(b"swarm-secret-key", b"swarm-secret-kez"));
    assert!(!constant_time_eq(b"swarm-secret-key", b"Swarm-secret-key"));
    assert!(!constant_time_eq(b"short", b"short\0"));
}

// =========================================================================
// INV-R2: Strict Loopback IP Classification
// =========================================================================

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_0004_0002),
        ..ProptestConfig::default()
    })]

    /// INV-R2a: All IPv4 `127.0.0.0/8`, IPv6 loopback variants, and
    /// IPv4-mapped IPv6 `::ffff:127.0.0.0/8` MUST classify as loopback.
    #[test]
    fn inv_r2_accepts_all_loopback_ips(ip in arb_loopback_ip()) {
        prop_assert!(is_loopback_ip(&ip), "expected loopback for `{ip}`");
    }

    /// INV-R2b: All non-127 IPv4 addresses and IPv4-mapped IPv6 non-127
    /// addresses MUST be rejected as non-loopback.
    #[test]
    fn inv_r2_rejects_non_loopback_ipv4_and_mapped(ip in arb_non_loopback_ipv4()) {
        prop_assert!(!is_loopback_ip(&ip), "expected non-loopback for `{ip}`");
        let mapped_lower = format!("::ffff:{ip}");
        let mapped_upper = format!("::FFFF:{ip}");
        let mapped_bracket = format!("[::ffff:{ip}]");
        prop_assert!(!is_loopback_ip(&mapped_lower), "expected non-loopback for `{mapped_lower}`");
        prop_assert!(!is_loopback_ip(&mapped_upper), "expected non-loopback for `{mapped_upper}`");
        prop_assert!(!is_loopback_ip(&mapped_bracket), "expected non-loopback for `{mapped_bracket}`");
    }
}

#[test]
fn inv_r2_loopback_explicit_boundary_cases() {
    let accepted = [
        "127.0.0.1",
        "127.0.0.0",
        "127.255.255.255",
        "127.42.13.7",
        "::1",
        "[::1]",
        "0:0:0:0:0:0:0:1",
        "0000:0000:0000:0000:0000:0000:0000:0001",
        "[0:0:0:0:0:0:0:1]",
        "::ffff:127.0.0.1",
        "::FFFF:127.0.0.1",
        "[::ffff:127.0.0.1]",
    ];
    for ip in accepted {
        assert!(is_loopback_ip(ip), "expected loopback for `{ip}`");
    }

    let rejected = [
        "0.0.0.0",
        "10.0.0.1",
        "172.16.0.1",
        "192.168.1.1",
        "192.168.1.5",
        "100.64.0.1",
        "100.64.1.2",
        "126.255.255.255",
        "128.0.0.0",
        "8.8.8.8",
        "255.255.255.255",
        "::",
        "::2",
        "[::2]",
        "fe80::1",
        "fd7a:115c:a1e0::1",
        "2001:db8::1",
        "::ffff:192.168.1.1",
        "::ffff:100.64.0.1",
        "localhost",
        "LOCALHOST",
        "",
        "   ",
        "127.0.0.256",
        "127.256.0.1",
        "127.0.0",
        "127.0.0.1.1",
        "127.0.0.1:8787",
        "127.0.0.1/8",
        "127.0.0.1, 192.168.1.1",
        "http://127.0.0.1",
        "[::1",
        "::1]",
        "::1:1",
        "127.a.b.c",
        "not-an-ip",
    ];
    for ip in rejected {
        assert!(!is_loopback_ip(ip), "expected non-loopback for `{ip}`");
    }
}

// =========================================================================
// INV-R3: RFC 4231 HMAC-SHA256 & Server-Expiring Signed Session Tokens
// =========================================================================

#[test]
fn inv_r3_hmac_sha256_rfc4231_and_token_known_answers() {
    // RFC 4231 Test Case 1
    let tc1 = hmac_sha256(&[0x0b; 20], b"Hi There");
    assert_eq!(
        to_lower_hex(&tc1),
        "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
    );

    // RFC 4231 Test Case 2
    let tc2 = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
    assert_eq!(
        to_lower_hex(&tc2),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );

    // RFC 4231 Test Case 3
    let tc3 = hmac_sha256(&[0xaa; 20], &[0xdd; 50]);
    assert_eq!(
        to_lower_hex(&tc3),
        "773ea91e36800e46854db8ebd09181a72959098b3ef8c122d9635514ced565fe"
    );

    // RFC 4231 Test Case 6 (key > 64-byte SHA-256 block size; must hash key first)
    let tc6 = hmac_sha256(
        &[0xaa; 131],
        b"Test Using Larger Than Block-Size Key - Hash Key First",
    );
    assert_eq!(
        to_lower_hex(&tc6),
        "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
    );

    // Canonical session token known-answer vector:
    // v1.<issued_at>.<hex(HMAC-SHA256("key", "v1.1700000000"))>
    let expected_token =
        "v1.1700000000.aa12b48b9a8d2c058c25650ea0f03899f829c9efd320e92175a1669e46856440";
    let minted = mint_session_token("key", 1_700_000_000);
    assert_eq!(minted, expected_token);
    assert!(verify_session_token(
        &minted,
        "key",
        1_700_000_000,
        DEFAULT_SESSION_MAX_AGE_SECS
    ));
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 200,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_0004_0003),
        ..ProptestConfig::default()
    })]

    /// INV-R3: Mint + verify round-trips deterministically with canonical
    /// HMAC-SHA256 binding for any non-empty secret, enforces server-side
    /// expiry and clock-skew bounds, never embeds raw secrets, and fails
    /// closed on wrong secret, tamper, truncation, extension, or empty secret.
    #[test]
    fn inv_r3_session_token_crypto_laws(
        secret in arb_non_empty_secret(),
        other_secret in arb_non_empty_secret(),
        issued_at in 1000u64..2_000_000_000,
        other_ts in 1000u64..2_000_000_000,
        max_age in 1u64..DEFAULT_SESSION_MAX_AGE_SECS,
        elapsed_raw in 0u64..=DEFAULT_SESSION_MAX_AGE_SECS,
        tamper_pos in any::<usize>(),
    ) {
        prop_assume!(secret != other_secret);
        prop_assume!(issued_at != other_ts);

        let now = issued_at + (elapsed_raw % (max_age + 1));

        let token = mint_session_token(&secret, issued_at);
        let token_repeat = mint_session_token(&secret, issued_at);
        prop_assert_eq!(&token, &token_repeat, "mint must be deterministic");
        prop_assert!(is_url_safe_token(&token), "token `{token}` must be URL-safe");
        prop_assert!(
            !token.contains(&secret),
            "signed token must never embed raw secret"
        );

        // Token must exactly match canonical HMAC-SHA256 encoding
        let payload = format!("v1.{issued_at}");
        let expected_mac = to_lower_hex(&hmac_sha256(secret.as_bytes(), payload.as_bytes()));
        let expected_canonical = format!("{payload}.{expected_mac}");
        prop_assert_eq!(&token, &expected_canonical);

        // Valid within [issued_at - skew, issued_at + max_age]
        prop_assert!(verify_session_token(&token, &secret, now, max_age));
        prop_assert!(verify_session_token(
            &token,
            &secret,
            issued_at + max_age,
            max_age
        ));
        prop_assert!(verify_session_token(
            &token,
            &secret,
            issued_at - MAX_SESSION_CLOCK_SKEW_SECS,
            max_age
        ));

        // Server-side expiry & future clock-skew rejection
        prop_assert!(!verify_session_token(
            &token,
            &secret,
            issued_at + max_age + 1,
            max_age
        ));
        prop_assert!(!verify_session_token(
            &token,
            &secret,
            issued_at - MAX_SESSION_CLOCK_SKEW_SECS - 1,
            max_age
        ));

        // Wrong secret fails closed & produces distinct token
        prop_assert!(!verify_session_token(&token, &other_secret, now, max_age));
        let token_other_secret = mint_session_token(&other_secret, issued_at);
        prop_assert_ne!(&token, &token_other_secret);

        // Distinct timestamps produce distinct tokens
        let token_other_ts = mint_session_token(&secret, other_ts);
        prop_assert_ne!(&token, &token_other_ts);
        prop_assert!(verify_session_token(&token_other_ts, &secret, other_ts, max_age));

        // Empty secret, empty token, or raw secret always fail closed
        prop_assert!(!verify_session_token(&token, "", now, max_age));
        prop_assert!(!verify_session_token("", &secret, now, max_age));
        prop_assert!(!verify_session_token(&secret, &secret, now, max_age));

        // Single-character tamper at any position MUST fail verification
        let mut bytes = token.as_bytes().to_vec();
        let idx = tamper_pos % bytes.len();
        bytes[idx] = if bytes[idx] == b'0' { b'f' } else { b'0' };
        let tampered = String::from_utf8(bytes).expect("ASCII token bytes");
        prop_assert_ne!(&tampered, &token);
        prop_assert!(
            !verify_session_token(&tampered, &secret, now, max_age),
            "tampered token `{tampered}` at idx {idx} must fail verification"
        );

        // Truncation and suffix extension MUST fail verification
        if token.len() > 1 {
            prop_assert!(!verify_session_token(
                &token[..token.len() - 1],
                &secret,
                now,
                max_age
            ));
            prop_assert!(!verify_session_token(&token[1..], &secret, now, max_age));
        }
        let extended = format!("{token}0");
        prop_assert!(!verify_session_token(&extended, &secret, now, max_age));
    }
}

#[test]
fn inv_r3_session_expiry_skew_and_malformed_boundaries() {
    let secret = "real-secret-value-2026";
    let issued_at = 1_700_000_000u64;
    let max_age = DEFAULT_SESSION_MAX_AGE_SECS;
    let token = mint_session_token(secret, issued_at);

    // Exact expiration boundary: now == issued_at + max_age passes; +1 fails
    assert!(verify_session_token(&token, secret, issued_at, max_age));
    assert!(verify_session_token(
        &token,
        secret,
        issued_at + max_age,
        max_age
    ));
    assert!(!verify_session_token(
        &token,
        secret,
        issued_at + max_age + 1,
        max_age
    ));

    // Exact clock-skew boundary: issued_at == now + 60 passes; +61 fails
    assert!(verify_session_token(
        &token,
        secret,
        issued_at - MAX_SESSION_CLOCK_SKEW_SECS,
        max_age
    ));
    assert!(!verify_session_token(
        &token,
        secret,
        issued_at - MAX_SESSION_CLOCK_SKEW_SECS - 1,
        max_age
    ));

    // Far-future minted token fails closed against current server time
    let future_token = mint_session_token(secret, 4_000_000_000);
    assert!(!verify_session_token(
        &future_token,
        secret,
        issued_at,
        max_age
    ));

    // Zero max_age allows exact issued_at only and rejects +1s
    assert!(verify_session_token(&token, secret, issued_at, 0));
    assert!(!verify_session_token(&token, secret, issued_at + 1, 0));

    // Empty secret and malformed tokens always fail closed
    let forged = mint_session_token("", issued_at);
    assert!(!verify_session_token(&forged, "", issued_at, max_age));
    assert!(!verify_session_token("", "", issued_at, max_age));
    assert!(!verify_session_token(
        "v1.0.deadbeef",
        "",
        issued_at,
        max_age
    ));
    assert!(!verify_session_token(
        "not-a-valid-token",
        secret,
        issued_at,
        max_age
    ));
    assert!(!verify_session_token(
        &token.replacen("v1.", "v2.", 1),
        secret,
        issued_at,
        max_age
    ));
    assert!(!verify_session_token(
        &token.to_uppercase(),
        secret,
        issued_at,
        max_age
    ));
}

// =========================================================================
// INV-R4: One-Time Pairing Token Consumption
// =========================================================================

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 200,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_0004_0004),
        ..ProptestConfig::default()
    })]

    /// INV-R4a: A valid, unused, unexpired pairing token succeeds ONCE, marks
    /// only that record `used = true`, rejects immediate replay, and preserves
    /// all sibling records untouched.
    #[test]
    fn inv_r4_single_use_and_isolation(
        tok_a in arb_url_safe_token(),
        tok_b in arb_url_safe_token(),
        tok_c in arb_url_safe_token(),
        wrong_tok in arb_url_safe_token(),
        created in 0u64..1_000_000_000,
        ttl in 0u64..100_000,
        offset_frac in 0u64..=100_000,
    ) {
        prop_assume!(tok_a != tok_b && tok_b != tok_c && tok_a != tok_c);
        prop_assume!(wrong_tok != tok_a && wrong_tok != tok_b && wrong_tok != tok_c);

        let expires = created + ttl;
        let now = created + if ttl == 0 { 0 } else { offset_frac % (ttl + 1) };

        let mut records = vec![
            PairingTokenRecord {
                token: tok_a.clone(),
                created_at_epoch_secs: created,
                expires_at_epoch_secs: expires,
                used: false,
            },
            PairingTokenRecord {
                token: tok_b.clone(),
                created_at_epoch_secs: created,
                expires_at_epoch_secs: expires,
                used: false,
            },
            PairingTokenRecord {
                token: tok_c.clone(),
                created_at_epoch_secs: created,
                expires_at_epoch_secs: expires,
                used: false,
            },
        ];

        // Wrong token and empty token fail closed without mutating state
        let snapshot_before = records.clone();
        prop_assert!(!consume_pairing_token(&mut records, &wrong_tok, now));
        prop_assert!(!consume_pairing_token(&mut records, "", now));
        prop_assert_eq!(&records, &snapshot_before);

        // First valid consumption succeeds and flips ONLY records[1].used
        prop_assert!(consume_pairing_token(&mut records, &tok_b, now));
        prop_assert!(!records[0].used);
        prop_assert!(records[1].used);
        prop_assert!(!records[2].used);

        // Immediate replay (and earlier timestamp replay) MUST fail closed
        prop_assert!(!consume_pairing_token(&mut records, &tok_b, now));
        prop_assert!(!consume_pairing_token(&mut records, &tok_b, created));

        // Sibling tokens remain independently consumable once each
        prop_assert!(consume_pairing_token(&mut records, &tok_a, now));
        prop_assert!(!consume_pairing_token(&mut records, &tok_a, now));
        prop_assert!(consume_pairing_token(&mut records, &tok_c, expires));
        prop_assert!(!consume_pairing_token(&mut records, &tok_c, expires));
    }

    /// INV-R4b: Expired tokens (`now > expires_at`) MUST be rejected fail-closed
    /// without marking the record used.
    #[test]
    fn inv_r4_expired_token_rejected(
        tok in arb_url_safe_token(),
        created in 0u64..1_000_000_000,
        ttl in 0u64..100_000,
        overdue in 1u64..100_000,
    ) {
        let expires = created + ttl;
        let now = expires + overdue;

        let mut records = vec![PairingTokenRecord {
            token: tok.clone(),
            created_at_epoch_secs: created,
            expires_at_epoch_secs: expires,
            used: false,
        }];
        let before = records.clone();
        prop_assert!(!consume_pairing_token(&mut records, &tok, now));
        prop_assert_eq!(records, before);
    }
}

#[test]
fn inv_r4_pairing_token_edge_cases() {
    // Empty slice fails closed
    let mut empty: Vec<PairingTokenRecord> = Vec::new();
    assert!(!consume_pairing_token(&mut empty, "any-token", 100));

    // Empty token string in record MUST still fail closed for empty candidate
    let mut bad_rec = vec![PairingTokenRecord {
        token: String::new(),
        created_at_epoch_secs: 0,
        expires_at_epoch_secs: 1000,
        used: false,
    }];
    assert!(!consume_pairing_token(&mut bad_rec, "", 500));

    // Exact boundary: now == expires_at succeeds, now == expires_at + 1 fails
    let mut boundary_ok = vec![PairingTokenRecord {
        token: "boundary-tok".to_owned(),
        created_at_epoch_secs: 100,
        expires_at_epoch_secs: 700,
        used: false,
    }];
    assert!(consume_pairing_token(&mut boundary_ok, "boundary-tok", 700));
    assert!(boundary_ok[0].used);

    let mut boundary_exp = vec![PairingTokenRecord {
        token: "boundary-tok".to_owned(),
        created_at_epoch_secs: 100,
        expires_at_epoch_secs: 700,
        used: false,
    }];
    assert!(!consume_pairing_token(
        &mut boundary_exp,
        "boundary-tok",
        701
    ));
    assert!(!boundary_exp[0].used);

    // Pre-used token fails closed
    let mut pre_used = vec![PairingTokenRecord {
        token: "used-tok".to_owned(),
        created_at_epoch_secs: 100,
        expires_at_epoch_secs: 700,
        used: true,
    }];
    assert!(!consume_pairing_token(&mut pre_used, "used-tok", 200));

    // Skips expired/used distractors and consumes valid target
    let mut mixed = vec![
        PairingTokenRecord {
            token: "old-used".to_owned(),
            created_at_epoch_secs: 10,
            expires_at_epoch_secs: 900,
            used: true,
        },
        PairingTokenRecord {
            token: "old-expired".to_owned(),
            created_at_epoch_secs: 10,
            expires_at_epoch_secs: 50,
            used: false,
        },
        PairingTokenRecord {
            token: "fresh-valid".to_owned(),
            created_at_epoch_secs: 100,
            expires_at_epoch_secs: 700,
            used: false,
        },
    ];
    assert!(consume_pairing_token(&mut mixed, "fresh-valid", 200));
    assert!(mixed[2].used);
    assert!(!consume_pairing_token(&mut mixed, "fresh-valid", 200));
}

// =========================================================================
// INV-R5: Cookie Builder, Cookie Parser, and Bearer Token Extraction
// =========================================================================

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 200,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_0004_0005),
        ..ProptestConfig::default()
    })]

    /// INV-R5a: `build_session_cookie_header` emits required hardening attributes,
    /// toggles `Secure` iff `secure == true`, and round-trips through `extract_cookie_value`.
    #[test]
    fn inv_r5_cookie_header_and_extraction(
        token in arb_url_safe_token(),
        secure in any::<bool>(),
        max_age in 0u64..100_000_000,
    ) {
        let header = build_session_cookie_header(&token, secure, max_age);
        let parts: Vec<&str> = header.split(';').map(str::trim).collect();

        let expected_pair = format!("{SESSION_COOKIE_NAME}={token}");
        let expected_max_age = format!("Max-Age={max_age}");

        prop_assert_eq!(parts.first().copied(), Some(expected_pair.as_str()));
        prop_assert!(parts.contains(&"HttpOnly"), "missing HttpOnly in `{header}`");
        prop_assert!(parts.contains(&"SameSite=Lax"), "missing SameSite=Lax in `{header}`");
        prop_assert!(parts.contains(&"Path=/"), "missing Path=/ in `{header}`");
        prop_assert!(
            parts.contains(&expected_max_age.as_str()),
            "missing `{expected_max_age}` in `{header}`"
        );
        prop_assert_eq!(
            parts.contains(&"Secure"),
            secure,
            "Secure flag mismatch for secure={} in `{}`",
            secure,
            header
        );

        // Direct round-trip from Set-Cookie header
        prop_assert_eq!(
            extract_cookie_value(&header, SESSION_COOKIE_NAME),
            Some(token.as_str())
        );

        // Multi-cookie browser request header in first, middle, and last positions
        let multi_mid = format!("theme=dark; {SESSION_COOKIE_NAME}={token}; lang=en");
        let multi_end = format!("not_{SESSION_COOKIE_NAME}=evil;{SESSION_COOKIE_NAME}={token}");
        let multi_start = format!("{SESSION_COOKIE_NAME}={token}; {SESSION_COOKIE_NAME}_extra=evil");
        prop_assert_eq!(
            extract_cookie_value(&multi_mid, SESSION_COOKIE_NAME),
            Some(token.as_str())
        );
        prop_assert_eq!(
            extract_cookie_value(&multi_end, SESSION_COOKIE_NAME),
            Some(token.as_str())
        );
        prop_assert_eq!(
            extract_cookie_value(&multi_start, SESSION_COOKIE_NAME),
            Some(token.as_str())
        );

        // Prefix/suffix name spoofing MUST NOT match
        let spoofed = format!("not_{SESSION_COOKIE_NAME}={token}; {SESSION_COOKIE_NAME}_2={token}");
        prop_assert_eq!(extract_cookie_value(&spoofed, SESSION_COOKIE_NAME), None);
    }

    /// INV-R5b: `extract_bearer_token` extracts non-empty tokens after `Bearer`
    /// and rejects non-Bearer schemes or malformed headers.
    #[test]
    fn inv_r5_bearer_token_extraction(token in arb_url_safe_token()) {
        let std_hdr = format!("Bearer {token}");
        let lower_hdr = format!("bearer {token}");
        let basic_hdr = format!("Basic {token}");
        let glued_hdr = format!("Bearer{token}");

        prop_assert_eq!(extract_bearer_token(&std_hdr), Some(token.as_str()));
        prop_assert_eq!(extract_bearer_token(&lower_hdr), Some(token.as_str()));
        prop_assert_eq!(extract_bearer_token(&basic_hdr), None);
        prop_assert_eq!(extract_bearer_token(&glued_hdr), None);
    }
}

#[test]
fn inv_r5_cookie_and_bearer_edge_cases() {
    assert_eq!(extract_cookie_value("", SESSION_COOKIE_NAME), None);
    assert_eq!(extract_cookie_value("swarm_session=abc", ""), None);
    assert_eq!(
        extract_cookie_value("swarm_session; other=1", SESSION_COOKIE_NAME),
        None
    );
    assert_eq!(extract_cookie_value("tok=abc==", "tok"), Some("abc=="));

    assert_eq!(extract_bearer_token(""), None);
    assert_eq!(extract_bearer_token("Bearer "), None);
    assert_eq!(extract_bearer_token("Bearer    "), None);
    assert_eq!(extract_bearer_token("Basic dXNlcjpwYXNz"), None);
    assert_eq!(extract_bearer_token("Token secret123"), None);
}

// =========================================================================
// INV-R6: Fail-Closed Remote Authorization Matrix
// =========================================================================

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 200,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_0004_0006),
        ..ProptestConfig::default()
    })]

    /// INV-R6a: Loopback peers and `remote_enabled = false` bypass auth seamlessly.
    #[test]
    fn inv_r6_loopback_and_disabled_remote_bypass(
        loopback_ip in arb_loopback_ip(),
        remote_ip in arb_non_loopback_ipv4(),
        path in arb_protected_path(),
        secret in arb_non_empty_secret(),
        now in 1000u64..2_000_000_000,
    ) {
        prop_assert_eq!(
            authorize_remote_request(
                &loopback_ip,
                true,
                None,
                None,
                &secret,
                &path,
                now,
                DEFAULT_SESSION_MAX_AGE_SECS
            ),
            RemoteAuthDecision::AllowLoopback
        );
        prop_assert_eq!(
            authorize_remote_request(
                &remote_ip,
                false,
                None,
                None,
                &secret,
                &path,
                now,
                DEFAULT_SESSION_MAX_AGE_SECS
            ),
            RemoteAuthDecision::AllowLoopback
        );
    }

    /// INV-R6b: Non-loopback requests with `remote_enabled = true` on protected
    /// routes are strictly `DenyUnauthorized` without valid unexpired credentials,
    /// and `AllowAuthenticated` ONLY with a valid unexpired signed session cookie,
    /// valid unexpired signed session bearer, or constant-time matching non-empty
    /// raw bearer secret.
    #[test]
    fn inv_r6_non_loopback_protected_matrix(
        remote_ip in arb_non_loopback_ipv4(),
        path in arb_protected_path(),
        secret in arb_non_empty_secret(),
        wrong_secret in arb_non_empty_secret(),
        issued_at in 1000u64..2_000_000_000,
        max_age in 1u64..DEFAULT_SESSION_MAX_AGE_SECS,
        elapsed_raw in 0u64..=DEFAULT_SESSION_MAX_AGE_SECS,
    ) {
        prop_assume!(secret != wrong_secret);

        let now = issued_at + (elapsed_raw % (max_age + 1));
        let valid_tok = mint_session_token(&secret, issued_at);
        let wrong_tok = mint_session_token(&wrong_secret, issued_at);

        let valid_cookie = format!("other=1; {SESSION_COOKIE_NAME}={valid_tok}");
        let wrong_cookie = format!("{SESSION_COOKIE_NAME}={wrong_tok}");
        let raw_secret_cookie = format!("{SESSION_COOKIE_NAME}={secret}");
        let valid_bearer_tok = format!("Bearer {valid_tok}");
        let valid_bearer_secret = format!("Bearer {secret}");
        let wrong_bearer = format!("Bearer {wrong_tok}");

        // Unauthenticated -> DenyUnauthorized
        prop_assert_eq!(
            authorize_remote_request(&remote_ip, true, None, None, &secret, &path, now, max_age),
            RemoteAuthDecision::DenyUnauthorized
        );

        // Wrong credentials -> DenyUnauthorized
        prop_assert_eq!(
            authorize_remote_request(
                &remote_ip,
                true,
                Some(&wrong_cookie),
                None,
                &secret,
                &path,
                now,
                max_age
            ),
            RemoteAuthDecision::DenyUnauthorized
        );
        prop_assert_eq!(
            authorize_remote_request(
                &remote_ip,
                true,
                None,
                Some(&wrong_bearer),
                &secret,
                &path,
                now,
                max_age
            ),
            RemoteAuthDecision::DenyUnauthorized
        );

        // Raw secret stuffed into session cookie (unsigned!) -> DenyUnauthorized
        prop_assert_eq!(
            authorize_remote_request(
                &remote_ip,
                true,
                Some(&raw_secret_cookie),
                None,
                &secret,
                &path,
                now,
                max_age
            ),
            RemoteAuthDecision::DenyUnauthorized
        );

        // Empty expected_secret -> fail-closed DenyUnauthorized even with headers
        prop_assert_eq!(
            authorize_remote_request(
                &remote_ip,
                true,
                Some(&valid_cookie),
                Some(&valid_bearer_tok),
                "",
                &path,
                now,
                max_age
            ),
            RemoteAuthDecision::DenyUnauthorized
        );

        // Valid signed cookie -> AllowAuthenticated (including exact expiry edge)
        prop_assert_eq!(
            authorize_remote_request(
                &remote_ip,
                true,
                Some(&valid_cookie),
                None,
                &secret,
                &path,
                now,
                max_age
            ),
            RemoteAuthDecision::AllowAuthenticated
        );
        prop_assert_eq!(
            authorize_remote_request(
                &remote_ip,
                true,
                Some(&valid_cookie),
                None,
                &secret,
                &path,
                issued_at + max_age,
                max_age
            ),
            RemoteAuthDecision::AllowAuthenticated
        );

        // Expired signed cookie & bearer (+1s past max_age) -> DenyUnauthorized
        prop_assert_eq!(
            authorize_remote_request(
                &remote_ip,
                true,
                Some(&valid_cookie),
                None,
                &secret,
                &path,
                issued_at + max_age + 1,
                max_age
            ),
            RemoteAuthDecision::DenyUnauthorized
        );
        prop_assert_eq!(
            authorize_remote_request(
                &remote_ip,
                true,
                None,
                Some(&valid_bearer_tok),
                &secret,
                &path,
                issued_at + max_age + 1,
                max_age
            ),
            RemoteAuthDecision::DenyUnauthorized
        );

        // Future-dated signed cookie beyond clock skew -> DenyUnauthorized
        prop_assert_eq!(
            authorize_remote_request(
                &remote_ip,
                true,
                Some(&valid_cookie),
                None,
                &secret,
                &path,
                issued_at - MAX_SESSION_CLOCK_SKEW_SECS - 1,
                max_age
            ),
            RemoteAuthDecision::DenyUnauthorized
        );

        // Valid signed bearer -> AllowAuthenticated
        prop_assert_eq!(
            authorize_remote_request(
                &remote_ip,
                true,
                None,
                Some(&valid_bearer_tok),
                &secret,
                &path,
                now,
                max_age
            ),
            RemoteAuthDecision::AllowAuthenticated
        );

        // Valid raw bearer secret -> AllowAuthenticated
        prop_assert_eq!(
            authorize_remote_request(
                &remote_ip,
                true,
                None,
                Some(&valid_bearer_secret),
                &secret,
                &path,
                now,
                max_age
            ),
            RemoteAuthDecision::AllowAuthenticated
        );

        // Either valid cookie OR valid bearer succeeds even if the other is invalid
        prop_assert_eq!(
            authorize_remote_request(
                &remote_ip,
                true,
                Some(&valid_cookie),
                Some(&wrong_bearer),
                &secret,
                &path,
                now,
                max_age
            ),
            RemoteAuthDecision::AllowAuthenticated
        );
        prop_assert_eq!(
            authorize_remote_request(
                &remote_ip,
                true,
                Some(&wrong_cookie),
                Some(&valid_bearer_tok),
                &secret,
                &path,
                now,
                max_age
            ),
            RemoteAuthDecision::AllowAuthenticated
        );
    }
}

#[test]
fn inv_r6_public_routes_expiry_and_spoof_resistance() {
    let secret = "super-secret-remote-key-2026";
    let remote_ip = "100.64.1.2";
    let issued_at = 1_700_000_000u64;
    let max_age = DEFAULT_SESSION_MAX_AGE_SECS;

    // Explicit public routes allow unauthenticated remote access
    for public_path in ["/", "/health", "/pair", "/api/pair", "/pair?code=abc123"] {
        assert_eq!(
            authorize_remote_request(
                remote_ip,
                true,
                None,
                None,
                secret,
                public_path,
                issued_at,
                max_age
            ),
            RemoteAuthDecision::AllowPublicRoute,
            "expected AllowPublicRoute for `{public_path}`"
        );
    }

    // Protected routes + path-prefix spoofing attempts MUST be DenyUnauthorized
    let protected_and_spoofed = [
        "/api/repos",
        "/api/settings/secrets",
        "/ws",
        "/runs/r1/run1/board",
        "/runs/r1/run1/ws",
        "/health/admin",
        "/healthz",
        "/pair/secret",
        "/api/pair/extra",
        "/api/pair2",
        "/../health",
    ];
    for path in protected_and_spoofed {
        assert_eq!(
            authorize_remote_request(
                remote_ip, true, None, None, secret, path, issued_at, max_age
            ),
            RemoteAuthDecision::DenyUnauthorized,
            "expected DenyUnauthorized for `{path}`"
        );
    }

    // Server-side session expiry enforced at exact boundary on /api/settings/secrets
    let tok = mint_session_token(secret, issued_at);
    let cookie = format!("{SESSION_COOKIE_NAME}={tok}");
    assert_eq!(
        authorize_remote_request(
            remote_ip,
            true,
            Some(&cookie),
            None,
            secret,
            "/api/settings/secrets",
            issued_at + max_age,
            max_age
        ),
        RemoteAuthDecision::AllowAuthenticated
    );
    assert_eq!(
        authorize_remote_request(
            remote_ip,
            true,
            Some(&cookie),
            None,
            secret,
            "/api/settings/secrets",
            issued_at + max_age + 1,
            max_age
        ),
        RemoteAuthDecision::DenyUnauthorized
    );
    assert_eq!(
        authorize_remote_request(
            remote_ip,
            true,
            Some(&cookie),
            None,
            secret,
            "/api/settings/secrets",
            issued_at - MAX_SESSION_CLOCK_SKEW_SECS - 1,
            max_age
        ),
        RemoteAuthDecision::DenyUnauthorized
    );

    // Spoofed/malformed peer IPs MUST NOT bypass auth
    for bad_peer in [
        "localhost",
        "127.0.0.1, 10.0.0.1",
        "0.0.0.0",
        "",
        "127.0.0.1:8787",
    ] {
        assert_eq!(
            authorize_remote_request(
                bad_peer,
                true,
                None,
                None,
                secret,
                "/api/settings/secrets",
                issued_at,
                max_age
            ),
            RemoteAuthDecision::DenyUnauthorized,
            "spoofed peer `{bad_peer}` must fail closed"
        );
    }

    // Empty cookie value fails closed
    assert_eq!(
        authorize_remote_request(
            remote_ip,
            true,
            Some("swarm_session="),
            Some("Bearer "),
            secret,
            "/api/repos",
            issued_at,
            max_age
        ),
        RemoteAuthDecision::DenyUnauthorized
    );
}
