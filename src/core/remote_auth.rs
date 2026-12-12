//! Pure-core remote authentication, loopback classification, pairing-token
//! consumption, and fail-closed HTTP/WebSocket authorization rules.
//!
//! Pure core isolation: zero filesystem, subprocess, network, async runtime,
//! or database imports. Peer IPs are parsed strictly from `&str` values supplied
//! by the adapter boundary from the real TCP socket peer address.

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

/// Name of the HTTP-only session cookie issued after pairing.
pub const SESSION_COOKIE_NAME: &str = "swarm_session";

/// Default time-to-live (in seconds) for one-time pairing tokens (10 minutes).
pub const DEFAULT_PAIR_TTL_SECS: u64 = 600;

/// Default `Max-Age` (in seconds) for signed session cookies (30 days).
pub const DEFAULT_SESSION_MAX_AGE_SECS: u64 = 60 * 60 * 24 * 30;

/// Maximum tolerated forward clock skew (in seconds) between a session token's
/// `issued_at_epoch_secs` and the server's `now_epoch_secs`.
pub const MAX_SESSION_CLOCK_SKEW_SECS: u64 = 60;

/// One-time pairing token state record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingTokenRecord {
    pub token: String,
    pub created_at_epoch_secs: u64,
    pub expires_at_epoch_secs: u64,
    pub used: bool,
}

/// Fail-closed authorization outcome for a remote request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RemoteAuthDecision {
    /// Request came from a loopback peer or remote mode is disabled.
    AllowLoopback,
    /// Request targets an explicitly public pairing/health route.
    AllowPublicRoute,
    /// Non-loopback request presented a valid session cookie or bearer token.
    AllowAuthenticated,
    /// Non-loopback request lacked valid credentials for a protected route.
    DenyUnauthorized,
}

/// Constant-time equality comparison over arbitrary byte slices.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

// =========================================================================
// Pure Safe-Rust FIPS 180-4 SHA-256 & RFC 2104 / RFC 4231 HMAC-SHA256
// =========================================================================

const SHA256_BLOCK_BYTES: usize = 64;

const SHA256_INIT: [u32; 8] = [
    0x6a09_e667,
    0xbb67_ae85,
    0x3c6e_f372,
    0xa54f_f53a,
    0x510e_527f,
    0x9b05_688c,
    0x1f83_d9ab,
    0x5be0_cd19,
];

const SHA256_K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

struct Sha256 {
    state: [u32; 8],
    buf: [u8; SHA256_BLOCK_BYTES],
    buf_len: usize,
    total_bytes: u64,
}

