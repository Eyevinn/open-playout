//! Pure SDP / ICE-URL helpers of the monitor (no GStreamer, unit tested).
//!
//! * [`analyze_offer`]: validates a viewer's offer (recvonly, one H.264 constrained-baseline
//!   packetization-mode=1 video m-line, one Opus m-line) and prunes it to the single codec we
//!   answer with, keeping the viewer's own payload types (the answer must use them).
//! * [`count_candidates`]: used to decide whether gathering produced anything usable.
//! * [`webrtcbin_ice_url`]: the only place that builds the `turn://` / `stun://` URLs handed to
//!   `webrtcbin` (SPIKE-M4.md: `:` in a REST username must be `%3A`, base64 credentials must be
//!   percent-encoded, `turns:` is never passed through because libnice sends it in cleartext).

use super::MonitorError;

/// Result of validating an offer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OfferInfo {
    pub video_pt: u8,
    pub audio_pt: u8,
    /// `profile-level-id` of the chosen H.264 payload (answered with the same value).
    pub profile_level_id: String,
    /// The offer reduced to the chosen payload types.
    pub pruned: String,
}

struct Media {
    kind: String,
    lines: Vec<String>,
}

fn split(sdp: &str) -> (Vec<String>, Vec<Media>) {
    let mut session = Vec::new();
    let mut media: Vec<Media> = Vec::new();
    for l in sdp.lines() {
        let l = l.trim_end_matches('\r');
        if l.is_empty() {
            continue;
        }
        if let Some(rest) = l.strip_prefix("m=") {
            let kind = rest.split_whitespace().next().unwrap_or("").to_string();
            media.push(Media {
                kind,
                lines: vec![l.to_string()],
            });
        } else if let Some(m) = media.last_mut() {
            m.lines.push(l.to_string());
        } else {
            session.push(l.to_string());
        }
    }
    (session, media)
}

fn direction(session: &[String], m: &Media) -> &'static str {
    let find = |lines: &[String]| -> Option<&'static str> {
        lines.iter().find_map(|l| match l.as_str() {
            "a=recvonly" => Some("recvonly"),
            "a=sendonly" => Some("sendonly"),
            "a=sendrecv" => Some("sendrecv"),
            "a=inactive" => Some("inactive"),
            _ => None,
        })
    };
    find(&m.lines)
        .or_else(|| find(session))
        .unwrap_or("sendrecv")
}

/// `a=<name>:<pt> <rest>` lines of one media section as `(pt, rest)`.
fn pt_attrs<'a>(m: &'a Media, name: &str) -> Vec<(u8, &'a str)> {
    let prefix = format!("a={name}:");
    m.lines
        .iter()
        .filter_map(|l| l.strip_prefix(prefix.as_str()))
        .filter_map(|r| {
            let (pt, rest) = r.split_once(' ')?;
            Some((pt.trim().parse::<u8>().ok()?, rest))
        })
        .collect()
}

fn fmtp_param<'a>(fmtp: &'a str, key: &str) -> Option<&'a str> {
    fmtp.split(';').find_map(|kv| {
        let (k, v) = kv.trim().split_once('=')?;
        k.trim().eq_ignore_ascii_case(key).then_some(v.trim())
    })
}

fn prune(m: &Media, keep: u8) -> Vec<String> {
    let mut out = Vec::new();
    for l in &m.lines {
        if let Some(rest) = l.strip_prefix("m=") {
            let mut p: Vec<&str> = rest.split_whitespace().collect();
            p.truncate(3);
            out.push(format!("m={} {keep}", p.join(" ")));
            continue;
        }
        let pt_line = ["rtpmap", "fmtp", "rtcp-fb"].iter().find_map(|n| {
            let r = l.strip_prefix(&format!("a={n}:"))?;
            let tok = r.split_whitespace().next()?;
            Some(tok.to_string())
        });
        if let Some(tok) = pt_line {
            if tok != "*" && tok.parse::<u8>().ok() != Some(keep) {
                continue;
            }
        }
        out.push(l.clone());
    }
    out
}

