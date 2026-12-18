//! Monitor tests: tap contract (no viewers needed) and loopback integration tests with an
//! in-process `webrtcbin` client (host candidates on 127.0.0.1 via the `WHEP_ICE_LOOPBACK` hook).

use super::tap::{MonitorTap, TapShared, TapSrcs};
use super::*;
use crate::format::ProgramFormat;
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app as gst_app;
use gstreamer_sdp as gst_sdp;
use gstreamer_webrtc as gst_webrtc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::Instant;

fn init() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        gst::init().unwrap();
        // Test hook read by `Shared::new`: gather 127.0.0.1 host candidates.
        std::env::set_var("WHEP_ICE_LOOPBACK", "1");
    });
}

fn small_format() -> ProgramFormat {
    ProgramFormat {
        width: 320,
        height: 180,
        fps_num: 25,
        fps_den: 1,
        sample_rate: 48_000,
        channels: 2,
    }
}

fn test_cfg() -> MonitorConfig {
    MonitorConfig {
        video_size: (320, 180),
        video_kbps: 300,
        max_viewers: 2,
        connect_timeout: Duration::from_secs(5),
        disconnected_timeout: Duration::from_secs(3),
        gather_timeout: Duration::from_secs(3),
        ..MonitorConfig::default()
    }
}

fn video_buf(f: &ProgramFormat, n: u64) -> gst::Buffer {
    let size = (f.width * f.height * 3 / 2) as usize;
    let mut v = vec![0x60u8; size];
    // Moving bar so the encoder has something to do.
    let x = (n as usize * 4) % f.width as usize;
    for y in 0..f.height as usize {
        v[y * f.width as usize + x] = 0xf0;
    }
    let mut b = gst::Buffer::from_mut_slice(v);
    {
        let m = b.get_mut().unwrap();
        m.set_pts(f.video_pts(n));
        m.set_duration(f.frame_duration());
    }
    b
}

fn audio_buf(f: &ProgramFormat, n: u64) -> gst::Buffer {
    let samples = crate::format::AUDIO_CHUNK_SAMPLES as usize;
    let mut v = Vec::with_capacity(samples * 8);
    for i in 0..samples {
        let t = (n as usize * samples + i) as f32 / f.sample_rate as f32;
        let s = (t * 440.0 * std::f32::consts::TAU).sin() * 0.3;
        for _ in 0..f.channels {
            v.extend_from_slice(&s.to_le_bytes());
        }
    }
    let mut b = gst::Buffer::from_mut_slice(v);
    b.get_mut()
        .unwrap()
        .set_pts(f.audio_pts(n * crate::format::AUDIO_CHUNK_SAMPLES));
    b
}

/// Feeds the tap at real time (like the engine, no lead) until `stop`.
fn spawn_producer(
    tap: MonitorTap,
    f: ProgramFormat,
    stop: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let t0 = Instant::now();
        let (mut v, mut a) = (0u64, 0u64);
        while !stop.load(Relaxed) {
            let now = gst::ClockTime::from_nseconds(t0.elapsed().as_nanos() as u64);
            while f.video_pts(v) <= now {
                tap.offer_video(&video_buf(&f, v));
                v += 1;
            }
            while f.audio_pts(a * crate::format::AUDIO_CHUNK_SAMPLES) <= now {
                tap.offer_audio(&audio_buf(&f, a));
                a += 1;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    })
}

// ---------------------------------------------------------------------------------------------
// tap

/// appsrc -> appsink pairs standing in for the monitor pipeline.
fn sink_rig(
    shared: &TapShared,
    f: &ProgramFormat,
    start_pipeline: bool,
    max_v: u64,
) -> (gst::Pipeline, gst_app::AppSink, gst_app::AppSink) {
    let pl = gst::parse::launch(
        "appsrc name=v is-live=true format=time do-timestamp=false max-buffers=4 max-bytes=0 leaky-type=downstream ! appsink name=vs sync=false max-buffers=100 \
         appsrc name=a is-live=true format=time do-timestamp=false max-buffers=8 max-bytes=0 leaky-type=downstream ! appsink name=as sync=false max-buffers=100",
    )
    .unwrap()
    .downcast::<gst::Pipeline>()
    .unwrap();
    let v: gst_app::AppSrc = pl.by_name("v").unwrap().downcast().unwrap();
    let a: gst_app::AppSrc = pl.by_name("a").unwrap().downcast().unwrap();
    v.set_caps(Some(&f.video_caps()));
    a.set_caps(Some(&f.audio_caps()));
    let clock = gst::SystemClock::obtain();
    let base = clock.time().unwrap();
    pl.use_clock(Some(&clock));
    pl.set_start_time(gst::ClockTime::NONE);
    pl.set_base_time(base);
    *shared.srcs.write().unwrap() = Some(TapSrcs {
        video: v,
        audio: a,
        clock: clock.upcast(),
        base_time: base,
        video_max_buffers: max_v,
        audio_max_buffers: 8,
    });
    if start_pipeline {
        pl.set_state(gst::State::Playing).unwrap();
    }
    let vs: gst_app::AppSink = pl.by_name("vs").unwrap().downcast().unwrap();
    let asink: gst_app::AppSink = pl.by_name("as").unwrap().downcast().unwrap();
    (pl, vs, asink)
}

