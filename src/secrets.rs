//! Secrets at rest. Nodes defined in the database need their API key and webhook secret stored
//! there too; they are sealed with AES-256-GCM under a key that lives outside the database
//! (`MSGPROXY_SECRET_KEY`), so a database dump alone opens nothing.
//!
//! A sealed value is `version (1) || nonce (12) || ciphertext || tag (16)`. The nonce is random
//! per value. The context (which node, which field) is authenticated with it, so a sealed value
//! copied to another row or column does not open there.

use aws_lc_rs::aead::{AES_256_GCM, Aad, Nonce, RandomizedNonceKey};

/// Length of the key, in bytes (64 hex characters).
pub const KEY_LEN: usize = 32;
const VERSION: u8 = 1;
const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SecretError {
    #[error("the secret key must be {} hexadecimal characters ({KEY_LEN} bytes)", KEY_LEN * 2)]
    BadKey,
    #[error("the value could not be sealed")]
    Seal,
    /// The wrong key, a value from another place, or a damaged value: they cannot be told apart.
    #[error("the sealed value does not open with this key")]
    Open,
}

/// The key secrets are sealed with.
pub struct SecretKey(RandomizedNonceKey);

impl std::fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretKey(<redacted>)")
    }
}

impl SecretKey {
    /// From 64 hexadecimal characters (`openssl rand -hex 32`).
    pub fn from_hex(text: &str) -> Result<Self, SecretError> {
        let bytes = hex::decode(text.trim()).map_err(|_| SecretError::BadKey)?;
        if bytes.len() != KEY_LEN {
            return Err(SecretError::BadKey);
        }
        RandomizedNonceKey::new(&AES_256_GCM, &bytes)
            .map(Self)
            .map_err(|_| SecretError::BadKey)
    }

    /// Seals `plaintext` for `context` (for example `node:node-1:api_key`).
    pub fn seal(&self, context: &str, plaintext: &str) -> Result<Vec<u8>, SecretError> {
        let mut in_out = plaintext.as_bytes().to_vec();
        let nonce = self
            .0
            .seal_in_place_append_tag(Aad::from(context.as_bytes()), &mut in_out)
            .map_err(|_| SecretError::Seal)?;
        let mut sealed = Vec::with_capacity(1 + NONCE_LEN + in_out.len());
        sealed.push(VERSION);
        sealed.extend_from_slice(nonce.as_ref());
        sealed.extend_from_slice(&in_out);
        Ok(sealed)
    }

    /// Opens a value sealed for the same `context` with the same key.
    pub fn open(&self, context: &str, sealed: &[u8]) -> Result<String, SecretError> {
        if sealed.len() < 1 + NONCE_LEN + TAG_LEN || sealed[0] != VERSION {
            return Err(SecretError::Open);
        }
        let nonce = Nonce::try_assume_unique_for_key(&sealed[1..=NONCE_LEN])
            .map_err(|_| SecretError::Open)?;
        let mut in_out = sealed[1 + NONCE_LEN..].to_vec();
        let plaintext = self
            .0
            .open_in_place(nonce, Aad::from(context.as_bytes()), &mut in_out)
            .map_err(|_| SecretError::Open)?;
        String::from_utf8(plaintext.to_vec()).map_err(|_| SecretError::Open)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";

    #[test]
    fn a_sealed_value_opens_with_its_key_and_context() {
        let key = SecretKey::from_hex(KEY).unwrap();
        let sealed = key.seal("node:node-1:api_key", "owa_k1_s3cret").unwrap();
        assert_eq!(
            key.open("node:node-1:api_key", &sealed).unwrap(),
            "owa_k1_s3cret"
        );
        assert_eq!(sealed[0], VERSION);
        assert_eq!(
            sealed.len(),
            1 + NONCE_LEN + "owa_k1_s3cret".len() + TAG_LEN
        );
        // The stored bytes do not contain the secret.
        let needle = b"owa_k1_s3cret";
        assert!(!sealed.windows(needle.len()).any(|w| w == needle));
        // Empty and non-ASCII values work too.
        for value in ["", "গোপন-চাবি 🔑"] {
            let sealed = key.seal("c", value).unwrap();
            assert_eq!(key.open("c", &sealed).unwrap(), value);
        }
    }

    #[test]
    fn sealing_twice_gives_different_bytes() {
        let key = SecretKey::from_hex(KEY).unwrap();
        let a = key.seal("c", "same").unwrap();
        let b = key.seal("c", "same").unwrap();
        assert_ne!(a, b, "a fresh nonce every time");
        assert_eq!(key.open("c", &a).unwrap(), key.open("c", &b).unwrap());
    }

    #[test]
    fn nothing_else_opens_it() {
        let key = SecretKey::from_hex(KEY).unwrap();
        let sealed = key.seal("node:node-1:api_key", "s3cret").unwrap();
        // Another key.
        let other = SecretKey::from_hex(&KEY.replace("00", "ff")).unwrap();
        assert_eq!(
            other.open("node:node-1:api_key", &sealed),
            Err(SecretError::Open)
        );
        // The same key in another place: another node, another field.
        assert_eq!(
            key.open("node:node-2:api_key", &sealed),
            Err(SecretError::Open)
        );
        assert_eq!(
            key.open("node:node-1:webhook_secret", &sealed),
            Err(SecretError::Open)
        );
        // A damaged value: any flipped bit, a cut, an unknown version, nothing at all.
        for i in 0..sealed.len() {
            let mut damaged = sealed.clone();
            damaged[i] ^= 0x01;
            assert_eq!(
                key.open("node:node-1:api_key", &damaged),
                Err(SecretError::Open),
                "byte {i}"
            );
        }
        assert_eq!(
            key.open("node:node-1:api_key", &sealed[..sealed.len() - 1]),
            Err(SecretError::Open)
        );
        assert_eq!(key.open("node:node-1:api_key", &[]), Err(SecretError::Open));
        assert_eq!(
            key.open("node:node-1:api_key", &[VERSION; 10]),
            Err(SecretError::Open)
        );
    }

    #[test]
    fn a_key_is_exactly_32_bytes_of_hex() {
        assert!(SecretKey::from_hex(KEY).is_ok());
        assert!(
            SecretKey::from_hex(&format!("  {KEY}\n")).is_ok(),
            "as read from a file"
        );
        for bad in [
            "",
            "abc",
            &KEY[2..],
            &format!("{KEY}00"),
            &KEY.replace('0', "g"),
        ] {
            assert_eq!(
                SecretKey::from_hex(bad).err(),
                Some(SecretError::BadKey),
                "{bad:?}"
            );
        }
        assert!(!format!("{:?}", SecretKey::from_hex(KEY).unwrap()).contains("0001"));
    }
}
