//! One WHEP viewer session: OPTIONS -> offer -> POST -> (PATCH) -> media -> (restart) -> DELETE, with a JSON report.
use crate::barcode;
use crate::http;
use crate::ice::{self, IceSrv, TlsShim};
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app as gst_app;
use gstreamer_sdp as gst_sdp;
use gstreamer_video as gst_video;
use gstreamer_webrtc as gst_webrtc;
use serde_json::{json, Value};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone)]
pub struct Cfg {
    pub url: String,
    pub token: Option<String>,
    pub policy: String, // all | relay | auto (from X-Ice-Transport-Policy)
    pub hold: f64,
    pub turns_ca: Option<String>,
    pub trickle: bool,
    pub ice_restart_after: Option<f64>,
    pub no_delete: bool,
    pub ignore_link: bool,
    pub connect_timeout: f64,
    pub gather_timeout: f64,
    pub epoch_ms: Option<f64>, // unix ms of program counter 0 (latency reference)
    pub ref_fps: f64,
    pub expect_size: Option<(u32, u32)>,
    pub min_frames: u64,
    pub expect_pair: Option<String>, // e.g. relay
    pub offer_file: Option<String>,
    pub loopback: bool, // add a 127.0.0.1 host candidate (policy=all on machines where LAN UDP is blocked)
}