#[test]
fn tap_is_a_noop_while_off() {
    init();
    let f = small_format();
    let shared = Arc::new(TapShared::new());
    let tap = MonitorTap::new(&test_cfg(), shared.clone());
    let b = video_buf(&f, 0);
    let t = Instant::now();
    for _ in 0..100_000 {
        tap.offer_video(&b);
    }
    // One relaxed load each: far below a microsecond even in a debug build.
    assert!(
        t.elapsed() < Duration::from_millis(500),
        "{:?}",
        t.elapsed()
    );
    assert_eq!(shared.enqueued_video.load(Relaxed), 0);
}

#[test]
fn tap_never_blocks_against_a_stopped_monitor_pipeline() {
    init();
    let f = small_format();
    let shared = Arc::new(TapShared::new());
    let tap = MonitorTap::new(&test_cfg(), shared.clone());
    // Pipeline never started: nothing consumes the appsrc, its queue fills and stays full.
    let (_pl, _vs, _as) = sink_rig(&shared, &f, false, 4);
    shared.on.store(true, Relaxed);
    let mut all = Vec::new();
    for n in 0..2000 {
        let b = video_buf(&f, n);
        let t = Instant::now();
        tap.offer_video(&b);
        all.push(t.elapsed());
    }
    all.sort();
    let p99 = all[all.len() * 99 / 100];
    assert!(p99 < Duration::from_micros(100), "p99 {p99:?}");
    assert!(
        *all.last().unwrap() < Duration::from_millis(20),
        "worst {:?}",
        all.last()
    );
    assert!(
        shared.dropped_video.load(Relaxed) > 1900,
        "drops are counted"
    );
}

#[test]
fn tap_does_not_block_when_the_monitor_swaps_its_pipeline() {
    init();
    let f = small_format();
    let shared = Arc::new(TapShared::new());
    let tap = MonitorTap::new(&test_cfg(), shared.clone());
    let (_pl, _vs, _as) = sink_rig(&shared, &f, false, 4);
    shared.on.store(true, Relaxed);
    // A monitor thread holding the write lock (pipeline swap): the tap must not wait for it.
    let guard = shared.srcs.write().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let tap2 = tap.clone();
    let b = video_buf(&f, 0);
    std::thread::spawn(move || {
        let t = Instant::now();
        tap2.offer_video(&b);
        tx.send(t.elapsed()).unwrap();
    });
    let d = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("offer returned while the write lock was held");
    assert!(d < Duration::from_millis(50), "{d:?}");
    drop(guard);
}

#[test]
fn tap_rebases_with_one_common_base_and_keeps_av_offset() {
    init();
    let f = small_format();
    let shared = Arc::new(TapShared::new());
    let tap = MonitorTap::new(&test_cfg(), shared.clone());
    let (pl, vs, asink) = sink_rig(&shared, &f, true, 16);
    shared.on.store(true, Relaxed);
    std::thread::sleep(Duration::from_millis(300)); // monitor running time is now > 0
                                                    // Program is at ~1 h: video frame 90000 and the first audio chunk after it.
    let v0 = 90_000u64;
    let vpts = f.video_pts(v0);
    let a0 = vpts.nseconds() * f.sample_rate as u64
        / (crate::format::AUDIO_CHUNK_SAMPLES * 1_000_000_000)
        + 1;
    let apts = f.audio_pts(a0 * crate::format::AUDIO_CHUNK_SAMPLES);
    tap.offer_audio(&audio_buf(&f, a0));
    tap.offer_video(&video_buf(&f, v0));
    tap.offer_video(&video_buf(&f, v0 + 1));
    let a = asink
        .pull_sample()
        .unwrap()
        .buffer()
        .unwrap()
        .pts()
        .unwrap();
    let v = vs.pull_sample().unwrap();
    let vp = v.buffer().unwrap().pts().unwrap();
    let v1 = vs.pull_sample().unwrap().buffer().unwrap().pts().unwrap();
    assert_eq!(v1 - vp, f.frame_duration(), "frame spacing preserved");
    let prog_off = apts.nseconds() as i128 - vpts.nseconds() as i128;
    let mon_off = a.nseconds() as i128 - vp.nseconds() as i128;
    assert_eq!(prog_off, mon_off, "A/V offset preserved");
    // The anchor is "monitor running time now", not 1 h.
    assert!(a < gst::ClockTime::from_seconds(5), "{a}");
    assert!(a >= gst::ClockTime::from_mseconds(250), "got {a}");
    assert!(v
        .buffer()
        .unwrap()
        .flags()
        .contains(gst::BufferFlags::DISCONT));

    // A program epoch change (PTS jumps back) re-anchors onto "now": the monitor timeline stays monotonic.
    tap.offer_video(&video_buf(&f, 5));
    let after = vs.pull_sample().unwrap().buffer().unwrap().pts().unwrap();
    assert!(after > v1, "{after} vs {v1}");
    pl.set_state(gst::State::Null).unwrap();
}

