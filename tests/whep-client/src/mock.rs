//! Mock WHEP server (QA self-test only): per-session pipeline appsrc(barcode I420 640x360@15, counter = floor(25 * elapsed)) -> x264 baseline -> rtph264pay,
//! audiotestsrc sine -> opus -> rtpopuspay -> webrtcbin answerer. Speaks OPTIONS/POST/PATCH(candidates)/DELETE; TURN REST/static credentials; token; policy.
//! Flags: --port N --turn-url U (repeatable; used by the server AND advertised) --link-url U (advertised only, e.g. a turns: URL)  --turn-user U --turn-cred C | --turn-secret S [--ttl 3600] --policy all|relay --token T
//! Prints `MOCK_READY port=.. epoch_ms=..` on stdout when listening.
#![allow(clippy::type_complexity, clippy::unit_arg)] // test-only mock server
use crate::barcode;
use crate::ice;
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app as gst_app;
use gstreamer_sdp as gst_sdp;
use gstreamer_webrtc as gst_webrtc;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct Conf {
    turn_urls: Vec<String>,
    link_only: Vec<String>,
    hide_server_urls: bool,
    user: Option<String>,
    cred: Option<String>,
    secret: Option<String>,
    ttl: u64,
    policy: String,
    token: Option<String>,
    epoch: Instant,
    epoch_ms: u64,
}

type Sessions = Arc<Mutex<HashMap<String, gst::Pipeline>>>;

fn hmac_b64(secret: &str, msg: &str) -> String {
    let mut c = Command::new("sh")
        .args(["-c", "openssl dgst -sha1 -hmac \"$S\" -binary | base64"])
        .env("S", secret)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    c.stdin.take().unwrap().write_all(msg.as_bytes()).unwrap();
    String::from_utf8_lossy(&c.wait_with_output().unwrap().stdout)
        .trim()
        .to_string()
}

fn creds(c: &Conf) -> (Option<String>, Option<String>) {
    if let Some(s) = &c.secret {
        let exp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + c.ttl;
        let u = format!("{exp}:playout");
        let p = hmac_b64(s, &u);
        (Some(u), Some(p))
    } else {
        (c.user.clone(), c.cred.clone())
    }
}

fn link_headers(c: &Conf, with_creds: bool) -> Vec<String> {
    let (u, p) = creds(c);
    c.turn_urls
        .iter()
        .filter(|_| !c.hide_server_urls)
        .chain(c.link_only.iter())
        .map(|url| {
            if with_creds && u.is_some() {
                format!("<{url}>; rel=\"ice-server\"; username=\"{}\"; credential=\"{}\"; credential-type=\"password\"", u.clone().unwrap(), p.clone().unwrap())
            } else {
                format!("<{url}>; rel=\"ice-server\"")
            }
        })
        .collect()
}

pub fn run(kv: &[(String, String)], port: u16) {
    gst::init().unwrap();
    let get = |k: &str| {
        kv.iter()
            .rev()
            .find(|(a, _)| a == k)
            .map(|(_, v)| v.clone())
    };
    let conf = Arc::new(Conf {
        hide_server_urls: kv.iter().any(|(k, _)| k == "hide-server-urls"),
        link_only: kv
            .iter()
            .filter(|(k, _)| k == "link-url")
            .map(|(_, v)| v.clone())
            .collect(),
        turn_urls: kv
            .iter()
            .filter(|(k, _)| k == "turn-url")
            .map(|(_, v)| v.clone())
            .collect(),
        user: get("turn-user"),
        cred: get("turn-cred"),
        secret: get("turn-secret"),
        ttl: get("ttl").and_then(|v| v.parse().ok()).unwrap_or(3600),
        policy: get("policy").unwrap_or_else(|| "all".into()),
        token: get("token"),
        epoch: Instant::now(),
        epoch_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64,
    });
    let sessions: Sessions = Arc::new(Mutex::new(HashMap::new()));
    let l = TcpListener::bind(("127.0.0.1", port)).expect("bind");
    println!("MOCK_READY port={} epoch_ms={}", port, conf.epoch_ms);
    let _ = std::io::stdout().flush();
    for s in l.incoming().flatten() {
        let (c, ss) = (conf.clone(), sessions.clone());
        std::thread::spawn(move || {
            let _ = handle(s, c, ss);
        });
    }
}

