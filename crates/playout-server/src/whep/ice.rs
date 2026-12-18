//! ICE server handling for the WHEP endpoint (decisions D6, D8, D9 of `docs/ARCHITECTURE.md`).
//!
//! Pure functions, no I/O: time is injected so tests are deterministic. Secrets only travel inside
//! [`SecretString`]; the derived REST credential is deliberately exposed only by [`link_headers`]
//! (POST response) and handed to the pipeline through [`SessionIce`].

use super::tls_shim::TlsShims;
use super::{IceSettings, RestCredConfig};
use base64::Engine;
use hmac::{Hmac, Mac};
use playout_pipeline::monitor::{IcePolicy, IceServer, SecretString, SessionIce};
use sha1::Sha1;
use std::time::Duration;

type HmacSha1 = Hmac<Sha1>;

/// Label suffix of the credentials minted for our own (server side) webrtcbin, so the client and
/// server credentials of one session differ and a leaked client credential is not the server's.
const SERVER_LABEL_SUFFIX: &str = "-srv";

/// TURN REST API credentials (coturn `use-auth-secret`): `username = "<expiry>:<label>"`,
/// `credential = base64(HMAC-SHA1(secret, username))`, `expiry = now + ttl`.
pub fn rest_credentials(
    secret: &SecretString,
    label: &str,
    now_unix: u64,
    ttl: Duration,
) -> (String, SecretString) {
    let username = format!("{}:{}", now_unix.saturating_add(ttl.as_secs()), label);
    // HMAC accepts keys of any length, so `new_from_slice` cannot fail.
    let mut mac = HmacSha1::new_from_slice(secret.expose().as_bytes()).expect("hmac key length");
    mac.update(username.as_bytes());
    let tag = mac.finalize().into_bytes();
    let credential = base64::engine::general_purpose::STANDARD.encode(tag);
    (username, SecretString::new(credential))
}

fn is_turn(url: &str) -> bool {
    url.starts_with("turn:") || url.starts_with("turns:")
}

fn credentials(
    cfg: &IceSettings,
    label_suffix: &str,
    now_unix: u64,
) -> Option<(String, SecretString)> {
    if let Some(RestCredConfig { secret, ttl, label }) = &cfg.rest {
        // REST wins over static credentials (D8).
        let label = format!("{label}{label_suffix}");
        return Some(rest_credentials(secret, &label, now_unix, *ttl));
    }
    cfg.static_cred.clone()
}

/// ICE servers handed to the client (Link headers). `turns:` URLs are passed unchanged: the
/// browser does real TLS. Without `with_credentials` TURN entries carry no username/credential.
pub fn client_ice_servers(
    cfg: &IceSettings,
    now_unix: u64,
    with_credentials: bool,
) -> Vec<IceServer> {
    let mut out = Vec::new();
    for url in &cfg.stun_urls {
        out.push(IceServer {
            urls: vec![url.clone()],
            username: None,
            credential: None,
        });
    }
    let creds = if with_credentials {
        credentials(cfg, "", now_unix)
    } else {
        None
    };
    for url in cfg.turn_urls.iter().filter(|u| is_turn(u)) {
        out.push(IceServer {
            urls: vec![url.clone()],
            username: creds.as_ref().map(|c| c.0.clone()),
            credential: creds.as_ref().map(|c| c.1.clone()),
        });
    }
    out
}

