//! Small helpers: SQL quoting, hex encoding, jitter.

/// Quote an identifier with backticks.
pub fn quote_ident(ident: &str) -> String {
    format!("`{}`", ident.replace('`', "``"))
}

/// Quote a string literal, whether `NO_BACKSLASH_ESCAPES` is on or off: quotes are doubled,
/// and a string with a backslash or a NUL, which the two modes read differently, is written
/// as a hex literal (`_utf8mb4 X'…'`) instead.
pub fn quote_str(s: &str) -> String {
    if s.contains(['\\', '\0']) {
        return format!("_utf8mb4 X'{}'", hex(s));
    }
    format!("'{}'", s.replace('\'', "''"))
}

/// Lowercase hexadecimal encoding.
pub fn hex(bytes: impl AsRef<[u8]>) -> String {
    use std::fmt::Write;
    let bytes = bytes.as_ref();
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// A non-cryptographic random number (for retry jitter): std's randomly seeded
/// SipHash keys mixed with a per-process counter and the clock.
pub(crate) fn random_u64() -> u64 {
    use std::hash::{BuildHasher, Hasher, RandomState};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut h = RandomState::new().build_hasher();
    h.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
    if let Ok(d) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        h.write_u128(d.as_nanos());
    }
    h.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting() {
        assert_eq!(quote_ident("a`b"), "`a``b`");
        assert_eq!(quote_str("it's"), "'it''s'");
        assert_eq!(quote_str("a\\b\0"), "_utf8mb4 X'615c6200'");
    }

    #[test]
    fn hex_encoding() {
        assert_eq!(hex([0x00, 0xab, 0x7f]), "00ab7f");
    }
}
