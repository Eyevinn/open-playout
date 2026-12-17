//! SRT output configuration parsed from an `srt://` URI (ADR 0001 §5: caller mode only).

use std::fmt;

#[derive(Debug, thiserror::Error)]
pub enum SrtUriError {
    #[error("invalid SRT uri '{0}': {1}")]
    Invalid(String, String),
    #[error("only SRT caller mode is supported (ADR 0001 §5), got mode={0}")]
    UnsupportedMode(String),
}

/// SRT caller configuration. `passphrase` is never printed.
#[derive(Clone, PartialEq, Eq)]
pub struct SrtConfig {
    pub host: String,
    pub port: u16,
    pub streamid: Option<String>,
    pub passphrase: Option<String>,
    /// SRT latency in milliseconds.
    pub latency_ms: Option<u32>,
}

impl fmt::Debug for SrtConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SrtConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("streamid", &self.streamid)
            .field(
                "passphrase",
                &self.passphrase.as_ref().map(|_| "<redacted>"),
            )
            .field("latency_ms", &self.latency_ms)
            .finish()
    }
}

impl fmt::Display for SrtConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "srt://{}:{} (caller", self.host, self.port)?;
        if let Some(s) = &self.streamid {
            write!(f, ", streamid={s}")?;
        }
        if let Some(l) = self.latency_ms {
            write!(f, ", latency={l}ms")?;
        }
        if self.passphrase.is_some() {
            write!(f, ", encrypted")?;
        }
        write!(f, ")")
    }
}

impl SrtConfig {
    pub fn parse(uri: &str) -> Result<Self, SrtUriError> {
        let bad = |m: &str| SrtUriError::Invalid(redact(uri), m.to_string());
        let rest = uri
            .strip_prefix("srt://")
            .ok_or_else(|| bad("scheme must be srt://"))?;
        let (authority, query) = match rest.split_once('?') {
            Some((a, q)) => (a, q),
            None => (rest, ""),
        };
        let authority = authority.trim_end_matches('/');
        let (host, port) = authority
            .rsplit_once(':')
            .ok_or_else(|| bad("missing :PORT"))?;
        let host = host.trim_start_matches('[').trim_end_matches(']');
        if host.is_empty() {
            return Err(bad("missing host (caller mode needs a remote host)"));
        }
        let port: u16 = port.parse().map_err(|_| bad("invalid port"))?;

        let mut cfg = SrtConfig {
            host: host.to_string(),
            port,
            streamid: None,
            passphrase: None,
            latency_ms: None,
        };
        for pair in query.split('&').filter(|p| !p.is_empty()) {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            let v = percent_decode(v);
            match k {
                "streamid" => cfg.streamid = Some(v),
                "passphrase" => cfg.passphrase = Some(v),
                "latency" => {
                    cfg.latency_ms = Some(v.parse().map_err(|_| bad("latency must be integer ms"))?)
                }
                "mode" => {
                    if v != "caller" {
                        return Err(SrtUriError::UnsupportedMode(v));
                    }
                }
                other => tracing::warn!(param = other, "ignoring unsupported SRT uri parameter"),
            }
        }
        if let Some(p) = &cfg.passphrase {
            if !(10..=79).contains(&p.len()) {
                return Err(bad("passphrase must be 10..79 characters"));
            }
        }
        Ok(cfg)
    }
}

/// Strip every passphrase from a URI before it appears in an error message.
///
/// Parses the query like `parse` does: splits on `&` and blanks the value of each
/// pair whose (percent-decoded, case-insensitive) key is `passphrase`, so repeated
/// or oddly cased parameters are covered too.
fn redact(uri: &str) -> String {
    let Some((base, query)) = uri.split_once('?') else {
        return uri.to_string();
    };
    let pairs: Vec<String> = query
        .split('&')
        .map(|pair| {
            let key = pair.split_once('=').map_or(pair, |(k, _)| k);
            if percent_decode(key).eq_ignore_ascii_case("passphrase") {
                format!("{key}=<redacted>")
            } else {
                pair.to_string()
            }
        })
        .collect();
    format!("{base}?{}", pairs.join("&"))
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    #[test]
    fn redact_hides_every_passphrase() {
        let r = redact("srt://h:1?passphrase=a&streamid=x&PassPhrase=b&pass%70hrase=c");
        assert!(
            !r.contains("=a") && !r.contains("=b") && !r.contains("=c"),
            "{r}"
        );
        assert!(r.contains("streamid=x"));
    }

    use super::*;

    #[test]
    fn parses_full_uri() {
        let c = SrtConfig::parse(
            "srt://splice.example.com:9000?streamid=live/abc&passphrase=supersecret123&latency=250",
        )
        .unwrap();
        assert_eq!(c.host, "splice.example.com");
        assert_eq!(c.port, 9000);
        assert_eq!(c.streamid.as_deref(), Some("live/abc"));
        assert_eq!(c.latency_ms, Some(250));
        assert!(!format!("{c:?}{c}").contains("supersecret123"));
    }

    #[test]
    fn decodes_percent_streamid() {
        let c = SrtConfig::parse("srt://127.0.0.1:9000?streamid=%23!::r=a,m=publish").unwrap();
        assert_eq!(c.streamid.as_deref(), Some("#!::r=a,m=publish"));
    }

    #[test]
    fn rejects_listener_and_bad_uris() {
        assert!(matches!(
            SrtConfig::parse("srt://h:1?mode=listener"),
            Err(SrtUriError::UnsupportedMode(_))
        ));
        assert!(SrtConfig::parse("udp://h:1").is_err());
        assert!(SrtConfig::parse("srt://:9000").is_err());
        assert!(SrtConfig::parse("srt://h").is_err());
        assert!(SrtConfig::parse("srt://h:1?passphrase=short").is_err());
        let e = SrtConfig::parse("srt://h:1?passphrase=short").unwrap_err();
        assert!(!e.to_string().contains("short&") && e.to_string().contains("<redacted>"));
    }
}