/// ICE servers and policy for one session's own `webrtcbin`: fresh credentials, `turns:` replaced
/// by the loopback TLS shim URL when a shim is in use (D6).
pub fn session_ice(cfg: &IceSettings, shim: &TlsShims, now_unix: u64) -> SessionIce {
    let creds = credentials(cfg, SERVER_LABEL_SUFFIX, now_unix);
    let mut servers = Vec::new();
    for url in &cfg.stun_urls {
        servers.push(IceServer {
            urls: vec![url.clone()],
            username: None,
            credential: None,
        });
    }
    for url in cfg.turn_urls.iter().filter(|u| is_turn(u)) {
        let relay = cfg.policy == IcePolicy::Relay;
        let udp = relay_protocol(url) == "udp";
        let mapped = if relay && udp && cfg.allow_udp {
            // Opt-in (`WHEP_TURN_ALLOW_UDP`): libnice allocates over UDP itself, from a real host
            // interface socket (the loopback-only local address is not forced for this URL).
            with_transport(url)
        } else if url.starts_with("turns:") || relay {
            // libnice would send plaintext on turns://, and under relay policy it only reaches
            // loopback: everything goes through a forwarder; no forwarder (e.g. UDP) -> dropped.
            match shim.map(url) {
                Some(m) => m,
                None => continue,
            }
        } else {
            with_transport(url)
        };
        servers.push(IceServer {
            urls: vec![mapped],
            username: creds.as_ref().map(|c| c.0.clone()),
            credential: creds.as_ref().map(|c| c.1.clone()),
        });
    }
    let max_age = cfg.rest.as_ref().map(|r| {
        // Allocations cannot be refreshed after expiry: close one minute early (never below a third of a short TTL).
        r.ttl.saturating_sub(Duration::from_secs(60)).max(r.ttl / 3)
    });
    SessionIce {
        servers,
        policy: cfg.policy,
        max_age,
    }
}

/// Transport our TURN allocation uses for a configured URL: `turns:` -> `tls`, `transport=tcp` ->
/// `tcp`, otherwise `udp`. (webrtcbin stats carry no relay protocol, so the whep layer derives it.)
pub fn relay_protocol(url: &str) -> &'static str {
    if url.starts_with("turns:") {
        "tls"
    } else if url.contains("transport=tcp") {
        "tcp"
    } else {
        "udp"
    }
}