#[test]
fn tap_survives_a_flushing_appsrc() {
    init();
    let f = small_format();
    let shared = Arc::new(TapShared::new());
    let tap = MonitorTap::new(&test_cfg(), shared.clone());
    let (pl, _vs, _as) = sink_rig(&shared, &f, true, 4);
    shared.on.store(true, Relaxed);
    pl.set_state(gst::State::Null).unwrap(); // appsrc flushing: push_buffer fails, the tap must not care
    for n in 0..10 {
        tap.offer_video(&video_buf(&f, n));
        tap.offer_audio(&audio_buf(&f, n));
    }
    assert_eq!(shared.panics.load(Relaxed), 0);
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

fn ice_all() -> SessionIce {
    SessionIce {
        servers: vec![],
        policy: IcePolicy::All,
        max_age: None,
    }
}

#[test]
fn loopback_url_detection() {
    assert!(super::actor::url_host_is_loopback(
        "turn://u:p%40x@127.0.0.1:3478?transport=tcp"
    ));
    assert!(super::actor::url_host_is_loopback(
        "turn://u:p@[::1]:3478?transport=tcp"
    ));
    assert!(!super::actor::url_host_is_loopback(
        "turn://u:p@10.0.0.1:3478?transport=tcp"
    ));
    assert!(!super::actor::url_host_is_loopback(
        "turn://u:127.0.0.1@evil.example:3478?transport=tcp"
    ));
}

#[test]
fn disabled_monitor_answers_disabled_and_tap_is_inert() {
    init();
    let mut cfg = test_cfg();
    cfg.enabled = false;
    let (tap, h) = create(&cfg, &small_format());
    tap.offer_video(&video_buf(&small_format(), 0));
    assert!(!h.stats().enabled);
    let r = rt().block_on(h.create_session("v=0\r\n", ice_all()));
    assert!(matches!(r, Err(MonitorError::Disabled)));
}

// ---------------------------------------------------------------------------------------------
// viewer sessions (in-process webrtcbin client)

struct Client {
    pl: gst::Pipeline,
    bin: gst::Element,
    video: Arc<AtomicU64>,
    audio: Arc<AtomicU64>,
    video_bytes: Arc<AtomicU64>,
}

fn wait_promise(bin: &gst::Element, signal: &str) -> Option<gst::Structure> {
    let (tx, rx) = std::sync::mpsc::channel();
    let promise = gst::Promise::with_change_func(move |r| {
        let _ = tx.send(r.ok().flatten().map(|s| s.to_owned()));
    });
    bin.emit_by_name::<()>(signal, &[&None::<gst::Structure>, &promise]);
    rx.recv_timeout(Duration::from_secs(5)).ok().flatten()
}

fn local_text(bin: &gst::Element) -> String {
    bin.property::<Option<gst_webrtc::WebRTCSessionDescription>>("local-description")
        .map(|d| d.sdp().to_string())
        .unwrap_or_default()
}

fn wait_gathered(bin: &gst::Element) {
    let t = Instant::now();
    while bin.property::<gst_webrtc::WebRTCICEGatheringState>("ice-gathering-state")
        != gst_webrtc::WebRTCICEGatheringState::Complete
        && t.elapsed() < Duration::from_secs(5)
    {
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn desc(kind: gst_webrtc::WebRTCSDPType, text: &str) -> gst_webrtc::WebRTCSessionDescription {
    gst_webrtc::WebRTCSessionDescription::new(
        kind,
        gst_sdp::SDPMessage::parse_buffer(text.as_bytes()).unwrap(),
    )
}

/// Recvonly H.264 (given pt) + Opus (111) client; returns it with its offer (candidates inline).
fn make_client(video_pt: i32) -> (Client, String) {
    make_client_with(video_pt, None)
}

/// `relay`: webrtcbin turn URL; the client then uses relay-only ICE through it.
fn make_client_with(video_pt: i32, relay: Option<&str>) -> (Client, String) {
    let pl = gst::Pipeline::new();
    let bin = gst::ElementFactory::make("webrtcbin")
        .property_from_str("bundle-policy", "max-bundle")
        .property_from_str(
            "ice-transport-policy",
            if relay.is_some() { "relay" } else { "all" },
        )
        .build()
        .unwrap();
    pl.add(&bin).unwrap();
    if let Some(u) = relay {
        let ice: gst::glib::Object = bin.property("ice-agent");
        let _ = ice.emit_by_name::<bool>("add-local-ip-address", &[&"127.0.0.1"]);
        assert!(bin.emit_by_name::<bool>("add-turn-server", &[&u]));
    } else {
        let ice: gst::glib::Object = bin.property("ice-agent");
        let _ = ice.emit_by_name::<bool>("add-local-ip-address", &[&"127.0.0.1"]);
    }
    let vcaps = gst::Caps::builder("application/x-rtp")
        .field("media", "video")
        .field("encoding-name", "H264")
        .field("clock-rate", 90000i32)
        .field("payload", video_pt)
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
    for caps in [&vcaps, &acaps] {
        let _: gst::glib::Object = bin.emit_by_name(
            "add-transceiver",
            &[&gst_webrtc::WebRTCRTPTransceiverDirection::Recvonly, caps],
        );
    }
    let video = Arc::new(AtomicU64::new(0));
    let audio = Arc::new(AtomicU64::new(0));
    let video_bytes = Arc::new(AtomicU64::new(0));
    {
        let (pl2, v, a, vb) = (
            pl.downgrade(),
            video.clone(),
            audio.clone(),
            video_bytes.clone(),
        );
        bin.connect_pad_added(move |_, pad| {
            if pad.direction() != gst::PadDirection::Src {
                return;
            }
            let Some(pl2) = pl2.upgrade() else {
                return;
            };
            let fs = gst::ElementFactory::make("fakesink")
                .property("sync", false)
                .property("async", false)
                .build()
                .unwrap();
            pl2.add(&fs).unwrap();
            fs.sync_state_with_parent().unwrap();
            let (v, a, vb) = (v.clone(), a.clone(), vb.clone());
            fs.static_pad("sink")
                .unwrap()
                .add_probe(gst::PadProbeType::BUFFER, move |p, info| {
                    if let Some(gst::PadProbeData::Buffer(b)) = &info.data {
                        let is_video = p
                            .current_caps()
                            .and_then(|c| {
                                c.structure(0).and_then(|s| s.get::<String>("media").ok())
                            })
                            .map(|m| m == "video")
                            .unwrap_or(false);
                        if is_video {
                            v.fetch_add(1, Relaxed);
                            vb.fetch_add(b.size() as u64, Relaxed);
                        } else {
                            a.fetch_add(1, Relaxed);
                        }
                    }
                    gst::PadProbeReturn::Ok
                });
            pad.link(&fs.static_pad("sink").unwrap()).unwrap();
        });
    }
    pl.set_state(gst::State::Playing).unwrap();
    let offer = wait_promise(&bin, "create-offer")
        .unwrap()
        .get::<gst_webrtc::WebRTCSessionDescription>("offer")
        .unwrap();
    bin.emit_by_name::<()>("set-local-description", &[&offer, &None::<gst::Promise>]);
    wait_gathered(&bin);
    let text = local_text(&bin);
    if std::env::var("DUMP_OFFER").is_ok() {
        eprintln!("{text}");
    }
    (
        Client {
            pl,
            bin,
            video,
            audio,
            video_bytes,
        },
        text,
    )
}

impl Client {
    fn set_answer(&self, answer: &str) {
        let d = desc(gst_webrtc::WebRTCSDPType::Answer, answer);
        self.bin
            .emit_by_name::<()>("set-remote-description", &[&d, &None::<gst::Promise>]);
    }
    fn stop(self) {
        let _ = self.pl.set_state(gst::State::Null);
    }
}

fn wait_for(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(
            t.elapsed() < Duration::from_secs(secs),
            "timeout waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

struct Rig {
    tap: MonitorTap,
    h: MonitorHandle,
    stop: Arc<AtomicBool>,
    prod: Option<std::thread::JoinHandle<()>>,
}

impl Rig {
    fn new(cfg: MonitorConfig) -> Self {
        init();
        let f = small_format();
        let (tap, h) = create(&cfg, &f);
        let stop = Arc::new(AtomicBool::new(false));
        let prod = Some(spawn_producer(tap.clone(), f, stop.clone()));
        Rig { tap, h, stop, prod }
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        if let Some(p) = self.prod.take() {
            let _ = p.join();
        }
    }
}

#[test]
fn viewer_connects_over_loopback_receives_media_and_disconnects() {
    let r = Rig::new(test_cfg());
    let (tap, h) = (&r.tap, &r.h);
    let rt = rt();
    let mut events = h.subscribe();

    let (client, offer) = make_client(102);
    let t0 = Instant::now();
    let s = rt
        .block_on(h.create_session(&offer, ice_all()))
        .expect("session");
    assert!(s.answer_sdp.contains("m=video"));
    assert!(s.answer_sdp.contains("a=candidate"));
    // The answer uses the viewer's own payload types.
    assert!(
        s.answer_sdp.contains("a=rtpmap:102 H264/90000"),
        "{}",
        s.answer_sdp
    );
    assert!(
        s.answer_sdp
            .to_ascii_lowercase()
            .contains("a=rtpmap:111 opus/48000/2"),
        "{}",
        s.answer_sdp
    );
    assert!(s.answer_sdp.contains("a=sendonly"));
    client.set_answer(&s.answer_sdp);
    wait_for("video+audio", 10, || {
        client.video.load(Relaxed) >= 30 && client.audio.load(Relaxed) >= 50
    });
    let to_media = t0.elapsed();
    assert!(to_media < Duration::from_secs(5), "{to_media:?}");
    assert!(client.video_bytes.load(Relaxed) > 1_000);

    let st = h.stats();
    assert_eq!((st.viewers, st.capacity), (1, 2));
    assert_eq!(st.sessions[0].state, "connected");
    wait_for("selected pair", 5, || {
        h.stats().sessions[0].selected_pair.is_some()
    });
    let pair = h.stats().sessions[0].selected_pair.clone().unwrap();
    assert!(!pair.relay, "{pair:?}");
    let mut seen = Vec::new();
    while let Ok(e) = events.try_recv() {
        seen.push(format!("{e:?}"));
    }
    assert!(seen.iter().any(|e| e.starts_with("Opened")), "{seen:?}");
    assert!(seen.iter().any(|e| e.starts_with("Connected")), "{seen:?}");
    let dump = format!("{seen:?} {:?}", h.stats());
    assert!(!dump.contains("ice-pwd") && !dump.contains("candidate:"));

    // Close: viewers 0, encoders idle (enqueue counter frozen), idempotent.
    assert!(h.close_session(&s.id));
    assert!(!h.close_session(&s.id));
    assert_eq!(h.stats().viewers, 0);
    std::thread::sleep(Duration::from_millis(400));
    let e1 = tap.shared.enqueued_video.load(Relaxed);
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(
        e1,
        tap.shared.enqueued_video.load(Relaxed),
        "tap is off with zero viewers"
    );
    let mut closed = false;
    while let Ok(e) = events.try_recv() {
        if let MonitorEvent::Closed { reason, .. } = e {
            assert_eq!(reason, CloseReason::Deleted);
            closed = true;
        }
    }
    assert!(closed);
    client.stop();

    // A second viewer after the first left works (tap re-anchors, encoders restart cleanly),
    // with a different viewer payload type.
    let (client2, offer2) = make_client(96);
    let s2 = rt
        .block_on(h.create_session(&offer2, ice_all()))
        .expect("second session");
    assert!(
        s2.answer_sdp.contains("a=rtpmap:96 H264/90000"),
        "{}",
        s2.answer_sdp
    );
    client2.set_answer(&s2.answer_sdp);
    wait_for("second viewer media", 10, || {
        client2.video.load(Relaxed) >= 20
    });
    client2.stop();
    h.close_session(&s2.id);
}

#[test]
fn viewer_cap_is_enforced_before_any_gstreamer_object_exists() {
    let mut cfg = test_cfg();
    cfg.max_viewers = 1;
    let r = Rig::new(cfg);
    let h = &r.h;
    let rt = rt();
    let (c1, o1) = make_client(102);
    let s1 = rt.block_on(h.create_session(&o1, ice_all())).unwrap();
    let (c2, o2) = make_client(102);
    for _ in 0..3 {
        let res = rt.block_on(h.create_session(&o2, ice_all()));
        assert_eq!(res.err(), Some(MonitorError::Full { max: 1 }));
    }
    assert_eq!(h.stats().viewers, 1);
    h.close_session(&s1.id);
    let s2 = rt
        .block_on(h.create_session(&o2, ice_all()))
        .expect("slot free again");
    h.close_session(&s2.id);
    c1.stop();
    c2.stop();
}

#[test]
fn concurrent_creates_respect_the_cap() {
    let mut cfg = test_cfg();
    cfg.max_viewers = 3;
    let r = Rig::new(cfg);
    let h = &r.h;
    let rt = rt();
    let offers: Vec<(Client, String)> = (0..10).map(|_| make_client(102)).collect();
    let results: Vec<Result<NewSession, MonitorError>> = rt.block_on(async {
        let mut js = Vec::new();
        for (_, o) in &offers {
            let h = h.clone();
            let o = o.clone();
            js.push(tokio::spawn(async move {
                h.create_session(&o, ice_all()).await
            }));
        }
        let mut out = Vec::new();
        for j in js {
            out.push(j.await.unwrap());
        }
        out
    });
    let ok = results.iter().filter(|r| r.is_ok()).count();
    let full = results
        .iter()
        .filter(|r| matches!(r, Err(MonitorError::Full { .. })))
        .count();
    assert_eq!((ok, full), (3, 7));
    for r in results.into_iter().flatten() {
        h.close_session(&r.id);
    }
    for (c, _) in offers {
        c.stop();
    }
}

#[test]
fn invalid_and_unsupported_offers_are_rejected_without_leaking_a_slot() {
    let r = Rig::new(test_cfg());
    let h = &r.h;
    let rt = rt();
    let res = rt.block_on(h.create_session("garbage", ice_all()));
    assert!(matches!(res, Err(MonitorError::InvalidOffer(_))));
    let (c, offer) = make_client(102);
    let vp8 = offer.replace("H264/90000", "VP8/90000");
    let res = rt.block_on(h.create_session(&vp8, ice_all()));
    assert!(
        matches!(res, Err(MonitorError::NoCommonCodec(_))),
        "{res:?}"
    );
    assert_eq!(h.stats().viewers, 0);
    c.stop();
}

#[test]
fn relay_policy_without_relay_candidates_is_gather_timeout_not_a_hang() {
    let mut cfg = test_cfg();
    cfg.gather_timeout = Duration::from_millis(1500);
    let r = Rig::new(cfg);
    let h = &r.h;
    let rt = rt();
    let (c, offer) = make_client(102);
    // A TURN server nobody listens on: gathering completes without a relay candidate.
    let ice = SessionIce {
        servers: vec![IceServer {
            urls: vec!["turn:127.0.0.1:9?transport=tcp".into()],
            username: Some("u".into()),
            credential: Some(SecretString::new("SECRETPW")),
        }],
        policy: IcePolicy::Relay,
        max_age: None,
    };
    let t = Instant::now();
    let res = rt.block_on(h.create_session(&offer, ice));
    assert_eq!(res.err(), Some(MonitorError::GatherTimeout));
    assert!(
        t.elapsed() < Duration::from_millis(2500),
        "{:?}",
        t.elapsed()
    );
    assert_eq!(h.stats().viewers, 0, "failed session is removed");
    // turns: is never handed to webrtcbin; with nothing usable left the session is refused outright.
    let ice = SessionIce {
        servers: vec![IceServer {
            urls: vec!["turns:127.0.0.1:5349?transport=tcp".into()],
            username: Some("u".into()),
            credential: Some(SecretString::new("SECRETPW")),
        }],
        policy: IcePolicy::Relay,
        max_age: None,
    };
    match rt.block_on(h.create_session(&offer, ice)) {
        Err(MonitorError::Internal(m)) => assert!(!m.contains("SECRETPW")),
        other => panic!("{other:?}"),
    }
    c.stop();
}

#[test]
fn never_connecting_session_is_removed_at_connect_timeout() {
    let mut cfg = test_cfg();
    cfg.connect_timeout = Duration::from_millis(800);
    let r = Rig::new(cfg);
    let h = &r.h;
    let rt = rt();
    let mut events = h.subscribe();
    let (c, offer) = make_client(102);
    let _s = rt.block_on(h.create_session(&offer, ice_all())).unwrap();
    // The client never applies the answer.
    wait_for("connect timeout", 5, || h.stats().viewers == 0);
    let mut reason = None;
    while let Ok(e) = events.try_recv() {
        if let MonitorEvent::Closed { reason: r, .. } = e {
            reason = Some(r);
        }
    }
    assert_eq!(reason, Some(CloseReason::ConnectTimeout));
    c.stop();
}

#[test]
fn credential_expiry_closes_the_session() {
    let r = Rig::new(test_cfg());
    let h = &r.h;
    let rt = rt();
    let mut events = h.subscribe();
    let (c, offer) = make_client(102);
    let ice = SessionIce {
        max_age: Some(Duration::from_millis(1200)),
        ..ice_all()
    };
    let s = rt.block_on(h.create_session(&offer, ice)).unwrap();
    c.set_answer(&s.answer_sdp);
    wait_for("expiry", 6, || h.stats().viewers == 0);
    let mut reason = None;
    while let Ok(e) = events.try_recv() {
        if let MonitorEvent::Closed { reason: r, .. } = e {
            reason = Some(r);
        }
    }
    assert_eq!(reason, Some(CloseReason::CredentialExpiry));
    c.stop();
}

#[test]
fn trickle_candidate_and_unknown_session() {
    let r = Rig::new(test_cfg());
    let h = &r.h;
    let rt = rt();
    let (c, offer) = make_client(102);
    let s = rt.block_on(h.create_session(&offer, ice_all())).unwrap();
    assert!(h.add_remote_candidate(&s.id, 0, "").is_ok());
    assert!(h
        .add_remote_candidate(
            &s.id,
            0,
            "candidate:1 1 UDP 2122252543 127.0.0.1 50000 typ host"
        )
        .is_ok());
    assert!(matches!(
        h.add_remote_candidate(&s.id, 0, "garbage"),
        Err(MonitorError::InvalidOffer(_))
    ));
    let ghost = SessionId("nope".into());
    assert_eq!(
        h.add_remote_candidate(&ghost, 0, ""),
        Err(MonitorError::UnknownSession)
    );
    assert!(rt.block_on(h.ice_restart(&ghost, "u", "p")).is_err());
    assert!(!h.close_session(&ghost));
    h.close_session(&s.id);
    c.stop();
}

#[test]
fn ice_restart_is_a_clear_unsupported_error() {
    let r = Rig::new(test_cfg());
    let h = &r.h;
    let rt = rt();
    let (c, offer) = make_client(102);
    let s = rt.block_on(h.create_session(&offer, ice_all())).unwrap();
    let e = rt.block_on(h.ice_restart(&s.id, "u", "p")).err().unwrap();
    assert_eq!(e, MonitorError::Internal(ICE_RESTART_UNSUPPORTED.into()));
    assert_eq!(h.stats().viewers, 1, "the session is untouched");
    h.close_session(&s.id);
    c.stop();
}

/// 15 cycles by default; `MONITOR_CHURN_CYCLES=200` for the long run.
#[test]
fn viewer_churn_leaves_no_sessions_and_the_tap_off() {
    let r = Rig::new(test_cfg());
    let (h, tap) = (&r.h, &r.tap);
    let rt = rt();
    let fds = || std::fs::read_dir("/dev/fd").map(|d| d.count()).unwrap_or(0);
    // Warm-up cycle so lazily created pools/threads do not count as growth.
    {
        let (c, o) = make_client(102);
        let s = rt.block_on(h.create_session(&o, ice_all())).unwrap();
        h.close_session(&s.id);
        c.stop();
        std::thread::sleep(Duration::from_millis(500));
    }
    let fds_before = fds();
    let cycles: usize = std::env::var("MONITOR_CHURN_CYCLES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(15);
    for i in 0..cycles {
        let (c, o) = make_client(102);
        let s = rt
            .block_on(h.create_session(&o, ice_all()))
            .unwrap_or_else(|e| panic!("cycle {i}: {e}"));
        if i % 2 == 0 {
            c.set_answer(&s.answer_sdp);
            std::thread::sleep(Duration::from_millis(150));
        }
        h.close_session(&s.id);
        c.stop();
    }
    assert_eq!(h.stats().viewers, 0);
    std::thread::sleep(Duration::from_millis(1000));
    assert!(!tap.shared.on.load(Relaxed));
    if std::env::var("MONITOR_CHURN_HOLD").is_ok() {
        std::thread::sleep(Duration::from_secs(25));
    }
    let fds_after = fds();
    assert!(
        fds_after <= fds_before + 6,
        "fd growth {fds_before} -> {fds_after}"
    );
    let (c, o) = make_client(102);
    let s = rt.block_on(h.create_session(&o, ice_all())).unwrap();
    c.set_answer(&s.answer_sdp);
    wait_for("media after churn", 10, || c.video.load(Relaxed) >= 10);
    h.close_session(&s.id);
    c.stop();
}

#[test]
fn dropping_the_handle_stops_the_monitor() {
    let r = Rig::new(test_cfg());
    let rt = rt();
    let (c, o) = make_client(102);
    let (tap, h) = (r.tap.clone(), r.h.clone());
    let _s = rt.block_on(h.create_session(&o, ice_all())).unwrap();
    drop(h);
    drop(r); // last handle clone goes away with the rig
    assert!(!tap.shared.on.load(Relaxed));
    assert!(tap.shared.srcs.read().unwrap().is_none());
    c.stop();
}

/// Relay-only over TCP TURN, both ends through coturn (no UDP to the TURN server). Runs only when
/// a TURN server is provided (QA harness: `scripts/turn-harness.sh start tcp-static`, then
/// `M4_TURN_URL=turn:127.0.0.1:3478?transport=tcp M4_TURN_USER=.. M4_TURN_CRED=..`).
#[test]
fn relay_only_over_tcp_turn_when_a_turn_server_is_provided() {
    let (Ok(url), Ok(user), Ok(cred)) = (
        std::env::var("M4_TURN_URL"),
        std::env::var("M4_TURN_USER"),
        std::env::var("M4_TURN_CRED"),
    ) else {
        eprintln!("M4_TURN_URL/USER/CRED not set: skipped");
        return;
    };
    let r = Rig::new(test_cfg());
    let h = &r.h;
    let rt = rt();
    let client_url = sdp::webrtcbin_ice_url(&url, Some(&user), Some(&cred))
        .unwrap()
        .1;
    let (c, offer) = make_client_with(102, Some(&client_url));
    assert!(
        offer.contains("typ relay") && !offer.contains("typ host"),
        "client offer relay-only"
    );
    let ice = SessionIce {
        servers: vec![IceServer {
            urls: vec![url],
            username: Some(user),
            credential: Some(SecretString::new(cred)),
        }],
        policy: IcePolicy::Relay,
        max_age: None,
    };
    let t = Instant::now();
    let s = rt
        .block_on(h.create_session(&offer, ice))
        .expect("relay session");
    eprintln!("relay gather+answer {:?}", t.elapsed());
    assert!(s.answer_sdp.contains("typ relay"));
    assert!(
        !s.answer_sdp.contains("typ host") && !s.answer_sdp.contains("typ srflx"),
        "no address leak"
    );
    c.set_answer(&s.answer_sdp);
    wait_for("relay media", 15, || {
        c.video.load(Relaxed) >= 30 && c.audio.load(Relaxed) >= 50
    });
    eprintln!("relay media after {:?}", t.elapsed());
    wait_for("pair", 5, || h.stats().sessions[0].selected_pair.is_some());
    let pair = h.stats().sessions[0].selected_pair.clone().unwrap();
    assert!(pair.relay && pair.local_type == "relay", "{pair:?}");
    if std::env::var("M4_HOLD_S").is_ok() {
        std::thread::sleep(Duration::from_secs(10)); // window for `turn-harness.sh udp-check <pid>`
    }
    h.close_session(&s.id);
    c.stop();
}

/// Fault injection (process-global env, so run alone: `cargo test -p playout-pipeline --lib fault_ -- --ignored`).
#[test]
#[ignore]
fn fault_crash_closes_viewers_then_the_monitor_recovers() {
    init();
    std::env::set_var("PLAYOUT_MONITOR_FAULT", "crash_after_s:1");
    let mut cfg = test_cfg();
    cfg.restart_backoff = (Duration::from_millis(300), Duration::from_secs(1));
    let r = Rig::new(cfg);
    let h = &r.h;
    let rt = rt();
    let mut events = h.subscribe();
    let (c, o) = make_client(102);
    let s = rt.block_on(h.create_session(&o, ice_all())).unwrap();
    c.set_answer(&s.answer_sdp);
    wait_for("viewer closed by the crash", 6, || h.stats().viewers == 0);
    let mut reason = None;
    while let Ok(e) = events.try_recv() {
        if let MonitorEvent::Closed { reason: r, .. } = e {
            reason = Some(r);
        }
    }
    assert_eq!(reason, Some(CloseReason::PipelineError));
    c.stop();
    // The tap is off and never blocks meanwhile; a new viewer is served by the rebuilt pipeline.
    let (c2, o2) = make_client(102);
    let t = Instant::now();
    let s2 = loop {
        match rt.block_on(h.create_session(&o2, ice_all())) {
            Ok(s) => break s,
            Err(MonitorError::NotReady) if t.elapsed() < Duration::from_secs(10) => {
                std::thread::sleep(Duration::from_millis(100))
            }
            Err(e) => panic!("{e}"),
        }
    };
    c2.set_answer(&s2.answer_sdp);
    wait_for("media after recovery", 10, || c2.video.load(Relaxed) >= 20);
    assert_eq!(h.stats().restarts, 1);
    h.close_session(&s2.id);
    c2.stop();
    std::env::remove_var("PLAYOUT_MONITOR_FAULT");
}

#[test]
#[ignore]
fn fault_stall_keeps_the_tap_nonblocking() {
    init();
    std::env::set_var("PLAYOUT_MONITOR_FAULT", "stall");
    let r = Rig::new(test_cfg());
    let h = &r.h;
    let rt = rt();
    let (c, o) = make_client(102);
    let s = rt.block_on(h.create_session(&o, ice_all())).unwrap();
    let f = small_format();
    let mut worst = Duration::ZERO;
    for n in 0..500 {
        let b = video_buf(&f, 10_000 + n);
        let t = Instant::now();
        r.tap.offer_video(&b);
        worst = worst.max(t.elapsed());
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(worst < Duration::from_millis(5), "{worst:?}");
    assert!(h.stats().dropped_video > 0 || r.tap.shared.enqueued_video.load(Relaxed) > 0);
    h.close_session(&s.id);
    c.stop();
    std::env::remove_var("PLAYOUT_MONITOR_FAULT");
}

#[test]
fn abruptly_gone_viewer_is_removed_within_the_idle_timeout_and_the_reason_is_visible() {
    let mut cfg = test_cfg();
    cfg.disconnected_timeout = Duration::from_secs(7);
    let r = Rig::new(cfg);
    let h = &r.h;
    let rt = rt();
    let mut events = h.subscribe();
    let (c, offer) = make_client(102);
    let s = rt.block_on(h.create_session(&offer, ice_all())).unwrap();
    c.set_answer(&s.answer_sdp);
    wait_for("media", 10, || c.video.load(Relaxed) >= 10);
    // Abrupt drop: the client simply stops (no DELETE, nothing more arrives).
    let t = Instant::now();
    c.stop();
    wait_for("idle removal", 20, || h.stats().viewers == 0);
    let took = t.elapsed();
    assert!(took < Duration::from_secs(7 + 2), "{took:?}");
    let st = h.stats();
    assert_eq!(st.recent_closed.len(), 1);
    assert_eq!(st.recent_closed[0].reason, CloseReason::Disconnected);
    assert_eq!(st.recent_closed[0].id, s.id);
    let mut seen = None;
    while let Ok(e) = events.try_recv() {
        if let MonitorEvent::Closed { reason, .. } = e {
            seen = Some(
                serde_json::to_string(&MonitorEvent::Closed {
                    id: s.id.clone(),
                    reason,
                })
                .unwrap(),
            );
        }
    }
    assert_eq!(
        seen.unwrap(),
        format!(
            "{{\"type\":\"closed\",\"id\":\"{}\",\"reason\":\"disconnected\"}}",
            s.id
        )
    );
}
