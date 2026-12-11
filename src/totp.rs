//! Two-factor login: time-based one-time passwords (TOTP, RFC 6238) and recovery codes.
//!
//! The parameters every authenticator app understands: HMAC-SHA1, 6 digits, 30-second steps.
//! A code is accepted for the current step and one step either side (clock drift), and a step
//! that was used once is never accepted again (`users.totp_last_step`).

use aws_lc_rs::hmac;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use time::OffsetDateTime;

pub const DIGITS: u32 = 6;
pub const STEP_SECS: i64 = 30;
/// Steps either side of the current one that are still accepted.
const DRIFT: i64 = 1;
/// 160 bits: the key length RFC 4226 recommends for HMAC-SHA1.
const SECRET_BYTES: usize = 20;

pub const RECOVERY_CODES: usize = 10;
/// Characters of a recovery code, without its hyphens: 10 of 32 symbols, 50 bits.
const RECOVERY_CHARS: usize = 10;

/// RFC 4648 base32, as authenticator apps take secrets.
const BASE32: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

pub fn base32_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(5) * 8);
    let mut buffer: u64 = 0;
    let mut bits = 0;
    for &b in bytes {
        buffer = (buffer << 8) | u64::from(b);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(BASE32[((buffer >> bits) & 31) as usize] as char);
        }
    }
    if bits > 0 {
        out.push(BASE32[((buffer << (5 - bits)) & 31) as usize] as char);
    }
    out
}