fn read_req(s: &mut TcpStream) -> Option<(String, String, Vec<(String, String)>, Vec<u8>)> {
    s.set_read_timeout(Some(Duration::from_secs(10))).ok();
    let mut raw = Vec::new();
    let mut b = [0u8; 4096];
    let pos = loop {
        let n = s.read(&mut b).ok()?;
        if n == 0 {
            return None;
        }
        raw.extend_from_slice(&b[..n]);
        if let Some(p) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break p;
        }
    };
    let head = String::from_utf8_lossy(&raw[..pos]).into_owned();
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split_whitespace();
    let (m, p) = (first.next()?.to_string(), first.next()?.to_string());
    let hs: Vec<(String, String)> = lines
        .filter_map(|l| {
            l.split_once(':')
                .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        })
        .collect();
    let len: usize = hs
        .iter()
        .find(|(k, _)| k == "content-length")
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0);
    let mut body = raw[pos + 4..].to_vec();
    while body.len() < len {
        let n = s.read(&mut b).ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&b[..n]);
    }
    Some((m, p, hs, body))
}

fn reply(s: &mut TcpStream, status: &str, headers: &[String], body: &str) {
    let mut r = format!("HTTP/1.1 {status}\r\nConnection: close\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Expose-Headers: Location, Link, ETag, Accept-Patch\r\nContent-Length: {}\r\n", body.len());
    for h in headers {
        r.push_str(h);
        r.push_str("\r\n");
    }
    r.push_str("\r\n");
    r.push_str(body);
    let _ = s.write_all(r.as_bytes());
}

fn handle(mut s: TcpStream, c: Arc<Conf>, sessions: Sessions) -> Option<()> {
    let (m, p, hs, body) = read_req(&mut s)?;
    let authed = match &c.token {
        None => true,
        Some(t) => hs
            .iter()
            .any(|(k, v)| k == "authorization" && *v == format!("Bearer {t}")),
    };
    match (m.as_str(), p.as_str()) {
        ("OPTIONS", "/whep") => {
            let mut h = vec![
                "Accept-Post: application/sdp".to_string(),
                format!("X-Ice-Transport-Policy: {}", c.policy),
                "Access-Control-Allow-Methods: POST, PATCH, DELETE, OPTIONS".into(),
                "Access-Control-Allow-Headers: Content-Type, Authorization, If-Match".into(),
            ];
            for l in link_headers(&c, c.token.is_none()) {
                h.push(format!("Link: {l}"));
            }
            reply(&mut s, "204 No Content", &h, "");
        }
        ("POST", "/whep") => {
            if !authed {
                return Some(reply(
                    &mut s,
                    "401 Unauthorized",
                    &["Content-Type: application/problem+json".into()],
                    "{\"code\":\"unauthorized\"}",
                ));
            }
            match create(&c, &String::from_utf8_lossy(&body)) {
                Ok((id, answer, pl)) => {
                    sessions.lock().unwrap().insert(id.clone(), pl);
                    let mut h = vec![
                        format!("Location: /whep/{id}"),
                        "Content-Type: application/sdp".into(),
                        "Accept-Patch: application/trickle-ice-sdpfrag".into(),
                        format!("ETag: \"{id}\""),
                    ];
                    for l in link_headers(&c, true) {
                        h.push(format!("Link: {l}"));
                    }
                    reply(&mut s, "201 Created", &h, &answer);
                }
                Err(e) => reply(
                    &mut s,
                    "400 Bad Request",
                    &["Content-Type: application/problem+json".into()],
                    &format!("{{\"code\":\"invalid_offer\",\"detail\":{e:?}}}"),
                ),
            }
        }
        ("PATCH", path) if path.starts_with("/whep/") => {
            if !authed {
                return Some(reply(&mut s, "401 Unauthorized", &[], ""));
            }
            let id = &path[6..];
            let pl = sessions.lock().unwrap().get(id).cloned();
            let Some(pl) = pl else {
                return Some(reply(&mut s, "404 Not Found", &[], ""));
            };
            let text = String::from_utf8_lossy(&body).into_owned();
            if text.contains("a=ice-ufrag") {
                return Some(reply(
                    &mut s,
                    "501 Not Implemented",
                    &[],
                    "mock does not implement ICE restart",
                ));
            }
            let w = pl.by_name("w").unwrap();
            let mut mline = 0u32;
            for l in text.lines().map(|l| l.trim()) {
                if l.starts_with("m=") {
                    mline = if l.contains("audio") { 1 } else { 0 };
                } else if let Some(cand) = l.strip_prefix("a=candidate:") {
                    w.emit_by_name::<()>(
                        "add-ice-candidate",
                        &[&mline, &format!("candidate:{cand}")],
                    );
                }
            }
            reply(&mut s, "204 No Content", &[], "");
        }
        ("DELETE", path) if path.starts_with("/whep/") => {
            if !authed {
                return Some(reply(&mut s, "401 Unauthorized", &[], ""));
            }
            let pl = sessions.lock().unwrap().remove(&path[6..]);
            match pl {
                Some(pl) => {
                    let _ = pl.set_state(gst::State::Null);
                    reply(&mut s, "200 OK", &[], "");
                }
                None => reply(&mut s, "404 Not Found", &[], ""),
            }
        }
        ("GET", "/monitor/status") => {
            let n = sessions.lock().unwrap().len();
            reply(
                &mut s,
                "200 OK",
                &["Content-Type: application/json".into()],
                &format!("{{\"viewers\":{n}}}"),
            );
        }
        _ => reply(&mut s, "404 Not Found", &[], ""),
    }
    Some(())
}