/// Distinct relay protocols the server can use, in order of first appearance. Under relay policy
/// UDP URLs only count when `WHEP_TURN_ALLOW_UDP` is set (otherwise they are dropped server side).
pub fn relay_protocols(cfg: &IceSettings) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    for u in cfg.turn_urls.iter().filter(|u| is_turn(u)) {
        let p = relay_protocol(u);
        if p == "udp" && cfg.policy == IcePolicy::Relay && !cfg.allow_udp {
            continue;
        }
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

/// Server-side `turn:` URLs always carry an explicit `transport=` (libnice defaults are unreliable).
fn with_transport(url: &str) -> String {
    if url.contains("transport=") {
        url.to_string()
    } else if url.contains('?') {
        format!("{url}&transport=udp")
    } else {
        format!("{url}?transport=udp")
    }
}

/// Replace characters that would break a header value or the `<...>` URI reference.
fn sanitize_uri(url: &str) -> String {
    let mut s = String::with_capacity(url.len());
    for c in url.chars() {
        match c {
            '>' | '<' | '"' | ' ' => s.push_str(&format!("%{:02X}", c as u32)),
            c if c.is_control() => {}
            c => s.push(c),
        }
    }
    s
}

/// Escape for an HTTP quoted-string: `\` and `"` are backslash-escaped, control characters dropped
/// (no header injection through CR/LF).
fn quote(v: &str) -> String {
    let mut s = String::with_capacity(v.len() + 2);
    s.push('"');
    for c in v.chars() {
        match c {
            '"' | '\\' => {
                s.push('\\');
                s.push(c);
            }
            c if c.is_control() => {}
            c => s.push(c),
        }
    }
    s.push('"');
    s
}

/// One `Link` header value per ICE server URL (RFC 9725 section 4.4):
/// `<turn:h:3478?transport=tcp>; rel="ice-server"; username="..."; credential="..."; credential-type="password"`.
/// This function exposes credentials; callers decide whether to pass servers that carry any.
pub fn link_headers(servers: &[IceServer]) -> Vec<String> {
    let mut out = Vec::new();
    for srv in servers {
        for url in &srv.urls {
            let mut h = format!("<{}>; rel=\"ice-server\"", sanitize_uri(url));
            if let (Some(u), Some(c)) = (&srv.username, &srv.credential) {
                h.push_str(&format!(
                    "; username={}; credential={}; credential-type=\"password\"",
                    quote(u),
                    quote(c.expose())
                ));
            }
            out.push(h);
        }
    }
    out
}

/// Parsed `application/trickle-ice-sdpfrag` body.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Frag {
    pub mid: Option<String>,
    pub mline_index: Option<u32>,
    /// `a=candidate:` lines without the `a=` prefix.
    pub candidates: Vec<String>,
    pub end_of_candidates: bool,
    /// Present together = ICE restart.
    pub ufrag: Option<String>,
    pub pwd: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid sdpfrag: {0}")]
pub struct FragError(pub String);

fn bad(m: &str) -> FragError {
    FragError(m.to_string())
}

/// Parse a trickle-ICE SDP fragment (RFC 8840): `a=ice-ufrag`, `a=ice-pwd`, `a=candidate:`,
/// `a=end-of-candidates`, optional `m=`/`a=mid` section markers. Unknown attributes are ignored.
pub fn parse_sdpfrag(body: &str) -> Result<Frag, FragError> {
    let mut f = Frag::default();
    let mut section: Option<u32> = None;
    let mut seen = false;
    for raw in body.split('\n') {
        let line = raw.trim_end_matches('\r').trim();
        if line.is_empty() {
            continue;
        }
        if line.chars().any(|c| c.is_control()) {
            return Err(bad("control character"));
        }
        if let Some(rest) = line.strip_prefix("m=") {
            if rest.is_empty() {
                return Err(bad("empty m= line"));
            }
            section = Some(section.map_or(0, |i| i + 1));
            seen = true;
            continue;
        }
        let Some(attr) = line.strip_prefix("a=") else {
            // v=, o=, s=, t=, c= are legal in a fragment and irrelevant here.
            if line.len() >= 2 && line.as_bytes()[1] == b'=' {
                continue;
            }
            return Err(bad("not an SDP line"));
        };
        seen = true;
        if let Some(v) = attr.strip_prefix("ice-ufrag:") {
            if v.is_empty() || v.contains(' ') {
                return Err(bad("ice-ufrag"));
            }
            f.ufrag = Some(v.to_string());
        } else if let Some(v) = attr.strip_prefix("ice-pwd:") {
            if v.is_empty() || v.contains(' ') {
                return Err(bad("ice-pwd"));
            }
            f.pwd = Some(v.to_string());
        } else if let Some(v) = attr.strip_prefix("mid:") {
            if f.mid.is_none() {
                f.mid = Some(v.to_string());
            }
        } else if attr.starts_with("candidate:") {
            if attr.split_whitespace().count() < 8 {
                return Err(bad("candidate"));
            }
            if f.candidates.is_empty() {
                f.mline_index = section;
            }
            f.candidates.push(attr.to_string());
        } else if attr == "end-of-candidates" {
            f.end_of_candidates = true;
        }
    }
    if !seen {
        return Err(bad("empty"));
    }
    if f.ufrag.is_some() != f.pwd.is_some() {
        return Err(bad("ice-ufrag and ice-pwd must come together"));
    }
    if f.ufrag.is_none() && f.candidates.is_empty() && !f.end_of_candidates {
        return Err(bad("nothing actionable"));
    }
    Ok(f)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> IceSettings {
        IceSettings {
            policy: IcePolicy::Relay,
            stun_urls: vec!["stun:stun.test:3478".into()],
            turn_urls: vec![
                "turn:turn.test:3478?transport=tcp".into(),
                "turns:turn.test:5349?transport=tcp".into(),
            ],
            static_cred: None,
            rest: None,
            tls_ca_file: None::<std::path::PathBuf>,
            allow_udp: false,
        }
    }

    fn rest_settings(ttl: u64) -> IceSettings {
        let mut s = settings();
        s.rest = Some(RestCredConfig {
            secret: SecretString::new("unit-test-secret"),
            ttl: Duration::from_secs(ttl),
            label: "playout".into(),
        });
        s
    }

    /// Pinned vector: `printf '1767225600:playout' | openssl dgst -sha1 -hmac 'unit-test-secret' -binary | base64`.
    #[test]
    fn rest_credential_matches_openssl_vector() {
        let (u, c) = rest_credentials(
            &SecretString::new("unit-test-secret"),
            "playout",
            1_767_225_600 - 3600,
            Duration::from_secs(3600),
        );
        assert_eq!(u, "1767225600:playout");
        assert_eq!(c.expose(), "F8r/+sjFdsejUkeulTg97t/FMA4=");
    }

    /// `printf '1700003600:a b' | openssl dgst -sha1 -hmac 'k' -binary | base64`.
    #[test]
    fn rest_credential_label_with_space() {
        let (u, c) = rest_credentials(
            &SecretString::new("k"),
            "a b",
            1_700_000_000,
            Duration::from_secs(3600),
        );
        assert_eq!(u, "1700003600:a b");
        assert_eq!(c.expose(), "VW0gIoSYTd/dnLKGNn49gQ8b+c0=");
    }

    #[test]
    fn client_servers_without_credentials_have_none() {
        let s = rest_settings(3600);
        let servers = client_ice_servers(&s, 1000, false);
        assert_eq!(servers.len(), 3);
        assert!(servers
            .iter()
            .all(|s| s.username.is_none() && s.credential.is_none()));
        let hdrs = link_headers(&servers).join("\n");
        assert!(!hdrs.contains("credential"), "{hdrs}");
    }

    #[test]
    fn client_servers_rest_credentials_and_urls_unchanged() {
        let s = rest_settings(3600);
        let servers = client_ice_servers(&s, 1_767_225_600 - 3600, true);
        assert_eq!(servers[0].urls, vec!["stun:stun.test:3478"]);
        assert_eq!(servers[2].urls, vec!["turns:turn.test:5349?transport=tcp"]);
        assert_eq!(servers[1].username.as_deref(), Some("1767225600:playout"));
        assert_eq!(
            servers[1].credential.as_ref().unwrap().expose(),
            "F8r/+sjFdsejUkeulTg97t/FMA4="
        );
    }

    #[test]
    fn static_credentials_verbatim_and_rest_wins() {
        let mut s = settings();
        s.static_cred = Some(("alice".into(), SecretString::new("pw")));
        let servers = client_ice_servers(&s, 5, true);
        assert_eq!(servers[1].username.as_deref(), Some("alice"));
        assert_eq!(servers[1].credential.as_ref().unwrap().expose(), "pw");
        let mut both = rest_settings(60);
        both.static_cred = s.static_cred.clone();
        let servers = client_ice_servers(&both, 5, true);
        assert_eq!(servers[1].username.as_deref(), Some("65:playout"));
    }

    #[test]
    fn server_and_client_rest_credentials_differ() {
        let mut s = rest_settings(3600);
        s.policy = IcePolicy::All;
        let client = client_ice_servers(&s, 100, true);
        let shim = TlsShims::none();
        let sess = session_ice(&s, &shim, 100);
        assert_ne!(client[1].username, sess.servers[1].username);
        assert_ne!(
            client[1].credential.as_ref().unwrap().expose(),
            sess.servers[1].credential.as_ref().unwrap().expose()
        );
        assert_eq!(sess.policy, IcePolicy::All);
    }

    #[test]
    fn session_max_age_is_ttl_minus_margin() {
        let shim = TlsShims::none();
        assert_eq!(
            session_ice(&rest_settings(3600), &shim, 0).max_age,
            Some(Duration::from_secs(3540))
        );
        assert_eq!(
            session_ice(&rest_settings(90), &shim, 0).max_age,
            Some(Duration::from_secs(30))
        );
        assert_eq!(
            session_ice(&rest_settings(45), &shim, 0).max_age,
            Some(Duration::from_secs(15))
        );
        let mut st = settings();
        st.static_cred = Some(("a".into(), SecretString::new("b")));
        assert_eq!(session_ice(&st, &shim, 0).max_age, None);
    }

    #[test]
    fn relay_protocol_from_url() {
        assert_eq!(relay_protocol("turns:h:5349?transport=tcp"), "tls");
        assert_eq!(relay_protocol("turns:h"), "tls");
        assert_eq!(relay_protocol("turn:h:3478?transport=tcp"), "tcp");
        assert_eq!(relay_protocol("turn:h:3478?transport=udp"), "udp");
        assert_eq!(relay_protocol("turn:h:3478"), "udp");
        assert_eq!(relay_protocols(&settings()), vec!["tcp", "tls"]);
    }

    #[test]
    fn session_urls_explicit_transport_and_turns_never_passed_through() {
        let mut s = settings();
        s.policy = IcePolicy::All;
        s.turn_urls = vec![
            "turn:t:3478".into(),
            "turn:t:3479?transport=tcp".into(),
            "turns:t:5349?transport=tcp".into(),
        ];
        s.static_cred = Some(("a".into(), SecretString::new("b")));
        // no shim: turns: is dropped, never handed to webrtcbin
        let sess = session_ice(&s, &TlsShims::none(), 0);
        let urls: Vec<_> = sess.servers.iter().flat_map(|x| x.urls.clone()).collect();
        assert_eq!(
            urls,
            vec![
                "stun:stun.test:3478",
                "turn:t:3478?transport=udp",
                "turn:t:3479?transport=tcp"
            ]
        );
        assert!(urls.iter().all(|u| !u.starts_with("turns:")));
    }

    #[tokio::test]
    async fn relay_policy_forwards_tcp_and_drops_udp() {
        let mut s = settings();
        s.turn_urls = vec![
            "turn:t:3478?transport=udp".into(),
            "turn:t:3479?transport=tcp".into(),
        ];
        s.stun_urls.clear();
        s.static_cred = Some(("a".into(), SecretString::new("b")));
        let shims = TlsShims::start_with(&s.turn_urls, None, true)
            .await
            .unwrap();
        let sess = session_ice(&s, &shims, 0);
        assert_eq!(sess.servers.len(), 1);
        assert!(sess.servers[0].urls[0].starts_with("turn:127.0.0.1:"));
        // clients still get the real URLs
        let c = client_ice_servers(&s, 0, true);
        assert_eq!(c.len(), 2);
        assert_eq!(c[1].urls[0], "turn:t:3479?transport=tcp");
    }

    #[tokio::test]
    async fn relay_allow_udp_keeps_udp_direct_and_mixed_list_works() {
        let mut s = settings();
        s.stun_urls.clear();
        s.turn_urls = vec![
            "turn:udp.test:30034".into(),
            "turn:t:3479?transport=tcp".into(),
            "turns:t:5349?transport=tcp".into(),
        ];
        s.static_cred = Some(("a".into(), SecretString::new("b")));
        // default: UDP dropped, only the forwarders remain
        let shims = TlsShims::start_with(&s.turn_urls, None, true)
            .await
            .unwrap();
        let sess = session_ice(&s, &shims, 0);
        assert_eq!(sess.servers.len(), 2);
        assert!(sess
            .servers
            .iter()
            .all(|x| x.urls[0].starts_with("turn:127.0.0.1:")));
        assert_eq!(relay_protocols(&s), vec!["tcp", "tls"]);
        // opt-in: UDP URL passes unchanged (explicit transport), forwarders kept
        s.allow_udp = true;
        let sess = session_ice(&s, &shims, 0);
        let urls: Vec<_> = sess.servers.iter().flat_map(|x| x.urls.clone()).collect();
        assert_eq!(urls.len(), 3);
        assert_eq!(urls[0], "turn:udp.test:30034?transport=udp");
        assert!(urls[1..].iter().all(|u| u.starts_with("turn:127.0.0.1:")));
        assert_eq!(sess.policy, IcePolicy::Relay);
        assert!(sess.servers[0].credential.is_some());
        assert_eq!(relay_protocols(&s), vec!["udp", "tcp", "tls"]);
    }

    #[test]
    fn relay_allow_udp_only_udp_list_is_usable() {
        let mut s = settings();
        s.turn_urls = vec!["turn:udp.test:30034?transport=udp".into()];
        s.static_cred = Some(("a".into(), SecretString::new("b")));
        assert!(session_ice(&s, &TlsShims::none(), 0)
            .servers
            .iter()
            .all(|x| x.urls[0].starts_with("stun:")));
        assert!(relay_protocols(&s).is_empty());
        s.allow_udp = true;
        let sess = session_ice(&s, &TlsShims::none(), 0);
        assert_eq!(
            sess.servers.last().unwrap().urls[0],
            "turn:udp.test:30034?transport=udp"
        );
        assert_eq!(relay_protocols(&s), vec!["udp"]);
    }

    #[tokio::test]
    async fn session_maps_turns_to_shim_url() {
        let s = settings();
        // start a shim without a CA file (webpki roots only); the URL is never dialled here
        let shims = TlsShims::start(&s.turn_urls, None).await.unwrap();
        let sess = session_ice(&s, &shims, 0);
        let u = &sess.servers.last().unwrap().urls[0];
        assert!(
            u.starts_with("turn:127.0.0.1:") && u.ends_with("?transport=tcp"),
            "{u}"
        );
    }

    #[test]
    fn link_header_format_and_escaping() {
        let servers = vec![IceServer {
            urls: vec!["turn:h:3478?transport=tcp".into()],
            username: Some("12:pl\"ay\\out\r\nX-Evil: 1".into()),
            credential: Some(SecretString::new("a+b/c=")),
        }];
        let h = link_headers(&servers);
        assert_eq!(h.len(), 1);
        assert_eq!(
            h[0],
            "<turn:h:3478?transport=tcp>; rel=\"ice-server\"; username=\"12:pl\\\"ay\\\\outX-Evil: 1\"; credential=\"a+b/c=\"; credential-type=\"password\""
        );
        assert!(!h[0].contains('\r') && !h[0].contains('\n'));
    }

    #[test]
    fn link_header_one_per_url_and_uri_sanitised() {
        let servers = vec![IceServer {
            urls: vec!["stun:a:1".into(), "stun:b>x:2".into()],
            username: None,
            credential: None,
        }];
        let h = link_headers(&servers);
        assert_eq!(
            h,
            vec![
                "<stun:a:1>; rel=\"ice-server\"",
                "<stun:b%3Ex:2>; rel=\"ice-server\""
            ]
        );
    }

    #[test]
    fn debug_never_prints_secret() {
        let s = rest_settings(60);
        let dbg = format!("{s:?}");
        assert!(!dbg.contains("unit-test-secret"), "{dbg}");
        let servers = client_ice_servers(&s, 1_767_225_600 - 60, true);
        let dbg = format!("{servers:?}");
        assert!(!dbg.contains("F8r/") && dbg.contains("***"), "{dbg}");
    }

    #[test]
    fn sdpfrag_candidates_and_end() {
        let body = "a=ice-ufrag:abcd\r\na=ice-pwd:0123456789012345678901\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=mid:0\r\n\
a=candidate:1 1 udp 2113937151 192.0.2.1 5000 typ host\r\na=end-of-candidates\r\n";
        let f = parse_sdpfrag(body).unwrap();
        assert_eq!(f.ufrag.as_deref(), Some("abcd"));
        assert_eq!(f.candidates.len(), 1);
        assert_eq!(f.mline_index, Some(0));
        assert_eq!(f.mid.as_deref(), Some("0"));
        assert!(f.candidates[0].starts_with("candidate:1 1 udp"));
        assert!(f.end_of_candidates);
    }

    #[test]
    fn sdpfrag_second_mline_index() {
        let body = "m=video 9 X 96\r\na=mid:0\r\nm=audio 9 X 111\r\na=mid:1\r\na=candidate:1 1 udp 1 192.0.2.1 5000 typ host\r\n";
        let f = parse_sdpfrag(body).unwrap();
        assert_eq!(f.mline_index, Some(1));
    }

    #[test]
    fn sdpfrag_restart_only_creds() {
        let f = parse_sdpfrag("a=ice-ufrag:new1\r\na=ice-pwd:newpassword0123456789ab\r\n").unwrap();
        assert!(f.candidates.is_empty() && !f.end_of_candidates);
        assert_eq!(f.pwd.as_deref(), Some("newpassword0123456789ab"));
    }

    #[test]
    fn sdpfrag_rejects_malformed() {
        assert!(parse_sdpfrag("").is_err());
        assert!(parse_sdpfrag("\r\n\r\n").is_err());
        assert!(parse_sdpfrag("garbage").is_err());
        assert!(parse_sdpfrag("a=candidate:1 1 udp").is_err());
        assert!(parse_sdpfrag("a=ice-ufrag:abc\r\n").is_err());
        assert!(parse_sdpfrag("a=ice-ufrag:\r\na=ice-pwd:x\r\n").is_err());
        assert!(parse_sdpfrag("a=foo:bar\r\n").is_err()); // nothing actionable
        assert!(parse_sdpfrag("a=end-of-candidates\u{0}\r\n").is_err());
    }
}
