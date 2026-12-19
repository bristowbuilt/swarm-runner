//! Timestamps and generated identifiers.

/// RFC 3339 UTC timestamp for persisted rows.
pub(crate) fn now_utc() -> String {
    chrono::Utc::now().to_rfc3339()
}

/// A fresh lowercase hex token of `len` (<= 32) characters.
pub(crate) fn short_uuid(len: usize) -> String {
    let full = uuid::Uuid::new_v4().simple().to_string();
    full[..len.min(full.len())].to_owned()
}

/// `<prefix>-<id>` as a valid slug (<= 64 chars): a long id is cut and suffixed with a hash so
/// two long ids never collide.
pub(crate) fn scoped_name(prefix: &str, id: &str) -> String {
    let full = format!("{prefix}-{id}");
    if full.len() <= 64 {
        return full;
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in full.bytes() {
        hash = (hash ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
    }
    format!("{}-{hash:016x}", full[..40].trim_end_matches('-'))
}
