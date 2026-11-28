//! Client API keys: `mpk_` + 64 hex characters (32 random bytes). Only the SHA-256 is stored.

use axum::extract::FromRequestParts;
use axum::http::header::AUTHORIZATION;
use axum::http::request::Parts;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::error::ApiError;
use crate::state::AppState;
use crate::store;

pub const KEY_PREFIX: &str = "mpk_";
const RANDOM_BYTES: usize = 32;
/// Characters of the key kept as its display prefix (`mpk_` + 8 hex).
const DISPLAY_PREFIX_LEN: usize = KEY_PREFIX.len() + 8;

/// A newly generated key. `secret` is shown once and never stored.
pub struct NewKey {
    pub secret: String,
    pub prefix: String,
    pub hash: Vec<u8>,
}

pub fn generate() -> NewKey {
    let mut bytes = [0u8; RANDOM_BYTES];
    rand::fill(&mut bytes[..]);
    let secret = format!("{KEY_PREFIX}{}", hex::encode(bytes));
    NewKey {
        prefix: secret[..DISPLAY_PREFIX_LEN].to_owned(),
        hash: hash(&secret),
        secret,
    }
}

pub fn hash(secret: &str) -> Vec<u8> {
    Sha256::digest(secret.as_bytes()).to_vec()
}

/// Whether `s` has the shape of a key, checked before any database lookup.
fn well_formed(s: &str) -> bool {
    s.len() == KEY_PREFIX.len() + RANDOM_BYTES * 2
        && s.starts_with(KEY_PREFIX)
        && s[KEY_PREFIX.len()..]
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The tenant behind a valid `Authorization: Bearer mpk_…` header.
#[derive(Debug, Clone, Copy)]
pub struct Tenant {
    pub tenant_id: Uuid,
    pub api_key_id: Uuid,
}

impl FromRequestParts<AppState> for Tenant {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let header = parts
            .headers
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .ok_or(ApiError::Unauthorized)?;
        let (scheme, token) = header.split_once(' ').ok_or(ApiError::Unauthorized)?;
        if !scheme.eq_ignore_ascii_case("bearer") {
            return Err(ApiError::Unauthorized);
        }
        let token = token.trim();
        if !well_formed(token) {
            return Err(ApiError::Unauthorized);
        }
        let found = store::api_key_by_hash(&state.db, &hash(token)).await?;
        let (api_key_id, tenant_id) = found.ok_or(ApiError::Unauthorized)?;
        Ok(Tenant {
            tenant_id,
            api_key_id,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_keys_are_well_formed_and_unique() {
        let a = generate();
        let b = generate();
        assert!(well_formed(&a.secret), "{}", a.secret);
        assert_ne!(a.secret, b.secret);
        assert_eq!(a.prefix.len(), 12);
        assert!(a.secret.starts_with(&a.prefix));
        assert_eq!(a.hash, hash(&a.secret));
        assert_eq!(a.hash.len(), 32);
    }

    #[test]
    fn malformed_keys_are_refused_before_lookup() {
        let good = generate().secret;
        assert!(!well_formed(""));
        assert!(!well_formed(&good[..good.len() - 1]));
        assert!(!well_formed(&good.replace("mpk_", "xyz_")));
        assert!(!well_formed(&good.to_uppercase()));
        assert!(!well_formed(&format!("{good}0")));
    }
}