impl Sha256 {
    const fn new() -> Self {
        Self {
            state: SHA256_INIT,
            buf: [0u8; SHA256_BLOCK_BYTES],
            buf_len: 0,
            total_bytes: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);

        if self.buf_len > 0 {
            let take = (SHA256_BLOCK_BYTES - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == SHA256_BLOCK_BYTES {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }

        while data.len() >= SHA256_BLOCK_BYTES {
            let mut block = [0u8; SHA256_BLOCK_BYTES];
            block.copy_from_slice(&data[..SHA256_BLOCK_BYTES]);
            self.compress(&block);
            data = &data[SHA256_BLOCK_BYTES..];
        }

        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_bytes.wrapping_mul(8);

        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;

        if self.buf_len > 56 {
            self.buf[self.buf_len..SHA256_BLOCK_BYTES].fill(0);
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }

        self.buf[self.buf_len..56].fill(0);
        self.buf[56..SHA256_BLOCK_BYTES].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        self.compress(&block);

        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    #[allow(
        clippy::many_single_char_names,
        reason = "a..h match standard FIPS 180-4 SHA-256 working variables"
    )]
    fn compress(&mut self, block: &[u8; SHA256_BLOCK_BYTES]) {
        let mut w = [0u32; 64];
        for (i, word) in w.iter_mut().enumerate().take(16) {
            let off = i * 4;
            *word =
                u32::from_be_bytes([block[off], block[off + 1], block[off + 2], block[off + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;

        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

pub(crate) fn sha256(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize()
}

/// Pure safe-Rust RFC 2104 / RFC 4231 HMAC-SHA256 returning the 32-byte MAC.
pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut k_block = [0u8; SHA256_BLOCK_BYTES];
    if key.len() > SHA256_BLOCK_BYTES {
        let hashed = sha256(key);
        k_block[..32].copy_from_slice(&hashed);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0u8; SHA256_BLOCK_BYTES];
    let mut opad = [0u8; SHA256_BLOCK_BYTES];
    for i in 0..SHA256_BLOCK_BYTES {
        ipad[i] = k_block[i] ^ 0x36;
        opad[i] = k_block[i] ^ 0x5c;
    }

    let mut inner = Sha256::new();
    inner.update(&ipad);
    inner.update(msg);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(&opad);
    outer.update(&inner_digest);
    outer.finalize()
}

// =========================================================================
// Pure Strict Loopback IP Classification (Zero `std::net` Imports)
// =========================================================================

fn parse_ipv4_strict(raw: &str) -> Option<[u8; 4]> {
    let mut parts = raw.split('.');
    let mut octets = [0u8; 4];
    for slot in &mut octets {
        let seg = parts.next()?;
        if seg.is_empty() || seg.len() > 3 || !seg.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        if seg.len() > 1 && seg.starts_with('0') {
            return None;
        }
        *slot = seg.parse::<u8>().ok()?;
    }
    if parts.next().is_some() {
        return None;
    }
    Some(octets)
}

fn parse_ipv6_hextet(seg: &str) -> Option<u16> {
    if seg.is_empty() || seg.len() > 4 || !seg.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u16::from_str_radix(seg, 16).ok()
}

fn parse_ipv6_side(side: &str, allow_ipv4_tail: bool) -> Option<Vec<u16>> {
    if side.is_empty() {
        return Some(Vec::new());
    }
    let segments: Vec<&str> = side.split(':').collect();
    let mut out = Vec::with_capacity(segments.len() + 1);
    for (idx, &seg) in segments.iter().enumerate() {
        if allow_ipv4_tail && idx + 1 == segments.len() && seg.contains('.') {
            let v4 = parse_ipv4_strict(seg)?;
            out.push(u16::from_be_bytes([v4[0], v4[1]]));
            out.push(u16::from_be_bytes([v4[2], v4[3]]));
        } else {
            out.push(parse_ipv6_hextet(seg)?);
        }
    }
    Some(out)
}

fn parse_ipv6_strict(raw: &str) -> Option<[u16; 8]> {
    if raw.is_empty() || raw.bytes().any(|b| b.is_ascii_whitespace()) {
        return None;
    }
    if let Some((left_raw, right_raw)) = raw.split_once("::") {
        if right_raw.contains("::") {
            return None;
        }
        let left = parse_ipv6_side(left_raw, false)?;
        let right = parse_ipv6_side(right_raw, true)?;
        if left.len() + right.len() >= 8 {
            return None;
        }
        let mut out = [0u16; 8];
        out[..left.len()].copy_from_slice(&left);
        let right_start = 8 - right.len();
        out[right_start..].copy_from_slice(&right);
        Some(out)
    } else {
        let all = parse_ipv6_side(raw, true)?;
        if all.len() != 8 {
            return None;
        }
        let mut out = [0u16; 8];
        out.copy_from_slice(&all);
        Some(out)
    }
}

/// Strictly parses an IP address string and returns `true` iff it represents a
/// loopback address (`127.0.0.0/8`, `::1`, expanded IPv6 loopback, bracketed
/// forms, or IPv4-mapped IPv6 `::ffff:127.0.0.0/8`). Rejects non-loopback IPs,
/// hostnames (e.g. `"localhost"`), ports, lists, and malformed strings.
pub fn is_loopback_ip(ip: &str) -> bool {
    if ip.is_empty() {
        return false;
    }
    if ip.starts_with('[') || ip.ends_with(']') {
        let Some(inner) = ip.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
            return false;
        };
        return parse_ipv6_strict(inner).is_some_and(is_ipv6_loopback_hextets);
    }
    if ip.contains(':') {
        return parse_ipv6_strict(ip).is_some_and(is_ipv6_loopback_hextets);
    }
    parse_ipv4_strict(ip).is_some_and(|octets| octets[0] == 127)
}

const fn is_ipv6_loopback_hextets(h: [u16; 8]) -> bool {
    let is_v6_loopback = h[0] == 0
        && h[1] == 0
        && h[2] == 0
        && h[3] == 0
        && h[4] == 0
        && h[5] == 0
        && h[6] == 0
        && h[7] == 1;
    let is_v4_mapped_loopback = h[0] == 0
        && h[1] == 0
        && h[2] == 0
        && h[3] == 0
        && h[4] == 0
        && h[5] == 0xffff
        && (h[6] >> 8) == 127;
    is_v6_loopback || is_v4_mapped_loopback
}

// =========================================================================
// Session Tokens, Cookies, Pairing Consumption & Authorization Matrix
// =========================================================================

fn to_lower_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Mints a deterministic, URL-safe, HMAC-SHA256 signed session token in the
/// canonical format:
/// `v1.<issued_at_epoch_secs>.<lowercase_hex(hmac_sha256(secret, "v1.<issued_at_epoch_secs>"))>`.
pub fn mint_session_token(secret: &str, issued_at_epoch_secs: u64) -> String {
    let payload = format!("v1.{issued_at_epoch_secs}");
    let mac = hmac_sha256(secret.as_bytes(), payload.as_bytes());
    let mac_hex = to_lower_hex(&mac);
    format!("{payload}.{mac_hex}")
}

/// Verifies a signed session token against `secret` in constant time and
/// enforces server-side expiration and clock-skew bounds:
/// - Rejects empty `secret` or malformed/tampered tokens.
/// - Rejects expired tokens (`now_epoch_secs > issued_at.saturating_add(max_age_secs)`).
/// - Rejects future-dated tokens beyond skew allowance
///   (`issued_at > now_epoch_secs.saturating_add(MAX_SESSION_CLOCK_SKEW_SECS)`).
pub fn verify_session_token(
    token: &str,
    secret: &str,
    now_epoch_secs: u64,
    max_age_secs: u64,
) -> bool {
    if secret.is_empty() || token.is_empty() {
        return false;
    }

    let mut parts = token.split('.');
    let Some(version) = parts.next() else {
        return false;
    };
    let Some(issued_raw) = parts.next() else {
        return false;
    };
    let Some(mac_hex) = parts.next() else {
        return false;
    };
    if parts.next().is_some() {
        return false;
    }

    if version != "v1" {
        return false;
    }
    if issued_raw.is_empty() || !issued_raw.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let Ok(issued_at) = issued_raw.parse::<u64>() else {
        return false;
    };
    if issued_at.to_string() != issued_raw {
        return false;
    }
    if mac_hex.len() != 64
        || !mac_hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return false;
    }

    if now_epoch_secs > issued_at.saturating_add(max_age_secs) {
        return false;
    }
    if issued_at > now_epoch_secs.saturating_add(MAX_SESSION_CLOCK_SKEW_SECS) {
        return false;
    }

    let expected = mint_session_token(secret, issued_at);
    constant_time_eq(token.as_bytes(), expected.as_bytes())
}

/// Builds a `Set-Cookie` header value of the form:
/// `swarm_session=<token>; HttpOnly; SameSite=Lax; Path=/; Max-Age=<max_age_secs>`
/// with `; Secure` appended iff `secure` is `true`.
pub fn build_session_cookie_header(token: &str, secure: bool, max_age_secs: u64) -> String {
    if secure {
        format!(
            "{SESSION_COOKIE_NAME}={token}; HttpOnly; SameSite=Lax; Path=/; Max-Age={max_age_secs}; Secure"
        )
    } else {
        format!(
            "{SESSION_COOKIE_NAME}={token}; HttpOnly; SameSite=Lax; Path=/; Max-Age={max_age_secs}"
        )
    }
}

/// Extracts the value for cookie `name` from an HTTP `Cookie` or `Set-Cookie`
/// header string using exact name matching on `;`-delimited `name=value` pairs.
pub fn extract_cookie_value<'a>(cookie_header: &'a str, name: &str) -> Option<&'a str> {
    if name.is_empty() {
        return None;
    }
    for segment in cookie_header.split(';') {
        let pair = segment.trim();
        let Some((key, val)) = pair.split_once('=') else {
            continue;
        };
        if key.trim() == name {
            return Some(val.trim());
        }
    }
    None
}

/// Extracts the token from an HTTP `Authorization: Bearer <token>` header
/// (matching the `Bearer` scheme case-insensitively per RFC 9110). Returns
/// `None` if the scheme is not `Bearer` or the token is empty.
pub fn extract_bearer_token(auth_header: &str) -> Option<&str> {
    let trimmed = auth_header.trim();
    let (scheme, rest) = trimmed.split_once(|c: char| c.is_ascii_whitespace())?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = rest.trim();
    if token.is_empty() || token.chars().any(char::is_whitespace) {
        return None;
    }
    Some(token)
}

/// Consumes a matching, unused, unexpired (`now_epoch_secs <= expires_at_epoch_secs`)
/// pairing token in constant time, marking the matched record `used = true` so
/// replay fails. Fail-closed on empty candidate, wrong token, used token, or
/// expired token.
pub fn consume_pairing_token(
    tokens: &mut [PairingTokenRecord],
    candidate: &str,
    now_epoch_secs: u64,
) -> bool {
    if candidate.is_empty() {
        return false;
    }
    let mut matched_idx: Option<usize> = None;
    for (idx, rec) in tokens.iter().enumerate() {
        let token_matches =
            !rec.token.is_empty() && constant_time_eq(rec.token.as_bytes(), candidate.as_bytes());
        if token_matches
            && !rec.used
            && now_epoch_secs <= rec.expires_at_epoch_secs
            && matched_idx.is_none()
        {
            matched_idx = Some(idx);
        }
    }
    if let Some(idx) = matched_idx {
        tokens[idx].used = true;
        true
    } else {
        false
    }
}

/// Fail-closed authorization matrix for remote phone/LAN/Tailscale access.
///
/// Precedence:
/// 1. If `!remote_enabled || is_loopback_ip(peer_ip)` -> `AllowLoopback`.
/// 2. If normalized path (before `?`) is `"/"`, `"/health"`, `"/pair"`, or
///    `"/api/pair"` -> `AllowPublicRoute`.
/// 3. If `!expected_secret.is_empty()` and either `cookie_header` carries a
///    `swarm_session` cookie passing
///    `verify_session_token(token, expected_secret, now_epoch_secs, session_max_age_secs)`
///    or `auth_header` carries a `Bearer` token passing
///    `verify_session_token(token, expected_secret, now_epoch_secs, session_max_age_secs)`
///    or `constant_time_eq(token.as_bytes(), expected_secret.as_bytes())` ->
///    `AllowAuthenticated`.
/// 4. Otherwise -> `DenyUnauthorized`.
#[allow(
    clippy::too_many_arguments,
    reason = "pure authorization boundary takes explicit request inputs without hidden clock or config state"
)]
pub fn authorize_remote_request(
    peer_ip: &str,
    remote_enabled: bool,
    cookie_header: Option<&str>,
    auth_header: Option<&str>,
    expected_secret: &str,
    path: &str,
    now_epoch_secs: u64,
    session_max_age_secs: u64,
) -> RemoteAuthDecision {
    if !remote_enabled || is_loopback_ip(peer_ip) {
        return RemoteAuthDecision::AllowLoopback;
    }

    let normalized_path = path.split('?').next().unwrap_or(path);
    if matches!(normalized_path, "/" | "/health" | "/pair" | "/api/pair") {
        return RemoteAuthDecision::AllowPublicRoute;
    }

    if expected_secret.is_empty() {
        return RemoteAuthDecision::DenyUnauthorized;
    }

    let cookie_ok = cookie_header
        .and_then(|hdr| extract_cookie_value(hdr, SESSION_COOKIE_NAME))
        .is_some_and(|tok| {
            verify_session_token(tok, expected_secret, now_epoch_secs, session_max_age_secs)
        });
    if cookie_ok {
        return RemoteAuthDecision::AllowAuthenticated;
    }

    let bearer_ok = auth_header
        .and_then(extract_bearer_token)
        .is_some_and(|tok| {
            verify_session_token(tok, expected_secret, now_epoch_secs, session_max_age_secs)
                || constant_time_eq(tok.as_bytes(), expected_secret.as_bytes())
        });
    if bearer_ok {
        return RemoteAuthDecision::AllowAuthenticated;
    }

    RemoteAuthDecision::DenyUnauthorized
}
