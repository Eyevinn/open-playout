//! Blocking segment download with URL failover and retries.
//!
//! Segment URLs are presigned: they carry their own authorisation in the query string and
//! we send NO credentials of our own (no Authorization header, no cookies, no default
//! headers). Because the query string is a secret, it is never logged: all messages go
//! through [`redact_url`] / [`redact_text`].

use playout_core::MediaSegment;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct HttpConfig {
    pub connect_timeout: Duration,
    /// Whole-request timeout (connect + headers + body).
    pub request_timeout: Duration,
    /// Passes over the whole URL list before the segment is given up.
    pub max_rounds: u32,
    pub backoff_initial: Duration,
    pub backoff_max: Duration,
    pub max_segment_bytes: u64,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(5),
            request_timeout: Duration::from_secs(30),
            max_rounds: 3,
            backoff_initial: Duration::from_millis(250),
            backoff_max: Duration::from_secs(2),
            max_segment_bytes: 512 * 1024 * 1024,
        }
    }
}

/// Counters for one fetch.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FetchCounts {
    /// Further rounds over the URL list after a failed round.
    pub retries: u64,
    /// Times the next URL was tried after a failure.
    pub failovers: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    #[error("segment {object_id} has no URLs")]
    NoUrls { object_id: String },
    #[error("segment {object_id} could not be fetched: {last}")]
    Failed { object_id: String, last: String },
    #[error("fetch cancelled")]
    Cancelled,
}

/// Removes query string, fragment and userinfo from a URL, for logging.
pub fn redact_url(url: &str) -> String {
    let (scheme, rest) = match url.split_once("://") {
        Some((s, r)) => (format!("{s}://"), r),
        None => (String::new(), url),
    };
    let end = rest.find(['?', '#']).unwrap_or(rest.len());
    let rest = &rest[..end];
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    let host = authority.rsplit('@').next().unwrap_or(authority);
    format!("{scheme}{host}{path}")
}

/// Redacts every URL embedded in free text (error messages from the HTTP stack include
/// the request URL).
pub fn redact_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find("://") {
        // Start of the scheme.
        let start = rest[..i]
            .rfind(|c: char| !c.is_ascii_alphanumeric() && c != '+' && c != '.' && c != '-')
            .map(|p| p + 1)
            .unwrap_or(0);
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        let end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | '"' | '\'' | '>' | ','))
            .unwrap_or(tail.len());
        out.push_str(&redact_url(&tail[..end]));
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

/// Asks the resolver for fresh URLs of a segment (presigned URLs expire).
pub type UrlRefresh = Arc<dyn Fn(&MediaSegment) -> Option<Vec<String>> + Send + Sync>;

struct Attempt {
    message: String,
    /// HTTP 401/403: typically an expired presigned URL.
    expired: bool,
    /// Retrying the same URL will not help (4xx other than 408/429).
    permanent: bool,
}

pub struct SegmentFetcher {
    client: reqwest::blocking::Client,
    cfg: HttpConfig,
}

impl SegmentFetcher {
    /// Must be created and dropped outside of an async runtime (blocking client).
    pub fn new(cfg: HttpConfig) -> Result<Self, String> {
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(cfg.connect_timeout)
            .timeout(cfg.request_timeout)
            .redirect(reqwest::redirect::Policy::limited(3))
            // No default headers, no cookie store, no credentials of ours.
            .build()
            .map_err(|e| redact_text(&e.without_url().to_string()))?;
        Ok(Self { client, cfg })
    }

    fn get_once(&self, url: &str) -> Result<Vec<u8>, Attempt> {
        let fail = |message: String, permanent: bool| Attempt {
            message,
            expired: false,
            permanent,
        };
        let resp = self
            .client
            .get(url)
            .send()
            .map_err(|e| fail(redact_text(&e.without_url().to_string()), false))?;
        let status = resp.status();
        if !status.is_success() {
            let permanent = status.is_client_error()
                && status != reqwest::StatusCode::REQUEST_TIMEOUT
                && status != reqwest::StatusCode::TOO_MANY_REQUESTS;
            let mut a = fail(format!("HTTP {}", status.as_u16()), permanent);
            a.expired = matches!(status.as_u16(), 401 | 403);
            return Err(a);
        }
        if resp
            .content_length()
            .is_some_and(|l| l > self.cfg.max_segment_bytes)
        {
            return Err(fail(
                "segment larger than the configured limit".into(),
                true,
            ));
        }
        let mut body =
            Vec::with_capacity(resp.content_length().unwrap_or(0).min(64 << 20) as usize);
        resp.take(self.cfg.max_segment_bytes + 1)
            .read_to_end(&mut body)
            .map_err(|e| {
                fail(
                    format!("body read failed: {}", redact_text(&e.to_string())),
                    false,
                )
            })?;
        if body.len() as u64 > self.cfg.max_segment_bytes {
            return Err(fail(
                "segment larger than the configured limit".into(),
                true,
            ));
        }
        if body.is_empty() {
            return Err(fail("empty body".into(), false));
        }
        Ok(body)
    }

