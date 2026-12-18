//! M4 Phase 0 spike (SPIKE-M4.md): TURN over TCP / TLS through `webrtcbin`.
//!
//! Not shipped code. Two `webrtcbin` in one process: a sendonly "server" (answerer, like the monitor)
//! and a recvonly "client" (offerer). Both get the same TURN configuration and an
//! `ice-transport-policy`. SDP is exchanged non-trickle in-process (like WHEP: wait for gathering).
//!
//! ```text
//! cargo run -p playout-pipeline --example spike_m4 -- --turn 'turn://u:p@127.0.0.1:3478?transport=tcp' --policy relay
//! cargo run -p playout-pipeline --example spike_m4 -- --turn-srv URL --turn-cli URL [--policy all|relay] [--secs 5]
//! ```
//! Prints `RESULT {json}`; per-phase timings are in ms since the offer was created.
use gst::glib;
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_sdp as gst_sdp;
use gstreamer_webrtc as gst_webrtc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn arg(name: &str) -> Option<String> {
    let a: Vec<String> = std::env::args().collect();
    a.iter()
        .position(|x| x == name)
        .and_then(|i| a.get(i + 1).cloned())
}

struct Side {
    pipe: gst::Pipeline,
    bin: gst::Element,
    name: &'static str,
}

fn promise_reply(
    bin: &gst::Element,
    signal: &str,
    args: &[&dyn ToValue],
) -> Option<gst::Structure> {
    let (tx, rx) = std::sync::mpsc::channel();
    let promise = gst::Promise::with_change_func(move |r| {
        let _ = tx.send(r.ok().flatten().map(|s| s.to_owned()));
    });
    let mut v: Vec<gst::glib::Value> = args.iter().map(|a| a.to_value()).collect();
    v.push(promise.to_value());
    let _ = bin.emit_by_name_with_values(signal, &v);
    rx.recv_timeout(Duration::from_secs(10)).ok().flatten()
}

fn gathering_done(bin: &gst::Element) -> bool {
    let s: gst_webrtc::WebRTCICEGatheringState = bin.property("ice-gathering-state");
    s == gst_webrtc::WebRTCICEGatheringState::Complete
}

fn wait_gather(bin: &gst::Element, max: Duration) -> Duration {
    let t = Instant::now();
    while !gathering_done(bin) && t.elapsed() < max {
        std::thread::sleep(Duration::from_millis(10));
    }
    t.elapsed()
}

fn candidates(sdp: &str) -> Vec<String> {
    // keep only `typ` and protocol: no need to print addresses
    sdp.lines()
        .filter(|l| l.starts_with("a=candidate"))
        .map(|l| {
            let p: Vec<&str> = l.split_whitespace().collect();
            let typ = p
                .iter()
                .position(|x| *x == "typ")
                .and_then(|i| p.get(i + 1))
                .copied()
                .unwrap_or("?");
            format!(
                "{}/{}@{}",
                p.get(2).unwrap_or(&"?"),
                typ,
                p.get(4).unwrap_or(&"?")
            )
        })
        .collect()
}

fn stats_pairs(bin: &gst::Element) -> Vec<String> {
    let Some(st) = promise_reply(bin, "get-stats", &[&None::<gst::Pad>]) else {
        return vec!["<no stats>".into()];
    };
    let mut out = vec![];
    let mut cands = std::collections::HashMap::new();
    for (name, v) in st.iter() {
        let Ok(sub) = v.get::<gst::Structure>() else {
            continue;
        };
        let id = name.to_string();
        let ty = sub.to_string();
        if ty.contains("candidate-type") {
            let ct = sub.get::<String>("candidate-type").unwrap_or_default();
            let proto = sub.get::<String>("protocol").unwrap_or_default();
            let relay_proto = sub.get::<String>("relay-protocol").unwrap_or_default();
            cands.insert(id.clone(), format!("{ct}/{proto}/{relay_proto}"));
        }
        if ty.contains("local-candidate-id") {
            out.push(sub.to_string());
        }
    }
    out.into_iter()
        .map(|s| {
            // map ids to candidate descriptions
            let mut r = s;
            for (id, d) in &cands {
                r = r.replace(id, d);
            }
            r.chars().take(400).collect()
        })
        .collect()
}