pub(crate) fn analyze_offer(sdp: &str) -> Result<OfferInfo, MonitorError> {
    if !sdp.trim_start().starts_with("v=0") {
        return Err(MonitorError::InvalidOffer(
            "not an SDP session description".into(),
        ));
    }
    let (session, media) = split(sdp);
    if media.is_empty() {
        return Err(MonitorError::InvalidOffer("no media sections".into()));
    }
    for m in &media {
        if m.kind != "video" && m.kind != "audio" {
            return Err(MonitorError::InvalidOffer(format!(
                "unsupported m-line '{}' (only one video and one audio)",
                m.kind
            )));
        }
    }
    let videos: Vec<&Media> = media.iter().filter(|m| m.kind == "video").collect();
    let audios: Vec<&Media> = media.iter().filter(|m| m.kind == "audio").collect();
    if videos.len() != 1 || audios.len() != 1 {
        return Err(MonitorError::InvalidOffer(
            "expected exactly one video and one audio m-line".into(),
        ));
    }
    for m in &media {
        let port_zero = m.lines[0]
            .split_whitespace()
            .nth(1)
            .map(|p| p == "0")
            .unwrap_or(false);
        // Port 0 + a=bundle-only is how webrtcbin offers the bundled m-lines; plain port 0 is a rejected m-line.
        let bundle_only = m.lines.iter().any(|l| l == "a=bundle-only");
        if port_zero && !bundle_only {
            return Err(MonitorError::NoCommonCodec(format!(
                "{} m-line is rejected (port 0)",
                m.kind
            )));
        }
        let d = direction(&session, m);
        if d != "recvonly" {
            return Err(MonitorError::NoCommonCodec(format!(
                "{} m-line must be recvonly (offer says {d})",
                m.kind
            )));
        }
    }
    let video = videos[0];
    let audio = audios[0];

    // H.264: packetization-mode=1, baseline family (profile_idc 0x42). Prefer constrained (iop 0x40 set).
    let fmtps = pt_attrs(video, "fmtp");
    let mut best: Option<(u8, String, bool)> = None;
    for (pt, rest) in pt_attrs(video, "rtpmap") {
        if !rest.to_ascii_lowercase().starts_with("h264/90000") {
            continue;
        }
        let Some((_, fmtp)) = fmtps.iter().find(|(p, _)| *p == pt) else {
            continue;
        };
        if fmtp_param(fmtp, "packetization-mode") != Some("1") {
            continue;
        }
        let Some(pli) = fmtp_param(fmtp, "profile-level-id") else {
            continue;
        };
        if pli.len() != 6 || !pli.is_char_boundary(2) || !pli[..2].eq_ignore_ascii_case("42") {
            continue;
        }
        let constrained = u8::from_str_radix(&pli[2..4], 16)
            .map(|iop| iop & 0x40 != 0)
            .unwrap_or(false);
        if best.as_ref().map(|b| !b.2 && constrained).unwrap_or(true) {
            best = Some((pt, pli.to_ascii_lowercase(), constrained));
        }
    }
    let Some((video_pt, profile_level_id, _)) = best else {
        return Err(MonitorError::NoCommonCodec(
            "no H.264 constrained-baseline (packetization-mode=1) in the video m-line".into(),
        ));
    };
    let audio_pt = pt_attrs(audio, "rtpmap")
        .into_iter()
        .find(|(_, r)| {
            let r = r.to_ascii_lowercase();
            r == "opus/48000/2"
        })
        .map(|(p, _)| p)
        .ok_or_else(|| MonitorError::NoCommonCodec("no opus/48000/2 in the audio m-line".into()))?;

    let mut out: Vec<String> = session.clone();
    for m in &media {
        let keep = if m.kind == "video" {
            video_pt
        } else {
            audio_pt
        };
        out.extend(prune(m, keep));
    }
    let mut pruned = out.join("\r\n");
    pruned.push_str("\r\n");
    Ok(OfferInfo {
        video_pt,
        audio_pt,
        profile_level_id,
        pruned,
    })
}

/// `(total, relay)` candidates found in an SDP.
pub(crate) fn count_candidates(sdp: &str) -> (usize, usize) {
    let mut total = 0;
    let mut relay = 0;
    for l in sdp.lines() {
        if l.starts_with("a=candidate:") {
            total += 1;
            let p: Vec<&str> = l.split_whitespace().collect();
            if p.iter()
                .position(|x| *x == "typ")
                .and_then(|i| p.get(i + 1))
                == Some(&"relay")
            {
                relay += 1;
            }
        }
    }
    (total, relay)
}