    /// Downloads a segment: URLs are tried in order; after a failed pass over all of them
    /// the pass is repeated with exponential backoff, up to `max_rounds`. When every URL
    /// failed with 401/403 (expired presigned URLs) and a `refresh` callback is given,
    /// fresh URLs are requested once and tried the same way.
    pub fn fetch(
        &self,
        seg: &MediaSegment,
        cancel: &AtomicBool,
        refresh: Option<&UrlRefresh>,
    ) -> (Result<Vec<u8>, FetchError>, FetchCounts) {
        let mut counts = FetchCounts::default();
        let (res, expired) = self.fetch_urls(&seg.object_id, &seg.urls, cancel, &mut counts);
        if res.is_ok() || !expired || cancel.load(Ordering::Acquire) {
            return (res, counts);
        }
        let Some(refresh) = refresh else {
            return (res, counts);
        };
        tracing::warn!(object_id = %seg.object_id, "segment URLs rejected (expired?); asking the resolver for fresh ones");
        match refresh(seg) {
            Some(urls) if !urls.is_empty() => {
                counts.retries += 1;
                let (res, _) = self.fetch_urls(&seg.object_id, &urls, cancel, &mut counts);
                (res, counts)
            }
            _ => (res, counts),
        }
    }

    /// Returns the result and whether an expiry-type rejection (401/403) was seen.
    fn fetch_urls(
        &self,
        object_id: &str,
        urls: &[String],
        cancel: &AtomicBool,
        counts: &mut FetchCounts,
    ) -> (Result<Vec<u8>, FetchError>, bool) {
        if urls.is_empty() {
            return (
                Err(FetchError::NoUrls {
                    object_id: object_id.to_string(),
                }),
                false,
            );
        }
        let mut last = String::new();
        let mut expired = false;
        let mut backoff = self.cfg.backoff_initial;
        for round in 0..self.cfg.max_rounds.max(1) {
            if round > 0 {
                counts.retries += 1;
                if !sleep_cancellable(backoff, cancel) {
                    return (Err(FetchError::Cancelled), expired);
                }
                backoff = (backoff * 2).min(self.cfg.backoff_max);
            }
            let mut all_permanent = true;
            for (i, url) in urls.iter().enumerate() {
                if cancel.load(Ordering::Acquire) {
                    return (Err(FetchError::Cancelled), expired);
                }
                if i > 0 {
                    counts.failovers += 1;
                }
                match self.get_once(url) {
                    Ok(b) => return (Ok(b), false),
                    Err(a) => {
                        tracing::warn!(
                            object_id = %object_id,
                            url = %redact_url(url),
                            round,
                            error = %a.message,
                            "segment fetch failed"
                        );
                        all_permanent &= a.permanent;
                        expired |= a.expired;
                        last = format!("{}: {}", redact_url(url), a.message);
                    }
                }
            }
            if all_permanent {
                break;
            }
        }
        (
            Err(FetchError::Failed {
                object_id: object_id.to_string(),
                last,
            }),
            expired,
        )
    }
}

fn sleep_cancellable(d: Duration, cancel: &AtomicBool) -> bool {
    let end = Instant::now() + d;
    while Instant::now() < end {
        if cancel.load(Ordering::Acquire) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10).min(d));
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_query_fragment_and_userinfo() {
        assert_eq!(
            redact_url("https://bucket.s3.example.com/a/b.ts?X-Amz-Signature=secret&x=1#f"),
            "https://bucket.s3.example.com/a/b.ts"
        );
        assert_eq!(
            redact_url("http://user:pw@host:8080/p?q=1"),
            "http://host:8080/p"
        );
        assert_eq!(redact_url("http://h"), "http://h");
    }

    #[test]
    fn redacts_urls_in_text() {
        let t = redact_text(
            "error sending request for url (https://h.example/o.ts?sig=SECRET): timed out; retry http://x/y?z=SECRET2",
        );
        assert!(!t.contains("SECRET"), "{t}");
        assert!(t.contains("https://h.example/o.ts)"), "{t}");
        assert!(t.contains("http://x/y"), "{t}");
    }
}
