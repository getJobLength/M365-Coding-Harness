//! Read (not verify) the claims of a JWT access token.

use base64::Engine;
use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
use serde::Deserialize;

#[derive(Debug, Default, Clone, Deserialize, PartialEq)]
pub struct Claims {
    pub oid: Option<String>,
    pub tid: Option<String>,
    pub upn: Option<String>,
    pub preferred_username: Option<String>,
    pub exp: Option<u64>,
    pub aud: Option<serde_json::Value>,
}

/// Returns `None` for opaque or encrypted (JWE) tokens.
pub fn decode_claims(token: &str) -> Option<Claims> {
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let payload = URL_SAFE_NO_PAD
        .decode(parts[1].trim_end_matches('='))
        .or_else(|_| URL_SAFE.decode(parts[1]))
        .ok()?;
    serde_json::from_slice(&payload).ok()
}

#[cfg(test)]
pub(crate) fn fake_token(oid: &str, tid: &str, exp: u64) -> String {
    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"none","typ":"JWT"}"#);
    let body = URL_SAFE_NO_PAD.encode(
        serde_json::json!({"oid": oid, "tid": tid, "exp": exp, "upn": "dev@example.com"})
            .to_string(),
    );
    format!("{header}.{body}.sig")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_fake_token() {
        let c = decode_claims(&fake_token("o1", "t1", 42)).unwrap();
        assert_eq!(c.oid.as_deref(), Some("o1"));
        assert_eq!(c.tid.as_deref(), Some("t1"));
        assert_eq!(c.exp, Some(42));
        assert!(decode_claims("opaque").is_none());
    }
}