fn make_side(name: &'static str, policy: &str, turn: Option<&str>) -> Side {
    let pipe = gst::Pipeline::new();
    let bin = gst::ElementFactory::make("webrtcbin")
        .name(name)
        .property_from_str("bundle-policy", "max-bundle")
        .property_from_str("ice-transport-policy", policy)
        .build()
        .expect("webrtcbin");
    pipe.add(&bin).unwrap();
    if let Some(t) = turn {
        let ok: bool = bin.emit_by_name("add-turn-server", &[&t]);
        eprintln!("[{name}] add-turn-server -> {ok}");
    }
    if std::env::var("SPIKE_LOOPBACK").is_ok() {
        let ice: glib::Object = bin.property("ice-agent");
        let ok: bool = ice.emit_by_name("add-local-ip-address", &[&"127.0.0.1"]);
        eprintln!("[{name}] add-local-ip-address 127.0.0.1 -> {ok}");
    }
    Side { pipe, bin, name }
}

fn main() {
    gst::init().unwrap();
    let policy = arg("--policy").unwrap_or_else(|| "relay".into());
    let both = arg("--turn");
    let turn_srv = arg("--turn-srv").or_else(|| both.clone());
    let turn_cli = arg("--turn-cli").or(both);
    let secs: u64 = arg("--secs").and_then(|s| s.parse().ok()).unwrap_or(5);

    // ---- client (recvonly offerer)
    let cli = make_side("client", &policy, turn_cli.as_deref());
    let vcaps = gst::Caps::builder("application/x-rtp")
        .field("media", "video")
        .field("encoding-name", "H264")
        .field("clock-rate", 90000i32)
        .field(
            "payload",
            arg("--client-pt")
                .and_then(|s| s.parse::<i32>().ok())
                .unwrap_or(96),
        )
        .field("packetization-mode", "1")
        .field("profile-level-id", "42e01f")
        .build();
    let _tr: glib::Object = cli.bin.emit_by_name(
        "add-transceiver",
        &[&gst_webrtc::WebRTCRTPTransceiverDirection::Recvonly, &vcaps],
    );
    let frames = Arc::new(AtomicU64::new(0));
    {
        let pipe = cli.pipe.clone();
        let frames = frames.clone();
        cli.bin.connect_pad_added(move |_, pad| {
            if pad.direction() != gst::PadDirection::Src {
                return;
            }
            let fs = gst::ElementFactory::make("fakesink")
                .property("sync", false)
                .property("async", false)
                .build()
                .unwrap();
            pipe.add(&fs).unwrap();
            fs.sync_state_with_parent().unwrap();
            let f = frames.clone();
            fs.static_pad("sink")
                .unwrap()
                .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                    f.fetch_add(1, Ordering::Relaxed);
                    gst::PadProbeReturn::Ok
                });
            pad.link(&fs.static_pad("sink").unwrap()).unwrap();
            eprintln!(
                "[client] media pad {} caps {:?}",
                pad.name(),
                pad.current_caps().map(|c| c.to_string())
            );
        });
    }
    // ---- server (sendonly answerer)
    let srv = make_side("server", &policy, turn_srv.as_deref());
    let src = gst::parse::bin_from_description(
        "videotestsrc is-live=true ! video/x-raw,width=320,height=180,framerate=15/1 ! videoconvert ! \
         x264enc tune=zerolatency speed-preset=ultrafast bitrate=300 key-int-max=15 bframes=0 ! \
         video/x-h264,profile=constrained-baseline ! h264parse ! rtph264pay pt=96 config-interval=-1 ! \
         capsfilter caps=application/x-rtp,media=video,encoding-name=H264,payload=96,clock-rate=90000",
        true,
    )
    .unwrap();
    srv.pipe.add(&src).unwrap();

    cli.pipe.set_state(gst::State::Playing).unwrap();
    // monitor which side connected
    let t0 = Instant::now();
    let connected_at: Arc<Mutex<[Option<u128>; 2]>> = Arc::new(Mutex::new([None, None]));
    for (i, s) in [&cli, &srv].iter().enumerate() {
        let c = connected_at.clone();
        s.bin
            .connect_notify(Some("ice-connection-state"), move |b, _| {
                let st: gst_webrtc::WebRTCICEConnectionState = b.property("ice-connection-state");
                eprintln!(
                    "[{i}] ice-connection-state {:?} @{}ms",
                    st,
                    t0.elapsed().as_millis()
                );
                if matches!(
                    st,
                    gst_webrtc::WebRTCICEConnectionState::Connected
                        | gst_webrtc::WebRTCICEConnectionState::Completed
                ) {
                    c.lock().unwrap()[i].get_or_insert(t0.elapsed().as_millis());
                }
            });
    }
    let t_offer = Instant::now();
    let offer = {
        let r = promise_reply(&cli.bin, "create-offer", &[&None::<gst::Structure>]).expect("offer");
        r.get::<gst_webrtc::WebRTCSessionDescription>("offer")
            .unwrap()
    };
    cli.bin
        .emit_by_name::<()>("set-local-description", &[&offer, &None::<gst::Promise>]);
    let gather_cli = wait_gather(&cli.bin, Duration::from_secs(15));
    let offer_full: gst_webrtc::WebRTCSessionDescription = cli
        .bin
        .property::<Option<gst_webrtc::WebRTCSessionDescription>>("local-description")
        .unwrap();
    let offer_text = offer_full.sdp().to_string();
    let cand_cli = candidates(&offer_text);

    // server: link src to a sink pad (creates the transceiver the offer m-line matches), set remote, answer.
    let sdp = gst_sdp::SDPMessage::parse_buffer(offer_text.as_bytes()).unwrap();
    let remote = gst_webrtc::WebRTCSessionDescription::new(gst_webrtc::WebRTCSDPType::Offer, sdp);
    srv.pipe.set_state(gst::State::Playing).unwrap();
    let pad = srv.bin.request_pad_simple("sink_%u").unwrap();
    src.static_pad("src").unwrap().link(&pad).unwrap();
    srv.bin
        .emit_by_name::<()>("set-remote-description", &[&remote, &None::<gst::Promise>]);
    let t_ans = Instant::now();
    let r = promise_reply(&srv.bin, "create-answer", &[&None::<gst::Structure>]).expect("answer");
    let answer = r
        .get::<gst_webrtc::WebRTCSessionDescription>("answer")
        .unwrap();
    srv.bin
        .emit_by_name::<()>("set-local-description", &[&answer, &None::<gst::Promise>]);
    let gather_srv = wait_gather(&srv.bin, Duration::from_secs(15));
    let answer_full: gst_webrtc::WebRTCSessionDescription = srv
        .bin
        .property::<Option<gst_webrtc::WebRTCSessionDescription>>("local-description")
        .unwrap();
    let answer_text = answer_full.sdp().to_string();
    let cand_srv = candidates(&answer_text);
    let ans_ready = t_offer.elapsed();
    let _ = t_ans;

    let sdp = gst_sdp::SDPMessage::parse_buffer(answer_text.as_bytes()).unwrap();
    let remote = gst_webrtc::WebRTCSessionDescription::new(gst_webrtc::WebRTCSDPType::Answer, sdp);
    cli.bin
        .emit_by_name::<()>("set-remote-description", &[&remote, &None::<gst::Promise>]);
    let t_apply = Instant::now();

    let deadline = Instant::now() + Duration::from_secs(20);
    while connected_at.lock().unwrap().iter().any(|c| c.is_none()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let to_connected = t_apply.elapsed();
    let both_connected = connected_at.lock().unwrap().iter().all(|c| c.is_some());
    std::thread::sleep(Duration::from_secs(secs));
    if let Some(a) = cli
        .bin
        .property::<Option<gst_webrtc::WebRTCSessionDescription>>("remote-description")
    {
        eprintln!(
            "[client] answer m-lines: {}",
            a.sdp()
                .to_string()
                .lines()
                .filter(|l| l.starts_with("m=")
                    || l.starts_with("a=rtpmap")
                    || l.starts_with("a=fmtp"))
                .collect::<Vec<_>>()
                .join(" | ")
        );
    }
    let n = frames.load(Ordering::Relaxed);
    let pairs_cli = stats_pairs(&cli.bin);
    let pairs_srv = stats_pairs(&srv.bin);
    println!(
        "RESULT {}",
        serde_json::json!({
            "policy": policy,
            "connected": both_connected,
            "gather_client_ms": gather_cli.as_millis(),
            "gather_server_ms": gather_srv.as_millis(),
            "answer_ready_ms": ans_ready.as_millis(),
            "answer_applied_to_connected_ms": to_connected.as_millis(),
            "client_candidates": cand_cli,
            "server_candidates": cand_srv,
            "frames_received": n,
            "client_pairs": pairs_cli,
            "server_pairs": pairs_srv,
        })
    );
    let _ = (cli.name, srv.name);
    cli.pipe.set_state(gst::State::Null).unwrap();
    srv.pipe.set_state(gst::State::Null).unwrap();
}
