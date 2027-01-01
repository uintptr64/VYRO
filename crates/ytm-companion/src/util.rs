//! Small shared helpers: JavaScript-compatible number formatting, hex, UUID v4.

/// Formats a number the way JavaScript's `String(number)` does for the values that
/// reach the API (integers without a trailing `.0`, shortest round-trippable decimals).
pub(crate) fn js_number(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_string();
    }
    if value.is_infinite() {
        return if value.is_sign_negative() { "-Infinity" } else { "Infinity" }.to_string();
    }
    if value == 0.0 {
        return "0".to_string();
    }
    // Integers print without a decimal point (and beyond 2^53 JS switches to
    // exponent form; the companion API never sends numbers that large in messages).
    if value.fract() == 0.0 && value.abs() < 1e21 {
        if value.abs() < 9_007_199_254_740_992.0 {
            return (value as i64).to_string();
        }
        return format!("{value:.0}");
    }
    let text = format!("{value}");
    text
}

/// Lowercase hex encoding.
pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Fills `dest` with cryptographically secure random bytes.
pub(crate) fn random_bytes(dest: &mut [u8]) -> Result<(), getrandom::Error> {
    getrandom::fill(dest)
}

/// A random 256-byte token rendered as 512 lowercase hex characters
/// (`crypto.randomBytes(256).toString("hex")`, F259).
pub(crate) fn random_token() -> Result<String, getrandom::Error> {
    let mut bytes = [0u8; 256];
    random_bytes(&mut bytes)?;
    Ok(hex_encode(&bytes))
}

/// A random RFC 4122 version 4 UUID in lowercase hyphenated form
/// (`crypto.randomUUID()`, F259).
pub(crate) fn random_uuid_v4() -> Result<String, getrandom::Error> {
    let mut bytes = [0u8; 16];
    random_bytes(&mut bytes)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = hex_encode(&bytes);
    Ok(format!("{}-{}-{}-{}-{}", &hex[0..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..32]))
}

/// SHA-256 digest rendered as lowercase hex.
pub(crate) fn sha256_hex(input: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex_encode(&Sha256::digest(input))
}

/// Constant-time byte comparison (length differences are not secret, contents are).
pub(crate) fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    use subtle::ConstantTimeEq;
    if left.len() != right.len() {
        return false;
    }
    bool::from(left.ct_eq(right))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn js_numbers_match_javascript() {
        assert_eq!(js_number(0.0), "0");
        assert_eq!(js_number(-0.0), "0");
        assert_eq!(js_number(50.0), "50");
        assert_eq!(js_number(50.5), "50.5");
        assert_eq!(js_number(-1.0), "-1");
        assert_eq!(js_number(999.0), "999");
        assert_eq!(js_number(1.25), "1.25");
    }

    #[test]
    fn tokens_and_uuids_have_the_original_shapes() {
        let token = random_token().unwrap();
        assert_eq!(token.len(), 512);
        assert!(token.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        let a = random_token().unwrap();
        assert_ne!(a, token);

        let uuid = random_uuid_v4().unwrap();
        assert_eq!(uuid.len(), 36);
        let parts: Vec<&str> = uuid.split('-').collect();
        assert_eq!(parts.iter().map(|p| p.len()).collect::<Vec<_>>(), vec![8, 4, 4, 4, 12]);
        assert_eq!(uuid.as_bytes()[14], b'4');
        assert!(matches!(uuid.as_bytes()[19], b'8' | b'9' | b'a' | b'b'));
        assert!(uuid.chars().all(|c| c.is_ascii_hexdigit() || c == '-'));
    }

    #[test]
    fn sha256_known_vector_and_constant_time_compare() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
    }
}