fn pct(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

/// Splits `host[:port]` (IPv6 in brackets).
fn host_port(s: &str, default_port: u16) -> Result<(String, u16), String> {
    if let Some(rest) = s.strip_prefix('[') {
        let (h, tail) = rest.split_once(']').ok_or("unterminated IPv6 literal")?;
        let port = match tail.strip_prefix(':') {
            Some(p) => p.parse().map_err(|_| "bad port")?,
            None if tail.is_empty() => default_port,
            None => return Err("bad host".into()),
        };
        return Ok((format!("[{h}]"), port));
    }
    match s.rsplit_once(':') {
        Some((h, p)) => Ok((h.to_string(), p.parse().map_err(|_| "bad port")?)),
        None => Ok((s.to_string(), default_port)),
    }
}

/// Converts one `IceServer` url (+ credentials) to what `webrtcbin` takes.
/// Returns `(is_turn, url)`. `turns:` is refused: it must have been rewritten to the TLS shim
/// (`turn:127.0.0.1:<port>?transport=tcp`) because libnice's `turns` is plaintext.
/// Credentials never appear in the error text.
pub(crate) fn webrtcbin_ice_url(
    url: &str,
    username: Option<&str>,
    credential: Option<&str>,
) -> Result<(bool, String), String> {
    let (scheme, rest) = url.split_once(':').ok_or("url without scheme")?;
    let rest = rest.strip_prefix("//").unwrap_or(rest);
    let (hp, query) = match rest.split_once('?') {
        Some((h, q)) => (h, Some(q)),
        None => (rest, None),
    };
    match scheme.to_ascii_lowercase().as_str() {
        "turns" => Err(
            "turns: urls must be rewritten to the TLS shim (libnice would send them in cleartext)"
                .into(),
        ),
        "stun" => {
            let (h, p) = host_port(hp, 3478)?;
            Ok((false, format!("stun://{h}:{p}")))
        }
        "turn" => {
            let (h, p) = host_port(hp, 3478)?;
            let mut transport = "udp";
            for kv in query.unwrap_or("").split('&') {
                if let Some(v) = kv.strip_prefix("transport=") {
                    transport = match v.to_ascii_lowercase().as_str() {
                        "tcp" => "tcp",
                        "udp" => "udp",
                        _ => return Err("unsupported transport".into()),
                    };
                }
            }
            let (Some(u), Some(c)) = (username, credential) else {
                return Err("turn url without credentials".into());
            };
            Ok((
                true,
                format!("turn://{}:{}@{h}:{p}?transport={transport}", pct(u), pct(c)),
            ))
        }
        other => Err(format!("unsupported ice url scheme '{other}'")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) const CHROME_OFFER: &str = "v=0\r\no=- 4611731400430051336 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\na=group:BUNDLE 0 1\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96 97 102 103 104\r\nc=IN IP4 0.0.0.0\r\na=rtcp:9 IN IP4 0.0.0.0\r\na=ice-ufrag:abcd\r\na=ice-pwd:0123456789012345678901\r\na=mid:0\r\na=recvonly\r\na=rtcp-mux\r\n\
a=rtpmap:96 VP8/90000\r\na=rtcp-fb:96 nack\r\na=rtpmap:97 rtx/90000\r\na=fmtp:97 apt=96\r\n\
a=rtpmap:102 H264/90000\r\na=rtcp-fb:102 nack\r\na=rtcp-fb:102 nack pli\r\na=fmtp:102 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f\r\n\
a=rtpmap:103 H264/90000\r\na=rtcp-fb:103 nack pli\r\na=fmtp:103 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n\
a=rtpmap:104 H264/90000\r\na=fmtp:104 level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=42e01f\r\n\
m=audio 9 UDP/TLS/RTP/SAVPF 111 63\r\nc=IN IP4 0.0.0.0\r\na=mid:1\r\na=recvonly\r\na=rtcp-mux\r\n\
a=rtpmap:111 opus/48000/2\r\na=fmtp:111 minptime=10;useinbandfec=1\r\na=rtpmap:63 red/48000/2\r\n";

    #[test]
    fn accepts_chrome_offer_and_keeps_viewer_pts() {
        let i = analyze_offer(CHROME_OFFER).unwrap();
        assert_eq!(i.video_pt, 103, "constrained (e0) preferred over 42001f");
        assert_eq!(i.audio_pt, 111);
        assert_eq!(i.profile_level_id, "42e01f");
        assert!(i.pruned.contains("m=video 9 UDP/TLS/RTP/SAVPF 103\r\n"));
        assert!(i.pruned.contains("m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n"));
        assert!(!i.pruned.contains("VP8"));
        assert!(!i.pruned.contains("rtpmap:102"));
        assert!(!i.pruned.contains("rtpmap:63"));
        assert!(i.pruned.contains("a=rtcp-fb:103 nack pli"));
        assert!(i.pruned.contains("a=ice-ufrag:abcd"));
    }

    #[test]
    fn bundle_only_port_zero_is_accepted_plain_port_zero_is_not() {
        let bo = CHROME_OFFER
            .replace("m=audio 9 UDP", "m=audio 0 UDP")
            .replace("a=mid:1\r\n", "a=mid:1\r\na=bundle-only\r\n");
        assert!(analyze_offer(&bo).is_ok());
        let rej = CHROME_OFFER.replace("m=audio 9 UDP", "m=audio 0 UDP");
        assert!(matches!(
            analyze_offer(&rej),
            Err(MonitorError::NoCommonCodec(_))
        ));
    }

    #[test]
    fn rejects_vp8_only_and_wrong_direction() {
        let vp8 = CHROME_OFFER
            .replace("a=rtpmap:102 H264", "a=rtpmap:102 H265")
            .replace("a=rtpmap:103 H264", "a=rtpmap:103 H265")
            .replace("a=rtpmap:104 H264", "a=rtpmap:104 H265");
        assert!(matches!(
            analyze_offer(&vp8),
            Err(MonitorError::NoCommonCodec(_))
        ));
        let sendrecv = CHROME_OFFER.replacen("a=recvonly", "a=sendrecv", 1);
        assert!(matches!(
            analyze_offer(&sendrecv),
            Err(MonitorError::NoCommonCodec(_))
        ));
        let sendonly = CHROME_OFFER.replace("a=recvonly", "a=sendonly");
        assert!(matches!(
            analyze_offer(&sendonly),
            Err(MonitorError::NoCommonCodec(_))
        ));
        assert!(matches!(
            analyze_offer("hello"),
            Err(MonitorError::InvalidOffer(_))
        ));
        let no_opus = CHROME_OFFER.replace("opus/48000/2", "PCMU/8000");
        assert!(matches!(
            analyze_offer(&no_opus),
            Err(MonitorError::NoCommonCodec(_))
        ));
        let app = format!("{CHROME_OFFER}m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n");
        assert!(matches!(
            analyze_offer(&app),
            Err(MonitorError::InvalidOffer(_))
        ));
    }

    #[test]
    fn packetization_mode_zero_only_is_rejected() {
        let o = CHROME_OFFER
            .replace(
                "packetization-mode=1;profile-level-id=42001f",
                "packetization-mode=0;profile-level-id=42001f",
            )
            .replace(
                "packetization-mode=1;profile-level-id=42e01f",
                "packetization-mode=0;profile-level-id=42e01f",
            );
        assert!(matches!(
            analyze_offer(&o),
            Err(MonitorError::NoCommonCodec(_))
        ));
    }

    #[test]
    fn plain_baseline_accepted_when_only_choice() {
        let o = CHROME_OFFER.replace("a=rtpmap:103 H264", "a=rtpmap:103 VP9");
        let i = analyze_offer(&o).unwrap();
        assert_eq!((i.video_pt, i.profile_level_id.as_str()), (102, "42001f"));
    }

    #[test]
    fn candidates_counted() {
        let ans = "v=0\r\ns=-\r\nt=0 0\r\nm=video 9 UDP/TLS/RTP/SAVPF 103\r\na=mid:0\r\n\
a=candidate:1 1 UDP 100 10.0.0.1 5000 typ relay raddr 0.0.0.0 rport 0\r\na=candidate:2 1 UDP 90 10.0.0.2 5001 typ host\r\n";
        assert_eq!(count_candidates(ans), (2, 1));
    }

    #[test]
    fn turn_url_escapes_rest_username_and_base64_credential() {
        let (is_turn, u) = webrtcbin_ice_url(
            "turn:10.0.0.5:3478?transport=tcp",
            Some("1797594161:playout"),
            Some("koiap4L1+EMV/Nc=="),
        )
        .unwrap();
        assert!(is_turn);
        assert_eq!(
            u,
            "turn://1797594161%3Aplayout:koiap4L1%2BEMV%2FNc%3D%3D@10.0.0.5:3478?transport=tcp"
        );
    }

    #[test]
    fn turn_url_defaults_and_errors() {
        let (_, u) = webrtcbin_ice_url("turn:h.example", Some("u"), Some("p")).unwrap();
        assert_eq!(
            u, "turn://u:p@h.example:3478?transport=udp",
            "transport is always explicit"
        );
        let (_, u) =
            webrtcbin_ice_url("turn:[::1]:5349?transport=tcp", Some("u"), Some("p")).unwrap();
        assert_eq!(u, "turn://u:p@[::1]:5349?transport=tcp");
        assert_eq!(
            webrtcbin_ice_url("stun:s.example:3479", None, None).unwrap(),
            (false, "stun://s.example:3479".to_string())
        );
    }

    #[test]
    fn turns_is_refused_and_errors_do_not_leak_credentials() {
        let e = webrtcbin_ice_url("turns:h:5349?transport=tcp", Some("user"), Some("SECRETPW"))
            .unwrap_err();
        assert!(e.contains("turns"));
        assert!(!e.contains("SECRETPW") && !e.contains("user"));
        let e = webrtcbin_ice_url("turn:h:3478?transport=sctp", Some("u"), Some("SECRETPW"))
            .unwrap_err();
        assert!(!e.contains("SECRETPW"));
        assert!(webrtcbin_ice_url("turn:h:3478", None, None).is_err());
        assert!(webrtcbin_ice_url("http://x", None, None).is_err());
    }
}