fn create(c: &Conf, offer: &str) -> Result<(String, String, gst::Pipeline), String> {
    let id = format!(
        "{:x}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let w = gst::ElementFactory::make("webrtcbin")
        .name("w")
        .property_from_str("bundle-policy", "max-bundle")
        .property_from_str("ice-transport-policy", &c.policy)
        .build()
        .map_err(|e| e.to_string())?;
    let pl = gst::Pipeline::new();
    pl.add(&w).map_err(|e| e.to_string())?;
    // video source
    let vcaps = gst::Caps::builder("video/x-raw")
        .field("format", "I420")
        .field("width", 640i32)
        .field("height", 360i32)
        .field("framerate", gst::Fraction::new(15, 1))
        .build();
    let vsrc = gst_app::AppSrc::builder()
        .caps(&vcaps)
        .format(gst::Format::Time)
        .is_live(true)
        .do_timestamp(true)
        .build();
    let desc = "videoconvert ! x264enc tune=zerolatency speed-preset=ultrafast bframes=0 key-int-max=30 bitrate=800 ! video/x-h264,profile=constrained-baseline ! h264parse ! rtph264pay pt=96 config-interval=-1 ! application/x-rtp,media=video,encoding-name=H264,payload=96 ! queue name=vq";
    let vbin = gst::parse::bin_from_description(desc, true).map_err(|e| e.to_string())?;
    let abin = gst::parse::bin_from_description("audiotestsrc is-live=true wave=sine freq=440 volume=0.3 ! audioconvert ! audioresample ! opusenc bitrate=64000 ! rtpopuspay pt=111 ! application/x-rtp,media=audio,encoding-name=OPUS,payload=111 ! queue name=aq", true).map_err(|e| e.to_string())?;
    // parse_bin_from_description with ghost pads: link manually via ghost src of last element
    let vsrc_el: &gst::Element = vsrc.upcast_ref();
    pl.add_many([
        vsrc_el,
        vbin.upcast_ref::<gst::Element>(),
        abin.upcast_ref::<gst::Element>(),
    ])
    .map_err(|e| e.to_string())?;
    vsrc_el.link(&vbin).map_err(|e| e.to_string())?;
    // webrtcbin matches the offer's profile-level-id (42e01f) by plain caps intersection with the sink pad caps; x264 produces 42c016, so strip the
    // field from the CAPS event (QA finding for the product monitor, see the QA report).
    vbin.static_pad("src").ok_or("vbin src")?.add_probe(
        gst::PadProbeType::EVENT_DOWNSTREAM,
        |_, info| {
            if let Some(gst::PadProbeData::Event(ev)) = &info.data {
                if let gst::EventView::Caps(c) = ev.view() {
                    let mut caps = c.caps().to_owned();
                    {
                        let caps = caps.make_mut();
                        if let Some(st) = caps.structure_mut(0) {
                            st.remove_fields(["profile-level-id", "sprop-parameter-sets"]);
                        }
                    }
                    info.data = Some(gst::PadProbeData::Event(gst::event::Caps::new(&caps)));
                }
            }
            gst::PadProbeReturn::Ok
        },
    );
    vbin.link_pads(Some("src"), &w, Some("sink_%u"))
        .map_err(|e| format!("link video: {e}"))?;
    abin.link_pads(Some("src"), &w, Some("sink_%u"))
        .map_err(|e| format!("link audio: {e}"))?;
    // TURN (server side): separate credentials per session
    for url in &c.turn_urls {
        if let Some((scheme, host, port, q)) = ice::split_url(url) {
            if scheme == "turn" {
                let (u, p) = creds(c);
                if let (Some(u), Some(p)) = (u, p) {
                    let q = if q.is_empty() {
                        String::new()
                    } else {
                        format!("?{q}")
                    };
                    w.emit_by_name::<bool>(
                        "add-turn-server",
                        &[&format!(
                            "turn://{}:{}@{}:{}{}",
                            ice::pct(&u),
                            ice::pct(&p),
                            host,
                            port,
                            q
                        )],
                    );
                }
            }
        }
    }
    // frame generator
    let epoch = c.epoch;
    let src_weak = vsrc.downgrade();
    std::thread::spawn(move || {
        let (wd, ht) = (640usize, 360usize);
        let mut n = 0u64;
        let t0 = Instant::now();
        loop {
            let Some(src) = src_weak.upgrade() else { break };
            let due = t0 + Duration::from_micros(n * 1_000_000 / 15);
            let now = Instant::now();
            if due > now {
                std::thread::sleep(due - now);
            }
            let counter = (epoch.elapsed().as_millis() as u64 * 25 / 1000) as u16;
            let mut data = vec![128u8; wd * ht * 3 / 2];
            for (i, v) in data[..wd * ht].iter_mut().enumerate() {
                *v = 60 + ((i % wd) as u32 * 120 / wd as u32) as u8;
            }
            barcode::draw(&mut data[..wd * ht], wd, wd, counter, 3);
            let buf = gst::Buffer::from_slice(data);
            if src.push_buffer(buf).is_err() {
                break;
            }
            n += 1;
        }
    });
    pl.set_state(gst::State::Playing)
        .map_err(|e| e.to_string())?;
    let msg = gst_sdp::SDPMessage::parse_buffer(offer.as_bytes()).map_err(|e| e.to_string())?;
    let od = gst_webrtc::WebRTCSessionDescription::new(gst_webrtc::WebRTCSDPType::Offer, msg);
    w.emit_by_name::<()>("set-remote-description", &[&od, &None::<gst::Promise>]);
    let (tx, rx) = mpsc::channel();
    let p = gst::Promise::with_change_func(move |r| {
        let _ = tx.send(
            r.ok()
                .flatten()
                .and_then(|s| s.get::<gst_webrtc::WebRTCSessionDescription>("answer").ok()),
        );
    });
    w.emit_by_name::<()>("create-answer", &[&None::<gst::Structure>, &p]);
    let ans = rx
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| "create-answer timeout")?
        .ok_or("create-answer failed")?;
    w.emit_by_name::<()>("set-local-description", &[&ans, &None::<gst::Promise>]);
    let end = Instant::now() + Duration::from_secs(6);
    while Instant::now() < end
        && w.property::<gst_webrtc::WebRTCICEGatheringState>("ice-gathering-state")
            != gst_webrtc::WebRTCICEGatheringState::Complete
    {
        std::thread::sleep(Duration::from_millis(20));
    }
    let ld = w
        .property::<Option<gst_webrtc::WebRTCSessionDescription>>("local-description")
        .ok_or("no local desc")?;
    Ok((id, ld.sdp().as_text().map_err(|e| e.to_string())?, pl))
}
