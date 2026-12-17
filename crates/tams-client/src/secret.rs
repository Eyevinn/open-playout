//! Secret handling and URL hygiene helpers.

use std::fmt;

/// A secret string (token). `Debug` is redacted and there is no `Display`.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(s: impl Into<String>) -> Self {
        Secret(s.into())
    }
    /// The raw value. Only call this where it goes on the wire.
    pub fn expose(&self) -> &str {
        &self.0
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret([redacted])")
    }
}

impl From<String> for Secret {
    fn from(s: String) -> Self {
        Secret(s)
    }
}

impl From<&str> for Secret {
    fn from(s: &str) -> Self {
        Secret(s.to_string())
    }
}

/// A URL safe for logs and errors: scheme, host, port and path only. Presigned
/// object URLs carry their signature in the query; user info can carry a secret.
// Adapted from Eyevinn/strom backend/src/client_auth.rs (Apache-2.0).
pub fn redact_url(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(mut u) => {
            u.set_query(None);
            u.set_fragment(None);
            let _ = u.set_username("");
            let _ = u.set_password(None);
            u.to_string()
        }
        Err(_) => url.split(['?', '#']).next().unwrap_or_default().to_string(),
    }
}

/// Same scheme, host and port.
// Adapted from Eyevinn/strom backend/src/client_auth.rs (Apache-2.0).
pub fn same_origin(a: &reqwest::Url, b: &reqwest::Url) -> bool {
    a.origin() == b.origin()
}

/// Redirect policy for requests that carry credentials: follow only within the
/// origin of the first request (max 10 hops); a refused hop comes back as the 3xx.
// Adapted from Eyevinn/strom backend/src/client_auth.rs (Apache-2.0).
pub(crate) fn same_origin_redirects() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let leaves_origin = attempt
            .previous()
            .first()
            .is_some_and(|first| !same_origin(first, attempt.url()));
        if leaves_origin || attempt.previous().len() >= 10 {
            attempt.stop()
        } else {
            attempt.follow()
        }
    })
}

/// Longest response-body excerpt kept in an error.
const MAX_ERROR_BODY_CHARS: usize = 300;

/// Bound a (possibly hostile) response body for inclusion in an error message.
pub(crate) fn bounded(mut body: String) -> String {
    if let Some((cut, _)) = body.char_indices().nth(MAX_ERROR_BODY_CHARS) {
        body.truncate(cut);
        body.push_str("...");
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_debug_is_redacted() {
        let s = Secret::new("hunter2");
        assert!(!format!("{s:?}").contains("hunter2"));
        assert!(!format!("{:?}", Some(&s)).contains("hunter2"));
    }

    #[test]
    fn redaction_drops_query_and_user_info() {
        assert_eq!(
            redact_url(
                "https://u:p@s3.example.com/b/o.ts?X-Amz-Signature=abc&X-Amz-Credential=k#f"
            ),
            "https://s3.example.com/b/o.ts"
        );
        assert_eq!(redact_url("not a url?sig=1"), "not a url");
    }

    #[test]
    fn origins() {
        let u = |s| reqwest::Url::parse(s).unwrap();
        assert!(same_origin(
            &u("https://a.example/x"),
            &u("https://a.example:443/y")
        ));
        assert!(!same_origin(
            &u("https://a.example"),
            &u("http://a.example")
        ));
        assert!(!same_origin(
            &u("https://a.example"),
            &u("https://a.example:8443")
        ));
        assert!(!same_origin(
            &u("https://a.example"),
            &u("https://b.example")
        ));
    }

    #[test]
    fn bounded_truncates() {
        assert_eq!(bounded("x".repeat(1000)).chars().count(), 303);
        assert_eq!(bounded("ok".into()), "ok");
    }
}