/// Decodes base32, ignoring case, spaces and padding. `None` on any other character.
pub fn base32_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 5 / 8);
    let mut buffer: u64 = 0;
    let mut bits = 0;
    for c in text.chars().filter(|c| !c.is_whitespace() && *c != '=') {
        let value = BASE32
            .iter()
            .position(|&b| b == c.to_ascii_uppercase() as u8 && c.is_ascii())?;
        buffer = (buffer << 5) | value as u64;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push(((buffer >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}

/// A new secret, in base32.
pub fn new_secret() -> String {
    let mut bytes = [0u8; SECRET_BYTES];
    rand::fill(&mut bytes[..]);
    base32_encode(&bytes)
}

/// The `otpauth://` URI an authenticator app reads from a QR code.
pub fn otpauth_uri(issuer: &str, account: &str, secret: &str) -> String {
    let label = format!("{issuer}:{account}");
    let mut uri = url::Url::parse("otpauth://totp/").expect("a constant URL parses");
    uri.set_path(&format!(
        "/{}",
        url::form_urlencoded::byte_serialize(label.as_bytes()).collect::<String>()
    ));
    uri.query_pairs_mut()
        .append_pair("secret", secret)
        .append_pair("issuer", issuer)
        .append_pair("algorithm", "SHA1")
        .append_pair("digits", &DIGITS.to_string())
        .append_pair("period", &STEP_SECS.to_string());
    uri.to_string()
}

/// The step `at` falls in.
pub fn step_at(at: OffsetDateTime) -> i64 {
    at.unix_timestamp().div_euclid(STEP_SECS)
}

/// The code of one step (RFC 4226's HOTP with the step as the counter).
pub fn code_at(secret: &[u8], step: i64) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, secret);
    let counter = u64::try_from(step).unwrap_or(0).to_be_bytes();
    let tag = hmac::sign(&key, &counter);
    let mac = tag.as_ref();
    let offset = usize::from(mac[mac.len() - 1] & 0x0f);
    let binary = u32::from_be_bytes([
        mac[offset] & 0x7f,
        mac[offset + 1],
        mac[offset + 2],
        mac[offset + 3],
    ]);
    format!(
        "{:0width$}",
        binary % 10u32.pow(DIGITS),
        width = DIGITS as usize
    )
}

/// Whether `code` has the shape of a one-time password (as opposed to a recovery code).
pub fn looks_like_code(code: &str) -> bool {
    let code: String = code.chars().filter(|c| !c.is_whitespace()).collect();
    code.len() == DIGITS as usize && code.bytes().all(|b| b.is_ascii_digit())
}

/// The step whose code `code` is, among the steps around `now` that come after `last_step`.
/// Every candidate is compared, in constant time, whatever matches.
pub fn matching_step(
    secret_base32: &str,
    code: &str,
    now: OffsetDateTime,
    last_step: Option<i64>,
) -> Option<i64> {
    let secret = base32_decode(secret_base32)?;
    let code: String = code.chars().filter(|c| !c.is_whitespace()).collect();
    let current = step_at(now);
    let mut found = None;
    for step in current - DRIFT..=current + DRIFT {
        let expected = code_at(&secret, step);
        let equal: bool = expected.as_bytes().ct_eq(code.as_bytes()).into();
        if equal && last_step.is_none_or(|last| step > last) && found.is_none() {
            found = Some(step);
        }
    }
    found
}

/// New recovery codes, as shown to the person (`abcde-fghij`).
pub fn new_recovery_codes() -> Vec<String> {
    (0..RECOVERY_CODES)
        .map(|_| {
            let mut bytes = [0u8; RECOVERY_CHARS];
            rand::fill(&mut bytes[..]);
            let chars: String = bytes
                .iter()
                .map(|b| BASE32[usize::from(b % 32)].to_ascii_lowercase() as char)
                .collect();
            format!("{}-{}", &chars[..5], &chars[5..])
        })
        .collect()
}

/// The stored form of a recovery code: SHA-256 of it without hyphens or spaces, in lower case.
/// (A code has 50 random bits, so a plain hash is enough: there is nothing to guess offline.)
pub fn hash_recovery_code(code: &str) -> Vec<u8> {
    let normalized: String = code
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    Sha256::digest(normalized.as_bytes()).to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 6238, appendix B: the SHA-1 secret is the ASCII string "12345678901234567890".
    const RFC_SECRET: &[u8] = b"12345678901234567890";

    #[test]
    fn codes_match_the_rfc_test_vectors() {
        // (Unix time, the 8-digit value of the RFC); our 6 digits are its last six.
        for (time, expected) in [
            (59, "94287082"),
            (1_111_111_109, "07081804"),
            (1_111_111_111, "14050471"),
            (1_234_567_890, "89005924"),
            (2_000_000_000, "69279037"),
            (20_000_000_000, "65353130"),
        ] {
            let step = step_at(OffsetDateTime::from_unix_timestamp(time).unwrap());
            assert_eq!(code_at(RFC_SECRET, step), &expected[2..], "time {time}");
        }
    }

    #[test]
    fn base32_round_trips_and_matches_rfc_4648() {
        assert_eq!(base32_encode(b"foobar"), "MZXW6YTBOI");
        assert_eq!(base32_encode(b"f"), "MY");
        assert_eq!(base32_decode("MZXW6YTBOI======").unwrap(), b"foobar");
        assert_eq!(base32_decode("mzxw 6ytb oi").unwrap(), b"foobar");
        assert_eq!(base32_decode("MZ1W"), None);
        let secret = new_secret();
        assert_eq!(secret.len(), 32);
        assert_eq!(base32_decode(&secret).unwrap().len(), SECRET_BYTES);
    }

    #[test]
    fn a_code_is_accepted_around_now_and_only_after_the_last_used_step() {
        let secret = base32_encode(RFC_SECRET);
        let now = OffsetDateTime::from_unix_timestamp(1_234_567_890).unwrap();
        let step = step_at(now);
        let code = code_at(RFC_SECRET, step);
        assert_eq!(matching_step(&secret, &code, now, None), Some(step));
        assert_eq!(
            matching_step(
                &secret,
                &format!("{} {}", &code[..3], &code[3..]),
                now,
                None
            ),
            Some(step)
        );
        // Drift of one step either way.
        let early = code_at(RFC_SECRET, step - 1);
        assert_eq!(matching_step(&secret, &early, now, None), Some(step - 1));
        let late = code_at(RFC_SECRET, step + 1);
        assert_eq!(matching_step(&secret, &late, now, None), Some(step + 1));
        let stale = code_at(RFC_SECRET, step - 2);
        assert_eq!(matching_step(&secret, &stale, now, None), None);
        // Used once: never again.
        assert_eq!(matching_step(&secret, &code, now, Some(step)), None);
        assert_eq!(
            matching_step(&secret, "000000", now, None).is_some(),
            code == "000000"
        );
    }

    #[test]
    fn recovery_codes_are_distinct_and_hashed_without_their_formatting() {
        let codes = new_recovery_codes();
        assert_eq!(codes.len(), RECOVERY_CODES);
        let unique: std::collections::HashSet<_> = codes.iter().collect();
        assert_eq!(unique.len(), RECOVERY_CODES);
        assert!(
            codes
                .iter()
                .all(|c| c.len() == 11 && c.as_bytes()[5] == b'-')
        );
        assert!(!looks_like_code(&codes[0]));
        assert!(looks_like_code("123 456"));
        assert_eq!(
            hash_recovery_code("ABCDE-FGHIJ"),
            hash_recovery_code(" abcde fghij ")
        );
        assert_ne!(
            hash_recovery_code("abcde-fghij"),
            hash_recovery_code("abcde-fghik")
        );
    }

    #[test]
    fn the_uri_names_the_issuer_and_the_account() {
        let uri = otpauth_uri("msgproxy", "ana@example.com", "JBSWY3DPEHPK3PXP");
        assert!(
            uri.starts_with("otpauth://totp/msgproxy%3Aana%40example.com?"),
            "{uri}"
        );
        assert!(uri.contains("secret=JBSWY3DPEHPK3PXP"));
        assert!(uri.contains("issuer=msgproxy"));
        assert!(uri.contains("digits=6") && uri.contains("period=30"));
    }
}
