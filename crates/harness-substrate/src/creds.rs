//! Session credentials captured from the browser.

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use url::Url;

use crate::jwt::decode_claims;

pub const DEFAULT_HOST: &str = "wss://substrate.office.com/m365Copilot/Chathub";

#[derive(Debug, thiserror::Error)]
pub enum CredError {
    #[error("that does not look like a chathub URL or an access token")]
    Unrecognized,
    #[error("the URL has no access_token parameter; copy the full chathub request URL")]
    NoToken,
    #[error("the token has no oid/tid claims; paste the full chathub URL instead")]
    NoIdentity,
    #[error("invalid URL: {0}")]
    Url(#[from] url::ParseError),
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct Credentials {
    /// Chathub WebSocket URL with the access_token parameter removed.
    pub endpoint: String,
    pub access_token: String,
    pub oid: Option<String>,
    pub tid: Option<String>,
    pub user: Option<String>,
    /// Unix seconds.
    pub expires_at: Option<u64>,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("endpoint", &self.endpoint)
            .field("access_token", &"<redacted>")
            .field("user", &self.user)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl Credentials {
    /// Accepts the full chathub URL copied from DevTools (preferred) or a bare
    /// JWT access token.
    pub fn from_input(input: &str) -> Result<Self, CredError> {
        let input = input.trim().trim_matches('"');
        if input.starts_with("wss://")
            || input.starts_with("https://")
            || input.starts_with("ws://")
        {
            let mut url = Url::parse(input)?;
            if url.scheme() == "https" {
                let _ = url.set_scheme("wss");
            }
            let token = url
                .query_pairs()
                .find(|(k, _)| k.eq_ignore_ascii_case("access_token"))
                .map(|(_, v)| v.into_owned())
                .ok_or(CredError::NoToken)?;
            let kept: Vec<(String, String)> = url
                .query_pairs()
                .filter(|(k, _)| !k.eq_ignore_ascii_case("access_token"))
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            url.set_query(None);
            if !kept.is_empty() {
                url.query_pairs_mut().extend_pairs(kept);
            }
            Ok(Self::with_token(url.to_string(), token))
        } else if input.split('.').count() == 3 && !input.contains(char::is_whitespace) {
            let claims = decode_claims(input).ok_or(CredError::Unrecognized)?;
            let (Some(oid), Some(tid)) = (claims.oid.clone(), claims.tid.clone()) else {
                return Err(CredError::NoIdentity);
            };
            Ok(Self::with_token(
                format!("{DEFAULT_HOST}/{oid}@{tid}"),
                input.to_string(),
            ))
        } else {
            Err(CredError::Unrecognized)
        }
    }

    fn with_token(endpoint: String, access_token: String) -> Self {
        let claims = decode_claims(&access_token).unwrap_or_default();
        Self {
            endpoint,
            oid: claims.oid,
            tid: claims.tid,
            user: claims.upn.or(claims.preferred_username),
            expires_at: claims.exp,
            access_token,
        }
    }

    /// The URL to connect to, with the current token and fresh per-connection
    /// ids. A captured URL's `ConversationId` becomes `conversation_id`, which
    /// must equal the invocation's `conversationId` or the hub answers
    /// `InvalidRequest`.
    pub fn connection_url(&self, conversation_id: &str) -> Result<Url, CredError> {
        let mut url = Url::parse(&self.endpoint)?;
        let pairs: Vec<(String, String)> = url
            .query_pairs()
            .map(|(k, v)| {
                // Session and request ids in a captured URL belong to the
                // browser's connection; use fresh ones.
                let lower = k.to_ascii_lowercase();
                let v = if lower == "conversationid" {
                    conversation_id.to_string()
                } else if lower.contains("sessionid") || lower.contains("clientrequestid") {
                    uuid::Uuid::new_v4().to_string()
                } else {
                    v.into_owned()
                };
                (k.into_owned(), v)
            })
            .collect();
        url.set_query(None);
        {
            let mut q = url.query_pairs_mut();
            q.extend_pairs(pairs);
            q.append_pair("access_token", &self.access_token);
        }
        Ok(url)
    }

    pub fn seconds_left(&self) -> Option<i64> {
        self.expires_at.map(|e| e as i64 - now_secs() as i64)
    }

    /// Expired, or expiring within a minute.
    pub fn is_expired(&self) -> bool {
        self.seconds_left().is_some_and(|s| s < 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jwt::fake_token;

    #[test]
    fn parses_captured_url() {
        let token = fake_token("o1", "t1", now_secs() + 3600);
        let input = format!(
            "wss://substrate.office.com/m365Copilot/Chathub/o1@t1?clientRequestId=abc&X-SessionId=s1&ConversationId=old&access_token={token}&source=%22officeweb%22"
        );
        let c = Credentials::from_input(&input).unwrap();
        assert!(!c.endpoint.contains("access_token"));
        assert!(c.endpoint.contains("source="));
        assert_eq!(c.oid.as_deref(), Some("o1"));
        assert!(!c.is_expired());
        let url = c.connection_url("conv-1").unwrap().to_string();
        assert!(url.contains("ConversationId=conv-1"), "{url}");
        assert!(url.contains(&format!("access_token={token}")));
        assert!(
            !url.contains("clientRequestId=abc"),
            "fresh request id expected: {url}"
        );
        assert!(!format!("{c:?}").contains(&token));
    }

    #[test]
    fn builds_endpoint_from_bare_token() {
        let token = fake_token("o2", "t2", 1);
        let c = Credentials::from_input(&token).unwrap();
        assert_eq!(c.endpoint, format!("{DEFAULT_HOST}/o2@t2"));
        assert!(c.is_expired());
    }

    #[test]
    fn rejects_url_without_token() {
        assert!(matches!(
            Credentials::from_input("wss://substrate.office.com/x?y=1"),
            Err(CredError::NoToken)
        ));
        assert!(matches!(
            Credentials::from_input("hello"),
            Err(CredError::Unrecognized)
        ));
    }
}