#[derive(Default)]
struct Media {
    video_frames: u64,
    undecodable: u64,
    width: u32,
    height: u32,
    samples: Vec<(u64, u16, u8)>,
    audio_buffers: u64,
    audio_sq: f64,
    audio_n: u64,
    win_sq: f64,
    win_n: u64,
    win_start: u64,
    windows_db: Vec<f64>,
    first_video_ms: u64,
    last_video_ms: u64,
    audio_codec_seen: bool,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn db(sq: f64, n: u64) -> f64 {
    if n == 0 {
        return -200.0;
    }
    let r = (sq / n as f64).sqrt();
    if r <= 1e-10 {
        -200.0
    } else {
        20.0 * r.log10()
    }
}

fn candidate_type(c: &str) -> String {
    c.split_whitespace()
        .skip_while(|w| *w != "typ")
        .nth(1)
        .unwrap_or("?")
        .to_string()
}
fn candidate_proto(c: &str) -> String {
    c.split_whitespace()
        .nth(2)
        .unwrap_or("?")
        .to_ascii_lowercase()
}

pub fn run(cfg: &Cfg) -> Value {
    let mut rep = json!({"ok": false, "stage": "start", "errors": []});
    let r = run_inner(cfg, &mut rep);
    if let Err(e) = r {
        rep["errors"].as_array_mut().unwrap().push(json!(e));
    }
    rep
}

fn err_push(rep: &mut Value, e: String) {
    rep["errors"].as_array_mut().unwrap().push(json!(e));
}

fn stats_to_json(stats: &gst::StructureRef) -> Value {
    let mut out = serde_json::Map::new();
    for (name, v) in stats.iter() {
        if let Ok(s) = v.get::<gst::Structure>() {
            let mut m = serde_json::Map::new();
            for (k, fv) in s.iter() {
                let sv = fv.serialize().map(|g| g.to_string()).unwrap_or_default();
                m.insert(k.to_string(), json!(sv.trim_matches('"')));
            }
            out.insert(name.to_string(), Value::Object(m));
        }
    }
    Value::Object(out)
}

fn get_stats(webrtc: &gst::Element) -> Option<Value> {
    let (tx, rx) = mpsc::channel();
    let p = gst::Promise::with_change_func(move |reply| {
        if let Ok(Some(s)) = reply {
            let _ = tx.send(stats_to_json(s));
        }
    });
    webrtc.emit_by_name::<()>("get-stats", &[&None::<gst::Pad>, &p]);
    rx.recv_timeout(Duration::from_secs(3)).ok()
}

/// webrtcbin's get-stats exposes only the selected pair (no `selected` flag) and no relay-protocol; the TURN transport is inferred from the
/// local relay candidate's related-port (= the TURN server port the allocation was made on) matched against the servers in use.
fn selected_pair(stats: &Value, used: &[(u16, String)]) -> Value {
    let Some(obj) = stats.as_object() else {
        return json!(null);
    };
    let get = |id: &str, f: &str| {
        obj.get(id)
            .and_then(|c| c.get(f))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
    };
    for (_, v) in obj.iter() {
        if v.get("type").and_then(|x| x.as_str()) == Some("candidate-pair") {
            let (l, r) = (
                v.get("local-candidate-id")
                    .and_then(|x| x.as_str())
                    .unwrap_or(""),
                v.get("remote-candidate-id")
                    .and_then(|x| x.as_str())
                    .unwrap_or(""),
            );
            let ctype = |id: &str| get(id, "candidate-type").map(|s| s.to_ascii_lowercase());
            let rel_port = get(l, "related-port").and_then(|p| p.parse::<u16>().ok());
            let relay_protocol =
                rel_port.and_then(|p| used.iter().find(|(up, _)| *up == p).map(|(_, t)| t.clone()));
            return json!({
                "local_type": ctype(l), "remote_type": ctype(r),
                "local_protocol": get(l, "protocol"), "remote_protocol": get(r, "protocol"),
                "local_turn_port": rel_port, "local_relay_protocol_inferred": relay_protocol,
                "local_raw": obj.get(l), "remote_raw": obj.get(r),
            });
        }
    }
    json!(null)
}

fn apply_servers(
    webrtc: &gst::Element,
    servers: &[IceSrv],
    policy: &str,
    ca: &Option<String>,
    shims: &mut Vec<TlsShim>,
    rep: &mut Value,
) -> Vec<String> {
    let mut used = Vec::new();
    for s in servers {
        let Some((scheme, host, port, q)) = ice::split_url(&s.url) else {
            err_push(rep, format!("unparsable ice url {}", s.url));
            continue;
        };
        match scheme.as_str() {
            "stun" => {
                if policy != "relay" {
                    webrtc.set_property("stun-server", format!("stun://{host}:{port}"));
                    used.push(format!("stun:{host}:{port}"));
                }
            }
            "turn" | "turns" => {
                let (Some(u), Some(c)) = (&s.username, &s.credential) else {
                    err_push(
                        rep,
                        format!("turn server {} has no credentials in Link header", s.url),
                    );
                    continue;
                };
                let (h, p, q2) = if scheme == "turns" {
                    match TlsShim::start(&host, port, ca.clone()) {
                        Ok(sh) => {
                            let np = sh.port;
                            shims.push(sh);
                            ("127.0.0.1".to_string(), np, "transport=tcp".to_string())
                        }
                        Err(e) => {
                            err_push(rep, format!("tls shim: {e}"));
                            continue;
                        }
                    }
                } else {
                    (host.clone(), port, q.clone())
                };
                let q2 = if q2.is_empty() {
                    String::new()
                } else {
                    format!("?{q2}")
                };
                let url = format!("turn://{}:{}@{}:{}{}", ice::pct(u), ice::pct(c), h, p, q2);
                let ok = webrtc.emit_by_name::<bool>("add-turn-server", &[&url]);
                used.push(format!(
                    "{scheme}:{host}:{port}{}{}",
                    if q.is_empty() { "" } else { "?" },
                    q
                ));
                if !ok {
                    err_push(
                        rep,
                        format!("add-turn-server rejected {scheme}:{host}:{port}"),
                    );
                }
            }
            _ => {}
        }
    }
    used
}

fn sdp_lines(sdp: &str, prefix: &str) -> Vec<String> {
    sdp.lines()
        .map(|l| l.trim())
        .filter(|l| l.starts_with(prefix))
        .map(|s| s.to_string())
        .collect()
}

fn mids_and_kinds(sdp: &str) -> Vec<(String, String)> {
    let (mut out, mut kind) = (Vec::new(), String::new());
    for l in sdp.lines().map(|l| l.trim()) {
        if let Some(r) = l.strip_prefix("m=") {
            kind = r.split_whitespace().next().unwrap_or("video").to_string();
        } else if let Some(m) = l.strip_prefix("a=mid:") {
            out.push((m.to_string(), kind.clone()));
        }
    }
    out
}

fn frag_for_candidates(offer: &str, cands: &[(u32, String)], end: bool) -> String {
    let mk = mids_and_kinds(offer);
    let mut f = String::new();
    let mut byline: std::collections::BTreeMap<u32, Vec<&String>> = Default::default();
    for (i, c) in cands {
        byline.entry(*i).or_default().push(c);
    }
    for (i, cs) in byline {
        let (mid, kind) = mk
            .get(i as usize)
            .cloned()
            .unwrap_or(("0".into(), "video".into()));
        f.push_str(&format!(
            "m={kind} 9 UDP/TLS/RTP/SAVPF 0\r\na=mid:{mid}\r\n"
        ));
        for c in cs {
            let c = c.trim_start_matches("a=");
            f.push_str(&format!("a={c}\r\n"));
        }
        if end {
            f.push_str("a=end-of-candidates\r\n");
        }
    }
    if f.is_empty() && end {
        let (mid, kind) = mk.first().cloned().unwrap_or(("0".into(), "video".into()));
        f = format!("m={kind} 9 UDP/TLS/RTP/SAVPF 0\r\na=mid:{mid}\r\na=end-of-candidates\r\n");
    }
    f
}

fn run_inner(cfg: &Cfg, rep: &mut Value) -> Result<(), String> {
    let t0 = Instant::now();
    let (hostport, base) = http::split_base(&cfg.url)?;
    let whep = format!("{base}/whep");
    let mut auth: Vec<(&str, String)> = vec![];
    if let Some(t) = &cfg.token {
        auth.push(("Authorization", format!("Bearer {t}")));
    }

    // 1. discovery
    rep["stage"] = json!("options");
    let o = http::request(
        &hostport,
        "OPTIONS",
        &whep,
        &[
            ("Origin", "http://qa.test".into()),
            ("Access-Control-Request-Method", "POST".into()),
        ],
        b"",
        Duration::from_secs(5),
    )?;
    let links = ice::parse_links(&o.headers_all("link"));
    let policy = match cfg.policy.as_str() {
        "auto" => o
            .header("x-ice-transport-policy")
            .unwrap_or("all")
            .to_string(),
        p => p.to_string(),
    };
    rep["options"] = json!({"status": o.status, "accept_post": o.header("accept-post"), "x_ice_transport_policy": o.header("x-ice-transport-policy"),
        "n_link": links.len(), "link_urls": links.iter().map(|l| l.url.clone()).collect::<Vec<_>>(),
        "link_has_credentials": links.iter().any(|l| l.credential.is_some()),
        "acao": o.header("access-control-allow-origin"), "expose": o.header("access-control-expose-headers")});
    rep["policy_used"] = json!(policy);

    // 2. pipeline
    gst::init().map_err(|e| e.to_string())?;
    let pipeline = gst::Pipeline::new();
    let webrtc = gst::ElementFactory::make("webrtcbin")
        .property_from_str("bundle-policy", "max-bundle")
        .property_from_str("ice-transport-policy", &policy)
        .build()
        .map_err(|e| e.to_string())?;
    pipeline.add(&webrtc).map_err(|e| e.to_string())?;
    if cfg.loopback {
        let agent = webrtc.property::<gst::glib::Object>("ice-agent");
        agent.emit_by_name::<bool>("add-local-ip-address", &[&"127.0.0.1"]);
    }
    let media = Arc::new(Mutex::new(Media::default()));
    let local_cands: Arc<Mutex<Vec<(u32, String)>>> = Arc::new(Mutex::new(Vec::new()));
    {
        let lc = local_cands.clone();
        webrtc.connect("on-ice-candidate", false, move |v| {
            let m = v[1].get::<u32>().unwrap_or(0);
            let c = v[2].get::<String>().unwrap_or_default();
            if !c.is_empty() {
                lc.lock().unwrap().push((m, c));
            }
            None
        });
    }
    let pipeline_weak = pipeline.downgrade();
    {
        let media = media.clone();
        webrtc.connect_pad_added(move |_, pad| {
            if pad.direction() != gst::PadDirection::Src {
                return;
            }
            let Some(pipeline) = pipeline_weak.upgrade() else {
                return;
            };
            let dec = gst::ElementFactory::make("decodebin").build().unwrap();
            let media2 = media.clone();
            let pl = pipeline.downgrade();
            dec.connect_pad_added(move |_, dpad| {
                let Some(pipeline) = pl.upgrade() else { return };
                let caps = dpad.current_caps().unwrap_or_else(|| dpad.query_caps(None));
                let name = caps
                    .structure(0)
                    .map(|s| s.name().to_string())
                    .unwrap_or_default();
                if name.starts_with("video/") {
                    let conv = gst::ElementFactory::make("videoconvert").build().unwrap();
                    let sink = gst_app::AppSink::builder()
                        .caps(
                            &gst::Caps::builder("video/x-raw")
                                .field("format", "I420")
                                .build(),
                        )
                        .sync(false)
                        .max_buffers(30)
                        .build();
                    let m = media2.clone();
                    sink.set_callbacks(
                        gst_app::AppSinkCallbacks::builder()
                            .new_sample(move |s| {
                                let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                                if let (Some(buf), Some(caps)) = (sample.buffer(), sample.caps()) {
                                    if let Ok(info) = gst_video::VideoInfo::from_caps(caps) {
                                        if let Ok(fr) =
                                            gst_video::VideoFrameRef::from_buffer_ref_readable(
                                                buf, &info,
                                            )
                                        {
                                            let (w, h) =
                                                (info.width() as usize, info.height() as usize);
                                            let d = fr.plane_data(0).unwrap();
                                            let bc =
                                                barcode::decode(d, info.stride()[0] as usize, w, h);
                                            let mut g = m.lock().unwrap();
                                            let t = now_ms();
                                            g.video_frames += 1;
                                            g.width = w as u32;
                                            g.height = h as u32;
                                            if g.first_video_ms == 0 {
                                                g.first_video_ms = t;
                                            }
                                            g.last_video_ms = t;
                                            match bc {
                                                Some((c, id)) => g.samples.push((t, c, id)),
                                                None => g.undecodable += 1,
                                            }
                                        }
                                    }
                                }
                                Ok(gst::FlowSuccess::Ok)
                            })
                            .build(),
                    );
                    pipeline.add_many([&conv, sink.upcast_ref()]).unwrap();
                    gst::Element::link_many([&conv, sink.upcast_ref()]).unwrap();
                    conv.sync_state_with_parent().ok();
                    sink.sync_state_with_parent().ok();
                    dpad.link(&conv.static_pad("sink").unwrap()).ok();
                } else if name.starts_with("audio/") {
                    let conv = gst::ElementFactory::make("audioconvert").build().unwrap();
                    let res = gst::ElementFactory::make("audioresample").build().unwrap();
                    let sink = gst_app::AppSink::builder()
                        .caps(
                            &gst::Caps::builder("audio/x-raw")
                                .field("format", "F32LE")
                                .field("channels", 1i32)
                                .field("rate", 48000i32)
                                .field("layout", "interleaved")
                                .build(),
                        )
                        .sync(false)
                        .build();
                    let m = media2.clone();
                    sink.set_callbacks(
                        gst_app::AppSinkCallbacks::builder()
                            .new_sample(move |s| {
                                let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                                if let Some(buf) = sample.buffer() {
                                    if let Ok(map) = buf.map_readable() {
                                        let mut g = m.lock().unwrap();
                                        let t = now_ms();
                                        if g.win_start == 0 {
                                            g.win_start = t;
                                        }
                                        g.audio_buffers += 1;
                                        for c in map.as_slice().chunks_exact(4) {
                                            let x =
                                                f32::from_le_bytes([c[0], c[1], c[2], c[3]]) as f64;
                                            g.audio_sq += x * x;
                                            g.audio_n += 1;
                                            g.win_sq += x * x;
                                            g.win_n += 1;
                                        }
                                        if t - g.win_start >= 1000 {
                                            let d = db(g.win_sq, g.win_n);
                                            g.windows_db.push(d);
                                            g.win_sq = 0.0;
                                            g.win_n = 0;
                                            g.win_start = t;
                                        }
                                    }
                                }
                                Ok(gst::FlowSuccess::Ok)
                            })
                            .build(),
                    );
                    pipeline.add_many([&conv, &res, sink.upcast_ref()]).unwrap();
                    gst::Element::link_many([&conv, &res, sink.upcast_ref()]).unwrap();
                    for e in [&conv, &res, sink.upcast_ref::<gst::Element>()] {
                        e.sync_state_with_parent().ok();
                    }
                    dpad.link(&conv.static_pad("sink").unwrap()).ok();
                    media2.lock().unwrap().audio_codec_seen = true;
                }
            });
            pipeline.add(&dec).unwrap();
            dec.sync_state_with_parent().ok();
            pad.link(&dec.static_pad("sink").unwrap()).ok();
        });
    }
    // transceivers (recvonly, H.264 constrained baseline + Opus), like a browser
    let vcaps = gst::Caps::builder("application/x-rtp")
        .field("media", "video")
        .field("encoding-name", "H264")
        .field("clock-rate", 90000i32)
        .field("payload", 96i32)
        .field("packetization-mode", "1")
        .field("profile-level-id", "42e01f")
        .build();
    let acaps = gst::Caps::builder("application/x-rtp")
        .field("media", "audio")
        .field("encoding-name", "OPUS")
        .field("clock-rate", 48000i32)
        .field("encoding-params", "2")
        .field("payload", 111i32)
        .build();
    for c in [&vcaps, &acaps] {
        let _t = webrtc.emit_by_name::<gst_webrtc::WebRTCRTPTransceiver>(
            "add-transceiver",
            &[&gst_webrtc::WebRTCRTPTransceiverDirection::Recvonly, c],
        );
    }
    pipeline
        .set_state(gst::State::Playing)
        .map_err(|e| e.to_string())?;

    // 3. servers
    let mut shims: Vec<TlsShim> = Vec::new();
    let mut used_servers = Vec::new();
    let need_post_creds = !cfg.ignore_link
        && links
            .iter()
            .any(|l| l.url.starts_with("turn") && l.credential.is_none());
    if !cfg.ignore_link && !need_post_creds {
        used_servers = apply_servers(&webrtc, &links, &policy, &cfg.turns_ca, &mut shims, rep);
    }
    if need_post_creds && !cfg.trickle {
        return Err("OPTIONS carries no TURN credentials (token set?): use --trickle (credentials arrive in the POST response)".into());
    }

    // 4. offer
    rep["stage"] = json!("offer");
    let offer_text;
    let offer_desc: Option<gst_webrtc::WebRTCSessionDescription>;
    if let Some(f) = &cfg.offer_file {
        offer_text = std::fs::read_to_string(f).map_err(|e| e.to_string())?;
        offer_desc = None;
    } else {
        let (tx, rx) = mpsc::channel();
        let p = gst::Promise::with_change_func(move |r| {
            let _ = tx.send(
                r.ok()
                    .flatten()
                    .and_then(|s| s.get::<gst_webrtc::WebRTCSessionDescription>("offer").ok()),
            );
        });
        webrtc.emit_by_name::<()>("create-offer", &[&None::<gst::Structure>, &p]);
        let d = rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "create-offer timeout")?
            .ok_or("create-offer failed")?;
        offer_text = d.sdp().as_text().map_err(|e| e.to_string())?;
        offer_desc = Some(d);
    }
    let set_local = |d: &gst_webrtc::WebRTCSessionDescription| {
        webrtc.emit_by_name::<()>("set-local-description", &[d, &None::<gst::Promise>]);
    };
    let wait_gather = |secs: f64| -> bool {
        let end = Instant::now() + Duration::from_secs_f64(secs);
        while Instant::now() < end {
            if webrtc.property::<gst_webrtc::WebRTCICEGatheringState>("ice-gathering-state")
                == gst_webrtc::WebRTCICEGatheringState::Complete
            {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    };
    let mut post_sdp = offer_text.clone();
    let mut gather_ms = None;
    if !cfg.trickle && offer_desc.is_some() {
        let g0 = Instant::now();
        set_local(offer_desc.as_ref().unwrap());
        let done = wait_gather(cfg.gather_timeout);
        gather_ms = Some(g0.elapsed().as_millis() as u64);
        rep["client_gather_complete"] = json!(done);
        let ld = webrtc
            .property::<Option<gst_webrtc::WebRTCSessionDescription>>("local-description")
            .ok_or("no local description")?;
        post_sdp = ld.sdp().as_text().map_err(|e| e.to_string())?;
    }
    let cands_in_offer: Vec<String> = sdp_lines(&post_sdp, "a=candidate:")
        .iter()
        .map(|c| candidate_type(c))
        .collect();
    rep["offer"] = json!({"candidate_types": cands_in_offer, "gather_ms": gather_ms, "trickle": cfg.trickle, "bytes": post_sdp.len()});

    // 5. POST
    rep["stage"] = json!("post");
    let mut hdrs = auth.clone();
    hdrs.push(("Content-Type", "application/sdp".into()));
    let tp = Instant::now();
    let resp = http::request(
        &hostport,
        "POST",
        &whep,
        &hdrs,
        post_sdp.as_bytes(),
        Duration::from_secs(15),
    )?;
    let post_ms = tp.elapsed().as_millis() as u64;
    let plinks = ice::parse_links(&resp.headers_all("link"));
    let answer = resp.body_str();
    let ans_types: Vec<String> = sdp_lines(&answer, "a=candidate:")
        .iter()
        .map(|c| candidate_type(c))
        .collect();
    rep["post"] = json!({"status": resp.status, "ms": post_ms, "location": resp.header("location"), "content_type": resp.header("content-type"),
        "etag": resp.header("etag"), "accept_patch": resp.header("accept-patch"), "retry_after": resp.header("retry-after"),
        "n_link": plinks.len(), "link_urls": plinks.iter().map(|l| l.url.clone()).collect::<Vec<_>>(),
        "link_has_credentials": plinks.iter().any(|l| l.credential.is_some()),
        "link_creds_differ_from_options": plinks.iter().any(|p| links.iter().any(|o| o.url == p.url && o.credential != p.credential)),
        "answer_candidate_types": ans_types,
        "answer_bytes": answer.len(), "answer_has_h264": answer.to_ascii_lowercase().contains("h264/90000"), "answer_has_opus": answer.to_ascii_lowercase().contains("opus/48000"),
        "answer_directions": sdp_lines(&answer, "a=").iter().filter(|l| ["a=sendonly", "a=recvonly", "a=sendrecv", "a=inactive"].contains(&l.as_str())).cloned().collect::<Vec<_>>(),
        "problem": if resp.status >= 400 { Some(resp.body_str()) } else { None }});
    if std::env::var("WHEP_CLIENT_DUMP_SDP").is_ok() {
        rep["offer_sdp"] = json!(post_sdp);
        rep["answer_sdp"] = json!(answer);
    }
    if resp.status != 201 {
        return Err(format!("POST returned {}", resp.status));
    }
    let location = resp
        .header("location")
        .ok_or("no Location header")?
        .to_string();
    let sess_path = if location.starts_with("http") {
        location
            .split_once("://")
            .and_then(|(_, r)| r.find('/').map(|i| r[i..].to_string()))
            .unwrap_or(location.clone())
    } else {
        location.clone()
    };
    rep["session_path"] = json!(sess_path);
    if need_post_creds {
        used_servers = apply_servers(&webrtc, &plinks, &policy, &cfg.turns_ca, &mut shims, rep);
    }
    rep["ice_servers_used"] = json!(used_servers);
    let tconn = Instant::now();
    if cfg.trickle {
        if let Some(d) = &offer_desc {
            set_local(d);
        }
    }
    let ans_msg = gst_sdp::SDPMessage::parse_buffer(answer.as_bytes())
        .map_err(|e| format!("answer SDP parse: {e}"))?;
    let ans_desc =
        gst_webrtc::WebRTCSessionDescription::new(gst_webrtc::WebRTCSDPType::Answer, ans_msg);
    webrtc.emit_by_name::<()>(
        "set-remote-description",
        &[&ans_desc, &None::<gst::Promise>],
    );
    rep["stage"] = json!("connecting");

    // 6. connect (+ trickle sender)
    let mut sent = 0usize;
    let mut end_sent = false;
    let patch_log: std::cell::RefCell<Vec<Value>> = std::cell::RefCell::new(vec![]);
    let flush = |end_ok: bool, sent: &mut usize, end_sent: &mut bool, webrtc: &gst::Element| {
        if !cfg.trickle {
            return;
        }
        let all = local_cands.lock().unwrap().clone();
        let gather_done = webrtc
            .property::<gst_webrtc::WebRTCICEGatheringState>("ice-gathering-state")
            == gst_webrtc::WebRTCICEGatheringState::Complete;
        if *sent < all.len() || (end_ok && gather_done && !*end_sent) {
            let batch: Vec<(u32, String)> = all[*sent..].to_vec();
            let end = gather_done && end_ok;
            let frag = frag_for_candidates(&offer_text, &batch, end);
            let mut h = auth.clone();
            h.push(("Content-Type", "application/trickle-ice-sdpfrag".into()));
            let r = http::request(
                &hostport,
                "PATCH",
                &sess_path,
                &h,
                frag.as_bytes(),
                Duration::from_secs(5),
            );
            patch_log.borrow_mut().push(json!({"n": batch.len(), "end": end, "status": r.as_ref().map(|r| r.status as i64).unwrap_or(-1)}));
            *sent = all.len();
            if end {
                *end_sent = true;
            }
        }
    };
    let mut connected_ms = None;
    let cend = Instant::now() + Duration::from_secs_f64(cfg.connect_timeout);
    while Instant::now() < cend {
        flush(true, &mut sent, &mut end_sent, &webrtc);
        let st = webrtc.property::<gst_webrtc::WebRTCICEConnectionState>("ice-connection-state");
        if matches!(
            st,
            gst_webrtc::WebRTCICEConnectionState::Connected
                | gst_webrtc::WebRTCICEConnectionState::Completed
        ) {
            connected_ms = Some(tconn.elapsed().as_millis() as u64 + post_ms);
            break;
        }
        if st == gst_webrtc::WebRTCICEConnectionState::Failed {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    rep["connected_ms"] = json!(connected_ms);
    rep["ice_state"] = json!(format!(
        "{:?}",
        webrtc.property::<gst_webrtc::WebRTCICEConnectionState>("ice-connection-state")
    ));
    rep["stage"] = json!(if connected_ms.is_some() {
        "media"
    } else {
        "connect_failed"
    });

    // 7. hold
    let mut stats_last: Option<Value> = None;
    let mut restart = json!(null);
    if connected_ms.is_some() {
        let hold_start = Instant::now();
        let mut next_stats = Instant::now() + Duration::from_secs(2);
        let mut restarted = false;
        while hold_start.elapsed().as_secs_f64() < cfg.hold {
            flush(true, &mut sent, &mut end_sent, &webrtc);
            if Instant::now() >= next_stats {
                if let Some(s) = get_stats(&webrtc) {
                    stats_last = Some(s);
                }
                next_stats = Instant::now() + Duration::from_secs(5);
            }
            if let Some(after) = cfg.ice_restart_after {
                if !restarted && hold_start.elapsed().as_secs_f64() >= after {
                    restarted = true;
                    let mut pl = vec![];
                    restart = do_ice_restart(
                        &webrtc, &hostport, &sess_path, &auth, &answer, &media, &mut pl, cfg,
                    );
                    patch_log.borrow_mut().extend(pl);
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if let Some(s) = get_stats(&webrtc) {
            stats_last = Some(s);
        }
    }
    flush(true, &mut sent, &mut end_sent, &webrtc);
    rep["ice_restart"] = restart;
    rep["patches"] = json!(patch_log.borrow().clone());
    let mut used_pt: Vec<(u16, String)> = shims
        .iter()
        .map(|sh| (sh.port, "tls".to_string()))
        .collect();
    used_pt.extend(
        links
            .iter()
            .chain(plinks.iter())
            .filter_map(|l| ice::split_url(&l.url))
            .filter(|(sc, ..)| sc.starts_with("turn"))
            .map(|(sc, _, port, q)| {
                (
                    port,
                    if sc == "turns" {
                        "tls".to_string()
                    } else if q.contains("transport=tcp") {
                        "tcp".to_string()
                    } else {
                        "udp".to_string()
                    },
                )
            }),
    );
    let pair = stats_last
        .as_ref()
        .map(|s| selected_pair(s, &used_pt))
        .unwrap_or(json!(null));
    rep["selected_pair"] = pair.clone();
    let lc = local_cands.lock().unwrap().clone();
    rep["local_candidate_types"] = json!(lc
        .iter()
        .map(|(_, c)| format!("{}/{}", candidate_type(c), candidate_proto(c)))
        .collect::<Vec<_>>());
    if let Some(s) = &stats_last {
        // keep a compact copy of candidate stats for diagnosis (no credentials are present in stats)
        rep["stats_candidates"] = json!(s.as_object().map(|o| o
            .iter()
            .filter(
                |(k, _)| std::env::var("WHEP_CLIENT_ALL_STATS").is_ok() || k.contains("candidate")
            )
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect::<serde_json::Map<_, _>>()));
    }

    // 8. media report
    {
        let m = media.lock().unwrap();
        let s = &m.samples;
        let mut non_inc = 0u64;
        let mut repeats = 0u64;
        let mut skipped = 0u64;
        let mut max_step = 0u32;
        for w in s.windows(2) {
            if w[1].2 != w[0].2 {
                continue; // clip change
            }
            if w[1].1 == w[0].1 {
                repeats += 1;
            } else if w[1].1 < w[0].1 {
                non_inc += 1;
            } else {
                let d = (w[1].1 - w[0].1) as u32;
                max_step = max_step.max(d);
                skipped += d as u64 - 1;
            }
        }
        let mut gaps: Vec<u64> = s.windows(2).map(|w| w[1].0 - w[0].0).collect();
        let max_gap = gaps.iter().copied().max().unwrap_or(0);
        gaps.sort();
        let mut lat: Vec<f64> = vec![];
        if let Some(e) = cfg.epoch_ms {
            for (t, c, _) in s.iter() {
                lat.push(*t as f64 - (e + *c as f64 * 1000.0 / cfg.ref_fps));
            }
            lat.sort_by(|a, b| a.partial_cmp(b).unwrap());
        }
        let pct = |v: &Vec<f64>, p: f64| {
            if v.is_empty() {
                json!(null)
            } else {
                json!(v[((v.len() - 1) as f64 * p) as usize])
            }
        };
        let mut win = m.windows_db.clone();
        win.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let ids: std::collections::BTreeSet<u8> = s.iter().map(|x| x.2).collect();
        rep["video"] = json!({"frames": m.video_frames, "decoded_barcodes": s.len(), "undecodable": m.undecodable, "width": m.width, "height": m.height,
            "counter_repeats": repeats, "counter_regressions": non_inc, "counter_skipped": skipped, "max_counter_step": max_step,
            "max_frame_gap_ms": max_gap, "first_counter": s.first().map(|x| x.1), "last_counter": s.last().map(|x| x.1), "clip_ids": ids,
            "first_frame_after_connect_ms": if m.first_video_ms > 0 { Some(m.first_video_ms as i64 - (now_ms() as i64 - t0.elapsed().as_millis() as i64)) } else { None },
            "latency_ms": {"p50": pct(&lat, 0.5), "p95": pct(&lat, 0.95), "max": pct(&lat, 1.0), "min": pct(&lat, 0.0), "n": lat.len()},
            "samples": s.iter().map(|x| json!([x.0, x.1, x.2])).take(20000).collect::<Vec<_>>()});
        rep["audio"] = json!({"buffers": m.audio_buffers, "rms_dbfs": db(m.audio_sq, m.audio_n), "window_dbfs_min": win.first(), "window_dbfs_median": win.get(win.len() / 2), "samples": m.audio_n});
    }

    // 9. teardown
    rep["stage"] = json!("teardown");
    if cfg.no_delete {
        rep["delete"] = json!({"skipped": true});
    } else {
        let d = http::request(
            &hostport,
            "DELETE",
            &sess_path,
            &auth,
            b"",
            Duration::from_secs(5),
        );
        rep["delete"] = match d {
            Ok(r) => json!({"status": r.status}),
            Err(e) => json!({"error": e}),
        };
    }
    let _ = pipeline.set_state(gst::State::Null);
    drop(shims);

    // verdict
    let v = &rep["video"];
    let mut ok =
        connected_ms.is_some() && v["frames"].as_u64().unwrap_or(0) >= cfg.min_frames.max(1);
    if let Some((w, h)) = cfg.expect_size {
        ok &= v["width"].as_u64() == Some(w as u64) && v["height"].as_u64() == Some(h as u64);
    }
    if let Some(p) = &cfg.expect_pair {
        ok &= pair["local_type"].as_str() == Some(p.as_str());
    }
    if !cfg.no_delete {
        ok &= rep["delete"]["status"].as_u64() == Some(200);
    }
    rep["ok"] = json!(
        ok && rep["errors"]
            .as_array()
            .map(|a| a.is_empty())
            .unwrap_or(true)
    );
    rep["total_ms"] = json!(t0.elapsed().as_millis() as u64);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn do_ice_restart(
    webrtc: &gst::Element,
    hostport: &str,
    path: &str,
    auth: &[(&str, String)],
    answer: &str,
    media: &Arc<Mutex<Media>>,
    patches: &mut Vec<Value>,
    cfg: &Cfg,
) -> Value {
    let t = Instant::now();
    let frames_before = media.lock().unwrap().video_frames;
    let (tx, rx) = mpsc::channel();
    let opts = gst::Structure::builder("options")
        .field("ice-restart", true)
        .build();
    let p = gst::Promise::with_change_func(move |r| {
        let _ = tx.send(
            r.ok()
                .flatten()
                .and_then(|s| s.get::<gst_webrtc::WebRTCSessionDescription>("offer").ok()),
        );
    });
    let prev_local_ufrag = webrtc.property::<Option<gst_webrtc::WebRTCSessionDescription>>("local-description").map(|d| sdp_lines(&d.sdp().as_text().unwrap_or_default(), "a=ice-ufrag:").first().cloned().unwrap_or_default()).unwrap_or_default();
    webrtc.emit_by_name::<()>("create-offer", &[&Some(opts), &p]);
    let Some(d) = rx.recv_timeout(Duration::from_secs(5)).ok().flatten() else {
        return json!({"error": "create-offer(ice-restart) failed"});
    };
    let offer_text = d.sdp().as_text().unwrap_or_default();
    let (stx, srx) = mpsc::channel();
    let sp = gst::Promise::with_change_func(move |_| {
        let _ = stx.send(());
    });
    webrtc.emit_by_name::<()>("set-local-description", &[&d, &sp]);
    let _ = srx.recv_timeout(Duration::from_secs(5));
    let end = Instant::now() + Duration::from_secs_f64(cfg.gather_timeout);
    while Instant::now() < end
        && webrtc.property::<gst_webrtc::WebRTCICEGatheringState>("ice-gathering-state")
            != gst_webrtc::WebRTCICEGatheringState::Complete
    {
        std::thread::sleep(Duration::from_millis(20));
    }
    let ld = webrtc.property::<Option<gst_webrtc::WebRTCSessionDescription>>("local-description");
    let Some(ld) = ld else {
        return json!({"error": "no local description"});
    };
    let text = ld.sdp().as_text().unwrap_or_default();
    let ufrag = sdp_lines(&offer_text, "a=ice-ufrag:")
        .first()
        .cloned()
        .unwrap_or_default();
    let pwd = sdp_lines(&offer_text, "a=ice-pwd:")
        .first()
        .cloned()
        .unwrap_or_default();
    let synthetic = ufrag == prev_local_ufrag;
    let (ufrag, pwd) = if synthetic {
        // webrtcbin 1.28.7 ignores create-offer `ice-restart` (no ICE restart support): send fresh random credentials so the server side of the
        // restart (PATCH semantics, 200 + new ufrag/pwd/candidates, same session id) is still exercised; media cannot switch on this client.
        let n = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        (format!("a=ice-ufrag:QA{:x}rs", n), format!("a=ice-pwd:qapwd{:x}{:x}restartrestart", n, n.rotate_left(17)))
    } else {
        (ufrag, pwd)
    };
    let mk = mids_and_kinds(&text);
    let (mid, kind) = mk.first().cloned().unwrap_or(("0".into(), "video".into()));
    let mut frag = format!("{ufrag}\r\n{pwd}\r\nm={kind} 9 UDP/TLS/RTP/SAVPF 0\r\na=mid:{mid}\r\n");
    let cands = sdp_lines(&text, "a=candidate:");
    for c in &cands {
        frag.push_str(&format!("{c}\r\n"));
    }
    frag.push_str("a=end-of-candidates\r\n");
    let mut h: Vec<(&str, String)> = auth.to_vec();
    h.push(("Content-Type", "application/trickle-ice-sdpfrag".into()));
    let r = match http::request(
        hostport,
        "PATCH",
        path,
        &h,
        frag.as_bytes(),
        Duration::from_secs(8),
    ) {
        Ok(r) => r,
        Err(e) => return json!({"error": e}),
    };
    patches.push(json!({"restart": true, "status": r.status}));
    if r.status != 200 {
        return json!({"status": r.status, "body": r.body_str(), "synthetic": synthetic});
    }
    let body = r.body_str();
    if synthetic {
        let (nu, np) = (sdp_lines(&body, "a=ice-ufrag:").first().cloned(), sdp_lines(&body, "a=ice-pwd:").first().cloned());
        return json!({"status": 200, "synthetic": true, "new_ufrag": nu.is_some(), "new_pwd": np.is_some(), "new_candidates": sdp_lines(&body, "a=candidate:").len(), "answer_ufrag_changed": nu.map(|u| !answer.contains(&u)), "resume_ms": null});
    }
    let (nu, np) = (
        sdp_lines(&body, "a=ice-ufrag:").first().cloned(),
        sdp_lines(&body, "a=ice-pwd:").first().cloned(),
    );
    let ncands = sdp_lines(&body, "a=candidate:");
    // rebuild the answer: swap credentials and candidates
    let mut out = String::new();
    let mut first_m_done = false;
    for l in answer.lines() {
        let lt = l.trim();
        if lt.starts_with("a=ice-ufrag:") {
            out.push_str(&format!("{}\r\n", nu.clone().unwrap_or(lt.to_string())));
        } else if lt.starts_with("a=ice-pwd:") {
            out.push_str(&format!("{}\r\n", np.clone().unwrap_or(lt.to_string())));
        } else if lt.starts_with("a=candidate:") || lt.starts_with("a=end-of-candidates") {
            continue;
        } else {
            out.push_str(&format!("{lt}\r\n"));
            if lt.starts_with("a=mid:") && !first_m_done {
                first_m_done = true;
                for c in &ncands {
                    out.push_str(&format!("{c}\r\n"));
                }
                out.push_str("a=end-of-candidates\r\n");
            }
        }
    }
    let Ok(msg) = gst_sdp::SDPMessage::parse_buffer(out.as_bytes()) else {
        return json!({"error": "bad rebuilt answer"});
    };
    let ad = gst_webrtc::WebRTCSessionDescription::new(gst_webrtc::WebRTCSDPType::Answer, msg);
    webrtc.emit_by_name::<()>("set-remote-description", &[&ad, &None::<gst::Promise>]);
    let tr = Instant::now();
    let mut resumed = None;
    while tr.elapsed() < Duration::from_secs(10) {
        if media.lock().unwrap().video_frames > frames_before + 5 {
            resumed = Some(t.elapsed().as_millis() as u64);
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    json!({"status": 200, "new_ufrag": nu.is_some(), "new_pwd": np.is_some(), "new_candidates": ncands.len(), "answer_ufrag_changed": nu.map(|u| !answer.contains(&u)), "resume_ms": resumed})
}

/// `whep-client offer`: print a recvonly H.264+Opus offer (no ICE servers, host candidates not gathered) for raw-HTTP scenarios (W5/W9/W14).
pub fn make_offer() -> Result<String, String> {
    gst::init().map_err(|e| e.to_string())?;
    let pipeline = gst::Pipeline::new();
    let webrtc = gst::ElementFactory::make("webrtcbin")
        .property_from_str("bundle-policy", "max-bundle")
        .build()
        .map_err(|e| e.to_string())?;
    pipeline.add(&webrtc).map_err(|e| e.to_string())?;
    let vcaps = gst::Caps::builder("application/x-rtp")
        .field("media", "video")
        .field("encoding-name", "H264")
        .field("clock-rate", 90000i32)
        .field("payload", 102i32)
        .field("packetization-mode", "1")
        .field("profile-level-id", "42e01f")
        .build();
    let acaps = gst::Caps::builder("application/x-rtp")
        .field("media", "audio")
        .field("encoding-name", "OPUS")
        .field("clock-rate", 48000i32)
        .field("encoding-params", "2")
        .field("payload", 109i32)
        .build();
    for c in [&vcaps, &acaps] {
        let _t = webrtc.emit_by_name::<gst_webrtc::WebRTCRTPTransceiver>(
            "add-transceiver",
            &[&gst_webrtc::WebRTCRTPTransceiverDirection::Recvonly, c],
        );
    }
    pipeline
        .set_state(gst::State::Playing)
        .map_err(|e| e.to_string())?;
    let (tx, rx) = mpsc::channel();
    let p = gst::Promise::with_change_func(move |r| {
        let _ = tx.send(
            r.ok()
                .flatten()
                .and_then(|s| s.get::<gst_webrtc::WebRTCSessionDescription>("offer").ok()),
        );
    });
    webrtc.emit_by_name::<()>("create-offer", &[&None::<gst::Structure>, &p]);
    let d = rx
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| "create-offer timeout")?
        .ok_or("create-offer failed")?;
    let t = d.sdp().as_text().map_err(|e| e.to_string())?;
    let _ = pipeline.set_state(gst::State::Null);
    Ok(t.replace('\n', "\r\n").replace("\r\r\n", "\r\n"))
}

/// Experiment: does webrtcbin produce new ICE credentials for a create-offer with `ice-restart`?
pub fn restart_probe() -> String {
    gst::init().unwrap();
    let pipeline = gst::Pipeline::new();
    let w = gst::ElementFactory::make("webrtcbin").property_from_str("bundle-policy", "max-bundle").build().unwrap();
    pipeline.add(&w).unwrap();
    let c = gst::Caps::builder("application/x-rtp").field("media", "audio").field("encoding-name", "OPUS").field("clock-rate", 48000i32).field("encoding-params", "2").field("payload", 111i32).build();
    let _t = w.emit_by_name::<gst_webrtc::WebRTCRTPTransceiver>("add-transceiver", &[&gst_webrtc::WebRTCRTPTransceiverDirection::Recvonly, &c]);
    pipeline.set_state(gst::State::Playing).unwrap();
    let mk = |opts: Option<gst::Structure>| {
        let (tx, rx) = mpsc::channel();
        let p = gst::Promise::with_change_func(move |r| {
            let _ = tx.send(r.ok().flatten().and_then(|s| s.get::<gst_webrtc::WebRTCSessionDescription>("offer").ok()));
        });
        w.emit_by_name::<()>("create-offer", &[&opts, &p]);
        rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap()
    };
    let uf = |d: &gst_webrtc::WebRTCSessionDescription| sdp_lines(&d.sdp().as_text().unwrap(), "a=ice-ufrag:").first().cloned().unwrap_or_default();
    let o1 = mk(None);
    let (stx, srx) = mpsc::channel();
    w.emit_by_name::<()>("set-local-description", &[&o1, &gst::Promise::with_change_func(move |_| { let _ = stx.send(()); })]);
    srx.recv_timeout(Duration::from_secs(5)).unwrap();
    let o2 = mk(None);
    let o3 = mk(Some(gst::Structure::builder("options").field("ice-restart", true).build()));
    format!("o1={} plain-second={} restart={}", uf(&o1), uf(&o2), uf(&o3))
}
